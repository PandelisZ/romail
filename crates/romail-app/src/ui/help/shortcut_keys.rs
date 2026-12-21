//! `ShortcutKeys` (audit A23): one way to draw a shortcut everywhere it is
//! shown (the `?` overlay, Settings > Shortcuts, palette rows and, through
//! the tooltip owner, tooltips).
//!
//! * a chord is one key cap: `⌘⇧K`, never `⌘` `⇧` `K` in three caps;
//! * the steps of a sequence are separate caps joined by a visible, muted
//!   "then": `g` then `i`;
//! * alternatives are joined by a muted "or": `j` or `↓`.
//!
//! [`parts`] is the layout as data (tested); [`ShortcutKeys`] draws it with
//! the shared [`KeyHint`] cap, centred on one line with fixed cap heights so
//! it lines up with the text beside it (the standing alignment rule).

use crate::keymap;
use crate::theme::{Theme, text};
use crate::ui::components::KeyHint;
use gpui::{App, Hsla, IntoElement, RenderOnce, SharedString, Window, div, prelude::*, px};

/// One piece of a drawn shortcut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyPart {
    /// One key cap (a whole chord), in display form.
    Cap(String),
    /// Between the steps of a sequence.
    Then,
    /// Between alternatives.
    Or,
}

/// The display form of one chord in GPUI syntax (`"cmd-shift-k"` → `⌘⇧K`):
/// the symbols of [`keymap::display_keys`], with the letter of a chord that
/// has a modifier in capitals as macOS writes it. A bare letter stays as
/// typed (`e`, and `E` is `shift-e`).
pub fn chord_display(chord: &str) -> String {
    capitalise_chord(&keymap::display_keys(chord))
}

/// `⌘⇧k` → `⌘⇧K`: the letter of a displayed chord with a modifier in
/// capitals; anything else unchanged.
pub(crate) fn capitalise_chord(shown: &str) -> String {
    const MODIFIERS: [char; 4] = ['⌃', '⌥', '⌘', '⇧'];
    let key = shown.trim_start_matches(MODIFIERS);
    let modifiers = &shown[..shown.len() - key.len()];
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), None) if !modifiers.is_empty() && letter.is_ascii_lowercase() => {
            format!("{modifiers}{}", letter.to_ascii_uppercase())
        }
        _ => shown.to_owned(),
    }
}

/// The pieces for a list of alternatives, each in GPUI syntax with the steps
/// of a sequence space-separated (`["g i"]`, `["j", "down"]`). Empty
/// alternatives are skipped.
pub fn parts<S: AsRef<str>>(alternatives: &[S]) -> Vec<KeyPart> {
    build(alternatives, chord_display)
}

/// [`parts`] for keys already in display form (`"⌘⇧k"`, `"g i"`, as
/// `keymap::display_keys` and the help rows give them).
pub fn parts_from_display<S: AsRef<str>>(alternatives: &[S]) -> Vec<KeyPart> {
    build(alternatives, capitalise_chord)
}

fn build<S: AsRef<str>>(alternatives: &[S], chord: impl Fn(&str) -> String) -> Vec<KeyPart> {
    let mut out = Vec::new();
    for keys in alternatives
        .iter()
        .map(AsRef::as_ref)
        .filter(|k| !k.trim().is_empty())
    {
        if !out.is_empty() {
            out.push(KeyPart::Or);
        }
        for (index, step) in keys.split(' ').filter(|s| !s.is_empty()).enumerate() {
            if index > 0 {
                out.push(KeyPart::Then);
            }
            out.push(KeyPart::Cap(chord(step)));
        }
    }
    out
}

/// The same pieces as plain text for accessible names and tests:
/// `"g then i"`, `"j or ↓"`.
pub fn spoken<S: AsRef<str>>(alternatives: &[S]) -> String {
    parts(alternatives)
        .into_iter()
        .map(|part| match part {
            KeyPart::Cap(cap) => cap,
            KeyPart::Then => "then".to_owned(),
            KeyPart::Or => "or".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A shortcut drawn as caps with "then" and "or" separators.
#[derive(IntoElement)]
pub struct ShortcutKeys {
    parts: Vec<KeyPart>,
    subtle: bool,
    color: Option<Hsla>,
}

impl ShortcutKeys {
    /// From GPUI keystroke syntax; one entry per alternative.
    pub fn new<S: AsRef<str>>(alternatives: &[S]) -> Self {
        Self {
            parts: parts(alternatives),
            subtle: false,
            color: None,
        }
    }

    /// One shortcut (`"cmd-k"`, `"g i"`).
    pub fn keys(keys: &str) -> Self {
        Self::new(&[keys])
    }

    /// From keys already in display form (`"⌘K"`, `"g i"`); one entry per
    /// alternative.
    pub fn display<S: AsRef<str>>(alternatives: &[S]) -> Self {
        Self {
            parts: parts_from_display(alternatives),
            subtle: false,
            color: None,
        }
    }

    /// Faint text instead of caps (dense rows).
    pub fn subtle(mut self) -> Self {
        self.subtle = true;
        self
    }

    /// Text colour on a coloured fill.
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }
}

impl RenderOnce for ShortcutKeys {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let muted = theme.text_faint;
        let separator = |word: &'static str| {
            div()
                .flex_none()
                .h(px(16.))
                .flex()
                .items_center()
                .text_size(text::XS)
                .line_height(px(14.))
                .text_color(muted)
                .child(SharedString::new_static(word))
        };
        let subtle = self.subtle;
        let color = self.color;
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .children(self.parts.into_iter().map(move |part| match part {
                KeyPart::Cap(cap) => {
                    let mut hint = KeyHint::new(cap);
                    if subtle {
                        hint = hint.subtle();
                    }
                    if let Some(color) = color {
                        hint = hint.color(color);
                    }
                    hint.into_any_element()
                }
                KeyPart::Then => separator("then").into_any_element(),
                KeyPart::Or => separator("or").into_any_element(),
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chord_is_one_cap_with_its_letter_in_capitals() {
        assert_eq!(parts(&["cmd-shift-k"]), [KeyPart::Cap("⌘⇧K".into())]);
        assert_eq!(parts(&["cmd-k"]), [KeyPart::Cap("⌘K".into())]);
        assert_eq!(parts(&["cmd-enter"]), [KeyPart::Cap("⌘↵".into())]);
        // A bare letter stays as typed.
        assert_eq!(parts(&["e"]), [KeyPart::Cap("e".into())]);
        assert_eq!(parts(&["shift-e"]), [KeyPart::Cap("⇧E".into())]);
    }

    #[test]
    fn a_sequence_has_a_visible_separator_between_its_steps() {
        assert_eq!(
            parts(&["g i"]),
            [
                KeyPart::Cap("g".into()),
                KeyPart::Then,
                KeyPart::Cap("i".into())
            ]
        );
        assert_eq!(spoken(&["g i"]), "g then i");
        assert_eq!(spoken(&["cmd-k g"]), "⌘K then g");
    }

    #[test]
    fn alternatives_are_joined_by_or() {
        assert_eq!(
            parts(&["j", "down"]),
            [
                KeyPart::Cap("j".into()),
                KeyPart::Or,
                KeyPart::Cap("↓".into())
            ]
        );
        assert_eq!(spoken(&["g i", "cmd-1"]), "g then i or ⌘1");
        assert_eq!(spoken(&["", "x"]), "x");
        // Display-form input (help rows, settings) draws the same way.
        assert_eq!(parts_from_display(&["⌘⇧k"]), parts(&["cmd-shift-k"]));
        assert_eq!(parts_from_display(&["g i", "⌘1"]), parts(&["g i", "cmd-1"]));
        assert!(parts::<&str>(&[]).is_empty());
    }
}
