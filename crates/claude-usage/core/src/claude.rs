//! Claude's usage endpoint.

use std::time::Duration;

use crate::creds::{Credentials, now_secs};
use crate::models::UsageReading;
use crate::poll::Outcome;

pub const SOURCE: &str = "claude";
pub const LABEL: &str = "Claude";

const ENDPOINT: &str = "https://api.anthropic.com/api/oauth/usage";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// A bare access token, or the live one inside a `.credentials.json`.
pub fn token_from(credentials: &str) -> Option<String> {
    let credentials = credentials.trim();
    if !credentials.starts_with('{') {
        return Some(credentials.split_whitespace().collect());
    }
    let parsed: serde_json::Value = serde_json::from_str(credentials).ok()?;
    let oauth = &parsed["claudeAiOauth"];
    if let Some(expires_at) = oauth["expiresAt"].as_i64()
        && expires_at / 1000 < now_secs() as i64
    {
        return None;
    }
    oauth["accessToken"].as_str().map(str::to_string)
}

fn ask(token: &str) -> Option<widgets_http::Response> {
    widgets_http::Request::get(ENDPOINT)
        .bearer(token)
        .header("Content-Type", "application/json")
        .header("anthropic-beta", "oauth-2025-04-20")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .map_err(|e| tracing::warn!("claude: request failed: {e:#}"))
        .ok()
}

pub fn poll(creds: &Credentials, force_refresh: bool) -> Outcome {
    let mut token = creds.read().and_then(|t| token_from(&t));
    let mut answer = token.as_deref().and_then(ask);

    let rejected = answer
        .as_ref()
        .is_none_or(|a| a.status == 401 || a.status == 403);
    if rejected
        && creds
            .refresh(force_refresh, |t| token_from(t).is_some())
            .map_err(|e| tracing::warn!("claude: token refresh: {e:#}"))
            .is_ok()
    {
        token = creds.read().and_then(|t| token_from(&t));
        answer = token.as_deref().and_then(ask);
    }

    let Some(answer) = answer else {
        // No live token is the expired case; a token we couldn't spend is not.
        return if token.is_none() {
            Outcome::Expired
        } else {
            Outcome::Failed(0)
        };
    };
    match answer.status {
        200 => {}
        401 | 403 => return Outcome::Expired,
        status => return Outcome::Failed(status),
    }
    match serde_json::from_str::<serde_json::Value>(&answer.body) {
        Ok(usage) => Outcome::Fresh(UsageReading {
            at: now_secs() as i64,
            session: usage["five_hour"]["utilization"].as_f64().unwrap_or(0.0),
            weekly: usage["seven_day"]["utilization"].as_f64().unwrap_or(0.0),
            session_resets_at: usage["five_hour"]["resets_at"].as_str().map(str::to_string),
            weekly_resets_at: usage["seven_day"]["resets_at"].as_str().map(str::to_string),
        }),
        Err(_) => Outcome::Failed(200),
    }
}
