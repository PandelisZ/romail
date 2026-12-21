//! Snooze: hide a conversation until a chosen time, then bring it back to
//! the top of the Inbox.
//!
//! ## Model
//!
//! * A snoozed thread carries the reserved Gmail user label
//!   [`crate::labels::ReservedLabel::Snoozed`] (`Romail/Snoozed`) and has lost
//!   `INBOX`. That is the whole server-side state, so every other mail client
//!   sees a consistent mailbox: the conversation is archived under a visible
//!   label, and removing the label or moving the thread back to the Inbox
//!   elsewhere un-snoozes it here as well.
//! * The **wake time is local** ([`SnoozedThread`], kept by the store). Gmail's
//!   API has no field for it. The account's sync worker wakes due threads
//!   (`MailStore::due_snoozes`) by queueing `Mutation::UnsnoozeThreads` with
//!   `resurfaced_at = now`, which removes the label, restores `INBOX` and makes
//!   the thread sort at the top (`ThreadSummary::resurfaced_at`).
//! * Consequence, stated in the UI: a thread snoozed on one Mac wakes when
//!   RumoMail runs on *that* Mac. Another RumoMail install sees the label (the
//!   thread is listed under Snoozed without a time) but does not know when to
//!   wake it. Overdue snoozes are woken at the next start.
//!
//! The preset arithmetic here is pure: the caller supplies the wall clock and
//! the local UTC offset ([`LocalClock`]), so it is testable and core stays
//! free of a time-zone database.

use crate::error::{Error, Result};
use crate::ids::ThreadKey;
use crate::search::{civil_from_days, days_from_civil};
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// One snoozed conversation as the store remembers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnoozedThread {
    pub key: ThreadKey,
    /// When the thread returns to the Inbox.
    pub wake_at: Timestamp,
    /// When the user snoozed it (for "snoozed 3 days ago").
    pub snoozed_at: Timestamp,
}

/// `[snooze]` in `config.toml`: what the presets mean.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnoozeConfig {
    /// "Later today" = now + this many hours.
    pub later_hours: u32,
    /// Local minute of day for "tomorrow", "this weekend", "next week"
    /// (default 08:00).
    pub morning_minute: u32,
    /// Local minute of day for "this evening" (default 18:00).
    pub evening_minute: u32,
    /// First day of the working week for "next week": 0 = Sunday … 6 =
    /// Saturday (default 1, Monday).
    pub week_start: u8,
}

impl Default for SnoozeConfig {
    fn default() -> Self {
        Self {
            later_hours: 3,
            morning_minute: 8 * 60,
            evening_minute: 18 * 60,
            week_start: 1,
        }
    }
}

/// The wall clock plus the local zone's current offset, supplied by the app
/// (`chrono::Local` there). Presets are computed with this one offset; a
/// daylight-saving change between now and the wake time shifts the result by
/// the size of the change, which the custom date picker does not suffer from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalClock {
    pub now: Timestamp,
    /// Seconds east of UTC.
    pub utc_offset_secs: i32,
}

impl LocalClock {
    const DAY_MS: i64 = 86_400_000;

    fn local_ms(&self) -> i64 {
        self.now.as_millis() + i64::from(self.utc_offset_secs) * 1000
    }
    /// Days since 1970-01-01 in local time.
    pub fn local_day(&self) -> i64 {
        self.local_ms().div_euclid(Self::DAY_MS)
    }
    /// Minute of the local day, 0..1440.
    pub fn minute_of_day(&self) -> u32 {
        (self.local_ms().rem_euclid(Self::DAY_MS) / 60_000) as u32
    }
    /// 0 = Sunday … 6 = Saturday, local.
    pub fn weekday(&self) -> u8 {
        (self.local_day() + 4).rem_euclid(7) as u8
    }
    /// The instant of `minute` on local day `day`.
    pub fn at(&self, day: i64, minute: u32) -> Timestamp {
        Timestamp(
            day * Self::DAY_MS + i64::from(minute.min(1439)) * 60_000
                - i64::from(self.utc_offset_secs) * 1000,
        )
    }
    /// The instant of a local civil date and minute of day; `None` for an
    /// impossible date (used by the custom picker).
    pub fn at_date(&self, year: i64, month: u32, day: u32, minute: u32) -> Option<Timestamp> {
        if !(1..=12).contains(&month) || day == 0 || minute >= 1440 {
            return None;
        }
        let days = days_from_civil(year, month, day);
        (civil_from_days(days) == (year, month, day)).then(|| self.at(days, minute))
    }
}

/// The snooze menu's fixed choices (`h` in the list and reader). "Custom…"
/// is a date and time the user types; validate it with [`validate_wake_time`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnoozePreset {
    LaterToday,
    ThisEvening,
    Tomorrow,
    ThisWeekend,
    NextWeek,
}

impl SnoozePreset {
    pub const ALL: [SnoozePreset; 5] = [
        SnoozePreset::LaterToday,
        SnoozePreset::ThisEvening,
        SnoozePreset::Tomorrow,
        SnoozePreset::ThisWeekend,
        SnoozePreset::NextWeek,
    ];

    pub fn title(self) -> &'static str {
        match self {
            SnoozePreset::LaterToday => "Later today",
            SnoozePreset::ThisEvening => "This evening",
            SnoozePreset::Tomorrow => "Tomorrow",
            SnoozePreset::ThisWeekend => "This weekend",
            SnoozePreset::NextWeek => "Next week",
        }
    }

    /// When this preset wakes a thread snoozed at `clock.now`. Always in the
    /// future.
    pub fn resolve(self, clock: LocalClock, config: &SnoozeConfig) -> Timestamp {
        let today = clock.local_day();
        let weekday = clock.weekday();
        // Days until the next `target` weekday, never 0.
        let days_until = |target: u8| -> i64 {
            let d = (i64::from(target) - i64::from(weekday)).rem_euclid(7);
            if d == 0 { 7 } else { d }
        };
        match self {
            SnoozePreset::LaterToday => clock.now.plus(Duration::from_secs(
                u64::from(config.later_hours.max(1)) * 3600,
            )),
            SnoozePreset::ThisEvening => {
                let tonight = clock.at(today, config.evening_minute);
                if tonight > clock.now {
                    tonight
                } else {
                    clock.at(today + 1, config.evening_minute)
                }
            }
            SnoozePreset::Tomorrow => clock.at(today + 1, config.morning_minute),
            SnoozePreset::ThisWeekend => {
                // A11: a weekend that has started is still "this weekend":
                // Saturday or Sunday before the morning time wakes this
                // morning; Saturday after it wakes on Sunday morning. On a
                // Sunday after the morning the weekend is over and the
                // preset is labelled "Next weekend" ([`Self::label`]), so
                // the week it adds is never silent.
                let before_morning = clock.minute_of_day() < config.morning_minute;
                match weekday {
                    6 | 0 if before_morning => clock.at(today, config.morning_minute),
                    6 => clock.at(today + 1, config.morning_minute),
                    _ => clock.at(today + days_until(6), config.morning_minute),
                }
            }
            SnoozePreset::NextWeek => clock.at(
                today + days_until(config.week_start % 7),
                config.morning_minute,
            ),
        }
    }

    /// The title to show at `clock.now`: [`Self::title`], except that "This
    /// weekend" reads "Next weekend" on a Sunday once the morning has passed
    /// (the weekend in progress is over, the preset is six days away).
    pub fn label(self, clock: LocalClock, config: &SnoozeConfig) -> &'static str {
        if self == SnoozePreset::ThisWeekend
            && clock.weekday() == 0
            && clock.minute_of_day() >= config.morning_minute
        {
            "Next weekend"
        } else {
            self.title()
        }
    }

    /// Presets worth offering now: "this evening" is dropped once the
    /// evening has started.
    pub fn available(clock: LocalClock, config: &SnoozeConfig) -> Vec<SnoozePreset> {
        Self::ALL
            .into_iter()
            .filter(|p| {
                *p != SnoozePreset::ThisEvening || clock.minute_of_day() < config.evening_minute
            })
            .collect()
    }

    /// What the snooze menu lists (A11): the [`Self::available`] presets
    /// with their wake times, sorted by wake time, with a preset dropped
    /// when an earlier-listed one wakes at the same minute (on a Saturday
    /// "Tomorrow" and "This weekend" are both Sunday morning; on a Sunday
    /// "Tomorrow" and "Next week" are both Monday morning). The first of
    /// [`Self::ALL`] wins a tie, so the more specific name is kept.
    pub fn offered(clock: LocalClock, config: &SnoozeConfig) -> Vec<(SnoozePreset, Timestamp)> {
        let mut out: Vec<(SnoozePreset, Timestamp)> = Self::available(clock, config)
            .into_iter()
            .map(|preset| (preset, preset.resolve(clock, config)))
            .collect();
        // Stable: equal times keep `ALL` order.
        out.sort_by_key(|(_, at)| *at);
        out.dedup_by_key(|(_, at)| at.as_millis().div_euclid(60_000));
        out
    }
}

/// Earliest and latest wake time accepted, relative to now.
pub const MIN_SNOOZE: Duration = Duration::from_secs(60);
pub const MAX_SNOOZE: Duration = Duration::from_secs(366 * 24 * 3600 * 2);

/// Check a wake time (preset or custom) before queueing the snooze.
/// `Error::Invalid` with a user-presentable message otherwise.
pub fn validate_wake_time(wake_at: Timestamp, now: Timestamp) -> Result<()> {
    if wake_at < now.plus(MIN_SNOOZE) {
        return Err(Error::Invalid("Pick a time in the future.".into()));
    }
    if wake_at > now.plus(MAX_SNOOZE) {
        return Err(Error::Invalid(
            "Pick a time within the next two years.".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wednesday 2026-12-16 14:30 local, UTC+1.
    fn clock() -> LocalClock {
        let offset = 3600;
        let local_ms = days_from_civil(2026, 12, 16) * 86_400_000 + (14 * 60 + 30) * 60_000;
        LocalClock {
            now: Timestamp(local_ms - i64::from(offset) * 1000),
            utc_offset_secs: offset,
        }
    }

    fn local(clock: LocalClock, t: Timestamp) -> ((i64, u32, u32), u32) {
        let c = LocalClock { now: t, ..clock };
        (civil_from_days(c.local_day()), c.minute_of_day())
    }

    #[test]
    fn clock_fields() {
        let c = clock();
        assert_eq!(civil_from_days(c.local_day()), (2026, 12, 16));
        assert_eq!(c.minute_of_day(), 14 * 60 + 30);
        assert_eq!(c.weekday(), 3, "a Wednesday");
        assert_eq!(c.at(c.local_day(), c.minute_of_day()), c.now);
        assert_eq!(
            c.at_date(2026, 12, 24, 9 * 60).map(|t| local(c, t)),
            Some(((2026, 12, 24), 540))
        );
        assert_eq!(c.at_date(2026, 2, 30, 0), None);
        assert_eq!(c.at_date(2026, 13, 1, 0), None);
        assert_eq!(c.at_date(2026, 1, 1, 1440), None);
    }

    #[test]
    fn presets_resolve_in_local_time() {
        let c = clock();
        let cfg = SnoozeConfig::default();
        let at = |p: SnoozePreset| local(c, p.resolve(c, &cfg));
        assert_eq!(
            SnoozePreset::LaterToday.resolve(c, &cfg),
            c.now.plus(Duration::from_secs(3 * 3600))
        );
        assert_eq!(at(SnoozePreset::ThisEvening), ((2026, 12, 16), 18 * 60));
        assert_eq!(at(SnoozePreset::Tomorrow), ((2026, 12, 17), 8 * 60));
        assert_eq!(at(SnoozePreset::ThisWeekend), ((2026, 12, 19), 8 * 60));
        assert_eq!(at(SnoozePreset::NextWeek), ((2026, 12, 21), 8 * 60));
        for p in SnoozePreset::ALL {
            assert!(p.resolve(c, &cfg) > c.now, "{p:?}");
            assert!(validate_wake_time(p.resolve(c, &cfg), c.now).is_ok());
            assert!(!p.title().is_empty());
        }
    }

    #[test]
    fn presets_never_resolve_to_today_when_today_is_the_target() {
        let cfg = SnoozeConfig::default();
        // Saturday 2026-12-19 20:00: the evening has passed and the week
        // start is a full step away.
        let mut c = clock();
        c.now = c.at(days_from_civil(2026, 12, 19), 20 * 60);
        assert_eq!(c.weekday(), 6);
        let at = |p: SnoozePreset| local(c, p.resolve(c, &cfg));
        assert_eq!(at(SnoozePreset::ThisEvening), ((2026, 12, 20), 18 * 60));
        // A11: Saturday evening's weekend is still in progress: Sunday.
        assert_eq!(at(SnoozePreset::ThisWeekend), ((2026, 12, 20), 8 * 60));
        assert_eq!(at(SnoozePreset::NextWeek), ((2026, 12, 21), 8 * 60));
        assert!(!SnoozePreset::available(c, &cfg).contains(&SnoozePreset::ThisEvening));
        assert_eq!(SnoozePreset::available(clock(), &cfg).len(), 5);
        // A Monday: "next week" is the following Monday.
        c.now = c.at(days_from_civil(2026, 12, 21), 9 * 60);
        assert_eq!(at_next_week(c, &cfg), (2026, 12, 28));
    }

    /// The clock at a local date and minute (UTC+1, like [`clock`]).
    fn clock_at(year: i64, month: u32, day: u32, minute: u32) -> LocalClock {
        let mut c = clock();
        c.now = c.at(days_from_civil(year, month, day), minute);
        c
    }

    #[test]
    fn the_weekend_in_progress_is_this_weekend_and_a_sunday_says_next_weekend() {
        let cfg = SnoozeConfig::default();
        let weekend = |c: LocalClock| local(c, SnoozePreset::ThisWeekend.resolve(c, &cfg));
        let label = |c: LocalClock| SnoozePreset::ThisWeekend.label(c, &cfg);

        // Saturday 07:00, before the morning: this morning.
        let sat_early = clock_at(2026, 12, 19, 7 * 60);
        assert_eq!(sat_early.weekday(), 6);
        assert_eq!(weekend(sat_early), ((2026, 12, 19), 8 * 60));
        assert_eq!(label(sat_early), "This weekend");
        // Saturday 10:00: Sunday morning, not a week away.
        let sat = clock_at(2026, 12, 19, 10 * 60);
        assert_eq!(weekend(sat), ((2026, 12, 20), 8 * 60));
        assert_eq!(label(sat), "This weekend");
        // Sunday 06:30: this morning.
        let sun_early = clock_at(2026, 12, 20, 6 * 60 + 30);
        assert_eq!(sun_early.weekday(), 0);
        assert_eq!(weekend(sun_early), ((2026, 12, 20), 8 * 60));
        assert_eq!(label(sun_early), "This weekend");
        // Sunday 11:00: the weekend is over; the next Saturday, and the
        // label says so.
        let sun = clock_at(2026, 12, 20, 11 * 60);
        assert_eq!(weekend(sun), ((2026, 12, 26), 8 * 60));
        assert_eq!(label(sun), "Next weekend");
        // A weekday keeps "This weekend" = Saturday morning.
        assert_eq!(weekend(clock()), ((2026, 12, 19), 8 * 60));
        assert_eq!(label(clock()), "This weekend");
        for c in [sat_early, sat, sun_early, sun, clock()] {
            assert!(SnoozePreset::ThisWeekend.resolve(c, &cfg) > c.now);
        }
    }

    #[test]
    fn offered_presets_are_sorted_by_time_without_same_minute_duplicates() {
        let cfg = SnoozeConfig::default();
        let names = |c: LocalClock| {
            SnoozePreset::offered(c, &cfg)
                .into_iter()
                .map(|(p, _)| p)
                .collect::<Vec<_>>()
        };
        use SnoozePreset::*;
        // Wednesday 14:30: all five, already in time order.
        assert_eq!(
            names(clock()),
            [LaterToday, ThisEvening, Tomorrow, ThisWeekend, NextWeek]
        );
        // Saturday 10:00: "Tomorrow" and "This weekend" are both Sunday
        // 08:00; one is kept.
        assert_eq!(
            names(clock_at(2026, 12, 19, 10 * 60)),
            [LaterToday, ThisEvening, Tomorrow, NextWeek]
        );
        // Sunday 11:00: "Tomorrow" and "Next week" are both Monday 08:00;
        // the next weekend sorts after them.
        assert_eq!(
            names(clock_at(2026, 12, 20, 11 * 60)),
            [LaterToday, ThisEvening, Tomorrow, ThisWeekend]
        );
        // Saturday 07:00: the weekend preset (08:00 today) sorts before
        // "Later today" (10:00).
        assert_eq!(
            names(clock_at(2026, 12, 19, 7 * 60)),
            [ThisWeekend, LaterToday, ThisEvening, Tomorrow, NextWeek]
        );
        // Friday 20:00: "Tomorrow" is Saturday 08:00 = "This weekend".
        assert_eq!(
            names(clock_at(2026, 12, 18, 20 * 60)),
            [LaterToday, Tomorrow, NextWeek]
        );
        for c in [
            clock(),
            clock_at(2026, 12, 19, 10 * 60),
            clock_at(2026, 12, 20, 11 * 60),
            clock_at(2026, 12, 18, 20 * 60),
        ] {
            let offered = SnoozePreset::offered(c, &cfg);
            assert!(offered.windows(2).all(|w| w[0].1 < w[1].1));
        }
    }

    fn at_next_week(c: LocalClock, cfg: &SnoozeConfig) -> (i64, u32, u32) {
        local(c, SnoozePreset::NextWeek.resolve(c, cfg)).0
    }

    #[test]
    fn wake_time_bounds() {
        let now = Timestamp::from_secs(1_800_000_000);
        assert!(validate_wake_time(now, now).is_err());
        assert!(validate_wake_time(now.minus(Duration::from_secs(5)), now).is_err());
        assert!(validate_wake_time(now.plus(Duration::from_secs(120)), now).is_ok());
        assert!(validate_wake_time(now.plus(Duration::from_secs(3 * 366 * 86_400)), now).is_err());
    }

    #[test]
    fn config_defaults_and_json() {
        let cfg: SnoozeConfig = serde_json::from_str(r#"{"later_hours":2}"#).unwrap();
        assert_eq!(cfg.later_hours, 2);
        assert_eq!(cfg.morning_minute, 480);
        let s = SnoozedThread {
            key: ThreadKey::new(crate::AccountId(1), "t1"),
            wake_at: Timestamp(9),
            snoozed_at: Timestamp(3),
        };
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<SnoozedThread>(&json).unwrap(), s);
    }
}
