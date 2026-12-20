//! Drawing the canvas: the header, the document column, every block type,
//! the empty states and the ask bar.
//!
//! The document is a centred reading column ([`COLUMN_WIDTH`]) with a
//! gutter on the left for the drag handle and the cursor bar. Text blocks
//! use the reading scale (H1 28/34, H2 20/28, H3 16/24, body 15/24);
//! everything with structure (conversation cards, people, timeline, stats,
//! charts, callouts, the actions-taken log, the agent's status) is a card
//! of the glass kit. Colours come from [`Theme`] only, so light, dark,
//! Increase Contrast and Reduce Transparency apply unchanged; animation
//! (a new block fading in, the agent's pulse) is skipped under Reduce
//! Motion.

use super::model::{self, Target};
use super::{CanvasView, ThreadOp, charts, editor, inline};
use crate::keymap::{self as km};
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::motion::{self, Easing, GlassOverlay, effects};
use crate::ui::components::shortcut_hints::{Placement, ShortcutBadge};
use crate::ui::components::{Avatar, Button, Icon, IconButton, IconName, KeyHint, glass, tooltip};
use chrono::{Local, TimeZone};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, ClickEvent, Context, FontWeight, Hsla,
    MouseButton, Pixels, Render, SharedString, Transformation, Window, div, linear_color_stop,
    linear_gradient, list, prelude::*, pulsating_between, px, radians, relative,
};
use romail_avatars::AvatarSlot;
use romail_canvas::actions::{ActionKindTag, ActionRecord};
use romail_canvas::blocks::{
    ActionEntry, AgentState, Block, CanvasIcon, ChartKind, EmbedAction, MailRef, SenderEntry, Span,
    StatItem, TimelineItem, TimelineKind, Tone,
};
use romail_canvas::doc::{BlockId, BlockNode};
use romail_core::Timestamp;
use romail_core::canvas::GUARDRAIL_SUMMARIES;
use romail_core::system_labels;
use std::rc::Rc;
use std::time::Duration;

/// Width of the reading column, gutters included.
pub const COLUMN_WIDTH: f32 = 780.;
/// The left gutter (drag handle, cursor bar) and the right margin.
pub const GUTTER: f32 = 34.;
/// The ask bar: its height and its distance from the pane's bottom.
const ASK_BAR_HEIGHT: f32 = 42.;
const ASK_BAR_BOTTOM: f32 = 20.;
/// Room under the document (the list's bottom padding): the ask bar and a
/// margin above it, so the last block scrolls fully clear of the bar (and
/// of the fade behind it), as does the block under the cursor.
const BOTTOM_ROOM: f32 = ASK_BAR_BOTTOM + ASK_BAR_HEIGHT + 40.;
/// The fade behind the ask bar: content scrolling under the bar dissolves
/// into the page instead of colliding with it.
const ASK_SCRIM_HEIGHT: f32 = ASK_BAR_BOTTOM + ASK_BAR_HEIGHT + 30.;
/// How far above the pane's bottom something floating (the toasts) must
/// sit to clear the ask bar, with a 12 px gap.
pub const ASK_BAR_CLEARANCE: Pixels = px(ASK_BAR_BOTTOM + ASK_BAR_HEIGHT + 12.);

/// Arrival of a block the agent wrote: the fade-and-rise, the band of
/// light that crosses it once, the stagger between blocks of one batch.
pub(super) const ARRIVE_FADE: Duration = Duration::from_millis(380);
pub(super) const ARRIVE_TOTAL: Duration = Duration::from_millis(900);
pub(super) const ARRIVE_STAGGER: Duration = Duration::from_millis(45);
pub(super) const ARRIVE_STAGGER_MAX: u32 = 12;

/// What a block being dragged carries.
#[derive(Clone)]
pub(super) struct DraggedBlock {
    pub id: BlockId,
    pub from: usize,
    pub label: SharedString,
}

/// The little card under the pointer while a block is dragged.
pub(super) struct DragPreview {
    label: SharedString,
}

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx);
        glass::panel(cx)
            .px(space::S3)
            .py(space::S1_5)
            .max_w(px(320.))
            .text_size(text::BASE)
            .text_color(theme.text)
            .flex()
            .items_center()
            .gap(space::S2)
            .child(
                Icon::new(IconName::Layers)
                    .size(px(13.))
                    .color(theme.text_muted),
            )
            .child(div().truncate().child(self.label.clone()))
    }
}

fn tone_color(tone: Tone, theme: &Theme) -> Hsla {
    match tone {
        Tone::Neutral => theme.text_muted,
        Tone::Accent => theme.accent,
        Tone::Success => theme.success,
        Tone::Warning => theme.warning,
        Tone::Danger => theme.danger,
    }
}

fn canvas_icon(icon: CanvasIcon) -> IconName {
    match icon {
        CanvasIcon::Briefing => IconName::Canvas,
        CanvasIcon::Mail => IconName::Mail,
        CanvasIcon::Reply => IconName::Reply,
        CanvasIcon::Calendar => IconName::Clock,
        CanvasIcon::Clock => IconName::Clock,
        CanvasIcon::Check => IconName::Check,
        CanvasIcon::Star => IconName::StarFilled,
        CanvasIcon::Person => IconName::User,
        CanvasIcon::Warning => IconName::Warning,
        CanvasIcon::Info => IconName::Info,
        CanvasIcon::Sparkle => IconName::Sparkles,
        CanvasIcon::Archive => IconName::Archive,
        CanvasIcon::Trash => IconName::Trash,
        CanvasIcon::Label => IconName::Tag,
        CanvasIcon::Terminal => IconName::Command,
        CanvasIcon::Link => IconName::Link,
    }
}

fn tone_icon(tone: Tone) -> CanvasIcon {
    match tone {
        Tone::Neutral | Tone::Accent => CanvasIcon::Info,
        Tone::Success => CanvasIcon::Check,
        Tone::Warning | Tone::Danger => CanvasIcon::Warning,
    }
}

/// `9:30` in the user's time zone.
fn clock(ts: Timestamp) -> String {
    Local
        .timestamp_millis_opt(ts.as_millis())
        .single()
        .map(|t| t.format("%-H:%M").to_string())
        .unwrap_or_default()
}

/// "Ana Ruiz, Ben Ode +2".
fn people_line(people: &[String]) -> String {
    let names: Vec<String> = people
        .iter()
        .map(|p| {
            if p.contains('@') && !p.contains(' ') {
                model::name_from_email(p)
            } else {
                p.clone()
            }
        })
        .collect();
    match names.len() {
        0 => String::new(),
        1 | 2 => names.join(", "),
        n => format!("{}, {} +{}", names[0], names[1], n - 2),
    }
}

/// The canvas mark: the Canvas glyph on a small accent gradient tile.
pub fn canvas_mark(size: Pixels, current: bool, cx: &App) -> AnyElement {
    let theme = Theme::get(cx);
    let top = theme.accent;
    let bottom = Hsla {
        h: (theme.accent.h + 0.07) % 1.0,
        s: (theme.accent.s * 0.9).min(1.),
        l: (theme.accent.l * 0.82).max(0.2),
        a: 1.,
    };
    div()
        .flex_none()
        .size(size)
        .rounded(size * 0.28)
        .flex()
        .items_center()
        .justify_center()
        .bg(linear_gradient(
            160.,
            linear_color_stop(top, 0.),
            linear_color_stop(bottom, 1.),
        ))
        .when(current, |el| {
            el.border_1().border_color(theme.highlight_inner)
        })
        .child(
            Icon::new(IconName::Canvas)
                .size(size * 0.62)
                .color(theme.on_tile),
        )
        .into_any_element()
}

/// Reading scale of a text block: (size, line height, weight).
fn text_scale(block: &Block) -> (Pixels, Pixels, FontWeight) {
    match block {
        Block::Heading { level: 1, .. } => (px(28.), px(34.), FontWeight::BOLD),
        Block::Heading { level: 2, .. } => (px(20.), px(28.), FontWeight::SEMIBOLD),
        Block::Heading { .. } => (px(16.), px(24.), FontWeight::SEMIBOLD),
        Block::Code { .. } => (px(13.), px(20.), FontWeight::NORMAL),
        _ => (px(15.), px(24.), FontWeight::NORMAL),
    }
}

/// Blocks drawn as a card (a section of their own).
fn is_card(block: &Block) -> bool {
    matches!(
        block,
        Block::Timeline { .. }
            | Block::SenderStack { .. }
            | Block::Chart { .. }
            | Block::Stats { .. }
            | Block::ActionLog { .. }
            | Block::ThreadEmbed { .. }
            | Block::Callout { .. }
            | Block::Code { .. }
    )
}

/// Space above a block, by what it is and what precedes it. One rhythm
/// for the page: sections (a heading, or a card after text) get room
/// above, what belongs together (a heading and its content, a run of
/// list items or of conversation cards) sits close.
fn space_above(block: &Block, previous: Option<&Block>) -> Pixels {
    let list = |b: &Block| model::is_list_block(b);
    match (block, previous) {
        (_, None) => px(32.),
        (Block::Heading { level: 1, .. }, _) => px(24.),
        (Block::Heading { level: 2, .. }, _) => px(32.),
        (Block::Heading { .. }, _) => px(20.),
        (Block::Ask { .. }, _) => px(20.),
        // A run of to-dos is one card: its rows touch.
        (Block::Todo { .. }, Some(Block::Todo { .. })) => px(0.),
        (b, Some(p)) if list(b) && list(p) => px(2.),
        (_, Some(Block::Heading { .. })) => px(10.),
        (Block::Paragraph { .. }, Some(Block::Paragraph { .. })) => px(8.),
        (Block::ThreadEmbed { .. }, Some(Block::ThreadEmbed { .. })) => px(10.),
        (b, Some(p)) if is_card(b) && is_card(p) => px(14.),
        // A card (or the to-do card) after running text starts a section.
        (b, Some(_)) if is_card(b) || matches!(b, Block::Todo { .. }) => px(20.),
        _ => px(14.),
    }
}

/// A timeline row: the title's line height and the row's vertical padding.
const TIMELINE_LINE: f32 = 20.;
const TIMELINE_PAD: f32 = 6.;

/// The title row of a card section (timeline, actions taken): a small
/// icon tile and the title at the card-title size, padded like the rows
/// under it. `tint` colours the tile (neutral when `None`).
fn card_title(icon: IconName, tint: Option<Hsla>, title: &str, theme: &Theme) -> gpui::Div {
    let (fill, ink) = match tint {
        Some(color) => (color.opacity(0.15), color),
        None => (theme.surface_active, theme.text_muted),
    };
    div()
        .px(space::S2)
        .pb(space::S2)
        .flex()
        .items_center()
        .gap(space::S2)
        .child(
            div()
                .flex_none()
                .size(px(22.))
                .rounded(radius::SM)
                .bg(fill)
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon).size(px(13.)).color(ink)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(text::BODY)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(title.to_owned()),
        )
}

/// A sender stack's discs and how much each overlaps the one before.
const STACK_DISC: f32 = 32.;
const STACK_OVERLAP: f32 = 9.;

/// Height of the drag grip in the gutter.
const GRIP: f32 = 20.;
/// Vertical padding of a to-do inside its group card: the run's ends, and
/// between two to-dos (half on each).
const TODO_CARD_END: f32 = 10.;
const TODO_CARD_GAP: f32 = 2.;

/// How far down the gutter's grip sits so it centres on the block's first
/// line of text, or on its card's title row.
fn handle_offset(block: &Block, first_todo_in_card: bool) -> Pixels {
    let on_line = |line: Pixels| (line - px(GRIP)) / 2.;
    match block {
        Block::Todo { .. } => {
            let (_, line, _) = text_scale(block);
            let pad = if first_todo_in_card {
                TODO_CARD_END
            } else {
                TODO_CARD_GAP
            };
            on_line(line) + px(pad)
        }
        Block::Heading { .. }
        | Block::Paragraph { .. }
        | Block::Bullet { .. }
        | Block::Numbered { .. }
        | Block::Quote { .. }
        | Block::Ask { .. } => {
            let (_, line, _) = text_scale(block);
            on_line(line).max(px(0.))
        }
        // Card padding, then a title row about 22 high.
        Block::Callout { .. } => px(12.) + on_line(px(24.)),
        Block::Code { .. } => px(10.),
        Block::Divider => on_line(px(24.)),
        _ => px(12.) + on_line(px(22.)),
    }
}

/// A to-do inside the card its run forms: the card's fill and edges, the
/// top corners on the first to-do, the bottom ones on the last, so the
/// rows (each its own list item) join into one card. The selection is
/// drawn as the card's fill.
fn todo_frame(
    content: AnyElement,
    first: bool,
    last: bool,
    selected: bool,
    focused: bool,
    theme: &Theme,
) -> AnyElement {
    let fill = if !selected {
        theme.surface_raised
    } else if focused {
        crate::theme::composite(theme.selection, theme.surface_raised)
    } else {
        crate::theme::composite(theme.selection_inactive, theme.surface_raised)
    };
    div()
        .w_full()
        .px(space::S3)
        .pt(px(if first { TODO_CARD_END } else { TODO_CARD_GAP }))
        .pb(px(if last { TODO_CARD_END } else { TODO_CARD_GAP }))
        .bg(fill)
        .border_color(theme.border_subtle)
        .border_l_1()
        .border_r_1()
        .when(first, |el| el.border_t_1().rounded_t(radius::PANEL))
        .when(last, |el| el.border_b_1().rounded_b(radius::PANEL))
        .child(content)
        .into_any_element()
}

impl CanvasView {
    /// A callback for links in inline text.
    fn link_handler(&self, cx: &mut Context<Self>) -> inline::LinkHandler {
        let this = cx.entity().downgrade();
        Rc::new(move |click, _window, cx| {
            cx.stop_propagation();
            this.update(cx, |this, cx| this.follow_link(click, cx)).ok();
        })
    }

    fn spans(
        &self,
        id: impl Into<gpui::ElementId>,
        spans: &[Span],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let on_link = self.link_handler(cx);
        inline::render(id, spans, on_link, cx)
    }

    // -----------------------------------------------------------------------
    // The header
    // -----------------------------------------------------------------------

    pub(super) fn render_header(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx).clone();
        // The week strip gives way in a narrow pane (the chevrons and
        // `[` / `]` stay), so the header never pushes the pane wider and
        // the subtitle keeps its room. The pane, not the window: the
        // sidebar and the assistant share the window. Before the first
        // layout, guess the pane from the window.
        let pane = match self.pane_width.get() {
            w if w > 0. => w,
            _ => f32::from(window.viewport_size().width) - 240.,
        };
        let strip_days = model::strip_days(pane);
        let running = !self.running_runs().is_empty();
        let (title, subtitle): (String, String) = match &self.target {
            Target::Day(day) => {
                let title = model::day_title(*day, self.today);
                let mut subtitle = if *day == self.today || title != model::day_long(*day) {
                    model::day_subtitle(*day, self.today)
                } else {
                    String::new()
                };
                if let Some(at) = self.doc.as_ref().and_then(|d| d.generated_at) {
                    if !subtitle.is_empty() {
                        subtitle.push_str("  ·  ");
                    }
                    subtitle.push_str(&format!("Written at {}", clock(at)));
                }
                (title, subtitle)
            }
            Target::Page(_) => (
                self.doc
                    .as_ref()
                    .map(|d| d.title.clone())
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| "Untitled page".to_owned()),
                self.doc
                    .as_ref()
                    .map(|d| format!("Page  ·  edited {}", crate::format::full_date(d.updated_at)))
                    .unwrap_or_default(),
            ),
        };
        let day_strip = (strip_days > 0).then(|| self.render_day_strip(strip_days, &theme, cx));
        let is_today = self.target == Target::Day(self.today);
        let chevron = |id: &'static str, back: bool, label: &'static str, key: &'static str| {
            div()
                .id(id)
                .size(px(26.))
                .rounded(radius::CONTROL)
                .flex()
                .items_center()
                .justify_center()
                .hover(|el| el.bg(theme.surface_hover))
                .cursor_pointer()
                .tooltip(tooltip::text(label, Some(key)))
                .child(ShortcutBadge::new(id, key, Placement::Below))
                .child(
                    Icon::new(IconName::ChevronRight)
                        .size(px(14.))
                        .color(theme.text_muted)
                        .transformation(if back {
                            Transformation::rotate(radians(std::f32::consts::PI))
                        } else {
                            Transformation::rotate(radians(0.))
                        }),
                )
        };
        let actions = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(space::S1)
            .when(matches!(self.target, Target::Day(_)), |el| {
                el.child(
                    chevron("canvas-prev-day", true, "Previous day", "[")
                        .on_click(cx.listener(|this, _, _, cx| this.step_day(-1, cx))),
                )
                .children(day_strip)
                .child(
                    chevron("canvas-next-day", false, "Next day", "]")
                        .when(is_today, |el| el.opacity(0.35))
                        .on_click(cx.listener(|this, _, _, cx| this.step_day(1, cx))),
                )
                .when(!is_today, |el| {
                    el.child(
                        Button::new("canvas-today", "Today")
                            .small()
                            .ghost()
                            .tooltip("Back to today", Some("T"))
                            .on_click({
                                let this = cx.entity().downgrade();
                                move |_, _, cx| {
                                    this.update(cx, |this, cx| this.show_today(cx)).ok();
                                }
                            }),
                    )
                })
            })
            .child(
                div()
                    .w(px(1.))
                    .h(px(18.))
                    .mx(space::S1)
                    .bg(theme.border_subtle),
            )
            .child(if running {
                Button::new("canvas-stop", "Stop")
                    .small()
                    .icon(IconName::Close)
                    .key("⌘.")
                    .on_click({
                        let this = cx.entity().downgrade();
                        move |_, _, cx| {
                            this.update(cx, |this, cx| this.stop(cx)).ok();
                        }
                    })
                    .into_any_element()
            } else {
                let has_doc = self.doc.as_ref().is_some_and(|d| !d.blocks.is_empty());
                Button::new(
                    "canvas-regenerate",
                    match (&self.target, has_doc) {
                        (Target::Day(_), false) => "Write briefing",
                        (Target::Day(_), true) => "Refresh",
                        (Target::Page(_), _) => "Refresh",
                    },
                )
                .small()
                .icon(IconName::Sparkles)
                .tooltip("Have Canvas look at new mail", None)
                .on_click({
                    let this = cx.entity().downgrade();
                    move |_, _, cx| {
                        this.update(cx, |this, cx| this.regenerate(cx)).ok();
                    }
                })
                .into_any_element()
            })
            .child(
                IconButton::new("canvas-new-page", IconName::Plus)
                    .small()
                    .tooltip("New page", None)
                    .on_click({
                        let this = cx.entity().downgrade();
                        move |_, _, cx| {
                            this.update(cx, |this, cx| this.new_page(cx)).ok();
                        }
                    }),
            );
        // Measures the pane for the next frame; when the strip drawn does
        // not fit what was measured (a resize, the assistant opening), one
        // more frame draws the right one.
        let measure = {
            let cell = self.pane_width.clone();
            gpui::canvas(
                move |bounds, window, _| {
                    let width = f32::from(bounds.size.width);
                    cell.set(width);
                    if model::strip_days(width) != strip_days {
                        window.on_next_frame(|window, _| window.refresh());
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0()
        };
        div()
            .relative()
            .flex_none()
            .w_full()
            .min_h(px(64.))
            .px(space::S5)
            .py(space::S2)
            .flex()
            .items_center()
            .gap(space::S4)
            .bg(theme.glass_chrome)
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(measure)
            .child(canvas_mark(px(30.), true, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_size(text::XL)
                            .line_height(px(24.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.text)
                            .child(title),
                    )
                    // Wraps to a second line rather than losing its end.
                    .when(!subtitle.is_empty(), |el| {
                        el.child(
                            div()
                                .mt(px(1.))
                                .text_size(text::SM)
                                .line_height(px(16.))
                                .text_color(theme.text_faint)
                                .line_clamp(2)
                                .text_ellipsis()
                                .child(subtitle),
                        )
                    }),
            )
            .child(actions)
            .into_any_element()
    }

    fn render_day_strip(&self, count: usize, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let shown = self.day();
        let days = model::recent_days(self.today, count);
        div()
            .flex()
            .items_center()
            .gap(px(2.))
            .children(days.into_iter().enumerate().map(|(i, day)| {
                let (weekday, number) = model::day_chip(day);
                let current = shown == Some(day);
                let today = day == self.today;
                let has = self.has_briefing(day);
                div()
                    .id(("canvas-day", i))
                    .w(px(34.))
                    .h(px(40.))
                    .rounded(radius::CONTROL)
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(current, |el| el.bg(theme.accent_fill))
                    .when(!current, |el| el.hover(|el| el.bg(theme.surface_hover)))
                    .tooltip(tooltip::text(model::day_long(day), None))
                    .child(
                        div()
                            .text_size(px(9.5))
                            .line_height(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if current {
                                theme.text_on_accent.opacity(0.85)
                            } else if model::is_weekend(day) {
                                theme.text_faint.opacity(0.7)
                            } else {
                                theme.text_faint
                            })
                            .child(weekday.to_uppercase()),
                    )
                    .child(
                        div()
                            .text_size(text::BASE)
                            .line_height(px(16.))
                            .font_weight(if today {
                                FontWeight::BOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if current {
                                theme.text_on_accent
                            } else if today {
                                theme.accent_text
                            } else {
                                theme.text
                            })
                            .child(number),
                    )
                    .child(div().mt(px(2.)).size(px(4.)).rounded_full().bg(if !has {
                        theme.clear
                    } else if current {
                        theme.text_on_accent
                    } else {
                        theme.accent
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.show_day(day, cx)))
            }))
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // The document
    // -----------------------------------------------------------------------

    pub(super) fn render_document(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.start_pending_edit(window, cx);
        let theme = Theme::get(cx).clone();
        let enabled = super::hub(cx).is_none_or(|h| h.read(cx).enabled());
        let unavailable = super::hub(cx).and_then(|h| h.read(cx).unavailable().map(str::to_owned));
        let content: AnyElement = if !enabled {
            self.render_notice(
                IconName::Canvas,
                "Canvas is off",
                "Turn it on in Settings › Canvas to get a briefing of your mail each morning.",
                None,
                cx,
            )
        } else if let Some(error) = &self.error {
            self.render_notice(
                IconName::Warning,
                "The canvas could not be opened",
                &error.clone(),
                None,
                cx,
            )
        } else if self.missing {
            let label = match &self.target {
                Target::Day(day) => {
                    // "Yesterday" / "Today" are words mid-sentence; dates
                    // keep their capitals.
                    let title = model::day_title(*day, self.today);
                    let title = match title.as_str() {
                        "Today" | "Yesterday" => title.to_lowercase(),
                        _ => title,
                    };
                    format!("No briefing for {title}")
                }
                Target::Page(_) => "This page is gone".to_owned(),
            };
            self.render_notice(
                IconName::Clock,
                &label,
                "Canvas writes a briefing on the days it runs. You can still have it look back at that day.",
                Some("Write one for this day"),
                cx,
            )
        } else if self.doc.as_ref().is_some_and(|d| d.blocks.is_empty()) {
            self.render_welcome(cx)
        } else if self.doc.is_some() {
            div()
                .relative()
                .size_full()
                .child(
                    // The bottom padding is the ask bar's room: GPUI's list
                    // counts its padding when it reveals an item, so the
                    // block under the cursor never ends up behind the bar.
                    list(
                        self.list.clone(),
                        cx.processor(|this, ix: usize, window, cx| this.render_row(ix, window, cx)),
                    )
                    .pb(px(BOTTOM_ROOM))
                    .size_full(),
                )
                .child(self.render_ask_scrim(&theme))
                .child(crate::ui::components::scroll::list_scrollbar(
                    &self.list, cx,
                ))
                .child(self.render_ask_bar(&theme, cx))
                .into_any_element()
        } else {
            div().into_any_element()
        };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .when_some(unavailable, |el, message| {
                el.child(
                    div()
                        .flex_none()
                        .mx_auto()
                        .mt(space::S3)
                        .px(space::S3)
                        .py(space::S2)
                        .max_w(px(COLUMN_WIDTH - GUTTER * 2.))
                        .rounded(radius::CONTROL)
                        .bg(theme.warning.opacity(0.10))
                        .border_1()
                        .border_color(theme.warning.opacity(0.3))
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .text_size(text::SM)
                        .text_color(theme.text_muted)
                        .child(
                            Icon::new(IconName::Warning)
                                .size(px(14.))
                                .color(theme.warning),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(format!("The canvas agent is unavailable: {message}")),
                        ),
                )
            })
            // What Romail learned from the user (crate::ui::learn::band):
            // above today's briefing only.
            .when_some(
                (enabled && self.target == Target::Day(self.today))
                    .then(|| crate::ui::learn::hub(cx))
                    .flatten()
                    .and_then(|hub| crate::ui::learn::band::render(&hub, cx)),
                |el, band| el.child(band),
            )
            .child(div().relative().flex_1().min_h_0().child(content))
            .into_any_element()
    }

    /// A centred notice (Canvas off, a day with no briefing, an error).
    fn render_notice(
        &self,
        icon: IconName,
        title: &str,
        body: &str,
        action: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::get(cx).clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(space::S3)
            .px(space::S8)
            .child(
                div()
                    .size(px(44.))
                    .rounded(radius::PANEL)
                    .bg(theme.surface_hover)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(icon).size(px(20.)).color(theme.text_muted)),
            )
            .child(
                div()
                    .text_size(text::LG)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(title.to_owned()),
            )
            .child(
                div()
                    .max_w(px(380.))
                    .text_center()
                    .text_size(text::BASE)
                    .line_height(px(19.))
                    .text_color(theme.text_muted)
                    .child(body.to_owned()),
            )
            .when_some(action, |el, label| {
                el.child(
                    Button::new("canvas-notice-action", label)
                        .primary()
                        .icon(IconName::Sparkles)
                        .on_click({
                            let this = cx.entity().downgrade();
                            move |_, _, cx| {
                                this.update(cx, |this, cx| {
                                    if let Target::Day(day) = this.target {
                                        this.start_run(
                                            romail_canvas::RunKind::Briefing {
                                                day,
                                                scheduled: false,
                                            },
                                            cx,
                                        );
                                    }
                                })
                                .ok();
                            }
                        }),
                )
            })
            .into_any_element()
    }

    /// Today, before the first briefing: what Canvas is and its rules.
    fn render_welcome(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let hour = Local::now().format("%H").to_string().parse().unwrap_or(9);
        let is_page = matches!(self.target, Target::Page(_));
        let rules = GUARDRAIL_SUMMARIES.iter().enumerate().map(|(i, rule)| {
            let icon = match i {
                0 => IconName::Mail,
                1 => IconName::Trash,
                2 => IconName::Undo,
                3 => IconName::Settings,
                _ => IconName::Folder,
            };
            div()
                .flex()
                .items_center()
                .gap(space::S3)
                .py(px(7.))
                .when(i > 0, |el| {
                    el.border_t_1().border_color(theme.border_subtle)
                })
                .child(
                    div()
                        .flex_none()
                        .size(px(24.))
                        .rounded(radius::SM)
                        .bg(theme.accent_subtle)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(icon).size(px(13.)).color(theme.accent_text)),
                )
                .child(
                    div()
                        .text_size(text::BODY)
                        .text_color(theme.text)
                        .child(*rule),
                )
        });
        div()
            .id("canvas-welcome")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(COLUMN_WIDTH - GUTTER * 2.))
                    .px(space::S4)
                    .pt(px(56.))
                    .pb(px(48.))
                    .flex()
                    .flex_col()
                    .gap(space::S5)
                    .child(canvas_mark(px(52.), false, cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(space::S2)
                            .child(
                                div()
                                    .text_size(px(30.))
                                    .line_height(px(36.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme.text)
                                    .child(if is_page {
                                        "A blank page".to_owned()
                                    } else {
                                        format!("{}.", model::greeting(hour))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(16.))
                                    .line_height(px(25.))
                                    .text_color(theme.text_muted)
                                    .child(if is_page {
                                        "Write here, type / for blocks and conversations, or press I to ask Canvas to fill it in."
                                    } else {
                                        "Canvas reads your new mail and writes today's page: what needs you, what can wait, and everything it did on your behalf, with undo."
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S3)
                            .child(
                                Button::new(
                                    "canvas-make-briefing",
                                    if is_page { "Start writing" } else { "Make today's briefing" },
                                )
                                .primary()
                                .icon(if is_page { IconName::Compose } else { IconName::Sparkles })
                                .on_click({
                                    let this = cx.entity().downgrade();
                                    move |_, _, cx| {
                                        this.update(cx, |this, cx| {
                                            if matches!(this.target, Target::Page(_)) {
                                                this.insert_and_edit(
                                                    romail_canvas::doc::Position::End,
                                                    Block::Paragraph { text: Vec::new() },
                                                    cx,
                                                );
                                            } else {
                                                this.regenerate(cx);
                                            }
                                        })
                                        .ok();
                                    }
                                }),
                            )
                            .child(
                                Button::new("canvas-ask-first", "Ask a question")
                                    .ghost()
                                    .key("i")
                                    .on_click({
                                        let this = cx.entity().downgrade();
                                        move |_, window, cx| {
                                            this.update(cx, |this, cx| this.ask_at_end(window, cx)).ok();
                                        }
                                    }),
                            ),
                    )
                    .child(
                        glass::card(cx)
                            .mt(space::S3)
                            .px(space::S4)
                            .py(space::S3)
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .pb(space::S2)
                                    .text_size(text::XS)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_faint)
                                    .child("HOW CANVAS WORKS"),
                            )
                            .children(rules),
                    ),
            )
            .into_any_element()
    }

    /// The fade behind the ask bar: the page's background, from clear to
    /// nearly opaque at the bottom edge. It takes no input (scrolling and
    /// clicks reach the list) and goes with the bar while it is edited.
    fn render_ask_scrim(&self, theme: &Theme) -> AnyElement {
        let editing_ask = self
            .editing
            .as_ref()
            .is_some_and(|e| e.field == editor::FieldKind::Ask);
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(px(ASK_SCRIM_HEIGHT))
            .when(!editing_ask, |el| {
                el.bg(linear_gradient(
                    180.,
                    linear_color_stop(theme.background.opacity(0.), 0.),
                    linear_color_stop(theme.background.opacity(0.94), 0.7),
                ))
            })
            .into_any_element()
    }

    /// The floating "Ask Canvas" pill: glass with its sheen and lit rim;
    /// while the agent writes it glows faintly and a band of light keeps
    /// crossing it (nothing moves under Reduce Motion, no sheen under
    /// Reduce Transparency).
    fn render_ask_bar(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let editing_ask = self
            .editing
            .as_ref()
            .is_some_and(|e| e.field == editor::FieldKind::Ask);
        let running = !self.running_runs().is_empty();
        let prefs = motion::prefs(cx);
        let mut shadow = theme.shadow_panel();
        if running && !prefs.reduce_transparency {
            shadow.push(motion::glow(theme.accent, 0.7));
        }
        let band = div()
            .absolute()
            .top_0()
            .bottom_0()
            .w(relative(0.35))
            .bg(linear_gradient(
                90.,
                linear_color_stop(theme.light_specular.opacity(0.), 0.),
                linear_color_stop(theme.light_specular, 0.5),
            ))
            .with_animation(
                "ask-bar-band",
                Animation::new(Duration::from_millis(2200)).repeat(),
                |el, t| el.left(relative(t * 1.7 - 0.35)),
            );
        div()
            .absolute()
            .bottom(px(ASK_BAR_BOTTOM))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .when(editing_ask, |el| el.invisible())
            .child(
                glass::panel(cx)
                    .id("canvas-ask-bar")
                    .debug_selector(|| "canvas-ask-bar".to_owned())
                    .relative()
                    .overflow_hidden()
                    .w(px(460.))
                    .max_w(relative(0.88))
                    .h(px(ASK_BAR_HEIGHT))
                    .rounded(radius::FULL)
                    .px(space::S4)
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .cursor_text()
                    .shadow(shadow)
                    .when(running, |el| el.border_color(theme.accent.opacity(0.45)))
                    .hover(|el| el.border_color(theme.accent.opacity(0.5)))
                    .child(
                        Icon::new(IconName::Sparkles)
                            .size(px(15.))
                            .color(theme.accent),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_size(text::BODY)
                            .text_color(theme.text_faint)
                            .child(if running {
                                "Canvas is writing…  ask a follow-up"
                            } else {
                                "Ask Canvas about your mail…"
                            }),
                    )
                    .child(KeyHint::keys("i"))
                    .when(running && !prefs.reduce_motion, |el| el.child(band))
                    .child(GlassOverlay::new(theme, prefs, radius::FULL))
                    .on_click(cx.listener(|this, _, window, cx| this.ask_at_end(window, cx))),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // One row of the list
    // -----------------------------------------------------------------------

    fn click_row(
        &mut self,
        ix: usize,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(node) = self.doc.as_ref().and_then(|d| d.blocks.get(ix)).cloned() else {
            return;
        };
        if self.editing.as_ref().is_some_and(|e| e.id == node.id) {
            return;
        }
        if event.modifiers().shift {
            self.commit_edit(cx);
            self.move_cursor(ix, true, cx);
            self.focus_nav(window, cx);
            return;
        }
        self.selection = None;
        self.cursor = ix;
        self.sub_cursor = 0;
        let editable =
            model::is_text_block(&node.block) || matches!(node.block, Block::Ask { run: None, .. });
        if editable {
            self.begin_edit(ix, true, window, cx);
        } else {
            self.commit_edit(cx);
            self.focus_nav(window, cx);
            if event.click_count() >= 2 {
                self.activate(window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn render_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(doc) = self.doc.as_ref() else {
            return div().into_any_element();
        };
        let Some(node) = doc.blocks.get(ix).cloned() else {
            return div().into_any_element();
        };
        let previous = ix
            .checked_sub(1)
            .and_then(|p| doc.blocks.get(p))
            .map(|n| n.block.clone());
        // A run of to-dos reads as one card, like the other sections:
        // (first of the run, last of the run).
        let is_todo = |i: usize| {
            doc.blocks
                .get(i)
                .is_some_and(|n| matches!(n.block, Block::Todo { .. }))
        };
        let todo_group = matches!(node.block, Block::Todo { .. })
            .then(|| (ix == 0 || !is_todo(ix - 1), !is_todo(ix + 1)));
        let number = if matches!(node.block, Block::Numbered { .. }) {
            model::list_numbers(&doc.blocks[..=ix])[ix]
        } else {
            None
        };
        let theme = Theme::get(cx).clone();
        let nav_focused = self.focus.contains_focused(window, cx);
        let in_selection = self.selection.is_some() && self.selected_range().contains(&ix);
        let is_cursor = ix == self.cursor && self.editing.is_none();
        let editing_here = self.editing.as_ref().is_some_and(|e| e.id == node.id);
        let arrived = self.arrived.get(&node.id).copied();

        let content = if editing_here {
            self.render_editing_block(&node.block, number, &theme, cx)
        } else {
            self.render_block(ix, &node, number, &theme, cx)
        };
        let content = match todo_group {
            Some((first, last)) => {
                todo_frame(content, first, last, in_selection, nav_focused, &theme)
            }
            None => content,
        };
        let content = match arrived {
            Some(start) if !motion::prefs(cx).reduce_motion => {
                let now = std::time::Instant::now();
                let elapsed = now.saturating_duration_since(start).as_secs_f32();
                let total = motion::scaled(ARRIVE_TOTAL).as_secs_f32();
                if start <= now && elapsed >= total {
                    content
                } else {
                    window.request_animation_frame();
                    let fade = Easing::EaseOutQuint
                        .apply(elapsed / motion::scaled(ARRIVE_FADE).as_secs_f32());
                    let sweep = (start <= now).then(|| elapsed / total);
                    div()
                        .relative()
                        .w_full()
                        .top(px((1. - fade) * 10.))
                        .opacity(fade)
                        .child(content)
                        .child(effects::sweep(
                            sweep,
                            theme.light_specular,
                            radius::PANEL,
                            0.3,
                        ))
                        .into_any_element()
                }
            }
            _ => content,
        };

        let label: SharedString = {
            let plain = model::block_plain(&node.block);
            let plain = plain.lines().next().unwrap_or_default().trim().to_owned();
            if plain.is_empty() {
                node.block.kind().to_owned().into()
            } else {
                plain.chars().take(60).collect::<String>().into()
            }
        };
        let accent = theme.accent;
        // The grip sits on the block's first line (or its card's title).
        let handle_top = handle_offset(&node.block, todo_group.is_some_and(|(first, _)| first));
        let handle = div()
            .id("handle")
            .flex_none()
            .w(px(GUTTER))
            .flex()
            .justify_end()
            .pr(px(8.))
            .pt(handle_top)
            .child(
                div()
                    .id("grip")
                    .size(px(20.))
                    .rounded(radius::SM)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_grab()
                    .text_size(px(13.))
                    .text_color(theme.text_faint)
                    .invisible()
                    .group_hover("canvas-row", |el| el.visible())
                    .hover(|el| el.bg(theme.surface_hover))
                    .tooltip(tooltip::text("Drag to move", Some("⌥↑ ⌥↓")))
                    .child("⋮⋮")
                    .on_drag(
                        DraggedBlock {
                            id: node.id.clone(),
                            from: ix,
                            label: label.clone(),
                        },
                        |drag, _, _, cx| {
                            cx.new(|_| DragPreview {
                                label: drag.label.clone(),
                            })
                        },
                    ),
            );
        let cursor_bar = div()
            .absolute()
            .left(px(-10.))
            .top(px(2.))
            .bottom(px(2.))
            .w(px(3.))
            .rounded_full()
            .bg(if nav_focused {
                accent
            } else {
                theme.border_strong
            });
        let body = div()
            .relative()
            .flex_1()
            .min_w_0()
            .rounded(radius::CONTROL)
            // A grouped to-do draws its selection inside its card.
            .when(in_selection && todo_group.is_none(), |el| {
                el.bg(if nav_focused {
                    theme.selection
                } else {
                    theme.selection_inactive
                })
            })
            .when(is_cursor && !in_selection && nav_focused, |el| {
                el.child(cursor_bar)
            })
            .child(content);
        let row = div()
            .id(("canvas-row", ix))
            .group("canvas-row")
            .w_full()
            .flex()
            .justify_center()
            .pt(space_above(&node.block, previous.as_ref()))
            .child(
                div()
                    .w(px(COLUMN_WIDTH))
                    .max_w_full()
                    .flex()
                    .items_start()
                    .pr(px(GUTTER))
                    .child(handle)
                    .child(body),
            )
            .drag_over::<DraggedBlock>(move |style, drag, _, _| {
                if drag.from < ix {
                    style.border_b_2().border_color(accent)
                } else if drag.from > ix {
                    style.border_t_2().border_color(accent)
                } else {
                    style
                }
            })
            .on_drop(cx.listener(move |this, drag: &DraggedBlock, _, cx| {
                let to = if drag.from < ix { ix + 1 } else { ix };
                this.drop_block(drag.id.clone(), to, cx);
            }))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click_row(ix, event, window, cx)
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        row.into_any_element()
    }

    /// The edited block: its decoration with the text field in place of
    /// the text, at the block's own type scale.
    fn render_editing_block(
        &self,
        block: &Block,
        number: Option<usize>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let block = self
            .editing
            .as_ref()
            .map(|e| e.block.clone())
            .unwrap_or_else(|| block.clone());
        let (size, line, weight) = text_scale(&block);
        let Some(field) = self.render_editor(cx) else {
            return div().into_any_element();
        };
        let field = div()
            .flex_1()
            .min_w_0()
            .text_size(size)
            .line_height(line)
            .font_weight(weight)
            .text_color(theme.text)
            .when(matches!(block, Block::Code { .. }), |el| {
                el.font_family(theme.font_mono.clone())
            })
            .child(field);
        match &block {
            Block::Ask { .. } => div()
                .w_full()
                .px(space::S3)
                .py(space::S2)
                .rounded(radius::PANEL)
                .bg(theme.accent_subtle)
                .border_1()
                .border_color(theme.accent.opacity(0.45))
                .flex()
                .items_start()
                .gap(space::S2)
                .child(
                    div().flex_none().h(line).flex().items_center().child(
                        Icon::new(IconName::Sparkles)
                            .size(px(14.))
                            .color(theme.accent),
                    ),
                )
                .child(field)
                .child(
                    div()
                        .flex_none()
                        .h(line)
                        .flex()
                        .items_center()
                        .child(KeyHint::keys("enter")),
                )
                .into_any_element(),
            Block::Code { .. } => glass::well(cx)
                .w_full()
                .px(space::S3)
                .py(space::S2)
                .child(field)
                .into_any_element(),
            _ => {
                let ix = self
                    .editing
                    .as_ref()
                    .and_then(|e| self.doc.as_ref()?.index_of(&e.id))
                    .unwrap_or(self.cursor);
                self.decorate(ix, &block, number, field.into_any_element(), theme, cx)
            }
        }
    }

    /// The decoration of a text block around its text: bullets, numbers,
    /// checkboxes, quote bars, callout cards.
    /// `ix` is the block's index in the document: a to-do's checkbox
    /// toggles that block (two identical to-dos are still two blocks).
    fn decorate(
        &self,
        ix: usize,
        block: &Block,
        number: Option<usize>,
        text_el: AnyElement,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (_, line, _) = text_scale(block);
        let indent = |depth: u8| px(26. * depth as f32);
        let marker = |content: AnyElement| {
            div()
                .flex_none()
                .w(px(24.))
                .h(line)
                .flex()
                .items_center()
                .child(content)
        };
        match block {
            Block::Bullet { depth, .. } => div()
                .w_full()
                .flex()
                .pl(indent(*depth))
                .child(marker(
                    div()
                        .ml(px(6.))
                        .size(px(if *depth == 0 { 6. } else { 5. }))
                        .rounded_full()
                        .when(*depth % 2 == 0, |el| el.bg(theme.text_muted))
                        .when(*depth % 2 == 1, |el| {
                            el.border_1().border_color(theme.text_muted)
                        })
                        .into_any_element(),
                ))
                .child(text_el)
                .into_any_element(),
            Block::Numbered { depth, .. } => div()
                .w_full()
                .flex()
                .pl(indent(*depth))
                .child(marker(
                    div()
                        .text_size(px(14.))
                        .text_color(theme.text_muted)
                        .font_weight(FontWeight::MEDIUM)
                        .child(format!("{}.", number.unwrap_or(1)))
                        .into_any_element(),
                ))
                .child(text_el)
                .into_any_element(),
            Block::Todo {
                depth,
                checked,
                due,
                thread,
                ..
            } => {
                let checked = *checked;
                let id = ix;
                div()
                    .w_full()
                    .flex()
                    .pl(indent(*depth))
                    .child(marker(
                        div()
                            .id("check")
                            .debug_selector(move || format!("canvas-todo-check-{id}"))
                            .size(px(17.))
                            .rounded(px(5.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .when(checked, |el| el.bg(theme.accent))
                            .when(!checked, |el| {
                                el.border_1()
                                    .border_color(theme.border_strong)
                                    .bg(theme.control_fill)
                                    .hover(|el| el.border_color(theme.accent))
                            })
                            .when(checked, |el| {
                                el.child(
                                    Icon::new(IconName::Check)
                                        .size(px(12.))
                                        .color(theme.text_on_accent),
                                )
                            })
                            .tooltip(tooltip::text(
                                if checked {
                                    "Mark not done"
                                } else {
                                    "Mark done"
                                },
                                Some("X"),
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_todo(id, cx);
                            }))
                            .into_any_element(),
                    ))
                    // The text takes the row; its due date and source
                    // mail go on a compact line under it.
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .w_full()
                                    .when(checked, |el| {
                                        el.text_color(theme.text_faint).line_through()
                                    })
                                    .child(text_el),
                            )
                            .when(due.is_some() || thread.is_some(), |el| {
                                el.child(self.todo_meta(*due, thread.clone(), checked, theme, cx))
                            }),
                    )
                    .into_any_element()
            }
            Block::Quote { cite, .. } => {
                div()
                    .w_full()
                    .flex()
                    .gap(space::S3)
                    .child(
                        div()
                            .flex_none()
                            .w(px(3.))
                            .rounded_full()
                            .bg(theme.accent.opacity(0.55)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .py(px(2.))
                            .italic()
                            .text_color(theme.text_muted)
                            .child(text_el)
                            .when_some(cite.clone(), |el, cite| {
                                el.child(div().mt(space::S1).not_italic().flex().child(
                                    self.thread_chip("quote-cite", cite, px(320.), theme, cx),
                                ))
                            }),
                    )
                    .into_any_element()
            }
            Block::Callout {
                tone, icon, title, ..
            } => {
                let color = tone_color(*tone, theme);
                let icon = canvas_icon(icon.unwrap_or_else(|| tone_icon(*tone)));
                div()
                    .w_full()
                    .px(space::S4)
                    .py(space::S3)
                    .rounded(radius::PANEL)
                    .bg(color.opacity(if theme.dark { 0.13 } else { 0.08 }))
                    .border_1()
                    .border_color(color.opacity(0.28))
                    .flex()
                    .gap(space::S3)
                    .child(
                        div()
                            .flex_none()
                            .mt(px(1.))
                            .size(px(26.))
                            .rounded(radius::CONTROL)
                            .bg(color.opacity(0.18))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(icon).size(px(14.)).color(color)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .when(!title.is_empty(), |el| {
                                el.child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(self.spans("callout-title", title, cx)),
                                )
                            })
                            .child(div().text_color(theme.text).child(text_el)),
                    )
                    .into_any_element()
            }
            _ => div().w_full().child(text_el).into_any_element(),
        }
    }

    /// The line under a to-do: its due date and the mail it came from.
    fn todo_meta(
        &self,
        due: Option<Timestamp>,
        thread: Option<MailRef>,
        checked: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .mt(px(1.))
            .mb(px(2.))
            .flex()
            .items_center()
            .gap(space::S1_5)
            .min_w_0()
            .when(checked, |el| el.opacity(0.6))
            .when_some(due, |el, due| {
                let overdue = due < Timestamp::now() && !checked;
                el.child(
                    div()
                        .flex_none()
                        .px(space::S1_5)
                        .h(px(18.))
                        .rounded(radius::SM)
                        .flex()
                        .items_center()
                        .gap(px(3.))
                        .text_size(text::XS)
                        .bg(if overdue {
                            theme.danger.opacity(0.12)
                        } else {
                            theme.surface_hover
                        })
                        .text_color(if overdue {
                            theme.danger
                        } else {
                            theme.text_muted
                        })
                        .child(Icon::new(IconName::Clock).size(px(10.)).color(if overdue {
                            theme.danger
                        } else {
                            theme.text_faint
                        }))
                        .child(crate::format::list_date(due, Timestamp::now())),
                )
            })
            .when_some(thread, |el, thread| {
                el.child(self.thread_chip("todo-thread", thread, px(360.), theme, cx))
            })
            .into_any_element()
    }

    /// A small link chip to a conversation: the subject, cut to `max`
    /// with the whole of it in the tooltip.
    fn thread_chip(
        &self,
        id: &'static str,
        thread: MailRef,
        max: Pixels,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let subject = self
            .accounts_key(&thread, cx)
            .and_then(|key| self.live.get(&key))
            .map(|s| s.subject.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Conversation".to_owned());
        div()
            .id(id)
            .flex_shrink(1.)
            .min_w_0()
            .max_w(max)
            .h(px(18.))
            .px(space::S1_5)
            .rounded(radius::SM)
            .flex()
            .items_center()
            .gap(px(4.))
            .bg(theme.accent_subtle)
            .text_size(text::XS)
            .text_color(theme.accent_text)
            .cursor_pointer()
            .hover(|el| el.bg(theme.accent_subtle.opacity(1.)))
            .tooltip(tooltip::text(subject.clone(), None))
            .child(
                Icon::new(IconName::Mail)
                    .size(px(10.))
                    .color(theme.accent_text),
            )
            .child(div().min_w_0().truncate().child(subject))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.open_ref(&thread, cx);
            }))
            .into_any_element()
    }

    /// One block, not being edited.
    fn render_block(
        &mut self,
        ix: usize,
        node: &BlockNode,
        number: Option<usize>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let block = &node.block;
        match block {
            Block::Heading { text: spans, .. }
            | Block::Paragraph { text: spans }
            | Block::Bullet { text: spans, .. }
            | Block::Numbered { text: spans, .. }
            | Block::Todo { text: spans, .. }
            | Block::Quote { text: spans, .. }
            | Block::Callout { text: spans, .. } => {
                let (size, line, weight) = text_scale(block);
                let empty = spans.iter().all(|s| s.text.is_empty());
                let text_el = div()
                    .w_full()
                    .min_w_0()
                    .text_size(size)
                    .line_height(line)
                    .font_weight(weight)
                    .text_color(theme.text)
                    .when(empty, |el| {
                        el.text_color(theme.text_faint).child(match block {
                            Block::Heading { .. } => "Heading",
                            Block::Paragraph { .. } if ix == self.cursor => "Type / for blocks",
                            _ => " ",
                        })
                    })
                    .when(!empty, |el| el.child(self.spans(("text", ix), spans, cx)))
                    .into_any_element();
                self.decorate(ix, block, number, text_el, theme, cx)
            }
            Block::Code {
                language,
                text: code,
            } => {
                let copy = code.clone();
                glass::well(cx)
                    .w_full()
                    .relative()
                    .px(space::S3)
                    .py(px(10.))
                    .font_family(theme.font_mono.clone())
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .text_color(theme.text)
                    .child(
                        div()
                            .w_full()
                            .whitespace_normal()
                            .child(if code.is_empty() {
                                " ".to_owned()
                            } else {
                                code.clone()
                            }),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(space::S1_5)
                            .right(space::S1_5)
                            .flex()
                            .items_center()
                            .gap(space::S1)
                            .when_some(language.clone(), |el, lang| {
                                el.child(
                                    div()
                                        .px(space::S1_5)
                                        .rounded(radius::SM)
                                        .bg(theme.surface_active)
                                        .text_size(text::XS)
                                        .text_color(theme.text_faint)
                                        .child(lang),
                                )
                            })
                            .child(
                                IconButton::new("copy-code", IconName::Copy)
                                    .small()
                                    .tooltip("Copy code", None)
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            copy.clone(),
                                        ));
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            Block::Divider => div()
                .w_full()
                .h(px(24.))
                .flex()
                .items_center()
                .child(div().flex_1().h(px(1.)).bg(linear_gradient(
                    90.,
                    linear_color_stop(theme.border.opacity(0.), 0.),
                    linear_color_stop(theme.border, 1.),
                )))
                .child(div().flex_1().h(px(1.)).bg(linear_gradient(
                    90.,
                    linear_color_stop(theme.border, 0.),
                    linear_color_stop(theme.border.opacity(0.), 1.),
                )))
                .into_any_element(),
            Block::ThreadEmbed { .. } => self.render_embed(ix, node, theme, cx),
            Block::SenderStack { title, senders } => {
                self.render_senders(title.as_deref(), senders, theme, cx)
            }
            Block::Timeline { title, items } => {
                self.render_timeline(title.as_deref(), items, theme, cx)
            }
            Block::Stats { items } => self.render_stats(items, theme),
            Block::Chart {
                kind,
                title,
                x_labels,
                series,
            } => {
                // A calm, paired palette: the accent and its own light tint
                // for the first two series (the usual "received / answered"
                // pair), then two distinct hues.
                let palette = [
                    theme.accent,
                    theme.accent.opacity(0.42),
                    theme.warning,
                    theme.success,
                ];
                let colored: Vec<(Vec<f32>, Hsla)> = series
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (s.points.clone(), palette[i % palette.len()]))
                    .collect();
                let legend = series.iter().enumerate().map(|(i, s)| {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .size(px(8.))
                                .rounded(px(2.))
                                .bg(palette[i % palette.len()]),
                        )
                        .child(s.label.clone())
                });
                glass::card(cx)
                    .w_full()
                    .px(space::S4)
                    .py(space::S3)
                    .flex()
                    .flex_col()
                    .gap(space::S3)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S3)
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(text::BODY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(title.clone().unwrap_or_default()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(space::S3)
                                    .text_size(text::XS)
                                    .text_color(theme.text_muted)
                                    .children(legend),
                            ),
                    )
                    .child(charts::chart(
                        *kind == ChartKind::Line,
                        colored,
                        theme.border_subtle,
                        px(132.),
                    ))
                    .child(
                        div()
                            .flex()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .children(x_labels.iter().map(|l| {
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_center()
                                    .child(l.clone())
                            })),
                    )
                    .into_any_element()
            }
            Block::ActionLog { entries, .. } => self.render_action_log(ix, entries, theme, cx),
            Block::AgentStatus { run, state, detail } => {
                let detail = self
                    .progress
                    .get(run)
                    .cloned()
                    .unwrap_or_else(|| detail.clone());
                self.render_status(ix, state, &detail, theme, cx)
            }
            // The same footprint as the field it was typed into (the
            // editing look below), so submitting does not move anything:
            // a quiet accent card, the question on the left in the reading
            // column, the answer streaming in underneath.
            Block::Ask { prompt, run } => div()
                .w_full()
                .px(space::S3)
                .py(space::S2)
                .rounded(radius::PANEL)
                .bg(theme
                    .accent_subtle
                    .opacity(if theme.dark { 0.55 } else { 0.6 }))
                .border_1()
                .border_color(theme.accent.opacity(0.18))
                .flex()
                .items_start()
                .gap(space::S2)
                .child(
                    div()
                        .flex_none()
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .child(Icon::new(IconName::User).size(px(14.)).color(theme.accent)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(15.))
                        .line_height(px(24.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(if prompt.is_empty() {
                            "…".to_owned()
                        } else {
                            prompt.clone()
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .text_size(text::XS)
                        .text_color(theme.text_faint)
                        .child(if run.is_some() {
                            "You asked"
                        } else {
                            "Your question"
                        }),
                )
                .into_any_element(),
        }
    }

    // ---- conversation cards ----

    fn render_embed(
        &mut self,
        ix: usize,
        node: &BlockNode,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Block::ThreadEmbed {
            thread,
            snapshot,
            note,
            actions,
        } = &node.block
        else {
            return div().into_any_element();
        };
        let key = self.accounts_key(thread, cx);
        let live = key.as_ref().and_then(|k| self.live.get(k)).cloned();
        let unread = live.as_ref().map_or(snapshot.unread, |s| s.unread);
        let starred = live.as_ref().is_some_and(|s| s.starred);
        let labels = live.as_ref().map(|s| &s.label_ids);
        let has = |label: &str| labels.is_some_and(|l| l.iter().any(|id| id.as_str() == label));
        let trashed = has(system_labels::TRASH);
        let archived =
            live.is_some() && !trashed && !has(system_labels::INBOX) && !has(system_labels::SPAM);
        let spam = has(system_labels::SPAM);
        let done = trashed || archived || spam;
        let subject = live
            .as_ref()
            .map(|s| s.subject.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| snapshot.subject.clone());
        let snippet = model::card_snippet(
            &live
                .as_ref()
                .map(|s| s.snippet.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| snapshot.snippet.clone()),
        );
        let when = live.as_ref().map(|s| s.last_date).or(snapshot.last_date);
        let people = if snapshot.people.is_empty() {
            live.as_ref()
                .map(|s| {
                    s.participants
                        .iter()
                        .rev()
                        .map(|a| a.display().to_owned())
                        .collect()
                })
                .unwrap_or_default()
        } else {
            snapshot.people.clone()
        };
        let lead = people
            .first()
            .cloned()
            .unwrap_or_else(|| thread.account.clone());
        // The address behind the lead name, for the sender's picture: the
        // newest participant of the live thread (the snapshot only has
        // names).
        let lead_email = live
            .as_ref()
            .and_then(|s| s.participants.last())
            .map(|a| a.email.clone());
        let selected = ix == self.cursor;
        let state_chip = |label: &'static str, color: Hsla| {
            div()
                .px(space::S1_5)
                .h(px(18.))
                .rounded(radius::SM)
                .flex()
                .items_center()
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .bg(color.opacity(0.13))
                .text_color(color)
                .child(label)
        };
        let chips = div()
            .flex()
            .items_center()
            .gap(space::S1)
            .when(unread && !done, |el| {
                el.child(state_chip("Unread", theme.accent))
            })
            .when(starred, |el| {
                el.child(
                    Icon::new(IconName::StarFilled)
                        .size(px(12.))
                        .color(theme.star),
                )
            })
            .when(archived, |el| el.child(state_chip("Done", theme.success)))
            .when(trashed, |el| el.child(state_chip("In Trash", theme.danger)))
            .when(spam, |el| el.child(state_chip("Spam", theme.danger)));
        let buttons = actions.iter().copied().enumerate().map(|(i, action)| {
            let (label, icon, keys): (&str, IconName, &str) = match action {
                EmbedAction::Open => ("Open", IconName::MailOpen, "↵"),
                EmbedAction::Reply => ("Reply", IconName::Reply, "R"),
                EmbedAction::Archive => ("Archive", IconName::Archive, "E"),
                EmbedAction::Trash => ("Trash", IconName::Trash, "#"),
                EmbedAction::Snooze => ("Snooze", IconName::Clock, "H"),
                EmbedAction::Star => (if starred { "Unstar" } else { "Star" }, IconName::Star, "S"),
                EmbedAction::MarkRead => (
                    if unread { "Mark read" } else { "Mark unread" },
                    IconName::MailOpen,
                    "⇧I",
                ),
                EmbedAction::Label => ("Label", IconName::Tag, "L"),
            };
            let primary = i == 0 && matches!(action, EmbedAction::Reply);
            let mut button = Button::new(("embed-action", i), label)
                .small()
                .icon(icon)
                .key(if selected { keys } else { "" });
            if !primary {
                button = button.ghost();
            }
            let this = cx.entity().downgrade();
            let key = key.clone();
            let thread = thread.clone();
            button
                .disabled(key.is_none() || (done && matches!(action, EmbedAction::Archive)))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let Some(key) = key.clone() else { return };
                    let thread = thread.clone();
                    this.update(cx, |this, cx| {
                        this.cursor = ix;
                        match action {
                            EmbedAction::Open => this.open_ref(&thread, cx),
                            EmbedAction::Reply => this.thread_command(Box::new(km::Reply), cx),
                            EmbedAction::Archive => this.dispatch_on(key, ThreadOp::Archive, cx),
                            EmbedAction::Trash => this.dispatch_on(key, ThreadOp::Trash, cx),
                            EmbedAction::Snooze => this.thread_command(Box::new(km::Snooze), cx),
                            EmbedAction::Star => this.dispatch_on(key, ThreadOp::ToggleStar, cx),
                            EmbedAction::MarkRead => {
                                this.dispatch_on(key, ThreadOp::Read(unread), cx)
                            }
                            EmbedAction::Label => this.thread_command(Box::new(km::ApplyLabel), cx),
                        }
                        cx.notify();
                    })
                    .ok();
                })
        });
        let buttons: Vec<_> = buttons.collect();
        let open_thread = thread.clone();
        glass::card(cx)
            .w_full()
            .px(space::S4)
            .pt(space::S3)
            .pb(space::S3)
            .flex()
            .flex_col()
            .gap(space::S2)
            .when(selected && self.editing.is_none(), |el| {
                el.border_color(theme.accent.opacity(0.55))
            })
            .when(done, |el| el.opacity(0.62))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(space::S3)
                    .child(
                        Avatar::new(lead.clone())
                            .when_some(lead_email, |a, email| a.email(email))
                            .size(px(34.))
                            .slot(AvatarSlot::ReaderHeader)
                            .edge(theme.border),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(space::S2)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(text::BASE)
                                            .font_weight(if unread {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(theme.text_muted)
                                            .child(people_line(&people)),
                                    )
                                    .child(chips)
                                    .when_some(when, |el, when| {
                                        el.child(
                                            div()
                                                .flex_none()
                                                .text_size(text::SM)
                                                .text_color(theme.text_faint)
                                                .child(crate::format::list_date(
                                                    when,
                                                    Timestamp::now(),
                                                )),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .id("subject")
                                    .text_size(px(15.))
                                    .line_height(px(21.))
                                    .font_weight(if unread {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::SEMIBOLD
                                    })
                                    .text_color(theme.text)
                                    .cursor_pointer()
                                    .hover(|el| el.text_color(theme.accent_text))
                                    .when(done, |el| el.line_through())
                                    .child(if subject.is_empty() {
                                        "(no subject)".to_owned()
                                    } else {
                                        subject
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cursor = ix;
                                        this.open_ref(&open_thread, cx);
                                    })),
                            )
                            .when(!snippet.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(text::BASE)
                                        .line_height(px(19.))
                                        .text_color(theme.text_muted)
                                        .line_clamp(2)
                                        .text_ellipsis()
                                        .child(snippet),
                                )
                            }),
                    ),
            )
            .when(!note.is_empty(), |el| {
                el.child(
                    div()
                        .ml(px(46.))
                        .px(px(10.))
                        .py(space::S1_5)
                        .rounded(radius::CONTROL)
                        .bg(theme.accent_subtle)
                        .flex()
                        .items_start()
                        .gap(space::S2)
                        .child(
                            div().pt(px(3.)).child(
                                Icon::new(IconName::Sparkles)
                                    .size(px(12.))
                                    .color(theme.accent_text),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(text::BASE)
                                .line_height(px(19.))
                                .text_color(theme.text)
                                .child(self.spans("note", note, cx)),
                        ),
                )
            })
            .when(!actions.is_empty(), |el| {
                el.child(
                    div()
                        .ml(px(46.))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(space::S1)
                        .children(buttons),
                )
            })
            .into_any_element()
    }

    fn render_senders(
        &mut self,
        title: Option<&str>,
        senders: &[SenderEntry],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Up to four overlapping discs, the last a "+N" for the rest. Each
        // is round (logos inset on their plate, nothing cut off) and ringed
        // in the card's own colour, so neighbours stay apart.
        let (shown, more) = model::avatar_stack(senders.len());
        let ring = theme.surface_raised;
        let disc = px(STACK_DISC);
        let stack = div()
            .flex_none()
            .flex()
            .items_center()
            .children(senders.iter().take(shown).enumerate().map(|(i, s)| {
                div().when(i > 0, |el| el.ml(px(-STACK_OVERLAP))).child(
                    Avatar::new(
                        s.name
                            .clone()
                            .unwrap_or_else(|| model::name_from_email(&s.email)),
                    )
                    .email(s.email.clone())
                    .size(disc)
                    .slot(AvatarSlot::ReaderHeader)
                    .outline(ring)
                    .round()
                    .edge(theme.border),
                )
            }))
            .when_some(more, |el, more| {
                let ring_width = crate::ui::components::avatar::outline_width(disc);
                el.child(
                    div()
                        .ml(px(-STACK_OVERLAP))
                        .size(disc)
                        .rounded_full()
                        .bg(ring)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .size(disc - ring_width * 2.)
                                .rounded_full()
                                .bg(crate::theme::composite(theme.surface_active, ring))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(text::XS)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .child(format!("+{more}")),
                        ),
                )
            });
        let total: u32 = senders.iter().map(|s| s.count).sum();
        let rows = senders.iter().enumerate().map(|(i, s)| {
            let name = s
                .name
                .clone()
                .unwrap_or_else(|| model::name_from_email(&s.email));
            let email = s.email.clone();
            let first = s.threads.first().cloned();
            div()
                .id(("sender", i))
                .flex()
                .items_start()
                .gap(space::S3)
                .px(space::S2)
                .py(space::S2)
                .rounded(radius::CONTROL)
                .hover(|el| el.bg(theme.surface_hover))
                .cursor_pointer()
                .child(
                    Avatar::new(name.clone())
                        .email(email.clone())
                        .size(px(26.))
                        .slot(AvatarSlot::CanvasStack)
                        .edge(theme.border),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(space::S2)
                                .child(
                                    div()
                                        .id("name")
                                        .text_size(text::BODY)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .hover(|el| el.text_color(theme.accent_text))
                                        .child(name)
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.stop_propagation();
                                            cx.emit(super::CanvasViewEvent::OpenContact(
                                                email.clone(),
                                            ));
                                        })),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(text::SM)
                                        .text_color(theme.text_faint)
                                        .child(s.email.clone()),
                                ),
                        )
                        .when(!s.summary.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_size(text::BASE)
                                    .line_height(px(19.))
                                    .text_color(theme.text_muted)
                                    .child(self.spans(("sender-summary", i), &s.summary, cx)),
                            )
                        }),
                )
                .when_some(model::count_badge(s.count), |el, count| {
                    el.child(
                        div()
                            .id("count")
                            .flex_none()
                            .min_w(px(22.))
                            .h(px(20.))
                            .px(space::S1_5)
                            .rounded_full()
                            .bg(theme.surface_active)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(text::XS)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted)
                            .tooltip(tooltip::text(format!("{count} messages"), None))
                            .child(count),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(thread) = &first {
                        cx.stop_propagation();
                        this.open_ref(thread, cx);
                    }
                }))
        });
        let rows: Vec<_> = rows.collect();
        glass::card(cx)
            .w_full()
            .px(space::S2)
            .pt(space::S3)
            .pb(space::S2)
            .flex()
            .flex_col()
            .child(
                div()
                    .px(space::S2)
                    .pb(space::S3)
                    .flex()
                    .items_center()
                    .gap(space::S3)
                    .child(stack)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(text::BODY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(title.unwrap_or("People").to_owned()),
                            )
                            .child(
                                div()
                                    .text_size(text::SM)
                                    .text_color(theme.text_faint)
                                    .child(format!(
                                        "{} {} · {} {}",
                                        senders.len(),
                                        if senders.len() == 1 {
                                            "person"
                                        } else {
                                            "people"
                                        },
                                        total,
                                        if total == 1 { "message" } else { "messages" }
                                    )),
                            ),
                    ),
            )
            .child(glass::hairline(cx))
            .child(div().py(space::S1).flex().flex_col().children(rows))
            .into_any_element()
    }

    fn render_timeline(
        &mut self,
        title: Option<&str>,
        items: &[TimelineItem],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let count = items.len();
        let labels: Vec<String> = items
            .iter()
            .map(|item| match item.label.trim() {
                "" => item.at.map(clock).unwrap_or_default(),
                label => label.to_owned(),
            })
            .collect();
        // One column for the whole card, as wide as its labels need (a
        // clock time, or a phrase in two lines), so the rail lines up.
        let label_width = px(model::timeline_label_width(
            labels.iter().map(String::as_str),
        ));
        // Every part of a row centres on the title's first line.
        let line = px(TIMELINE_LINE);
        let pad = px(TIMELINE_PAD);
        let middle = pad + line / 2.;
        let rows = items
            .iter()
            .zip(labels)
            .enumerate()
            .map(|(i, (item, label))| {
                let color = match item.kind {
                    TimelineKind::Meeting => theme.accent,
                    TimelineKind::Deadline => theme.danger,
                    TimelineKind::Event => theme.success,
                    TimelineKind::Mail => theme.text_muted,
                };
                let thread = item.thread.clone();
                let has_thread = thread.is_some();
                div()
                    .id(("timeline", i))
                    .flex()
                    .gap(space::S3)
                    .rounded(radius::CONTROL)
                    .when(has_thread, |el| {
                        el.cursor_pointer().hover(|el| el.bg(theme.surface_hover))
                    })
                    // The label: right-aligned, at most two lines, then cut;
                    // the row grows with it, so labels never run together.
                    .child(
                        div()
                            .flex_none()
                            .w(label_width)
                            .py(pad)
                            .text_right()
                            .text_size(text::SM)
                            .line_height(line)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .line_clamp(model::TIMELINE_LABEL_LINES)
                            .text_ellipsis()
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(14.))
                            .relative()
                            .flex()
                            .justify_center()
                            .child(
                                // The rail runs from dot to dot.
                                div()
                                    .absolute()
                                    .top(if i == 0 { middle } else { px(0.) })
                                    .bottom(px(0.))
                                    .when(i + 1 == count, |el| el.h(middle).bottom_auto())
                                    .when(count == 1, |el| el.h(px(0.)))
                                    .w(px(2.))
                                    .bg(theme.border_subtle),
                            )
                            .child(
                                div()
                                    .mt(middle - px(5.))
                                    .size(px(10.))
                                    .rounded_full()
                                    .bg(color)
                                    .border_2()
                                    .border_color(theme.surface_raised),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .py(pad)
                            .pr(space::S2)
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_start()
                                    .gap(space::S1_5)
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_size(text::BODY)
                                            .line_height(line)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child(self.spans(("tl-title", i), &item.title, cx)),
                                    )
                                    .when(has_thread, |el| {
                                        el.child(
                                            div().flex_none().h(line).flex().items_center().child(
                                                Icon::new(IconName::Mail)
                                                    .size(px(12.))
                                                    .color(theme.text_faint),
                                            ),
                                        )
                                    }),
                            )
                            .when(!item.detail.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(text::BASE)
                                        .line_height(px(19.))
                                        .text_color(theme.text_muted)
                                        .child(self.spans(("tl-detail", i), &item.detail, cx)),
                                )
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(thread) = &thread {
                            cx.stop_propagation();
                            this.open_ref(thread, cx);
                        }
                    }))
            });
        let rows: Vec<_> = rows.collect();
        glass::card(cx)
            .w_full()
            .px(space::S2)
            .pt(space::S3)
            .pb(space::S2)
            .flex()
            .flex_col()
            .when_some(title, |el, title| {
                el.child(card_title(IconName::Clock, None, title, theme))
            })
            .children(rows)
            .into_any_element()
    }

    fn render_stats(&self, items: &[StatItem], theme: &Theme) -> AnyElement {
        div()
            .w_full()
            .flex()
            .flex_wrap()
            .gap(space::S2)
            .children(items.iter().map(|item| {
                let color = tone_color(item.tone, theme);
                div()
                    .flex_1()
                    .min_w(px(150.))
                    .px(space::S3)
                    .pt(px(10.))
                    .pb(space::S2)
                    .rounded(radius::PANEL)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.surface_raised)
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_faint)
                            .child(item.label.to_uppercase()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .gap(space::S2)
                            .child(
                                div()
                                    .text_size(px(26.))
                                    .line_height(px(32.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme.text)
                                    .child(item.value.clone()),
                            )
                            .when_some(item.delta, |el, delta| {
                                let up = delta >= 0.;
                                el.child(
                                    div()
                                        .mb(px(6.))
                                        .px(px(5.))
                                        .rounded(radius::SM)
                                        .bg(color.opacity(0.13))
                                        .text_size(text::XS)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(color)
                                        .child(format!(
                                            "{} {}",
                                            if up { "▲" } else { "▼" },
                                            if delta.fract() == 0. {
                                                format!("{}", delta.abs() as i64)
                                            } else {
                                                format!("{:.1}", delta.abs())
                                            }
                                        )),
                                )
                            }),
                    )
                    .when(item.trend.len() >= 2, |el| {
                        el.child(charts::sparkline(
                            item.trend.clone(),
                            color,
                            px(120.),
                            px(26.),
                        ))
                    })
            }))
            .into_any_element()
    }

    fn render_action_log(
        &mut self,
        ix: usize,
        entries: &[ActionEntry],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focused = ix == self.cursor && self.editing.is_none();
        let undoable = entries
            .iter()
            .filter(|e| e.undoable && !self.is_undone(e) && !e.failed)
            .count();
        let rows = entries.iter().enumerate().map(|(i, entry)| {
            let undone = self.is_undone(entry);
            let selected = focused && i == self.sub_cursor;
            let record = self.actions.get(&entry.id).map(|a| &a.record);
            let icon = action_icon(entry.kind, record);
            let id = entry.id;
            let thread = entry.threads.first().cloned();
            let command = matches!(entry.kind, ActionKindTag::Shell | ActionKindTag::File);
            let expanded = command && self.action_details_shown(id);
            let details = expanded
                .then(|| record.and_then(|r| action_details(r, theme)))
                .flatten();
            let row =
                div()
                    .id(("action", i))
                    .flex()
                    .items_center()
                    .gap(space::S3)
                    .px(space::S2)
                    .h(px(34.))
                    .rounded(radius::CONTROL)
                    .when(selected, |el| el.bg(theme.selection))
                    .when(!selected, |el| el.hover(|el| el.bg(theme.surface_hover)))
                    .child(
                        div()
                            .flex_none()
                            .size(px(22.))
                            .rounded(radius::SM)
                            .bg(if entry.failed {
                                theme.danger.opacity(0.14)
                            } else {
                                theme.surface_active
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(icon).size(px(12.)).color(if entry.failed {
                                theme.danger
                            } else {
                                theme.text_muted
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(text::BODY)
                            .text_color(if undone { theme.text_faint } else { theme.text })
                            .when(undone, |el| el.line_through())
                            .child(entry.summary.clone()),
                    )
                    .when(command, |el| {
                        el.child(
                            div()
                                .id("details")
                                .flex_none()
                                .h(px(22.))
                                .px(px(6.))
                                .rounded(radius::SM)
                                .flex()
                                .items_center()
                                .gap(px(3.))
                                .cursor_pointer()
                                .text_size(text::SM)
                                .text_color(theme.text_faint)
                                .hover(|el| el.bg(theme.surface_active))
                                .tooltip(tooltip::text(
                                    if expanded {
                                        "Hide the output"
                                    } else {
                                        "Show the command and its output"
                                    },
                                    Some("↵"),
                                ))
                                .child(
                                    Icon::new(if expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .size(px(11.))
                                    .color(theme.text_faint),
                                )
                                .child("Output")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.commit_edit(cx);
                                    this.cursor = ix;
                                    this.sub_cursor = i;
                                    this.selection = None;
                                    this.focus_nav(window, cx);
                                    this.toggle_action_details(id, window, cx);
                                })),
                        )
                    })
                    .when_some(thread, |el, thread| {
                        el.child(
                            div()
                                .id("open")
                                .flex_none()
                                .size(px(22.))
                                .rounded(radius::SM)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|el| el.bg(theme.surface_active))
                                .tooltip(tooltip::text("Open the conversation", None))
                                .child(
                                    Icon::new(IconName::Mail)
                                        .size(px(12.))
                                        .color(theme.text_faint),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.open_ref(&thread, cx);
                                })),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .w(px(40.))
                            .text_right()
                            .text_size(text::SM)
                            .text_color(theme.text_faint)
                            .child(clock(entry.at)),
                    )
                    .child(div().flex_none().w(px(78.)).flex().justify_end().child(
                        if entry.failed {
                            div()
                                .text_size(text::SM)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.danger)
                                .child("Failed")
                                .into_any_element()
                        } else if undone {
                            div()
                                .flex()
                                .items_center()
                                .gap(px(3.))
                                .text_size(text::SM)
                                .text_color(theme.text_faint)
                                .child(
                                    Icon::new(IconName::Undo)
                                        .size(px(11.))
                                        .color(theme.text_faint),
                                )
                                .child("Undone")
                                .into_any_element()
                        } else if entry.undoable {
                            Button::new("undo", "Undo")
                                .small()
                                .ghost()
                                .key(if selected { "z" } else { "" })
                                .on_click({
                                    let this = cx.entity().downgrade();
                                    move |_, _, cx| {
                                        cx.stop_propagation();
                                        this.update(cx, |this, cx| {
                                            this.cursor = ix;
                                            this.sub_cursor = i;
                                            this.undo_action(id, cx);
                                        })
                                        .ok();
                                    }
                                })
                                .into_any_element()
                        } else {
                            div().into_any_element()
                        },
                    ))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.commit_edit(cx);
                        this.cursor = ix;
                        this.sub_cursor = i;
                        this.selection = None;
                        this.focus_nav(window, cx);
                        cx.notify();
                    }));
            div().flex().flex_col().child(row).children(details)
        });
        let rows: Vec<_> = rows.collect();
        glass::card(cx)
            .w_full()
            .px(space::S2)
            .pt(space::S3)
            .pb(space::S2)
            .flex()
            .flex_col()
            .gap(px(1.))
            .when(focused, |el| el.border_color(theme.accent.opacity(0.4)))
            .child(
                card_title(IconName::Check, Some(theme.success), "Actions taken", theme).child(
                    div()
                        .flex()
                        .items_center()
                        .gap(space::S1)
                        .text_size(text::SM)
                        .text_color(theme.text_faint)
                        .child(if undoable == 0 {
                            "Nothing left to undo".to_owned()
                        } else {
                            "Undo the selected one".to_owned()
                        })
                        .when(undoable > 0, |el| el.child(KeyHint::keys("z"))),
                ),
            )
            .children(rows)
            .into_any_element()
    }

    fn render_status(
        &mut self,
        ix: usize,
        state: &AgentState,
        detail: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let running = matches!(
            state,
            AgentState::Queued | AgentState::Thinking | AgentState::Working { .. }
        );
        let (label, color): (String, Hsla) = match state {
            AgentState::Queued => ("Waiting to start".to_owned(), theme.text_muted),
            AgentState::Thinking => ("Reading your mail".to_owned(), theme.accent),
            AgentState::Working { step } => (
                if step.is_empty() {
                    "Working".to_owned()
                } else {
                    step.clone()
                },
                theme.accent,
            ),
            AgentState::Done => ("Done".to_owned(), theme.success),
            AgentState::Cancelled => ("Stopped".to_owned(), theme.text_muted),
            AgentState::Failed { message } => {
                (format!("Could not finish: {message}"), theme.danger)
            }
        };
        if matches!(state, AgentState::Done | AgentState::Cancelled) {
            return div()
                .w_full()
                .flex()
                .items_center()
                .gap(space::S2)
                .text_size(text::SM)
                .text_color(theme.text_faint)
                .child(
                    Icon::new(if matches!(state, AgentState::Done) {
                        IconName::Sparkles
                    } else {
                        IconName::Close
                    })
                    .size(px(12.))
                    .color(theme.text_faint),
                )
                .child(if matches!(state, AgentState::Done) {
                    if detail.is_empty() {
                        "Written by Canvas".to_owned()
                    } else {
                        detail.to_owned()
                    }
                } else {
                    "Stopped by you".to_owned()
                })
                .child(
                    div()
                        .flex_1()
                        .h(px(1.))
                        .ml(space::S2)
                        .bg(theme.border_subtle),
                )
                .into_any_element();
        }
        let dot = div().size(px(8.)).rounded_full().bg(color);
        let dot = if running && !theme.reduce_motion {
            dot.with_animation(
                ("status-pulse", ix),
                Animation::new(Duration::from_millis(1100))
                    .repeat()
                    .with_easing(pulsating_between(0.3, 1.0)),
                |el, t| el.opacity(t),
            )
            .into_any_element()
        } else {
            dot.into_any_element()
        };
        let sweep = div()
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .h(px(2.))
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .top_0()
                    .h_full()
                    .w(relative(0.32))
                    .bg(linear_gradient(
                        90.,
                        linear_color_stop(theme.accent.opacity(0.), 0.),
                        linear_color_stop(theme.accent, 1.),
                    ))
                    .with_animation(
                        ("status-sweep", ix),
                        Animation::new(Duration::from_millis(1600)).repeat(),
                        |el, t| el.left(relative(t * 1.32 - 0.32)),
                    ),
            );
        let failed = matches!(state, AgentState::Failed { .. });
        div()
            .w_full()
            .relative()
            .overflow_hidden()
            .px(space::S3)
            .py(space::S2)
            .rounded(radius::PANEL)
            .border_1()
            .border_color(color.opacity(0.3))
            .bg(color.opacity(if theme.dark { 0.10 } else { 0.06 }))
            .flex()
            .items_center()
            .gap(space::S3)
            .child(dot)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(text::BODY)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if failed { theme.danger } else { theme.text })
                            .child(if running {
                                format!("{label}…")
                            } else {
                                label
                            }),
                    )
                    .when(!detail.is_empty(), |el| {
                        el.child(
                            div()
                                .truncate()
                                .text_size(text::SM)
                                .text_color(theme.text_muted)
                                .child(detail.to_owned()),
                        )
                    }),
            )
            .when(running, |el| {
                el.child(
                    Button::new("stop", "Stop")
                        .small()
                        .ghost()
                        .key("⌘.")
                        .on_click({
                            let this = cx.entity().downgrade();
                            move |_, _, cx| {
                                cx.stop_propagation();
                                this.update(cx, |this, cx| this.stop(cx)).ok();
                            }
                        }),
                )
            })
            .when(failed, |el| {
                el.child(
                    Button::new("retry", "Try again")
                        .small()
                        .icon(IconName::Refresh)
                        .on_click({
                            let this = cx.entity().downgrade();
                            move |_, _, cx| {
                                cx.stop_propagation();
                                this.update(cx, |this, cx| this.regenerate(cx)).ok();
                            }
                        }),
                )
            })
            .when(running && !theme.reduce_motion, |el| el.child(sweep))
            .into_any_element()
    }
}

/// The glyph of one "actions taken" entry: what the tool did (archive,
/// label, snooze …), else its kind.
fn action_icon(kind: ActionKindTag, record: Option<&ActionRecord>) -> IconName {
    match record {
        Some(ActionRecord::Mail(mail)) => match mail.tool.as_str() {
            "archive" => IconName::Archive,
            "trash" => IconName::Trash,
            "modify_labels" | "create_label" | "set_label_color" => IconName::Tag,
            "snooze" | "unsnooze" => IconName::Clock,
            "mark_read" => IconName::MailOpen,
            "mark_unread" => IconName::Mail,
            "star" => IconName::Star,
            "mute" => IconName::Bell,
            "create_draft" | "update_draft" => IconName::Compose,
            _ => IconName::Mail,
        },
        Some(ActionRecord::Shell { .. }) => IconName::Command,
        Some(ActionRecord::File { .. }) => IconName::File,
        None => match kind {
            ActionKindTag::Mail => IconName::Mail,
            ActionKindTag::Draft => IconName::Compose,
            ActionKindTag::Shell => IconName::Command,
            ActionKindTag::File => IconName::File,
        },
    }
}

/// Lines of command output shown under an entry (the stored output is
/// already capped at 16 KiB; this keeps the block a sensible height).
const DETAIL_LINES: usize = 24;

/// What a command ran and printed (or which file it wrote), as a sunken
/// monospace panel under its entry. The text is shown as plain text, never
/// interpreted.
fn action_details(record: &ActionRecord, theme: &Theme) -> Option<AnyElement> {
    let mono = theme.font_mono.clone();
    let panel = |children: Vec<AnyElement>| {
        div()
            .ml(px(42.))
            .mr(space::S2)
            .mb(space::S2)
            .px(space::S3)
            .py(space::S2)
            .rounded(radius::CONTROL)
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.surface_hover)
            .flex()
            .flex_col()
            .gap(px(2.))
            .font_family(mono.clone())
            .text_size(px(12.))
            .line_height(px(18.))
            .children(children)
            .into_any_element()
    };
    match record {
        ActionRecord::Shell {
            command,
            cwd,
            exit_code,
            output,
            output_truncated,
            duration_ms,
        } => {
            let lines: Vec<&str> = output.lines().collect();
            let hidden = lines.len().saturating_sub(DETAIL_LINES);
            let mut children = vec![
                div()
                    .flex()
                    .gap(px(6.))
                    .child(div().text_color(theme.accent_text).child("$"))
                    .child(div().text_color(theme.text).child(command.clone()))
                    .into_any_element(),
            ];
            children.extend(lines.iter().take(DETAIL_LINES).map(|line| {
                div()
                    .text_color(theme.text_muted)
                    .child(SharedString::from((*line).to_owned()))
                    .into_any_element()
            }));
            if hidden > 0 || *output_truncated {
                children.push(
                    div()
                        .text_color(theme.text_faint)
                        .child(if hidden > 0 {
                            format!("… {hidden} more lines in the audit trail")
                        } else {
                            "… cut at 16 KiB".to_owned()
                        })
                        .into_any_element(),
                );
            }
            let status = match exit_code {
                Some(0) => ("exit 0".to_owned(), theme.success),
                Some(code) => (format!("exit {code}"), theme.danger),
                None => ("stopped".to_owned(), theme.text_faint),
            };
            children.push(
                div()
                    .mt(px(4.))
                    .flex()
                    .gap(space::S2)
                    .font_family(theme.font_ui.clone())
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(div().text_color(status.1).child(status.0))
                    .child(format!("{:.1} s", *duration_ms as f32 / 1000.))
                    .child(format!("in {cwd}"))
                    .into_any_element(),
            );
            Some(panel(children))
        }
        ActionRecord::File { path, summary } => Some(panel(vec![
            div()
                .text_color(theme.text)
                .child(path.clone())
                .into_any_element(),
            div()
                .font_family(theme.font_ui.clone())
                .text_size(text::XS)
                .text_color(theme.text_faint)
                .child(summary.clone())
                .into_any_element(),
        ])),
        ActionRecord::Mail(_) => None,
    }
}
