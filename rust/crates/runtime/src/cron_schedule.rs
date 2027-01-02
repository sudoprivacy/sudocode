//! Pure schedule math for the cron scheduler.
//!
//! Turns a [`CronEntry`]'s `schedule` + `kind` into a concrete "next fire
//! time" and decides whether an entry is due. No I/O and no firing —
//! those live in the scheduler/CLI. Kept pure so it is exhaustively
//! unit-testable with fixed timestamps.

use std::str::FromStr;

use chrono::{TimeZone, Utc};
use chrono_tz::Tz;

use crate::cron_registry::{CronEntry, CronKind};

/// Validate a `(kind, schedule, tz)` triple at create time so the CLI /
/// tool can reject bad input up front rather than silently never firing.
pub fn validate(kind: CronKind, schedule: &str, tz: Option<&str>) -> Result<(), String> {
    if let Some(tzname) = tz {
        tzname
            .parse::<Tz>()
            .map_err(|_| format!("unknown timezone: {tzname:?}"))?;
    }
    match kind {
        CronKind::Cron => {
            let six = to_six_field(schedule)
                .ok_or_else(|| format!("cron schedule must have 5 fields, got: {schedule:?}"))?;
            cron::Schedule::from_str(&six)
                .map_err(|e| format!("invalid cron expression {schedule:?}: {e}"))?;
            Ok(())
        }
        CronKind::Every => {
            let secs = schedule.trim().parse::<u64>().map_err(|_| {
                format!("`every` schedule must be integer seconds, got: {schedule:?}")
            })?;
            if secs == 0 {
                return Err("`every` interval must be > 0 seconds".to_owned());
            }
            Ok(())
        }
        CronKind::At => {
            schedule.trim().parse::<u64>().map_err(|_| {
                format!("`at` schedule must be a unix timestamp, got: {schedule:?}")
            })?;
            Ok(())
        }
    }
}

/// A zone only changes a calendar expression. For absolute deadlines and
/// intervals, changing the display zone or number formatting cannot re-arm them.
pub(crate) fn requires_rearm(
    current: &CronEntry,
    kind: CronKind,
    schedule: &str,
    zone: Option<&str>,
) -> Result<bool, String> {
    if kind == current.kind && schedule == current.schedule && zone == current.tz.as_deref() {
        return Ok(false);
    }
    validate(kind, schedule, zone)?;
    Ok(kind != current.kind
        || kind == CronKind::Cron
        || schedule.trim().parse::<u64>() != current.schedule.trim().parse::<u64>())
}

/// Next fire time (unix secs) strictly AFTER `after_secs`, or `None` if
/// the entry can never fire again (e.g. a one-shot already in the past,
/// or an unparseable schedule).
#[must_use]
pub fn next_run_after(entry: &CronEntry, after_secs: u64) -> Option<u64> {
    match entry.kind {
        CronKind::Cron => next_cron(&entry.schedule, entry.tz.as_deref(), after_secs),
        CronKind::Every => {
            let interval = entry
                .schedule
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)?;
            Some(after_secs.saturating_add(interval))
        }
        CronKind::At => {
            let at = entry.schedule.trim().parse::<u64>().ok()?;
            (at > after_secs).then_some(at)
        }
    }
}

/// The FIRST fire time when a job is (re-)armed (create / enable):
/// cron → next match after `now`; every → now + interval; at → the
/// timestamp itself. A past `at` is therefore returned as-is so a
/// one-shot missed while the scheduler was down still fires once on the
/// next tick, then self-disables — rather than being silently lost.
#[must_use]
pub fn first_run_at(entry: &CronEntry, now_secs: u64) -> Option<u64> {
    match entry.kind {
        CronKind::At => entry.schedule.trim().parse::<u64>().ok(),
        _ => next_run_after(entry, now_secs),
    }
}

/// A schedule's lifecycle is independent of the result of its last delivery.
/// A missed or interrupted one-shot also needs a new deadline to run again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScheduleState {
    Active,
    Paused,
    Finished,
}

#[must_use]
pub(crate) fn state(entry: &CronEntry) -> ScheduleState {
    if is_one_shot(entry) && entry.last_fire_id.is_some() && entry.next_run_at.is_none() {
        ScheduleState::Finished
    } else if entry.enabled {
        ScheduleState::Active
    } else {
        ScheduleState::Paused
    }
}

/// Is this entry due to fire at `now_secs`? Enabled and its scheduler-
/// maintained `next_run_at` has arrived. Entries whose `next_run_at` is
/// unset are NOT due until the scheduler computes it.
#[must_use]
pub fn is_due(entry: &CronEntry, now_secs: u64) -> bool {
    entry.enabled && entry.next_run_at.is_some_and(|n| n <= now_secs)
}

/// A one-shot (`At`) entry disables itself once fired.
#[must_use]
pub fn is_one_shot(entry: &CronEntry) -> bool {
    entry.kind == CronKind::At
}

fn next_cron(expr5: &str, tz: Option<&str>, after_secs: u64) -> Option<u64> {
    let six = to_six_field(expr5)?;
    let schedule = cron::Schedule::from_str(&six).ok()?;
    let after_utc = Utc
        .timestamp_opt(i64::try_from(after_secs).ok()?, 0)
        .single()?;
    if let Some(tzname) = tz {
        let tz: Tz = tzname.parse().ok()?;
        let after_tz = after_utc.with_timezone(&tz);
        let next = schedule.after(&after_tz).next()?;
        u64::try_from(next.with_timezone(&Utc).timestamp().max(0)).ok()
    } else {
        // No explicit tz → local machine time (matches CC's default).
        let after_local = after_utc.with_timezone(&chrono::Local);
        let next = schedule.after(&after_local).next()?;
        u64::try_from(next.with_timezone(&Utc).timestamp().max(0)).ok()
    }
}

/// Five-field expressions use Unix weekdays. The underlying parser uses
/// Sun=1 through Sat=7. Expand numeric ranges and steps before translating,
/// so e.g. 5-7, 0-6/2 and 1,7 all preserve their Unix meaning.
fn unix_weekdays(field: &str) -> Option<String> {
    if field == "*" || field == "?" {
        return Some(field.to_owned());
    }
    let day = |s: &str| -> Option<u8> {
        let named = [
            "Sunday",
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
        ];
        named
            .iter()
            .position(|name| s.eq_ignore_ascii_case(name) || s.eq_ignore_ascii_case(&name[..3]))
            .and_then(|i| u8::try_from(i).ok())
            .or_else(|| s.parse::<u8>().ok().filter(|v| *v <= 7))
    };
    let mut days = std::collections::BTreeSet::new();
    for item in field.split(',') {
        let (base, step) = match item.split_once('/') {
            Some((base, stride)) => (base, stride.parse::<usize>().ok().filter(|v| *v > 0)?),
            None => (item, 1),
        };
        let (start, end) = if base == "*" {
            (0, 6)
        } else if let Some((a, b)) = base.split_once('-') {
            let a = day(a)?;
            let b = if (b.eq_ignore_ascii_case("SUN") || b.eq_ignore_ascii_case("Sunday")) && a > 0
            {
                7
            } else {
                day(b)?
            };
            (a, b)
        } else {
            let n = day(base)?;
            (n, if item.contains('/') { 7 } else { n })
        };
        if end < start {
            return None;
        }
        days.extend((start..=end).step_by(step).map(|n| n % 7 + 1));
    }
    Some(
        days.into_iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(","),
    )
}

fn to_six_field(expr: &str) -> Option<String> {
    let fields: Vec<_> = expr.split_whitespace().collect();
    match fields.as_slice() {
        [m, h, dom, month, dow] => Some(format!("0 {m} {h} {dom} {month} {}", unix_weekdays(dow)?)),
        // An explicit seconds field has always selected the native dialect.
        [_, _, _, _, _, _] => Some(fields.join(" ")),
        _ => None,
    }
}

/// Before store v2 five-field jobs were interpreted as native weekdays.
/// Make that dialect explicit on load, retaining the old firing days.
pub(crate) fn preserve_native_weekdays(expr: &mut String) {
    let fields: Vec<_> = expr.split_whitespace().collect();
    if fields.len() == 5 && fields[4].bytes().any(|b| b.is_ascii_digit()) {
        *expr = format!("0 {}", fields.join(" "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron_registry::CronRegistry;

    fn entry(schedule: &str, kind: CronKind, tz: Option<&str>) -> CronEntry {
        let reg = CronRegistry::new();
        reg.create_full(crate::cron_registry::CronCreateParams {
            schedule: schedule.to_owned(),
            kind,
            prompt: "p".to_owned(),
            tz: tz.map(str::to_owned),
            ..Default::default()
        })
    }

    // 2026-01-01 00:00:00 UTC = 1767225600
    const T_2026_NEW_YEAR_UTC: u64 = 1_767_225_600;

    #[test]
    fn cron_top_of_hour_utc() {
        let e = entry("0 * * * *", CronKind::Cron, Some("UTC"));
        // 00:00:30 → next top-of-hour is 01:00:00
        let next = next_run_after(&e, T_2026_NEW_YEAR_UTC + 30).unwrap();
        assert_eq!(next, T_2026_NEW_YEAR_UTC + 3600);
    }

    #[test]
    fn cron_daily_9am_in_tz() {
        // "0 9 * * *" in Asia/Shanghai (UTC+8) fires at 01:00 UTC.
        let e = entry("0 9 * * *", CronKind::Cron, Some("Asia/Shanghai"));
        let next = next_run_after(&e, T_2026_NEW_YEAR_UTC).unwrap();
        // 2026-01-01 09:00 +08:00 == 2026-01-01 01:00:00 UTC
        assert_eq!(next, T_2026_NEW_YEAR_UTC + 3600);
    }

    #[test]
    fn every_interval_from_after() {
        let e = entry("300", CronKind::Every, None);
        let next = next_run_after(&e, 1_000).unwrap();
        assert_eq!(next, 1_300);
    }

    #[test]
    fn at_future_then_past() {
        let e = entry("2000", CronKind::At, None);
        assert_eq!(next_run_after(&e, 1_000), Some(2_000));
        // once we're past the timestamp it never fires again
        assert_eq!(next_run_after(&e, 2_000), None);
        assert_eq!(next_run_after(&e, 2_001), None);
    }

    #[test]
    fn is_due_respects_enabled_and_next_run() {
        let mut e = entry("0 * * * *", CronKind::Cron, Some("UTC"));
        e.next_run_at = Some(1_000);
        assert!(!is_due(&e, 999));
        assert!(is_due(&e, 1_000));
        assert!(is_due(&e, 1_001));
        e.enabled = false;
        assert!(!is_due(&e, 1_001));
        e.enabled = true;
        e.next_run_at = None;
        assert!(!is_due(&e, 1_001)); // never computed → not due
    }

    #[test]
    fn validation() {
        assert!(validate(CronKind::Cron, "0 * * * *", None).is_ok());
        assert!(validate(CronKind::Cron, "*/15 9-17 * * 1-5", Some("UTC")).is_ok());
        assert!(validate(CronKind::Cron, "not a cron", None).is_err());
        assert!(validate(CronKind::Cron, "0 * * *", None).is_err()); // 4 fields
        assert!(validate(CronKind::Cron, "0 * * * *", Some("Mars/Phobos")).is_err());
        assert!(validate(CronKind::Every, "60", None).is_ok());
        assert!(validate(CronKind::Every, "0", None).is_err());
        assert!(validate(CronKind::Every, "abc", None).is_err());
        assert!(validate(CronKind::At, "1767225600", None).is_ok());
        assert!(validate(CronKind::At, "soon", None).is_err());
    }

    #[test]
    fn first_run_arms_past_at_immediately() {
        // a one-shot scheduled in the past is armed to its own timestamp,
        // so it becomes due at once (missed-run catch-up) rather than lost.
        let e = entry("1000", CronKind::At, None);
        assert_eq!(first_run_at(&e, 5_000), Some(1_000));
        // whereas next_run_after (post-fire recompute) yields nothing.
        assert_eq!(next_run_after(&e, 5_000), None);
        // future at is armed to its time; every/cron arm to next occurrence.
        assert_eq!(
            first_run_at(&entry("9000", CronKind::At, None), 5_000),
            Some(9_000)
        );
        assert_eq!(
            first_run_at(&entry("300", CronKind::Every, None), 1_000),
            Some(1_300)
        );
    }

    #[test]
    fn is_one_shot_only_for_at() {
        assert!(is_one_shot(&entry("100", CronKind::At, None)));
        assert!(!is_one_shot(&entry("0 * * * *", CronKind::Cron, None)));
        assert!(!is_one_shot(&entry("60", CronKind::Every, None)));
    }
}
