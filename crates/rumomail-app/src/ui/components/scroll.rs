//! Scroll containers with an overlay scrollbar that is **hidden when idle**
//! (standing user requirement, A1).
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
//! The rule, implemented once here for every scrollable surface:
//! * at rest the scrollbar paints nothing, and it never takes layout space
//!   (it is absolutely positioned over the content's right edge);
//! * any change of the scroll offset (wheel, trackpad, keyboard,
//!   programmatic scroll-into-view) shows it, fading in over ~120 ms; so
//!   does the pointer resting over its track;
//! * about a second after the last change it fades out;
//! * frames are requested only while a fade runs; the hold before the fade
//!   is one timer, so an idle window renders nothing;
//! * Reduce Motion shows and hides it instantly.
//!
//! Keep the `ScrollHandle` in the view (not created in `render`) so the
//! position survives re-renders and can be driven from the keyboard with
//! [`scroll_by`]. The scrollbar is an indicator: it shows position and
//! extent; scrolling is done with the wheel/trackpad or the keyboard.

use super::motion::{self, IdleFade};
use crate::theme::Theme;
use gpui::{
    AnyElement, App, Bounds, ElementId, GlobalElementId, Hsla, InspectorElementId, IntoElement,
    LayoutId, ListState, MouseMoveEvent, Pixels, RenderOnce, ScrollHandle, Style, Window, div,
    fill, point, prelude::*, px, size,
};
use smallvec::SmallVec;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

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
/// of the nearest `relative()` ancestor; draws nothing when the content fits
/// or nothing is happening. Its fade state is keyed by the call site, so
/// call it from one place per scrolling surface.
#[track_caller]
pub fn scrollbar(handle: &ScrollHandle, cx: &App) -> impl IntoElement + use<> {
    let handle = handle.clone();
    Scrollbar::new(
        ElementId::CodeLocation(*std::panic::Location::caller()),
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
#[track_caller]
pub fn list_scrollbar(state: &ListState, cx: &App) -> impl IntoElement + use<> {
    let state = state.clone();
    Scrollbar::new(
        ElementId::CodeLocation(*std::panic::Location::caller()),
        move || {
            (
                -f32::from(state.scroll_px_offset_for_scrollbar().y),
                f32::from(state.max_offset_for_scrollbar().y),
            )
        },
        cx,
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

#[cfg(test)]
thread_local! {
    /// Thumbs painted on this thread (tests: "an idle scrollbar paints
    /// nothing").
    static THUMBS_PAINTED: Cell<usize> = const { Cell::new(0) };
}

/// What one scrollbar remembers between frames.
#[derive(Debug, PartialEq)]
pub struct ScrollbarState {
    fade: IdleFade,
    /// The offset seen last frame; `None` before the first paint.
    last_scrolled: Option<f32>,
    /// The pointer is over the track (set by a mouse listener).
    hovered: Rc<Cell<bool>>,
    /// A wake-up for the start of the fade is pending.
    wake_pending: Rc<Cell<bool>>,
}

impl ScrollbarState {
    pub fn new() -> Self {
        Self {
            fade: IdleFade::SCROLLBAR,
            last_scrolled: None,
            hovered: Rc::default(),
            wake_pending: Rc::default(),
        }
    }

    /// Note this frame's scroll offset (and hover) at `now`; returns the
    /// opacity to draw the thumb with. The first frame only records the
    /// offset: a surface opening scrolled is not "scrolling".
    pub fn observe(&mut self, scrolled: f32, now: Instant, reduce_motion: bool) -> f32 {
        let rule = if reduce_motion {
            IdleFade::SCROLLBAR.instant()
        } else {
            IdleFade::SCROLLBAR
        };
        self.fade.fade = rule.fade;
        self.fade.fade_in = rule.fade_in;
        let moved = self
            .last_scrolled
            .is_some_and(|last| (last - scrolled).abs() > 0.25);
        self.last_scrolled = Some(scrolled);
        if moved || self.hovered.get() {
            self.fade.poke(now);
        }
        self.fade.opacity(now)
    }

    /// Whether a frame is needed (a fade is running).
    pub fn animating(&self, now: Instant) -> bool {
        self.fade.animating(now)
    }

    /// When the fade-out starts, if it is still ahead.
    pub fn fade_starts_at(&self, now: Instant) -> Option<Instant> {
        self.fade.fade_starts_at().filter(|at| *at > now)
    }
}

impl Default for ScrollbarState {
    fn default() -> Self {
        Self::new()
    }
}

/// The scrollbar element: no layout space, no hitbox (the content under
/// it keeps every click), a mouse-move listener for the track hover.
struct Scrollbar {
    id: ElementId,
    metrics: Box<dyn Fn() -> (f32, f32)>,
    color: Hsla,
    reduce_motion: bool,
}

impl Scrollbar {
    fn new(id: ElementId, metrics: impl Fn() -> (f32, f32) + 'static, cx: &App) -> Self {
        Self {
            id,
            metrics: Box::new(metrics),
            color: Theme::get(cx).text_faint.opacity(0.45),
            reduce_motion: motion::prefs(cx).reduce_motion,
        }
    }
}

impl gpui::Element for Scrollbar {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style {
            position: gpui::Position::Absolute,
            ..Style::default()
        };
        style.inset.top = px(0.).into();
        style.inset.right = px(0.).into();
        style.inset.bottom = px(0.).into();
        style.size.width = px(TRACK_WIDTH).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(id) = id else { return };
        let now = motion::now(cx);
        let (scrolled, max_scroll) = (self.metrics)();
        let geometry = thumb_geometry(f32::from(bounds.size.height) - 4., scrolled, max_scroll);
        let reduce_motion = self.reduce_motion;
        let color = self.color;
        window.with_element_state::<ScrollbarState, _>(id, |state, window| {
            let mut state = state.unwrap_or_default();
            let opacity = state.observe(scrolled, now, reduce_motion);

            // Hover over the track shows it too. No hitbox: this listener
            // sees every move and takes none of them.
            if geometry.is_some() {
                let hovered = state.hovered.clone();
                let view = window.current_view();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
                    if !phase.bubble() {
                        return;
                    }
                    let inside = bounds.contains(&event.position);
                    if inside != hovered.get() {
                        hovered.set(inside);
                        cx.notify(view);
                    }
                });
            } else {
                state.hovered.set(false);
            }

            if let Some((top, height)) = geometry
                && opacity > 0.001
            {
                let thumb = Bounds::new(
                    point(
                        bounds.right() - px(THUMB_WIDTH + 2.),
                        bounds.top() + px(2. + top),
                    ),
                    size(px(THUMB_WIDTH), px(height)),
                );
                window.paint_quad(
                    fill(thumb, color.opacity(opacity)).corner_radii(px(THUMB_WIDTH / 2.)),
                );
                #[cfg(test)]
                THUMBS_PAINTED.with(|count| count.set(count.get() + 1));
            }

            if state.animating(now) {
                window.request_animation_frame();
            } else if let Some(fade_at) = state.fade_starts_at(now)
                && !state.wake_pending.get()
            {
                // Held: one wake-up when the fade should start, not a frame
                // loop. A later poke moves the fade; the wake-up then finds
                // it still held and books the next one.
                state.wake_pending.set(true);
                let pending = state.wake_pending.clone();
                let view = window.current_view();
                let delay = fade_at.saturating_duration_since(now);
                window
                    .spawn(cx, async move |cx| {
                        cx.background_executor().timer(delay).await;
                        pending.set(false);
                        cx.update(|_, cx| cx.notify(view)).ok();
                    })
                    .detach();
            }
            ((), state)
        });
    }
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
        let bar_id = ElementId::NamedChild(Arc::new(self.id.clone()), "scrollbar".into());
        let handle = self.handle.clone();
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
            .child(Scrollbar::new(
                bar_id,
                move || {
                    (
                        -f32::from(handle.offset().y),
                        f32::from(handle.max_offset().y),
                    )
                },
                cx,
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;
    use gpui::{Context, Render, TestAppContext, VisualTestContext};
    use std::time::Duration;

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

    #[test]
    fn idle_scrollbars_are_invisible_and_scrolling_shows_them_briefly() {
        let start = Instant::now();
        let mut state = ScrollbarState::new();
        // Opening scrolled is not scrolling.
        assert_eq!(state.observe(120., start, false), 0.);
        assert!(!state.animating(start));
        assert_eq!(state.fade_starts_at(start), None, "nothing to wake up for");
        // A scroll: fades in, holds without frames, fades out.
        let t = start + Duration::from_millis(16);
        assert_eq!(state.observe(160., t, false), 0., "fade-in starts at 0");
        assert!(state.animating(t));
        let held = t + Duration::from_millis(400);
        assert_eq!(state.observe(160., held, false), 1.);
        assert!(!state.animating(held), "no frames while held");
        assert_eq!(
            state.fade_starts_at(held),
            Some(t + Duration::from_millis(900))
        );
        let fading = t + Duration::from_millis(1000);
        let alpha = state.observe(160., fading, false);
        assert!(alpha > 0. && alpha < 1.);
        assert!(state.animating(fading));
        let gone = t + Duration::from_secs(2);
        assert_eq!(state.observe(160., gone, false), 0.);
        assert!(!state.animating(gone));
        // Hovering the track brings it back (fading in) and keeps it up.
        state.hovered.set(true);
        state.observe(160., gone, false);
        assert!(state.observe(160., gone + Duration::from_millis(200), false) > 0.99);
        // Held without frames; the one wake-up at the end of the hold finds
        // the pointer still there and keeps it up.
        let wake = state
            .fade_starts_at(gone + Duration::from_millis(200))
            .unwrap();
        assert!(state.observe(160., wake, false) > 0.99);
        assert!(state.observe(160., wake + Duration::from_millis(900), false) > 0.99);
        state.hovered.set(false);
        // Reduce Motion: instant on, instant off.
        let mut still = ScrollbarState::new();
        still.observe(0., start, true);
        assert_eq!(still.observe(10., start, true), 1.);
        assert!(!still.animating(start));
        assert_eq!(
            still.observe(10., start + Duration::from_millis(950), true),
            0.
        );
    }

    struct Scroller {
        handle: ScrollHandle,
    }

    impl Render for Scroller {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().flex().flex_col().child(
                ScrollArea::new("test-scroll", &self.handle)
                    .child(div().h(px(4000.)).w_full().flex_none()),
            )
        }
    }

    /// Redraw the window and count the thumbs that frame painted.
    fn thumbs_in_next_draw(cx: &mut VisualTestContext) -> usize {
        THUMBS_PAINTED.with(|count| count.set(0));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        THUMBS_PAINTED.with(Cell::get)
    }

    #[gpui::test]
    fn an_idle_scrollbar_paints_nothing_and_needs_no_frames(cx: &mut TestAppContext) {
        cx.update(|cx| Theme::install(Theme::dark(), cx));
        let handle = ScrollHandle::new();
        let (_view, cx) = cx.add_window_view(|_, _| Scroller {
            handle: handle.clone(),
        });
        cx.run_until_parked();
        assert_eq!(
            thumbs_in_next_draw(cx),
            0,
            "an idle scrollbar paints nothing"
        );
        // Nothing animates at rest: no next-frame callbacks are pending.
        let pending = cx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(pending, 0, "an idle window asks for no frames");

        // Scroll: it fades in (frames while it does), then holds.
        handle.set_offset(point(px(0.), px(-300.)));
        assert_eq!(thumbs_in_next_draw(cx), 0, "fade-in starts transparent");
        cx.executor().advance_clock(Duration::from_millis(60));
        assert!(
            cx.update(|window, cx| window.simulate_next_frame(cx)) > 0,
            "frames while fading in"
        );
        cx.executor().advance_clock(Duration::from_millis(200));
        assert_eq!(
            thumbs_in_next_draw(cx),
            1,
            "the thumb shows after scrolling"
        );
        // Deliver the frame the fade-in asked for; once it is fully in,
        // nothing asks for another while it is held.
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
        let pending = cx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(pending, 0, "no frame loop while it is held");

        // The single wake-up starts the fade; a second later it is gone
        // and the window stops asking for frames.
        cx.executor().advance_clock(Duration::from_millis(800));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(2));
        assert_eq!(thumbs_in_next_draw(cx), 0, "hidden again when idle");
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
        let pending = cx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(pending, 0, "and idle again");
    }
}
