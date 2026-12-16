//! Admin commands received in a private Telegram chat with the bot, authorised by `ADMIN_CODE`.
//!
//! Supported:
//!   /block @user CODE      stop forwarding an X user
//!   /unblock @user CODE    forward them again
//!   /blocked CODE          list blocked X users
//!   /help                  show the command list
//!
//! Several names can be given at once (`/block @a,@b CODE`). Commands sent in groups or channels
//! are ignored on purpose: an admin code posted there would be visible to everyone.
use crate::{
    config::{norm_handle, Config},
    seen_store::BlockList,
    telegram::Telegram,
};
use reqwest::Client;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::sync::Notify;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

pub const HELP: &str = "X bot admin commands (send me a private message):\n\
/block @user CODE - stop forwarding posts from that X user\n\
/unblock @user CODE - forward them again\n\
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

/// Parses and executes one text message (pure: no network, no clock).
pub fn execute(text: &str, admin_code: &str, blocks: &BlockList) -> Outcome {
    let Some((cmd, args)) = split_command(text) else {
        return Outcome::Ignore;
    };
    match cmd.as_str() {
        "help" | "start" => Outcome::Reply(HELP.to_string()),
        "blocked" | "blocklist" | "list" => {
            if args.is_empty() {
                return Outcome::Reply("Usage: /blocked CODE".to_string());
            }
            if !code_matches(args[args.len() - 1], admin_code) {
                return Outcome::Reply("Wrong admin code.".to_string());
            }
            if args.len() != 1 {
                return Outcome::Reply("Usage: /blocked CODE".to_string());
            }
            let list = blocks.list();
            if list.is_empty() {
                Outcome::Reply("No blocked X users.".to_string())
            } else {
                let mut out = format!("Blocked X users ({}):", list.len());
                for h in list {
                    out.push_str("\n@");
                    out.push_str(&esc(&h));
                }
                Outcome::Reply(out)
            }
        }
        "block" | "unblock" => {
            if args.is_empty() {
                return Outcome::Reply(usage(&cmd));
            }
            // The code may come before or after the usernames: /block @user CODE or /block CODE @user.
            let Some(code_pos) = args.iter().position(|a| code_matches(a, admin_code)) else {
                return Outcome::Reply("Wrong admin code.".to_string());
            };
            let names: Vec<&str> = args.iter().enumerate().filter(|(i, _)| *i != code_pos).map(|(_, a)| *a).collect();
            if names.is_empty() {
                return Outcome::Reply(usage(&cmd));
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
                            return Outcome::Reply(
                                "Invalid X username: use 1-15 letters, digits or underscore.".to_string(),
                            )
                        }
                    }
                }
            }
            if handles.is_empty() {
                return Outcome::Reply(usage(&cmd));
            }
            let mut lines = Vec::new();
            let mut changed = false;
            for h in handles {
                let label = format!("@{}", esc(&h));
                if cmd == "block" {
                    if blocks.block(&h) {
                        changed = true;
                        lines.push(format!("Blocked {label}."));
                    } else {
                        lines.push(format!("Already blocked: {label}."));
                    }
                } else if blocks.unblock(&h) {
                    changed = true;
                    lines.push(format!("Unblocked {label}."));
                } else {
                    lines.push(format!("Not blocked: {label}."));
                }
            }
            let msg = lines.join("\n");
            if changed {
                Outcome::Updated(msg)
            } else {
                Outcome::Reply(msg)
            }
        }
        _ => Outcome::Ignore,
    }
}

fn parse_block_callback(data: &str) -> Option<String> {
    let raw = data.strip_prefix("blk:")?.trim();
    if raw.contains('@') || raw.is_empty() {
        return None;
    }
    crate::config::norm_handle(raw).ok().map(|h| h.to_ascii_lowercase())
}

async fn handle_callback(cq: &Value, tg: &Telegram, blocks: &BlockList, wake: &Notify) {
    let Some(cq_id) = cq.get("id").and_then(Value::as_str) else {
        return;
    };
    let Some(data) = cq.get("data").and_then(Value::as_str) else {
        return;
    };
    let Some(handle) = parse_block_callback(data) else {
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

    // Private chats with the bot are the owner's; in groups/channels only admins may change the block list.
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
            .answer_callback_query(cq_id, "Only chat admins can block X users.", true)
            .await;
        return;
    }

    let added = blocks.block(&handle);
    if added {
        wake.notify_one();
        info!(handle = %handle, "block button pressed");
    }
    let reply = if added {
        format!("Blocked @{handle}")
    } else {
        format!("@{handle} was already blocked")
    };
    if let Err(e) = tg.answer_callback_query(cq_id, &reply, false).await {
        warn!("callback answer failed: {e}");
    }
    if message_id != 0 {
        // Replace the active button with a confirmation so the message shows the user was blocked.
        let markup = json!({
            "inline_keyboard": [[{
                "text": format!("✅ Blocked @{handle}"),
                "callback_data": format!("blk:{handle}")
            }]]
        });
        if let Err(e) = tg.edit_message_reply_markup(&chat_id, message_id, markup).await {
            warn!("could not update block button: {e}");
        }
    }
}

async fn handle_update(update: &Value, tg: &Telegram, admin_code: &str, blocks: &BlockList, wake: &Notify) {
    if let Some(cq) = update.get("callback_query") {
        handle_callback(cq, tg, blocks, wake).await;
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
    match execute(text, admin_code, blocks) {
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
    let tg = Telegram::new(http, cfg.telegram_base.clone(), cfg.telegram_token.clone());
    info!(admin_code = %admin_code, "admin commands enabled: message the bot privately with /help");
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
                    handle_update(update, &tg, &admin_code, &blocks, &wake).await;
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

    #[tokio::test]
    async fn admin_listener_blocks_lists_and_rejects_wrong_codes_over_telegram() {
        let m = testutil::start().await;
        let state = std::env::temp_dir().join(format!("xtb-admin-{}-{}.json", std::process::id(), crate::x_source::now_ms()));
        let _ = std::fs::remove_file(&state);
        let cfg = Arc::new(testutil::config(&m, &state, &[("ADMIN_CODE", "s3cret-code")]));
        let http = Client::builder().user_agent("test").build().unwrap();
        let blocks = BlockList::default();
        let wake = Arc::new(Notify::new());
        let token = CancellationToken::new();
        let task = tokio::spawn(run(http, cfg, blocks.clone(), wake.clone(), token.clone()));

        m.push_update("/block @ESA s3cret-code", 42);
        wait_for(|| blocks.is_blocked("esa")).await;
        wait_for(|| m.calls("sendMessage").iter().any(|b| b.contains("Blocked @ESA"))).await;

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

        token.cancel();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        let _ = std::fs::remove_file(&state);
    }

    #[tokio::test]
    async fn block_button_blocks_for_chat_admins_and_private_chat_owners_only() {
        let m = testutil::start().await;
        let state = std::env::temp_dir().join(format!("xtb-button-{}-{}.json", std::process::id(), crate::x_source::now_ms()));
        let _ = std::fs::remove_file(&state);
        let cfg = Arc::new(testutil::config(&m, &state, &[("ADMIN_CODE", "s3cret-code")]));
        let http = Client::builder().user_agent("test").build().unwrap();
        let blocks = BlockList::default();
        let wake = Arc::new(Notify::new());
        let token = CancellationToken::new();
        let task = tokio::spawn(run(http, cfg, blocks.clone(), wake.clone(), token.clone()));

        // A regular channel member cannot block anyone with the post button.
        m.push_callback("blk:nasa", -100555, "channel", 7, 501);
        wait_for(|| m.calls("answerCallbackQuery").iter().any(|b| b.contains("Only chat admins can block X users.") && b.contains("\"show_alert\":true"))).await;
        assert!(!blocks.is_blocked("nasa"));

        // Promote the presser to admin: the same button now blocks the author (case-insensitive).
        m.tg_member_status.lock().unwrap().insert("-100555:7".into(), "administrator".into());
        m.push_callback("blk:NASA", -100555, "channel", 7, 501);
        wait_for(|| blocks.is_blocked("nasa")).await;
        wait_for(|| m.calls("answerCallbackQuery").iter().any(|b| b.contains("Blocked @nasa"))).await;
        wait_for(|| m.calls("editMessageReplyMarkup").iter().any(|b| b.contains("-100555") && b.contains("501") && b.contains("Blocked @nasa"))).await;

        // Pressing it again reports that the author is already blocked.
        m.push_callback("blk:nasa", -100555, "channel", 7, 501);
        wait_for(|| m.calls("answerCallbackQuery").iter().any(|b| b.contains("already blocked"))).await;

        // In a private chat with the bot the owner may press the button without an extra check.
        m.push_callback("blk:esa", 42, "private", 42, 9);
        wait_for(|| blocks.is_blocked("esa")).await;

        // Unknown/malformed callback data changes nothing.
        m.push_callback("blk:@bad", 42, "private", 42, 10);
        m.push_callback("something-else", 42, "private", 42, 11);
        wait_for(|| m.calls("answerCallbackQuery").iter().filter(|b| b.contains("Unknown action.")).count() >= 2).await;
        assert!(!blocks.is_blocked("bad"));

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
