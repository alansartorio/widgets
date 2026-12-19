//! The on-disk store and the chart computation.
//!
//! The schema is one table of usage readings; the chart logic buckets those
//! readings into hourly (day) or daily (month) bars and reconstructs the
//! 5-hour session windows behind them, plus the 7-day windows behind those. The
//! bars and the sessions are ported from the old `claude-usage-history`
//! rust-script, so the numbers match what the eww popup showed.

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone, Timelike};
use rusqlite::Connection;

use crate::models::{Bar, Chart, Session, UsageReading, View, Week};
use crate::status::Cache;

/// How long the two kinds of window run for. A reset stamp minus one of these
/// is when that window opened.
const SESSION_LENGTH: Duration = Duration::hours(5);
const WEEK_LENGTH: Duration = Duration::days(7);
/// The endpoint reports the same reset with sub-second jitter, and occasionally
/// a minute either side of it. Two starts closer together than this are the
/// same window.
const JITTER: Duration = Duration::minutes(15);

/// When the window that resets at `resets_at` opened, rounded to the minute so
/// the jitter in the stamp doesn't turn one window into several.
fn window_start(resets_at: &str, length: Duration) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(resets_at)
        .ok()
        .map(|r| r.with_timezone(&Local) - length)
        .and_then(|s| s.with_second(0)?.with_nanosecond(0))
}

/// The 7-day windows that overlap `from`..`to`, each with the share of the
/// weekly limit it ended up spending.
///
/// This asks the table on its own rather than reading the chart's own readings,
/// because a week is longer than any chart: the week a Wednesday belongs to
/// opened the previous Saturday and closes on the next one, so that Wednesday's
/// readings only ever show part of it. Totalling what was in view is what made
/// the same week read differently from each of its days. The caller reaches a
/// full week past the chart at both ends, the way the reading query reaches a
/// full session past it for the 5-hour windows.
///
/// Taking the maximum is what makes the figure whole-window: the weekly
/// percentage is a running total inside a window, not a rate, so its largest
/// reading is where the window ended up (and, for the week still open, where it
/// stands now). SQLite groups the readings by their reset stamp to the minute —
/// the same rounding [`window_start`] does — which collapses thousands of
/// readings to one row per window before anything crosses into Rust; the
/// 15-minute merge then happens here, as it does for sessions.
fn weekly_windows(
    db: &Connection,
    source: &str,
    from: DateTime<Local>,
    to: DateTime<Local>,
) -> Result<Vec<(DateTime<Local>, DateTime<Local>, f64)>> {
    let mut query = db.prepare(
        "SELECT min(weekly_resets_at), max(weekly), max(at)
         FROM readings
         WHERE source = ?3 AND at >= ?1 AND at < ?2 AND weekly_resets_at IS NOT NULL
           AND weekly > 0
         GROUP BY substr(weekly_resets_at, 1, 16)",
    )?;
    let mut windows: Vec<(DateTime<Local>, f64, i64)> = query
        .query_map(
            rusqlite::params![from.timestamp(), to.timestamp(), source],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter_map(|(stamp, used, last)| {
            window_start(&stamp, WEEK_LENGTH).map(|start| (start, used, last))
        })
        .collect();
    windows.sort_by_key(|(start, _, _)| *start);

    let mut merged: Vec<(DateTime<Local>, f64, i64)> = Vec::new();
    for (start, used, last) in windows {
        match merged.last_mut() {
            Some((known, most, seen)) if start - *known < JITTER => {
                *most = most.max(used);
                *seen = (*seen).max(last);
            }
            _ => merged.push((start, used, last)),
        }
    }

    // A provider can reset the week early. Any reading after a window's last
    // one, and before its nominal end, belongs to something else: it ended there.
    let mut later = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM readings WHERE source = ?1 AND at > ?2 AND at < ?3)",
    )?;
    merged
        .into_iter()
        .map(|(start, used, last)| {
            let nominal = start + WEEK_LENGTH;
            let cut: bool = later.query_row(
                rusqlite::params![source, last, nominal.timestamp()],
                |row| row.get(0),
            )?;
            let end = match DateTime::from_timestamp(last, 0) {
                Some(last) if cut => last.with_timezone(&Local).min(nominal),
                _ => nominal,
            };
            Ok((start, end, used))
        })
        .collect()
}

/// Create the schema if it doesn't exist, moving the Claude-only `usage`
/// table of older versions into `readings`.
pub fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "BEGIN;
        CREATE TABLE IF NOT EXISTS readings (
            source            TEXT NOT NULL,
            at                INTEGER NOT NULL,
            session           REAL NOT NULL,
            weekly            REAL NOT NULL,
            session_resets_at TEXT,
            weekly_resets_at  TEXT,
            PRIMARY KEY (source, at)
        );
        CREATE TABLE IF NOT EXISTS sources (
            source TEXT PRIMARY KEY,
            label  TEXT NOT NULL
        );
        COMMIT;",
    )?;
    let legacy: bool = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'usage'",
        [],
        |row| row.get::<_, i64>(0).map(|n| n > 0),
    )?;
    if legacy {
        db.execute_batch(
            "BEGIN;
            INSERT OR IGNORE INTO readings
                SELECT 'claude', at, session, weekly, session_resets_at, weekly_resets_at FROM usage;
            INSERT OR IGNORE INTO sources VALUES ('claude', 'Claude');
            DROP TABLE usage;
            COMMIT;",
        )?;
    }
    Ok(())
}

/// Open the database at `path`, creating the schema on first use.
pub fn open(path: &std::path::Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let db = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    init(&db)?;
    Ok(db)
}

/// Append a reading. A re-poll within the same second overwrites the first.
pub fn record(db: &Connection, source: &str, label: &str, reading: &UsageReading) -> Result<()> {
    db.execute(
        "INSERT INTO sources (source, label) VALUES (?1, ?2)
         ON CONFLICT (source) DO UPDATE SET label = excluded.label",
        rusqlite::params![source, label],
    )?;
    db.execute(
        "INSERT OR REPLACE INTO readings
            (source, at, session, weekly, session_resets_at, weekly_resets_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![
            source,
            reading.at,
            reading.session,
            reading.weekly,
            reading.session_resets_at,
            reading.weekly_resets_at,
        ],
    )?;
    Ok(())
}

/// The newest reading of every source, to show while its endpoint is down.
pub fn latest(db: &Connection) -> Result<Cache> {
    let mut query = db.prepare(
        "SELECT r.source, coalesce(s.label, r.source), r.at, r.session, r.weekly,
                r.session_resets_at, r.weekly_resets_at
         FROM readings r LEFT JOIN sources s USING (source)
         WHERE r.at = (SELECT max(at) FROM readings WHERE source = r.source)",
    )?;
    let rows = query.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            (
                row.get::<_, String>(1)?,
                UsageReading {
                    at: row.get(2)?,
                    session: row.get(3)?,
                    weekly: row.get(4)?,
                    session_resets_at: row.get(5)?,
                    weekly_resets_at: row.get(6)?,
                },
            ),
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Compute one source's chart for a day or the last 30 days.
pub fn query_chart(db: &Connection, source: &str, view: &View) -> Result<Chart> {
    let today = Local::now().date_naive();
    let (day, buckets, bucket): (Option<NaiveDate>, i64, Duration) = match view {
        View::Day(d) => (Some(*d), 24, Duration::hours(1)),
        View::Month => (None, 30, Duration::days(1)),
    };

    let chart_start = match day {
        Some(day) => midnight(day),
        None => midnight(today) - Duration::days(buckets - 1),
    };
    let chart_end = chart_start + bucket * (buckets as i32);

    let mut burned = vec![0.0_f64; buckets as usize];
    let mut seen = vec![false; buckets as usize];

    // Reach 5h past the chart at both ends so a window straddling the boundary
    // is totalled correctly from either side, and the first bucket has an
    // earlier reading to measure its rise against.
    let mut query = db.prepare(
        "SELECT at, session, session_resets_at
         FROM readings WHERE source = ?3 AND at >= ?1 AND at < ?2 ORDER BY at",
    )?;
    let readings: Vec<(i64, f64, Option<String>)> = query
        .query_map(
            rusqlite::params![
                (chart_start - SESSION_LENGTH).timestamp(),
                (chart_end + SESSION_LENGTH).timestamp(),
                source,
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?
        .collect::<Result<Vec<_>, _>>()?;

    // Dedup window starts: the endpoint returns the same reset with sub-second
    // jitter, so round to the minute and merge anything within 15 minutes.
    // At 0% ChatGPT reports a reset of now + 5h that slides with every poll:
    // no window has opened yet.
    let window_of = |session: f64, resets_at: &Option<String>| {
        resets_at
            .as_deref()
            .filter(|_| session > 0.0)
            .and_then(|r| window_start(r, SESSION_LENGTH))
    };
    let mut window_starts: Vec<DateTime<Local>> = readings
        .iter()
        .filter_map(|(_, session, r)| window_of(*session, r))
        .collect();
    window_starts.sort();
    window_starts.dedup();
    window_starts.dedup_by(|later, earlier| *later - *earlier < JITTER);

    let mut window_burn = vec![0.0_f64; window_starts.len().max(1)];
    let mut previous: Option<f64> = None;
    for (at, session, resets_at) in &readings {
        let rise = previous
            .filter(|before| session > before)
            .map(|before| session - before);

        if let (Some(rise), Some(window)) = (
            rise,
            window_of(*session, resets_at)
                .map(|start| window_starts.partition_point(|known| *known <= start))
                .filter(|idx| *idx > 0),
        ) {
            window_burn[window - 1] += rise;
        }

        if let Some(slot) = DateTime::from_timestamp(*at, 0)
            .map(|t| t.with_timezone(&Local))
            .map(|t| (t - chart_start).num_seconds() / bucket.num_seconds())
            .filter(|slot| (0..buckets).contains(slot))
        {
            seen[slot as usize] = true;
            if let Some(rise) = rise {
                burned[slot as usize] += rise;
            }
        }
        previous = Some(*session);
    }

    // Weekly windows come from their own query, not from `readings`: see
    // [`weekly_windows`].
    let weekly = weekly_windows(
        db,
        source,
        chart_start - WEEK_LENGTH,
        chart_end + WEEK_LENGTH,
    )?;

    let peak = burned.iter().copied().fold(0.0_f64, f64::max);
    let bars: Vec<Bar> = (0..buckets)
        .map(|slot| {
            let start = chart_start + bucket * (slot as i32);
            let value = burned[slot as usize];
            let gap = !seen[slot as usize];
            let (label, when) = match day {
                Some(_) => (
                    start.format("%H").to_string(),
                    start.format("%H:00").to_string(),
                ),
                None => (
                    start.format("%d").to_string(),
                    start.format("%a %d %b").to_string(),
                ),
            };
            Bar {
                tooltip: if gap {
                    format!("{when} · —")
                } else {
                    format!("{when} · {value:.1}%")
                },
                label,
                value: (value * 10.0).round() / 10.0,
                pct: if peak > 0.0 {
                    (value / peak * 100.0).round() as i64
                } else {
                    0
                },
                gap,
                date: match day {
                    Some(_) => String::new(),
                    None => start.format("%Y-%m-%d").to_string(),
                },
                stack: Vec::new(),
            }
        })
        .collect();

    // Sessions are laid out in pixels (not buckets): a window opening at 16:50
    // begins five sixths of the way through the 16:00 bar. Only the day view has
    // them; the month view is just bars.
    let bar_width: i64 = if day.is_some() { 21 } else { 17 };
    let chart_width = bar_width * buckets;
    let span = (chart_end - chart_start).num_seconds() as f64;
    let across = |at: DateTime<Local>| -> f64 {
        ((at - chart_start).num_seconds() as f64 / span * chart_width as f64)
            .clamp(0.0, chart_width as f64)
    };

    let mut sessions: Vec<Session> = Vec::new();
    let mut lead_px = 0;
    if day.is_some() {
        let mut cursor = 0.0_f64;
        for (index, start) in window_starts.iter().enumerate() {
            let end = *start + SESSION_LENGTH;
            if end <= chart_start || *start >= chart_end {
                continue;
            }
            let right = across(end);
            if sessions.is_empty() {
                lead_px = across(*start).round() as i64;
                cursor = across(*start);
            }
            // Rectangles sit end to end, so an overlap is cut off the later
            // one instead of pushing it past its real start.
            let left = across(*start).max(cursor);
            let gap = (left - cursor).round().max(0.0) as i64;
            let width = (right - left).round().max(1.0) as i64;
            let burned_here = window_burn.get(index).copied().unwrap_or(0.0);
            sessions.push(Session {
                gap,
                width,
                band: index % 2 == 1,
                opens: *start >= chart_start,
                closes: end <= chart_end,
                label: if width >= 30 {
                    format!("{burned_here:.0}%")
                } else {
                    String::new()
                },
                tooltip: format!(
                    "{} → {} · {burned_here:.0}%",
                    start.format("%H:%M"),
                    end.format("%H:%M")
                ),
            });
            cursor = right.max(cursor);
        }
    }

    // Weekly windows, laid out the same way but by absolute left edge, and in
    // both views: a day sits inside one (two, if the reset falls in it), a month
    // spans four or five. Both edges are clamped to the chart by `across`, so a
    // window that opened before it starts at 0 and one still open runs to the
    // right edge; `opens`/`closes` are what tell the two apart from an edge that
    // is the window's own.
    let weeks: Vec<Week> = weekly
        .iter()
        .filter_map(|(start, end, used)| {
            let end = *end;
            if end <= chart_start || *start >= chart_end {
                return None;
            }
            let left = across(*start);
            let width = (across(end) - left).round().max(1.0) as i64;
            Some(Week {
                x: left.round() as i64,
                width,
                opens: *start >= chart_start,
                closes: end <= chart_end,
                // Which shade this window gets is decided by the window itself,
                // not by its place in the list: consecutive weeks are exactly
                // 7 days apart, so this alternates, and it alternates the same
                // way whichever day or month the window is being shown under.
                band: (start.timestamp() / WEEK_LENGTH.num_seconds()).rem_euclid(2) == 1,
                // Named while there's room for the word, so the strip's second
                // row of percentages says what it is measuring.
                label: match width {
                    w if w >= 56 => format!("week {used:.0}%"),
                    w if w >= 28 => format!("{used:.0}%"),
                    _ => String::new(),
                },
                tooltip: format!(
                    "{} → {} · {used:.0}% of the weekly limit",
                    start.format("%a %d %b %H:%M"),
                    end.format("%a %d %b %H:%M")
                ),
            })
        })
        .collect();

    Ok(Chart {
        range: if day.is_some() { "day" } else { "month" }.to_string(),
        date: day.map(|d| d.to_string()).unwrap_or_default(),
        title: match day {
            Some(d) if d == today => "today".to_string(),
            Some(d) => midnight(d).format("%a %d %b").to_string(),
            None => "30 days".to_string(),
        },
        previous: day
            .map(|d| (d - Duration::days(1)).to_string())
            .unwrap_or_default(),
        next: day
            .filter(|d| *d < today)
            .map(|d| (d + Duration::days(1)).to_string())
            .unwrap_or_default(),
        total: (burned.iter().sum::<f64>() * 10.0).round() / 10.0,
        peak: (peak * 10.0).round() / 10.0,
        bar_width,
        chart_width,
        lead_px,
        now_px: Some(Local::now())
            .filter(|now| (chart_start..chart_end).contains(now))
            .map(across),
        weeks,
        sessions,
        bars,
        series: Vec::new(),
    })
}

/// Every subscription in `sources` (`(source, label)`) stacked into one chart.
/// Sessions and weekly windows are per subscription, so this has neither.
pub fn query_combined(db: &Connection, sources: &[(String, String)], view: &View) -> Result<Chart> {
    let charts = sources
        .iter()
        .map(|(source, _)| query_chart(db, source, view))
        .collect::<Result<Vec<_>>>()?;
    let Some(first) = charts.first() else {
        return query_chart(db, crate::models::ALL, view);
    };

    let totals: Vec<f64> = (0..first.bars.len())
        .map(|i| charts.iter().map(|c| c.bars[i].value).sum())
        .collect();
    let peak = totals.iter().copied().fold(0.0_f64, f64::max);
    let bars = first
        .bars
        .iter()
        .enumerate()
        .map(|(i, bar)| {
            let gap = charts.iter().all(|c| c.bars[i].gap);
            let when = bar.tooltip.split(" · ").next().unwrap_or_default();
            let parts: Vec<String> = charts
                .iter()
                .zip(sources)
                .filter(|(c, _)| c.bars[i].value > 0.0)
                .map(|(c, (_, label))| format!("{label} {:.1}%", c.bars[i].value))
                .collect();
            Bar {
                label: bar.label.clone(),
                value: (totals[i] * 10.0).round() / 10.0,
                pct: if peak > 0.0 {
                    (totals[i] / peak * 100.0).round() as i64
                } else {
                    0
                },
                gap,
                date: bar.date.clone(),
                tooltip: match (gap, parts.is_empty()) {
                    (true, _) => format!("{when} · —"),
                    (false, true) => format!("{when} · 0%"),
                    (false, false) => format!("{when}\n{}", parts.join("\n")),
                },
                stack: charts.iter().map(|c| c.bars[i].value).collect(),
            }
        })
        .collect();

    Ok(Chart {
        total: (totals.iter().sum::<f64>() * 10.0).round() / 10.0,
        peak: (peak * 10.0).round() / 10.0,
        lead_px: 0,
        weeks: Vec::new(),
        sessions: Vec::new(),
        bars,
        series: sources.to_vec(),
        ..first.clone()
    })
}

fn midnight(day: NaiveDate) -> DateTime<Local> {
    Local
        .from_local_datetime(&day.and_hms_opt(0, 0, 0).expect("midnight exists"))
        .earliest()
        .expect("midnight falls somewhere in the day")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_claude_only_table_moves_into_readings() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE usage (at INTEGER PRIMARY KEY, session REAL NOT NULL, weekly REAL NOT NULL,
                                 session_resets_at TEXT, weekly_resets_at TEXT);
             INSERT INTO usage VALUES (100, 12.0, 3.0, NULL, NULL);",
        )
        .unwrap();
        init(&db).unwrap();
        init(&db).unwrap();
        let latest = latest(&db).unwrap();
        assert_eq!(latest["claude"].0, "Claude");
        assert_eq!(latest["claude"].1.session, 12.0);

        let reading = UsageReading {
            at: 200,
            session: 1.0,
            weekly: 2.0,
            session_resets_at: None,
            weekly_resets_at: None,
        };
        record(&db, "glm", "GLM", &reading).unwrap();
        let latest = super::latest(&db).unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!(latest["glm"].1.at, 200);
    }

    #[test]
    fn idle_sliding_resets_open_no_session() {
        let db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        let at = |h: u32, m: u32| {
            midnight(day) + Duration::hours(h.into()) + Duration::minutes(m.into())
        };
        let real_reset = at(14, 5).to_rfc3339();
        for step in 0..30 {
            let t = at(8, 0) + Duration::minutes(5 * step);
            let idle = t < at(9, 5);
            let reading = UsageReading {
                at: t.timestamp(),
                session: if idle { 0.0 } else { step as f64 },
                weekly: 1.0,
                session_resets_at: Some(if idle {
                    (t + SESSION_LENGTH).to_rfc3339()
                } else {
                    real_reset.clone()
                }),
                weekly_resets_at: None,
            };
            record(&db, "chatgpt-2", "Work", &reading).unwrap();
        }

        let chart = query_chart(&db, "chatgpt-2", &View::Day(day)).unwrap();
        assert_eq!(chart.sessions.len(), 1);
        let px_at_905 = (9.0 * 60.0 + 5.0) / (24.0 * 60.0) * chart.chart_width as f64;
        assert_eq!(chart.lead_px, px_at_905.round() as i64);
    }

    #[test]
    fn an_early_weekly_reset_ends_the_week_and_idle_resets_open_none() {
        let db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        let at = |h: i64, m: i64| midnight(day) + Duration::hours(h) + Duration::minutes(m);
        let old_reset = (at(0, 0) + Duration::days(6)).to_rfc3339();
        let new_reset = (at(21, 0) + WEEK_LENGTH).to_rfc3339();
        for step in 0..60 {
            let t = at(17, 0) + Duration::minutes(5 * step);
            let (weekly, reset) = match t {
                t if t < at(19, 0) => (50.0, old_reset.clone()),
                t if t < at(21, 0) => (0.0, (t + WEEK_LENGTH).to_rfc3339()),
                _ => (2.0, new_reset.clone()),
            };
            let reading = UsageReading {
                at: t.timestamp(),
                session: 0.0,
                weekly,
                session_resets_at: None,
                weekly_resets_at: Some(reset),
            };
            record(&db, "chatgpt-2", "Work", &reading).unwrap();
        }
        let chart = query_chart(&db, "chatgpt-2", &View::Day(day)).unwrap();
        assert_eq!(chart.weeks.len(), 2);
        let (old, new) = (&chart.weeks[0], &chart.weeks[1]);
        let px = |h: f64| (h / 24.0 * chart.chart_width as f64).round() as i64;
        assert!(old.closes);
        assert_eq!(old.x + old.width, px(18.0 + 55.0 / 60.0));
        assert_eq!(new.x, px(21.0));
    }

    #[test]
    fn combined_stacks_each_source() {
        let db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        let ten = midnight(day) + Duration::hours(10);
        let reset = (ten + Duration::hours(4)).to_rfc3339();
        for (source, rises) in [("claude", [1.0, 4.0]), ("glm", [2.0, 3.0])] {
            for (step, session) in rises.into_iter().enumerate() {
                let reading = UsageReading {
                    at: (ten + Duration::minutes(10 * step as i64)).timestamp(),
                    session,
                    weekly: 1.0,
                    session_resets_at: Some(reset.clone()),
                    weekly_resets_at: None,
                };
                record(&db, source, source, &reading).unwrap();
            }
        }
        let sources = [
            ("claude".into(), "Claude".into()),
            ("glm".into(), "GLM".into()),
        ];
        let chart = query_combined(&db, &sources, &View::Day(day)).unwrap();
        assert_eq!(chart.bars[10].stack, [3.0, 1.0]);
        assert_eq!(chart.bars[10].value, 4.0);
        assert!(chart.bars[9].gap);
        assert!(chart.sessions.is_empty() && chart.weeks.is_empty());
        assert_eq!(chart.series.len(), 2);
    }
}
