//! z.ai's GLM coding plan and ChatGPT, both read from pi's `auth.json`.
//!
//! The credentials file holds either pi's `auth.json` as is, or
//! `{"auth": <auth.json>, "subscriptions": [...]}` where the subscriptions are
//! pi multi-pass's, used only to label the ChatGPT accounts.

use std::time::Duration;

use serde_json::Value;

use crate::creds::{Credentials, now_secs, rfc3339};
use crate::models::UsageReading;
use crate::poll::{Outcome, Polled};

pub const GLM_SOURCE: &str = "glm";
pub const GLM_LABEL: &str = "GLM";
pub const CHATGPT_PREFIX: &str = "chatgpt";

const GLM_ENDPOINT: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
const CHATGPT_ENDPOINT: &str = "https://chatgpt.com/backend-api/wham/usage";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_SECONDS: i64 = 5 * 3600;
const WEEK_SECONDS: i64 = 7 * 24 * 3600;

#[derive(Clone, Debug, Default)]
pub struct PiAuth {
    pub glm: Option<String>,
    pub chatgpt: Vec<Account>,
}

#[derive(Clone, Debug)]
pub struct Account {
    pub source: String,
    pub label: String,
    pub access: String,
    pub account_id: Option<String>,
    pub expires_ms: Option<i64>,
}

impl PiAuth {
    pub fn is_empty(&self) -> bool {
        self.glm.is_none() && self.chatgpt.is_empty()
    }
}

pub fn parse(text: &str) -> Option<PiAuth> {
    let doc: Value = serde_json::from_str(text.trim()).ok()?;
    let (auth, subscriptions) = match doc.get("auth") {
        Some(auth) => (auth, doc.get("subscriptions")),
        None => (&doc, None),
    };
    let auth = auth.as_object()?;

    let glm = ["zai-coding-plan", "zai"]
        .iter()
        .find_map(|k| auth.get(*k)?.get("key")?.as_str())
        .map(str::to_string);

    let label_of = |index: &str| {
        subscriptions?.as_array()?.iter().find(|s| {
            s["provider"] == "openai-codex"
                && s["index"].as_i64().map(|i| i.to_string()).as_deref() == Some(index)
        })?["label"]
            .as_str()
            .map(str::to_string)
    };

    let mut chatgpt: Vec<Account> = auth
        .iter()
        .filter_map(|(key, entry)| {
            let index = key.strip_prefix("openai-codex")?;
            let index = index.strip_prefix('-').unwrap_or(index);
            let access = entry["access"].as_str()?.to_string();
            Some(Account {
                source: if index.is_empty() {
                    CHATGPT_PREFIX.to_string()
                } else {
                    format!("{CHATGPT_PREFIX}-{index}")
                },
                label: label_of(index).unwrap_or_else(|| key.clone()),
                access,
                account_id: entry["accountId"].as_str().map(str::to_string),
                expires_ms: entry["expires"].as_i64(),
            })
        })
        .collect();
    chatgpt.sort_by(|a, b| a.source.cmp(&b.source));
    Some(PiAuth { glm, chatgpt })
}

pub fn is_chatgpt(source: &str) -> bool {
    source == CHATGPT_PREFIX || source.starts_with(&format!("{CHATGPT_PREFIX}-"))
}

fn send(request: widgets_http::Request, what: &str) -> Option<widgets_http::Response> {
    request
        .timeout(REQUEST_TIMEOUT)
        .send()
        .map_err(|e| tracing::warn!("{what}: request failed: {e:#}"))
        .ok()
}

fn poll_glm(key: &str) -> Outcome {
    let Some(answer) = send(
        widgets_http::Request::get(GLM_ENDPOINT)
            .header("Authorization", key)
            .accept_json(),
        "glm",
    ) else {
        return Outcome::Failed(0);
    };
    if answer.status == 401 || answer.status == 403 {
        return Outcome::Expired;
    }
    let Ok(body) = serde_json::from_str::<Value>(&answer.body) else {
        return Outcome::Failed(answer.status);
    };
    // A bad key is a 200 with an error code in the body.
    if body["success"] != true {
        return match body["code"].as_u64() {
            Some(1000..=1002) | Some(401) => Outcome::Expired,
            _ => Outcome::Failed(answer.status),
        };
    }
    glm_reading(&body["data"]).map_or(Outcome::Failed(answer.status), Outcome::Fresh)
}

/// `unit` 3 is hours and 6 is weeks; TIME_LIMIT is the monthly tool-call quota.
pub fn glm_reading(data: &Value) -> Option<UsageReading> {
    let limits: Vec<&Value> = data["limits"]
        .as_array()?
        .iter()
        .filter(|l| l["type"] != "TIME_LIMIT")
        .collect();
    let reset = |l: &Value| l["nextResetTime"].as_i64();
    let session = limits
        .iter()
        .find(|l| l["unit"] == 3)
        .or_else(|| limits.iter().min_by_key(|l| reset(l)))?;
    let weekly = limits.iter().find(|l| l["unit"] == 6).or_else(|| {
        (limits.len() > 1)
            .then(|| limits.iter().max_by_key(|l| reset(l)))
            .flatten()
    });
    let used = |l: &Value| match (l["currentValue"].as_f64(), l["usage"].as_f64()) {
        (Some(current), Some(total)) if total > 0.0 => current / total * 100.0,
        _ => l["percentage"].as_f64().unwrap_or(0.0),
    };
    let reset_at = |l: &Value| reset(l).and_then(|ms| rfc3339(ms / 1000));
    Some(UsageReading {
        at: now_secs() as i64,
        session: used(session),
        weekly: weekly.map(|l| used(l)).unwrap_or(0.0),
        session_resets_at: reset_at(session),
        weekly_resets_at: weekly.and_then(|l| reset_at(l)),
    })
}

fn poll_chatgpt(account: &Account) -> Outcome {
    if account
        .expires_ms
        .is_some_and(|ms| ms / 1000 < now_secs() as i64)
    {
        return Outcome::Expired;
    }
    let mut request = widgets_http::Request::get(CHATGPT_ENDPOINT)
        .bearer(&account.access)
        .accept_json();
    if let Some(id) = &account.account_id {
        request = request.header("ChatGPT-Account-Id", id);
    }
    let Some(answer) = send(request, &account.source) else {
        return Outcome::Failed(0);
    };
    match answer.status {
        200 => {}
        401 | 403 => return Outcome::Expired,
        status => return Outcome::Failed(status),
    }
    serde_json::from_str::<Value>(&answer.body)
        .ok()
        .and_then(|body| chatgpt_reading(&body))
        .map_or(Outcome::Failed(200), Outcome::Fresh)
}

pub fn chatgpt_reading(body: &Value) -> Option<UsageReading> {
    let limits = &body["rate_limit"];
    let windows: Vec<&Value> = ["primary_window", "secondary_window"]
        .iter()
        .map(|k| &limits[*k])
        .filter(|w| w.is_object())
        .collect();
    let of_length = |secs: i64| {
        windows
            .iter()
            .find(|w| w["limit_window_seconds"].as_i64() == Some(secs))
            .copied()
    };
    let session = of_length(SESSION_SECONDS).or(windows.first().copied())?;
    let weekly = of_length(WEEK_SECONDS).or(windows.get(1).copied());
    let used = |w: &Value| w["used_percent"].as_f64().unwrap_or(0.0);
    let reset_at = |w: &Value| w["reset_at"].as_i64().and_then(rfc3339);
    Some(UsageReading {
        at: now_secs() as i64,
        session: used(session),
        weekly: weekly.map(used).unwrap_or(0.0),
        // An unused window's reset is just now + its length.
        session_resets_at: Some(session).filter(|w| used(w) > 0.0).and_then(reset_at),
        weekly_resets_at: weekly.filter(|w| used(w) > 0.0).and_then(reset_at),
    })
}

fn poll_auth(auth: Option<&PiAuth>) -> Vec<Polled> {
    let Some(auth) = auth else {
        return vec![Polled {
            source: GLM_SOURCE.into(),
            label: GLM_LABEL.into(),
            outcome: Outcome::Expired,
        }];
    };
    let mut results = Vec::new();
    if let Some(key) = &auth.glm {
        results.push(Polled {
            source: GLM_SOURCE.into(),
            label: GLM_LABEL.into(),
            outcome: poll_glm(key),
        });
    }
    for account in &auth.chatgpt {
        results.push(Polled {
            source: account.source.clone(),
            label: account.label.clone(),
            outcome: poll_chatgpt(account),
        });
    }
    results
}

/// Poll every subscription in the file, refreshing it once if any was rejected.
/// Drop the subscriptions `skip` names, so they are never asked for.
fn without(mut auth: PiAuth, skip: &dyn Fn(&str) -> bool) -> PiAuth {
    if skip(GLM_SOURCE) {
        auth.glm = None;
    }
    auth.chatgpt.retain(|a| !skip(&a.source));
    auth
}

pub fn poll(creds: &Credentials, force_refresh: bool, skip: &dyn Fn(&str) -> bool) -> Vec<Polled> {
    let read = || {
        creds
            .read()
            .and_then(|t| parse(&t))
            .map(|a| without(a, skip))
    };
    let auth = read();
    let mut results = poll_auth(auth.as_ref());
    results.retain(|p| !skip(&p.source));

    let rejected = results
        .iter()
        .any(|p| matches!(p.outcome, Outcome::Expired));
    if rejected
        && creds
            .refresh(force_refresh, |t| parse(t).is_some_and(|a| !a.is_empty()))
            .map_err(|e| tracing::warn!("pi: credentials refresh: {e:#}"))
            .is_ok()
    {
        let auth = read();
        let fresh = auth.as_ref().map(|auth| {
            let retry = PiAuth {
                glm: auth
                    .glm
                    .clone()
                    .filter(|_| still_expired(&results, GLM_SOURCE)),
                chatgpt: auth
                    .chatgpt
                    .iter()
                    .filter(|a| still_expired(&results, &a.source))
                    .cloned()
                    .collect(),
            };
            poll_auth(Some(&retry))
        });
        results.retain(|p| !matches!(p.outcome, Outcome::Expired));
        results.extend(fresh.unwrap_or_default());
        results.sort_by_key(|p| (p.source != GLM_SOURCE, p.source.clone()));
    }
    results
}

/// Whether `source` was rejected, or absent because the old file lacked it.
fn still_expired(results: &[Polled], source: &str) -> bool {
    results
        .iter()
        .find(|p| p.source == source)
        .is_none_or(|p| matches!(p.outcome, Outcome::Expired))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pi_auth_with_multipass_labels() {
        let auth = parse(
            r#"{"auth": {
                "zai": {"type": "api_key", "key": "k"},
                "openrouter": {"type": "api_key", "key": "x"},
                "openai-codex-3": {"type": "oauth", "access": "b", "accountId": "acc", "expires": 1},
                "openai-codex-2": {"type": "oauth", "access": "a"}
              },
              "subscriptions": [{"provider": "openai-codex", "index": 2, "label": "Work"}]}"#,
        )
        .unwrap();
        assert_eq!(auth.glm.as_deref(), Some("k"));
        let sources: Vec<_> = auth
            .chatgpt
            .iter()
            .map(|a| (a.source.as_str(), a.label.as_str()))
            .collect();
        assert_eq!(
            sources,
            [("chatgpt-2", "Work"), ("chatgpt-3", "openai-codex-3")]
        );
        assert_eq!(auth.chatgpt[1].account_id.as_deref(), Some("acc"));
    }

    #[test]
    fn reads_a_bare_auth_json() {
        let auth = parse(r#"{"openai-codex": {"access": "a"}}"#).unwrap();
        assert!(auth.glm.is_none());
        assert_eq!(auth.chatgpt[0].source, "chatgpt");
    }

    #[test]
    fn glm_limits_by_unit() {
        let data: Value = serde_json::from_str(
            r#"{"limits":[
              {"type":"TIME_LIMIT","unit":5,"number":1,"percentage":90,"nextResetTime":1},
              {"type":"CREDIT_LIMIT","unit":6,"number":1,"usage":60000,"currentValue":7800,"percentage":13,"nextResetTime":1798240463999},
              {"type":"CREDIT_LIMIT","unit":3,"number":5,"usage":12000,"currentValue":3600,"percentage":29,"nextResetTime":1797671955228}]}"#,
        )
        .unwrap();
        let r = glm_reading(&data).unwrap();
        assert!((r.session - 30.0).abs() < 1e-9);
        assert!((r.weekly - 13.0).abs() < 1e-9);
        assert!(r.session_resets_at.unwrap().starts_with("2026-12-"));
    }

    #[test]
    fn chatgpt_windows_by_length() {
        let body: Value = serde_json::from_str(
            r#"{"rate_limit":{
              "primary_window":{"used_percent":64,"limit_window_seconds":18000,"reset_at":1797670722},
              "secondary_window":{"used_percent":10,"limit_window_seconds":604800,"reset_at":1798257522}}}"#,
        )
        .unwrap();
        let r = chatgpt_reading(&body).unwrap();
        assert_eq!((r.session, r.weekly), (64.0, 10.0));
        assert!(r.weekly_resets_at.is_some());
    }
}
