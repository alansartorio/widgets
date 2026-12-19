//! Turning a poll into what the bar shows.
//!
//! A subscription whose poll failed keeps its last numbers, marked stale.

use std::collections::HashMap;

use chrono::{DateTime, Local};

use crate::claude;
use crate::models::{Usage, UsageReading, UsageStatus};
use crate::pi::{self, CHATGPT_PREFIX};
use crate::poll::{Outcome, Poll};

/// The last good reading per source, with its label.
pub type Cache = HashMap<String, (String, UsageReading)>;

fn local(stamp: &str) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|t| t.with_timezone(&Local))
}

/// A window whose reset has passed has started over, so its old figure is gone.
fn window(used: f64, resets_at: Option<&str>, format: &str, now: DateTime<Local>) -> (i64, String) {
    match resets_at.and_then(local) {
        Some(reset) if reset <= now => (0, String::new()),
        Some(reset) => (used.round() as i64, reset.format(format).to_string()),
        None => (used.round() as i64, String::new()),
    }
}

fn level(u: &Usage) -> &'static str {
    match u {
        u if !u.ok || u.session >= 95 || u.weekly >= 95 => "critical",
        u if u.session >= 80 || u.weekly >= 80 => "high",
        _ => "",
    }
}

fn reason(u: &Usage) -> String {
    if u.expired {
        "token expired".into()
    } else if u.status > 0 {
        format!("endpoint said {}", u.status)
    } else {
        "no answer".into()
    }
}

fn line(u: &Usage) -> String {
    if !u.ok {
        return format!("{}: {}", u.label, reason(u));
    }
    let reset = |r: &str| {
        if r.is_empty() {
            String::new()
        } else {
            format!(" → {r}")
        }
    };
    let mut text = format!(
        "{}: 5h {}%{} · 7d {}%{}",
        u.label,
        u.session,
        reset(&u.session_reset),
        u.weekly,
        reset(&u.weekly_reset)
    );
    if u.stale {
        text.push_str(&format!(" · cached {}, {}", u.fetched_at, reason(u)));
    }
    text
}

fn finish(mut u: Usage) -> Usage {
    u.level = level(&u).into();
    u.line = line(&u);
    u
}

fn usage(
    source: &str,
    label: &str,
    outcome: Option<&Outcome>,
    cache: &Cache,
    now: DateTime<Local>,
) -> Usage {
    let mut u = Usage {
        source: source.into(),
        label: label.into(),
        configured: true,
        ..Default::default()
    };
    match outcome {
        Some(Outcome::Fresh(_)) => {}
        Some(Outcome::Expired) | None => {
            u.stale = true;
            u.expired = true;
        }
        Some(Outcome::Failed(status)) => {
            u.stale = true;
            u.status = *status;
        }
    }
    if let Some((_, reading)) = cache.get(source) {
        let fetched = DateTime::from_timestamp(reading.at, 0)
            .map(|t| t.with_timezone(&Local))
            .unwrap_or(now);
        u.ok = true;
        u.fetched_at = if fetched.date_naive() == now.date_naive() {
            fetched.format("%H:%M")
        } else {
            fetched.format("%b %d %H:%M")
        }
        .to_string();
        (u.session, u.session_reset) = window(
            reading.session,
            reading.session_resets_at.as_deref(),
            "%H:%M",
            now,
        );
        (u.weekly, u.weekly_reset) = window(
            reading.weekly,
            reading.weekly_resets_at.as_deref(),
            "%b %d",
            now,
        );
    } else {
        u.stale = false;
    }
    finish(u)
}

/// `cache` must already hold this poll's fresh readings.
pub fn build(poll: &Poll, cache: &Cache, now: DateTime<Local>) -> UsageStatus {
    let outcome = |source: &str| {
        poll.results
            .iter()
            .find(|p| p.source == source)
            .map(|p| &p.outcome)
    };
    let label = |source: &str, fallback: &str| {
        poll.results
            .iter()
            .find(|p| p.source == source)
            .map(|p| p.label.clone())
            .or_else(|| cache.get(source).map(|(l, _)| l.clone()))
            .unwrap_or_else(|| fallback.to_string())
    };
    let known = |source: &str| outcome(source).is_some() || cache.contains_key(source);

    let claude = if poll.claude_configured {
        usage(
            claude::SOURCE,
            claude::LABEL,
            outcome(claude::SOURCE),
            cache,
            now,
        )
    } else {
        Usage::default()
    };
    let glm = if known(pi::GLM_SOURCE) {
        usage(
            pi::GLM_SOURCE,
            &label(pi::GLM_SOURCE, pi::GLM_LABEL),
            outcome(pi::GLM_SOURCE),
            cache,
            now,
        )
    } else {
        Usage::default()
    };

    let mut sources: Vec<&String> = poll
        .results
        .iter()
        .map(|p| &p.source)
        .chain(cache.keys())
        .filter(|s| pi::is_chatgpt(s))
        .collect();
    sources.sort();
    sources.dedup();
    let accounts: Vec<Usage> = sources
        .into_iter()
        .map(|s| usage(s, &label(s, s), outcome(s), cache, now))
        .collect();

    let chatgpt = accounts
        .iter()
        .filter(|a| a.ok)
        .min_by_key(|a| (a.stale, a.session.max(a.weekly), a.session))
        .or(accounts.first())
        .map(|best| {
            finish(Usage {
                source: CHATGPT_PREFIX.into(),
                label: format!("ChatGPT ({})", best.label),
                ..best.clone()
            })
        })
        .unwrap_or_default();

    let summaries = [&claude, &glm, &chatgpt];
    let shown = summaries.iter().filter(|u| u.configured);
    let peak = shown
        .clone()
        .filter(|u| u.ok)
        .map(|u| u.session)
        .max()
        .unwrap_or(0);
    let level = if shown.clone().any(|u| u.level == "critical") {
        "critical"
    } else if shown.clone().any(|u| u.level == "high") {
        "high"
    } else {
        ""
    };
    let mut tooltip: Vec<String> = shown.map(|u| u.line.clone()).collect();
    if accounts.len() > 1 {
        tooltip.extend(accounts.iter().map(|a| format!("    {}", a.line)));
    }
    tooltip.push(format!("polled {}", now.format("%H:%M")));

    UsageStatus {
        failed: false,
        polled_at: now.format("%H:%M").to_string(),
        peak,
        level: level.into(),
        tooltip: tooltip.join("\n"),
        claude,
        glm,
        chatgpt,
        accounts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::poll::Polled;
    use chrono::{Duration, TimeZone};

    fn reading(at: DateTime<Local>, session: f64, resets_in: Duration) -> UsageReading {
        UsageReading {
            at: at.timestamp(),
            session,
            weekly: 10.0,
            session_resets_at: Some((at + resets_in).to_rfc3339()),
            weekly_resets_at: Some((at + Duration::days(3)).to_rfc3339()),
        }
    }

    fn polled(source: &str, outcome: Outcome) -> Polled {
        Polled {
            source: source.into(),
            label: source.into(),
            outcome,
        }
    }

    #[test]
    fn a_failed_poll_keeps_the_last_numbers() {
        let now = Local.with_ymd_and_hms(2026, 12, 19, 12, 0, 0).unwrap();
        let mut cache = Cache::new();
        cache.insert(
            "claude".into(),
            (
                "Claude".into(),
                reading(now - Duration::hours(1), 64.0, Duration::hours(2)),
            ),
        );
        let poll = Poll {
            claude_configured: true,
            results: vec![polled("claude", Outcome::Expired)],
        };
        let status = build(&poll, &cache, now);
        assert!(status.claude.ok && status.claude.stale && status.claude.expired);
        assert_eq!(status.claude.session, 64);
        assert_eq!(status.claude.fetched_at, "11:00");
        assert!(!status.glm.configured);
    }

    #[test]
    fn a_window_past_its_reset_reads_zero() {
        let now = Local.with_ymd_and_hms(2026, 12, 19, 12, 0, 0).unwrap();
        let mut cache = Cache::new();
        cache.insert(
            "glm".into(),
            (
                "GLM".into(),
                reading(now - Duration::hours(6), 90.0, Duration::hours(1)),
            ),
        );
        let poll = Poll {
            claude_configured: false,
            results: vec![polled("glm", Outcome::Failed(0))],
        };
        let status = build(&poll, &cache, now);
        assert_eq!((status.glm.session, status.glm.weekly), (0, 10));
        assert_eq!(status.peak, 0);
    }

    #[test]
    fn the_pool_shows_the_account_with_most_room() {
        let now = Local.with_ymd_and_hms(2026, 12, 19, 12, 0, 0).unwrap();
        let mut cache = Cache::new();
        for (source, session) in [("chatgpt-2", 64.0), ("chatgpt-3", 5.0), ("chatgpt-4", 0.0)] {
            cache.insert(
                source.into(),
                (source.into(), reading(now, session, Duration::hours(2))),
            );
        }
        let poll = Poll {
            claude_configured: false,
            results: vec![
                polled("chatgpt-2", Outcome::Fresh(cache["chatgpt-2"].1.clone())),
                polled("chatgpt-3", Outcome::Fresh(cache["chatgpt-3"].1.clone())),
                polled("chatgpt-4", Outcome::Expired),
            ],
        };
        let status = build(&poll, &cache, now);
        assert_eq!(status.accounts.len(), 3);
        assert_eq!(status.chatgpt.label, "ChatGPT (chatgpt-3)");
        assert_eq!(status.chatgpt.session, 5);
        assert!(!status.chatgpt.stale);
    }
}
