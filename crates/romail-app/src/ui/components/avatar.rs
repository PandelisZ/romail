//! A round initials bubble: `Avatar::new("Ada Lovelace")`.

use crate::theme::{Theme, radius};
use gpui::{
    App, FontWeight, Hsla, IntoElement, Pixels, RenderOnce, SharedString, Window, div, prelude::*,
    px,
};

#[derive(IntoElement)]
pub struct Avatar {
    name: SharedString,
    size: Pixels,
    color: Option<Hsla>,
}

impl Avatar {
    /// `name` is a display name or an e-mail address.
    pub fn new(name: impl Into<SharedString>) -> Self {
        Self {
            name: name.into(),
            size: px(28.),
            color: None,
        }
    }
    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }
    /// Fixed colour (account avatars); otherwise derived from the name.
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

/// Up to two initials: first letters of the first and last word, or the first
/// letter of an e-mail's local part.
pub fn initials(name: &str) -> String {
    let name = name.split('@').next().unwrap_or(name);
    let mut words = name
        .split(|c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-' | '"' | '\''))
        .filter(|w| w.chars().next().is_some_and(char::is_alphanumeric));
    let first = words.next();
    let last = words.next_back();
    let letter = |w: Option<&str>| w.and_then(|w| w.chars().next());
    let mut out = String::new();
    out.extend(letter(first).into_iter().flat_map(char::to_uppercase));
    out.extend(letter(last).into_iter().flat_map(char::to_uppercase));
    if out.is_empty() {
        out.push('?');
    }
    out
}

/// Stable palette slot for a name (FNV-1a), so a sender keeps their colour.
pub fn color_slot(name: &str, slots: usize) -> usize {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in name.trim().to_lowercase().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash as usize % slots.max(1)
}

impl RenderOnce for Avatar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let color = self.color.unwrap_or_else(|| {
            theme.account_colors[color_slot(&self.name, theme.account_colors.len())]
        });
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(self.size)
            .rounded(radius::FULL)
            .bg(color.opacity(if theme.dark { 0.24 } else { 0.16 }))
            .text_color(if theme.dark {
                // Lifted towards white so the initials read on the tint.
                gpui::Hsla {
                    l: (color.l + 0.16).min(0.92),
                    ..color
                }
            } else {
                color
            })
            .font_family(theme.font_ui.clone())
            .text_size(self.size * 0.4)
            .font_weight(FontWeight::SEMIBOLD)
            .child(SharedString::from(initials(&self.name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_from_names_and_addresses() {
        assert_eq!(initials("Ada Lovelace"), "AL");
        assert_eq!(initials("grace"), "G");
        assert_eq!(initials("Jean-Luc Picard"), "JP");
        assert_eq!(initials("linus.torvalds@example.com"), "LT");
        assert_eq!(initials("  "), "?");
        assert_eq!(initials("\"Quoted Name\""), "QN");
        assert_eq!(initials("émile zola"), "ÉZ");
    }

    #[test]
    fn colour_slots_are_stable_and_case_insensitive() {
        assert_eq!(color_slot("Ada", 8), color_slot("ada ", 8));
        assert!(color_slot("anything", 8) < 8);
        assert_eq!(color_slot("x", 0), 0);
        let distinct: std::collections::HashSet<_> = ["a", "b", "c", "d", "e", "f", "g", "h", "i"]
            .iter()
            .map(|n| color_slot(n, 8))
            .collect();
        assert!(distinct.len() > 3, "names should spread over the palette");
    }
}
