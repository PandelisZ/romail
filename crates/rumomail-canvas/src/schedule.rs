//! When the daily briefing is generated.
//!
//! Rules (contract):
//! * One briefing per local calendar day, generated at
//!   `CanvasConfig::briefing_minute` (minutes after local midnight, default
//!   07:30) when the app is running, or on the first open of the canvas that
//!   day if the app was not running then (a "catch-up" run, also
//!   `scheduled: true`).
//! * A day that already has a generated briefing is never generated again
//!   automatically; "Regenerate" is the user's.
//! * The engine's schedule thread sleeps until [`next_briefing_at`] (capped
//!   at 15 minutes per sleep so clock changes and sleep/wake are noticed);
//!   no polling faster than that, so idle CPU stays ~0.
//! * Scheduled runs are unattended: read-only mail tools and no shell unless
//!   `CanvasConfig::unattended_actions` (see `rumomail_core::canvas`).

use crate::doc::LocalDay;
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime};

pub fn local_day(at: NaiveDateTime) -> LocalDay {
    LocalDay {
        year: at.year(),
        month: at.month() as u8,
        day: at.day() as u8,
    }
}

pub fn naive_date(day: LocalDay) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(day.year, u32::from(day.month), u32::from(day.day))
}

/// The previous / next calendar day (past-days navigation, `[` and `]`).
pub fn shift_day(day: LocalDay, days: i64) -> Option<LocalDay> {
    let date = naive_date(day)?.checked_add_signed(Duration::days(days))?;
    Some(LocalDay {
        year: date.year(),
        month: date.month() as u8,
        day: date.day() as u8,
    })
}

/// What the schedule should do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    /// Generate today's briefing now.
    Now(LocalDay),
    /// Sleep until this local time.
    At(NaiveDateTime),
}

/// Given the local time, the configured minute and the last day that has a
/// generated briefing, decide whether to run now or when to wake.
pub fn next_briefing_at(now: NaiveDateTime, minute: u16, last_generated: Option<LocalDay>) -> Due {
    let minute = u32::from(minute.min(24 * 60 - 1));
    let at = NaiveTime::from_hms_opt(minute / 60, minute % 60, 0).unwrap_or(NaiveTime::MIN);
    let today = local_day(now);
    let todays_slot = now.date().and_time(at);
    let done_today = last_generated.is_some_and(|d| d >= today);
    if !done_today && now >= todays_slot {
        return Due::Now(today);
    }
    let next_date = if now < todays_slot && !done_today {
        now.date()
    } else {
        now.date() + Duration::days(1)
    };
    Due::At(next_date.and_time(at))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn schedule_runs_once_per_day_and_catches_up() {
        let day = LocalDay::parse("2026-12-19").unwrap();
        // Before the slot: sleep until 07:30 today.
        assert_eq!(
            next_briefing_at(at("2026-12-19 06:00"), 450, None),
            Due::At(at("2026-12-19 07:30"))
        );
        // After the slot without a briefing (app was closed): run now.
        assert_eq!(
            next_briefing_at(at("2026-12-19 11:00"), 450, None),
            Due::Now(day)
        );
        // Already generated today: tomorrow.
        assert_eq!(
            next_briefing_at(at("2026-12-19 11:00"), 450, Some(day)),
            Due::At(at("2026-12-20 07:30"))
        );
        // Generated yesterday, before today's slot: today.
        assert_eq!(
            next_briefing_at(at("2026-12-19 07:00"), 450, shift_day(day, -1)),
            Due::At(at("2026-12-19 07:30"))
        );
        // Month and year boundaries.
        assert_eq!(
            shift_day(LocalDay::parse("2026-12-31").unwrap(), 1),
            LocalDay::parse("2027-01-01")
        );
        assert_eq!(
            shift_day(LocalDay::parse("2026-03-01").unwrap(), -1),
            LocalDay::parse("2026-02-28")
        );
    }
}
