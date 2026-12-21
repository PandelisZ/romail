//! **(Round 4, A8 leftover)** A toolbar that never silently drops actions:
//! the actions that fit are icon buttons, the rest go behind a trailing "…"
//! button that opens a menu listing them with their keys.
//!
//! The caller says how wide the toolbar may be (the pane knows its width
//! from its last frame); [`visible_count`] decides how many buttons fit.
//!
//! ```text
//! OverflowToolbar::new("reader-toolbar", available_width)
//!     .action(ToolbarAction::new("reader-archive", IconName::Archive, "Archive", Box::new(Archive)))
//!     .action(ToolbarAction::new("reader-snooze", IconName::Clock, "Snooze…", Box::new(Snooze)))
//!     …
//! ```
//!
//! Integrator: this file is compiled through `ui/help.rs` for now
//! (`components/mod.rs` belongs to motion); move the declaration to
//! `components/mod.rs` and drop the `#[path]` one. Reader wiring is listed
//! in the round's report.

use crate::ui::components::{ContextMenu, IconButton, IconName, MenuItem};
use gpui::{
    Action, App, Entity, IntoElement, MouseButton, Pixels, RenderOnce, SharedString, Window, div,
    prelude::*, px,
};

/// One toolbar action.
pub struct ToolbarAction {
    pub id: &'static str,
    pub icon: IconName,
    pub label: SharedString,
    pub action: Box<dyn Action>,
}

impl ToolbarAction {
    pub fn new(
        id: &'static str,
        icon: IconName,
        label: impl Into<SharedString>,
        action: Box<dyn Action>,
    ) -> Self {
        Self {
            id,
            icon,
            label: label.into(),
            action,
        }
    }
}

/// Width of one icon button (the toolbar's regular size).
pub const BUTTON: Pixels = px(28.);
/// Gap between buttons.
pub const GAP: Pixels = px(2.);

/// How many of `count` buttons fit in `available`, keeping room for the
/// "…" button whenever not all of them fit. Never fewer than zero, never
/// more than `count`.
pub fn visible_count(count: usize, available: Pixels) -> usize {
    let width = |n: usize| -> Pixels {
        if n == 0 {
            px(0.)
        } else {
            BUTTON * n as f32 + GAP * (n - 1) as f32
        }
    };
    if width(count) <= available {
        return count;
    }
    // Room for `n` buttons plus the "…" one.
    (0..count)
        .rev()
        .find(|n| width(n + 1) <= available)
        .unwrap_or(0)
}

/// The open "…" menu, kept between frames.
#[derive(Default)]
struct MoreMenu {
    menu: Option<Entity<ContextMenu>>,
}

#[derive(IntoElement)]
pub struct OverflowToolbar {
    id: &'static str,
    available: Pixels,
    actions: Vec<ToolbarAction>,
}

impl OverflowToolbar {
    pub fn new(id: &'static str, available: Pixels) -> Self {
        Self {
            id,
            available,
            actions: Vec::new(),
        }
    }

    pub fn action(mut self, action: ToolbarAction) -> Self {
        self.actions.push(action);
        self
    }

    /// The labels of the actions behind "…" (tests, and the reader's
    /// accessibility text).
    pub fn hidden_labels(&self) -> Vec<SharedString> {
        let shown = visible_count(self.actions.len(), self.available);
        self.actions[shown..]
            .iter()
            .map(|a| a.label.clone())
            .collect()
    }
}

impl RenderOnce for OverflowToolbar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let shown = visible_count(self.actions.len(), self.available);
        let state = window.use_keyed_state(
            SharedString::from(format!("{}-more", self.id)),
            cx,
            |_, _| MoreMenu::default(),
        );
        let mut actions = self.actions;
        let hidden: Vec<ToolbarAction> = actions.split_off(shown);
        let keys = |action: &dyn Action| crate::keymap::display_keys_for(action.name());
        let menu = state.read(cx).menu.clone();
        div()
            .id(self.id)
            .flex()
            .flex_none()
            .items_center()
            .gap(GAP)
            .children(actions.into_iter().map(|item| {
                let key = keys(item.action.as_ref());
                IconButton::new(item.id, item.icon)
                    .tooltip(item.label.clone(), key.as_deref())
                    .action(item.action)
            }))
            .when(!hidden.is_empty(), |el| {
                let count = hidden.len();
                let hidden = std::rc::Rc::new(
                    hidden
                        .into_iter()
                        .map(|item| (item.label, item.icon, item.action))
                        .collect::<Vec<_>>(),
                );
                let state = state.clone();
                el.child(
                    div()
                        .debug_selector(|| "toolbar-more".into())
                        .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                            let hidden = hidden.clone();
                            let menu =
                                ContextMenu::build(event.position, window, cx, |mut menu| {
                                    for (label, icon, action) in hidden.iter() {
                                        let mut item = MenuItem::new(label.clone())
                                            .icon(*icon)
                                            .action(action.boxed_clone());
                                        if let Some(keys) =
                                            crate::keymap::display_keys_for(action.name())
                                        {
                                            item = item.keys(keys);
                                        }
                                        menu = menu.item(item);
                                    }
                                    menu
                                });
                            let state_for_close = state.clone();
                            cx.subscribe(&menu, move |_, _: &gpui::DismissEvent, cx| {
                                state_for_close.update(cx, |state, cx| {
                                    state.menu = None;
                                    cx.notify();
                                });
                            })
                            .detach();
                            state.update(cx, |state, cx| {
                                state.menu = Some(menu);
                                cx.notify();
                            });
                        })
                        .child(
                            IconButton::new(format!("{}-more", self.id), IconName::More)
                                .label(format!("{count} more actions")),
                        ),
                )
            })
            .children(menu)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_fits_or_the_more_button_takes_one_slot() {
        // 5 buttons: 5 * 28 + 4 * 2 = 148.
        assert_eq!(visible_count(5, px(148.)), 5);
        assert_eq!(visible_count(5, px(400.)), 5);
        // One short: the "…" button needs a slot of its own, so three
        // buttons and "…" (4 * 28 + 3 * 2 = 118).
        assert_eq!(visible_count(5, px(147.)), 3);
        assert_eq!(visible_count(5, px(118.)), 3);
        assert_eq!(visible_count(5, px(117.)), 2);
        assert_eq!(visible_count(5, px(88.)), 2);
        assert_eq!(visible_count(5, px(10.)), 0);
        assert_eq!(visible_count(0, px(0.)), 0);
    }

    #[test]
    fn nothing_is_dropped() {
        for width in (0..400).step_by(7) {
            let shown = visible_count(9, px(width as f32));
            let toolbar = OverflowToolbar {
                id: "t",
                available: px(width as f32),
                actions: (0..9)
                    .map(|i| {
                        ToolbarAction::new(
                            "a",
                            IconName::Archive,
                            format!("Action {i}"),
                            Box::new(crate::keymap::Archive),
                        )
                    })
                    .collect(),
            };
            assert_eq!(shown + toolbar.hidden_labels().len(), 9, "at {width} pt");
        }
    }
}
