//! The overlay layer: modals and popovers.
//!
//! **Modal** (palette, search, settings, help): the shell owns which overlay
//! is open and renders it through [`modal_layer`]; an overlay view just
//! returns a [`ModalFrame`] from `render` and emits `gpui::DismissEvent` when
//! it wants to close (see `UI_GUIDE.md`, "Adding an overlay").
//!
//! **Motion (A7).** A modal springs open (fades in, rises a few points and
//! widens from 97%) with the glass light ([`GlassOverlay`]) on its panel;
//! a view that animates its own panel (the command palette) passes its
//! progress with [`ModalFrame::appear`] and its sweep with
//! [`ModalFrame::sweep`]. Under Reduce Motion it simply appears.
//!
//! **Popover** (menus, pickers anchored to a button): render
//! `popover(Anchor::TopLeft, popover_panel(cx).child(..))` as a *child of the
//! trigger element*; it floats above everything via `deferred`. Close it from
//! `.on_mouse_down_out(..)` on the panel and on `Cancel`.

use super::motion::{self, GlassOverlay, Presence, SpringConfig, Sweep, effects::Effect};
use crate::keymap::context;
use crate::theme::{Theme, radius, space, text};
use gpui::{
    Anchor, AnyElement, App, Deferred, Div, FontWeight, IntoElement, MouseButton, Pixels,
    RenderOnce, ScrollHandle, SharedString, Window, anchored, deferred, div, prelude::*, px,
};
use smallvec::SmallVec;

/// Where a modal sits in the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModalPlacement {
    /// Vertically centred (settings, help, composer).
    #[default]
    Center,
    /// Near the top, Spotlight style (command palette, search, pickers).
    Top,
}

/// Space kept between a modal and the window edge.
pub const MODAL_MARGIN: Pixels = px(12.);

/// How far below the top of the window a `Top`-placed modal starts: 96 px
/// in a roomy window, less in a short one so the modal still fits.
pub fn modal_top_inset(viewport_height: Pixels) -> Pixels {
    px((f32::from(viewport_height) * 0.12).clamp(44., 96.))
}

/// The largest a modal panel may be in a window of this size: it always
/// fits, with its own content scrolling or shrinking inside.
/// `reserve` is height taken by something stacked with the panel.
pub fn modal_max_size(viewport: gpui::Size<Pixels>, reserve: Pixels) -> gpui::Size<Pixels> {
    let width = (viewport.width - MODAL_MARGIN * 2.).max(px(240.));
    let height =
        (viewport.height - modal_top_inset(viewport.height) - MODAL_MARGIN - reserve).max(px(160.));
    gpui::size(width, height)
}

/// Full-window scrim with `content` on top. Clicking the scrim calls
/// `on_dismiss`; clicks inside the content never reach it. Everything under
/// the layer is blocked from the mouse.
///
/// Paint priority 1: above panes, below toasts (priority 2).
pub fn modal_layer(
    placement: ModalPlacement,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
    content: impl IntoElement,
    window: &Window,
    cx: &App,
) -> Deferred {
    let theme = Theme::get(cx);
    let viewport = window.viewport_size();
    deferred(
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .overflow_hidden()
            .px(MODAL_MARGIN)
            .pb(MODAL_MARGIN)
            .map(|el| match placement {
                ModalPlacement::Center => el.pt(MODAL_MARGIN).justify_center(),
                ModalPlacement::Top => el.pt(modal_top_inset(viewport.height)),
            })
            .bg(theme.scrim)
            .occlude()
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                on_dismiss(window, cx);
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .max_h_full()
                    .max_w_full()
                    .min_h_0()
                    .min_w_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    // Holding ⌘ under a dialog: only its controls show keys.
                    .child(super::shortcut_hints::scope(content)),
            ),
    )
    .priority(1)
}

/// The modal panel: title bar, body, optional footer. Sets the `Modal` key
/// context, so `escape`/`enter`/arrow bindings for modals apply inside.
#[derive(IntoElement)]
pub struct ModalFrame {
    title: Option<SharedString>,
    width: Pixels,
    max_height: Option<Pixels>,
    reserve: Pixels,
    padded: bool,
    scroll: Option<ScrollHandle>,
    header: Option<AnyElement>,
    footer: Option<AnyElement>,
    children: SmallVec<[AnyElement; 2]>,
    label: Option<SharedString>,
    /// Opening progress supplied by the view (`None`: the frame animates
    /// itself).
    appear: Option<f32>,
    sweep: Option<f32>,
}

/// The frame's own opening motion, kept in keyed element state while the
/// frame is on screen.
struct FrameMotion {
    open: Presence,
    sweep: Sweep,
    started: bool,
}

impl ModalFrame {
    pub fn new() -> Self {
        Self {
            title: None,
            width: px(560.),
            max_height: None,
            reserve: px(0.),
            padded: true,
            scroll: None,
            header: None,
            footer: None,
            children: SmallVec::new(),
            label: None,
            appear: None,
            sweep: None,
        }
    }
    /// Drive the opening from the view: `progress` 0 (closed) .. 1 (open,
    /// may overshoot a little). Without it the frame springs open by itself.
    pub fn appear(mut self, progress: f32) -> Self {
        self.appear = Some(progress);
        self
    }
    /// A specular sweep across the panel at this progress (from a
    /// `motion::Sweep`).
    pub fn sweep(mut self, progress: Option<f32>) -> Self {
        self.sweep = progress;
        self
    }
    /// The accessible name of a dialog without a visible title.
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }
    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());
        self
    }
    pub fn width(mut self, width: Pixels) -> Self {
        self.width = width;
        self
    }
    pub fn max_height(mut self, height: Pixels) -> Self {
        self.max_height = Some(height);
        self
    }
    /// Height taken by something the view stacks with the panel (the
    /// composer's assistant strip): the panel leaves that much room.
    pub fn reserve(mut self, height: Pixels) -> Self {
        self.reserve = height;
        self
    }
    /// No body padding (lists that run edge to edge).
    pub fn flush(mut self) -> Self {
        self.padded = false;
        self
    }
    /// The body is as tall as its content and scrolls when the window is
    /// too short for it, with the title and the footer staying put. For
    /// forms whose height changes (a result block appearing under the
    /// fields): without it the part that does not fit is cut off. Keep the
    /// handle in the view; `handle.scroll_to_bottom()` reveals what was
    /// added at the end.
    pub fn scroll(mut self, handle: &ScrollHandle) -> Self {
        self.scroll = Some(handle.clone());
        self
    }
    /// Replaces the title row (e.g. a search field).
    pub fn header(mut self, header: impl IntoElement) -> Self {
        self.header = Some(header.into_any_element());
        self
    }
    /// A bottom bar, usually buttons or key hints.
    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());
        self
    }
}

impl Default for ModalFrame {
    fn default() -> Self {
        Self::new()
    }
}

impl ParentElement for ModalFrame {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for ModalFrame {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        // Never larger than the window, whatever size was asked for: the
        // limits are in pixels so they hold wherever the panel is nested.
        let limit = modal_max_size(window.viewport_size(), self.reserve);
        let name = self
            .label
            .or_else(|| self.title.clone())
            .unwrap_or_else(|| "Dialog".into());
        let prefs = motion::prefs(cx);
        let (appear, sweep) = match self.appear {
            Some(appear) => (appear, self.sweep),
            None => {
                let now = motion::now(cx);
                let state = window.use_keyed_state("modal-motion", cx, |_, _| FrameMotion {
                    open: Presence::hidden(SpringConfig::LIQUID),
                    sweep: Sweep::new(Effect::SWEEP),
                    started: false,
                });
                let (appear, sweep, animating) = state.update(cx, |state, _| {
                    if !state.started {
                        state.started = true;
                        state.open.show(now);
                        state
                            .sweep
                            .play_after(now, std::time::Duration::from_millis(70), prefs);
                    }
                    let moving = state.open.advance(now, prefs.reduce_motion);
                    (
                        state.open.progress(),
                        state.sweep.progress(now),
                        moving || state.sweep.active(now),
                    )
                });
                if animating {
                    window.request_animation_frame();
                }
                (appear, sweep)
            }
        };
        let width = self.width.min(limit.width) * (0.97 + 0.03 * appear.min(1.));
        div()
            .id("modal")
            .relative()
            // Drops into place from just above: never lower than its resting
            // place, so it never pokes past the limits computed for it.
            .top(px(-(1. - appear).max(0.) * 10.))
            .opacity((appear * 1.6).clamp(0., 1.))
            .role(gpui::Role::Dialog)
            .aria_label(name)
            .key_context(context::MODAL)
            .flex()
            .flex_col()
            .w(width)
            .min_h_0()
            .max_h(
                self.max_height
                    .map_or(limit.height, |h| h.min(limit.height)),
            )
            .overflow_hidden()
            .rounded(radius::SHEET)
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.glass_panel)
            .shadow(theme.shadow_modal())
            .font_family(theme.font_ui.clone())
            .text_size(text::BASE)
            .text_color(theme.text)
            .when_some(self.header, |el, header| {
                el.child(
                    div()
                        .flex_none()
                        .border_b_1()
                        .border_color(theme.border_subtle)
                        .child(header),
                )
            })
            .when_some(self.title, |el, title| {
                el.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(44.))
                        .px(space::S4)
                        .border_b_1()
                        .border_color(theme.border_subtle)
                        .text_size(text::BASE)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
            })
            // The body never paints outside its box: what does not fit is
            // clipped (or scrolls), it does not run on under the footer.
            .child(match self.scroll {
                None => div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .when(self.padded, |el| el.p(space::S4).gap(space::S3))
                    .children(self.children),
                Some(handle) => div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        // Content height when there is room, less when the
                        // frame is at its limit: then this is what scrolls.
                        div()
                            .id("modal-body")
                            .flex()
                            .flex_col()
                            .flex_shrink_1()
                            .min_h_0()
                            .w_full()
                            .overflow_y_scroll()
                            .track_scroll(&handle)
                            .when(self.padded, |el| el.p(space::S4).gap(space::S3))
                            .children(self.children),
                    )
                    .child(super::scroll::scrollbar(&handle, cx)),
            })
            .when_some(self.footer, |el, footer| {
                el.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_end()
                        .gap(space::S2)
                        .min_h(px(44.))
                        .px(space::S3)
                        .py(space::S2)
                        .border_t_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.surface_hover)
                        .child(footer),
                )
            })
            .child(GlassOverlay::new(&theme, prefs, radius::SHEET).sweep(sweep))
    }
}

/// The surface of a popover/menu: a floating glass panel. Add children
/// (typically `ListRow`s) and `.on_mouse_down_out(..)` to close it.
pub fn popover_panel(cx: &App) -> Div {
    let theme = Theme::get(cx);
    super::glass::panel(cx)
        .relative()
        .flex()
        .flex_col()
        // Rows (radius MD) sit concentric in the panel (radius PANEL).
        .p(space::S1)
        .min_w(px(180.))
        .font_family(theme.font_ui.clone())
        .text_size(text::BASE)
        .text_color(theme.text)
        .occlude()
}

/// Float `content` above everything, anchored at the position of the parent
/// it is rendered in. `anchor` names the corner of `content` placed at that
/// point; the popover is nudged to stay inside the window.
pub fn popover(anchor: Anchor, content: impl IntoElement) -> Deferred {
    deferred(
        anchored()
            .anchor(anchor)
            .snap_to_window_with_margin(px(8.))
            .child(content),
    )
    .priority(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    #[test]
    fn modals_are_limited_to_the_window() {
        // A roomy window: the usual Spotlight offset, generous limits.
        let big = modal_max_size(size(px(1280.), px(800.)), px(0.));
        assert_eq!(modal_top_inset(px(800.)), px(96.));
        assert_eq!(big.width, px(1256.));
        assert_eq!(big.height, px(800. - 96. - 12.));
        // The smallest window: everything still fits inside it.
        let (w, h) = crate::app::MIN_WINDOW;
        let small = modal_max_size(size(px(w), px(h)), px(0.));
        assert!(small.width <= px(w) - MODAL_MARGIN * 2.);
        assert!(modal_top_inset(px(h)) + small.height + MODAL_MARGIN <= px(h));
        assert!(small.height >= px(280.), "still usable: {:?}", small.height);
        // Room reserved for a strip above the panel.
        let reserved = modal_max_size(size(px(w), px(h)), px(44.));
        assert_eq!(reserved.height, small.height - px(44.));
        // Degenerate sizes never go negative.
        let tiny = modal_max_size(size(px(100.), px(100.)), px(0.));
        assert!(tiny.width >= px(240.) && tiny.height >= px(160.));
    }
}
