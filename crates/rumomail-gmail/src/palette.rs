//! Gmail's label colour palette.
//!
//! `users.labels` accepts only a predefined set of values for
//! `color.backgroundColor` and `color.textColor`; anything else is answered
//! with HTTP 400. The table below is the list published in the Gmail API
//! reference for `users.labels` (resource `Label`, field `color`), the same
//! list for both fields. It is checked **before** a colour change is queued,
//! and the mock server enforces the same table, so the rule is tested.

use rumomail_core::color::{normalize_hex, parse_hex};
use rumomail_core::{Error, LabelColor, Result};

/// Every value Gmail accepts for a label's background or text colour.
pub const GMAIL_LABEL_COLORS: [&str; 102] = [
    "#000000", "#434343", "#666666", "#999999", "#cccccc", "#efefef", "#f3f3f3", "#ffffff",
    "#fb4c2f", "#ffad47", "#fad165", "#16a766", "#43d692", "#4a86e8", "#a479e2", "#f691b3",
    "#f6c5be", "#ffe6c7", "#fef1d1", "#b9e4d0", "#c6f3de", "#c9daf8", "#e4d7f5", "#fcdee8",
    "#efa093", "#ffd6a2", "#fce8b3", "#89d3b2", "#a0eac9", "#a4c2f4", "#d0bcf1", "#fbc8d9",
    "#e66550", "#ffbc6b", "#fcda83", "#44b984", "#68dfa9", "#6d9eeb", "#b694e8", "#f7a7c0",
    "#cc3a21", "#eaa041", "#f2c960", "#149e60", "#3dc789", "#3c78d8", "#8e63ce", "#e07798",
    "#ac2b16", "#cf8933", "#d5ae49", "#0b804b", "#2a9c68", "#285bac", "#653e9b", "#b65775",
    "#822111", "#a46a21", "#aa8831", "#076239", "#1a764d", "#1c4587", "#41236d", "#83334c",
    "#464646", "#e7e7e7", "#0d3472", "#b6cff5", "#0d3b44", "#98d7e4", "#3d188e", "#e3d7ff",
    "#711a36", "#fbd3e0", "#8a1c0a", "#f2b2a8", "#7a2e0b", "#ffc8af", "#7a4706", "#ffdeb5",
    "#594c05", "#fbe983", "#684e07", "#fdedc1", "#0b4f30", "#b3efd3", "#04502e", "#a2dcc1",
    "#c2c2c2", "#4986e7", "#2da2bb", "#b99aff", "#994a64", "#f691b2", "#ff7537", "#ffad46",
    "#662e37", "#ebdbde", "#cca6ac", "#094228", "#42d692", "#16a765",
];

/// Whether `hex` (any accepted spelling of `#rrggbb`) is in Gmail's palette.
pub fn is_gmail_label_color(hex: &str) -> bool {
    normalize_hex(hex).is_some_and(|c| GMAIL_LABEL_COLORS.contains(&c.as_str()))
}

fn luminance(hex: &str) -> f64 {
    let (r, g, b) = parse_hex(hex).unwrap_or((0, 0, 0));
    let channel = |v: u8| {
        let v = f64::from(v) / 255.0;
        if v <= 0.039_28 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

/// The colour pair to send to Gmail for `color`.
///
/// The background must be a palette colour: `Error::Invalid` with a
/// user-presentable message otherwise. A text colour outside the palette
/// (e.g. one derived with `LabelColor::from_background`) is replaced by
/// black or white from the palette, whichever contrasts better.
pub fn gmail_label_color(color: &LabelColor) -> Result<LabelColor> {
    let background = normalize_hex(&color.background)
        .filter(|c| GMAIL_LABEL_COLORS.contains(&c.as_str()))
        .ok_or_else(|| {
            Error::Invalid(format!(
                "Gmail does not offer the colour {} for labels. Pick one of Gmail's label colours, or keep this colour in RumoMail only.",
                color.background.trim()
            ))
        })?;
    let text = normalize_hex(&color.text)
        .filter(|c| GMAIL_LABEL_COLORS.contains(&c.as_str()))
        .unwrap_or_else(|| {
            if luminance(&background) > 0.4 {
                "#000000".to_owned()
            } else {
                "#ffffff".to_owned()
            }
        });
    Ok(LabelColor { background, text })
}

/// [`gmail_label_color`] for an optional colour (`None` clears the colour).
pub fn gmail_label_color_opt(color: Option<&LabelColor>) -> Result<Option<LabelColor>> {
    color.map(gmail_label_color).transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_canonical_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for color in GMAIL_LABEL_COLORS {
            assert_eq!(normalize_hex(color).as_deref(), Some(color));
            assert!(seen.insert(color), "{color} listed twice");
        }
    }

    #[test]
    fn membership_ignores_spelling() {
        assert!(is_gmail_label_color("#16A766"));
        assert!(is_gmail_label_color(" 16a766 "));
        assert!(!is_gmail_label_color("#16a767"));
        assert!(!is_gmail_label_color("green"));
    }

    #[test]
    fn palette_colours_pass_and_others_are_refused() {
        let ok = gmail_label_color(&LabelColor {
            background: "#FB4C2F".into(),
            text: "#ffffff".into(),
        })
        .unwrap();
        assert_eq!(ok.background, "#fb4c2f");
        assert_eq!(ok.text, "#ffffff");

        let err = gmail_label_color(&LabelColor {
            background: "#123456".into(),
            text: "#ffffff".into(),
        })
        .unwrap_err();
        assert!(matches!(&err, Error::Invalid(m) if m.contains("#123456")));
    }

    #[test]
    fn text_outside_the_palette_becomes_black_or_white() {
        let light = gmail_label_color(&LabelColor {
            background: "#fef1d1".into(),
            text: "#1f2328".into(),
        })
        .unwrap();
        assert_eq!(light.text, "#000000");
        let dark = gmail_label_color(&LabelColor {
            background: "#0d3472".into(),
            text: "#fafafa".into(),
        })
        .unwrap();
        assert_eq!(dark.text, "#ffffff");
        assert_eq!(gmail_label_color_opt(None).unwrap(), None);
    }
}
