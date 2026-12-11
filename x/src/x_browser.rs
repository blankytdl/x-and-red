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

  // X is gradually replacing the old tweet test IDs with ordinary article elements and
  // urt timeline list items. Keep both layouts supported during the rollout.
  const timelineRoots = () => {
    const roots = new Set();
    qa('article[data-testid="tweet"], article').forEach(el => roots.add(el));
    qa('div[id^="urt:"] > ul > li').forEach(el => roots.add(el));
    return Array.from(roots);
  };
  const parseStatusHref = raw => {
    if (!raw) return null;
    const href = String(raw);
    let m = href.match(/\/([A-Za-z0-9_]{1,15})\/status\/(\d+)(?:[/?#]|$)/i);
    if (m) return { id: m[2], handle: m[1] };
    m = href.match(/\/status\/(\d+)(?:[/?#]|$)/i);
    return m ? { id: m[1], handle: 'i' } : null;
  };
  const statusRef = root => {
    const hrefs = [];
    // The redesigned client can put the canonical post URL on the card or its parent.
    let ancestor = root;
    for (let depth = 0; ancestor && depth < 5 && ancestor !== document.body; depth++, ancestor = ancestor.parentElement) {
      const value = ancestor.getAttribute && ancestor.getAttribute('data-href');
      if (value) hrefs.push(value);
    }
    qa('[data-href*="/status/"]', root).forEach(el => hrefs.push(el.getAttribute('data-href') || ''));
    // Prefer the timestamp permalink in the old layout, then any status link.
    const links = qa('a[href*="/status/"]', root);
    links.filter(a => q('time', a)).forEach(a => hrefs.push(a.getAttribute('href') || ''));
    links.forEach(a => hrefs.push(a.getAttribute('href') || ''));
    for (const href of hrefs) {
      const parsed = parseStatusHref(href);
      if (parsed) return parsed;
    }
    return null;
  };
  const hasTimelinePost = () => timelineRoots().some(root => statusRef(root));
  const bodyText = () => String((document.body && (document.body.innerText || document.body.textContent)) || '');
  const state = () => {
    const href = location.href || '';
    const body = bodyText();
    if (/\/i\/flow\/login|\/login(\?|$|\/)/.test(href) || q('[data-testid="loginButton"]') || q('a[href="/login"]') || q('[data-testid="login"]')) return 'login';
    if (hasTimelinePost()) return 'ok';
    if (q('[data-testid="error-detail"]') || /something went wrong/i.test(body)) return 'error';
    if (/Rate limit exceeded/i.test(body)) return 'ratelimit';
    if (q('iframe[src*="captcha" i]') || q('[data-testid*="captcha" i]') || q('input[name*="captcha" i]') ||
        /verify (that )?you('re| are) human|confirm you('re| are) not a bot|unusual activity|automated requests|security challenge/i.test(body)) return 'challenge';
    if (/account (has been )?suspended|your account is suspended/i.test(body)) return 'suspended';
    if (q('[data-testid="cookieBanner"]') || /before you continue|we use cookies|accept all cookies|cookie preferences|consent preferences/i.test(body)) return 'consent';
    return 'loading';
  };
  let maxY = 0, steps = 0;
  const track = () => { maxY = Math.max(maxY, window.scrollY || window.pageYOffset || 0); };
  const collect = () => {
    for (const card of timelineRoots()) {
      const post = statusRef(card);
      if (!post || found.has(post.id)) continue;
      const ctx = q('[data-testid="socialContext"]', card) || q('[data-testid*="socialContext"]', card);
      const promoted = !!q('[data-testid*="promoted" i], [aria-label*="Promoted" i]', card) ||
        qa('span', card).some(s => s.children.length === 0 && (s.textContent || '').trim() === 'Ad');
      found.set(post.id, {
        id: post.id,
        handle: post.handle,
        context: ctx ? (ctx.textContent || '').trim().slice(0, 120) : '',
        promoted: promoted
      });
    }
  };

  let st = 'loading';
  for (let waited = 0; waited < WAIT; waited += 500) {
    st = state();
    if (st !== 'loading') break;
    await sleep(500);
  }
  if (st === 'loading' && !bodyText().trim()) st = 'blank';
  if (st === 'ok') {
    await pause(700, 1700);
    if (PICK_TAB) {
      const fy = qa('[role="tab"], main button, main a')
        .find(t => /^for you$/i.test((t.textContent || '').trim()));
      const cls = fy ? String(fy.className || '') : '';
      const selected = fy && (fy.getAttribute('aria-selected') === 'true' ||
        fy.getAttribute('aria-current') === 'page' || fy.getAttribute('data-state') === 'active' ||
        /(^|\s)(active|selected)(\s|$)/i.test(cls));
      if (fy && !selected) { fy.click(); await pause(2200, 3400); }
    }
    collect();
    for (let i = 0; i < SCROLLS; i++) {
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
      await pause(1100, 2400);
      collect();
      if (Math.random() < 0.15) { by(-Math.round(vh * rnd(0.1, 0.3))); await pause(500, 1200); }
    }
  }
  const nav = window.navigator || {};
  const legacyCount = qa('article[data-testid="tweet"]').length;
  const articleCount = qa('article').length;
  const timelineItemCount = qa('div[id^="urt:"] > ul > li').length;
  const env = { webdriver: nav.webdriver === true, headlessUa: /Headless/i.test(nav.userAgent || ''), ua: String(nav.userAgent || '').slice(0, 140), width: window.innerWidth || 0, height: window.innerHeight || 0, lang: nav.language || '' };
  const signals = {
    tweetCount: legacyCount || articleCount || timelineItemCount,
    legacyTweetCount: legacyCount,
    articleCount: articleCount,
    timelineItemCount: timelineItemCount,
    identifiedPostCount: found.size,
    selectorMode: legacyCount ? 'legacy' : (articleCount || timelineItemCount ? 'redesigned-or-mixed' : 'none'),
    loginControl: !!(q('[data-testid="loginButton"]') || q('a[href="/login"]') || q('[data-testid="login"]')),
    challengeMarker: !!(q('iframe[src*="captcha" i]') || q('[data-testid*="captcha" i]') || q('input[name*="captcha" i]')),
    consentMarker: !!q('[data-testid="cookieBanner"]'),
    errorDetail: !!q('[data-testid="error-detail"]'),
    bodyTextChars: bodyText().length
  };
  return JSON.stringify({ status: st, source: 'dom', url: location.href || '', title: document.title || '', env: env, signals: signals, scroll: { steps: steps, maxY: Math.round(maxY) }, posts: Array.from(found.values()) });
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

/// Extracts visible tweet IDs and author handles from X's successful HomeTimeline GraphQL response.
/// It deliberately stops at each top-level tweet_results node so quoted tweets are not forwarded
/// as separate timeline posts. Promoted entries are excluded; post contents are never logged.
fn parse_home_timeline_api(raw: &str) -> Vec<FeedItem> {
    fn tweet_object(mut value: &Value) -> &Value {
        for _ in 0..8 {
            if let Some(tweet) = value.get("tweet").filter(|v| v.is_object()) {
                value = tweet;
            } else if let Some(result) = value.get("result").filter(|v| v.is_object()) {
                value = result;
            } else {
                break;
            }
        }
        value
    }

    fn first_string<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
        values.into_iter().flatten().find(|s| !s.is_empty())
    }

    fn find_string_field<'a>(value: &'a Value, field: &str, depth: usize) -> Option<&'a str> {
        if depth > 24 { return None; }
        match value {
            Value::Object(map) => {
                if let Some(s) = map.get(field).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    return Some(s);
                }
                for (key, child) in map {
                    // A quote or retweet's nested original is not the top-level timeline author/id.
                    if matches!(key.as_str(), "quoted_status_result" | "quoted_tweet_results" |
                        "quoted_status" | "quotedStatus" | "retweeted_status_result" | "retweeted_status") {
                        continue;
                    }
                    // Do not mistake the author's own user ID for the tweet ID.
                    if field == "rest_id" && matches!(key.as_str(), "user_results" | "user") {
                        continue;
                    }
                    if let Some(found) = find_string_field(child, field, depth + 1) {
                        return Some(found);
                    }
                }
            }
            Value::Array(items) => {
                for child in items.iter().take(100) {
                    if let Some(found) = find_string_field(child, field, depth + 1) {
                        return Some(found);
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn entry_tweet_id(entry_id: Option<&str>) -> Option<String> {
        let suffix = entry_id?.rsplit("tweet-").next()?;
        let digits: String = suffix.chars().take_while(|c| c.is_ascii_digit()).collect();
        (digits.len() >= 5).then_some(digits)
    }

    fn id_and_handle(tweet_results: &Value, entry_id: Option<&str>) -> Option<(String, String)> {
        let root = tweet_results.get("result").unwrap_or(tweet_results);
        let tweet = tweet_object(root);
        let id = first_string([
            tweet.get("rest_id").and_then(Value::as_str),
            tweet.pointer("/legacy/id_str").and_then(Value::as_str),
            tweet.get("id_str").and_then(Value::as_str),
            find_string_field(tweet, "rest_id", 0),
            find_string_field(tweet, "id_str", 0),
        ]).map(str::to_string).or_else(|| entry_tweet_id(entry_id))?;

        let user_scope = tweet.pointer("/core/user_results")
            .or_else(|| tweet.get("user_results"))
            .unwrap_or(tweet);
        let handle = [
            tweet.pointer("/core/user_results/result/legacy/screen_name").and_then(Value::as_str),
            tweet.pointer("/core/user_results/result/screen_name").and_then(Value::as_str),
            tweet.pointer("/core/user_results/result/core/screen_name").and_then(Value::as_str),
            tweet.pointer("/user_results/result/legacy/screen_name").and_then(Value::as_str),
            tweet.pointer("/legacy/user/screen_name").and_then(Value::as_str),
            find_string_field(user_scope, "screen_name", 0),
            find_string_field(tweet, "screen_name", 0),
        ].into_iter().flatten().find(|h| valid_handle(h)).unwrap_or("i");

        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        // X's FxEmbed endpoint uses the numeric status ID as the lookup key. "i" is the
        // canonical generic status route when the author wrapper is absent from a timeline item.
        Some((id, handle.to_string()))
    }

    fn repost_context(value: &Value) -> Option<String> {
        let text = value.get("text").and_then(Value::as_str)
            .or_else(|| value.pointer("/text/text").and_then(Value::as_str))
            .unwrap_or("");
        if let Some(label) = repost_label(text) {
            return Some(label);
        }
        let lower = text.to_ascii_lowercase();
        if !lower.contains("repost") && !lower.contains("retweeted") {
            return None;
        }
        let user = first_string([
            value.pointer("/contextualUser/username").and_then(Value::as_str),
            value.pointer("/contextualUser/screen_name").and_then(Value::as_str),
            value.pointer("/contextualUser/user_results/result/legacy/screen_name").and_then(Value::as_str),
            value.pointer("/contextualUser/user_results/result/legacy/name").and_then(Value::as_str),
        ])?;
        Some(user.to_string())
    }

    fn walk(value: &Value, promoted: bool, reposter: Option<&str>, entry_id: Option<&str>, out: &mut Vec<FeedItem>, depth: usize) {
        if depth > 48 || out.len() >= 500 {
            return;
        }
        match value {
            Value::Object(map) => {
                let current_entry_id = map.get("entryId").and_then(Value::as_str).or(entry_id);
                let entry_promoted = map.get("entryId").and_then(Value::as_str)
                    .is_some_and(|s| s.to_ascii_lowercase().contains("promoted"));
                let is_promoted = promoted || entry_promoted || map.contains_key("promotedMetadata");
                if is_promoted {
                    return;
                }

                let context = map.get("socialContext").and_then(repost_context)
                    .or_else(|| reposter.map(str::to_string));
                if let Some(tweet_results) = map.get("tweet_results") {
                    if let Some((id, handle)) = id_and_handle(tweet_results, current_entry_id) {
                        if !out.iter().any(|item| item.id == id) {
                            let reposter = context.as_deref().map(|name| {
                                if name.to_ascii_lowercase().contains("repost") {
                                    name.to_string()
                                } else {
                                    format!("{name} reposted")
                                }
                            });
                            out.push(FeedItem { handle, id, reposter });
                        }
                    }
                    // Do not recurse inside a tweet: quoted tweets are not timeline entries.
                    return;
                }
                for child in map.values() {
                    walk(child, is_promoted, context.as_deref(), current_entry_id, out, depth + 1);
                }
            }
            Value::Array(items) => {
                for child in items.iter().take(10_000) {
                    walk(child, promoted, reposter, entry_id, out, depth + 1);
                }
            }
            _ => {}
        }
    }

    if raw.len() > 8 * 1024 * 1024 {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_str::<Value>(raw) else { return Vec::new() };
    let mut out = Vec::new();
    walk(&value, false, None, None, &mut out, 0);
    out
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
        "challenge" => bail!("X is showing an anti-automation or human-verification challenge; check the account in a normal browser"),
        "consent" => bail!("X is showing a cookie or consent screen instead of the timeline"),
        "suspended" => bail!("X reports that the account is suspended"),
        "blank" => bail!("X loaded an empty page with no document text or timeline"),
        _ => bail!("the timeline did not render in time (page title {title:?}); check the page diagnosis and browser network diagnostics"),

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
        if ok && v["source"].as_str() != Some("api") && v["source"].as_str() != Some("dom+api") &&
            scrolls > 0 && v["scroll"]["maxY"].as_u64() == Some(0) {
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
        if v["status"].as_str() != Some("ok") {
            let status = v["status"].as_str().unwrap_or("unknown");
            let signals = &v["signals"];
            info!(
                status,
                title = %v["title"].as_str().unwrap_or("").chars().take(60).collect::<String>(),
                tweet_count = signals["tweetCount"].as_u64().unwrap_or(0),
                legacy_tweet_count = signals["legacyTweetCount"].as_u64().unwrap_or(0),
                article_count = signals["articleCount"].as_u64().unwrap_or(0),
                timeline_item_count = signals["timelineItemCount"].as_u64().unwrap_or(0),
                identified_post_count = signals["identifiedPostCount"].as_u64().unwrap_or(0),
                selector_mode = signals["selectorMode"].as_str().unwrap_or("unknown"),
                login_control = signals["loginControl"].as_bool().unwrap_or(false),
                challenge_marker = signals["challengeMarker"].as_bool().unwrap_or(false),
                consent_marker = signals["consentMarker"].as_bool().unwrap_or(false),
                error_detail = signals["errorDetail"].as_bool().unwrap_or(false),
                body_text_chars = signals["bodyTextChars"].as_u64().unwrap_or(0),
                "X page diagnosis (page content is not logged)"
            );
        }
        if v["status"].as_str() == Some("ok") {
            let posts = v["posts"].as_array().map(Vec::len).unwrap_or(0);
            let reposts = v["posts"].as_array().map(|a| a.iter().filter(|p| repost_label(p["context"].as_str().unwrap_or("")).is_some()).count()).unwrap_or(0);
            let ads = v["posts"].as_array().map(|a| a.iter().filter(|p| p["promoted"].as_bool() == Some(true)).count()).unwrap_or(0);
            info!(
                posts, reposts, ads,
                source = v["source"].as_str().unwrap_or("unknown"),
                selector_mode = v["signals"]["selectorMode"].as_str().unwrap_or("unknown"),
                identified_dom_posts = v["signals"]["identifiedPostCount"].as_u64().unwrap_or(0),
                scroll_steps = v["scroll"]["steps"].as_u64().unwrap_or(0),
                scrolled_px = v["scroll"]["maxY"].as_u64().unwrap_or(0),
                features_ok = problems.is_empty(),
                "For you page read"
            );
        }
    }
}

fn url_host(raw: &str) -> String {
    reqwest::Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "unknown-host".to_string())
}

/// Extract only an API operation label. Never return path IDs, handles, query strings or full URLs.
fn api_route_label(raw: &str) -> String {
    let Ok(url) = reqwest::Url::parse(raw) else { return "unknown-operation".to_string() };
    let parts: Vec<&str> = url.path_segments().map(|s| s.collect()).unwrap_or_default();
    if let Some(i) = parts.iter().position(|p| *p == "graphql") {
        if let Some(op) = parts.get(i + 2) {
            if !op.is_empty() && op.len() <= 64 && op.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return format!("graphql:{op}");
            }
        }
    }
    if let Some(last) = parts.last() {
        if last.ends_with(".json") && last.len() <= 64 &&
            last.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) {
            return last.to_string();
        }
    }
    "api-endpoint".to_string()
}

/// X has used multiple operation names across the Home / For You clients.
/// Keep the classifier narrow enough to avoid treating search and profile queries as feed responses.
fn is_home_timeline_route(route: &str) -> bool {
    if route == "timeline.json" {
        return true;
    }
    let Some(operation) = route.strip_prefix("graphql:") else { return false };
    let name = operation.to_ascii_lowercase();
    (name.contains("home") && name.contains("timeline")) ||
        name.contains("foryou") || name.contains("for_you")
}

/// API error messages are reduced to fixed categories; response text is never logged.
fn safe_api_error_category(raw: &str) -> &'static str {
    let s = raw.to_ascii_lowercase();
    if s.contains("auth") || s.contains("credential") || s.contains("not logged in") { "authentication error" }
    else if s.contains("rate limit") || s.contains("too many requests") { "rate-limit error" }
    else if s.contains("forbidden") || s.contains("not permitted") { "permission error" }
    else if s.contains("suspend") { "account restriction" }
    else if s.contains("not found") { "not-found error" }
    else if s.contains("temporarily unavailable") || s.contains("try again") { "temporary server error" }
    else if s.contains("internal server") { "server error" }
    else if s.trim().is_empty() { "unspecified API error" }
    else { "other API error" }
}

/// Summarize a successful X JSON response without emitting user content, IDs or raw error messages.
fn api_json_shape_summary(raw: &str) -> String {
    if raw.len() > 2 * 1024 * 1024 {
        return format!("JSON body too large to inspect ({} bytes)", raw.len());
    }
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return format!("body is not parseable JSON ({} bytes)", raw.len());
    };
    #[derive(Default)]
    struct Shape {
        nodes: usize,
        instruction_arrays: usize,
        instructions: usize,
        entry_arrays: usize,
        entries: usize,
        tweet_result_nodes: usize,
        errors: usize,
        error_categories: Vec<&'static str>,
    }
    fn walk(v: &Value, depth: usize, shape: &mut Shape) {
        if depth > 32 || shape.nodes >= 50_000 { return; }
        shape.nodes += 1;
        match v {
            Value::Object(map) => for (key, child) in map {
                match key.as_str() {
                    "instructions" => if let Some(a) = child.as_array() {
                        shape.instruction_arrays += 1;
                        shape.instructions += a.len();
                    },
                    "entries" => if let Some(a) = child.as_array() {
                        shape.entry_arrays += 1;
                        shape.entries += a.len();
                    },
                    "tweet_results" => {
                        if child.is_object() { shape.tweet_result_nodes += 1; }
                    },
                    "errors" => if let Some(a) = child.as_array() {
                        shape.errors += a.len();
                        for e in a.iter().take(8) {
                            let message = e["message"].as_str().unwrap_or("");
                            let category = safe_api_error_category(message);
                            if !shape.error_categories.contains(&category) {
                                shape.error_categories.push(category);
                            }
                        }
                    },
                    _ => {}
                }
                walk(child, depth + 1, shape);
            },
            Value::Array(items) => for item in items.iter().take(10_000) { walk(item, depth + 1, shape); },
            _ => {}
        }
    }
    let mut shape = Shape::default();
    walk(&value, 0, &mut shape);
    let root = value.as_object().map(|m| {
        ["data", "errors", "globalObjects", "timeline"]
            .into_iter().filter(|k| m.contains_key(*k)).collect::<Vec<_>>().join(",")
    }).unwrap_or_default();
    let categories = if shape.error_categories.is_empty() { "none".to_string() } else { shape.error_categories.join(",") };
    format!(
        "JSON parsed=true root_keys=[{root}] errors={} error_categories=[{categories}] instruction_arrays={} instructions={} entry_arrays={} entries={} tweet_result_nodes={}",
        shape.errors, shape.instruction_arrays, shape.instructions, shape.entry_arrays, shape.entries, shape.tweet_result_nodes
    )
}

/// Reduce browser-supplied error text to a short allow-listed category. Raw console text can
/// contain page data, so it is never copied into diagnostics.
fn safe_error_category(raw: &str) -> &'static str {
    let s = raw.to_ascii_lowercase();
    if s.contains("typeerror") { "TypeError" }
    else if s.contains("referenceerror") { "ReferenceError" }
    else if s.contains("syntaxerror") { "SyntaxError" }
    else if s.contains("networkerror") || s.contains("failed to fetch") || s.contains("load failed") { "network/fetch error" }
    else if s.contains("aborterror") { "AbortError" }
    else if s.contains("securityerror") { "SecurityError" }
    else if s.contains("chunkloaderror") { "ChunkLoadError" }
    else if s.contains("webgpu") { "WebGPU unavailable" }
    else if s.contains("not implemented") { "unsupported browser API" }
    else if s.trim().is_empty() { "unspecified JavaScript error" }
    else { "generic JavaScript error" }
}

fn safe_network_error(raw: &str) -> &'static str {
    match raw {
        "net::ERR_ABORTED" => "net::ERR_ABORTED",
        "net::ERR_BLOCKED_BY_CLIENT" => "net::ERR_BLOCKED_BY_CLIENT",
        "net::ERR_BLOCKED_BY_RESPONSE" => "net::ERR_BLOCKED_BY_RESPONSE",
        "net::ERR_NAME_NOT_RESOLVED" => "net::ERR_NAME_NOT_RESOLVED",
        "net::ERR_CONNECTION_RESET" => "net::ERR_CONNECTION_RESET",
        "net::ERR_CONNECTION_REFUSED" => "net::ERR_CONNECTION_REFUSED",
        "net::ERR_TIMED_OUT" => "net::ERR_TIMED_OUT",
        "net::ERR_INTERNET_DISCONNECTED" => "net::ERR_INTERNET_DISCONNECTED",
        "net::ERR_CERT_AUTHORITY_INVALID" => "net::ERR_CERT_AUTHORITY_INVALID",
        "net::ERR_CERT_DATE_INVALID" => "net::ERR_CERT_DATE_INVALID",
        _ => "network error (other)",
    }
}

fn cookie_presence(v: &Value) -> (bool, bool) {
    let cookies = v["cookies"].as_array().cloned().unwrap_or_default();
    let auth = cookies.iter().any(|c| c["name"].as_str() == Some("auth_token"));
    let ct0 = cookies.iter().any(|c| c["name"].as_str() == Some("ct0"));
    (auth, ct0)
}

/// Snapshot the browser process limits and currently open descriptors. Inotify limits are
/// per-user kernel limits; this reports the process's own inotify descriptors and configured caps.
fn log_process_resource_snapshot(pid: u32) {
    let base = format!("/proc/{pid}");
    let limits = std::fs::read_to_string(format!("{base}/limits")).unwrap_or_default();
    let nofile = limits.lines().find(|line| line.trim_start().starts_with("Max open files"));
    let fields: Vec<&str> = nofile.map(|line| line.split_whitespace().collect()).unwrap_or_default();
    let nofile_soft = fields.get(3).copied().unwrap_or("unknown");
    let nofile_hard = fields.get(4).copied().unwrap_or("unknown");
    let mut open_fds = 0u64;
    let mut inotify_fds = 0u64;
    if let Ok(entries) = std::fs::read_dir(format!("{base}/fd")) {
        for entry in entries.flatten() {
            open_fds += 1;
            if std::fs::read_link(entry.path()).map(|p| p.to_string_lossy().contains("inotify")).unwrap_or(false) {
                inotify_fds += 1;
            }
        }
    }
    let max_instances = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_instances")
        .unwrap_or_else(|_| "unknown".to_string()).trim().to_string();
    let max_watches = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .unwrap_or_else(|_| "unknown".to_string()).trim().to_string();
    info!(
        pid,
        open_fds,
        inotify_fds,
        nofile_soft,
        nofile_hard,
        inotify_max_user_instances = %max_instances,
        inotify_max_user_watches = %max_watches,
        "Chromium process resource snapshot"
    );
}

#[derive(Clone)]
struct RequestInfo {
    host: String,
    method: String,
    resource_type: String,
    route: String,
}

#[derive(Clone)]
struct ApiResponseInfo {
    request_id: String,
    route: String,
    method: String,
    resource_type: String,
    status: u64,
}

struct Cdp {
    ws: Ws,
    next_id: u64,
    events: Vec<String>,
    request_hosts: HashMap<String, RequestInfo>,
    api_responses: Vec<ApiResponseInfo>,
    api_summaries: Vec<String>,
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
                    let host = url_host(url);
                    if matches!(host.as_str(), "api.x.com" | "x.com" | "www.x.com" | "abs.twimg.com") && self.request_hosts.len() < 512 {
                        let method = v.pointer("/params/request/method").and_then(Value::as_str).unwrap_or("?");
                        let resource_type = v.pointer("/params/type").and_then(Value::as_str).unwrap_or("resource");
                        let route = if matches!(host.as_str(), "api.x.com" | "x.com" | "www.x.com") { api_route_label(url) } else { "resource".to_string() };
                        self.request_hosts.insert(id.to_string(), RequestInfo {
                            host,
                            method: method.to_string(),
                            resource_type: resource_type.to_string(),
                            route,
                        });
                    }
                }
            }
            "Network.responseReceived" => {
                let status = v.pointer("/params/response/status").and_then(Value::as_u64).unwrap_or(0);
                let url = v.pointer("/params/response/url").and_then(Value::as_str).unwrap_or("");
                let host = url_host(url);
                let request_id = v.pointer("/params/requestId").and_then(Value::as_str).unwrap_or("");
                let request = self.request_hosts.get(request_id);
                let request_method = request.map(|r| r.method.clone()).unwrap_or_else(|| "?".to_string());
                let resource_type = v.pointer("/params/type").and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| request.map(|r| r.resource_type.clone()))
                    .unwrap_or_else(|| "resource".to_string());
                let route = request.map(|r| r.route.clone()).unwrap_or_else(|| "unknown-operation".to_string());
                // Record X API statuses on both the legacy API host and the redesigned web-app host,
                // but do not fill diagnostics with ordinary home-page documents or static assets.
                let is_x_api_host = matches!(host.as_str(), "api.x.com" | "x.com" | "www.x.com");
                let is_x_api_request = is_x_api_host && (route.starts_with("graphql:") || route.ends_with(".json"));
                if is_x_api_request || status >= 400 {
                    self.push_diagnostic(format!("HTTP {status} {request_method} from {host} {route} ({resource_type})"));
                }
                let is_relevant_graphql = route.starts_with("graphql:");
                if is_x_api_host && (200..300).contains(&status) &&
                    request_method != "OPTIONS" && resource_type != "Preflight" &&
                    (is_home_timeline_route(&route) || is_relevant_graphql) &&
                    self.api_responses.len() < 16 &&
                    !self.api_responses.iter().any(|r| r.request_id == request_id) {
                    self.api_responses.push(ApiResponseInfo {
                        request_id: request_id.to_string(),
                        route,
                        method: request_method,
                        resource_type,
                        status,
                    });
                }
            }
            "Network.loadingFailed" => {
                let id = v.pointer("/params/requestId").and_then(Value::as_str).unwrap_or("");
                let request = self.request_hosts.get(id);
                let host = request.map(|r| r.host.clone()).unwrap_or_else(|| "unknown-host".to_string());
                let request_method = request.map(|r| r.method.clone()).unwrap_or_else(|| "?".to_string());
                let resource_type = request.map(|r| r.resource_type.clone()).unwrap_or_else(|| "resource".to_string());
                let route = request.map(|r| r.route.clone()).unwrap_or_else(|| "unknown-operation".to_string());
                let raw_error = v.pointer("/params/errorText").and_then(Value::as_str).unwrap_or("");
                let error = safe_network_error(raw_error);
                let canceled = v.pointer("/params/canceled").and_then(Value::as_bool).unwrap_or(false);
                let blocked = v.pointer("/params/blockedReason").and_then(Value::as_str);
                if host == "api.x.com" || host == "x.com" || blocked.is_some() {
                    let suffix = blocked.map(|b| format!(", blocked={b}")).unwrap_or_default();
                    self.push_diagnostic(format!("request failed for {host} {request_method} {route} ({resource_type}): {error}, canceled={canceled}{suffix}"));
                }
            }
            "Runtime.exceptionThrown" => {
                let details = &v["params"]["exceptionDetails"];
                let raw = details["exception"]["description"].as_str()
                    .or_else(|| details["text"].as_str()).unwrap_or("");
                let frame = details["stackTrace"]["callFrames"].as_array().and_then(|a| a.first());
                let host = frame.and_then(|f| f["url"].as_str()).map(url_host).unwrap_or_else(|| "page".to_string());
                let line = frame.and_then(|f| f["lineNumber"].as_u64()).map(|n| n + 1);
                let category = safe_error_category(raw);
                self.push_diagnostic(format!("JavaScript exception on {host} ({category}){}", line.map(|n| format!(" line={n}")).unwrap_or_default()));
            }
            "Runtime.consoleAPICalled" => {
                if v.pointer("/params/type").and_then(Value::as_str) == Some("error") {
                    let args = v.pointer("/params/args").and_then(Value::as_array).cloned().unwrap_or_default();
                    let raw = args.iter().filter_map(|a| a["value"].as_str().or_else(|| a["description"].as_str()))
                        .collect::<Vec<_>>().join(" ");
                    let frame = v.pointer("/params/stackTrace/callFrames").and_then(Value::as_array).and_then(|a| a.first());
                    let host = frame.and_then(|f| f["url"].as_str()).map(url_host).unwrap_or_else(|| "page".to_string());
                    let line = frame.and_then(|f| f["lineNumber"].as_u64()).map(|n| n + 1);
                    let category = safe_error_category(&raw);
                    self.push_diagnostic(format!("console.error on {host} ({category}){}", line.map(|n| format!(" line={n}")).unwrap_or_default()));
                }
            }
            "Log.entryAdded" => {
                let level = v.pointer("/params/entry/level").and_then(Value::as_str).unwrap_or("");
                if level == "error" || level == "warning" {
                    let entry = &v["params"]["entry"];
                    let raw_url = entry["url"].as_str().unwrap_or("");
                    let host = url_host(raw_url);
                    let source = if host == "abs.twimg.com" {
                        reqwest::Url::parse(raw_url).ok().and_then(|u| {
                            u.path_segments().and_then(|mut s| s.next_back()).map(|name| {
                                if name.len() <= 80 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
                                    format!("abs.twimg.com/{name}")
                                } else { "abs.twimg.com/script".to_string() }
                            })
                        }).unwrap_or_else(|| host.clone())
                    } else { host.clone() };
                    let line = entry["lineNumber"].as_u64().map(|n| n + 1);
                    let category = safe_error_category(entry["text"].as_str().unwrap_or(""));
                    self.push_diagnostic(format!("browser log {level} on {source} ({category}){}", line.map(|n| format!(" line={n}")).unwrap_or_default()));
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

    fn push_api_summary(&mut self, message: String) {
        // Keep API payload summaries separate: ordinary network events can fill the 32-item
        // diagnostic budget before response bodies are inspected.
        if self.api_summaries.len() < 12 && !self.api_summaries.contains(&message) {
            self.api_summaries.push(message);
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
                        self.cdp = Some(Cdp { ws, next_id: 0, events: Vec::new(), request_hosts: HashMap::new(), api_responses: Vec::new(), api_summaries: Vec::new(), diagnostics: Vec::new() });
                        if self.s.kind == BrowserKind::Chromium {
                            if let Some(pid) = self.child.as_ref().and_then(Child::id) {
                                log_process_resource_snapshot(pid);
                            }
                        }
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
    match cdp.call("Network.getCookies", json!({ "urls": [s.url] }), sess, step).await {
        Ok(cookie_result) => {
            let (auth_present, ct0_present) = cookie_presence(&cookie_result);
            info!(
                auth_token_present = auth_present,
                ct0_present,
                "X session cookie check (cookie values are never logged)"
            );
            if !auth_present {
                cdp.push_diagnostic("cookie check: auth_token not visible for configured X URL".to_string());
            }
            if !ct0_present {
                cdp.push_diagnostic("cookie check: ct0 not visible for configured X URL".to_string());
            }
        }
        Err(_) => warn!("X session cookie presence check unavailable; cookie values remain hidden"),
    }
    cdp.events.clear();
    cdp.diagnostics.clear();
    cdp.request_hosts.clear();
    cdp.api_responses.clear();
    cdp.api_summaries.clear();
    let nav = cdp.call("Page.navigate", json!({ "url": s.url }), sess, step).await?;
    if let Some(err) = nav.get("errorText").and_then(Value::as_str) {
        bail!("navigation failed: {err}");
    }
    if !cdp.wait_event(&["Page.loadEventFired", "Page.frameStoppedLoading"], s.page_timeout.min(Duration::from_secs(45))).await {
        warn!("no load event seen; extracting anyway");
    }
    let mut r = cdp
        .call("Runtime.evaluate", json!({ "expression": js, "returnByValue": true, "awaitPromise": true }), sess, budget)
        .await?;
    let mut api_posts: Vec<FeedItem> = Vec::new();
    let mut responses = cdp.api_responses.clone();
    // Inspect the two actual home-feed endpoints first; unrelated GraphQL calls often arrive
    // earlier during X's startup and must not consume the limited response-body inspection budget.
    responses.sort_by_key(|r| {
        if r.route == "timeline.json" { 0 }
        else if is_home_timeline_route(&r.route) { 1 }
        else { 2 }
    });
    for response in responses.into_iter().take(8) {
        let body_result = cdp.call(
            "Network.getResponseBody",
            json!({ "requestId": response.request_id }),
            sess,
            Duration::from_secs(5),
        ).await;
        let summary = match body_result {
            Ok(body) => {
                let raw = body["body"].as_str().unwrap_or("");
                let bytes = if body["base64Encoded"].as_bool() == Some(true) {
                    use base64::Engine as _;
                    match base64::engine::general_purpose::STANDARD.decode(raw) {
                        Ok(decoded) => decoded,
                        Err(_) => Vec::new(),
                    }
                } else { raw.as_bytes().to_vec() };
                match String::from_utf8(bytes) {
                    Ok(text) => {
                        if is_home_timeline_route(&response.route) {
                            let extracted = parse_home_timeline_api(&text);
                            for item in extracted {
                                if !api_posts.iter().any(|existing| existing.id == item.id) {
                                    api_posts.push(item);
                                }
                            }
                        }
                        api_json_shape_summary(&text)
                    }
                    Err(_) => "response body is not UTF-8 JSON".to_string(),
                }
            }
            Err(_) => "response body unavailable from browser".to_string(),
        };
        cdp.push_api_summary(format!(
            "{} {} {} status={}: {}",
            response.route, response.method, response.resource_type, response.status, summary
        ));
    }
    info!(api_posts = api_posts.len(), "X HomeTimeline parser result (only post count is logged)");
    if !api_posts.is_empty() {
        if let Some(page_json) = r.pointer("/result/value").and_then(Value::as_str) {
            if let Ok(mut page) = serde_json::from_str::<Value>(page_json) {
                let original_status = page["status"].as_str().unwrap_or("loading").to_string();
                let mut merged: Vec<Value> = page["posts"].as_array().cloned().unwrap_or_default();
                for item in &api_posts {
                    if !merged.iter().any(|p| p["id"].as_str() == Some(item.id.as_str())) {
                        merged.push(json!({
                            "id": item.id,
                            "handle": item.handle,
                            "context": item.reposter.as_deref().unwrap_or(""),
                            "promoted": false
                        }));
                    }
                }
                if !merged.is_empty() && matches!(original_status.as_str(), "loading" | "blank" | "ok") {
                    page["status"] = json!("ok");
                    page["source"] = json!(if original_status == "ok" { "dom+api" } else { "api" });
                    page["posts"] = Value::Array(merged);
                    if page["signals"].is_object() {
                        page["signals"]["apiTweetCount"] = json!(api_posts.len());
                    }
                    r["result"]["value"] = Value::String(page.to_string());
                    info!(api_posts = api_posts.len(), posts_total = page["posts"].as_array().map(Vec::len).unwrap_or(0),
                        "X home timeline recovered from API response");
                }
            }
        }
    }
    if !cdp.api_summaries.is_empty() {
        warn!(
            count = cdp.api_summaries.len(),
            "X API response summaries (payload content, IDs and raw errors are never logged): {}",
            cdp.api_summaries.join(" | ")
        );
    }
    if cdp.diagnostics.is_empty() {
        info!("X browser diagnostics: no failed HTTP responses or JavaScript console errors were captured");
    } else {
        warn!(count = cdp.diagnostics.len(), "X browser diagnostics (cookies, URLs, paths, response bodies, and raw console text are intentionally omitted): {}", cdp.diagnostics.join(" | "));
    }
    if let Some(ex) = r.get("exceptionDetails") {
        let details = &ex["exception"];
        let raw = details["description"].as_str().or_else(|| ex["text"].as_str()).unwrap_or("");
        bail!("extraction script threw ({})", safe_error_category(raw));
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
        for (status, needle) in [
            ("login", "X_AUTH_TOKEN"),
            ("error", "Something went wrong"),
            ("ratelimit", "Rate limit"),
            ("challenge", "verification challenge"),
            ("consent", "consent screen"),
            ("suspended", "account is suspended"),
            ("blank", "empty page"),
            ("loading", "did not render"),
        ] {
            let e = parse_page(&page(status, json!([]))).unwrap_err().to_string();
            assert!(e.contains(needle), "{status}: {e}");
        }
        assert!(parse_page("not json").is_err());
        assert!(parse_page("{}").unwrap_err().to_string().contains("did not render"));
    }

    #[test]
    fn parses_home_timeline_graphql_posts_without_quotes_or_promoted_items() {
        let raw = json!({
            "data": {"home": {"home_timeline_urt": {"instructions": [{
                "entries": [
                    {
                        "entryId": "tweet-111",
                        "content": {
                            "socialContext": {"text": "Jane Doe reposted"},
                            "itemContent": {"tweet_results": {"result": {
                                "rest_id": "111",
                                "core": {"user_results": {"result": {"legacy": {"screen_name": "NASA"}}}},
                                "quoted_status_result": {"result": {
                                    "rest_id": "999",
                                    "core": {"user_results": {"result": {"legacy": {"screen_name": "QuotedUser"}}}}
                                }}
                            }}}
                        }
                    },
                    {
                        "entryId": "promoted-tweet-222",
                        "promotedMetadata": {},
                        "content": {"itemContent": {"tweet_results": {"result": {
                            "rest_id": "222",
                            "core": {"user_results": {"result": {"legacy": {"screen_name": "AdAccount"}}}}
                        }}}}
                    },
                    {
                        "entryId": "tweet-333",
                        "content": {"itemContent": {"tweet_results": {"result": {
                            "rest_id": "333",
                            "core": {"user_results": {"result": {"legacy": {"screen_name": "esa"}}}}
                        }}}}
                    }
                ]
            }]}}}
        }).to_string();

        let items = parse_home_timeline_api(&raw);
        assert_eq!(items, vec![
            FeedItem { handle: "NASA".into(), id: "111".into(), reposter: Some("Jane Doe reposted".into()) },
            FeedItem { handle: "esa".into(), id: "333".into(), reposter: None },
        ]);
    }

    #[test]
    fn parses_wrapped_home_timeline_tweets_with_entry_id_and_nested_user() {
        let raw = json!({
            "data": {"home": {"home_timeline_urt": {"instructions": [{
                "entries": [{
                    "entryId": "home-conversation-1234567890123456789-tweet-1234567890123456789",
                    "content": {"itemContent": {"tweet_results": {"result": {
                        "__typename": "TweetWithVisibilityResults",
                        "tweet": {
                            "__typename": "Tweet",
                            "legacy": {"full_text": "private text"},
                            "core": {"user_results": {"result": {
                                "__typename": "User",
                                "profile": {"screen_name": "WrappedUser"}
                            }}}
                        }
                    }}}}
                }]
            }]}}}
        }).to_string();
        let items = parse_home_timeline_api(&raw);
        assert_eq!(items, vec![FeedItem {
            handle: "WrappedUser".into(),
            id: "1234567890123456789".into(),
            reposter: None,
        }]);
    }

    #[test]
    fn home_timeline_uses_generic_handle_when_author_wrapper_is_missing() {
        let raw = json!({
            "data": {"home": {"home_timeline_urt": {"instructions": [{
                "entries": [{
                    "entryId": "tweet-1234567890123456789",
                    "content": {"itemContent": {"tweet_results": {"result": {
                        "__typename": "TweetWithVisibilityResults",
                        "tweet": {"legacy": {"full_text": "private text"}}
                    }}}}
                }]
            }]}}}
        }).to_string();
        assert_eq!(parse_home_timeline_api(&raw), vec![FeedItem {
            handle: "i".into(),
            id: "1234567890123456789".into(),
            reposter: None,
        }]);
    }

    #[test]
    fn extraction_script_supports_legacy_and_redesigned_x_timeline_dom() {
        assert!(EXTRACT_JS.contains(r#"article[data-testid="tweet"]"#));
        assert!(EXTRACT_JS.contains(r#"div[id^="urt:"] > ul > li"#));
        assert!(EXTRACT_JS.contains(r#"[data-href*="/status/"]"#));
        assert!(EXTRACT_JS.contains(r#"qa('article[data-testid="tweet"], article')"#));
        assert!(EXTRACT_JS.contains("identifiedPostCount"));
    }

    #[test]
    fn redesigned_graphql_home_timeline_routes_are_recognized() {
        assert_eq!(
            api_route_label("https://x.com/graphql/NEWQUERYID/HomeTimeline?variables=private"),
            "graphql:HomeTimeline"
        );
        assert_eq!(
            api_route_label("https://www.x.com/graphql/NEWQUERYID/ForYouTimeline?variables=private"),
            "graphql:ForYouTimeline"
        );
        assert!(is_home_timeline_route("graphql:HomeTimeline"));
        assert!(is_home_timeline_route("graphql:HomeLatestTimeline"));
        assert!(is_home_timeline_route("graphql:ForYouTimeline"));
        assert!(!is_home_timeline_route("graphql:SearchTimeline"));
        assert!(!is_home_timeline_route("graphql:UserByScreenName"));
    }

    #[test]
    fn api_route_labels_never_include_ids_or_query_strings() {
        assert_eq!(
            api_route_label("https://api.x.com/i/api/graphql/0123456789abcdef/HomeTimeline?variables=private"),
            "graphql:HomeTimeline"
        );
        assert_eq!(
            api_route_label("https://api.x.com/1.1/search/tweets.json?q=private"),
            "tweets.json"
        );
        assert_eq!(
            api_route_label("https://api.x.com/1.1/statuses/show/123456789"),
            "api-endpoint"
        );
    }

    #[test]
    fn api_json_summary_reports_only_structure_and_error_categories() {
        let raw = json!({
            "data": {"home": {"home_timeline_urt": {"instructions": [
                {"type":"TimelineAddEntries","entries":[
                    {"entryId":"tweet-SECRET-ID","content":{"itemContent":{"tweet_results":{"result":{"legacy":{"full_text":"PRIVATE POST TEXT"}}}}}}
                ]}
            ]}}},
            "errors": [{"message":"Could not authenticate you. secret-token-value"}]
        }).to_string();
        let summary = api_json_shape_summary(&raw);
        assert!(summary.contains("errors=1"), "{summary}");
        assert!(summary.contains("instructions=1"), "{summary}");
        assert!(summary.contains("entries=1"), "{summary}");
        assert!(summary.contains("tweet_result_nodes=1"), "{summary}");
        assert!(summary.contains("authentication error"), "{summary}");
        assert!(!summary.contains("PRIVATE POST TEXT"), "{summary}");
        assert!(!summary.contains("SECRET-ID"), "{summary}");
        assert!(!summary.contains("secret-token-value"), "{summary}");
    }

    #[test]
    fn browser_diagnostics_are_redacted_to_safe_categories() {
        assert_eq!(safe_error_category("TypeError: user secret data"), "TypeError");
        assert_eq!(safe_error_category("Failed to fetch https://x.com/private/path?token=secret"), "network/fetch error");
        assert_eq!(safe_error_category("Uncaught Error: private post contents"), "generic JavaScript error");
        assert_eq!(safe_network_error("net::ERR_ABORTED"), "net::ERR_ABORTED");
        assert_eq!(safe_network_error("arbitrary server response with secret"), "network error (other)");
        let (auth, ct0) = cookie_presence(&json!({"cookies":[
            {"name":"auth_token","value":"must-not-be-logged"},
            {"name":"ct0","value":"also-secret"}
        ]}));
        assert!(auth && ct0);
        assert_eq!(cookie_presence(&json!({"cookies":[{"name":"lang","value":"en"}]})), (false, false));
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
