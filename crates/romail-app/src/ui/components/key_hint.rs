//! Key caps for showing shortcuts: `KeyHint::new("g i")`, `KeyHint::keys("cmd-k")`.

use crate::keymap;
use crate::theme::{Theme, radius, text};
use gpui::{
    App, FontWeight, Hsla, IntoElement, Pixels, RenderOnce, SharedString, Window, div, prelude::*,
    px,
};

/// A row of small key caps, one per keystroke of a sequence.
#[derive(IntoElement)]
pub struct KeyHint {
    /// Already in display form (`⌘K`, `g i`).
    display: SharedString,
    subtle: bool,
    color: Option<Hsla>,
    /// The shortcut-hint badge look, caps this tall.
    badge: Option<Pixels>,
}

impl KeyHint {
    /// `display` is shown as is; keystrokes of a sequence are space-separated.
    pub fn new(display: impl Into<SharedString>) -> Self {
        Self {
            display: display.into(),
            subtle: false,
            color: None,
            badge: None,
        }
    }

    /// From GPUI keystroke syntax (`"cmd-enter"`, `"g i"`), converted with
    /// [`keymap::display_keys`].
    pub fn keys(keys: &str) -> Self {
        Self::new(keymap::display_keys(keys))
    }

    /// No key-cap box, just faint text (for dense rows and status bars).
    pub fn subtle(mut self) -> Self {
        self.subtle = true;
        self
    }

    /// The badge look of [`super::shortcut_hints`]: inverted, raised caps
    /// `height` tall (17 px at rest) that read over any surface.
    pub fn badge(mut self, height: Pixels) -> Self {
        self.badge = Some(height);
        self
    }

    /// Text colour, for hints on a coloured fill (a primary button).
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl RenderOnce for KeyHint {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let subtle = self.subtle;
        let (fg, bg, border) = (theme.text_muted, theme.surface_hover, theme.border);
        let faint = self.color.unwrap_or(theme.text_faint);
        let fg = self.color.unwrap_or(fg);
        let font = theme.font_ui.clone();
        // Inverted (the text colour as the fill) so a badge stands out over
        // light, dark and glass surfaces alike.
        let badge = self
            .badge
            .map(|height| (height, theme.text, theme.elevated, theme.shadow_badge()));
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(3.))
            .children(
                self.display
                    .split(' ')
                    .filter(|k| !k.is_empty())
                    .map(|key| {
                        let cap = div()
                            .flex_none()
                            .font_family(font.clone())
                            .text_size(text::XS)
                            .line_height(px(14.))
                            .child(SharedString::from(key.to_owned()));
                        if let Some((height, fill, ink, shadow)) = &badge {
                            cap.min_w(*height)
                                .h(*height)
                                .px(*height * 0.3)
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(radius::SM)
                                .bg(*fill)
                                .text_color(*ink)
                                .font_weight(FontWeight::SEMIBOLD)
                                .shadow(shadow.clone())
                        } else if subtle {
                            cap.text_color(faint)
                        } else {
                            cap.min_w(px(16.))
                                .h(px(16.))
                                .px(px(4.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(radius::SM)
                                .border_1()
                                .border_color(border)
                                .bg(bg)
                                .text_color(fg)
                        }
                    }),
            )
    }
}
