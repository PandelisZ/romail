//! **(Round 4)** The Canvas UI. Owner: **canvas-ui**
//! (`crates/romail-app/src/ui/canvas/**`). Contract: `docs/CANVAS.md`,
//! "Build contract", section 6 (UI interaction model), and the engine API
//! `romail_canvas::Canvas`.
//!
//! * The engine is reached only through [`CanvasGlobal`] (installed by the
//!   integrator with [`install`] at startup: `CanvasEngine` normally,
//!   `romail_canvas::fake::FakeCanvas` in `--demo` until the engine is
//!   real, and in `#[gpui::test]`s). Every engine call runs on
//!   `cx.background_spawn`; the view keeps the last `CanvasDoc` it read and
//!   re-reads on `CanvasEvent::DocChanged` with a newer version.
//! * Blocks are drawn with the component kit (`ui/components`), never as
//!   HTML; links open only on click, through the same safe-link check the
//!   reader uses.
//! * Keys: the root sets `MailNav`, the block list inside it sets
//!   `Canvas` (see `keymap::context::CANVAS`); editing a block focuses a
//!   `TextInput` outside both.
//!
//! STUB (canvas-ui): [`CanvasView`] renders a placeholder.

use crate::keymap::context;
use crate::theme::Theme;
use gpui::{
    App, Context, FocusHandle, Focusable, Global, IntoElement, Render, Window, div, prelude::*,
};
use romail_canvas::{Canvas, LocalDay};
use std::sync::Arc;

/// The engine, as a GPUI global.
#[derive(Clone)]
pub struct CanvasGlobal(pub Arc<dyn Canvas>);

impl Global for CanvasGlobal {}

/// Install the engine (integrator, at startup).
pub fn install(canvas: Arc<dyn Canvas>, cx: &mut App) {
    cx.set_global(CanvasGlobal(canvas));
}

/// The engine, if installed.
pub fn canvas(cx: &App) -> Option<Arc<dyn Canvas>> {
    cx.try_global::<CanvasGlobal>().map(|g| g.0.clone())
}

/// The Canvas pane: one document (a day's briefing or a page).
pub struct CanvasView {
    focus: FocusHandle,
    day: Option<LocalDay>,
}

impl CanvasView {
    pub fn new(day: Option<LocalDay>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            day,
        }
    }

    /// The day shown (None = a page).
    pub fn day(&self) -> Option<LocalDay> {
        self.day
    }
}

impl Focusable for CanvasView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for CanvasView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx);
        div()
            .key_context(context::MAIL_NAV)
            .track_focus(&self.focus)
            .size_full()
            .bg(theme.background)
            .child(
                div()
                    .key_context(context::CANVAS)
                    .p_6()
                    .text_color(theme.text_muted)
                    .child("Canvas"),
            )
    }
}
