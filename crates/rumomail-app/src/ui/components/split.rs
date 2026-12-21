//! Two panes side by side with a draggable divider.
//!
//! ```text
//! // In the view: one state per divider, created once.
//! let sidebar_split = cx.new(|_| SplitState::new(px(224.), px(160.), px(360.)));
//!
//! // In render: the `Start` pane has the fixed width, the other one flexes.
//! SplitPane::new("sidebar-split", &self.sidebar_split, FixedSide::Start, sidebar, rest)
//! ```
//!
//! Nest `SplitPane`s for more than two panes. Observe the `SplitState` to
//! persist the size (the shell saves them to `ui-state.json`).
//!
//! The fixed pane can slide in and out ([`SplitPane::reveal`], driven by a
//! [`PaneSlide`](crate::ui::components::motion::slide::PaneSlide)): its
//! column narrows to a part of its width while its content stays laid out
//! at full width, moves with the edge and is clipped.

use crate::theme::Theme;
use crate::ui::components::motion::{
    self,
    slide::{EdgeLight, Side, SlideFrame, edge_effects},
};
use gpui::{
    AnyElement, App, Context, CursorStyle, ElementId, Entity, EntityId, IntoElement, Pixels,
    Render, RenderOnce, Window, div, prelude::*, px,
};

/// Which pane keeps a fixed size while the other takes the remaining space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixedSide {
    /// The first (left) pane is `size` wide.
    Start,
    /// The second (right) pane is `size` wide.
    End,
}

/// Size of the fixed pane, with limits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SplitState {
    size: Pixels,
    min: Pixels,
    max: Pixels,
}

impl SplitState {
    pub fn new(size: Pixels, min: Pixels, max: Pixels) -> Self {
        let mut state = Self { size, min, max };
        state.set_size(size);
        state
    }
    pub fn size(&self) -> Pixels {
        self.size
    }
    /// Set the size, clamped to the limits. Returns whether it changed.
    pub fn set_size(&mut self, size: Pixels) -> bool {
        let clamped = size.clamp(self.min, self.max.max(self.min));
        let changed = clamped != self.size;
        self.size = clamped;
        changed
    }
}

/// Drag payload identifying which divider is being dragged.
#[derive(Clone, Copy)]
struct SplitDrag(EntityId);

/// GPUI wants a view to draw under the cursor while dragging; we draw nothing.
struct DragGhost;

impl Render for DragGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

#[derive(IntoElement)]
pub struct SplitPane {
    id: ElementId,
    state: Entity<SplitState>,
    fixed: FixedSide,
    first: AnyElement,
    second: AnyElement,
    /// The fixed pane is sliding (or fading) in or out.
    reveal: Option<SlideFrame>,
    /// Names the fixed pane's column for tests (`debug_bounds`).
    fixed_selector: Option<&'static str>,
}

impl SplitPane {
    pub fn new(
        id: impl Into<ElementId>,
        state: &Entity<SplitState>,
        fixed: FixedSide,
        first: impl IntoElement,
        second: impl IntoElement,
    ) -> Self {
        Self {
            id: id.into(),
            state: state.clone(),
            fixed,
            first: first.into_any_element(),
            second: second.into_any_element(),
            reveal: None,
            fixed_selector: None,
        }
    }

    /// Draw the fixed pane at this point of a slide (`None`: at rest).
    /// While it slides the divider cannot be dragged, and a pane on its way
    /// out takes no clicks.
    pub fn reveal(mut self, frame: Option<SlideFrame>) -> Self {
        self.reveal = frame;
        self
    }

    /// Name the fixed pane's column for window tests.
    pub fn fixed_selector(mut self, selector: &'static str) -> Self {
        self.fixed_selector = Some(selector);
        self
    }
}

impl RenderOnce for SplitPane {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let (border, accent) = (theme.border, theme.border_focused);
        // The line is drawn on an opaque base: with a blurred window a
        // translucent hairline alone would be a see-through seam.
        let base = theme.background;
        let size = self.state.read(cx).size();
        let fixed = self.fixed;
        let state = self.state.clone();
        let state_id = self.state.entity_id();

        let reveal = self.reveal;
        let selector = self.fixed_selector;
        let side = match fixed {
            FixedSide::Start => Side::Start,
            FixedSide::End => Side::End,
        };
        let fixed_pane = |child: AnyElement| {
            let column = div()
                .flex_none()
                .h_full()
                .when_some(selector, |el, selector| {
                    el.debug_selector(move || selector.to_owned())
                });
            match reveal {
                None => column.w(size).child(child),
                // Laid out at its full width, moved with the edge, clipped
                // by the column.
                Some(frame) => column
                    .relative()
                    .w(size * frame.progress)
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(frame.content_offset(side, size))
                            .w(size)
                            .opacity(frame.opacity)
                            .child(child),
                    )
                    .when(!frame.opening, |el| {
                        el.child(div().absolute().top_0().left_0().size_full().occlude())
                    }),
            }
        };
        let flex_pane = |child: AnyElement| div().flex_1().min_w_0().h_full().child(child);
        let (first, second) = match fixed {
            FixedSide::Start => (fixed_pane(self.first), flex_pane(self.second)),
            FixedSide::End => (flex_pane(self.first), fixed_pane(self.second)),
        };

        // A 1 px line with a 7 px grab area centred on it (none while the
        // pane slides).
        let divider = div()
            .relative()
            .flex_none()
            .h_full()
            .w(px(1.))
            .bg(base)
            .child(div().size_full().bg(border))
            .when(reveal.is_none(), |el| {
                el.child(
                    div()
                        .id("split-handle")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(-3.))
                        .w(px(7.))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .hover(move |style| style.bg(accent.opacity(0.35)))
                        .active(move |style| style.bg(accent.opacity(0.6)))
                        .on_drag(SplitDrag(state_id), |_, _, _, cx| cx.new(|_| DragGhost)),
                )
            });
        let effects = reveal
            .map(|frame| edge_effects(side, frame, size, EdgeLight::of(theme, motion::prefs(cx))));

        div()
            .id(self.id)
            .flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .on_drag_move::<SplitDrag>(move |event, _window, cx| {
                if event.drag(cx).0 != state_id {
                    return;
                }
                let x = event.event.position.x;
                let size = match fixed {
                    FixedSide::Start => x - event.bounds.left(),
                    FixedSide::End => event.bounds.right() - x,
                };
                state.update(cx, |state, cx| {
                    if state.set_size(size) {
                        cx.notify();
                    }
                });
            })
            .relative()
            .child(first)
            .child(divider)
            .child(second)
            .children(effects)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_is_clamped_to_limits() {
        let mut state = SplitState::new(px(500.), px(160.), px(360.));
        assert_eq!(state.size(), px(360.), "initial size is clamped too");
        assert!(state.set_size(px(100.)));
        assert_eq!(state.size(), px(160.));
        assert!(!state.set_size(px(20.)), "already at the minimum");
        assert!(state.set_size(px(240.)));
        assert_eq!(state.size(), px(240.));
        // Inverted limits must not panic.
        let state = SplitState::new(px(50.), px(200.), px(100.));
        assert_eq!(state.size(), px(200.));
    }
}
