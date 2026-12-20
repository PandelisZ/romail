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
//! * The sidebar column's strip carries the traffic lights, Compose and
//!   the hide-sidebar button. Without that column (hidden sidebar, narrow
//!   window) the leftmost pane on screen leaves room for the traffic lights
//!   and shows those buttons instead: the shell says which pane that is
//!   each frame ([`set`]) and the pane draws [`leading_controls`] first.

use crate::keymap as km;
use crate::theme::{Theme, space};
use crate::ui::components::{IconButton, IconName};
use crate::ui::shell::Pane;
use gpui::{
    AnyElement, App, Div, Global, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Stateful, StatefulInteractiveElement, Styled, WindowControlArea, div, prelude::FluentBuilder,
    px,
};
use std::cell::Cell;

/// Room the leading pane leaves for the traffic lights when no sidebar
/// column carries them (see `app::TRAFFIC_LIGHTS`).
pub const TRAFFIC_LIGHTS_WIDTH: f32 = 92.;

/// Where the window controls go this frame (set by the shell as it draws).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowChrome {
    /// The pane whose top row starts the window: on screen without the
    /// sidebar column to its left. `None` while the sidebar column shows.
    pub leading: Option<Pane>,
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

/// The sidebar column is on screen (its strip holds the window controls).
pub fn sidebar_column_shown(cx: &App) -> bool {
    get(cx).leading.is_none()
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

/// The traffic lights' room, the show-sidebar button and Compose, when
/// `pane` leads the window; `None` otherwise. Draw it first in the pane's
/// top row.
pub fn leading_controls(pane: Pane, cx: &App) -> Option<AnyElement> {
    let chrome = get(cx);
    if chrome.leading != Some(pane) {
        return None;
    }
    let hidden = crate::ui::sidebar::sidebar_hidden(cx);
    Some(
        div()
            .flex()
            .flex_none()
            .items_center()
            .h_full()
            .pl(px(if chrome.lights {
                TRAFFIC_LIGHTS_WIDTH - 12.
            } else {
                0.
            }))
            .child(
                controls()
                    .gap(space::S0_5)
                    .child(
                        IconButton::new("chrome-sidebar", IconName::Sidebar)
                            .tooltip(
                                if hidden {
                                    "Show sidebar"
                                } else {
                                    "Hide sidebar"
                                },
                                Some(&km::display_keys("cmd-ctrl-s")),
                            )
                            .action(Box::new(km::ToggleSidebar)),
                    )
                    .child(compose_button("chrome-compose")),
            )
            .child(div().w(space::S2))
            .into_any_element(),
    )
}

/// How wide [`leading_controls`] are for `pane` (0 when it does not lead),
/// for panes that measure their toolbars.
pub fn leading_width(pane: Pane, cx: &App) -> f32 {
    let chrome = get(cx);
    if chrome.leading != Some(pane) {
        return 0.;
    }
    let control = f32::from(Theme::get(cx).control_height);
    let lights = if chrome.lights {
        TRAFFIC_LIGHTS_WIDTH - 12.
    } else {
        0.
    };
    lights + 2. * control + 2. + 8.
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
