//! The window's title bar, spread over the panes. Owner: shell.
//!
//! There is no unified title bar: the top row of each pane is the window's
//! title bar where it lies (like Mail and other three-pane apps).
//!
//! ```text
//! (o o o)  [+] [▯] | Inbox      351 | [Archive …]  [Designed] [▯✦]
//!  Canvas          | [Search mail /] |
//!  …               | rows            | conversation
//! ```
//!
//! * Every pane's top row is [`Theme::titlebar_height`] tall and built on
//!   [`header_row`]: its empty space drags the window and a double-click
//!   zooms it (macOS; Windows keeps its system caption above the panes).
//!   Controls in it sit in a [`controls`] group, so pressing one neither
//!   drags nor zooms.
//! * The show / hide sidebar button is pinned to the window, just right of
//!   the traffic lights (Mail, Notes): the shell draws it over the panes
//!   ([`sidebar_toggle`]), so it stays exactly where it is whether the
//!   sidebar is shown, hidden or sliding, and two clicks in one place hide
//!   and show it again. Nothing else in the top rows goes under it.
//! * The sidebar column's strip carries the traffic lights, the pinned
//!   button and Compose at its trailing end. Without that column (hidden
//!   sidebar, narrow window) the leftmost pane on screen leaves room for the
//!   traffic lights and the pinned button, and shows Compose after them:
//!   the shell says which pane that is each frame ([`set`]) and the pane
//!   draws [`leading_controls`] first.
//! * While the sidebar slides in or out the leading pane keeps that room,
//!   in a slot that narrows as the sidebar column widens
//!   ([`WindowChrome::sidebar`]), so the pane's title glides instead of
//!   jumping; its Compose fades out as the strip's fades in (one at a time
//!   is clickable: the one that stays), and the strip's stays unseen while
//!   it passes under the pinned button.

use crate::keymap as km;
use crate::theme::Theme;
use crate::ui::components::{IconButton, IconName};
use crate::ui::shell::Pane;
use gpui::{
    AnyElement, App, Div, Global, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Pixels, Stateful, StatefulInteractiveElement, Styled, WindowControlArea, div,
    prelude::FluentBuilder, px,
};
use std::cell::Cell;

/// Room the leading pane leaves for the traffic lights when no sidebar
/// column carries them (see `app::TRAFFIC_LIGHTS`).
pub const TRAFFIC_LIGHTS_WIDTH: f32 = 92.;

/// Where the pinned sidebar button starts without traffic lights (full
/// screen, Windows): the panes' usual inset.
const TOGGLE_INSET: f32 = 12.;

/// The least room between the pinned sidebar button and what follows it.
const TOGGLE_GAP: f32 = 4.;

/// Where the window controls go this frame (set by the shell as it draws).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowChrome {
    /// The pane whose top row starts the window: on screen without the
    /// sidebar column to its left, or beside it while it slides. `None`
    /// while the sidebar column shows at rest.
    pub leading: Option<Pane>,
    /// How much of the sidebar column is on screen, 0..=1 (between while
    /// it slides). The leading pane's controls take the rest of their room.
    pub sidebar: f32,
    /// The sidebar column is shown or on its way in.
    pub sidebar_target: bool,
    /// The leading pane leaves room for the traffic lights (macOS, not in
    /// full screen).
    pub lights: bool,
    /// The assistant panel is open (its buttons show as pressed).
    pub ai_open: bool,
}

impl Global for WindowChrome {}

/// The shell, as it draws: which pane leads the window.
pub fn set(chrome: WindowChrome, cx: &mut App) {
    if cx.try_global::<WindowChrome>() != Some(&chrome) {
        cx.set_global(chrome);
    }
}

/// What the shell said last (nothing leads before its first frame).
pub fn get(cx: &App) -> WindowChrome {
    cx.try_global::<WindowChrome>().copied().unwrap_or_default()
}

/// The sidebar column is on screen, or on its way in (its strip holds the
/// window controls).
pub fn sidebar_column_shown(cx: &App) -> bool {
    let chrome = get(cx);
    chrome.leading.is_none() || chrome.sidebar_target
}

/// How much room the leading controls have, 0..=1: all of it without the
/// sidebar column, less as it slides in.
fn leading_presence(chrome: &WindowChrome) -> f32 {
    (1. - chrome.sidebar).clamp(0., 1.)
}

/// The leading controls' opacity as they hand over to the sidebar strip's
/// (`presence` 1: all theirs): each set is seen over its own half of the
/// slide, so the two never stack up.
pub fn handover_opacity(presence: f32) -> f32 {
    ((presence - 0.5) * 2.).clamp(0., 1.)
}

thread_local! {
    /// The mouse went down on a [`pane_controls`] group, not on the empty
    /// title bar around it (read by the [`drag_area`] it is in).
    static CONTROL_PRESSED: Cell<bool> = const { Cell::new(false) };
}

/// Make `el` the window's title bar where it lies: dragging its empty
/// space moves the window, a double-click zooms it (macOS). Pressing the
/// empty space does not take the keyboard from the pane that has it (a
/// window drag must not move focus); pressing a control in it does what
/// pressing that pane does.
pub fn drag_area<E: StatefulInteractiveElement + FluentBuilder>(el: E) -> E {
    el.on_mouse_down(MouseButton::Left, |_, window, _| {
        if !CONTROL_PRESSED.replace(false) {
            window.prevent_default();
        }
    })
    .when(!cfg!(windows), |el| {
        el.window_control_area(WindowControlArea::Drag)
            .on_click(|event, window, _| {
                if event.click_count() == 2 {
                    window.titlebar_double_click();
                }
            })
    })
}

/// A pane's top row: title-bar height, a drag area, items centred. `id`
/// also names it for window tests.
pub fn header_row(id: &'static str, cx: &App) -> Stateful<Div> {
    let theme = Theme::get(cx);
    drag_area(
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .h(theme.titlebar_height)
            .flex_none()
            .flex()
            .items_center(),
    )
}

/// A group of window controls inside a [`header_row`] (Compose, the
/// sidebar and assistant buttons): pressing one is not a press on the
/// title bar (no zoom on a quick second click) and, like the title bar,
/// leaves the keyboard where it is.
pub fn controls() -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// A group of the pane's own controls inside a [`header_row`] (the
/// reader's toolbar): pressing one is not a press on the title bar, and
/// focus goes where a press on the pane sends it.
pub fn pane_controls() -> Div {
    control(div().flex().flex_none().items_center())
}

/// [`pane_controls`] for one control of its own (a link in a title).
pub fn control<E: InteractiveElement>(el: E) -> E {
    el.on_mouse_down(MouseButton::Left, |_, _, _| CONTROL_PRESSED.set(true))
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// Compose, as the window controls carry it.
pub fn compose_button(id: &'static str) -> IconButton {
    IconButton::new(id, IconName::Compose)
        .tooltip("Compose", Some(&km::display_keys("c")))
        .action(Box::new(km::Compose))
}

/// The pinned sidebar button's left edge in the window: just right of the
/// traffic lights, or at the usual inset where there are none (full
/// screen, Windows). The same whether the sidebar is shown, hidden or
/// sliding.
pub fn toggle_left(chrome: &WindowChrome) -> f32 {
    if chrome.lights {
        TRAFFIC_LIGHTS_WIDTH - 12.
    } else {
        TOGGLE_INSET
    }
}

/// How far from the window's left edge the top rows keep clear for the
/// pinned sidebar button (and the traffic lights left of it).
pub fn toggle_clearance(chrome: &WindowChrome, cx: &App) -> f32 {
    toggle_left(chrome) + f32::from(Theme::get(cx).control_height) + TOGGLE_GAP
}

/// The show / hide sidebar button, pinned to the window just right of the
/// traffic lights: the shell draws it over the panes' top rows, last, so
/// it is the same button in the same spot in every state. Pressing it
/// neither drags the window nor takes the keyboard from the pane that has
/// it.
pub fn sidebar_toggle(cx: &App) -> AnyElement {
    let chrome = get(cx);
    let theme = Theme::get(cx);
    let hidden = crate::ui::sidebar::sidebar_hidden(cx);
    div()
        .absolute()
        .left(px(toggle_left(&chrome)))
        .top((theme.titlebar_height - theme.control_height) / 2.)
        .debug_selector(|| "sidebar-toggle".to_owned())
        .child(
            controls().occlude().child(
                IconButton::new("sidebar-toggle", IconName::Sidebar)
                    .tooltip(
                        if hidden {
                            "Show sidebar"
                        } else {
                            "Hide sidebar"
                        },
                        Some(&km::display_keys("cmd-ctrl-s")),
                    )
                    .action(Box::new(km::ToggleSidebar)),
            ),
        )
        .into_any_element()
}

/// The traffic lights' and the pinned sidebar button's room, then
/// Compose, when `pane` leads the window; `None` otherwise. Draw it first
/// in the pane's top row. `collapse` is the room the row gives up besides
/// this element when it goes (the row's gap after it, less any padding the
/// row adds back without it), so that while the sidebar slides the row's
/// content moves continuously all the way.
pub fn leading_controls(pane: Pane, collapse: Pixels, cx: &App) -> Option<AnyElement> {
    let chrome = get(cx);
    if chrome.leading != Some(pane) {
        return None;
    }
    let full = full_leading_width(&chrome, cx);
    let control = Theme::get(cx).control_height;
    let controls = div()
        .flex()
        .flex_none()
        .items_center()
        .h_full()
        .w(px(full))
        .pl(px(leading_inset(&chrome)))
        // Under the pinned sidebar button (`sidebar_toggle`), kept clear.
        .child(div().flex_none().w(control).h(control))
        .child(
            controls()
                .ml(px(TOGGLE_GAP))
                .child(compose_button("chrome-compose")),
        );
    let presence = leading_presence(&chrome);
    if presence >= 1. {
        return Some(controls.into_any_element());
    }
    // The sidebar is sliding: a slot as wide as the room the column does
    // not take yet, Compose clipped in it and fading.
    Some(
        div()
            .relative()
            .flex()
            .flex_none()
            .h_full()
            .w(px(full * presence))
            .mr(-collapse * (1. - presence))
            .overflow_hidden()
            .child(controls.opacity(handover_opacity(presence)))
            // On its way out: not to be clicked.
            .when(chrome.sidebar_target, |el| {
                el.child(div().absolute().top_0().left_0().size_full().occlude())
            })
            .into_any_element(),
    )
}

/// Room before the leading controls' slot for the pinned button: the
/// rows that draw them pad their start by 12 pt, so this lines the slot's
/// first control up with [`toggle_left`].
fn leading_inset(chrome: &WindowChrome) -> f32 {
    (toggle_left(chrome) - 12.).max(0.)
}

fn full_leading_width(chrome: &WindowChrome, cx: &App) -> f32 {
    let control = f32::from(Theme::get(cx).control_height);
    leading_inset(chrome) + 2. * control + TOGGLE_GAP + 8.
}

/// How wide [`leading_controls`] are for `pane` (0 when it does not lead),
/// for panes that measure their toolbars.
pub fn leading_width(pane: Pane, cx: &App) -> f32 {
    let chrome = get(cx);
    if chrome.leading != Some(pane) {
        return 0.;
    }
    full_leading_width(&chrome, cx) * leading_presence(&chrome)
}

/// The assistant panel's show / hide button (a pure show / hide: `cmd-j`
/// keeps its open → focus → close cycle).
pub fn assistant_button(id: &'static str, cx: &App) -> IconButton {
    let open = get(cx).ai_open;
    IconButton::new(id, IconName::AssistantPanel)
        .tooltip(
            if open {
                "Hide assistant"
            } else {
                "Show assistant"
            },
            Some(&km::display_keys("cmd-j")),
        )
        .selected(open)
        .action(if open {
            Box::new(km::CloseAiPanel)
        } else {
            Box::new(km::ToggleAiPanel)
        })
}
