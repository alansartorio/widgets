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

/// The ChatGPT pool: an account is usable only while both its windows have
/// headroom, so `session` is the least blocked account's max(session, weekly)
/// and `session_reset` is when the pool next becomes usable. `weekly` stays
/// the mean, the weekly budget left across the pool.
fn pool(accounts: &[Usage], cache: &Cache, now: DateTime<Local>) -> Usage {
    let counted: Vec<&Usage> = accounts.iter().filter(|a| a.ok).collect();
    let Some(first) = counted.first().copied().or(accounts.first()) else {
        return Usage::default();
    };
    if counted.is_empty() {
        return finish(Usage {
            source: CHATGPT_PREFIX.into(),
            label: "ChatGPT".into(),
            ..first.clone()
        });
    }
    let n = counted.len() as f64;
    let mean = |f: fn(&Usage) -> i64| {
        (counted.iter().map(|a| f(a) as f64).sum::<f64>() / n).round() as i64
    };
    let next_reset = |f: fn(&UsageReading) -> Option<&str>, format: &str| {
        counted
            .iter()
            .filter_map(|a| cache.get(&a.source))
            .filter_map(|(_, r)| f(r).and_then(local))
            .filter(|t| *t > now)
            .min()
            .map(|t| t.format(format).to_string())
            .unwrap_or_default()
    };
    let blocked = |a: &Usage| a.session >= 100 || a.weekly >= 100;
    let session_reset = if counted.iter().all(|a| blocked(a)) {
        counted
            .iter()
            .filter_map(|a| {
                let (_, r) = cache.get(&a.source)?;
                let at = |hit: bool, stamp: &Option<String>| {
                    if hit {
                        stamp.as_deref().and_then(local).map(Some)
                    } else {
                        Some(None)
                    }
                };
                let session = at(a.session >= 100, &r.session_resets_at)?;
                let weekly = at(a.weekly >= 100, &r.weekly_resets_at)?;
                session.max(weekly)
            })
            .filter(|t| *t > now)
            .min()
            .map(|t| {
                if t.date_naive() == now.date_naive() {
                    t.format("%H:%M")
                } else {
                    t.format("%b %d %H:%M")
                }
                .to_string()
            })
            .unwrap_or_default()
    } else {
        next_reset(|r| r.session_resets_at.as_deref(), "%H:%M")
    };
    let stale = counted.iter().find(|a| a.stale);
    finish(Usage {
        source: CHATGPT_PREFIX.into(),
        label: format!("ChatGPT (best of {})", counted.len()),
        configured: true,
        ok: true,
        stale: stale.is_some(),
        expired: stale.is_some_and(|a| a.expired),
        status: stale.map_or(0, |a| a.status),
        fetched_at: stale.map_or(first.fetched_at.clone(), |a| a.fetched_at.clone()),
        session: counted
            .iter()
            .map(|a| a.session.max(a.weekly))
            .min()
            .unwrap_or(0),
        weekly: mean(|a| a.weekly),
        session_reset,
        weekly_reset: next_reset(|r| r.weekly_resets_at.as_deref(), "%b %d"),
        ..Default::default()
    })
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

    let off = |source: &str| poll.disabled.covers(source);
    let claude = if poll.claude_configured && !off(claude::SOURCE) {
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
    let glm = if known(pi::GLM_SOURCE) && !off(pi::GLM_SOURCE) {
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
        .filter(|s| pi::is_chatgpt(s) && !off(s))
        .collect();
    sources.sort();
    sources.dedup();
    let accounts: Vec<Usage> = sources
        .into_iter()
        .map(|s| usage(s, &label(s, s), outcome(s), cache, now))
        .collect();

    let chatgpt = pool(&accounts, cache, now);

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

    let mut inactive: Vec<Usage> = cache
        .iter()
        .filter(|(source, _)| off(source))
        .map(|(source, (label, _))| {
            let mut u = usage(source, label, None, cache, now);
            u.expired = false;
            u.level = String::new();
            u.line = format!("{label}: inactive, last seen {}", u.fetched_at);
            u
        })
        .collect();
    inactive.sort_by_key(|u| {
        (
            u.source != claude::SOURCE,
            u.source != pi::GLM_SOURCE,
            u.source.clone(),
        )
    });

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
        inactive,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::poll::{Disabled, Polled};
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
            disabled: Disabled::default(),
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
            disabled: Disabled::default(),
            results: vec![polled("glm", Outcome::Failed(0))],
        };
        let status = build(&poll, &cache, now);
        assert_eq!((status.glm.session, status.glm.weekly), (0, 10));
        assert_eq!(status.peak, 0);
    }

    #[test]
    fn the_pool_reads_its_least_blocked_account() {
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
            disabled: Disabled::default(),
            results: vec![
                polled("chatgpt-2", Outcome::Fresh(cache["chatgpt-2"].1.clone())),
                polled("chatgpt-3", Outcome::Fresh(cache["chatgpt-3"].1.clone())),
                polled("chatgpt-4", Outcome::Expired),
            ],
        };
        let status = build(&poll, &cache, now);
        assert_eq!(status.accounts.len(), 3);
        assert_eq!(status.chatgpt.label, "ChatGPT (best of 3)");
        assert_eq!((status.chatgpt.session, status.chatgpt.weekly), (10, 10));
        assert_eq!(status.chatgpt.session_reset, "14:00");
        // chatgpt-4 is only cached, so the pool is partly stale.
        assert!(status.chatgpt.stale && status.chatgpt.expired);
    }

    fn pool_of(now: DateTime<Local>, accounts: &[(&str, f64, f64, i64, i64)]) -> UsageStatus {
        let mut cache = Cache::new();
        for &(source, session, weekly, session_hours, weekly_hours) in accounts {
            cache.insert(
                source.into(),
                (
                    source.into(),
                    UsageReading {
                        at: now.timestamp(),
                        session,
                        weekly,
                        session_resets_at: Some(
                            (now + Duration::hours(session_hours)).to_rfc3339(),
                        ),
                        weekly_resets_at: Some((now + Duration::hours(weekly_hours)).to_rfc3339()),
                    },
                ),
            );
        }
        let poll = Poll {
            claude_configured: false,
            disabled: Disabled::default(),
            results: cache
                .iter()
                .map(|(s, (_, r))| polled(s, Outcome::Fresh(r.clone())))
                .collect(),
        };
        build(&poll, &cache, now)
    }

    #[test]
    fn a_pool_with_every_account_blocked_is_full() {
        let now = Local.with_ymd_and_hms(2026, 12, 19, 12, 0, 0).unwrap();
        let status = pool_of(
            now,
            &[
                ("chatgpt-2", 0.0, 100.0, 5, 48),
                ("chatgpt-3", 100.0, 60.0, 3, 96),
                ("chatgpt-4", 100.0, 100.0, 1, 24),
            ],
        );
        assert_eq!(status.chatgpt.label, "ChatGPT (best of 3)");
        assert_eq!((status.chatgpt.session, status.chatgpt.weekly), (100, 87));
        // chatgpt-3 frees up when its session resets; the others wait on their week.
        assert_eq!(status.chatgpt.session_reset, "15:00");
        assert_eq!(status.chatgpt.level, "critical");
        assert_eq!(status.peak, 100);
    }

    #[test]
    fn a_blocked_pool_resetting_another_day_shows_the_date() {
        let now = Local.with_ymd_and_hms(2026, 12, 19, 12, 0, 0).unwrap();
        let status = pool_of(
            now,
            &[
                ("chatgpt-2", 0.0, 100.0, 5, 48),
                ("chatgpt-3", 100.0, 100.0, 3, 96),
            ],
        );
        assert_eq!(status.chatgpt.session, 100);
        assert_eq!(status.chatgpt.session_reset, "Dec 21 12:00");
    }

    #[test]
    fn a_pool_with_a_usable_account_reads_that_one() {
        let now = Local.with_ymd_and_hms(2026, 12, 19, 12, 0, 0).unwrap();
        let status = pool_of(
            now,
            &[
                ("chatgpt-2", 0.0, 100.0, 5, 48),
                ("chatgpt-3", 30.0, 70.0, 3, 96),
            ],
        );
        assert_eq!((status.chatgpt.session, status.chatgpt.weekly), (70, 85));
        assert_eq!(status.chatgpt.session_reset, "15:00");
    }

    #[test]
    fn disabled_sources_leave_the_bar_but_keep_their_history() {
        let now = Local.with_ymd_and_hms(2026, 12, 19, 12, 0, 0).unwrap();
        let mut cache = Cache::new();
        for source in ["claude", "chatgpt-2", "chatgpt-3"] {
            cache.insert(
                source.into(),
                (source.into(), reading(now, 40.0, Duration::hours(2))),
            );
        }
        let poll = Poll {
            claude_configured: true,
            disabled: Disabled(vec!["chatgpt".into()]),
            results: vec![polled("claude", Outcome::Fresh(cache["claude"].1.clone()))],
        };
        let status = build(&poll, &cache, now);
        assert!(status.claude.configured);
        assert!(!status.chatgpt.configured && status.accounts.is_empty());
        assert!(!status.tooltip.contains("chatgpt"));
        let inactive: Vec<_> = status.inactive.iter().map(|u| u.source.as_str()).collect();
        assert_eq!(inactive, ["chatgpt-2", "chatgpt-3"]);
        assert_eq!(status.inactive[0].session, 40);

        let only_one = Disabled(vec!["chatgpt-3".into()]);
        assert!(
            only_one.covers("chatgpt-3")
                && !only_one.covers("chatgpt-2")
                && !only_one.covers("chatgpt")
        );
    }
}
