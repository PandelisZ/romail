//! Small pills: [`Badge`] for counts and states, [`Chip`] for labels.
//!
//! ```text
//! Badge::new("12").tone(BadgeTone::Accent)
//! Chip::new("Work").color(label_colour)
//! ```

use super::{ClickHandler, Icon, IconName};
use crate::theme::{Theme, radius, space, text};
use gpui::{
    App, ClickEvent, ElementId, FontWeight, Hsla, IntoElement, RenderOnce, SharedString, Window,
    div, prelude::*, px,
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum BadgeTone {
    #[default]
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
}

#[derive(IntoElement)]
pub struct Badge {
    label: SharedString,
    tone: BadgeTone,
}

impl Badge {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            tone: BadgeTone::default(),
        }
    }
    pub fn tone(mut self, tone: BadgeTone) -> Self {
        self.tone = tone;
        self
    }
    /// A count; values above 999 render as `999+`.
    pub fn count(count: u32) -> Self {
        Self::new(format_count(count))
    }
}

pub fn format_count(count: u32) -> String {
    if count > 999 {
        "999+".to_owned()
    } else {
        count.to_string()
    }
}

impl RenderOnce for Badge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let (fg, bg) = match self.tone {
            BadgeTone::Neutral => (theme.text_muted, theme.surface_active),
            BadgeTone::Accent => (theme.accent_text, theme.accent_subtle),
            BadgeTone::Success => (theme.success, theme.success.opacity(0.15)),
            BadgeTone::Warning => (theme.warning, theme.warning.opacity(0.15)),
            BadgeTone::Danger => (theme.danger, theme.danger.opacity(0.15)),
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .h(px(16.))
            .min_w(px(16.))
            .px(px(5.))
            .rounded(radius::FULL)
            .bg(bg)
            .text_color(fg)
            .font_family(theme.font_ui.clone())
            .text_size(text::XS)
            .line_height(px(14.))
            .font_weight(FontWeight::MEDIUM)
            .child(self.label)
    }
}

/// A label pill with a colour dot and an optional remove button.
#[derive(IntoElement)]
pub struct Chip {
    label: SharedString,
    color: Option<Hsla>,
    remove: Option<(ElementId, ClickHandler)>,
}

impl Chip {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            color: None,
            remove: None,
        }
    }
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
    /// Show an `×` that calls `handler` (recipient chips, applied labels).
    pub fn on_remove(
        mut self,
        id: impl Into<ElementId>,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.remove = Some((id.into(), Box::new(handler)));
        self
    }
}

impl RenderOnce for Chip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let hover = theme.surface_active;
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(space::S1)
            .h(px(18.))
            .px(space::S1_5)
            .rounded(radius::CHIP)
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface_hover)
            .text_color(theme.text_muted)
            .font_family(theme.font_ui.clone())
            .text_size(text::XS)
            .line_height(px(14.))
            .when_some(self.color, |el, color| {
                el.child(div().size(px(6.)).rounded(radius::FULL).bg(color))
            })
            .child(self.label.clone())
            .when_some(self.remove, |el, (id, handler)| {
                el.child(
                    div()
                        .id(id)
                        .role(gpui::Role::Button)
                        .aria_label(format!("Remove {}", self.label))
                        .rounded(radius::SM)
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .on_click(move |event, window, cx| handler(event, window, cx))
                        .child(Icon::new(IconName::Close).size(px(10.))),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_are_capped() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1000), "999+");
    }
}
