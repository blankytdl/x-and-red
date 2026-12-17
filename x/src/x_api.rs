//! Changes made on the real X account behind the configured login cookies: blocking/unblocking
//! users and liking posts.
//!
//! Uses X's legacy web endpoints (`POST /1.1/blocks/create.json`, `.../destroy.json` and
//! `POST /1.1/favorites/create.json`) with the same browser session as the For-you feed: the
//! public web bearer token plus the `auth_token` and `ct0` cookies (`ct0` is also sent as
//! `x-csrf-token`). Cookie values and bearer tokens are never logged or echoed into replies.
use crate::config::XAccountSettings;
use anyhow::{anyhow, bail, Result};
use reqwest::Client;
use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Block,
    Like,
}

impl Kind {
    fn endpoint(self) -> &'static str {
        match self {
            Kind::Block => "block",
            Kind::Like => "like",
        }
    }
}

pub struct XAccount {
    client: Client,
    api_base: String,
    auth_token: String,
    ct0: String,
    bearer: String,
}

fn error_code(body: &str) -> Option<i64> {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.pointer("/errors/0/code").and_then(Value::as_i64))
}

/// Turns an X error response into a short, user-facing message that never includes credentials
/// or arbitrary response text.
fn describe_failure(kind: Kind, status: u16, code: Option<i64>, target: &str) -> String {
    match (status, code) {
        (401, _) => "X rejected the login cookies (HTTP 401); refresh X_AUTH_TOKEN and X_CT0".to_string(),
        (403, Some(353)) => "X rejected the CSRF token (HTTP 403); refresh X_CT0 from the same session".to_string(),
        (_, Some(144)) if kind == Kind::Like => {
            "X could not find that post (it may have been deleted or is private)".to_string()
        }
        (403, _) => "X refused the request (HTTP 403); the login may be expired or the account restricted".to_string(),
        (404, Some(34)) => format!(
            "X's {} endpoint was not found (HTTP 404); X may have changed its API",
            kind.endpoint()
        ),
        (404, _) => match kind {
            Kind::Block => format!("X says @{target} was not found (HTTP 404)"),
            Kind::Like => "X could not find that post (HTTP 404)".to_string(),
        },
        (429, _) => "X rate-limited the request (HTTP 429); try again later".to_string(),
        (500..=599, _) => format!("X is having trouble (HTTP {status}); try again later"),
        _ => match code {
            Some(c) => format!("X refused the request (HTTP {status}, code {c})"),
            None => format!("X refused the request (HTTP {status})"),
        },
    }
}

impl XAccount {
    pub fn new(client: Client, s: &XAccountSettings) -> Self {
        Self {
            client,
            api_base: s.api_base.trim_end_matches('/').to_string(),
            auth_token: s.auth_token.clone(),
            ct0: s.ct0.clone(),
            bearer: s.bearer.clone(),
        }
    }

    pub async fn block(&self, handle: &str) -> Result<()> {
        self.post_form("blocks/create.json", &[("screen_name", handle)], Kind::Block, handle).await
    }

    pub async fn unblock(&self, handle: &str) -> Result<()> {
        self.post_form("blocks/destroy.json", &[("screen_name", handle)], Kind::Block, handle).await
    }

    /// Likes one post. Liking a post that is already liked is a success (X reports code 139).
    pub async fn like(&self, id: &str) -> Result<()> {
        self.post_form("favorites/create.json", &[("id", id)], Kind::Like, id).await
    }

    async fn post_form(&self, path: &str, form: &[(&str, &str)], kind: Kind, target: &str) -> Result<()> {
        let url = format!("{}/1.1/{path}", self.api_base);
        let cookie = format!("auth_token={}; ct0={}", self.auth_token, self.ct0);
        let resp = self
            .client
            .post(&url)
            .header("authorization", format!("Bearer {}", self.bearer))
            .header("x-csrf-token", &self.ct0)
            .header("x-twitter-active-user", "yes")
            .header("x-twitter-auth-type", "OAuth2Session")
            .header("x-twitter-client-language", "en")
            .header("referer", "https://x.com/")
            .header("origin", "https://x.com")
            .header(reqwest::header::COOKIE, cookie)
            .form(form)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| {
                let reason = if e.is_timeout() {
                    "timed out".to_string()
                } else {
                    e.without_url().to_string()
                };
                anyhow!("could not reach X: {reason}")
            })?;
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        if (200..300).contains(&status) {
            // A login wall or interstitial can come back as HTML with a 200; never report that as success.
            if body.trim_start().starts_with('<') {
                bail!("X returned a login/HTML page instead of JSON; refresh X_AUTH_TOKEN and X_CT0");
            }
            return Ok(());
        }
        let code = error_code(&body);
        if kind == Kind::Like && code == Some(139) {
            return Ok(()); // already liked: the desired state
        }
        bail!("{}", describe_failure(kind, status, code, target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_failures_become_short_safe_messages() {
        let csrf = describe_failure(Kind::Block, 403, Some(353), "nasa");
        assert!(csrf.contains("CSRF") && csrf.contains("X_CT0"), "{csrf}");

        let auth = describe_failure(Kind::Block, 401, Some(32), "nasa");
        assert!(auth.contains("X_AUTH_TOKEN") && auth.contains("X_CT0"), "{auth}");

        let gone = describe_failure(Kind::Block, 404, Some(34), "nasa");
        assert!(gone.contains("block endpoint"), "{gone}");
        let missing = describe_failure(Kind::Block, 404, Some(50), "nasa");
        assert!(missing.contains("@nasa") && missing.contains("not found"), "{missing}");

        // Liking has its own wording: the target is a post, not a user.
        let like_gone = describe_failure(Kind::Like, 404, Some(144), "123");
        assert!(like_gone.contains("post") && like_gone.contains("deleted"), "{like_gone}");
        let like_endpoint = describe_failure(Kind::Like, 404, Some(34), "123");
        assert!(like_endpoint.contains("like endpoint"), "{like_endpoint}");
        let like_missing = describe_failure(Kind::Like, 404, None, "123");
        assert!(like_missing.contains("post"), "{like_missing}");

        let limited = describe_failure(Kind::Like, 429, None, "123");
        assert!(limited.contains("rate-limited"), "{limited}");

        let unavailable = describe_failure(Kind::Block, 503, None, "nasa");
        assert!(unavailable.contains("HTTP 503"), "{unavailable}");

        let unknown = describe_failure(Kind::Block, 400, Some(999), "nasa");
        assert!(unknown.contains("HTTP 400") && unknown.contains("999"), "{unknown}");
        assert!(!unknown.contains('{'), "no raw JSON in the message: {unknown}");
    }
}
