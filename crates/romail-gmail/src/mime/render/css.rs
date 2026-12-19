//! **(R5, R14, R16, R18)** A small allow-list of inline `style` properties,
//! read only to map meaning onto the block model (bold, struck-through
//! prices, monospace columns, headlines, fine print, buttons, Outlook reply
//! separators, hidden pre-header text). CSS is never applied: nothing here
//! can load a resource or change how anything outside the text is drawn.
//! Bounded: at most [`MAX_STYLE_BYTES`] of a style and
//! [`MAX_DECLARATIONS`] declarations are looked at.

const MAX_STYLE_BYTES: usize = 4096;
const MAX_DECLARATIONS: usize = 64;

/// Body text size assumed when a document says nothing.
pub(super) const DEFAULT_FONT_PX: f32 = 16.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Css {
    pub hidden: bool,
    pub display_block: bool,
    pub inline_block: bool,
    /// `Some(true)` bold, `Some(false)` explicitly normal.
    pub bold: Option<bool>,
    pub italic: bool,
    pub line_through: bool,
    pub underline: bool,
    pub mono: bool,
    /// `white-space: pre | pre-wrap`.
    pub pre: bool,
    pub font_px: Option<f32>,
    /// A mid-grey text colour (footers, secondary lines).
    pub grey: bool,
    pub background: bool,
    pub border: bool,
    pub border_top: bool,
    pub radius: bool,
    pub padding: bool,
    pub rtl: Option<bool>,
    pub mso_list: Option<u8>,
    /// `font-family: Symbol / Wingdings` (Outlook's list bullets).
    pub symbol_font: bool,
    pub text_align_end: bool,
    pub text_align_center: bool,
}

fn number_prefix(value: &str) -> Option<(f32, &str)> {
    let end = value
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+'))
        .unwrap_or(value.len());
    let number = value[..end].parse::<f32>().ok()?;
    number.is_finite().then_some((number, &value[end..]))
}

/// A CSS length as pixels (`px`, `pt`, `em`/`rem` against 16 px, bare
/// numbers as px).
pub(super) fn length_px(value: &str) -> Option<f32> {
    let value = value.trim();
    let (number, unit) = number_prefix(value)?;
    let px = match unit.trim() {
        "" | "px" => number,
        "pt" => number * 4.0 / 3.0,
        "em" | "rem" => number * DEFAULT_FONT_PX,
        "%" => number / 100.0 * DEFAULT_FONT_PX,
        _ => return None,
    };
    Some(px)
}

fn font_size_px(value: &str) -> Option<f32> {
    match value.trim() {
        "xx-small" => Some(9.0),
        "x-small" => Some(10.0),
        "small" => Some(13.0),
        "medium" => Some(16.0),
        "large" => Some(18.0),
        "x-large" => Some(24.0),
        "xx-large" => Some(32.0),
        other => length_px(other),
    }
}

/// `<font size="…">` as pixels (1..=7, or relative `+n` / `-n` to 3).
pub(super) fn font_tag_size(value: &str) -> Option<f32> {
    let value = value.trim();
    let n: i32 = if let Some(rel) = value.strip_prefix('+') {
        3 + rel.parse::<i32>().ok()?
    } else if let Some(rel) = value.strip_prefix('-') {
        3 - rel.parse::<i32>().ok()?
    } else {
        value.parse().ok()?
    };
    Some(match n.clamp(1, 7) {
        1 => 10.0,
        2 => 13.0,
        3 => 16.0,
        4 => 18.0,
        5 => 24.0,
        6 => 32.0,
        _ => 48.0,
    })
}

/// `(r, g, b)` of a colour value: `#rgb`, `#rrggbb`, `rgb(…)`, a few names.
fn rgb(value: &str) -> Option<(u8, u8, u8)> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        let bytes = hex.as_bytes();
        return match bytes.len() {
            3 => Some((
                digit(bytes[0])? * 17,
                digit(bytes[1])? * 17,
                digit(bytes[2])? * 17,
            )),
            6 => Some((
                digit(bytes[0])? * 16 + digit(bytes[1])?,
                digit(bytes[2])? * 16 + digit(bytes[3])?,
                digit(bytes[4])? * 16 + digit(bytes[5])?,
            )),
            _ => None,
        };
    }
    if let Some(inner) = value
        .strip_prefix("rgb(")
        .or_else(|| value.strip_prefix("rgba("))
    {
        let mut parts = inner.trim_end_matches(')').split(',');
        let mut channel = || -> Option<u8> {
            parts
                .next()?
                .trim()
                .parse::<f32>()
                .ok()
                .map(|v| v.clamp(0.0, 255.0) as u8)
        };
        return Some((channel()?, channel()?, channel()?));
    }
    match value {
        "gray" | "grey" => Some((128, 128, 128)),
        "darkgray" | "darkgrey" => Some((169, 169, 169)),
        "dimgray" | "dimgrey" => Some((105, 105, 105)),
        "silver" => Some((192, 192, 192)),
        "lightgray" | "lightgrey" => Some((211, 211, 211)),
        "black" => Some((0, 0, 0)),
        "white" => Some((255, 255, 255)),
        _ => None,
    }
}

/// A desaturated mid-tone: the grey of footers and secondary text, not the
/// near-black of body text nor a brand colour.
pub(super) fn is_grey(value: &str) -> bool {
    let Some((r, g, b)) = rgb(value) else {
        return false;
    };
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    max - min <= 0x24 && (0x55..=0xD8).contains(&max)
}

fn is_transparent(value: &str) -> bool {
    let value = value.trim();
    value == "transparent"
        || value.starts_with("rgba(") && value.trim_end_matches(')').ends_with(",0")
}

fn is_zero(value: &str) -> bool {
    length_px(value).is_some_and(|v| v <= 0.0)
}

/// Parse the allow-listed properties of a `style` attribute.
pub(super) fn parse(style: &str) -> Css {
    let mut css = Css::default();
    let mut end = style.len().min(MAX_STYLE_BYTES);
    while !style.is_char_boundary(end) {
        end -= 1;
    }
    let mut overflow_hidden = false;
    let mut collapsed = false;
    let mut far_off = false;
    for declaration in style[..end].split(';').take(MAX_DECLARATIONS) {
        let Some((property, value)) = declaration.split_once(':') else {
            continue;
        };
        let property = property.trim().to_ascii_lowercase();
        let value = value.to_ascii_lowercase();
        let value = value.trim().trim_end_matches("!important").trim();
        match property.as_str() {
            "display" => match value {
                "none" => css.hidden = true,
                "block" | "flex" | "table" | "list-item" | "grid" => css.display_block = true,
                "inline-block" | "inline-flex" => css.inline_block = true,
                _ => {}
            },
            "visibility" if value == "hidden" || value == "collapse" => css.hidden = true,
            "mso-hide" if value == "all" => css.hidden = true,
            "opacity" if value.parse::<f32>().is_ok_and(|o| o <= 0.01) => css.hidden = true,
            "font-size" => {
                css.font_px = font_size_px(value);
                if css.font_px.is_some_and(|px| px <= 2.0) {
                    css.hidden = true;
                }
            }
            "font" => {
                // Shorthand: pick out the size token ("bold 14px Arial").
                for token in value.split_whitespace() {
                    if let Some(px) = token.split('/').next().and_then(length_px)
                        && token.ends_with(['x', 't', 'm'])
                    {
                        css.font_px = Some(px);
                        break;
                    }
                }
                if value.contains("bold") {
                    css.bold = Some(true);
                }
            }
            "font-weight" => {
                css.bold = Some(match value {
                    "bold" | "bolder" => true,
                    "normal" | "lighter" => false,
                    number => number.parse::<u32>().is_ok_and(|w| w >= 600),
                });
            }
            "font-style" => css.italic = value == "italic" || value == "oblique",
            "text-decoration" | "text-decoration-line" => {
                css.line_through = value.contains("line-through");
                css.underline = value.contains("underline");
            }
            "font-family" => {
                css.mono = [
                    "mono",
                    "menlo",
                    "courier",
                    "consolas",
                    "monaco",
                    "sfmono",
                    "lucida console",
                ]
                .iter()
                .any(|m| value.contains(m));
                css.symbol_font = value.contains("symbol") || value.contains("wingdings");
            }
            "white-space" => css.pre = value == "pre" || value == "pre-wrap",
            "color" => {
                if is_transparent(value) {
                    css.hidden = true;
                } else {
                    css.grey = is_grey(value);
                }
            }
            "background" | "background-color" => {
                css.background = !value.is_empty()
                    && !value.starts_with("none")
                    && !is_transparent(value)
                    && !value.starts_with("#fff")
                    && value != "white";
            }
            "border" | "border-bottom" | "border-left" | "border-right" => {
                if !value.starts_with("none") && !value.starts_with('0') && value.contains("solid")
                {
                    css.border = true;
                }
            }
            "border-top" => {
                if value.contains("solid") && !value.starts_with("none") {
                    css.border_top = true;
                }
            }
            "border-radius" => {
                css.radius = !is_zero(value.split_whitespace().next().unwrap_or("0"))
            }
            "padding" | "padding-left" | "padding-right" | "padding-top" | "padding-bottom" => {
                if value.split_whitespace().any(|v| !is_zero(v)) {
                    css.padding = true;
                }
            }
            "direction" => css.rtl = Some(value == "rtl"),
            "text-align" => {
                css.text_align_end = value == "right" || value == "end";
                css.text_align_center = value == "center";
            }
            "mso-list" => {
                // "l0 level1 lfo1": the level is the depth.
                let level = value
                    .split_whitespace()
                    .find_map(|t| t.strip_prefix("level"))
                    .and_then(|n| n.parse::<u8>().ok())
                    .unwrap_or(1);
                if value != "ignore" && value != "none" {
                    css.mso_list = Some(level.clamp(1, 8));
                }
            }
            "overflow" if value == "hidden" => overflow_hidden = true,
            "max-height" | "height" | "max-width" | "width" | "line-height" if is_zero(value) => {
                collapsed = true;
            }
            "text-indent" | "left" | "margin-left" | "top"
                if length_px(value).is_some_and(|v| v <= -1000.0) =>
            {
                far_off = true;
            }
            _ => {}
        }
    }
    if (collapsed && overflow_hidden) || far_off {
        css.hidden = true;
    }
    css
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meaningful_properties_are_read() {
        let css = parse("font-size:26px;font-weight:bold");
        assert_eq!(css.font_px, Some(26.0));
        assert_eq!(css.bold, Some(true));
        assert!(parse("font-weight:700").bold.unwrap());
        assert!(!parse("font-weight:400").bold.unwrap());
        assert!(parse("text-decoration: line-through").line_through);
        assert!(parse("white-space:pre-wrap;font-family:monospace").pre);
        assert!(parse("font-family:ui-monospace,SFMono-Regular,Menlo,monospace").mono);
        assert_eq!(parse("font-size:9.0pt;color:gray").font_px, Some(12.0));
        assert!(parse("font-size:9.0pt;color:gray").grey);
        assert!(parse("color:#57606a").grey);
        assert!(parse("color:#999").grey);
        assert!(!parse("color:#111").grey);
        assert!(!parse("color:#e4002b").grey);
        assert_eq!(
            parse("font:7.0pt 'Times New Roman'")
                .font_px
                .map(f32::round),
            Some(9.0)
        );
        let button = parse(
            "background:#1f883d;color:#ffffff;border-radius:6px;padding:8px 16px;display:inline-block",
        );
        assert!(button.background && button.radius && button.padding && button.inline_block);
        assert!(
            parse("border:none;border-top:solid #E1E1E1 1.0pt;padding:3.0pt 0cm 0cm 0cm")
                .border_top
        );
        assert_eq!(
            parse("margin-left:36.0pt;mso-list:l0 level2 lfo1").mso_list,
            Some(2)
        );
        assert_eq!(parse("direction: rtl").rtl, Some(true));
    }

    #[test]
    fn tricks_that_hide_text_are_recognised() {
        for hidden in [
            "display:none",
            "display: none !important",
            "visibility:hidden",
            "mso-hide:all",
            "opacity:0",
            "opacity: 0.0",
            "font-size:0",
            "font-size:1px;line-height:1px",
            "color:transparent",
            "max-height:0;overflow:hidden",
            "height:0px; overflow: hidden",
            "width:0;max-width:0;overflow:hidden",
            "text-indent:-9999px",
            "position:absolute;left:-10000px",
        ] {
            assert!(parse(hidden).hidden, "{hidden}");
        }
        for shown in [
            "font-size:12px",
            "height:0",
            "overflow:hidden",
            "opacity:0.8",
            "color:#000",
        ] {
            assert!(!parse(shown).hidden, "{shown}");
        }
    }

    #[test]
    fn parsing_is_bounded_and_total() {
        let long = "color:red;".repeat(10_000);
        let _ = parse(&long);
        for junk in [
            "",
            ";;;",
            ":",
            "font-size:",
            "font-size:abc",
            "color:#zzzzzz",
            "é:é;",
            "rgb(",
        ] {
            let _ = parse(junk);
        }
        assert_eq!(font_tag_size("5"), Some(24.0));
        assert_eq!(font_tag_size("+2"), Some(24.0));
        assert_eq!(font_tag_size("-9"), Some(10.0));
        assert_eq!(font_tag_size("x"), None);
    }
}
