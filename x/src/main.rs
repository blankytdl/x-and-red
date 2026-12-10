mod config;
mod deliver;
mod health;
mod media_downloader;
mod scheduler;
mod seen_store;
mod self_ping;
mod telegram;
#[cfg(test)]
mod testutil;
mod x_browser;
mod x_source;

use anyhow::{anyhow, Result};
use config::{Config, GithubSettings};
use reqwest::Client;
use std::{
    fs::OpenOptions,
    io::{self, Write},
    path::PathBuf,
    sync::{mpsc::SyncSender, Arc},
    time::Duration,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing_subscriber::{fmt::MakeWriter, prelude::*, EnvFilter};

/// Queue log writes away from the single-thread Tokio runtime. A panel console pipe or
/// disk that stops draining must not block network polling and delivery.
#[derive(Clone)]
struct QueuedMakeWriter {
    tx: SyncSender<Vec<u8>>,
}

struct QueuedWriter {
    tx: SyncSender<Vec<u8>>,
    buf: Vec<u8>,
}

impl QueuedMakeWriter {
    fn spawn(name: &str, mut sink: Box<dyn Write + Send>) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4096);
        let _ = std::thread::Builder::new().name(name.to_string()).spawn(move || {
            for chunk in rx {
                let _ = sink.write_all(&chunk);
                let _ = sink.flush();
            }
        });
        Self { tx }
    }
}

impl<'a> MakeWriter<'a> for QueuedMakeWriter {
    type Writer = QueuedWriter;

    fn make_writer(&'a self) -> Self::Writer {
        QueuedWriter { tx: self.tx.clone(), buf: Vec::new() }
    }
}

impl Write for QueuedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for QueuedWriter {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            // If the queue is full, drop this log line rather than block the runtime.
            let _ = self.tx.try_send(std::mem::take(&mut self.buf));
        }
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let writer = QueuedMakeWriter::spawn("x-log-console", Box::new(io::stderr()));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(writer))
        .init();
}

fn watchdog_log_path() -> PathBuf {
    std::env::var_os("X_LOG_PATH")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOG_DIR").map(|d| PathBuf::from(d).join("x.log")))
        .unwrap_or_else(|| PathBuf::from("/home/container/logs/x.log"))
}

fn watchdog_limit() -> Duration {
    match std::env::var("WATCHDOG_SECS").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => Duration::ZERO,
        Some(n) => Duration::from_secs(n.clamp(120, 86_400)),
        None => Duration::from_secs(900),
    }
}

/// Independent OS thread: it can restart the process even if the single-thread async runtime stalls.
fn spawn_watchdog(health: Arc<health::Health>, limit: Duration, token: CancellationToken) {
    let started = std::thread::Builder::new().name("x-watchdog".into()).spawn(move || {
        let mut last_count = health.beat_count();
        let mut last_change = std::time::Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(30));
            if token.is_cancelled() {
                return;
            }
            let count = health.beat_count();
            if count != last_count {
                last_count = count;
                last_change = std::time::Instant::now();
                continue;
            }
            if last_change.elapsed() < limit {
                continue;
            }

            let note = format!(
                "WATCHDOG: no X scheduler progress for {}s (last stage: {}); exiting so the launcher restarts the engine\n",
                last_change.elapsed().as_secs(),
                health.stage_text()
            );
            let path = watchdog_log_path();
            let _ = std::thread::spawn(move || {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
                    let _ = file.write_all(note.as_bytes());
                }
            });
            std::thread::sleep(Duration::from_secs(2));
            std::process::exit(70);
        }
    });
    if started.is_err() {
        eprintln!("could not start the X watchdog thread");
    }
}

fn http_client(user_agent: &str) -> Result<Client> {
    Ok(Client::builder()
        .user_agent(user_agent)
        .pool_max_idle_per_host(1)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(45))
        .build()?)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    init_tracing();
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("check") => check().await,
        Some("fetch-test") => fetch_test(&args).await,
        _ => run().await,
    }
}

async fn wait_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {},
                _ = tokio::signal::ctrl_c() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn run() -> Result<()> {
    let cfg = Arc::new(Config::from_env(true)?);
    let handles = cfg.accounts.iter().map(|a| a.handle.as_str()).collect::<Vec<_>>().join(",");
    info!(
        accounts = cfg.accounts.len(),
        handles = %handles,
        sources = %cfg.rss_sources.join(","),
        for_you = cfg.for_you.is_some(),
        media_only = cfg.media_only,
        interval_secs = cfg.interval.as_secs(),
        "starting"
    );
    let http = http_client(&cfg.user_agent)?;
    let token = CancellationToken::new();
    let health = Arc::new(health::Health::new());
    tokio::spawn({
        let t = token.clone();
        async move {
            wait_signal().await;
            info!("shutdown signal received");
            t.cancel();
        }
    });

    // Bind the port first so Render's port scan succeeds while state is restored.
    let hs = tokio::spawn({
        let (port, h, t) = (cfg.port, health.clone(), token.clone());
        async move {
            // A failed bind (port in use) must be loud: without /health Render would restart us with no clue why.
            if let Err(e) = health::serve(port, h, t).await {
                tracing::error!("health server stopped: {e:#}");
            }
        }
    });

    let gh: Option<(Client, GithubSettings)> = cfg.github.clone().map(|g| (http.clone(), g));
    let store = seen_store::SeenStore::open(cfg.state_path.clone(), cfg.seen_cap, gh).await?;

    let watchdog = watchdog_limit();
    if !watchdog.is_zero() {
        spawn_watchdog(health.clone(), watchdog, token.clone());
        info!(limit_secs = watchdog.as_secs(), "X watchdog started");
    } else {
        info!("X watchdog disabled (WATCHDOG_SECS=0)");
    }



    if let Some((url, every)) = cfg.self_ping.clone() {
        tokio::spawn(self_ping::run(http.clone(), url, every, token.clone()));
    } else {
        info!("self-ping disabled (not on Render or SELF_PING_ENABLED=false)");
    }

    let tg = telegram::Telegram::new(http.clone(), cfg.telegram_base.clone(), cfg.telegram_token.clone());
    let sched = scheduler::Scheduler::new(
        cfg.clone(),
        http.clone(),
        store,
        deliver::Deliverer::new(cfg.clone(), http.clone(), tg),
        health,
        token.clone(),
    );
    sched.run().await;
    token.cancel();
    let _ = timeout(Duration::from_secs(5), hs).await;
    info!("bye");
    Ok(())
}

/// `x-telegram-bot check` : tests Telegram, every RSS feed and FxEmbed once. Sends nothing to your channels.
async fn check() -> Result<()> {
    let cfg = Config::from_env(true)?;
    let http = http_client(&cfg.user_agent)?;
    let mut good = true;

    let tg = telegram::Telegram::new(http.clone(), cfg.telegram_base.clone(), cfg.telegram_token.clone());
    match tg.get_me().await {
        Ok(name) => println!("Telegram bot: OK (@{name})"),
        Err(e) => {
            good = false;
            println!("Telegram bot: FAILED ({e}); check TELEGRAM_BOT_TOKEN");
        }
    }

    let mut sources = x_source::Sources::new(http.clone(), cfg.rss_sources.clone());
    for acc in &cfg.accounts {
        match sources.fetch_feed(&acc.handle).await {
            Ok(items) => {
                println!("@{}: feed OK, {} posts via {}", acc.handle, items.len(), sources.primary());
                if let Some(it) = items.first() {
                    match x_source::fetch_post(&http, &cfg.fx_base, &it.handle, &it.id, it.reposter.clone()).await {
                        Ok(Some(_)) => println!("@{}: FxEmbed OK", acc.handle),
                        Ok(None) => println!("@{}: FxEmbed answered, but the newest post is unavailable", acc.handle),
                        Err(e) => {
                            good = false;
                            println!("@{}: FxEmbed FAILED ({e:#})", acc.handle);
                        }
                    }
                }
            }
            Err(e) => {
                good = false;
                println!("@{}: FAILED ({e:#})", acc.handle);
            }
        }
    }
    if let Some(fy) = &cfg.for_you {
        let mut browser = x_browser::Browser::new(fy.browser.clone());
        match browser.fetch_for_you().await {
            Ok(items) => {
                println!("For you: OK, {} posts found (first ids: {})", items.len(), items.iter().take(3).map(|i| i.id.as_str()).collect::<Vec<_>>().join(", "));
                if items.is_empty() {
                    good = false;
                    println!("For you: the page rendered but no posts were found; X's layout may have changed");
                }
            }
            Err(e) => {
                good = false;
                println!("For you: FAILED ({e:#})");
            }
        }
        browser.shutdown().await;
    }
    println!("{}", if good { "All good." } else { "Some checks failed: see README, Troubleshooting." });
    if good {
        Ok(())
    } else {
        std::process::exit(1)
    }
}

/// `x-telegram-bot fetch-test <username>` : feed + parser only, prints what the bot would see.
async fn fetch_test(args: &[String]) -> Result<()> {
    let name = args.get(2).ok_or_else(|| anyhow!("usage: fetch-test <username>"))?;
    let handle = config::norm_handle(name)?;
    if std::env::var("TELEGRAM_BOT_TOKEN").map(|v| v.trim().is_empty()).unwrap_or(true) {
        std::env::set_var("TELEGRAM_BOT_TOKEN", "unused-by-fetch-test"); // this command never talks to Telegram
    }
    let cfg = Config::from_env(false)?;
    let http = http_client(&cfg.user_agent)?;
    let mut sources = x_source::Sources::new(http.clone(), cfg.rss_sources.clone());
    let items = sources.fetch_feed(&handle).await?;
    println!("{} posts via {}", items.len(), sources.primary());
    for it in items.iter().take(5) {
        match x_source::fetch_post(&http, &cfg.fx_base, &it.handle, &it.id, it.reposter.clone()).await {
            Ok(Some(p)) => println!(
                "{} | @{} | likes {} | reply {} | photos {} | videos {} | repost by {:?} | {}",
                p.id,
                p.handle,
                p.likes,
                p.reply,
                p.photos.len(),
                p.videos.len(),
                p.reposter,
                p.text.chars().take(60).collect::<String>().replace('\n', " ")
            ),
            Ok(None) => println!("{} | unavailable", it.id),
            Err(e) => println!("{} | error: {e:#}", it.id),
        }
    }
    if items.is_empty() {
        std::process::exit(2);
    }
    Ok(())
}
