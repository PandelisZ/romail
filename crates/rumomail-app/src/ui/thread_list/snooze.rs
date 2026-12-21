//! Snooze: the `h` picker (presets plus a typed date and time) and how wake
//! times are written in rows.
//!
//! The picker is the generic [`Picker`]: the presets
//! (`SnoozePreset::available`) with the time each resolves to, and, as soon
//! as the text in the field reads as a time, one more row for exactly that
//! time. Everything is typed: `tomorrow 9`, `fri 14:30`, `24 dec`, `in 3h`,
//! `2027-01-05 08:00`. [`parse_when`] is the grammar; it is pure (the clock
//! is an argument) and has its own tests.

use super::picker::{Picker, PickerEvent, PickerItem};
use crate::format;
use crate::state::{AppState, Mailbox};
use crate::ui::components::IconName;
use chrono::{Local, Offset, TimeZone};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Subscription, Window,
    prelude::*,
};
use rumomail_core::mutation::MailAction;
use rumomail_core::search::days_from_civil;
use rumomail_core::snooze::{LocalClock, SnoozeConfig, SnoozePreset, validate_wake_time};
use rumomail_core::{ThreadKey, Timestamp};
use std::time::Duration;

/// The wall clock with the local zone's offset right now.
pub fn local_clock() -> LocalClock {
    let now = Timestamp::now();
    let offset = Local
        .timestamp_millis_opt(now.as_millis())
        .single()
        .map_or(0, |date| date.offset().fix().local_minus_utc());
    LocalClock {
        now,
        utc_offset_secs: offset,
    }
}

/// A wake or send time for a row: `14:05` today, `Tue 08:00` within a week,
/// `24 Dec, 08:00` this year, the full date after that.
pub fn format_when(at: Timestamp, now: Timestamp) -> String {
    let (Some(date), Some(today)) = (
        Local.timestamp_millis_opt(at.as_millis()).single(),
        Local.timestamp_millis_opt(now.as_millis()).single(),
    ) else {
        return String::new();
    };
    let days = date
        .date_naive()
        .signed_duration_since(today.date_naive())
        .num_days();
    if days == 0 {
        date.format("%H:%M").to_string()
    } else if days == 1 {
        date.format("tomorrow %H:%M").to_string()
    } else if (2..7).contains(&days) {
        date.format("%a %H:%M").to_string()
    } else if (7..300).contains(&days) || (-300..0).contains(&days) {
        date.format("%-d %b, %H:%M").to_string()
    } else {
        format::full_date(at)
    }
}

const WEEKDAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];
const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

/// `word` names an entry of `names` by at least its first three letters.
fn named(word: &str, names: &[&str]) -> Option<usize> {
    if word.len() < 3 {
        return None;
    }
    names.iter().position(|name| name.starts_with(word))
}

/// `9`, `9am`, `9:30`, `14:00`, `9.30pm`, `noon`, `midnight` → minute of day.
fn parse_time(word: &str) -> Option<u32> {
    match word {
        "noon" | "midday" => return Some(12 * 60),
        "midnight" => return Some(0),
        _ => {}
    }
    let (digits, suffix) = match word {
        w if w.ends_with("am") => (&w[..w.len() - 2], Some(false)),
        w if w.ends_with("pm") => (&w[..w.len() - 2], Some(true)),
        w if w.ends_with('a') && w.len() > 1 => (&w[..w.len() - 1], Some(false)),
        w if w.ends_with('p') && w.len() > 1 => (&w[..w.len() - 1], Some(true)),
        w => (w, None),
    };
    let (hour, minute) = match digits.split_once([':', '.']) {
        Some((h, m)) if m.len() == 2 => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        Some(_) => return None,
        None => (digits.parse::<u32>().ok()?, 0),
    };
    if digits.is_empty() || minute > 59 {
        return None;
    }
    let hour = match suffix {
        Some(pm) => {
            if !(1..=12).contains(&hour) {
                return None;
            }
            (hour % 12) + if pm { 12 } else { 0 }
        }
        None if hour <= 23 => hour,
        None => return None,
    };
    Some(hour * 60 + minute)
}

/// `3h`, `45m`, `2d`, `1w` (also with the unit as its own word).
fn parse_span(number: &str, unit: &str) -> Option<Duration> {
    let n: u64 = number.parse().ok()?;
    let secs = match unit {
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86_400,
        "w" | "wk" | "week" | "weeks" => 7 * 86_400,
        _ => return None,
    };
    (n > 0 && n <= 10_000).then(|| Duration::from_secs(n * secs))
}

fn split_number_unit(word: &str) -> Option<(&str, &str)> {
    let digits = word.chars().take_while(char::is_ascii_digit).count();
    (digits > 0 && digits < word.len()).then(|| word.split_at(digits))
}

/// Read a typed wake time. `None` when the text is not (yet) a time; the
/// caller still has to check the range (`validate_wake_time`).
///
/// * a span from now: `in 3h`, `45m`, `2 days`, `1w`;
/// * a day: `today`, `tonight`, `tomorrow`, a weekday (`fri`, `next mon`),
///   a date (`24 dec`, `dec 24`, `24/12`, `24.12.2027`, `2027-01-05`);
/// * a time of day: `9`, `9am`, `14:30`, `noon`;
/// * a day and a time in either order. A day alone means the morning
///   (`SnoozeConfig::morning_minute`); a time alone means today, or
///   tomorrow when it has passed.
pub fn parse_when(text: &str, clock: LocalClock, config: &SnoozeConfig) -> Option<Timestamp> {
    let lowered = text.trim().to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|word| !word.is_empty() && !matches!(*word, "at" | "on" | "the" | "@"))
        .collect();
    if words.is_empty() {
        return None;
    }
    // A span from now.
    let span_words = words.strip_prefix(&["in"]).unwrap_or(&words);
    let span = match span_words {
        [one] => split_number_unit(one).and_then(|(n, unit)| parse_span(n, unit)),
        [number, unit] => parse_span(number, unit),
        _ => None,
    };
    if let Some(span) = span {
        return Some(clock.now.plus(span));
    }
    if words.first() == Some(&"in") {
        return None;
    }

    let today = clock.local_day();
    let mut day: Option<i64> = None;
    let mut minute: Option<u32> = None;
    let mut default_minute = config.morning_minute;
    let mut ix = 0;
    while ix < words.len() {
        let word = words[ix];
        let next = words.get(ix + 1).copied();
        let mut used = 1;
        let set_day = |slot: &mut Option<i64>, value: i64| {
            if slot.is_some() {
                return false;
            }
            *slot = Some(value);
            true
        };
        let ok = if word == "today" {
            set_day(&mut day, today)
        } else if word == "tonight" {
            default_minute = config.evening_minute;
            set_day(&mut day, today)
        } else if matches!(word, "tomorrow" | "tmr" | "tmrw" | "tom") {
            set_day(&mut day, today + 1)
        } else if word == "next" && next == Some("week") {
            used = 2;
            let start = i64::from(config.week_start % 7);
            let ahead = (start - i64::from(clock.weekday())).rem_euclid(7);
            set_day(&mut day, today + if ahead == 0 { 7 } else { ahead })
        } else if word == "next" && next.and_then(|w| named(w, &WEEKDAYS)).is_some() {
            // "next fri" is the coming Friday, like the bare weekday.
            true
        } else if let Some(weekday) = named(word, &WEEKDAYS) {
            let ahead = (weekday as i64 - i64::from(clock.weekday())).rem_euclid(7);
            set_day(&mut day, today + if ahead == 0 { 7 } else { ahead })
        } else if let Some(month) = named(word, &MONTHS) {
            // "dec 24"
            let date = next.and_then(|w| {
                w.trim_end_matches(['.', 's', 't', 'h', 'n', 'd', 'r'])
                    .parse::<u32>()
                    .ok()
            })?;
            used = 2;
            match civil_day(clock, None, month as u32 + 1, date) {
                Some(value) => set_day(&mut day, value),
                None => false,
            }
        } else if let Some(month) = next.and_then(|w| named(w, &MONTHS)) {
            // "24 dec"
            let Ok(date) = word
                .trim_end_matches(['.', 's', 't', 'h', 'n', 'd', 'r'])
                .parse::<u32>()
            else {
                return None;
            };
            used = 2;
            match civil_day(clock, None, month as u32 + 1, date) {
                Some(value) => set_day(&mut day, value),
                None => false,
            }
        } else if let Some(value) = parse_numeric_date(word, clock) {
            set_day(&mut day, value)
        } else if let Some(value) = parse_time(word) {
            if minute.is_some() {
                false
            } else {
                // "9 pm" as two words.
                let hour = value / 60;
                let value = match next {
                    Some(half @ ("am" | "pm")) if (1..=12).contains(&hour) => {
                        used = 2;
                        (hour % 12) * 60 + value % 60 + if half == "pm" { 12 * 60 } else { 0 }
                    }
                    _ => value,
                };
                minute = Some(value);
                true
            }
        } else {
            false
        };
        if !ok {
            return None;
        }
        ix += used;
    }
    match (day, minute) {
        (Some(day), Some(minute)) => Some(clock.at(day, minute)),
        (Some(day), None) => {
            let at = clock.at(day, default_minute);
            // "today" after the morning has passed has no sensible default.
            (at > clock.now).then_some(at)
        }
        (None, Some(minute)) => {
            let at = clock.at(today, minute);
            Some(if at > clock.now {
                at
            } else {
                clock.at(today + 1, minute)
            })
        }
        (None, None) => None,
    }
}

/// The local day number of a date; without a year, the next time that date
/// comes round.
fn civil_day(clock: LocalClock, year: Option<i64>, month: u32, day: u32) -> Option<i64> {
    let today = clock.local_day();
    let (this_year, _, _) = rumomail_core::search::civil_from_days(today);
    let valid = |year: i64| {
        let days = days_from_civil(year, month, day);
        (rumomail_core::search::civil_from_days(days) == (year, month, day)).then_some(days)
    };
    match year {
        Some(year) => valid(year),
        None => match valid(this_year) {
            Some(days) if days >= today => Some(days),
            _ => valid(this_year + 1),
        },
    }
}

/// `2027-01-05`, `24/12`, `24/12/2027`, `24.12.`, `24.12.27`.
fn parse_numeric_date(word: &str, clock: LocalClock) -> Option<i64> {
    let number = |part: &str| part.parse::<u32>().ok();
    if word.contains('-') {
        let parts: Vec<&str> = word.split('-').collect();
        let [year, month, day] = parts.as_slice() else {
            return None;
        };
        if year.len() != 4 {
            return None;
        }
        return civil_day(
            clock,
            Some(i64::from(number(year)?)),
            number(month)?,
            number(day)?,
        );
    }
    let separator = if word.contains('/') {
        '/'
    } else if word.contains('.') && word.matches('.').count() >= 1 && !word.contains(':') {
        '.'
    } else {
        return None;
    };
    let parts: Vec<&str> = word.split(separator).filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        // A time such as "9.30" is not a date: a date's dot form ends in a
        // dot or has three parts.
        [_, _] if separator == '.' && !word.ends_with('.') => None,
        [day, month] => civil_day(clock, None, number(month)?, number(day)?),
        [day, month, year] => {
            let year = i64::from(number(year)?);
            let year = if year < 100 { 2000 + year } else { year };
            civil_day(clock, Some(year), number(month)?, number(day)?)
        }
        _ => None,
    }
}

/// One row of the snooze picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnoozeChoice {
    pub title: String,
    pub wake_at: Timestamp,
}

/// The rows for what is typed: the presets, then the typed time when the
/// text reads as one and is in range.
pub fn choices(text: &str, clock: LocalClock, config: &SnoozeConfig) -> Vec<SnoozeChoice> {
    // A11: sorted by wake time, same-minute duplicates dropped, "Next
    // weekend" on a Sunday.
    let mut out: Vec<SnoozeChoice> = SnoozePreset::offered(clock, config)
        .into_iter()
        .map(|(preset, wake_at)| SnoozeChoice {
            title: preset.label(clock, config).to_owned(),
            wake_at,
        })
        .collect();
    if let Some(at) = parse_when(text, clock, config)
        && validate_wake_time(at, clock.now).is_ok()
    {
        out.push(SnoozeChoice {
            title: format!("Until {}", format::full_date(at)),
            wake_at: at,
        });
    }
    out
}

/// The time column of the snooze picker (A11): relative weekday text that
/// never repeats the row's own name. `14:05` today, `Sun 08:00` within the
/// next six days, `Mon 28 Dec, 08:00` after that, the full date past 300
/// days.
pub fn format_wake(at: Timestamp, now: Timestamp) -> String {
    let (Some(date), Some(today)) = (
        Local.timestamp_millis_opt(at.as_millis()).single(),
        Local.timestamp_millis_opt(now.as_millis()).single(),
    ) else {
        return String::new();
    };
    let days = date
        .date_naive()
        .signed_duration_since(today.date_naive())
        .num_days();
    match days {
        0 => date.format("%H:%M").to_string(),
        1..=6 => date.format("%a %H:%M").to_string(),
        7..=299 => date.format("%a %-d %b, %H:%M").to_string(),
        _ => format::full_date(at),
    }
}

fn items(choices: &[SnoozeChoice], presets: usize, now: Timestamp) -> Vec<PickerItem> {
    choices
        .iter()
        .enumerate()
        .map(|(ix, choice)| {
            let item = PickerItem::new(choice.title.clone(), format_wake(choice.wake_at, now))
                .icon(IconName::Clock);
            // The typed time is listed whatever the text is.
            if ix >= presets {
                item.always_listed()
            } else {
                item
            }
        })
        .collect()
}

/// The `h` dialog: the generic picker plus what its rows mean. Choosing a
/// row snoozes `targets` through [`Mailbox::dispatch`] (optimistic, with
/// Undo) and closes the dialog. Hosted by the thread list and the reader
/// like the label picker ([`super::picker::window_layer`]).
pub struct SnoozePicker {
    picker: Entity<Picker>,
    mailbox: Entity<Mailbox>,
    targets: Vec<ThreadKey>,
    choices: Vec<SnoozeChoice>,
    config: SnoozeConfig,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<DismissEvent> for SnoozePicker {}

impl Focusable for SnoozePicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl SnoozePicker {
    pub fn new(targets: Vec<ThreadKey>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config = AppState::get(cx).config.snooze.clone();
        let clock = local_clock();
        let choices = choices("", clock, &config);
        let rows = items(&choices, choices.len(), clock.now);
        let title = match targets.len() {
            1 => "Snooze until… (tomorrow 9, fri 14:30, 24 dec, in 3h)".to_owned(),
            n => format!("Snooze {n} conversations until…"),
        };
        let picker = cx.new(|cx| {
            Picker::new(title, rows, window, cx)
                .confirm_hint("snooze")
                .empty_text("Type a time: tomorrow 9, fri 14:30, 24 dec, in 3h")
                .footer_note("Wakes on this Mac")
        });
        let subscriptions = [
            cx.subscribe(&picker, Self::on_picker_event),
            cx.subscribe(&picker, |_, _, _: &DismissEvent, cx| cx.emit(DismissEvent)),
        ];
        Self {
            picker,
            mailbox: AppState::mailbox(cx),
            targets,
            choices,
            config,
            _subscriptions: subscriptions,
        }
    }

    /// Show what is being snoozed (A22): the subject of the one
    /// conversation, or how many there are.
    pub fn set_subjects(&mut self, subjects: &[String], cx: &mut Context<Self>) {
        let chip = super::picker::context_chip(subjects, self.targets.len());
        self.picker
            .update(cx, |picker, cx| picker.set_context(chip, cx));
    }

    fn on_picker_event(
        &mut self,
        picker: Entity<Picker>,
        event: &PickerEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            PickerEvent::QueryChanged(query) => {
                let clock = local_clock();
                let presets = SnoozePreset::offered(clock, &self.config).len();
                self.choices = choices(query, clock, &self.config);
                let rows = items(&self.choices, presets, clock.now);
                picker.update(cx, |picker, cx| picker.set_items(rows, cx));
            }
            PickerEvent::Chosen { index, .. } => {
                let Some(choice) = self.choices.get(*index) else {
                    return;
                };
                let action = MailAction::Snooze {
                    threads: self.targets.clone(),
                    wake_at: choice.wake_at,
                };
                self.mailbox
                    .update(cx, |mailbox, cx| mailbox.dispatch(action, cx));
            }
        }
    }

    /// The rows on offer right now.
    pub fn choices(&self) -> &[SnoozeChoice] {
        &self.choices
    }

    pub fn targets(&self) -> &[ThreadKey] {
        &self.targets
    }

    pub fn picker(&self) -> &Entity<Picker> {
        &self.picker
    }
}

impl Render for SnoozePicker {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.picker.clone()
    }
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

    fn at(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> Timestamp {
        clock()
            .at_date(year, month, day, hour * 60 + minute)
            .expect("a real date")
    }

    fn parse(text: &str) -> Option<Timestamp> {
        parse_when(text, clock(), &SnoozeConfig::default())
    }

    #[test]
    fn spans_count_from_now() {
        let now = clock().now;
        assert_eq!(
            parse("in 3h"),
            Some(now.plus(Duration::from_secs(3 * 3600)))
        );
        assert_eq!(parse("45m"), Some(now.plus(Duration::from_secs(45 * 60))));
        assert_eq!(
            parse("in 2 days"),
            Some(now.plus(Duration::from_secs(2 * 86_400)))
        );
        assert_eq!(parse("1w"), Some(now.plus(Duration::from_secs(7 * 86_400))));
        assert_eq!(parse("in"), None);
        assert_eq!(parse("in 0h"), None);
        assert_eq!(parse("in three hours"), None);
    }

    #[test]
    fn days_default_to_the_morning_and_times_to_the_next_occurrence() {
        assert_eq!(parse("tomorrow"), Some(at(2026, 12, 17, 8, 0)));
        assert_eq!(parse("tomorrow 9"), Some(at(2026, 12, 17, 9, 0)));
        assert_eq!(parse("9:15 tomorrow"), Some(at(2026, 12, 17, 9, 15)));
        assert_eq!(parse("tonight"), Some(at(2026, 12, 16, 18, 0)));
        // The morning of today is over: no default to offer.
        assert_eq!(parse("today"), None);
        assert_eq!(parse("today 17:00"), Some(at(2026, 12, 16, 17, 0)));
        // A time alone: today when still ahead, else tomorrow.
        assert_eq!(parse("16"), Some(at(2026, 12, 16, 16, 0)));
        assert_eq!(parse("9am"), Some(at(2026, 12, 17, 9, 0)));
        assert_eq!(parse("9 pm"), Some(at(2026, 12, 16, 21, 0)));
        assert_eq!(parse("noon"), Some(at(2026, 12, 17, 12, 0)));
        assert_eq!(parse("at 9.30pm"), Some(at(2026, 12, 16, 21, 30)));
    }

    #[test]
    fn weekdays_and_dates_are_the_next_ones() {
        // Today is Wednesday: "wed" is next week's, never today.
        assert_eq!(parse("wed"), Some(at(2026, 12, 23, 8, 0)));
        assert_eq!(parse("fri 14:30"), Some(at(2026, 12, 18, 14, 30)));
        assert_eq!(parse("next monday"), Some(at(2026, 12, 21, 8, 0)));
        assert_eq!(parse("next week"), Some(at(2026, 12, 21, 8, 0)));
        assert_eq!(parse("24 dec"), Some(at(2026, 12, 24, 8, 0)));
        assert_eq!(parse("dec 24 at 10"), Some(at(2026, 12, 24, 10, 0)));
        // A date that has passed this year means next year.
        assert_eq!(parse("3 jan"), Some(at(2027, 1, 3, 8, 0)));
        assert_eq!(parse("24/12 7:45"), Some(at(2026, 12, 24, 7, 45)));
        assert_eq!(parse("5.1."), Some(at(2027, 1, 5, 8, 0)));
        assert_eq!(parse("2027-01-05 08:30"), Some(at(2027, 1, 5, 8, 30)));
        assert_eq!(parse("24.12.2027"), Some(at(2027, 12, 24, 8, 0)));
    }

    #[test]
    fn text_that_is_not_a_time_is_not_guessed_at() {
        for text in [
            "",
            "   ",
            "later",
            "tom orrow",
            "31 feb",
            "25:00",
            "9:5",
            "13pm",
            "tomorrow fri",
            "9 10",
            "2027-13-01",
            "banana 9",
        ] {
            assert_eq!(parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_typed_time_is_offered_after_the_presets_when_it_is_in_range() {
        let config = SnoozeConfig::default();
        let presets = choices("", clock(), &config);
        // 14:30 on a Wednesday: all five presets apply.
        assert_eq!(
            presets.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(),
            [
                "Later today",
                "This evening",
                "Tomorrow",
                "This weekend",
                "Next week"
            ]
        );
        assert!(presets.iter().all(|c| c.wake_at > clock().now));

        let typed = choices("fri 14:30", clock(), &config);
        assert_eq!(typed.len(), presets.len() + 1);
        assert_eq!(typed.last().unwrap().wake_at, at(2026, 12, 18, 14, 30));
        assert!(typed.last().unwrap().title.starts_with("Until "));

        // Too soon and too far are not offered.
        assert_eq!(choices("in 0m", clock(), &config).len(), presets.len());
        assert_eq!(choices("2031-01-01", clock(), &config).len(), presets.len());
    }

    /// The clock at a local date and minute (UTC+1).
    fn clock_at(year: i64, month: u32, day: u32, minute: u32) -> LocalClock {
        let mut c = clock();
        c.now = c.at(days_from_civil(year, month, day), minute);
        c
    }

    #[test]
    fn weekend_presets_on_saturday_and_sunday_are_sorted_and_named_honestly() {
        let config = SnoozeConfig::default();
        let titles = |c: LocalClock| {
            choices("", c, &config)
                .into_iter()
                .map(|choice| choice.title)
                .collect::<Vec<_>>()
        };
        // Saturday 07:00: this weekend is this morning, listed first.
        assert_eq!(
            titles(clock_at(2026, 12, 19, 7 * 60)),
            [
                "This weekend",
                "Later today",
                "This evening",
                "Tomorrow",
                "Next week"
            ]
        );
        // Saturday 10:00: Sunday morning is offered once.
        assert_eq!(
            titles(clock_at(2026, 12, 19, 10 * 60)),
            ["Later today", "This evening", "Tomorrow", "Next week"]
        );
        // Sunday afternoon: "Next weekend", after Monday. (At 14:00 "Later
        // today" is 17:00; at 15:00 it would be 18:00 and "This evening",
        // the same minute, would be left out.)
        let sunday = clock_at(2026, 12, 20, 14 * 60);
        let offered = choices("", sunday, &config);
        assert_eq!(
            offered.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(),
            ["Later today", "This evening", "Tomorrow", "Next weekend"]
        );
        assert!(offered.windows(2).all(|w| w[0].wake_at < w[1].wake_at));
        assert_eq!(
            offered.last().unwrap().wake_at,
            at(2026, 12, 26, 8, 0),
            "next Saturday morning"
        );
    }

    #[test]
    fn the_time_column_uses_relative_weekdays_without_repeating_the_row_name() {
        // Local zone of the test machine: build instants from local dates.
        let local = |y, m, d, h, min| {
            Local
                .with_ymd_and_hms(y, m, d, h, min, 0)
                .single()
                .map(|t| Timestamp(t.timestamp_millis()))
                .expect("a local time")
        };
        let now = local(2026, 12, 16, 14, 30); // a Wednesday
        assert_eq!(format_wake(local(2026, 12, 16, 18, 0), now), "18:00");
        // Tomorrow is a weekday name, not "tomorrow 08:00" next to a row
        // called "Tomorrow".
        assert_eq!(format_wake(local(2026, 12, 17, 8, 0), now), "Thu 08:00");
        assert_eq!(format_wake(local(2026, 12, 19, 8, 0), now), "Sat 08:00");
        assert_eq!(
            format_wake(local(2026, 12, 28, 8, 0), now),
            "Mon 28 Dec, 08:00"
        );
        for row in ["Later today", "Tomorrow", "This weekend", "Next week"] {
            let shown = format_wake(local(2026, 12, 17, 8, 0), now).to_lowercase();
            assert!(!shown.contains(&row.to_lowercase()));
        }
    }
}
