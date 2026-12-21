//! Day sections of the conversation list: "Today", "Yesterday",
//! "Friday 18 December", "Earlier this month", "November", "May 2025".
//!
//! A row belongs to the section of its **sort date**
//! (`ThreadSummary::sort_date`, the order the store lists rows in), in local
//! time. That is the date the row shows on the right, except for a
//! conversation back from a snooze: it is listed (and filed) at the time it
//! came back, and says "Back" so the older date beside it is explained.
//! Grouping by anything other than the order would split a section in two.
//!
//! The sections, newest first:
//!
//! | Section | Rows |
//! |---|---|
//! | Upcoming | after today (scheduled, a sender's clock running ahead) |
//! | Today, Yesterday | |
//! | `Friday 18 December` | each of the five days before yesterday |
//! | Earlier this month | the rest of the current month |
//! | `November` | each earlier month of this year |
//! | `November 2025` | each month of an earlier year |
//!
//! Older mail is grouped by month so that a sparse old label does not get a
//! header above every row. Each section is one contiguous run of a list
//! sorted newest first, so whether a row starts a section depends only on
//! the row above it ([`starts_section`]): the list needs no knowledge of
//! rows it has not loaded.
//!
//! Pure functions; the thread list ([`super::ThreadList::day_header`]) maps
//! rows to sections, `row` stores each row's section when its page is built.

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone};
use rumomail_core::Timestamp;
use std::time::Duration;

/// The section a row is filed under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DayGroup {
    /// Later than today.
    Upcoming,
    Today,
    Yesterday,
    /// One of the five days before yesterday.
    Day(NaiveDate),
    /// Seven or more days ago, in the current month.
    EarlierThisMonth,
    /// An earlier month of the current year (1–12).
    Month(u32),
    /// A month of an earlier year.
    MonthOfYear(i32, u32),
}

impl DayGroup {
    /// The section of a local calendar date, seen on `today`.
    pub fn of_date(date: NaiveDate, today: NaiveDate) -> Self {
        match today.signed_duration_since(date).num_days() {
            days if days < 0 => DayGroup::Upcoming,
            0 => DayGroup::Today,
            1 => DayGroup::Yesterday,
            2..=6 => DayGroup::Day(date),
            _ if date.year() == today.year() && date.month() == today.month() => {
                DayGroup::EarlierThisMonth
            }
            _ if date.year() == today.year() => DayGroup::Month(date.month()),
            _ => DayGroup::MonthOfYear(date.year(), date.month()),
        }
    }

    /// The section of `ts`, seen at `now`, in the time zone `tz`.
    pub fn of_in<Tz: TimeZone>(ts: Timestamp, now: Timestamp, tz: &Tz) -> Option<Self> {
        Some(Self::of_date(date_in(ts, tz)?, date_in(now, tz)?))
    }

    /// The section of `ts`, seen at `now`, in local time. `None` for a
    /// time outside what the calendar can represent.
    pub fn of(ts: Timestamp, now: Timestamp) -> Option<Self> {
        Self::of_in(ts, now, &Local)
    }

    /// What the header says.
    pub fn label(self) -> String {
        match self {
            DayGroup::Upcoming => "Upcoming".to_owned(),
            DayGroup::Today => "Today".to_owned(),
            DayGroup::Yesterday => "Yesterday".to_owned(),
            DayGroup::Day(date) => date.format("%A %-d %B").to_string(),
            DayGroup::EarlierThisMonth => "Earlier this month".to_owned(),
            DayGroup::Month(month) => month_name(month).to_owned(),
            DayGroup::MonthOfYear(year, month) => format!("{} {year}", month_name(month)),
        }
    }
}

fn month_name(month: u32) -> &'static str {
    const NAMES: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    NAMES
        .get(month.wrapping_sub(1) as usize)
        .copied()
        .unwrap_or("")
}

/// The calendar date of `ts` in `tz`.
pub fn date_in<Tz: TimeZone>(ts: Timestamp, tz: &Tz) -> Option<NaiveDate> {
    tz.timestamp_millis_opt(ts.as_millis())
        .single()
        .map(|at| at.date_naive())
}

/// Whether a row filed under `this` starts a section, below a row filed
/// under `above` (`None`: it is the first row). A row whose section is not
/// known (`this` is `None`) starts nothing.
pub fn starts_section(above: Option<DayGroup>, this: Option<DayGroup>, first: bool) -> bool {
    match (this, above) {
        (None, _) => false,
        (Some(_), _) if first => true,
        (Some(this), Some(above)) => this != above,
        // The row above is not loaded: undecided until it is.
        (Some(_), None) => false,
    }
}

/// Where each section of `groups` (one per row, newest first) begins:
/// `(row, section)`, in one pass. What a fully loaded list draws.
pub fn section_starts(groups: &[DayGroup]) -> Vec<(usize, DayGroup)> {
    let mut starts = Vec::new();
    let mut above = None;
    for (ix, group) in groups.iter().enumerate() {
        if starts_section(above, Some(*group), ix == 0) {
            starts.push((ix, *group));
        }
        above = Some(*group);
    }
    starts
}

/// How long until the local date changes after `now` (the next local
/// midnight; across a daylight-saving change, the first instant of the next
/// day). At least one second.
pub fn until_next_day_in<Tz: TimeZone>(now: DateTime<Tz>) -> Duration {
    let tz = now.timezone();
    let next = now
        .date_naive()
        .succ_opt()
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .and_then(|midnight| {
            tz.from_local_datetime(&midnight).earliest().or_else(|| {
                // Midnight itself skipped (a DST change at 00:00): an hour on.
                tz.from_local_datetime(&(midnight + chrono::Duration::hours(1)))
                    .earliest()
            })
        });
    next.and_then(|next| next.signed_duration_since(&now).to_std().ok())
        .unwrap_or(Duration::from_secs(3600))
        .max(Duration::from_secs(1))
}

/// [`until_next_day_in`] for local time, now.
pub fn until_next_local_day() -> Duration {
    until_next_day_in(Local::now())
}

/// Today's local date.
pub fn local_today() -> Option<NaiveDate> {
    date_in(Timestamp::now(), &Local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    /// `y-m-d h:mi:s` in `tz`, as a timestamp.
    fn at(tz: &FixedOffset, y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> Timestamp {
        Timestamp::from_millis(
            tz.with_ymd_and_hms(y, m, d, h, mi, s)
                .single()
                .unwrap()
                .timestamp_millis(),
        )
    }

    #[test]
    fn today_and_yesterday_meet_at_local_midnight() {
        // East and west of UTC: the boundary is local midnight, not UTC's.
        for hours in [1, -8, 13] {
            let tz = FixedOffset::east_opt(hours * 3600).unwrap();
            let now = at(&tz, 2026, 12, 20, 0, 0, 30);
            let group = |ts| DayGroup::of_in(ts, now, &tz).unwrap();
            assert_eq!(group(at(&tz, 2026, 12, 20, 0, 0, 0)), DayGroup::Today);
            assert_eq!(
                group(at(&tz, 2026, 12, 19, 23, 59, 59)),
                DayGroup::Yesterday
            );
            assert_eq!(group(at(&tz, 2026, 12, 19, 0, 0, 0)), DayGroup::Yesterday);
            assert_eq!(
                group(at(&tz, 2026, 12, 18, 23, 59, 59)),
                DayGroup::Day(date(2026, 12, 18))
            );
            // Just before midnight the same message was today's.
            let before = at(&tz, 2026, 12, 19, 23, 59, 59);
            assert_eq!(
                DayGroup::of_in(before, before, &tz),
                Some(DayGroup::Today),
                "UTC{hours:+}"
            );
        }
    }

    #[test]
    fn the_last_week_is_by_day_then_by_month() {
        let today = date(2026, 12, 20);
        let group = |d| DayGroup::of_date(d, today);
        assert_eq!(group(date(2026, 12, 18)), DayGroup::Day(date(2026, 12, 18)));
        assert_eq!(group(date(2026, 12, 14)), DayGroup::Day(date(2026, 12, 14)));
        assert_eq!(group(date(2026, 12, 13)), DayGroup::EarlierThisMonth);
        assert_eq!(group(date(2026, 12, 1)), DayGroup::EarlierThisMonth);
        assert_eq!(group(date(2026, 11, 30)), DayGroup::Month(11));
        assert_eq!(group(date(2026, 1, 1)), DayGroup::Month(1));
        assert_eq!(group(date(2025, 12, 31)), DayGroup::MonthOfYear(2025, 12));
        assert_eq!(group(date(2019, 5, 2)), DayGroup::MonthOfYear(2019, 5));
        // The labels.
        assert_eq!(group(date(2026, 12, 18)).label(), "Friday 18 December");
        assert_eq!(group(date(2026, 12, 14)).label(), "Monday 14 December");
        assert_eq!(group(date(2026, 12, 3)).label(), "Earlier this month");
        assert_eq!(group(date(2026, 11, 3)).label(), "November");
        assert_eq!(group(date(2025, 11, 3)).label(), "November 2025");
        assert_eq!(DayGroup::Today.label(), "Today");
        assert_eq!(DayGroup::Yesterday.label(), "Yesterday");
    }

    #[test]
    fn early_in_a_month_the_week_reaches_into_the_last_one() {
        // 3 January: the five days before yesterday cross the new year,
        // and nothing of January is older than a week.
        let today = date(2027, 1, 3);
        let group = |d| DayGroup::of_date(d, today);
        assert_eq!(group(date(2027, 1, 1)), DayGroup::Day(date(2027, 1, 1)));
        assert_eq!(group(date(2026, 12, 28)), DayGroup::Day(date(2026, 12, 28)));
        assert_eq!(group(date(2026, 12, 28)).label(), "Monday 28 December");
        assert_eq!(group(date(2026, 12, 27)), DayGroup::MonthOfYear(2026, 12));
        assert_eq!(group(date(2026, 12, 27)).label(), "December 2026");
    }

    #[test]
    fn later_than_today_is_upcoming() {
        let tz = FixedOffset::east_opt(3600).unwrap();
        let now = at(&tz, 2026, 12, 20, 9, 0, 0);
        let group = |ts| DayGroup::of_in(ts, now, &tz).unwrap();
        // Later today is still today; tomorrow on is upcoming.
        assert_eq!(group(at(&tz, 2026, 12, 20, 23, 0, 0)), DayGroup::Today);
        assert_eq!(group(at(&tz, 2026, 12, 21, 0, 0, 0)), DayGroup::Upcoming);
        assert_eq!(group(at(&tz, 2027, 6, 1, 8, 0, 0)), DayGroup::Upcoming);
        assert_eq!(DayGroup::Upcoming.label(), "Upcoming");
    }

    #[test]
    fn sections_begin_where_the_group_changes() {
        let today = date(2026, 12, 20);
        let dates = [
            date(2026, 12, 21),
            date(2026, 12, 20),
            date(2026, 12, 20),
            date(2026, 12, 19),
            date(2026, 12, 16),
            date(2026, 12, 16),
            date(2026, 12, 2),
            date(2026, 11, 29),
            date(2026, 11, 2),
            date(2025, 3, 9),
            date(2025, 3, 1),
        ];
        let groups: Vec<DayGroup> = dates.iter().map(|d| DayGroup::of_date(*d, today)).collect();
        let starts: Vec<(usize, String)> = section_starts(&groups)
            .into_iter()
            .map(|(ix, group)| (ix, group.label()))
            .collect();
        assert_eq!(
            starts,
            [
                (0, "Upcoming".to_owned()),
                (1, "Today".to_owned()),
                (3, "Yesterday".to_owned()),
                (4, "Wednesday 16 December".to_owned()),
                (6, "Earlier this month".to_owned()),
                (7, "November".to_owned()),
                (9, "March 2025".to_owned()),
            ]
        );
        // Sparse old mail: one header per month, not per row.
        let sparse: Vec<DayGroup> = (1..=28)
            .rev()
            .map(|d| DayGroup::of_date(date(2024, 2, d), today))
            .collect();
        assert_eq!(section_starts(&sparse).len(), 1);
    }

    #[test]
    fn an_empty_list_has_no_sections() {
        assert!(section_starts(&[]).is_empty());
    }

    #[test]
    fn a_row_below_an_unloaded_row_starts_nothing_yet() {
        let today = Some(DayGroup::Today);
        let yesterday = Some(DayGroup::Yesterday);
        assert!(starts_section(None, today, true));
        assert!(starts_section(today, yesterday, false));
        assert!(!starts_section(today, today, false));
        assert!(!starts_section(None, yesterday, false));
        assert!(!starts_section(today, None, false));
        assert!(!starts_section(None, None, true));
    }

    #[test]
    fn the_next_day_starts_at_local_midnight() {
        let tz = FixedOffset::east_opt(-5 * 3600).unwrap();
        let now = tz.with_ymd_and_hms(2026, 12, 20, 23, 59, 0).unwrap();
        assert_eq!(until_next_day_in(now), Duration::from_secs(60));
        let now = tz.with_ymd_and_hms(2026, 12, 20, 0, 0, 0).unwrap();
        assert_eq!(until_next_day_in(now), Duration::from_secs(24 * 3600));
    }
}
