//! When the heartbeat runs. Pure functions over local wall-clock time, so
//! the app's driver (one timer, nothing else) and the tests agree.
//!
//! * Every [`HeartbeatConfig::interval`] (default 30 minutes) while the app
//!   runs, only inside the active hours (default 07:00-23:00 local); a beat
//!   that falls outside waits for the next window start.
//! * Deferred while the user is typing ([`TYPING_QUIET`]) or Roder is busy
//!   ([`BUSY_RETRY`]).
//! * The **deep pass** belongs to the first beat after [`DEEP_HOUR`]:00
//!   local; when the app was not running then, the first beat after the next
//!   launch does it, even outside the active hours.

use chrono::{Duration as ChronoDuration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use rumomail_core::learn::HeartbeatConfig;
use rumomail_core::time::Timestamp;
use std::time::Duration;

/// The nightly deep pass belongs to the first heartbeat after this hour.
pub const DEEP_HOUR: u32 = 3;
/// A beat waits until the keyboard has been quiet this long.
pub const TYPING_QUIET: Duration = Duration::from_secs(20);
/// How long to wait before trying again while Roder is busy.
pub const BUSY_RETRY: Duration = Duration::from_secs(120);
/// The first beat after a launch that owes a deep pass waits this long, so
/// the launch itself stays fast.
pub const LAUNCH_DELAY: Duration = Duration::from_secs(90);

/// Local wall-clock time of `ts` in the system time zone.
pub fn local(ts: Timestamp) -> NaiveDateTime {
    chrono::Local
        .timestamp_millis_opt(ts.0)
        .earliest()
        .map(|d| d.naive_local())
        .unwrap_or_default()
}

/// The UTC offset (seconds) of the system time zone at `ts`.
pub fn local_offset_secs(ts: Timestamp) -> i32 {
    chrono::Local
        .timestamp_millis_opt(ts.0)
        .earliest()
        .map(|d| d.offset().local_minus_utc())
        .unwrap_or(0)
}

/// `ts` at a fixed UTC offset (tests, and the heartbeat, which takes the
/// offset once per beat).
pub fn at_offset(ts: Timestamp, offset_secs: i32) -> NaiveDateTime {
    chrono::DateTime::from_timestamp_millis(ts.0)
        .map(|d| d.naive_utc() + ChronoDuration::seconds(i64::from(offset_secs)))
        .unwrap_or_default()
}

fn minute_of_day(t: NaiveDateTime) -> u16 {
    use chrono::Timelike;
    (t.hour() * 60 + t.minute()) as u16
}

/// The first moment at or after `t` that is inside the active hours.
pub fn next_active(config: &HeartbeatConfig, t: NaiveDateTime) -> NaiveDateTime {
    if config.is_active(minute_of_day(t)) {
        return t;
    }
    let (start, _) = config.window();
    let start_time = NaiveTime::from_hms_opt(u32::from(start / 60), u32::from(start % 60), 0)
        .unwrap_or(NaiveTime::MIN);
    let today = t.date().and_time(start_time);
    if today > t {
        today
    } else {
        today + ChronoDuration::days(1)
    }
}

/// When the next beat is due: one interval after the last (now when there
/// was none), moved into the active hours.
pub fn next_beat(
    config: &HeartbeatConfig,
    now: NaiveDateTime,
    last: Option<NaiveDateTime>,
) -> NaiveDateTime {
    let interval =
        ChronoDuration::from_std(config.interval()).unwrap_or(ChronoDuration::minutes(30));
    let due = last.map_or(now, |last| (last + interval).max(now));
    next_active(config, due)
}

/// The day whose deep pass is owed at `now`: today after 03:00, else
/// yesterday.
pub fn deep_day(now: NaiveDateTime) -> NaiveDate {
    use chrono::Timelike;
    if now.hour() >= DEEP_HOUR {
        now.date()
    } else {
        now.date() - ChronoDuration::days(1)
    }
}

/// Whether a beat at `now` does the deep pass.
pub fn deep_due(now: NaiveDateTime, last_deep: Option<NaiveDate>) -> bool {
    last_deep.is_none_or(|last| last < deep_day(now))
}

/// Why a due beat waits, and for how long.
pub fn deferral(since_last_key: Option<Duration>, roder_busy: bool) -> Option<Duration> {
    if let Some(quiet) = since_last_key
        && quiet < TYPING_QUIET
    {
        return Some(TYPING_QUIET - quiet + Duration::from_secs(1));
    }
    roder_busy.then_some(BUSY_RETRY)
}

/// What the driver does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Sleep this long, then call [`plan`] again.
    Wait(Duration),
    /// Run a beat now; `deep` says whether it does the deep pass.
    Beat { deep: bool },
}

/// Everything the driver knows when its timer fires (or at launch).
#[derive(Clone, Debug)]
pub struct Moment {
    pub now: NaiveDateTime,
    pub last_beat: Option<NaiveDateTime>,
    pub last_deep: Option<NaiveDate>,
    pub since_last_key: Option<Duration>,
    pub roder_busy: bool,
    /// No beat has run since the app started.
    pub first_since_launch: bool,
}

/// The driver's one decision. A disabled heartbeat waits an hour and looks
/// again (so switching it back on needs no restart).
pub fn plan(config: &HeartbeatConfig, m: &Moment) -> Plan {
    if !config.enabled {
        return Plan::Wait(Duration::from_secs(3600));
    }
    let deep = deep_due(m.now, m.last_deep);
    // A launch that owes a deep pass runs one soon, active hours or not.
    let due = if deep && m.first_since_launch {
        m.now
    } else {
        next_beat(config, m.now, m.last_beat)
    };
    if due > m.now {
        let wait = (due - m.now).to_std().unwrap_or(Duration::from_secs(60));
        return Plan::Wait(wait.max(Duration::from_secs(1)));
    }
    if let Some(wait) = deferral(m.since_last_key, m.roder_busy) {
        return Plan::Wait(wait);
    }
    Plan::Beat { deep }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(day: u32, h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, day)
            .unwrap()
            .and_hms_opt(h, m, 0)
            .unwrap()
    }

    fn moment(now: NaiveDateTime, last: Option<NaiveDateTime>) -> Moment {
        Moment {
            now,
            last_beat: last,
            last_deep: Some(now.date()),
            since_last_key: None,
            roder_busy: false,
            first_since_launch: false,
        }
    }

    #[test]
    fn beats_every_interval_inside_the_active_hours() {
        let c = HeartbeatConfig::default();
        assert_eq!(next_beat(&c, t(20, 9, 0), None), t(20, 9, 0));
        assert_eq!(next_beat(&c, t(20, 9, 10), Some(t(20, 9, 0))), t(20, 9, 30));
        // Overdue: now.
        assert_eq!(next_beat(&c, t(20, 11, 0), Some(t(20, 9, 0))), t(20, 11, 0));
        // 22:50 + 30 min is outside: tomorrow at 07:00.
        assert_eq!(
            next_beat(&c, t(20, 22, 55), Some(t(20, 22, 50))),
            t(21, 7, 0)
        );
        // Before the window opens: today at 07:00.
        assert_eq!(next_beat(&c, t(20, 5, 0), None), t(20, 7, 0));
        assert_eq!(
            plan(&c, &moment(t(20, 9, 10), Some(t(20, 9, 0)))),
            Plan::Wait(Duration::from_secs(20 * 60))
        );
        assert_eq!(
            plan(&c, &moment(t(20, 9, 30), Some(t(20, 9, 0)))),
            Plan::Beat { deep: false }
        );
    }

    #[test]
    fn typing_and_a_busy_roder_defer_the_beat() {
        let c = HeartbeatConfig::default();
        let mut m = moment(t(20, 9, 30), Some(t(20, 9, 0)));
        m.since_last_key = Some(Duration::from_secs(5));
        assert_eq!(plan(&c, &m), Plan::Wait(Duration::from_secs(16)));
        m.since_last_key = Some(Duration::from_secs(60));
        m.roder_busy = true;
        assert_eq!(plan(&c, &m), Plan::Wait(BUSY_RETRY));
        m.roder_busy = false;
        assert_eq!(plan(&c, &m), Plan::Beat { deep: false });
    }

    #[test]
    fn the_deep_pass_is_the_first_beat_after_three_or_the_next_launch() {
        let c = HeartbeatConfig::default();
        // Last deep pass yesterday: the first beat today (07:00) is deep.
        let mut m = moment(t(20, 7, 0), Some(t(19, 22, 30)));
        m.last_deep = Some(NaiveDate::from_ymd_opt(2026, 12, 19).unwrap());
        assert_eq!(plan(&c, &m), Plan::Beat { deep: true });
        // At 02:00 the owed day is still yesterday.
        assert!(!deep_due(
            t(20, 2, 0),
            Some(NaiveDate::from_ymd_opt(2026, 12, 19).unwrap())
        ));
        assert!(deep_due(
            t(20, 3, 0),
            Some(NaiveDate::from_ymd_opt(2026, 12, 19).unwrap())
        ));
        // Missed (the app was closed for days): the launch runs it at once,
        // even at 01:00, outside the active hours.
        let launch = Moment {
            now: t(22, 1, 0),
            last_beat: Some(t(18, 22, 0)),
            last_deep: Some(NaiveDate::from_ymd_opt(2026, 12, 18).unwrap()),
            since_last_key: None,
            roder_busy: false,
            first_since_launch: true,
        };
        assert_eq!(plan(&c, &launch), Plan::Beat { deep: true });
        // Not owed at launch: wait for the window.
        let launch = Moment {
            last_deep: Some(NaiveDate::from_ymd_opt(2026, 12, 21).unwrap()),
            ..launch
        };
        assert_eq!(plan(&c, &launch), Plan::Wait(Duration::from_secs(6 * 3600)));
        // Never ran: deep.
        assert!(deep_due(t(20, 12, 0), None));
    }

    #[test]
    fn a_disabled_heartbeat_only_looks_again_later() {
        let c = HeartbeatConfig {
            enabled: false,
            ..HeartbeatConfig::default()
        };
        assert_eq!(
            plan(&c, &moment(t(20, 9, 0), None)),
            Plan::Wait(Duration::from_secs(3600))
        );
    }

    #[test]
    fn offsets_turn_timestamps_into_local_time() {
        let ts = Timestamp(1_797_768_000_000); // 2026-12-20 12:00 UTC
        assert_eq!(at_offset(ts, 0), t(20, 12, 0));
        assert_eq!(at_offset(ts, 3600), t(20, 13, 0));
        assert_eq!(at_offset(ts, -13 * 3600), t(19, 23, 0));
    }
}
