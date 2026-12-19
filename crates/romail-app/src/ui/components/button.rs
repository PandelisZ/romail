//! Buttons.
//!
//! ```text
//! Button::new("send", "Send").primary().key("⌘↵").action(Box::new(Send))
//! Button::new("cancel", "Cancel").on_click(cx.listener(|this, _, window, cx| ..))
//! IconButton::new("archive", IconName::Archive).tooltip("Archive", Some("e")).action(Box::new(Archive))
//! ```
//!
//! `.action(..)` dispatches a keymap action through the focused element, so a
//! button behaves exactly like its shortcut. Clicking a button never moves
//! keyboard focus.

use super::{ClickHandler, Icon, IconName, KeyHint, tooltip};
use crate::theme::{Theme, radius, space, text};
use gpui::{
    Action, App, ClickEvent, ElementId, FontWeight, IntoElement, RenderOnce, Role, SharedString,
    Window, div, prelude::*, px,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonStyle {
    /// Filled with the accent colour: the one main action of a surface.
    Primary,
    /// Bordered, neutral.
    #[default]
    Secondary,
    /// No chrome until hovered: toolbars and dense rows.
    Ghost,
    /// Destructive.
    Danger,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonSize {
    /// 22 px tall.
    Small,
    /// 28 px tall (`Theme::control_height`).
    #[default]
    Medium,
}

#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    icon: Option<IconName>,
    style: ButtonStyle,
    size: ButtonSize,
    key: Option<SharedString>,
    tooltip: Option<(SharedString, Option<SharedString>)>,
    disabled: bool,
    selected: bool,
    full_width: bool,
    on_click: Option<ClickHandler>,
    action: Option<Box<dyn Action>>,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            style: ButtonStyle::default(),
            size: ButtonSize::default(),
            key: None,
            tooltip: None,
            disabled: false,
            selected: false,
            full_width: false,
            on_click: None,
            action: None,
        }
    }

    pub fn style(mut self, style: ButtonStyle) -> Self {
        self.style = style;
        self
    }
    pub fn primary(self) -> Self {
        self.style(ButtonStyle::Primary)
    }
    pub fn ghost(self) -> Self {
        self.style(ButtonStyle::Ghost)
    }
    pub fn danger(self) -> Self {
        self.style(ButtonStyle::Danger)
    }
    pub fn small(mut self) -> Self {
        self.size = ButtonSize::Small;
        self
    }
    /// Leading icon.
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
    /// Trailing shortcut, in display form (`⌘↵`).
    pub fn key(mut self, key: impl Into<SharedString>) -> Self {
        self.key = Some(key.into());
        self
    }
    pub fn tooltip(mut self, label: impl Into<SharedString>, key: Option<&str>) -> Self {
        self.tooltip = Some((label.into(), key.map(|k| k.to_owned().into())));
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
    /// Toggled-on look (segmented controls, active filters).
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
    pub fn full_width(mut self) -> Self {
        self.full_width = true;
        self
    }
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
    /// Dispatch `action` on click (in addition to `on_click`, if both are set).
    pub fn action(mut self, action: Box<dyn Action>) -> Self {
        self.action = Some(action);
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let (bg, fg, border, hover_bg) = match self.style {
            ButtonStyle::Primary => (
                Some(theme.accent_fill),
                theme.text_on_accent,
                None,
                theme.accent_fill_hover,
            ),
            ButtonStyle::Secondary => (
                Some(theme.control_fill),
                theme.text,
                Some(theme.border_strong),
                theme.control_fill_hover,
            ),
            ButtonStyle::Ghost => (None, theme.text_muted, None, theme.surface_hover),
            ButtonStyle::Danger => (
                Some(theme.danger.opacity(0.12)),
                theme.danger,
                Some(theme.danger.opacity(0.40)),
                theme.danger.opacity(0.20),
            ),
        };
        // Filled and bordered buttons are raised: a whisper of shadow and a
        // lit top edge. Ghost buttons stay flat.
        let raised = matches!(self.style, ButtonStyle::Primary | ButtonStyle::Secondary)
            .then(|| theme.shadow_control());
        let selected_bg = theme.accent_subtle;
        let selected_fg = theme.text;
        let selected_border = theme.accent;
        let active_bg = theme.surface_active;
        let (height, pad, icon_size) = match self.size {
            ButtonSize::Small => (px(22.), space::S2, px(13.)),
            ButtonSize::Medium => (theme.control_height, px(10.), px(14.)),
        };
        let is_primary = self.style == ButtonStyle::Primary;
        let disabled = self.disabled;
        let on_click = self.on_click;
        let action = self.action;
        // Read as its label; an icon-only button as its tooltip.
        let name = match (&self.tooltip, self.label.is_empty()) {
            (Some((tooltip, _)), true) => tooltip.clone(),
            _ => self.label.clone(),
        };
        let shortcut = self
            .key
            .clone()
            .or_else(|| self.tooltip.as_ref().and_then(|(_, key)| key.clone()));

        div()
            .id(self.id)
            .role(Role::Button)
            .aria_label(name)
            .aria_disabled(disabled)
            .when_some(shortcut, |el, keys| el.aria_keyshortcuts(keys))
            .when(self.selected, |el| el.aria_selected(true))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .gap(space::S1_5)
            .h(height)
            .px(pad)
            .rounded(radius::MD)
            .font_family(theme.font_ui.clone())
            .text_size(text::SM)
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .when(self.full_width, |el| el.w_full())
            .when_some(bg, |el, bg| el.bg(bg))
            .when_some(border, |el, border| el.border_1().border_color(border))
            .when_some(raised, |el, shadow| el.shadow(shadow))
            .when(self.selected, |el| {
                el.bg(selected_bg)
                    .text_color(selected_fg)
                    .border_color(selected_border)
            })
            .when(disabled, |el| el.opacity(0.45))
            .when(!disabled, |el| {
                el.cursor_pointer()
                    .hover(move |style| style.bg(hover_bg))
                    .when(!is_primary, |el| {
                        el.active(move |style| style.bg(active_bg))
                    })
                    .on_click(move |event, window, cx| {
                        if let Some(handler) = &on_click {
                            handler(event, window, cx);
                        }
                        if let Some(action) = &action {
                            window.dispatch_action(action.boxed_clone(), cx);
                        }
                    })
            })
            .when_some(self.tooltip, |el, (label, key)| {
                el.tooltip(tooltip::text(label, key.as_deref()))
            })
            .when_some(self.icon, |el, icon| {
                el.child(Icon::new(icon).size(icon_size).color(fg))
            })
            .when(!self.label.is_empty(), |el| el.child(self.label))
            .when_some(self.key, |el, key| {
                // On a fill the hint takes the label's colour, dimmed.
                let hint = match self.style {
                    ButtonStyle::Primary | ButtonStyle::Danger => KeyHint::new(key).color(fg),
                    _ => KeyHint::new(key),
                };
                el.child(div().opacity(0.8).child(hint.subtle()))
            })
    }
}

/// A square, icon-only ghost button for toolbars.
#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: IconName,
    tooltip: Option<(SharedString, Option<SharedString>)>,
    disabled: bool,
    selected: bool,
    small: bool,
    color: Option<gpui::Hsla>,
    label: Option<SharedString>,
    on_click: Option<ClickHandler>,
    action: Option<Box<dyn Action>>,
}

impl IconButton {
    pub fn new(id: impl Into<ElementId>, icon: IconName) -> Self {
        Self {
            id: id.into(),
            icon,
            tooltip: None,
            disabled: false,
            selected: false,
            small: false,
            color: None,
            label: None,
            on_click: None,
            action: None,
        }
    }

    /// `key` is in display form (`e`, `⌘K`).
    pub fn tooltip(mut self, label: impl Into<SharedString>, key: Option<&str>) -> Self {
        self.tooltip = Some((label.into(), key.map(|k| k.to_owned().into())));
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
    /// 22 px instead of 28 px.
    pub fn small(mut self) -> Self {
        self.small = true;
        self
    }
    pub fn color(mut self, color: gpui::Hsla) -> Self {
        self.color = Some(color);
        self
    }
    /// The accessible name, when it should differ from the tooltip (or
    /// there is none). Without either, the icon's name is read.
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
    pub fn action(mut self, action: Box<dyn Action>) -> Self {
        self.action = Some(action);
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let (side, icon_size) = if self.small {
            (px(22.), px(14.))
        } else {
            (theme.control_height, px(16.))
        };
        let hover_bg = theme.surface_hover;
        let active_bg = theme.surface_active;
        let color = self.color.unwrap_or(if self.selected {
            theme.text
        } else {
            theme.text_muted
        });
        let hover_fg = theme.text;
        let disabled = self.disabled;
        let on_click = self.on_click;
        let action = self.action;
        let name = self
            .label
            .or_else(|| self.tooltip.as_ref().map(|(label, _)| label.clone()))
            .unwrap_or_else(|| self.icon.spoken().into());
        let shortcut = self.tooltip.as_ref().and_then(|(_, key)| key.clone());
        div()
            .id(self.id)
            .role(Role::Button)
            .aria_label(name)
            .aria_disabled(disabled)
            .when_some(shortcut, |el, keys| el.aria_keyshortcuts(keys))
            .when(self.selected, |el| el.aria_selected(true))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(side)
            .rounded(radius::MD)
            .text_color(color)
            .when(self.selected, |el| el.bg(active_bg))
            .when(disabled, |el| el.opacity(0.4))
            .when(!disabled, |el| {
                el.cursor_pointer()
                    .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
                    .active(move |style| style.bg(active_bg))
                    .on_click(move |event, window, cx| {
                        if let Some(handler) = &on_click {
                            handler(event, window, cx);
                        }
                        if let Some(action) = &action {
                            window.dispatch_action(action.boxed_clone(), cx);
                        }
                    })
            })
            .when_some(self.tooltip, |el, (label, key)| {
                el.tooltip(tooltip::text(label, key.as_deref()))
            })
            .child(Icon::new(self.icon).size(icon_size).color(color))
    }
}
