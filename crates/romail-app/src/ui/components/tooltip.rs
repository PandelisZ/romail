//! Hover tooltips. Attach to any stateful element (`.id(..)` first):
//!
//! ```text
//! div().id("archive").tooltip(tooltip::text("Archive", Some("e")))
//! ```

use super::KeyHint;
use crate::theme::{Theme, radius, space, text};
use gpui::{AnyView, App, Context, IntoElement, Render, SharedString, Window, div, prelude::*, px};

/// The tooltip bubble: a label and an optional shortcut.
pub struct Tooltip {
    label: SharedString,
    /// Display form (`⌘K`, `e`).
    key: Option<SharedString>,
    /// A longer text, wrapped in a bubble of bounded width ([`note`]).
    wraps: bool,
}

impl Render for Tooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx);
        // The outer padding keeps the bubble off the cursor.
        div().pt(space::S1_5).pl(space::S1).child(
            div()
                .flex()
                .items_center()
                .gap(space::S2)
                .px(space::S2)
                .map(|el| {
                    if self.wraps {
                        el.max_w(px(380.)).py(space::S1_5)
                    } else {
                        el.h(px(24.))
                    }
                })
                .rounded(radius::MD)
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.glass_panel)
                .shadow(theme.shadow_panel())
                .font_family(theme.font_ui.clone())
                .text_size(text::SM)
                .text_color(theme.text)
                .child(self.label.clone())
                .when_some(self.key.clone(), |el, key| el.child(KeyHint::new(key))),
        )
    }
}

/// Builder for `.tooltip(..)`: `label` plus an optional shortcut in display
/// form (use [`crate::keymap::display_keys`] to convert GPUI syntax).
pub fn text(
    label: impl Into<SharedString>,
    key: Option<&str>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let label = label.into();
    let key = key.map(|k| SharedString::from(k.to_owned()));
    move |_window, cx| {
        let (label, key) = (label.clone(), key.clone());
        cx.new(|_| Tooltip {
            label,
            key,
            wraps: false,
        })
        .into()
    }
}

/// Builder for `.tooltip(..)` showing a longer text (a server's error
/// message), wrapped over several lines.
pub fn note(label: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let label = label.into();
    move |_window, cx| {
        let label = label.clone();
        cx.new(|_| Tooltip {
            label,
            key: None,
            wraps: true,
        })
        .into()
    }
}
