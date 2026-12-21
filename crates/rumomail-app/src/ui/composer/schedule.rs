//! "Send later": the times on offer, reading a typed time, and the picker.
//!
//! The picker is keyboard driven: it opens with the presets (`up` / `down`,
//! `enter`), and typing replaces them with the time read from the text
//! ("tomorrow 9am", "fri 14:30", "24 dec 10:00", "in 2 hours",
//! "2027-01-05 08:15"). `escape` goes back to the message.
//!
//! [`parse_when`] and [`SendPreset`] are pure (they take the clock as an
//! argument) and unit-tested here. They compute with the local zone's
//! *current* offset (`rumomail_core::snooze::LocalClock`), so a time on the far
//! side of a daylight-saving change is off by the size of the change; the
//! picker always shows the resolved time before anything is scheduled.

use crate::keymap::{Cancel, SelectNext, SelectPrev, context};
use crate::theme::{Theme, space, text};
use crate::ui::components::modal::popover_panel;
use crate::ui::components::{Icon, IconName, KeyHint, ListRow};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Role, Subscription,
    Window, div, prelude::*, px,
};
use rumomail_core::Timestamp;
use rumomail_core::service::validate_send_time;
use rumomail_core::snooze::LocalClock;
use std::time::Duration;

/// Hour of "morning", "afternoon" and "evening" in the presets and for a day
/// typed without a time.
/// The defaults; Settings > General changes them ([`set_day_parts`]).
const DEFAULT_MORNING: u32 = 8 * 60;
const DEFAULT_AFTERNOON: u32 = 13 * 60;
const DEFAULT_EVENING: u32 = 18 * 60;

use std::sync::atomic::{AtomicU32, Ordering};
static MORNING_MINUTE: AtomicU32 = AtomicU32::new(DEFAULT_MORNING);
static AFTERNOON_MINUTE: AtomicU32 = AtomicU32::new(DEFAULT_AFTERNOON);
static EVENING_MINUTE: AtomicU32 = AtomicU32::new(DEFAULT_EVENING);

/// Minute of the day of "morning", "afternoon" and "evening" (the user's
/// send-later defaults, `settings::prefs::send_later`).
pub fn set_day_parts(morning: u32, afternoon: u32, evening: u32) {
    MORNING_MINUTE.store(morning, Ordering::Relaxed);
    AFTERNOON_MINUTE.store(afternoon, Ordering::Relaxed);
    EVENING_MINUTE.store(evening, Ordering::Relaxed);
}

fn morning() -> u32 {
    MORNING_MINUTE.load(Ordering::Relaxed)
}
fn afternoon() -> u32 {
    AFTERNOON_MINUTE.load(Ordering::Relaxed)
}
fn evening() -> u32 {
    EVENING_MINUTE.load(Ordering::Relaxed)
}

/// The wall clock with the local zone's current offset.
pub fn local_clock() -> LocalClock {
    use chrono::Offset as _;
    LocalClock {
        now: Timestamp::now(),
        utc_offset_secs: chrono::Local::now().offset().fix().local_minus_utc(),
    }
}

/// The picker's fixed choices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendPreset {
    InAnHour,
    ThisEvening,
    TomorrowMorning,
    TomorrowAfternoon,
    MondayMorning,
}

impl SendPreset {
    pub const ALL: [SendPreset; 5] = [
        SendPreset::InAnHour,
        SendPreset::ThisEvening,
        SendPreset::TomorrowMorning,
        SendPreset::TomorrowAfternoon,
        SendPreset::MondayMorning,
    ];

    pub fn title(self) -> &'static str {
        match self {
            SendPreset::InAnHour => "In an hour",
            SendPreset::ThisEvening => "This evening",
            SendPreset::TomorrowMorning => "Tomorrow morning",
            SendPreset::TomorrowAfternoon => "Tomorrow afternoon",
            SendPreset::MondayMorning => "Monday morning",
        }
    }

    pub fn resolve(self, clock: LocalClock) -> Timestamp {
        let today = clock.local_day();
        match self {
            SendPreset::InAnHour => clock.now.plus(Duration::from_secs(3600)),
            SendPreset::ThisEvening => clock.at(today, evening()),
            SendPreset::TomorrowMorning => clock.at(today + 1, morning()),
            SendPreset::TomorrowAfternoon => clock.at(today + 1, afternoon()),
            SendPreset::MondayMorning => {
                clock.at(today + days_until(clock.weekday(), 1), morning())
            }
        }
    }

    /// The presets worth offering now, with their times: "this evening" only
    /// before the evening, "Monday morning" not on a Sunday (it is
    /// "tomorrow morning" then).
    pub fn available(clock: LocalClock) -> Vec<(SendPreset, Timestamp)> {
        Self::ALL
            .into_iter()
            .filter(|preset| match preset {
                SendPreset::ThisEvening => clock.minute_of_day() + 30 < evening(),
                SendPreset::MondayMorning => clock.weekday() != 0,
                _ => true,
            })
            .map(|preset| (preset, preset.resolve(clock)))
            .collect()
    }
}

/// Days from `weekday` to the next `target` (0 = Sunday), never 0.
fn days_until(weekday: u8, target: u8) -> i64 {
    let days = (i64::from(target) - i64::from(weekday)).rem_euclid(7);
    if days == 0 { 7 } else { days }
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

/// `word` names `names[i]`: the full name or a prefix of three or more
/// letters ("mon", "thurs", "sept").
fn named(word: &str, names: &[&str]) -> Option<usize> {
    (word.len() >= 3)
        .then(|| names.iter().position(|name| name.starts_with(word)))
        .flatten()
}

/// "24th" without its ending.
fn strip_ordinal(word: &str) -> &str {
    ["st", "nd", "rd", "th"]
        .iter()
        .find_map(|ending| word.strip_suffix(ending))
        .filter(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(word)
}

/// Minute of the day for "9", "9am", "9:30", "9.30pm", "14:30", "noon",
/// "midnight".
fn parse_time(word: &str) -> Option<u32> {
    match word {
        "noon" | "midday" => return Some(12 * 60),
        "midnight" => return Some(0),
        "morning" => return Some(morning()),
        "afternoon" => return Some(afternoon()),
        "evening" => return Some(evening()),
        _ => {}
    }
    let (digits, suffix) = match word {
        w if w.ends_with("am") => (&w[..w.len() - 2], Some(false)),
        w if w.ends_with("pm") => (&w[..w.len() - 2], Some(true)),
        w => (w, None),
    };
    let (hour, minute) = match digits.split_once([':', '.']) {
        Some((hour, minute)) if minute.len() == 2 => (hour, minute.parse::<u32>().ok()?),
        Some(_) => return None,
        None => (digits, 0),
    };
    if hour.is_empty() || hour.len() > 2 || !hour.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut hour = hour.parse::<u32>().ok()?;
    match suffix {
        Some(pm) => {
            if !(1..=12).contains(&hour) {
                return None;
            }
            hour = hour % 12 + if pm { 12 } else { 0 };
        }
        None if hour > 23 => return None,
        None => {}
    }
    (minute < 60).then_some(hour * 60 + minute)
}

/// Read a time someone typed. `None` when it is not understood; the result
/// is not yet checked against the allowed range (`validate_send_time`).
///
/// Understood: an optional day ("today", "tomorrow", a weekday, "24 dec",
/// "dec 24", "24 dec 2027", "2027-01-05") and an optional time of day (see
/// `parse_time`; "at" is ignored), in either order; or "in N minutes /
/// hours / days / weeks". A day without a time means the morning; a time
/// without a day means its next occurrence. A weekday is its next
/// occurrence, never today.
pub fn parse_when(input: &str, clock: LocalClock) -> Option<Timestamp> {
    let lower = input.trim().to_lowercase().replace(',', " ");
    // "9:30 pm" is one time.
    let mut joined: Vec<String> = Vec::new();
    for word in lower.split_whitespace() {
        match (word, joined.last_mut()) {
            ("am" | "pm", Some(last)) => last.push_str(word),
            ("at" | "on" | "next" | "this", _) => {}
            _ => joined.push(word.to_owned()),
        }
    }
    let words: Vec<&str> = joined.iter().map(String::as_str).collect();
    if words.is_empty() {
        return None;
    }

    // "in 2 hours", "in 45m", "2h".
    let relative = |amount: &str, unit: &str| -> Option<Timestamp> {
        let amount: u64 = amount.parse().ok()?;
        let seconds = match unit {
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "d" | "day" | "days" => 86_400,
            "w" | "wk" | "week" | "weeks" => 7 * 86_400,
            _ => return None,
        };
        (amount > 0 && amount <= 10_000)
            .then(|| clock.now.plus(Duration::from_secs(amount * seconds)))
    };
    let rest = if words[0] == "in" {
        &words[1..]
    } else {
        &words[..]
    };
    let split_unit = |word: &str| -> Option<(String, String)> {
        let digits = word.bytes().take_while(u8::is_ascii_digit).count();
        (digits > 0 && digits < word.len())
            .then(|| (word[..digits].to_owned(), word[digits..].to_owned()))
    };
    match rest {
        [amount, unit] => {
            if let Some(at) = relative(amount, unit) {
                return Some(at);
            }
        }
        [joined] if words[0] == "in" || joined.ends_with(['m', 'h', 'd', 'w']) => {
            if let Some(at) = split_unit(joined).and_then(|(amount, unit)| relative(&amount, &unit))
            {
                return Some(at);
            }
        }
        _ => {}
    }
    if words[0] == "in" {
        return None;
    }

    let today = clock.local_day();
    let (this_year, _, _) = civil(today);
    let mut day: Option<i64> = None;
    let mut minute: Option<u32> = None;
    // A day and month wait for an optional year.
    let mut date: Option<(u32, u32, Option<i64>)> = None;
    let mut number: Option<u32> = None;
    let mut ix = 0;
    while ix < words.len() {
        let word = words[ix];
        ix += 1;
        if word == "today" || word == "tonight" {
            day = Some(today);
            if word == "tonight" && minute.is_none() {
                minute = Some(evening() + 120);
            }
        } else if word == "tomorrow" || word == "tmr" || word == "tmrw" {
            day = Some(today + 1);
        } else if let Some(target) = named(word, &WEEKDAYS) {
            day = Some(today + days_until(clock.weekday(), target as u8));
        } else if let Some(month) = named(word, &MONTHS) {
            // "24 dec" or "dec 24".
            let day_of_month = match number.take() {
                Some(n) => n,
                None => {
                    let next = strip_ordinal(words.get(ix)?);
                    ix += 1;
                    next.parse().ok()?
                }
            };
            date = Some((month as u32 + 1, day_of_month, None));
        } else if let Some((y, rest)) = word.split_once('-') {
            // ISO date.
            let (m, d) = rest.split_once('-')?;
            if y.len() != 4 {
                return None;
            }
            date = Some((m.parse().ok()?, d.parse().ok()?, Some(y.parse().ok()?)));
        } else if word.len() == 4
            && word.bytes().all(|b| b.is_ascii_digit())
            && date.is_some_and(|(_, _, year)| year.is_none())
        {
            if let Some(date) = date.as_mut() {
                date.2 = Some(word.parse().ok()?);
            }
        } else {
            let bare = strip_ordinal(word);
            let next_is_month = words.get(ix).is_some_and(|w| named(w, &MONTHS).is_some());
            if next_is_month && number.is_none() {
                number = Some(bare.parse().ok()?);
            } else if minute.is_none() {
                minute = Some(parse_time(word)?);
            } else {
                return None;
            }
        }
    }
    if number.is_some() {
        return None;
    }
    if let Some((month, day_of_month, year)) = date {
        if day.is_some() {
            return None;
        }
        let at = minute.unwrap_or(morning());
        return match year {
            Some(year) => clock.at_date(year, month, day_of_month, at),
            // Without a year: the next time that date comes around.
            None => clock
                .at_date(this_year, month, day_of_month, at)
                .filter(|at| *at > clock.now)
                .or_else(|| clock.at_date(this_year + 1, month, day_of_month, at)),
        };
    }
    match (day, minute) {
        (Some(day), Some(minute)) => Some(clock.at(day, minute)),
        (Some(day), None) if day == today => None,
        (Some(day), None) => Some(clock.at(day, morning())),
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

/// Civil date of a day number (days since 1970-01-01).
fn civil(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// A scheduled time the way the picker, the banner and the toast say it:
/// "today, 18:00", "tomorrow, 08:00", "Mon 21 Dec, 08:00" (with the year
/// when it is not this one).
pub fn describe(at: Timestamp, clock: LocalClock) -> String {
    let shifted = LocalClock {
        now: at,
        utc_offset_secs: clock.utc_offset_secs,
    };
    let day = shifted.local_day();
    let minute = shifted.minute_of_day();
    let time = format!("{:02}:{:02}", minute / 60, minute % 60);
    let today = clock.local_day();
    if day == today {
        return format!("today, {time}");
    }
    if day == today + 1 {
        return format!("tomorrow, {time}");
    }
    let (year, month, day_of_month) = civil(day);
    let weekday = &WEEKDAYS[shifted.weekday() as usize][..3];
    let month = &MONTHS[month as usize - 1][..3];
    let capital = |word: &str| {
        let mut chars = word.chars();
        chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect::<String>())
            .unwrap_or_default()
    };
    let (this_year, _, _) = civil(today);
    let year = if year == this_year {
        String::new()
    } else {
        format!(" {year}")
    };
    format!(
        "{} {day_of_month} {}{year}, {time}",
        capital(weekday),
        capital(month)
    )
}

/// What the typed text means: nothing yet, a usable time, or why not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Typed {
    Empty,
    At(Timestamp),
    Problem(String),
}

/// Read and validate the picker's text.
pub fn read_typed(input: &str, clock: LocalClock) -> Typed {
    if input.trim().is_empty() {
        return Typed::Empty;
    }
    match parse_when(input, clock) {
        None => Typed::Problem(
            "Not a time I can read. Try \"tomorrow 9am\", \"fri 14:30\" or \"in 2 hours\".".into(),
        ),
        Some(at) => match validate_send_time(at, clock.now) {
            Ok(()) => Typed::At(at),
            Err(error) => Typed::Problem(error.to_string()),
        },
    }
}

/// Emitted by [`SendLaterPicker`]; closing without a choice is a
/// `DismissEvent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Picked(pub Timestamp);

/// The send-later popover. The composer mounts it next to its Send button
/// and focuses it.
pub struct SendLaterPicker {
    input: Entity<TextInput>,
    clock: LocalClock,
    presets: Vec<(SendPreset, Timestamp)>,
    selected: usize,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Picked> for SendLaterPicker {}
impl EventEmitter<DismissEvent> for SendLaterPicker {}

impl Focusable for SendLaterPicker {
    fn focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl SendLaterPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_clock(local_clock(), window, cx)
    }

    /// A picker that takes `clock` for "now" (tests).
    pub fn with_clock(clock: LocalClock, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder("Or type: tomorrow 9am, fri 14:30, in 2 hours")
                .labelled("Send at")
        });
        let subscriptions =
            vec![
                cx.subscribe(&input, |this, _, event: &TextInputEvent, cx| match event {
                    TextInputEvent::Changed => {
                        this.selected = 0;
                        cx.notify();
                    }
                    TextInputEvent::Submitted => this.confirm(cx),
                    _ => {}
                }),
            ];
        Self {
            input,
            clock,
            presets: SendPreset::available(clock),
            selected: 0,
            _subscriptions: subscriptions,
        }
    }

    pub fn input(&self) -> &Entity<TextInput> {
        &self.input
    }

    /// What the typed text currently means.
    pub fn typed(&self, cx: &gpui::App) -> Typed {
        read_typed(self.input.read(cx).text(), self.clock)
    }

    /// The time `enter` would pick now.
    pub fn choice(&self, cx: &gpui::App) -> Option<Timestamp> {
        match self.typed(cx) {
            Typed::Empty => self.presets.get(self.selected).map(|(_, at)| *at),
            Typed::At(at) => Some(at),
            Typed::Problem(_) => None,
        }
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        if let Some(at) = self.choice(cx) {
            cx.emit(Picked(at));
        }
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.typed(cx) != Typed::Empty || self.presets.is_empty() {
            return;
        }
        let count = self.presets.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(count) as usize;
        if let Some((preset, at)) = self.presets.get(self.selected) {
            crate::ui::a11y::announce(
                format!("{}, {}", preset.title(), describe(*at, self.clock)),
                cx,
            );
        }
        cx.notify();
    }
}

impl Render for SendLaterPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let typed = self.typed(cx);
        let clock = self.clock;
        let rows: Vec<gpui::AnyElement> = match &typed {
            Typed::Empty => self
                .presets
                .iter()
                .enumerate()
                .map(|(ix, (preset, at))| {
                    let at = *at;
                    ListRow::new(("send-later-preset", ix))
                        .selected(ix == self.selected)
                        .label(format!("{}, {}", preset.title(), describe(at, clock)))
                        .pane_focused(true)
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(Picked(at))))
                        .child(div().flex_1().child(preset.title()))
                        .trailing(
                            div()
                                .text_size(text::SM)
                                .text_color(theme.text_faint)
                                .child(describe(at, clock)),
                        )
                        .into_any_element()
                })
                .collect(),
            Typed::At(at) => {
                let at = *at;
                vec![
                    ListRow::new("send-later-typed")
                        .selected(true)
                        .label(format!("Send {}", describe(at, clock)))
                        .pane_focused(true)
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(Picked(at))))
                        .leading(Icon::new(IconName::Clock).size(px(14.)).color(theme.accent))
                        .child(
                            div()
                                .flex_1()
                                .child(format!("Send {}", describe(at, clock))),
                        )
                        .trailing(KeyHint::keys("enter").subtle())
                        .into_any_element(),
                ]
            }
            Typed::Problem(problem) => vec![
                div()
                    .px(space::S2)
                    .py(space::S1_5)
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(crate::ui::a11y::text("send-later-problem", problem.clone()))
                    .into_any_element(),
            ],
        };
        popover_panel(cx)
            .id("send-later")
            .key_context(context::MODAL)
            .role(Role::Dialog)
            .aria_label("Send later")
            .w(px(340.))
            .gap(space::S1)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(DismissEvent)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .child(
                div()
                    .px(space::S2)
                    .pt(space::S1)
                    .text_size(text::SM)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text_muted)
                    .child("Send later"),
            )
            .child(
                div()
                    .px(space::S1)
                    .child(TextField::new(&self.input).icon(IconName::Clock)),
            )
            .children(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wednesday 16 December 2026, 10:30 local, two hours east of UTC.
    fn clock() -> LocalClock {
        let offset = 2 * 3600;
        let base = LocalClock {
            now: Timestamp(0),
            utc_offset_secs: offset,
        };
        LocalClock {
            now: base.at_date(2026, 12, 16, 10 * 60 + 30).unwrap(),
            utc_offset_secs: offset,
        }
    }

    fn at(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> Timestamp {
        clock()
            .at_date(year, month, day, hour * 60 + minute)
            .unwrap()
    }

    #[test]
    fn the_test_clock_is_a_wednesday() {
        assert_eq!(clock().weekday(), 3);
        assert_eq!(civil(clock().local_day()), (2026, 12, 16));
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    #[test]
    fn presets_resolve_to_local_times() {
        let c = clock();
        assert_eq!(
            SendPreset::InAnHour.resolve(c),
            c.now.plus(Duration::from_secs(3600))
        );
        assert_eq!(SendPreset::ThisEvening.resolve(c), at(2026, 12, 16, 18, 0));
        assert_eq!(
            SendPreset::TomorrowMorning.resolve(c),
            at(2026, 12, 17, 8, 0)
        );
        assert_eq!(
            SendPreset::TomorrowAfternoon.resolve(c),
            at(2026, 12, 17, 13, 0)
        );
        assert_eq!(SendPreset::MondayMorning.resolve(c), at(2026, 12, 21, 8, 0));
        assert_eq!(SendPreset::available(c).len(), 5);
        for (_, time) in SendPreset::available(c) {
            assert!(validate_send_time(time, c.now).is_ok());
        }

        // Late in the day "this evening" is gone; on a Sunday "Monday
        // morning" would repeat "tomorrow morning".
        let late = LocalClock {
            now: at(2026, 12, 16, 17, 45),
            ..c
        };
        let titles: Vec<_> = SendPreset::available(late)
            .into_iter()
            .map(|(preset, _)| preset)
            .collect();
        assert!(!titles.contains(&SendPreset::ThisEvening));
        let sunday = LocalClock {
            now: at(2026, 12, 20, 9, 0),
            ..c
        };
        assert_eq!(sunday.weekday(), 0);
        assert!(
            !SendPreset::available(sunday)
                .iter()
                .any(|(preset, _)| *preset == SendPreset::MondayMorning)
        );
        // On a Monday it means next week's.
        let monday = LocalClock {
            now: at(2026, 12, 21, 9, 0),
            ..c
        };
        assert_eq!(
            SendPreset::MondayMorning.resolve(monday),
            at(2026, 12, 28, 8, 0)
        );
    }

    #[test]
    fn typed_times_are_read() {
        let c = clock();
        let cases = [
            ("tomorrow 9am", at(2026, 12, 17, 9, 0)),
            ("Tomorrow at 9:30 PM", at(2026, 12, 17, 21, 30)),
            ("tomorrow", at(2026, 12, 17, 8, 0)),
            ("9am tomorrow", at(2026, 12, 17, 9, 0)),
            ("today 18:00", at(2026, 12, 16, 18, 0)),
            ("tonight", at(2026, 12, 16, 20, 0)),
            ("14:30", at(2026, 12, 16, 14, 30)),
            // Already past today: its next occurrence.
            ("9am", at(2026, 12, 17, 9, 0)),
            ("noon", at(2026, 12, 16, 12, 0)),
            ("midnight", at(2026, 12, 17, 0, 0)),
            ("12am", at(2026, 12, 17, 0, 0)),
            ("12pm", at(2026, 12, 16, 12, 0)),
            ("fri 14:30", at(2026, 12, 18, 14, 30)),
            ("friday", at(2026, 12, 18, 8, 0)),
            ("next monday 10", at(2026, 12, 21, 10, 0)),
            // A weekday is never today.
            ("wednesday 15:00", at(2026, 12, 23, 15, 0)),
            ("24 dec 10:00", at(2026, 12, 24, 10, 0)),
            ("dec 24", at(2026, 12, 24, 8, 0)),
            ("Dec 24th, 7pm", at(2026, 12, 24, 19, 0)),
            ("on 3rd january at 9", at(2027, 1, 3, 9, 0)),
            ("5 march 2028 16:45", at(2028, 3, 5, 16, 45)),
            ("2027-01-05 08:15", at(2027, 1, 5, 8, 15)),
            ("2027-01-05", at(2027, 1, 5, 8, 0)),
            ("friday afternoon", at(2026, 12, 18, 13, 0)),
        ];
        for (input, expected) in cases {
            assert_eq!(parse_when(input, c), Some(expected), "{input:?}");
        }
        let relative = [
            ("in 2 hours", 2 * 3600),
            ("in 45 minutes", 45 * 60),
            ("in 45m", 45 * 60),
            ("2h", 2 * 3600),
            ("in 3 days", 3 * 86_400),
            ("in 1 week", 7 * 86_400),
        ];
        for (input, seconds) in relative {
            assert_eq!(
                parse_when(input, c),
                Some(c.now.plus(Duration::from_secs(seconds))),
                "{input:?}"
            );
        }
    }

    #[test]
    fn nonsense_is_not_guessed_at() {
        let c = clock();
        for input in [
            "",
            "   ",
            "soon",
            "25:00",
            "9:5",
            "13pm",
            "0am",
            "today",
            "in",
            "in 0 hours",
            "in two hours",
            "31 feb",
            "2027-02-30",
            "27-01-05",
            "tomorrow 9am 10am",
            "dec",
            "24 dec tomorrow",
            "9am please",
            "-5",
            "in -5 hours",
        ] {
            assert_eq!(parse_when(input, c), None, "{input:?}");
        }
    }

    #[test]
    fn typed_times_are_validated_and_described() {
        let c = clock();
        assert_eq!(read_typed(" ", c), Typed::Empty);
        assert_eq!(
            read_typed("tomorrow 9am", c),
            Typed::At(at(2026, 12, 17, 9, 0))
        );
        assert!(matches!(read_typed("soon", c), Typed::Problem(_)));
        // Understood but out of range: the reason from the core contract.
        match read_typed("today 10:30", c) {
            Typed::Problem(problem) => assert!(problem.contains("minute"), "{problem}"),
            other => panic!("{other:?}"),
        }
        match read_typed("5 march 2031", c) {
            Typed::Problem(problem) => assert!(problem.contains("two years"), "{problem}"),
            other => panic!("{other:?}"),
        }

        assert_eq!(describe(at(2026, 12, 16, 18, 0), c), "today, 18:00");
        assert_eq!(describe(at(2026, 12, 17, 8, 5), c), "tomorrow, 08:05");
        assert_eq!(describe(at(2026, 12, 21, 8, 0), c), "Mon 21 Dec, 08:00");
        assert_eq!(describe(at(2027, 1, 5, 8, 15), c), "Tue 5 Jan 2027, 08:15");
    }
}
