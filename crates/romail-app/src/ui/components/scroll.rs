//! Scroll containers with an overlay scrollbar.
//!
//! ```text
//! // A scrolling column (settings page, message body):
//! ScrollArea::new("settings-scroll", &self.scroll_handle).child(content)
//!
//! // A virtualised list: put the list and its scrollbar in a `relative` box.
//! div().relative().flex_1().min_h_0()
//!     .child(uniform_list(..).track_scroll(&self.list_scroll).size_full())
//!     .child(scroll::scrollbar(&self.list_scroll.0.borrow().base_handle, cx))
//! ```
//!
//! Keep the `ScrollHandle` in the view (not created in `render`) so the
//! position survives re-renders and can be driven from the keyboard with
//! [`scroll_by`]. The scrollbar is an indicator: it shows position and
//! extent; scrolling is done with the wheel/trackpad or the keyboard.

use crate::theme::Theme;
use gpui::{
    AnyElement, App, Bounds, ElementId, IntoElement, ListState, Pixels, RenderOnce, ScrollHandle,
    Window, canvas, div, fill, point, prelude::*, px, size,
};
use smallvec::SmallVec;

const TRACK_WIDTH: f32 = 10.;
const THUMB_WIDTH: f32 = 6.;
const MIN_THUMB: f32 = 28.;

/// Geometry of the scrollbar thumb inside a track of height `track`, for a
/// viewport scrolled `scrolled` pixels out of `max_scroll`. `None` when the
/// content fits.
pub fn thumb_geometry(track: f32, scrolled: f32, max_scroll: f32) -> Option<(f32, f32)> {
    if max_scroll <= 0.5 || track <= MIN_THUMB {
        return None;
    }
    let content = track + max_scroll;
    let height = (track * track / content).clamp(MIN_THUMB, track);
    let progress = (scrolled / max_scroll).clamp(0., 1.);
    Some(((track - height) * progress, height))
}

/// An overlay scrollbar for `handle`. Absolutely positioned on the right edge
/// of the nearest `relative()` ancestor; draws nothing when the content fits.
pub fn scrollbar(handle: &ScrollHandle, cx: &App) -> impl IntoElement + use<> {
    let handle = handle.clone();
    scrollbar_for(
        move || {
            (
                -f32::from(handle.offset().y),
                f32::from(handle.max_offset().y),
            )
        },
        cx,
    )
}

/// The same indicator for a virtualised variable-height `gpui::list`. Its
/// extent is the list's estimate (measured rows plus the height hint of the
/// rows not drawn yet), so it settles as the list is scrolled.
pub fn list_scrollbar(state: &ListState, cx: &App) -> impl IntoElement + use<> {
    let state = state.clone();
    scrollbar_for(
        move || {
            (
                -f32::from(state.scroll_px_offset_for_scrollbar().y),
                f32::from(state.max_offset_for_scrollbar().y),
            )
        },
        cx,
    )
}

/// `metrics` returns `(scrolled, max_scroll)` in pixels at paint time.
fn scrollbar_for(metrics: impl Fn() -> (f32, f32) + 'static, cx: &App) -> gpui::Div {
    let color = Theme::get(cx).text_faint.opacity(0.45);
    div()
        .absolute()
        .top_0()
        .right_0()
        .bottom_0()
        .w(px(TRACK_WIDTH))
        .child(
            canvas(
                |_, _, _| {},
                move |bounds: Bounds<Pixels>, _, window, _| {
                    let track = f32::from(bounds.size.height);
                    let (scrolled, max_scroll) = metrics();
                    if let Some((top, height)) = thumb_geometry(track - 4., scrolled, max_scroll) {
                        let thumb = Bounds::new(
                            point(
                                bounds.right() - px(THUMB_WIDTH + 2.),
                                bounds.top() + px(2. + top),
                            ),
                            size(px(THUMB_WIDTH), px(height)),
                        );
                        window.paint_quad(fill(thumb, color).corner_radii(px(THUMB_WIDTH / 2.)));
                    }
                },
            )
            .size_full(),
        )
}

/// Scroll `handle` vertically by `delta` pixels (positive = down), clamped to
/// the content. For `PageDown`/`PageUp`/`j`/`k` handlers of scrolling panes.
pub fn scroll_by(handle: &ScrollHandle, delta: Pixels) {
    let max = handle.max_offset().y;
    let mut offset = handle.offset();
    offset.y = (offset.y - delta).clamp(-max, px(0.));
    handle.set_offset(offset);
}

/// A vertically scrolling container that fills its parent (give the parent a
/// definite height: `flex_1().min_h_0()` in a column).
#[derive(IntoElement)]
pub struct ScrollArea {
    id: ElementId,
    handle: ScrollHandle,
    children: SmallVec<[AnyElement; 2]>,
}

impl ScrollArea {
    pub fn new(id: impl Into<ElementId>, handle: &ScrollHandle) -> Self {
        Self {
            id: id.into(),
            handle: handle.clone(),
            children: SmallVec::new(),
        }
    }
}

impl ParentElement for ScrollArea {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for ScrollArea {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        // The scrolling element is a flex item of the frame, not a
        // percentage of it: a percentage height does not resolve when the
        // frame's own height comes from a `max_h` or from being shrunk by
        // its parent, and the rows then ran on past the frame's end.
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(
                div()
                    .id(self.id)
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .track_scroll(&self.handle)
                    .children(self.children),
            )
            .child(scrollbar(&self.handle, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumb_tracks_scroll_position() {
        assert_eq!(thumb_geometry(400., 0., 0.), None, "content fits");
        let (top, height) = thumb_geometry(400., 0., 400.).unwrap();
        assert_eq!((top, height), (0., 200.));
        let (top, height) = thumb_geometry(400., 400., 400.).unwrap();
        assert_eq!(top + height, 400., "thumb reaches the bottom at the end");
        let (top, _) = thumb_geometry(400., 200., 400.).unwrap();
        assert_eq!(top, 100.);
        // Huge content: the thumb never gets smaller than the minimum.
        let (_, height) = thumb_geometry(400., 0., 1_000_000.).unwrap();
        assert_eq!(height, MIN_THUMB);
        // Overscroll is clamped.
        let (top, height) = thumb_geometry(400., 9_999., 400.).unwrap();
        assert_eq!(top + height, 400.);
    }
}
