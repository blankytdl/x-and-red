//! Admin commands received in a private Telegram chat with the bot, authorised by `ADMIN_CODE`.
//!
//! Supported:
//!   /block @user CODE      block that user on X and stop forwarding them
//!   /unblock @user CODE    unblock them on X and forward them again
//!   /blocked CODE          list blocked X users
//!   /help                  show the command list
//!
//! Several names can be given at once (`/block @a,@b CODE`). Commands sent in groups or channels
//! are ignored on purpose: an admin code posted there would be visible to everyone.
//! The bot's own block list is always updated. When `X_AUTH_TOKEN` and `X_CT0` are configured,
//! the same block/unblock is also applied to the real X account, and any failure is reported.
//! The inline "Like @user" button under forwarded posts likes that post on the real X account.
use crate::{
    config::{norm_handle, Config},
    seen_store::BlockList,
    telegram::Telegram,
    x_api::XAccount,
};
use reqwest::Client;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::sync::Notify;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

pub const HELP: &str = "X bot admin commands (send me a private message):\n\
/block @user CODE - block on X and stop forwarding posts from that X user\n\
/unblock @user CODE - unblock on X and forward them again\n\
/blocked CODE - list blocked users\n\
/help - show this help\n\
Several users at once: /block @a,@b CODE (CODE may come before or after the usernames)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not an admin command (or unknown): stay quiet.
    Ignore,
    /// Reply without changing the block list.
    Reply(String),
    /// Reply and persist the changed block list.
    Updated(String),
}

/// What happened on the real X account for one handle.
#[derive(Debug, Clone, PartialEq, Eq)]
enum XResult {
    Done,
    /// No X login cookies configured: the bot's own block list is all there is.
    Skipped,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CallbackAction {
    Block(String),
    Like { id: String, handle: String },
}

enum Parsed {
    Ignore,
    Reply(String),
    List,
    Block(Vec<String>),
    Unblock(Vec<String>),
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn split_command(text: &str) -> Option<(String, Vec<&str>)> {
    let mut it = text.split_whitespace();
    let first = it.next()?;
    let rest = first.strip_prefix('/')?;
    let name = rest.split('@').next().unwrap_or("").to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    Some((name, it.collect()))
}

/// Constant-time comparison so a wrong code can't be guessed character by character from timing.
fn code_matches(given: &str, expected: &str) -> bool {
    let (a, b) = (given.as_bytes(), expected.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn usage(cmd: &str) -> String {
    format!("Usage: /{cmd} @username CODE")
}

/// Parses one text message into a command without touching the network or the block list.
fn parse(text: &str, admin_code: &str) -> Parsed {
    let Some((cmd, args)) = split_command(text) else {
        return Parsed::Ignore;
    };
    match cmd.as_str() {
        "help" | "start" => Parsed::Reply(HELP.to_string()),
        "blocked" | "blocklist" | "list" => {
            if args.is_empty() {
                return Parsed::Reply("Usage: /blocked CODE".to_string());
            }
            if !code_matches(args[args.len() - 1], admin_code) {
                return Parsed::Reply("Wrong admin code.".to_string());
            }
            if args.len() != 1 {
                return Parsed::Reply("Usage: /blocked CODE".to_string());
            }
            Parsed::List
        }
        "block" | "unblock" => {
            if args.is_empty() {
                return Parsed::Reply(usage(&cmd));
            }
            // The code may come before or after the usernames: /block @user CODE or /block CODE @user.
            let Some(code_pos) = args.iter().position(|a| code_matches(a, admin_code)) else {
                return Parsed::Reply("Wrong admin code.".to_string());
            };
            let names: Vec<&str> = args.iter().enumerate().filter(|(i, _)| *i != code_pos).map(|(_, a)| *a).collect();
            if names.is_empty() {
                return Parsed::Reply(usage(&cmd));
            }
            let mut handles = Vec::new();
            for raw in names {
                for part in raw.split(',') {
                    let part = part.trim();
                    if part.is_empty() {
                        continue;
                    }
                    match norm_handle(part) {
                        Ok(h) => handles.push(h),
                        Err(_) => {
                            return Parsed::Reply(
                                "Invalid X username: use 1-15 letters, digits or underscore.".to_string(),
                            )
                        }
                    }
                }
            }
            if handles.is_empty() {
                return Parsed::Reply(usage(&cmd));
            }
            if cmd == "block" {
                Parsed::Block(handles)
            } else {
                Parsed::Unblock(handles)
            }
        }
        _ => Parsed::Ignore,
    }
}

fn list_reply(blocks: &BlockList) -> String {
    let list = blocks.list();
    if list.is_empty() {
        "No blocked X users.".to_string()
    } else {
        let mut out = format!("Blocked X users ({}):", list.len());
        for h in list {
            out.push_str("\n@");
            out.push_str(&esc(&h));
        }
        out
    }
}

/// Updates the bot's block list first (so forwarding stops immediately even if X is slow or down)
/// and then asks X to block/unblock the same handle on the configured account.
async fn apply(blocks: &BlockList, x: Option<&XAccount>, handle: &str, block: bool) -> (bool, XResult) {
    let changed = if block { blocks.block(handle) } else { blocks.unblock(handle) };
    let action = if block { "block" } else { "unblock" };
    let xr = match x {
        Some(client) => {
            let res = if block { client.block(handle).await } else { client.unblock(handle).await };
            match res {
                Ok(()) => {
                    info!(handle = %handle, action, "X account updated");
                    XResult::Done
                }
                Err(e) => {
                    warn!(handle = %handle, action, error = %e, "X account update failed");
                    XResult::Failed(e.to_string())
                }
            }
        }
        None => XResult::Skipped,
    };
    (changed, xr)
}

fn block_line(handle: &str, changed: bool, x: &XResult) -> String {
    let label = format!("@{}", esc(handle));
    match x {
        XResult::Done => {
            if changed {
                format!("Blocked {label} on X and in the bot.")
            } else {
                format!("{label} was already blocked in the bot; X block confirmed.")
            }
        }
        XResult::Skipped => {
            if changed {
                format!("Blocked {label} in the bot only (set X_AUTH_TOKEN and X_CT0 to also block on X).")
            } else {
                format!("Already blocked: {label}.")
            }
        }
        XResult::Failed(e) => {
            if changed {
                format!("Blocked {label} in the bot, but the X block failed: {e}")
            } else {
                format!("Already blocked: {label}, but the X block failed: {e}")
            }
        }
    }
}

fn unblock_line(handle: &str, changed: bool, x: &XResult) -> String {
    let label = format!("@{}", esc(handle));
    match x {
        XResult::Done => {
            if changed {
                format!("Unblocked {label} on X and in the bot.")
            } else {
                format!("Removed the X block for {label} (it was not blocked in the bot).")
            }
        }
        XResult::Skipped => {
            if changed {
                format!("Unblocked {label} (bot only).")
            } else {
                format!("Not blocked: {label}.")
            }
        }
        XResult::Failed(e) => {
            if changed {
                format!("Unblocked {label} in the bot, but the X unblock failed: {e}")
            } else {
                format!("Not blocked: {label}, and the X unblock failed: {e}")
            }
        }
    }
}

/// Parses and executes one text message against the bot's own block list (no network, no clock).
/// The async handler uses [`execute_async`], which also updates the real X account.
pub fn execute(text: &str, admin_code: &str, blocks: &BlockList) -> Outcome {
    match parse(text, admin_code) {
        Parsed::Ignore => Outcome::Ignore,
        Parsed::Reply(m) => Outcome::Reply(m),
        Parsed::List => Outcome::Reply(list_reply(blocks)),
        Parsed::Block(handles) => {
            let mut lines = Vec::new();
            let mut changed = false;
            for h in handles {
                let added = blocks.block(&h);
                changed |= added;
                lines.push(block_line(&h, added, &XResult::Skipped));
            }
            let msg = lines.join("\n");
            if changed {
                Outcome::Updated(msg)
            } else {
                Outcome::Reply(msg)
            }
        }
        Parsed::Unblock(handles) => {
            let mut lines = Vec::new();
            let mut changed = false;
            for h in handles {
                let removed = blocks.unblock(&h);
                changed |= removed;
                lines.push(unblock_line(&h, removed, &XResult::Skipped));
            }
            let msg = lines.join("\n");
            if changed {
                Outcome::Updated(msg)
            } else {
                Outcome::Reply(msg)
            }
        }
    }
}

/// Executes one admin command, updating both the bot's block list and the real X account (when
/// login cookies are configured). `Changed` is based on the bot's block list only.
async fn execute_async(text: &str, admin_code: &str, blocks: &BlockList, x: Option<&XAccount>) -> Outcome {
    match parse(text, admin_code) {
        Parsed::Ignore => Outcome::Ignore,
        Parsed::Reply(m) => Outcome::Reply(m),
        Parsed::List => Outcome::Reply(list_reply(blocks)),
        Parsed::Block(handles) => {
            let mut lines = Vec::new();
            let mut changed = false;
            for h in handles {
                let (added, xr) = apply(blocks, x, &h, true).await;
                changed |= added;
                lines.push(block_line(&h, added, &xr));
            }
            let msg = lines.join("\n");
            if changed {
                Outcome::Updated(msg)
            } else {
                Outcome::Reply(msg)
            }
        }
        Parsed::Unblock(handles) => {
            let mut lines = Vec::new();
            let mut changed = false;
            for h in handles {
                let (removed, xr) = apply(blocks, x, &h, false).await;
                changed |= removed;
                lines.push(unblock_line(&h, removed, &xr));
            }
            let msg = lines.join("\n");
            if changed {
                Outcome::Updated(msg)
            } else {
                Outcome::Reply(msg)
            }
        }
    }
}

fn parse_callback(data: &str) -> Option<CallbackAction> {
    if let Some(raw) = data.strip_prefix("blk:") {
        let raw = raw.trim();
        if raw.contains('@') || raw.is_empty() {
            return None;
        }
        return norm_handle(raw).ok().map(|h| CallbackAction::Block(h.to_ascii_lowercase()));
    }
    let (id, raw_handle) = data.strip_prefix("lik:")?.split_once(':')?;
    let raw_handle = raw_handle.trim();
    if !is_status_id(id) || raw_handle.contains('@') || raw_handle.is_empty() {
        return None;
    }
    let handle = norm_handle(raw_handle).ok()?.to_ascii_lowercase();
    Some(CallbackAction::Like { id: id.to_string(), handle })
}

/// X status ids are numeric snowflakes; the same check runs when the button is built.
fn is_status_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

/// Updates the text of the pressed button inside the message's current keyboard, keeping the other
/// buttons (and their confirmed state) intact. Falls back to a one-button keyboard when Telegram
/// did not include the markup.
fn confirmed_markup(current: Option<&Value>, pressed_data: &str, new_text: &str) -> Value {
    if let Some(m) = current {
        let mut m = m.clone();
        let mut updated = false;
        if let Some(rows) = m.get_mut("inline_keyboard").and_then(Value::as_array_mut) {
            for row in rows {
                if let Some(buttons) = row.as_array_mut() {
                    for b in buttons {
                        if b.get("callback_data").and_then(Value::as_str) == Some(pressed_data) {
                            b["text"] = json!(new_text);
                            updated = true;
                        }
                    }
                }
            }
        }
        if updated {
            return m;
        }
    }
    json!({
        "inline_keyboard": [[{
            "text": new_text,
            "callback_data": pressed_data
        }]]
    })
}

/// Telegram rejects callback-query answers over 200 characters, so keep them short.
fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn callback_reply(handle: &str, added: bool, x: &XResult) -> String {
    let msg = match x {
        XResult::Done => {
            if added {
                format!("Blocked @{handle} on X and in the bot")
            } else {
                format!("@{handle} was already blocked; X block confirmed")
            }
        }
        XResult::Skipped => {
            if added {
                format!("Blocked @{handle} in the bot only (X account not linked)")
            } else {
                format!("@{handle} was already blocked in the bot")
            }
        }
        XResult::Failed(e) => {
            if added {
                format!("Blocked @{handle} in the bot, but the X block failed: {e}")
            } else {
                format!("@{handle} was already blocked in the bot, but the X block failed: {e}")
            }
        }
    };
    clip_chars(&msg, 200)
}

async fn handle_callback(cq: &Value, tg: &Telegram, blocks: &BlockList, x: Option<&XAccount>, wake: &Notify) {
    let Some(cq_id) = cq.get("id").and_then(Value::as_str) else {
        return;
    };
    let Some(data) = cq.get("data").and_then(Value::as_str) else {
        return;
    };
    let Some(action) = parse_callback(data) else {
        let _ = tg.answer_callback_query(cq_id, "Unknown action.", false).await;
        return;
    };
    let Some(msg) = cq.get("message") else {
        return;
    };
    let Some(chat_id) = msg.pointer("/chat/id").and_then(Value::as_i64).map(|id| id.to_string()) else {
        return;
    };
    let chat_type = msg.pointer("/chat/type").and_then(Value::as_str).unwrap_or("");
    let message_id = msg.get("message_id").and_then(Value::as_i64).unwrap_or(0);
    let user_id = cq.pointer("/from/id").and_then(Value::as_i64).unwrap_or(0);

    // Private chats with the bot are the owner's; in groups/channels only admins may use the buttons.
    let allowed = if user_id == 0 {
        false
    } else if chat_type == "private" {
        true
    } else {
        match tg.get_chat_member_status(&chat_id, user_id).await {
            Ok(status) => status == "creator" || status == "administrator",
            Err(e) => {
                warn!("could not verify button presser's admin rights: {e}");
                false
            }
        }
    };
    if !allowed {
        let _ = tg
            .answer_callback_query(cq_id, "Only chat admins can use these buttons.", true)
            .await;
        return;
    }
    let current_markup = msg.get("reply_markup");

    match action {
        CallbackAction::Block(handle) => {
            let (added, xr) = apply(blocks, x, &handle, true).await;
            if added {
                wake.notify_one();
                info!(handle = %handle, "block button pressed");
            }
            let reply = callback_reply(&handle, added, &xr);
            if let Err(e) = tg.answer_callback_query(cq_id, &reply, false).await {
                warn!("callback answer failed: {e}");
            }
            if message_id != 0 {
                // Replace the active button with a confirmation so the message shows the user was blocked.
                let markup = confirmed_markup(current_markup, data, &format!("✅ Blocked @{handle}"));
                if let Err(e) = tg.edit_message_reply_markup(&chat_id, message_id, markup).await {
                    warn!("could not update block button: {e}");
                }
            }
        }
        CallbackAction::Like { id, handle } => {
            let mut liked = false;
            let reply = match x {
                None => "X account not linked: set X_AUTH_TOKEN and X_CT0 to like posts".to_string(),
                Some(client) => match client.like(&id).await {
                    Ok(()) => {
                        liked = true;
                        info!(handle = %handle, post = %id, "like button pressed");
                        format!("Liked @{handle} on X")
                    }
                    Err(e) => {
                        warn!(handle = %handle, post = %id, error = %e, "X like failed");
                        format!("Could not like @{handle} on X: {e}")
                    }
                },
            };
            let reply = clip_chars(&reply, 200);
            if let Err(e) = tg.answer_callback_query(cq_id, &reply, false).await {
                warn!("callback answer failed: {e}");
            }
            if liked && message_id != 0 {
                let markup = confirmed_markup(current_markup, data, &format!("❤️ Liked @{handle}"));
                if let Err(e) = tg.edit_message_reply_markup(&chat_id, message_id, markup).await {
                    warn!("could not update like button: {e}");
                }
            }
        }
    }
}

async fn handle_update(
    update: &Value,
    tg: &Telegram,
    admin_code: &str,
    blocks: &BlockList,
    x: Option<&XAccount>,
    wake: &Notify,
) {
    if let Some(cq) = update.get("callback_query") {
        handle_callback(cq, tg, blocks, x, wake).await;
        return;
    }
    // Private chats only: an admin code sent in a group/channel would be public.
    let Some(msg) = update.get("message") else {
        return;
    };
    if msg.pointer("/chat/type").and_then(Value::as_str) != Some("private") {
        return;
    }
    let Some(text) = msg.get("text").and_then(Value::as_str) else {
        return;
    };
    let Some(chat_id) = msg.pointer("/chat/id").and_then(Value::as_i64).map(|id| id.to_string()) else {
        return;
    };
    match execute_async(text, admin_code, blocks, x).await {
        Outcome::Ignore => {}
        Outcome::Reply(reply) => {
            if let Err(e) = tg.send_message(&chat_id, &reply).await {
                warn!("admin reply failed: {e}");
            }
        }
        Outcome::Updated(reply) => {
            wake.notify_one();
            info!(chat_id = %chat_id, "admin command updated the block list");
            if let Err(e) = tg.send_message(&chat_id, &reply).await {
                warn!("admin reply failed: {e}");
            }
        }
    }
}

/// Long-polls Telegram for private messages while the bot runs. Never logs message text or wrong codes;
/// the active admin code is logged once at startup on purpose.
pub async fn run(http: Client, cfg: Arc<Config>, blocks: BlockList, wake: Arc<Notify>, token: CancellationToken) {
    let Some(admin_code) = cfg.admin_code.clone() else {
        return;
    };
    let tg = Telegram::new(http.clone(), cfg.telegram_base.clone(), cfg.telegram_token.clone());
    let x = cfg.x_account.as_ref().map(|s| XAccount::new(http.clone(), s));
    info!(admin_code = %admin_code, "admin commands enabled: message the bot privately with /help");
    if x.is_some() {
        info!("X account linked: /block, /unblock, the block button and the Like button update your real X account");
    } else {
        info!("X account not linked: set X_AUTH_TOKEN and X_CT0 to also block users and like posts on your real X account");
    }
    let mut offset: i64 = 0;
    let mut backoff = 5u64;
    loop {
        if token.is_cancelled() {
            break;
        }
        let result = tokio::select! {
            _ = token.cancelled() => break,
            r = tg.get_updates(offset, 20) => r,
        };
        match result {
            Ok(updates) => {
                backoff = 5;
                if updates.is_empty() {
                    tokio::select! {
                        _ = token.cancelled() => break,
                        _ = sleep(Duration::from_millis(500)) => {}
                    }
                    continue;
                }
                for update in &updates {
                    if let Some(id) = update.get("update_id").and_then(Value::as_i64) {
                        offset = offset.max(id + 1);
                    }
                    handle_update(update, &tg, &admin_code, &blocks, x.as_ref(), &wake).await;
                }
            }
            Err(e) => {
                warn!(retry_in_secs = backoff, "Telegram getUpdates failed for admin commands: {e}");
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = sleep(Duration::from_secs(backoff)) => {}
                }
                backoff = (backoff * 2).min(60);
            }
        }
    }
    info!("admin command listener stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;

    fn tmp(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("xtb-{}-{}-{}.json", name, std::process::id(), crate::x_source::now_ms()));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn x_test_config(m: &testutil::Mock, state: &std::path::Path, with_x: bool) -> Config {
        let base = m.url("");
        let mut extra = vec![("ADMIN_CODE", "s3cret-code"), ("X_API_BASE", base.as_str())];
        if with_x {
            extra.push(("X_AUTH_TOKEN", "auth-secret"));
            extra.push(("X_CT0", "csrf-secret"));
        }
        testutil::config(m, state, &extra)
    }

    #[test]
    fn admin_commands_require_the_code_and_manage_the_block_list() {
        let code = "s3cret-code";
        let blocks = BlockList::default();
        assert_eq!(execute("hello there", code, &blocks), Outcome::Ignore);
        assert_eq!(execute("/help", code, &blocks), Outcome::Reply(HELP.to_string()));
        assert!(matches!(execute("/start", code, &blocks), Outcome::Reply(_)));
        assert!(matches!(execute("/unknown", code, &blocks), Outcome::Ignore));

        // Wrong code changes nothing and never echoes the attempted code.
        match execute("/block @NASA wrong-code", code, &blocks) {
            Outcome::Reply(m) => assert!(m.contains("Wrong admin code") && !m.contains("wrong-code"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!blocks.is_blocked("nasa"));
        match execute("/blocked wrong-code", code, &blocks) {
            Outcome::Reply(m) => assert!(m.contains("Wrong admin code")),
            other => panic!("unexpected {other:?}"),
        }

        // Correct code: block several users (comma-separated, @ optional and case-insensitive).
        let cmd = format!("/block@MyBot @NASA, esa {code}");
        match execute(&cmd, code, &blocks) {
            Outcome::Updated(m) => assert!(m.contains("Blocked @NASA") && m.contains("Blocked @esa"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(blocks.is_blocked("nasa") && blocks.is_blocked("@ESA"));

        // The code may also come first.
        match execute(&format!("/block {code} @usatoday"), code, &blocks) {
            Outcome::Updated(m) => assert!(m.contains("Blocked @usatoday"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }

        // Idempotent: blocking again is not "Updated" and says already blocked.
        match execute(&format!("/block nasa {code}"), code, &blocks) {
            Outcome::Reply(m) => assert!(m.contains("Already blocked"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }

        match execute(&format!("/blocked {code}"), code, &blocks) {
            Outcome::Reply(m) => assert!(m.contains("Blocked X users (3)") && m.contains("@esa") && m.contains("@nasa") && m.contains("@usatoday"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }

        // Invalid username is rejected without changing the list.
        match execute(&format!("/block @bad name! {code}"), code, &blocks) {
            Outcome::Reply(m) => assert!(m.contains("Invalid X username"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!blocks.is_blocked("bad"));

        match execute(&format!("/unblock ESA {code}"), code, &blocks) {
            Outcome::Updated(m) => assert!(m.contains("Unblocked @ESA") || m.contains("Unblocked @esa"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!blocks.is_blocked("esa") && blocks.is_blocked("nasa"));
        match execute(&format!("/unblock esa {code}"), code, &blocks) {
            Outcome::Reply(m) => assert!(m.contains("Not blocked"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(execute("/block @nasa", code, &blocks), Outcome::Reply(m) if m.contains("Wrong admin code")));
        assert!(matches!(execute(&format!("/unblock , {code}"), code, &blocks), Outcome::Reply(m) if m.contains("Usage")));
        assert!(matches!(execute("/blocked", code, &blocks), Outcome::Reply(m) if m.contains("Usage")));
    }

    #[test]
    fn callback_replies_stay_short_and_do_not_echo_secrets() {
        let long = XResult::Failed("x".repeat(300));
        let reply = callback_reply("nasa", true, &long);
        assert_eq!(reply.chars().count(), 200, "{reply}");
        assert!(reply.starts_with("Blocked @nasa in the bot, but the X block failed: "));
        assert_eq!(callback_reply("nasa", true, &XResult::Done), "Blocked @nasa on X and in the bot");
        assert_eq!(callback_reply("nasa", false, &XResult::Done), "@nasa was already blocked; X block confirmed");
        assert!(callback_reply("nasa", true, &XResult::Skipped).contains("bot only"));
    }

    #[tokio::test]
    async fn admin_listener_blocks_lists_and_rejects_wrong_codes_over_telegram() {
        let m = testutil::start().await;
        let state = tmp("admin");
        let cfg = Arc::new(testutil::config(&m, &state, &[("ADMIN_CODE", "s3cret-code")]));
        let http = Client::builder().user_agent("test").build().unwrap();
        let blocks = BlockList::default();
        let wake = Arc::new(Notify::new());
        let token = CancellationToken::new();
        let task = tokio::spawn(run(http, cfg, blocks.clone(), wake.clone(), token.clone()));

        // No X cookies configured: the bot's block list still works and the reply says so.
        m.push_update("/block @ESA s3cret-code", 42);
        wait_for(|| blocks.is_blocked("esa")).await;
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("Blocked @ESA in the bot only") && b.contains("X_AUTH_TOKEN") && b.contains("X_CT0"))).await;

        m.push_update("/blocked s3cret-code", 42);
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("Blocked X users (1)") && b.contains("@esa"))).await;

        m.push_update("/block @nasa wrong-code", 42);
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("Wrong admin code"))).await;
        assert!(!blocks.is_blocked("nasa"));
        assert!(m.calls("sendMessage").iter().all(|b| !b.contains("wrong-code")), "attempted code is never echoed");

        // Posts in groups/channels must be ignored, even with the right code (the code would be public there).
        m.tg_updates.lock().unwrap().push(serde_json::json!({
            "update_id": 99,
            "channel_post": {"message_id": 1, "chat": {"id": -100999, "type": "channel"}, "text": "/unblock @ESA s3cret-code"}
        }));
        m.tg_updates.lock().unwrap().push(serde_json::json!({
            "update_id": 100,
            "message": {"message_id": 2, "chat": {"id": -100123, "type": "supergroup"}, "text": "/unblock @ESA s3cret-code"}
        }));
        sleep(Duration::from_millis(1500)).await;
        assert!(blocks.is_blocked("esa"), "commands outside private chats must not change the block list");
        assert!(m.calls("sendMessage").iter().all(|b| !b.contains("-100123") && !b.contains("-100999")), "no reply in non-private chats");
        assert!(m.x_requests().is_empty(), "no X API calls without credentials");

        m.push_update("/unblock @ESA s3cret-code", 42);
        wait_for(|| !blocks.is_blocked("esa")).await;
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("Unblocked @ESA (bot only)"))).await;

        token.cancel();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        let _ = std::fs::remove_file(&state);
    }

    #[tokio::test]
    async fn admin_commands_block_and_unblock_on_x_and_report_x_failures() {
        let m = testutil::start().await;
        let state = tmp("admin-x");
        let cfg = Arc::new(x_test_config(&m, &state, true));
        let http = Client::builder().user_agent("test").build().unwrap();
        let blocks = BlockList::default();
        let wake = Arc::new(Notify::new());
        let token = CancellationToken::new();
        let task = tokio::spawn(run(http, cfg, blocks.clone(), wake.clone(), token.clone()));

        // /block also blocks on X, using the login cookies and web bearer token.
        m.push_update("/block @ESA s3cret-code", 42);
        wait_for(|| blocks.is_blocked("esa") && m.x_requests().len() == 1).await;
        {
            let r = m.x_requests();
            assert_eq!(r[0].path, "/1.1/blocks/create.json");
            assert_eq!(r[0].body, "screen_name=ESA");
            assert!(r[0].authorization.starts_with("Bearer AAAA"), "web bearer token is used");
            assert_eq!(r[0].csrf, "csrf-secret");
            assert_eq!(r[0].cookie, "auth_token=auth-secret; ct0=csrf-secret");
            assert_eq!(r[0].user_agent, "test");
        }
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("Blocked @ESA on X and in the bot."))).await;

        // X rejects the block: the bot still blocks locally and says exactly what failed.
        m.set_x_response(
            "create",
            403,
            json!({"errors":[{"code":353,"message":"This request requires a matching csrf cookie and header."}]}),
        );
        m.push_update("/block @nasa s3cret-code", 42);
        wait_for(|| blocks.is_blocked("nasa") && m.x_requests().len() == 2).await;
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("Blocked @nasa in the bot, but the X block failed") && b.contains("CSRF"))).await;
        assert!(
            m.calls("sendMessage").iter().all(|b| !b.contains("auth-secret") && !b.contains("csrf-secret")),
            "cookie values never reach Telegram"
        );

        // Pressing /block again is idempotent locally, but still retries X and confirms it.
        m.set_x_response("create", 200, json!({"id_str": "42"}));
        m.push_update("/block @nasa s3cret-code", 42);
        wait_for(|| m.x_requests().len() == 3).await;
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("was already blocked in the bot; X block confirmed"))).await;

        // /unblock removes the block on X (destroy.json) and in the bot.
        m.push_update("/unblock @ESA s3cret-code", 42);
        wait_for(|| !blocks.is_blocked("esa") && m.x_requests().len() == 4).await;
        assert_eq!(m.x_requests()[3].path, "/1.1/blocks/destroy.json");
        assert_eq!(m.x_requests()[3].body, "screen_name=ESA");
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("Unblocked @ESA on X and in the bot."))).await;

        // /unblock for a handle not in the bot list still clears the block on X.
        m.push_update("/unblock @ghost s3cret-code", 42);
        wait_for(|| m.x_requests().len() == 5).await;
        assert_eq!(m.x_requests()[4].path, "/1.1/blocks/destroy.json");
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("Removed the X block for @ghost"))).await;

        // X auth error on unblock is reported; the local list is still updated.
        m.push_update("/block @ghost s3cret-code", 42);
        wait_for(|| blocks.is_blocked("ghost") && m.x_requests().len() == 6).await;
        m.set_x_response("destroy", 401, json!({"errors":[{"code":32,"message":"Could not authenticate you."}]}));
        m.push_update("/unblock @ghost s3cret-code", 42);
        wait_for(|| !blocks.is_blocked("ghost") && m.x_requests().len() == 7).await;
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("Unblocked @ghost in the bot, but the X unblock failed") && b.contains("401"))).await;
        assert!(
            m.calls("sendMessage").iter().all(|b| !b.contains("auth-secret") && !b.contains("csrf-secret")),
            "cookie values never reach Telegram"
        );

        token.cancel();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        let _ = std::fs::remove_file(&state);
    }

    #[tokio::test]
    async fn block_button_blocks_for_chat_admins_and_private_chat_owners_only() {
        let m = testutil::start().await;
        let state = tmp("button");
        let cfg = Arc::new(testutil::config(&m, &state, &[("ADMIN_CODE", "s3cret-code")]));
        let http = Client::builder().user_agent("test").build().unwrap();
        let blocks = BlockList::default();
        let wake = Arc::new(Notify::new());
        let token = CancellationToken::new();
        let task = tokio::spawn(run(http, cfg, blocks.clone(), wake.clone(), token.clone()));

        // A regular channel member cannot block anyone with the post button.
        m.push_callback("blk:nasa", -100555, "channel", 7, 501);
        wait_for(|| m.calls("answerCallbackQuery").iter().any(|b| b.contains("Only chat admins can use these buttons.") && b.contains("\"show_alert\":true"))).await;
        assert!(!blocks.is_blocked("nasa"));

        // Promote the presser to admin: the same button now blocks the author (case-insensitive).
        m.tg_member_status.lock().unwrap().insert("-100555:7".into(), "administrator".into());
        m.push_callback("blk:NASA", -100555, "channel", 7, 501);
        wait_for(|| blocks.is_blocked("nasa")).await;
        wait_for(|| m.calls("answerCallbackQuery").iter().any(|b| b.contains("Blocked @nasa") && b.contains("bot only"))).await;
        wait_for(|| m.calls("editMessageReplyMarkup").iter().any(|b| b.contains("-100555") && b.contains("501") && b.contains("Blocked @nasa"))).await;

        // Pressing it again reports that the author is already blocked.
        m.push_callback("blk:nasa", -100555, "channel", 7, 501);
        wait_for(|| m.calls("answerCallbackQuery").iter().any(|b| b.contains("already blocked"))).await;

        // In a private chat with the bot the owner may press the button without an extra check.
        m.push_callback("blk:esa", 42, "private", 42, 9);
        wait_for(|| blocks.is_blocked("esa")).await;

        // A Like press without X cookies (e.g. an old message) explains the account is not linked.
        m.push_callback("lik:123:esa", 42, "private", 42, 12);
        wait_for(|| m.calls("answerCallbackQuery").iter().any(|b| b.contains("X account not linked"))).await;

        // Unknown/malformed callback data changes nothing.
        m.push_callback("blk:@bad", 42, "private", 42, 10);
        m.push_callback("something-else", 42, "private", 42, 11);
        wait_for(|| m.calls("answerCallbackQuery").iter().filter(|b| b.contains("Unknown action.")).count() >= 2).await;
        assert!(!blocks.is_blocked("bad"));
        assert!(m.x_requests().is_empty(), "no X API calls without credentials");

        token.cancel();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        let _ = std::fs::remove_file(&state);
    }

    #[tokio::test]
    async fn block_button_blocks_on_x_and_reports_x_failures() {
        let m = testutil::start().await;
        let state = tmp("button-x");
        let cfg = Arc::new(x_test_config(&m, &state, true));
        let http = Client::builder().user_agent("test").build().unwrap();
        let blocks = BlockList::default();
        let wake = Arc::new(Notify::new());
        let token = CancellationToken::new();
        let task = tokio::spawn(run(http, cfg, blocks.clone(), wake.clone(), token.clone()));

        // Channel admin presses the button: the author is blocked on X and in the bot.
        m.tg_member_status.lock().unwrap().insert("-100555:7".into(), "administrator".into());
        m.push_callback("blk:NASA", -100555, "channel", 7, 501);
        wait_for(|| blocks.is_blocked("nasa") && m.x_requests().len() == 1).await;
        {
            let r = m.x_requests();
            assert_eq!(r[0].path, "/1.1/blocks/create.json");
            assert_eq!(r[0].body, "screen_name=nasa");
            assert_eq!(r[0].csrf, "csrf-secret");
            assert_eq!(r[0].cookie, "auth_token=auth-secret; ct0=csrf-secret");
        }
        wait_for(|| m.calls("answerCallbackQuery").iter().any(|b| b.contains("Blocked @nasa on X and in the bot"))).await;
        wait_for(|| m.calls("editMessageReplyMarkup").iter().any(|b| b.contains("501") && b.contains("Blocked @nasa"))).await;

        // X rejects the next block: the author is still blocked in the bot and the answer says why.
        m.set_x_response("create", 401, json!({"errors":[{"code":32,"message":"Could not authenticate you."}]}));
        m.push_callback("blk:esa", 42, "private", 42, 9);
        wait_for(|| blocks.is_blocked("esa") && m.x_requests().len() == 2).await;
        wait_for(|| {
            m.calls("answerCallbackQuery")
                .iter()
                .any(|b| b.contains("Blocked @esa in the bot, but the X block failed") && b.contains("401"))
        })
        .await;
        wait_for(|| m.calls("editMessageReplyMarkup").iter().any(|b| b.contains("9") && b.contains("Blocked @esa"))).await;

        let answers = m.calls("answerCallbackQuery");
        assert!(answers.iter().all(|b| !b.contains("auth-secret") && !b.contains("csrf-secret")), "cookie values never reach Telegram");
        for a in &answers {
            let v: Value = serde_json::from_str(a).unwrap();
            let text = v["text"].as_str().unwrap_or("");
            assert!(text.chars().count() <= 200, "callback answer too long: {} chars", text.chars().count());
        }

        token.cancel();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        let _ = std::fs::remove_file(&state);
    }

    #[test]
    fn callback_parsing_and_markup_updates_are_strict() {
        assert_eq!(parse_callback("blk:NASA"), Some(CallbackAction::Block("nasa".into())));
        assert_eq!(
            parse_callback("lik:1234567890123456789:NASA"),
            Some(CallbackAction::Like { id: "1234567890123456789".into(), handle: "nasa".into() })
        );
        for bad in [
            "lik:abc:nasa",
            "lik::nasa",
            "lik:123:nasa@x",
            "lik:123:",
            "lik:123456789012345678901:nasa", // 21 digits: too long
            "blk:@nasa",
            "blk:",
            "other",
        ] {
            assert!(parse_callback(bad).is_none(), "{bad} should not parse");
        }

        let current = json!({
            "inline_keyboard": [[
                {"text": "❤️ Like @nasa", "callback_data": "lik:123:nasa"},
                {"text": "🚫 Block @nasa", "callback_data": "blk:nasa"}
            ]]
        });
        let m = confirmed_markup(Some(&current), "lik:123:nasa", "❤️ Liked @nasa");
        assert_eq!(m["inline_keyboard"][0][0]["text"].as_str(), Some("❤️ Liked @nasa"));
        assert_eq!(m["inline_keyboard"][0][1]["text"].as_str(), Some("🚫 Block @nasa"), "other buttons keep their label");
        assert_eq!(m["inline_keyboard"][0][1]["callback_data"].as_str(), Some("blk:nasa"));

        // Without the current keyboard (or a stale one), fall back to a one-button keyboard.
        let fallback = confirmed_markup(None, "blk:nasa", "✅ Blocked @nasa");
        assert_eq!(fallback["inline_keyboard"][0][0]["text"].as_str(), Some("✅ Blocked @nasa"));
        let fallback = confirmed_markup(Some(&json!({"inline_keyboard": []})), "blk:nasa", "✅ Blocked @nasa");
        assert_eq!(fallback["inline_keyboard"][0][0]["callback_data"].as_str(), Some("blk:nasa"));
    }

    #[tokio::test]
    async fn like_button_likes_on_x_and_reports_failures() {
        let m = testutil::start().await;
        let state = tmp("like-x");
        let cfg = Arc::new(x_test_config(&m, &state, true));
        let http = Client::builder().user_agent("test").build().unwrap();
        let blocks = BlockList::default();
        let wake = Arc::new(Notify::new());
        let token = CancellationToken::new();
        let task = tokio::spawn(run(http, cfg, blocks.clone(), wake.clone(), token.clone()));

        // Channel admin presses Like: favorites/create is called with the status id and session auth;
        // the block button on the same message keeps its label.
        m.tg_member_status.lock().unwrap().insert("-100555:7".into(), "administrator".into());
        let keyboard = json!({
            "inline_keyboard": [[
                {"text": "❤️ Like @nasa", "callback_data": "lik:1234567890123456789:nasa"},
                {"text": "🚫 Block @nasa", "callback_data": "blk:nasa"}
            ]]
        });
        m.push_callback_markup("lik:1234567890123456789:nasa", -100555, "channel", 7, 601, Some(keyboard));
        wait_for(|| m.x_requests().len() == 1).await;
        {
            let r = m.x_requests();
            assert_eq!(r[0].path, "/1.1/favorites/create.json");
            assert_eq!(r[0].body, "id=1234567890123456789");
            assert!(r[0].authorization.starts_with("Bearer AAAA"), "web bearer token is used");
            assert_eq!(r[0].csrf, "csrf-secret");
            assert_eq!(r[0].cookie, "auth_token=auth-secret; ct0=csrf-secret");
        }
        wait_for(|| m.calls("answerCallbackQuery").iter().any(|b| b.contains("Liked @nasa on X"))).await;
        wait_for(|| {
            m.calls("editMessageReplyMarkup").iter().any(|b| {
                b.contains("601") && b.contains("Liked @nasa") && b.contains("Block @nasa") && b.contains("blk:nasa")
            })
        })
        .await;
        assert!(blocks.list().is_empty(), "liking never changes the bot's block list");

        // X says the post was already liked (code 139): that is success, not an error.
        m.set_x_response_path(
            "/1.1/favorites/create.json",
            403,
            json!({"errors": [{"code": 139, "message": "You have already favorited this status."}]}),
        );
        m.push_callback("lik:555:esa", 42, "private", 42, 602);
        wait_for(|| m.x_requests().len() == 2).await;
        wait_for(|| m.calls("answerCallbackQuery").iter().any(|b| b.contains("Liked @esa on X"))).await;
        assert_eq!(m.x_requests()[1].body, "id=555");

        // Expired login: the answer explains what failed, briefly, and never echoes the cookies.
        m.set_x_response_path(
            "/1.1/favorites/create.json",
            401,
            json!({"errors": [{"code": 32, "message": "Could not authenticate you."}]}),
        );
        m.push_callback("lik:777:nasa", 42, "private", 42, 603);
        wait_for(|| m.x_requests().len() == 3).await;
        wait_for(|| {
            m.calls("answerCallbackQuery")
                .iter()
                .any(|b| b.contains("Could not like @nasa on X") && b.contains("401"))
        })
        .await;

        // Non-admins in a group cannot like from the owner's account.
        m.push_callback("lik:777:nasa", -100555, "channel", 8, 604);
        wait_for(|| {
            m.calls("answerCallbackQuery")
                .iter()
                .any(|b| b.contains("Only chat admins can use these buttons."))
        })
        .await;
        assert_eq!(m.x_requests().len(), 3, "non-admin presses never reach X");

        // Malformed like callbacks are rejected without touching X.
        m.push_callback("lik:abc:nasa", 42, "private", 42, 605);
        wait_for(|| m.calls("answerCallbackQuery").iter().filter(|b| b.contains("Unknown action.")).count() >= 1).await;
        assert_eq!(m.x_requests().len(), 3);

        let answers = m.calls("answerCallbackQuery");
        assert!(answers.iter().all(|b| !b.contains("auth-secret") && !b.contains("csrf-secret")), "cookie values never reach Telegram");
        for a in &answers {
            let v: Value = serde_json::from_str(a).unwrap();
            let text = v["text"].as_str().unwrap_or("");
            assert!(text.chars().count() <= 200, "callback answer too long: {} chars", text.chars().count());
        }
        // No editMessageReplyMarkup was attempted for the failed like on message 603.
        assert!(m.calls("editMessageReplyMarkup").iter().all(|b| !b.contains("\"message_id\":603")));

        token.cancel();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        let _ = std::fs::remove_file(&state);
    }

    async fn wait_for(mut cond: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !cond() && tokio::time::Instant::now() < deadline {
            sleep(Duration::from_millis(20)).await;
        }
        assert!(cond(), "condition not met in time");
    }
}
