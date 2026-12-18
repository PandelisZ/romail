//! The overlay layer: modals and popovers.
//!
//! **Modal** (palette, search, settings, help): the shell owns which overlay
//! is open and renders it through [`modal_layer`]; an overlay view just
//! returns a [`ModalFrame`] from `render` and emits `gpui::DismissEvent` when
//! it wants to close (see `UI_GUIDE.md`, "Adding an overlay").
//!
//! **Popover** (menus, pickers anchored to a button): render
//! `popover(Anchor::TopLeft, popover_panel(cx).child(..))` as a *child of the
//! trigger element*; it floats above everything via `deferred`. Close it from
//! `.on_mouse_down_out(..)` on the panel and on `Cancel`.

use crate::keymap::context;
use crate::theme::{Theme, radius, space, text};
use gpui::{
    Anchor, AnyElement, App, Deferred, Div, FontWeight, IntoElement, MouseButton, Pixels,
    RenderOnce, SharedString, Window, anchored, deferred, div, prelude::*, px,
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

/// Full-window scrim with `content` on top. Clicking the scrim calls
/// `on_dismiss`; clicks inside the content never reach it. Everything under
/// the layer is blocked from the mouse.
///
/// Paint priority 1: above panes, below toasts (priority 2).
pub fn modal_layer(
    placement: ModalPlacement,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
    content: impl IntoElement,
    cx: &App,
) -> Deferred {
    let theme = Theme::get(cx);
    deferred(
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .map(|el| match placement {
                ModalPlacement::Center => el.justify_center(),
                ModalPlacement::Top => el.pt(px(96.)),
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
                    .min_h_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(content),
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
    padded: bool,
    header: Option<AnyElement>,
    footer: Option<AnyElement>,
    children: SmallVec<[AnyElement; 2]>,
}

impl ModalFrame {
    pub fn new() -> Self {
        Self {
            title: None,
            width: px(560.),
            max_height: None,
            padded: true,
            header: None,
            footer: None,
            children: SmallVec::new(),
        }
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
    /// No body padding (lists that run edge to edge).
    pub fn flush(mut self) -> Self {
        self.padded = false;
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
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        div()
            .key_context(context::MODAL)
            .flex()
            .flex_col()
            .w(self.width)
            .max_w_full()
            .min_h_0()
            .when_some(self.max_height, |el, h| el.max_h(h))
            .overflow_hidden()
            .rounded(radius::XL)
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.elevated)
            .shadow(theme.shadow_modal())
            .font_family(theme.font_ui.clone())
            .text_size(text::BASE)
            .text_color(theme.text)
            .when_some(self.header, |el, header| {
                el.child(
                    div()
                        .flex_none()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(header),
                )
            })
            .when_some(self.title, |el, title| {
                el.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(40.))
                        .px(space::S4)
                        .border_b_1()
                        .border_color(theme.border)
                        .text_size(text::BASE)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .when(self.padded, |el| el.p(space::S4).gap(space::S3))
                    .children(self.children),
            )
            .when_some(self.footer, |el, footer| {
                el.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_end()
                        .gap(space::S2)
                        .min_h(px(40.))
                        .px(space::S3)
                        .py(space::S1_5)
                        .border_t_1()
                        .border_color(theme.border)
                        .bg(theme.surface_hover)
                        .child(footer),
                )
            })
    }
}

/// The surface of a popover/menu: elevated, bordered, shadowed. Add children
/// (typically `ListRow`s) and `.on_mouse_down_out(..)` to close it.
pub fn popover_panel(cx: &App) -> Div {
    let theme = Theme::get(cx);
    div()
        .flex()
        .flex_col()
        .p(space::S1)
        .min_w(px(180.))
        .rounded(radius::LG)
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.elevated)
        .shadow(theme.shadow_popover())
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
