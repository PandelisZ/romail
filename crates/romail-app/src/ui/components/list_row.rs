//! A selectable row: the building block for the sidebar, menus, pickers and
//! palette results.
//!
//! ```text
//! ListRow::new(("label", ix))
//!     .selected(ix == self.cursor)
//!     .pane_focused(focused)
//!     .leading(Icon::new(IconName::Inbox))
//!     .child("Inbox")
//!     .trailing(Badge::count(3))
//!     .on_click(cx.listener(move |this, _, window, cx| this.activate(ix, window, cx)))
//! ```
//!
//! For `uniform_list` rows every row must have the same height: keep the
//! default or set one explicit `.height(..)` for all rows.

use super::ClickHandler;
use crate::theme::{Theme, radius, space, text};
use gpui::{
    AnyElement, App, ClickEvent, ElementId, IntoElement, Pixels, RenderOnce, Window, div,
    prelude::*,
};
use smallvec::SmallVec;

#[derive(IntoElement)]
pub struct ListRow {
    id: ElementId,
    selected: bool,
    pane_focused: bool,
    disabled: bool,
    inset: bool,
    height: Option<Pixels>,
    indent: Option<Pixels>,
    leading: Option<AnyElement>,
    trailing: Option<AnyElement>,
    children: SmallVec<[AnyElement; 2]>,
    on_click: Option<ClickHandler>,
}

impl ListRow {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            selected: false,
            pane_focused: true,
            disabled: false,
            inset: true,
            height: None,
            indent: None,
            leading: None,
            trailing: None,
            children: SmallVec::new(),
            on_click: None,
        }
    }

    /// The keyboard cursor is on this row.
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
    /// Whether the owning pane has keyboard focus: the selection is drawn
    /// strong when it does and muted when it does not.
    pub fn pane_focused(mut self, focused: bool) -> Self {
        self.pane_focused = focused;
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
    /// Edge-to-edge rows without rounded corners (full-bleed lists).
    pub fn flush(mut self) -> Self {
        self.inset = false;
        self
    }
    pub fn height(mut self, height: Pixels) -> Self {
        self.height = Some(height);
        self
    }
    /// Extra left padding (nested labels).
    pub fn indent(mut self, indent: Pixels) -> Self {
        self.indent = Some(indent);
        self
    }
    pub fn leading(mut self, element: impl IntoElement) -> Self {
        self.leading = Some(element.into_any_element());
        self
    }
    pub fn trailing(mut self, element: impl IntoElement) -> Self {
        self.trailing = Some(element.into_any_element());
        self
    }
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl ParentElement for ListRow {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for ListRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let selection = if self.pane_focused {
            theme.selection
        } else {
            theme.selection_inactive
        };
        let hover = theme.surface_hover;
        let disabled = self.disabled;
        let selected = self.selected;
        div()
            .id(self.id)
            .flex()
            .flex_none()
            .items_center()
            .gap(space::S2)
            .w_full()
            .h(self.height.unwrap_or(theme.compact_row_height))
            .px(space::S2)
            .when_some(self.indent, |el, indent| el.pl(space::S2 + indent))
            .when(self.inset, |el| el.rounded(radius::MD))
            .font_family(theme.font_ui.clone())
            .text_size(text::BASE)
            .text_color(if selected {
                theme.text
            } else {
                theme.text_muted
            })
            .when(selected, |el| el.bg(selection))
            .when(disabled, |el| el.opacity(0.45))
            .when(!selected && !disabled, |el| {
                el.hover(move |style| style.bg(hover))
            })
            .when_some(self.on_click.filter(|_| !disabled), |el, handler| {
                el.cursor_pointer()
                    .on_click(move |event, window, cx| handler(event, window, cx))
            })
            .when_some(self.leading, |el, leading| {
                el.child(div().flex().flex_none().items_center().child(leading))
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(space::S2)
                    .overflow_hidden()
                    .children(self.children),
            )
            .when_some(self.trailing, |el, trailing| {
                el.child(div().flex().flex_none().items_center().child(trailing))
            })
    }
}
