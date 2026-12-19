//! Colours for account tags, labels and shared labels.
//!
//! Colours cross crate boundaries (SQLite, Gmail JSON, the widget snapshot,
//! MCP results) as lower-case `#rrggbb` strings. The app converts them to its
//! own colour type when painting.

use crate::model::LabelColor;

/// Colours offered by the account-tag picker, in order. A new account whose
/// `Account::color` is `None` is painted with
/// `ACCOUNT_COLORS[color_index % ACCOUNT_COLORS.len()]`.
///
/// A17: no two entries are near-duplicates (CIELAB ΔE ≥ 15; slot 10 was
/// `#3c78d8`, ΔE 5 from slot 0, and is now navy).
pub const ACCOUNT_COLORS: [&str; 12] = [
    "#4a86e8", "#16a766", "#fb4c2f", "#a479e2", "#ffad47", "#2da2bb", "#f691b3", "#653e9b",
    "#0b804b", "#cc3a21", "#1c4587", "#aa8831",
];

/// Parse `#rgb`, `#rrggbb`, `rgb` or `rrggbb` (any case, surrounding
/// whitespace ignored) into components.
pub fn parse_hex(input: &str) -> Option<(u8, u8, u8)> {
    let s = input.trim();
    let s = s.strip_prefix('#').unwrap_or(s);
    if !s.is_ascii() {
        return None;
    }
    let digit = |i: usize| u8::from_str_radix(&s[i..i + 1], 16).ok();
    match s.len() {
        3 => Some((digit(0)? * 17, digit(1)? * 17, digit(2)? * 17)),
        6 => {
            let pair = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).ok();
            Some((pair(0)?, pair(2)?, pair(4)?))
        }
        _ => None,
    }
}

/// Canonical form (`#rrggbb`, lower case) of a user-typed or server-sent
/// colour; `None` if it is not a colour.
pub fn normalize_hex(input: &str) -> Option<String> {
    parse_hex(input).map(|(r, g, b)| format!("#{r:02x}{g:02x}{b:02x}"))
}

/// Black or white, whichever reads better on `background` (WCAG relative
/// luminance). Falls back to black for unparsable input.
pub fn contrast_text(background: &str) -> &'static str {
    let Some((r, g, b)) = parse_hex(background) else {
        return "#000000";
    };
    let channel = |c: u8| {
        let c = f64::from(c) / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
    if luminance > 0.179 {
        "#000000"
    } else {
        "#ffffff"
    }
}

/// The colour an account is painted with: its own colour if set and valid,
/// otherwise its palette slot.
pub fn account_color(color: Option<&str>, color_index: u8) -> String {
    color
        .and_then(normalize_hex)
        .unwrap_or_else(|| ACCOUNT_COLORS[usize::from(color_index) % ACCOUNT_COLORS.len()].into())
}

impl LabelColor {
    /// A colour pair from a background alone, with a readable text colour.
    /// `None` if `background` is not a colour.
    pub fn from_background(background: &str) -> Option<LabelColor> {
        let background = normalize_hex(background)?;
        let text = contrast_text(&background).to_owned();
        Some(LabelColor { background, text })
    }

    /// Both components in canonical form; `None` if either is not a colour.
    pub fn normalized(&self) -> Option<LabelColor> {
        Some(LabelColor {
            background: normalize_hex(&self.background)?,
            text: normalize_hex(&self.text)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_parsing_and_normalisation() {
        assert_eq!(parse_hex("#FfAd47"), Some((0xff, 0xad, 0x47)));
        assert_eq!(normalize_hex(" fa0 ").as_deref(), Some("#ffaa00"));
        assert_eq!(normalize_hex("#16A766").as_deref(), Some("#16a766"));
        for bad in [
            "", "#", "#12", "#12345", "#1234567", "#gggggg", "#ééé", "red",
        ] {
            assert_eq!(normalize_hex(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn contrast_picks_readable_text() {
        assert_eq!(contrast_text("#ffffff"), "#000000");
        assert_eq!(contrast_text("#fad165"), "#000000");
        assert_eq!(contrast_text("#000000"), "#ffffff");
        assert_eq!(contrast_text("#1c4587"), "#ffffff");
        assert_eq!(contrast_text("nonsense"), "#000000");
    }

    #[test]
    fn account_colour_falls_back_to_palette() {
        assert_eq!(account_color(Some("#ABCDEF"), 3), "#abcdef");
        assert_eq!(account_color(None, 1), ACCOUNT_COLORS[1]);
        assert_eq!(account_color(Some("junk"), 13), ACCOUNT_COLORS[1]);
        for c in ACCOUNT_COLORS {
            assert_eq!(normalize_hex(c).as_deref(), Some(c));
        }
    }

    #[test]
    fn label_colour_helpers() {
        let c = LabelColor::from_background("#0B804B").unwrap();
        assert_eq!(c.background, "#0b804b");
        assert_eq!(c.text, "#ffffff");
        assert_eq!(LabelColor::from_background("x"), None);
        let raw = LabelColor {
            background: "#FFF".into(),
            text: "000".into(),
        };
        assert_eq!(
            raw.normalized().unwrap(),
            LabelColor {
                background: "#ffffff".into(),
                text: "#000000".into()
            }
        );
    }
}
