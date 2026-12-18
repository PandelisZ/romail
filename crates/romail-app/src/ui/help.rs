//! Keyboard shortcut reference (`?`). Owner: keymap agent.
//!
//! **Baseline (shell):** every non-alias shortcut from
//! [`keymap::default_shortcuts`], grouped by section, scrollable with
//! `j`/`k`. Left for the owner: a filter field, showing user overrides once
//! the keymap is configurable.
//!
//! Entry point: [`HelpOverlay::new`].

use crate::keymap::{self, PageDown, PageUp, Section, SelectNext, SelectPrev};
use crate::theme::{Theme, space, text};
use crate::ui::components::scroll::scroll_by;
use crate::ui::components::{KeyHint, ModalFrame, ScrollArea};
use gpui::{
    App, Context, DismissEvent, EventEmitter, FocusHandle, Focusable, FontWeight, ScrollHandle,
    Window, div, prelude::*, px,
};

const SECTIONS: [Section; 7] = [
    Section::Navigation,
    Section::Actions,
    Section::Compose,
    Section::Labels,
    Section::Ai,
    Section::Integrations,
    Section::Application,
];

pub struct HelpOverlay {
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
}

impl EventEmitter<DismissEvent> for HelpOverlay {}

impl Focusable for HelpOverlay {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl HelpOverlay {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        }
    }

    fn scroll(&mut self, delta: f32, cx: &mut Context<Self>) {
        scroll_by(&self.scroll, px(delta));
        cx.notify();
    }
}

impl Render for HelpOverlay {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let shortcuts = keymap::default_shortcuts();
        let sections = SECTIONS.map(|section| {
            let rows = shortcuts
                .iter()
                .filter(|s| s.section == section && !s.alias)
                .map(|shortcut| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(space::S3)
                        .h(px(26.))
                        .child(
                            div()
                                .truncate()
                                .text_color(theme.text_muted)
                                .child(shortcut.title),
                        )
                        .child(KeyHint::new(shortcut.display_keys()))
                });
            div()
                .flex()
                .flex_col()
                .flex_none()
                .pb(space::S4)
                .child(
                    div()
                        .pb(space::S1)
                        .text_size(text::XS)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_faint)
                        .child(section.title().to_uppercase()),
                )
                .children(rows)
        });
        div()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.scroll(60., cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.scroll(-60., cx)))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.scroll(360., cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.scroll(-360., cx)))
            .child(
                ModalFrame::new()
                    .title("Keyboard shortcuts")
                    .width(px(460.))
                    .max_height(px(560.))
                    .flush()
                    .child(
                        div().h(px(500.)).max_h_full().child(
                            ScrollArea::new("help-scroll", &self.scroll).child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .px(space::S4)
                                    .pt(space::S4)
                                    .children(sections),
                            ),
                        ),
                    ),
            )
    }
}
