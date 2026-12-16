//! Blocks and unblocks X users on the real X account behind the configured login cookies.
//!
//! Uses X's legacy web endpoints (`POST /1.1/blocks/create.json` and
//! `POST /1.1/blocks/destroy.json`) with the same browser session as the For-you feed: the
//! public web bearer token plus the `auth_token` and `ct0` cookies (`ct0` is also sent as
//! `x-csrf-token`). Cookie values and bearer tokens are never logged or echoed into replies.
use crate::config::XBlockSettings;
use anyhow::{anyhow, bail, Result};
use reqwest::Client;
use serde_json::Value;
use std::time::Duration;

pub struct XBlocks {
    client: Client,
    api_base: String,
    auth_token: String,
    ct0: String,
    bearer: String,
}

/// Turns an X error response into a short, user-facing message that never includes credentials
/// or arbitrary response text.
fn describe_failure(status: u16, body: &str, handle: &str) -> String {
    let code = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.pointer("/errors/0/code").and_then(Value::as_i64));
    match (status, code) {
        (401, _) => "X rejected the login cookies (HTTP 401); refresh X_AUTH_TOKEN and X_CT0".to_string(),
        (403, Some(353)) => "X rejected the CSRF token (HTTP 403); refresh X_CT0 from the same session".to_string(),
        (403, _) => "X refused the request (HTTP 403); the login may be expired or the account restricted".to_string(),
        (404, Some(34)) => "X's block endpoint was not found (HTTP 404); X may have changed its API".to_string(),
        (404, _) => format!("X says @{handle} was not found (HTTP 404)"),
        (429, _) => "X rate-limited the request (HTTP 429); try again later".to_string(),
        (500..=599, _) => format!("X is having trouble (HTTP {status}); try again later"),
        _ => match code {
            Some(c) => format!("X refused the request (HTTP {status}, code {c})"),
            None => format!("X refused the request (HTTP {status})"),
        },
    }
}

impl XBlocks {
    pub fn new(client: Client, s: &XBlockSettings) -> Self {
        Self {
            client,
            api_base: s.api_base.trim_end_matches('/').to_string(),
            auth_token: s.auth_token.clone(),
            ct0: s.ct0.clone(),
            bearer: s.bearer.clone(),
        }
    }

    pub async fn block(&self, handle: &str) -> Result<()> {
        self.post("create", handle).await
    }

    pub async fn unblock(&self, handle: &str) -> Result<()> {
        self.post("destroy", handle).await
    }

    async fn post(&self, action: &str, handle: &str) -> Result<()> {
        let url = format!("{}/1.1/blocks/{action}.json", self.api_base);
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
            .form(&[("screen_name", handle)])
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
        bail!("{}", describe_failure(status, &body, handle))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_failures_become_short_safe_messages() {
        let csrf = describe_failure(403, r#"{"errors":[{"code":353,"message":"csrf-secret-in-body"}]}"#, "nasa");
        assert!(csrf.contains("CSRF") && csrf.contains("X_CT0"), "{csrf}");
        assert!(!csrf.contains("csrf-secret-in-body"), "response text is not echoed: {csrf}");

        let auth = describe_failure(401, r#"{"errors":[{"code":32,"message":"bad auth"}]}"#, "nasa");
        assert!(auth.contains("X_AUTH_TOKEN") && auth.contains("X_CT0"), "{auth}");

        let gone = describe_failure(404, r#"{"errors":[{"code":34}]}"#, "nasa");
        assert!(gone.contains("endpoint"), "{gone}");
        let missing = describe_failure(404, r#"{"errors":[{"code":50}]}"#, "nasa");
        assert!(missing.contains("@nasa") && missing.contains("not found"), "{missing}");

        let limited = describe_failure(429, "{}", "nasa");
        assert!(limited.contains("rate-limited"), "{limited}");

        let unavailable = describe_failure(503, "<html>down</html>", "nasa");
        assert!(unavailable.contains("HTTP 503"), "{unavailable}");

        let unknown = describe_failure(400, r#"{"errors":[{"code":999}]}"#, "nasa");
        assert!(unknown.contains("HTTP 400") && unknown.contains("999"), "{unknown}");
        assert!(!unknown.contains('{'), "no raw JSON in the message: {unknown}");
    }
}
