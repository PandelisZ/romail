//! The two pages with something going on: mail flying into channels, and a
//! small inbox to practise the keys on.

use super::super::components::motion::{self, Animated, Easing, SpringConfig, envelope, lerp};
use crate::keymap::display_keys;
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::Accessible as _;
use crate::ui::components::{Icon, IconName, KeyHint};
use gpui::{AnyElement, FontWeight, IntoElement, Role, div, prelude::*, px};
use rumomail_core::channels::STARTERS;
use std::time::{Duration, Instant};

// ---- channels ----

/// The channels mail flies to, in the order they are made.
const CHANNELS: usize = STARTERS.len();
/// Where each letter goes.
const LETTERS: [usize; 9] = [1, 2, 0, 3, 1, 2, 1, 3, 0];
const EVERY: f32 = 0.2;
const FLIGHT: f32 = 0.85;
/// Height of the row of channels.
pub const CHIPS: f32 = 58.;

pub struct Sorting {
    since: Option<Instant>,
}

impl Sorting {
    pub fn new() -> Self {
        Self { since: None }
    }

    pub fn play(&mut self, now: Instant) {
        self.since = Some(now);
    }

    /// Seconds since the first letter left.
    fn at(&self, now: Instant, reduce: bool) -> f32 {
        match self.since.filter(|_| !reduce) {
            Some(since) => {
                now.saturating_duration_since(since).as_secs_f32() / motion::time_scale().max(0.01)
                    - 0.35
            }
            None => f32::MAX,
        }
    }

    pub fn moving(&self, now: Instant, reduce: bool) -> bool {
        self.at(now, reduce) < LETTERS.len() as f32 * EVERY + FLIGHT + 0.4
    }

    fn landed_at(ix: usize) -> f32 {
        ix as f32 * EVERY + FLIGHT * 0.92
    }

    /// The row of channels, `width` wide.
    pub fn render_chips(
        &self,
        width: f32,
        now: Instant,
        reduce: bool,
        theme: &Theme,
    ) -> AnyElement {
        let at = self.at(now, reduce);
        let gap = 8.;
        let chip = (width - gap * (CHANNELS - 1) as f32) / CHANNELS as f32;
        div()
            .a11y(
                "onboarding-channels",
                Role::Group,
                format!("Channels: {}", STARTERS.map(|(name, _)| name).join(", ")),
            )
            .flex()
            .w(px(width))
            .h(px(CHIPS))
            .gap(px(gap))
            .children(STARTERS.iter().enumerate().map(|(channel, (name, _))| {
                let mut landed = LETTERS
                    .iter()
                    .enumerate()
                    .filter(|(ix, to)| **to == channel && at >= Self::landed_at(*ix));
                let count = landed.clone().count();
                // Seconds since the last one came in.
                let fresh = landed
                    .next_back()
                    .map_or(f32::MAX, |(ix, _)| at - Self::landed_at(ix));
                let flash = envelope((fresh / 0.5).min(1.), 0.15);
                div()
                    .relative()
                    .top(px(flash * 3.))
                    .w(px(chip))
                    .h_full()
                    .px(space::S2)
                    .flex()
                    .flex_col()
                    .justify_center()
                    .rounded(radius::LG)
                    .border_1()
                    .border_color(if flash > 0.05 {
                        theme.accent.opacity(flash)
                    } else {
                        theme.border
                    })
                    .bg(theme.control_fill)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .min_w_0()
                            .child(Icon::new(IconName::Hash).size(px(12.)).color(theme.accent))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(text::SM)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(*name),
                            ),
                    )
                    .child(
                        div()
                            .text_size(text::XS)
                            .text_color(theme.text_muted)
                            .child(match count {
                                0 => "Empty".to_owned(),
                                n => format!("{n} new"),
                            }),
                    )
            }))
            .into_any_element()
    }

    /// The letters on their way from `from` to the chips, whose row starts
    /// at `left`, `top`. Page coordinates.
    pub fn render_letters(
        &self,
        from: (f32, f32),
        left: f32,
        top: f32,
        width: f32,
        now: Instant,
        theme: &Theme,
    ) -> Vec<AnyElement> {
        let at = self.at(now, false);
        LETTERS
            .iter()
            .enumerate()
            .filter_map(|(ix, channel)| {
                let t = (at - ix as f32 * EVERY) / FLIGHT;
                if !(0. ..1.).contains(&t) {
                    return None;
                }
                let to = (
                    left + width * (*channel as f32 + 0.5) / CHANNELS as f32,
                    top + CHIPS / 2.,
                );
                let along = Easing::EaseInOut.apply(t);
                // Up out of the envelope first, then down in an arc.
                let lift = (t * std::f32::consts::PI).sin() * 74.;
                let x = lerp(from.0, to.0, along);
                let y = lerp(from.1, to.1, along) - lift;
                let size = lerp(0.6, 1., (t * 3.).min(1.)) * lerp(1., 0.5, (t * 4. - 3.).max(0.));
                let (w, h) = (54. * size, 36. * size);
                let bar = |top: f32, wide: f32, strength: f32| {
                    div()
                        .absolute()
                        .left(px(w * 0.38))
                        .top(px(h * top))
                        .w(px(w * wide))
                        .h(px((h * 0.09).max(1.)))
                        .rounded(radius::FULL)
                        .bg(theme.mail_page_text.opacity(strength))
                };
                Some(
                    div()
                        .absolute()
                        .left(px(x - w / 2.))
                        .top(px(y - h / 2.))
                        .w(px(w))
                        .h(px(h))
                        .rounded(px(5. * size))
                        .bg(theme.mail_page)
                        .shadow(theme.shadow_control())
                        .opacity((t * 6.).min(1.) * ((1. - t) * 7.).min(1.))
                        .child(
                            div()
                                .absolute()
                                .left(px(w * 0.12))
                                .top(px(h * 0.28))
                                .size(px(h * 0.3))
                                .rounded(radius::FULL)
                                .bg(theme.account_colors[*channel % theme.account_colors.len()]),
                        )
                        .child(bar(0.3, 0.46, 0.9))
                        .child(bar(0.54, 0.34, 0.4))
                        .into_any_element(),
                )
            })
            .collect()
    }
}

// ---- practice ----

pub const ROW: f32 = 42.;
const AWAY: Duration = Duration::from_millis(380);

struct Row {
    from: &'static str,
    subject: &'static str,
    starred: bool,
    y: Animated,
    /// Archived, and when.
    gone: Option<Instant>,
}

/// What there is to try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Task {
    Move,
    Star,
    Archive,
}

impl Task {
    pub const ALL: [Task; 3] = [Task::Move, Task::Star, Task::Archive];

    fn key(self) -> &'static str {
        match self {
            Task::Move => "j",
            Task::Star => "s",
            Task::Archive => "e",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Task::Move => "Next message",
            Task::Star => "Star it",
            Task::Archive => "Archive it",
        }
    }
}

pub struct Practice {
    rows: Vec<Row>,
    cursor: usize,
    bar: Animated,
    done: Vec<Task>,
}

const MAIL: [(&str, &str); 4] = [
    ("Mara Lindqvist", "Dinner on Friday?"),
    ("Northwind Trains", "Your ticket to Lisbon"),
    ("Weekly Bread", "Seven loaves worth the wait"),
    ("Theo Park", "Notes from this morning"),
];

/// The list's height with every row in it.
pub const LIST: f32 = ROW * MAIL.len() as f32;

impl Practice {
    pub fn new() -> Self {
        Self {
            rows: MAIL
                .into_iter()
                .enumerate()
                .map(|(ix, (from, subject))| Row {
                    from,
                    subject,
                    starred: false,
                    y: Animated::new(ix as f32 * ROW, SpringConfig::GLIDE),
                    gone: None,
                })
                .collect(),
            cursor: 0,
            bar: Animated::new(0., SpringConfig::SNAPPY),
            done: Vec::new(),
        }
    }

    fn left(&self) -> Vec<usize> {
        (0..self.rows.len())
            .filter(|ix| self.rows[*ix].gone.is_none())
            .collect()
    }

    pub fn done(&self, task: Task) -> bool {
        self.done.contains(&task)
    }

    pub fn finished(&self) -> bool {
        Task::ALL.iter().all(|task| self.done(*task))
    }

    fn mark(&mut self, task: Task) {
        if !self.done(task) {
            self.done.push(task);
        }
    }

    /// Whether `key` is one that is practised here. Archiving returns the
    /// row that went, for the envelope to catch.
    pub fn press(&mut self, key: &str, now: Instant) -> Option<Task> {
        let left = self.left();
        let task = match key {
            "j" | "down" => {
                self.cursor = (self.cursor + 1).min(left.len().saturating_sub(1));
                Task::Move
            }
            "k" | "up" => {
                self.cursor = self.cursor.saturating_sub(1);
                Task::Move
            }
            "s" => {
                let row = self.rows.get_mut(*left.get(self.cursor)?)?;
                row.starred = !row.starred;
                Task::Star
            }
            "e" => {
                self.rows[*left.get(self.cursor)?].gone = Some(now);
                Task::Archive
            }
            _ => return None,
        };
        self.mark(task);
        let left = self.left();
        self.cursor = self.cursor.min(left.len().saturating_sub(1));
        for (place, ix) in left.into_iter().enumerate() {
            self.rows[ix].y.set_target(place as f32 * ROW, now);
        }
        self.bar.set_target(self.cursor as f32 * ROW, now);
        Some(task)
    }

    pub fn advance(&mut self, now: Instant, reduce: bool) -> bool {
        let mut moving = self.bar.advance(now, reduce);
        for row in &mut self.rows {
            moving |= row.y.advance(now, reduce);
            moving |= !reduce && away(row.gone, now).is_some_and(|t| t < 1.);
        }
        moving
    }

    pub fn render(&self, width: f32, now: Instant, reduce: bool, theme: &Theme) -> AnyElement {
        let empty = self.left().is_empty();
        div()
            .relative()
            .w(px(width))
            .h(px(LIST))
            .rounded(radius::LG)
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .when(!empty, |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(self.bar.value()))
                        .left_0()
                        .w_full()
                        .h(px(ROW))
                        .rounded(radius::LG)
                        .bg(theme.selection),
                )
            })
            .when(empty, |el| {
                el.child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.text_muted)
                        .child("Inbox zero. That is how it feels."),
                )
            })
            .children(self.rows.iter().enumerate().filter_map(|(ix, row)| {
                let gone = away(row.gone, now);
                if gone.is_some_and(|t| t >= 1. || reduce) {
                    return None;
                }
                let gone = Easing::EaseOut.apply(gone.unwrap_or(0.));
                Some(
                    div()
                        .a11y_text(
                            ("onboarding-mail", ix),
                            format!("{}: {}", row.from, row.subject),
                        )
                        .absolute()
                        // Off to the envelope above.
                        .top(px(lerp(row.y.value(), row.y.value() - 120., gone)))
                        .left(px(lerp(0., width * 0.2, gone)))
                        .w(px(lerp(width, width * 0.6, gone)))
                        .opacity(1. - gone)
                        .h(px(ROW))
                        .px(space::S3)
                        .flex()
                        .items_center()
                        .gap(space::S3)
                        .overflow_hidden()
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(px(24.))
                                .rounded(radius::FULL)
                                .bg(theme.account_colors[ix % theme.account_colors.len()])
                                .text_size(text::XS)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.on_tile)
                                .child(row.from.chars().take(1).collect::<String>()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(px(124.))
                                .truncate()
                                .text_size(text::BASE)
                                .font_weight(FontWeight::MEDIUM)
                                .child(row.from),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(text::BASE)
                                .text_color(theme.text_muted)
                                .child(row.subject),
                        )
                        .when(row.starred, |el| {
                            el.child(
                                Icon::new(IconName::StarFilled)
                                    .size(px(14.))
                                    .color(theme.star),
                            )
                        }),
                )
            }))
            .into_any_element()
    }

    /// The keys to try, ticked as they are used.
    pub fn render_tasks(&self, theme: &Theme) -> AnyElement {
        div()
            .flex()
            .flex_wrap()
            .justify_center()
            .gap(space::S4)
            .children(Task::ALL.into_iter().enumerate().map(|(ix, task)| {
                let done = self.done(task);
                div()
                    .a11y_text(
                        ("onboarding-task", ix),
                        format!(
                            "{}: {}{}",
                            display_keys(task.key()),
                            task.name(),
                            if done { ", done" } else { "" }
                        ),
                    )
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .text_size(text::SM)
                    .text_color(if done { theme.text } else { theme.text_muted })
                    .child(if done {
                        Icon::new(IconName::Check)
                            .size(px(14.))
                            .color(theme.success)
                            .into_any_element()
                    } else {
                        KeyHint::keys(task.key()).into_any_element()
                    })
                    .child(task.name())
            }))
            .into_any_element()
    }
}

fn away(gone: Option<Instant>, now: Instant) -> Option<f32> {
    let elapsed = now.saturating_duration_since(gone?).as_secs_f32();
    Some((elapsed / motion::scaled(AWAY).as_secs_f32().max(0.001)).min(1.))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_is_practised_and_the_list_can_be_emptied() {
        let now = Instant::now();
        let mut practice = Practice::new();
        assert_eq!(practice.press("x", now), None);
        assert_eq!(practice.press("j", now), Some(Task::Move));
        assert_eq!(practice.press("s", now), Some(Task::Star));
        assert!(!practice.finished());
        for _ in 0..MAIL.len() {
            assert_eq!(practice.press("e", now), Some(Task::Archive));
        }
        assert!(practice.finished() && practice.left().is_empty());
        // Nothing left to archive or star; nothing breaks either.
        for key in ["e", "s"] {
            assert_eq!(practice.press(key, now), None);
        }
        practice.press("k", now);
    }

    #[test]
    fn letters_go_to_channels_there_are_and_the_flight_ends() {
        assert!(LETTERS.iter().all(|to| *to < CHANNELS));
        for channel in 0..CHANNELS {
            assert!(LETTERS.contains(&channel), "{channel} gets no mail");
        }
        let mut sorting = Sorting::new();
        let now = Instant::now();
        assert!(!sorting.moving(now, false), "still until it is played");
        sorting.play(now);
        assert!(sorting.moving(now, false) && !sorting.moving(now, true));
        assert!(!sorting.moving(now + Duration::from_secs(60), false));
    }
}
