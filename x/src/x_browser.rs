//! Reads the logged-in "For you" feed through a headless browser: one persistent Lightpanda
//! process (or any Chrome-DevTools-Protocol browser) and a minimal CDP client over WebSocket.
//!
//! The browser only DISCOVERS posts (id + author + who reposted); each post's text and media come
//! from FxEmbed exactly like in account mode, so the fragile page-scraping part stays tiny.
//! One page at a time; the page (target) is closed after every fetch.
use crate::{
    config::{BrowserKind, BrowserSettings},
    x_source::{valid_handle, FeedItem},
};
use anyhow::{anyhow, bail, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{collections::HashMap, process::Stdio, time::Duration};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
    time::{sleep, timeout, Instant},
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use tracing::{error, info, warn};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Runs inside the page. Waits for the timeline (or a login wall / error page), optionally selects
/// the "For you" tab, scrolls a few times collecting posts as it goes (X removes off-screen posts
/// from the DOM), and returns a JSON string. Placeholders are filled in by `script()`.
const EXTRACT_JS: &str = r#"(async () => {
  const WAIT = __WAIT_MS__, SCROLLS = __SCROLLS__, PICK_TAB = __PICK_TAB__;
  const sleep = ms => new Promise(r => setTimeout(r, ms));
  const rnd = (lo, hi) => lo + Math.random() * (hi - lo);
  const pause = (lo, hi) => sleep(Math.round(rnd(lo, hi)));
  const by = y => { if (typeof window.scrollBy === 'function') window.scrollBy(0, y); else window.scrollTo(0, (window.scrollY || window.pageYOffset || 0) + y); };
  const q = (s, r) => (r || document).querySelector(s);
  const qa = (s, r) => Array.from((r || document).querySelectorAll(s));
  const found = new Map();
  let maxY = 0, steps = 0;
  const track = () => { maxY = Math.max(maxY, window.scrollY || window.pageYOffset || 0); };
  const collect = () => {
    qa('article[data-testid="tweet"]').forEach(a => {
      const t = q('a[href*="/status/"] time', a);
      const link = t && t.closest('a');
      if (!link) return;
      const m = (link.getAttribute('href') || '').match(/^\/([A-Za-z0-9_]{1,15})\/status\/(\d+)/);
      if (!m || found.has(m[2])) return;
      const ctx = q('[data-testid="socialContext"]', a);
      const promoted = qa('span', a).some(s => s.children.length === 0 && (s.textContent || '').trim() === 'Ad');
      found.set(m[2], { id: m[2], handle: m[1], context: ctx ? (ctx.textContent || '').trim().slice(0, 120) : '', promoted: promoted });
    });
  };
  const state = () => {
    const href = location.href || '';
    if (/\/i\/flow\/login|\/login(\?|$|\/)/.test(href) || q('[data-testid="loginButton"]') || q('a[href="/login"]') || q('[data-testid="login"]')) return 'login';
    if (q('article[data-testid="tweet"]')) return 'ok';
    if (q('[data-testid="error-detail"]')) return 'error';
    if (/Rate limit exceeded/i.test((document.body && document.body.textContent) || '')) return 'ratelimit';
    return 'loading';
  };
  let st = 'loading';
  for (let waited = 0; waited < WAIT; waited += 500) {
    st = state();
    if (st !== 'loading') break;
    await sleep(500);
  }
  if (st === 'ok') {
    await pause(700, 1700); // a person looks at the page before touching it
    if (PICK_TAB) {
      const fy = qa('[role="tablist"] [role="tab"]').find(t => /^for you$/i.test((t.textContent || '').trim()));
      if (fy && fy.getAttribute('aria-selected') !== 'true') { fy.click(); await pause(2200, 3400); }
    }
    collect();
    for (let i = 0; i < SCROLLS; i++) {
      // scroll down about one screen in small uneven steps, like a wheel or a finger, not one jump to the bottom
      const vh = window.innerHeight || 800;
      const total = Math.round(vh * rnd(0.7, 1.0));
      const n = 4 + Math.floor(Math.random() * 3);
      for (let k = 0; k < n; k++) {
        by(Math.round(total / n));
        steps++;
        await pause(40, 140);
        track();
        collect();
      }
      await pause(1100, 2400); // read for a moment while the next posts load
      collect();
      if (Math.random() < 0.15) { by(-Math.round(vh * rnd(0.1, 0.3))); await pause(500, 1200); } // sometimes glance back up
    }
  }
  const nav = window.navigator || {};
  const env = { webdriver: nav.webdriver === true, headlessUa: /Headless/i.test(nav.userAgent || ''), ua: String(nav.userAgent || '').slice(0, 140), width: window.innerWidth || 0, height: window.innerHeight || 0, lang: nav.language || '' };
  return JSON.stringify({ status: st, url: location.href || '', title: document.title || '', env: env, scroll: { steps: steps, maxY: Math.round(maxY) }, posts: Array.from(found.values()) });
})()"#;

/// Runs before any page script (Chromium only): removes the usual automation tells. Every step is guarded.
const STEALTH_JS: &str = r#"(() => {
  try { Object.defineProperty(Navigator.prototype, 'webdriver', { get: () => false, configurable: true }); } catch (e) {}
  try { if (!navigator.languages || navigator.languages.length === 0) Object.defineProperty(Navigator.prototype, 'languages', { get: () => ['en-US', 'en'], configurable: true }); } catch (e) {}
  try { if (!window.chrome) window.chrome = { runtime: {} }; } catch (e) {}
  try {
    const perms = window.navigator.permissions;
    const orig = perms && perms.query;
    if (orig) perms.query = p => (p && p.name === 'notifications') ? Promise.resolve({ state: Notification.permission, onchange: null }) : orig.call(perms, p);
  } catch (e) {}
})();"#;

/// The user-agent a normal desktop Chrome of the SAME version would send (a headless build says
/// "HeadlessChrome", which is the first thing sites look for) plus matching client hints.
pub fn real_user_agent(raw_ua: &str, product: &str) -> Option<(String, Value)> {
    if raw_ua.trim().is_empty() {
        return None;
    }
    let ua = raw_ua.replace("HeadlessChrome", "Chrome");
    let full = product.split('/').nth(1).unwrap_or("").trim().to_string();
    let major = full.split('.').next().unwrap_or("").to_string();
    if major.is_empty() || !major.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let platform = if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Macintosh") {
        "macOS"
    } else {
        "Linux"
    };
    let list = |v: &str| json!([{ "brand": "Chromium", "version": v }, { "brand": "Google Chrome", "version": v }, { "brand": "Not_A Brand", "version": "24" }]);
    let meta = json!({
        "brands": list(&major), "fullVersionList": list(&full), "fullVersion": full,
        "platform": platform, "platformVersion": "", "architecture": "x86", "bitness": "64", "model": "", "mobile": false, "wow64": false
    });
    Some((ua, meta))
}

/// Makes the Chromium tab look like an ordinary desktop browser. Best effort: a call the browser does
/// not know is ignored, so this can never stop a fetch. Lightpanda is left alone.
async fn apply_real_user_profile(cdp: &mut Cdp, sess: Option<&str>, step: Duration) {
    let mut failed: Vec<String> = Vec::new();
    match cdp.call("Browser.getVersion", json!({}), None, step).await {
        Ok(v) => match real_user_agent(v["userAgent"].as_str().unwrap_or(""), v["product"].as_str().unwrap_or("")) {
            Some((ua, meta)) => {
                if let Err(e) = cdp
                    .call("Emulation.setUserAgentOverride", json!({ "userAgent": ua, "acceptLanguage": "en-US,en;q=0.9", "userAgentMetadata": meta }), sess, step)
                    .await
                {
                    failed.push(format!("user agent override ({e:#})"));
                }
            }
            None => failed.push(format!("user agent override (cannot read the browser version from {:?})", v["product"].as_str().unwrap_or(""))),
        },
        Err(e) => failed.push(format!("browser version lookup ({e:#})")),
    }
    for (name, method, params) in [
        ("window size", "Emulation.setDeviceMetricsOverride", json!({ "width": 1366, "height": 900, "deviceScaleFactor": 1, "mobile": false })),
        ("language", "Emulation.setLocaleOverride", json!({ "locale": "en-US" })),
        ("automation-flag cover", "Page.addScriptToEvaluateOnNewDocument", json!({ "source": STEALTH_JS })),
    ] {
        if let Err(e) = cdp.call(method, params, sess, step).await {
            failed.push(format!("{name} ({e:#})"));
        }
    }
    if failed.is_empty() {
        info!("real-user profile applied (user agent, 1366x900 window, en-US, automation cover)");
    } else {
        error!(failed = failed.len(), "real-user profile NOT fully applied; X may see an automated browser. Failed steps: {}", failed.join("; "));
    }
}

fn script(s: &BrowserSettings) -> String {
    EXTRACT_JS
        .replace("__WAIT_MS__", &s.wait.as_millis().to_string())
        .replace("__SCROLLS__", &s.scrolls.to_string())
        .replace("__PICK_TAB__", if s.pick_tab { "true" } else { "false" })
}

/// "Jane Doe reposted" -> "Jane Doe". Anything else (liked, follows, pinned...) -> None.
pub fn repost_label(context: &str) -> Option<String> {
    let c = context.trim();
    let idx = c.to_ascii_lowercase().find(" reposted")?;
    let name = c[..idx].trim();
    (!name.is_empty() && name.chars().count() <= 60).then(|| name.to_string())
}

/// Turns the JSON produced by `EXTRACT_JS` into feed items, or a clear error for login walls etc.
pub fn parse_page(json: &str) -> Result<Vec<FeedItem>> {
    let v: Value = serde_json::from_str(json).map_err(|e| anyhow!("page script returned invalid JSON: {e}"))?;
    let title = v["title"].as_str().unwrap_or("").chars().take(60).collect::<String>();
    match v["status"].as_str().unwrap_or("") {
        "ok" => {}
        "login" => bail!("X is showing its login page: X_AUTH_TOKEN / X_CT0 are missing, wrong or expired (log in to x.com again and copy fresh cookies)"),
        "error" => bail!("X returned an error page (\"Something went wrong\"); try again later"),
        "ratelimit" => bail!("X answered \"Rate limit exceeded\"; the bot will back off"),
        _ => bail!("the timeline did not render in time (page title {title:?}); this browser may not be able to run X's JavaScript, see README"),
    }
    let mut out: Vec<FeedItem> = Vec::new();
    for p in v["posts"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let (Some(id), Some(handle)) = (p["id"].as_str(), p["handle"].as_str()) else { continue };
        if p["promoted"].as_bool() == Some(true) || !valid_handle(handle) || id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if out.iter().any(|x| x.id == id) {
            continue;
        }
        out.push(FeedItem { handle: handle.to_string(), id: id.to_string(), reposter: repost_label(p["context"].as_str().unwrap_or("")) });
    }
    Ok(out)
}


/// What the page script observed about the browser and the page, turned into plain-language problems.
/// An empty list means every intended feature (real-user profile, human-like scrolling, repost
/// detection) worked on this fetch. Pure function so it can be tested.
pub fn page_health_problems(json: &str, kind: BrowserKind, scrolls: u32) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(json) else { return vec![] };
    let mut out = Vec::new();
    let ok = v["status"].as_str() == Some("ok");
    if kind == BrowserKind::Chromium {
        let env = &v["env"];
        if env["webdriver"].as_bool() == Some(true) {
            out.push("real-user profile NOT working: navigator.webdriver is true, so X can see the browser is automated".to_string());
        }
        if env["headlessUa"].as_bool() == Some(true) {
            out.push(format!("real-user profile NOT working: the user agent still says Headless ({})", env["ua"].as_str().unwrap_or("?")));
        }
        if let Some(w) = env["width"].as_u64() {
            if w != 1366 {
                out.push(format!("real-user profile NOT fully working: the window is {w} px wide, expected 1366 (the size override was not applied)"));
            }
        }
        if ok && scrolls > 0 && v["scroll"]["maxY"].as_u64() == Some(0) {
            out.push("human-like scrolling NOT working: the page never moved (scroll position stayed 0), so only the first screen of posts is read".to_string());
        }
    }
    // A repost label in a language the bot does not read would silently drop the reposter's name.
    for p in v["posts"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let ctx = p["context"].as_str().unwrap_or("").trim();
        if ctx.is_empty() || repost_label(ctx).is_some() {
            continue;
        }
        let low = ctx.to_ascii_lowercase();
        if low.contains("repost") || low.contains("retweet") || low.contains("reposted") {
            out.push(format!("repost detection NOT working for this label: {:?} (post {}): the reposter will not be credited", ctx.chars().take(60).collect::<String>(), p["id"].as_str().unwrap_or("?")));
        }
    }
    out
}

/// Logs the page health: one error line per broken feature, one info line when all is well.
fn log_page_health(json: &str, kind: BrowserKind, scrolls: u32) {
    let problems = page_health_problems(json, kind, scrolls);
    for p in &problems {
        error!("{p}");
    }
    if let Ok(v) = serde_json::from_str::<Value>(json) {
        if v["status"].as_str() == Some("ok") {
            let posts = v["posts"].as_array().map(Vec::len).unwrap_or(0);
            let reposts = v["posts"].as_array().map(|a| a.iter().filter(|p| repost_label(p["context"].as_str().unwrap_or("")).is_some()).count()).unwrap_or(0);
            let ads = v["posts"].as_array().map(|a| a.iter().filter(|p| p["promoted"].as_bool() == Some(true)).count()).unwrap_or(0);
            info!(posts, reposts, ads, scroll_steps = v["scroll"]["steps"].as_u64().unwrap_or(0), scrolled_px = v["scroll"]["maxY"].as_u64().unwrap_or(0), features_ok = problems.is_empty(), "For you page read");
        }
    }
}

struct Cdp {
    ws: Ws,
    next_id: u64,
    events: Vec<String>,
    request_hosts: HashMap<String, String>,
    diagnostics: Vec<String>,
}

impl Cdp {
    async fn call(&mut self, method: &str, params: Value, session: Option<&str>, to: Duration) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.ws.send(Message::Text(msg.to_string())).await?;
        let deadline = Instant::now() + to;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let m = timeout(left, self.ws.next())
                .await
                .map_err(|_| anyhow!("CDP timeout waiting for {method}"))?
                .ok_or_else(|| anyhow!("CDP socket closed"))??;
            if let Message::Text(t) = m {
                let v: Value = serde_json::from_str(&t)?;
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    if let Some(e) = v.get("error") {
                        bail!("CDP {method} error: {e}");
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
                self.capture_event(&v);
            }
        }
    }

    fn capture_event(&mut self, v: &Value) {
        let Some(method) = v.get("method").and_then(Value::as_str) else { return };
        match method {
            "Page.loadEventFired" | "Page.frameStoppedLoading" => {
                if self.events.len() < 64 && !self.events.iter().any(|e| e == method) {
                    self.events.push(method.to_string());
                }
            }
            "Network.requestWillBeSent" => {
                let id = v.pointer("/params/requestId").and_then(Value::as_str);
                let url = v.pointer("/params/request/url").and_then(Value::as_str);
                if let (Some(id), Some(url)) = (id, url) {
                    let host = reqwest::Url::parse(url)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_string))
                        .unwrap_or_else(|| "unknown-host".to_string());
                    self.request_hosts.insert(id.to_string(), host);
                }
            }
            "Network.responseReceived" => {
                let status = v.pointer("/params/response/status").and_then(Value::as_u64).unwrap_or(0);
                if status >= 400 {
                    let url = v.pointer("/params/response/url").and_then(Value::as_str).unwrap_or("");
                    let host = reqwest::Url::parse(url)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_string))
                        .unwrap_or_else(|| "unknown-host".to_string());
                    let kind = v.pointer("/params/type").and_then(Value::as_str).unwrap_or("resource");
                    self.push_diagnostic(format!("HTTP {status} from {host} ({kind})"));
                }
            }
            "Network.loadingFailed" => {
                let id = v.pointer("/params/requestId").and_then(Value::as_str).unwrap_or("");
                let host = self.request_hosts.get(id).cloned().unwrap_or_else(|| "unknown-host".to_string());
                let error = v.pointer("/params/errorText").and_then(Value::as_str).unwrap_or("network error");
                let blocked = v.pointer("/params/blockedReason").and_then(Value::as_str);
                let suffix = blocked.map(|b| format!(", blocked={b}")).unwrap_or_default();
                self.push_diagnostic(format!("request failed for {host}: {error}{suffix}"));
            }
            "Runtime.exceptionThrown" => {
                let text = v.pointer("/params/exceptionDetails/text").and_then(Value::as_str).unwrap_or("JavaScript exception");
                let url = v.pointer("/params/exceptionDetails/exceptionDetails/stackTrace/callFrames/0/url")
                    .and_then(Value::as_str)
                    .or_else(|| v.pointer("/params/exceptionDetails/stackTrace/callFrames/0/url").and_then(Value::as_str))
                    .unwrap_or("");
                let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| "page".to_string());
                self.push_diagnostic(format!("JavaScript exception on {host}: {}", text.chars().take(120).collect::<String>()));
            }
            "Runtime.consoleAPICalled" => {
                if v.pointer("/params/type").and_then(Value::as_str) == Some("error") {
                    let url = v.pointer("/params/stackTrace/callFrames/0/url").and_then(Value::as_str).unwrap_or("");
                    let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| "page".to_string());
                    self.push_diagnostic(format!("console.error from {host}"));
                }
            }
            "Log.entryAdded" => {
                let level = v.pointer("/params/entry/level").and_then(Value::as_str).unwrap_or("");
                if level == "error" || level == "warning" {
                    let url = v.pointer("/params/entry/url").and_then(Value::as_str).unwrap_or("");
                    let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| "browser".to_string());
                    self.push_diagnostic(format!("browser log {level} from {host}"));
                }
            }
            _ => {}
        }
    }

    fn push_diagnostic(&mut self, message: String) {
        if self.diagnostics.len() < 32 && !self.diagnostics.contains(&message) {
            self.diagnostics.push(message);
        }
    }

    /// Returns true if the event was seen before the timeout.
    async fn wait_event(&mut self, names: &[&str], to: Duration) -> bool {
        if self.events.iter().any(|e| names.contains(&e.as_str())) {
            return true;
        }
        let deadline = Instant::now() + to;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(Some(Ok(m))) = timeout(left, self.ws.next()).await else { return false };
            if let Message::Text(t) = m {
                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    let matched = v.get("method").and_then(Value::as_str).is_some_and(|m| names.contains(&m));
                    self.capture_event(&v);
                    if matched {
                        return true;
                    }
                }
            }
        }
    }
}

pub struct Browser {
    s: BrowserSettings,
    child: Option<Child>,
    cdp: Option<Cdp>,
    /// True while a fetch is running. If the fetch future is dropped from outside (the scheduler's safety
    /// timeout, a shutdown), this stays true, so the next fetch knows a page may still be open.
    in_flight: bool,
    /// Chromium only: a fresh profile folder per browser start (a stale lock left by a killed Chrome
    /// would otherwise make every later start exit at once). Removed again on shutdown.
    profile: Option<std::path::PathBuf>,
}

impl Browser {
    pub fn new(s: BrowserSettings) -> Self {
        Self { s, child: None, cdp: None, in_flight: false, profile: None }
    }

    fn command(&self, profile: Option<&std::path::Path>) -> Command {
        let mut cmd = Command::new(&self.s.bin);
        match self.s.kind {
            BrowserKind::Lightpanda => {
                cmd.arg("serve")
                    .arg("--host")
                    .arg("127.0.0.1")
                    .arg("--port")
                    .arg(self.s.port.to_string())
                    // X's current web app relies on dedicated workers and embedded frames.
                    // Lightpanda disables both resource types by default; enable them for timeline hydration.
                    .args(["--load-resources", "worker", "--load-resources", "iframe"]);
            }
            BrowserKind::Chromium => {
                // chrome-headless-shell is always headless and may not know --headless=new
                let shell = self.s.bin.to_ascii_lowercase().contains("headless-shell") || self.s.bin.to_ascii_lowercase().contains("headless_shell");
                if !shell {
                    cmd.arg("--headless=new");
                }
                cmd.args(["--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage", "--remote-debugging-address=127.0.0.1"])
                    // look like a normal desktop window: no automation flag, real window size, English UI
                    .args(["--disable-blink-features=AutomationControlled", "--window-size=1366,900", "--lang=en-US", "--no-first-run", "--no-default-browser-check", "--mute-audio"])
                    .arg(format!("--remote-debugging-port={}", self.s.port))
                    .arg(format!("--user-data-dir={}", profile.map(|p| p.to_path_buf()).unwrap_or_else(|| std::env::temp_dir().join("xtb-chrome")).display()))
                    .arg("about:blank");
            }
        }
        cmd.args(&self.s.extra_args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::inherit()).kill_on_drop(true);
        cmd
    }

    /// Lightpanda accepts a WebSocket on the root; Chromium announces its URL at /json/version.
    async fn ws_url(&self) -> String {
        if self.s.kind == BrowserKind::Chromium {
            if let Ok(resp) = reqwest::get(format!("http://127.0.0.1:{}/json/version", self.s.port)).await {
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(u) = v["webSocketDebuggerUrl"].as_str() {
                        return u.to_string();
                    }
                }
            }
        }
        format!("ws://127.0.0.1:{}", self.s.port)
    }

    async fn ensure(&mut self) -> Result<()> {
        if let Some(c) = self.child.as_mut() {
            if c.try_wait()?.is_some() {
                warn!("browser process exited; restarting");
                self.child = None;
                self.cdp = None;
            }
        }
        if self.child.is_none() {
            if self.s.kind == BrowserKind::Chromium {
                let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                self.profile = Some(std::env::temp_dir().join(format!("xtb-chrome-{}-{nanos}", std::process::id())));
            }
            let child = self.command(self.profile.as_deref()).spawn().map_err(|e| anyhow!("cannot start browser {}: {e}", self.s.bin))?;
            info!(pid = child.id(), kind = ?self.s.kind, "browser started");
            if self.s.kind == BrowserKind::Lightpanda {
                warn!("real-user profile and human-like scrolling checks are only active with BROWSER_KIND=chromium; Lightpanda is used as it is and has not been able to run X's JavaScript in the field (see README)");
            }
            self.child = Some(child);
        }
        if self.cdp.is_none() {
            let mut last = None;
            for _ in 0..60 {
                match connect_async(self.ws_url().await).await {
                    Ok((ws, _)) => {
                        self.cdp = Some(Cdp { ws, next_id: 0, events: Vec::new(), request_hosts: HashMap::new(), diagnostics: Vec::new() });
                        return Ok(());
                    }
                    Err(e) => {
                        last = Some(e);
                        sleep(Duration::from_millis(500)).await;
                    }
                }
            }
            self.shutdown().await;
            bail!("could not connect to browser CDP: {last:?}");
        }
        Ok(())
    }

    /// Opens the For-you page and returns the posts found. Restarts the browser on any failure.
    pub async fn fetch_for_you(&mut self) -> Result<Vec<FeedItem>> {
        if self.in_flight {
            // The previous fetch was cancelled mid-flight and its page is still open; Lightpanda refuses a
            // second page ("TargetAlreadyLoaded"), so start from a clean browser.
            warn!("previous browser fetch was interrupted; restarting the browser");
            self.shutdown().await;
        }
        self.in_flight = true;
        let result = self.fetch_for_you_inner().await;
        self.in_flight = false;
        result
    }

    async fn fetch_for_you_inner(&mut self) -> Result<Vec<FeedItem>> {
        self.ensure().await?;
        let pt = self.s.page_timeout;
        // load budget + the in-page waiting/scrolling the script does
        let budget = pt + self.s.wait + Duration::from_millis(self.s.scrolls as u64 * 4000 + 9000);
        let js = script(&self.s);
        let s = self.s.clone();
        let cdp = self.cdp.as_mut().ok_or_else(|| anyhow!("no CDP connection"))?;
        let r = timeout(budget, fetch_inner(cdp, &s, &js, budget)).await;
        let json = match r {
            Ok(Ok(j)) => j,
            Ok(Err(e)) => {
                self.shutdown().await;
                return Err(e);
            }
            Err(_) => {
                self.shutdown().await;
                bail!("page load timed out after {}s", budget.as_secs());
            }
        };
        log_page_health(&json, self.s.kind, self.s.scrolls);
        parse_page(&json)
    }

    pub async fn shutdown(&mut self) {
        self.cdp = None;
        if let Some(mut c) = self.child.take() {
            let _ = c.start_kill();
            let _ = timeout(Duration::from_secs(5), c.wait()).await;
            info!("browser stopped");
        }
        if let Some(dir) = self.profile.take() {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
    }
}

async fn fetch_inner(cdp: &mut Cdp, s: &BrowserSettings, js: &str, budget: Duration) -> Result<String> {
    let step = Duration::from_secs(30).min(s.page_timeout);
    let r = cdp.call("Target.createTarget", json!({ "url": "about:blank" }), None, step).await?;
    let target = r["targetId"].as_str().ok_or_else(|| anyhow!("no targetId"))?.to_string();
    let res = navigate_and_extract(cdp, &target, s, js, step, budget).await;
    let _ = cdp.call("Target.closeTarget", json!({ "targetId": target }), None, Duration::from_secs(5)).await;
    cdp.events.clear();
    res
}

async fn navigate_and_extract(cdp: &mut Cdp, target: &str, s: &BrowserSettings, js: &str, step: Duration, budget: Duration) -> Result<String> {
    let r = cdp.call("Target.attachToTarget", json!({ "targetId": target, "flatten": true }), None, step).await?;
    let sid = r["sessionId"].as_str().ok_or_else(|| anyhow!("no sessionId"))?.to_string();
    let sess = Some(sid.as_str());
    cdp.call("Page.enable", json!({}), sess, step).await?;
    cdp.call("Network.enable", json!({}), sess, step).await?;
    cdp.call("Runtime.enable", json!({}), sess, step).await?;
    let _ = cdp.call("Log.enable", json!({}), sess, step).await;
    if s.kind == BrowserKind::Chromium {
        apply_real_user_profile(cdp, sess, step).await;
    }
    let secure = s.url.starts_with("https://");
    // The cookie values are secrets: they are never logged, and error messages below never include them.
    for (name, value, http_only) in [("auth_token", s.auth_token.as_str(), true), ("ct0", s.ct0.as_str(), false), ("lang", "en", false)] {
        let result = cdp
            .call(
                "Network.setCookie",
                json!({ "name": name, "value": value, "domain": s.cookie_domain, "path": "/", "secure": secure, "httpOnly": http_only, "sameSite": "Lax" }),
                sess,
                step,
            )
            .await
            .map_err(|_| anyhow!("browser failed to set the {name} cookie"))?;
        if result.get("success").and_then(Value::as_bool) == Some(false) {
            bail!("browser rejected the {name} cookie");
        }
    }
    cdp.events.clear();
    cdp.diagnostics.clear();
    cdp.request_hosts.clear();
    let nav = cdp.call("Page.navigate", json!({ "url": s.url }), sess, step).await?;
    if let Some(err) = nav.get("errorText").and_then(Value::as_str) {
        bail!("navigation failed: {err}");
    }
    if !cdp.wait_event(&["Page.loadEventFired", "Page.frameStoppedLoading"], s.page_timeout.min(Duration::from_secs(45))).await {
        warn!("no load event seen; extracting anyway");
    }
    let r = cdp
        .call("Runtime.evaluate", json!({ "expression": js, "returnByValue": true, "awaitPromise": true }), sess, budget)
        .await?;
    if let Some(ex) = r.get("exceptionDetails") {
        bail!("extraction script threw: {ex}");
    }
    if cdp.diagnostics.is_empty() {
        info!("X browser diagnostics: no failed HTTP responses or JavaScript console errors were captured");
    } else {
        warn!(count = cdp.diagnostics.len(), "X browser diagnostics (URLs and response bodies are intentionally omitted): {}", cdp.diagnostics.join(" | "));
    }
    r["result"]["value"].as_str().map(String::from).ok_or_else(|| anyhow!("extraction returned no string value"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(status: &str, posts: Value) -> String {
        json!({"status": status, "url": "https://x.com/home", "title": "Home / X", "posts": posts}).to_string()
    }


    /// Tiny deterministic PRNG so the fuzz tests need no extra dependency.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
            &items[(self.next() % items.len() as u64) as usize]
        }
        fn text(&mut self, tokens: &[&str], max: usize) -> String {
            let n = (self.next() % max as u64) as usize;
            let mut s = String::new();
            for _ in 0..n {
                match self.next() % 5 {
                    0 => s.push(char::from_u32((self.next() % 0x2FFF) as u32 + 0x20).unwrap_or('x')),
                    1 => s.push(*self.pick(&['é', '🎉', '\u{0}', '\n', '\r', ' ', '<', '>', '&', '"', '\'', '\\', '/', '#', '?'])),
                    _ => s.push_str(*self.pick(tokens)),
                }
            }
            s
        }
    }

    #[test]
    fn fuzz_page_parser_never_panics() {
        let mut r = Rng(7);
        let tokens = ["{", "}", "\"status\"", "\"ok\"", "\"posts\"", "[", "]", ":", ",", "\"id\"", "\"handle\"", "\"context\"", "123", "null", "true", "\"x\""];
        for _ in 0..40_000 {
            let s = r.text(&tokens, 30);
            let _ = parse_page(&s);
            let _ = repost_label(&s);
        }
        let strs = ["", "ok", "login", "x reposted", "bad name", "123", "12x", "🎉 reposted"];
        for _ in 0..20_000 {
            let f = |r: &mut Rng| -> Value {
                match r.next() % 5 {
                    0 => Value::Null,
                    1 => json!(r.next() % 99),
                    2 => json!(r.next() % 2 == 0),
                    3 => json!([1, "a"]),
                    _ => json!(*r.pick(&strs)),
                }
            };
            let v = json!({"status": "ok", "title": f(&mut r), "posts": [{"id": f(&mut r), "handle": f(&mut r), "context": f(&mut r), "promoted": f(&mut r)}, f(&mut r)]});
            let _ = parse_page(&v.to_string());
        }
    }

    #[test]
    fn parses_posts_reposts_and_skips_ads_and_garbage() {
        let j = page(
            "ok",
            json!([
                {"id":"111","handle":"NASA","context":"","promoted":false},
                {"id":"222","handle":"esa","context":"Jane Doe reposted","promoted":false},
                {"id":"333","handle":"brand","context":"","promoted":true},
                {"id":"444","handle":"bad name!","context":"","promoted":false},
                {"id":"55x","handle":"ok","context":"","promoted":false},
                {"id":"111","handle":"NASA","context":"","promoted":false},
                {"id":"666","handle":"ana","context":"Bob liked","promoted":false},
                {"handle":"nope"}
            ]),
        );
        let items = parse_page(&j).unwrap();
        assert_eq!(
            items,
            vec![
                FeedItem { handle: "NASA".into(), id: "111".into(), reposter: None },
                FeedItem { handle: "esa".into(), id: "222".into(), reposter: Some("Jane Doe".into()) },
                FeedItem { handle: "ana".into(), id: "666".into(), reposter: None },
            ]
        );
        assert!(parse_page(&page("ok", json!([]))).unwrap().is_empty());
    }

    #[test]
    fn explains_login_error_ratelimit_and_unrendered_pages() {
        for (status, needle) in [("login", "X_AUTH_TOKEN"), ("error", "Something went wrong"), ("ratelimit", "Rate limit"), ("loading", "did not render")] {
            let e = parse_page(&page(status, json!([]))).unwrap_err().to_string();
            assert!(e.contains(needle), "{status}: {e}");
        }
        assert!(parse_page("not json").is_err());
        assert!(parse_page("{}").unwrap_err().to_string().contains("did not render"));
    }

    #[test]
    fn repost_labels() {
        assert_eq!(repost_label("Jane Doe reposted").as_deref(), Some("Jane Doe"));
        assert_eq!(repost_label("  You reposted ").as_deref(), Some("You"));
        assert_eq!(repost_label("Pinned"), None);
        assert_eq!(repost_label("Bob liked"), None);
        assert_eq!(repost_label(" reposted"), None);
        assert_eq!(repost_label(&format!("{} reposted", "x".repeat(80))), None);
    }

    #[test]
    fn script_placeholders_are_all_replaced() {
        let get = |k: &str| match k {
            "TELEGRAM_BOT_TOKEN" => Some("t".to_string()),
            "FOR_YOU" => Some("true".to_string()),
            "DEFAULT_CHAT_ID" => Some("@c".to_string()),
            "X_AUTH_TOKEN" => Some("a".to_string()),
            "X_CT0" => Some("b".to_string()),
            "FOR_YOU_SCROLLS" => Some("7".to_string()),
            "FOR_YOU_WAIT_SECS" => Some("12".to_string()),
            "FOR_YOU_SELECT_TAB" => Some("false".to_string()),
            _ => None,
        };
        let cfg = crate::config::Config::from_lookup(&get, true).unwrap();
        let js = script(&cfg.for_you.unwrap().browser);
        assert!(!js.contains("__"), "unreplaced placeholder");
        assert!(js.contains("WAIT = 12000, SCROLLS = 7, PICK_TAB = false"));
    }

    #[test]
    fn real_user_agent_drops_headless_and_matches_the_engine_version() {
        let raw = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/144.0.7559.97 Safari/537.36";
        let (ua, meta) = real_user_agent(raw, "HeadlessChrome/144.0.7559.97").unwrap();
        assert!(!ua.contains("Headless") && ua.contains("Chrome/144.0.7559.97"), "{ua}");
        assert_eq!(meta["platform"], "Linux");
        assert_eq!(meta["fullVersion"], "144.0.7559.97");
        assert!(meta["brands"].to_string().contains("\"144\"") && !meta.to_string().contains("Headless"), "{meta}");
        assert!(real_user_agent("", "Chrome/144.0.1").is_none());
        assert!(real_user_agent(raw, "Lightpanda").is_none());
        assert!(real_user_agent(raw, "Chrome/x.y").is_none());
    }

    #[test]
    fn chromium_launch_looks_like_a_normal_window_and_keeps_repost_detection() {
        let get = |k: &str| match k {
            "TELEGRAM_BOT_TOKEN" => Some("t".to_string()),
            "FOR_YOU" => Some("true".to_string()),
            "DEFAULT_CHAT_ID" => Some("@c".to_string()),
            "X_AUTH_TOKEN" => Some("a".to_string()),
            "X_CT0" => Some("b".to_string()),
            "BROWSER_KIND" => Some("chromium".to_string()),
            "BROWSER_BIN" => Some("/opt/chrome-headless-shell-linux64/chrome-headless-shell".to_string()),
            _ => None,
        };
        let cfg = crate::config::Config::from_lookup(&get, true).unwrap();
        let b = Browser::new(cfg.for_you.unwrap().browser);
        let args: Vec<String> = b.command(Some(std::path::Path::new("/tmp/p"))).as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.iter().any(|a| a == "--disable-blink-features=AutomationControlled"), "{args:?}");
        assert!(args.iter().any(|a| a == "--window-size=1366,900"), "{args:?}");
        assert!(args.iter().any(|a| a == "--user-data-dir=/tmp/p"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--headless=new"), "headless-shell is always headless: {args:?}");
        // the page script still reads who reposted
        assert!(EXTRACT_JS.contains("socialContext"));
    }

    #[test]
    fn page_health_reports_each_broken_feature_and_stays_quiet_when_all_works() {
        let good = json!({"status":"ok","env":{"webdriver":false,"headlessUa":false,"ua":"Chrome","width":1366,"height":900},"scroll":{"steps":20,"maxY":3200},
            "posts":[{"id":"1","handle":"a","context":"Jane Doe reposted","promoted":false},{"id":"2","handle":"b","context":"","promoted":false}]}).to_string();
        assert!(page_health_problems(&good, BrowserKind::Chromium, 4).is_empty());

        let bad = json!({"status":"ok","env":{"webdriver":true,"headlessUa":true,"ua":"HeadlessChrome/1","width":800,"height":600},"scroll":{"steps":20,"maxY":0},
            "posts":[{"id":"3","handle":"a","context":"Jean Dupont a reposté","promoted":false},{"id":"4","handle":"b","context":"Bob retweeted","promoted":false}]}).to_string();
        let p = page_health_problems(&bad, BrowserKind::Chromium, 4).join(" | ");
        for needle in ["navigator.webdriver is true", "still says Headless", "800 px wide", "scrolling NOT working", "repost detection NOT working"] {
            assert!(p.contains(needle), "missing {needle:?} in {p}");
        }
        // Lightpanda has no profile or layout: only the repost label check applies
        let lp = page_health_problems(&bad, BrowserKind::Lightpanda, 4).join(" | ");
        assert!(!lp.contains("webdriver") && !lp.contains("scrolling") && lp.contains("repost detection"));
        assert!(page_health_problems("not json", BrowserKind::Chromium, 4).is_empty());
    }
}
