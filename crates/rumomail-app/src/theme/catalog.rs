//! Built-in colour themes and custom TOML theme loading.
//!
//! RumoMail ships with five curated default themes — **Default**, **Paper**,
//! **Nord**, **Forest**, and **Rosé Pine** — each calibrated for both Light
//! and Dark appearances, glass translucency, and High Contrast mode.
//!
//! Users can also drop `<slug>.toml` files into `<data_dir>/themes/` (for
//! example `~/Library/Application Support/Romail/themes/midnight.toml`). A
//! custom theme may define both `[light]` and `[dark]` tables to adapt with
//! System appearance, or define top-level colours for a single-polarity theme.
//! Any omitted colour is automatically derived from the base palette with WCAG
//! AA contrast checks.

use gpui::{Hsla, Rgba, SharedString};
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;

/// Stable id of the built-in native macOS neutral theme.
pub const DEFAULT_THEME_ID: &str = "default";

/// One appearance's palette overrides (either Light or Dark). Every field is
/// optional so custom themes can override as little as a single accent colour
/// or as much as the entire surface/text/semantic system.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaletteColors {
    pub background: Option<Hsla>,
    pub surface: Option<Hsla>,
    pub surface_raised: Option<Hsla>,
    pub sidebar: Option<Hsla>,
    pub chrome: Option<Hsla>,
    pub panel: Option<Hsla>,
    /// Optional darker/brighter base for translucent glass sidebar/chrome.
    pub glass_sidebar: Option<Hsla>,
    pub glass_chrome: Option<Hsla>,
    pub text: Option<Hsla>,
    pub text_muted: Option<Hsla>,
    pub text_faint: Option<Hsla>,
    pub accent: Option<Hsla>,
    pub selection: Option<Hsla>,
    pub border_subtle: Option<Hsla>,
    pub border: Option<Hsla>,
    pub border_strong: Option<Hsla>,
    pub danger: Option<Hsla>,
    pub warning: Option<Hsla>,
    pub success: Option<Hsla>,
    pub star: Option<Hsla>,
    pub account_colors: Option<Vec<Hsla>>,
    pub font_ui: Option<SharedString>,
    pub font_mono: Option<SharedString>,
}

/// Complete specification of a theme (built-in or loaded from a `.toml` file).
#[derive(Clone, Debug, PartialEq)]
pub struct ThemeSpec {
    /// Stable lowercase identifier (`"default"`, `"paper"`, `"nord"`, ...).
    pub id: String,
    /// Human-readable display name (`"Default"`, `"Paper"`, `"Rosé Pine"`, ...).
    pub name: String,
    /// Short one-line description shown in Settings and the command palette.
    pub description: String,
    pub author: Option<String>,
    pub builtin: bool,
    /// When `true` and the active palette sets no `accent`, follow the macOS
    /// system accent colour.
    pub uses_system_accent: bool,
    /// `Some(true)` = dark-only custom theme, `Some(false)` = light-only,
    /// `None` = adapts to System / Light / Dark.
    pub forced_dark: Option<bool>,
    pub light: PaletteColors,
    pub dark: PaletteColors,
}

impl ThemeSpec {
    /// The palette overrides for the resolved `dark` polarity.
    pub fn palette(&self, dark: bool) -> &PaletteColors {
        if dark { &self.dark } else { &self.light }
    }

    /// Resolve whether this theme renders dark given the requested polarity.
    pub fn resolve_dark(&self, requested_dark: bool) -> bool {
        self.forced_dark.unwrap_or(requested_dark)
    }

    /// Preview swatches for the Settings UI and Command Palette.
    pub fn preview(&self, dark: bool, system_accent: Option<Hsla>) -> ThemePreview {
        let is_dark = self.resolve_dark(dark);
        let built = super::Theme::build_from_spec(
            Arc::new(self.clone()),
            if is_dark {
                super::ThemeMode::Dark
            } else {
                super::ThemeMode::Light
            },
            is_dark,
            super::ThemeEnv {
                accent: system_accent,
                ..super::ThemeEnv::default()
            },
        );
        ThemePreview {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            builtin: self.builtin,
            background: built.background,
            surface: built.sidebar_solid,
            accent: built.accent,
            text: built.text,
        }
    }
}

/// Compact swatch preview of a theme for UI selectors (keeps colour math
/// inside `crate::theme` so views stay free of colour literals).
#[derive(Clone, Debug, PartialEq)]
pub struct ThemePreview {
    pub id: String,
    pub name: String,
    pub description: String,
    pub builtin: bool,
    pub background: Hsla,
    pub surface: Hsla,
    pub accent: Hsla,
    pub text: Hsla,
}

/// Parse `#rgb`, `#rrggbb`, or `#rrggbbaa` (any case) into an `Hsla`.
pub fn parse_hex(raw: &str) -> Option<Hsla> {
    let s = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    let (r, g, b, a) = match s.len() {
        3 => {
            let r = u8::from_str_radix(&s[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&s[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&s[2..3], 16).ok()? * 17;
            (r, g, b, 255)
        }
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            (r, g, b, 255)
        }
        8 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            let a = u8::from_str_radix(&s[6..8], 16).ok()?;
            (r, g, b, a)
        }
        _ => return None,
    };
    Some(
        Rgba {
            r: f32::from(r) / 255.0,
            g: f32::from(g) / 255.0,
            b: f32::from(b) / 255.0,
            a: f32::from(a) / 255.0,
        }
        .into(),
    )
}

fn hex(s: &str) -> Hsla {
    parse_hex(s).expect("built-in theme hex colour must be valid")
}

fn hex_list(values: &[&str]) -> Vec<Hsla> {
    values.iter().map(|s| hex(s)).collect()
}

/// The default native macOS theme (neutral glass + system accent).
pub fn default_theme() -> ThemeSpec {
    ThemeSpec {
        id: DEFAULT_THEME_ID.into(),
        name: "Default".into(),
        description: "Neutral macOS glass with your system accent".into(),
        author: Some("RumoMail".into()),
        builtin: true,
        uses_system_accent: true,
        forced_dark: None,
        light: PaletteColors::default(),
        dark: PaletteColors::default(),
    }
}

/// **Paper**: warm editorial alabaster & smoked walnut with terracotta ink.
pub fn paper_theme() -> ThemeSpec {
    ThemeSpec {
        id: "paper".into(),
        name: "Paper".into(),
        description: "Warm editorial parchment & smoked walnut with terracotta ink".into(),
        author: Some("RumoMail".into()),
        builtin: true,
        uses_system_accent: false,
        forced_dark: None,
        light: PaletteColors {
            background: Some(hex("#fbf8f3")),
            surface: Some(hex("#f4efe6")),
            surface_raised: Some(hex("#eee7db")),
            sidebar: Some(hex("#ece5d8")),
            chrome: Some(hex("#f3ede3")),
            panel: Some(hex("#fcfaf6")),
            glass_sidebar: Some(hex("#f0eae0").alpha(0.86)),
            glass_chrome: Some(hex("#f5f0e7").alpha(0.89)),
            text: Some(hex("#231f1b")),
            text_muted: Some(hex("#554d44")),
            text_faint: Some(hex("#6d6358")),
            accent: Some(hex("#b84b27")),
            danger: Some(hex("#bd392f")),
            warning: Some(hex("#9e5d10")),
            success: Some(hex("#2b7348")),
            star: Some(hex("#c48414")),
            account_colors: Some(hex_list(&[
                "#b84b27", "#3b7a57", "#c47d1e", "#7c4d8a", "#3e6b89", "#2e7d7b", "#8a6d3b",
                "#a84452",
            ])),
            ..PaletteColors::default()
        },
        dark: PaletteColors {
            background: Some(hex("#1c1916")),
            surface: Some(hex("#211d1a")),
            surface_raised: Some(hex("#2a2520")),
            sidebar: Some(hex("#24201c")),
            chrome: Some(hex("#27231e")),
            panel: Some(hex("#2d2822")),
            glass_sidebar: Some(hex("#181512").alpha(0.85)),
            glass_chrome: Some(hex("#1e1a17").alpha(0.88)),
            text: Some(hex("#f1ebe2")),
            text_muted: Some(hex("#bab0a3")),
            text_faint: Some(hex("#9e9386")),
            accent: Some(hex("#e07c54")),
            danger: Some(hex("#ef6f65")),
            warning: Some(hex("#e5a852")),
            success: Some(hex("#6ec088")),
            star: Some(hex("#ebc258")),
            account_colors: Some(hex_list(&[
                "#e07c54", "#72be8a", "#e5a852", "#b987c9", "#72a7cc", "#64b8b5", "#bfa26b",
                "#de7685",
            ])),
            ..PaletteColors::default()
        },
    }
}

/// **Nord**: arctic frost & polar night slate with glacier blue.
pub fn nord_theme() -> ThemeSpec {
    ThemeSpec {
        id: "nord".into(),
        name: "Nord".into(),
        description: "Arctic snow storm & polar night slate with glacier blue".into(),
        author: Some("RumoMail".into()),
        builtin: true,
        uses_system_accent: false,
        forced_dark: None,
        light: PaletteColors {
            background: Some(hex("#f8fafc")),
            surface: Some(hex("#eef2f7")),
            surface_raised: Some(hex("#e5ebf3")),
            sidebar: Some(hex("#e4eaf3")),
            chrome: Some(hex("#edf2f8")),
            panel: Some(hex("#fafcfe")),
            glass_sidebar: Some(hex("#e9eff7").alpha(0.86)),
            glass_chrome: Some(hex("#f1f5fa").alpha(0.89)),
            text: Some(hex("#232934")),
            text_muted: Some(hex("#495367")),
            text_faint: Some(hex("#616d83")),
            accent: Some(hex("#386a9e")),
            danger: Some(hex("#ba4550")),
            warning: Some(hex("#9e651c")),
            success: Some(hex("#357350")),
            star: Some(hex("#c28c1d")),
            account_colors: Some(hex_list(&[
                "#3b6ea5", "#4c8a66", "#c47c38", "#885c8f", "#2e8296", "#6b8544", "#b54c5a",
                "#556ea8",
            ])),
            ..PaletteColors::default()
        },
        dark: PaletteColors {
            background: Some(hex("#1f242e")),
            surface: Some(hex("#252b37")),
            surface_raised: Some(hex("#2d3443")),
            sidebar: Some(hex("#282f3c")),
            chrome: Some(hex("#2c3342")),
            panel: Some(hex("#31394a")),
            glass_sidebar: Some(hex("#1b2029").alpha(0.85)),
            glass_chrome: Some(hex("#212733").alpha(0.88)),
            text: Some(hex("#eceff4")),
            text_muted: Some(hex("#bac5d6")),
            text_faint: Some(hex("#9aa7bc")),
            accent: Some(hex("#88c0d0")),
            danger: Some(hex("#e3737c")),
            warning: Some(hex("#ebcb8b")),
            success: Some(hex("#a3be8c")),
            star: Some(hex("#ebcb8b")),
            account_colors: Some(hex_list(&[
                "#88c0d0", "#a3be8c", "#d08770", "#b48ead", "#81a1c1", "#8fbcbb", "#ebcb8b",
                "#bf616a",
            ])),
            ..PaletteColors::default()
        },
    }
}

/// **Forest**: botanical morning moss & deep pine with emerald jade.
pub fn forest_theme() -> ThemeSpec {
    ThemeSpec {
        id: "forest".into(),
        name: "Forest".into(),
        description: "Botanical sage linen & deep pine with emerald jade".into(),
        author: Some("RumoMail".into()),
        builtin: true,
        uses_system_accent: false,
        forced_dark: None,
        light: PaletteColors {
            background: Some(hex("#f7faf6")),
            surface: Some(hex("#edf3ec")),
            surface_raised: Some(hex("#e4ede3")),
            sidebar: Some(hex("#e3ece1")),
            chrome: Some(hex("#ecf3ea")),
            panel: Some(hex("#fafcfa")),
            glass_sidebar: Some(hex("#e8f0e6").alpha(0.86)),
            glass_chrome: Some(hex("#f1f6ef").alpha(0.89)),
            text: Some(hex("#19241e")),
            text_muted: Some(hex("#415448")),
            text_faint: Some(hex("#5a6e61")),
            accent: Some(hex("#267552")),
            danger: Some(hex("#be3e38")),
            warning: Some(hex("#9c6514")),
            success: Some(hex("#227549")),
            star: Some(hex("#bf8a15")),
            account_colors: Some(hex_list(&[
                "#267552", "#3b6f9c", "#b87424", "#7d518c", "#2d7d78", "#658235", "#b54856",
                "#8c6343",
            ])),
            ..PaletteColors::default()
        },
        dark: PaletteColors {
            background: Some(hex("#151c18")),
            surface: Some(hex("#1a231e")),
            surface_raised: Some(hex("#222e27")),
            sidebar: Some(hex("#1d2721")),
            chrome: Some(hex("#202b24")),
            panel: Some(hex("#25322b")),
            glass_sidebar: Some(hex("#111814").alpha(0.85)),
            glass_chrome: Some(hex("#17201b").alpha(0.88)),
            text: Some(hex("#eaf1ec")),
            text_muted: Some(hex("#adc0b5")),
            text_faint: Some(hex("#90a599")),
            accent: Some(hex("#5ec796")),
            danger: Some(hex("#ec716b")),
            warning: Some(hex("#e6b056")),
            success: Some(hex("#69cc91")),
            star: Some(hex("#ecc55b")),
            account_colors: Some(hex_list(&[
                "#5ec796", "#6fa8d6", "#e09f4c", "#b589c7", "#5cc2bc", "#9cc464", "#e37683",
                "#c79c77",
            ])),
            ..PaletteColors::default()
        },
    }
}

/// **Rosé Pine**: velvety dawn blush & moonlit dusk indigo with iris rose.
pub fn rose_pine_theme() -> ThemeSpec {
    ThemeSpec {
        id: "rose-pine".into(),
        name: "Rosé Pine".into(),
        description: "Velvety dawn silk & moonlit dusk indigo with rose accents".into(),
        author: Some("RumoMail".into()),
        builtin: true,
        uses_system_accent: false,
        forced_dark: None,
        light: PaletteColors {
            background: Some(hex("#faf4ed")),
            surface: Some(hex("#f3ebe2")),
            surface_raised: Some(hex("#ece2d7")),
            sidebar: Some(hex("#ece1d6")),
            chrome: Some(hex("#f4ece3")),
            panel: Some(hex("#fdf9f4")),
            glass_sidebar: Some(hex("#f0e7dd").alpha(0.86)),
            glass_chrome: Some(hex("#f6efe7").alpha(0.89)),
            text: Some(hex("#2c2740")),
            text_muted: Some(hex("#544e73")),
            text_faint: Some(hex("#6e688c")),
            accent: Some(hex("#ab4564")),
            danger: Some(hex("#b03857")),
            warning: Some(hex("#a86219")),
            success: Some(hex("#276882")),
            star: Some(hex("#c4841b")),
            account_colors: Some(hex_list(&[
                "#ab4564", "#286983", "#c47d2b", "#7c5c9c", "#4d8076", "#b85c4f", "#566fa3",
                "#9c527a",
            ])),
            ..PaletteColors::default()
        },
        dark: PaletteColors {
            background: Some(hex("#191724")),
            surface: Some(hex("#1f1d2e")),
            surface_raised: Some(hex("#27243b")),
            sidebar: Some(hex("#221f34")),
            chrome: Some(hex("#252238")),
            panel: Some(hex("#2b2842")),
            glass_sidebar: Some(hex("#151320").alpha(0.85)),
            glass_chrome: Some(hex("#1b1929").alpha(0.88)),
            text: Some(hex("#e4e2f7")),
            text_muted: Some(hex("#b6b1cf")),
            text_faint: Some(hex("#9994b8")),
            accent: Some(hex("#eb9a9e")),
            danger: Some(hex("#eb6f92")),
            warning: Some(hex("#f6c177")),
            success: Some(hex("#9ccfd8")),
            star: Some(hex("#f6c177")),
            account_colors: Some(hex_list(&[
                "#eb9a9e", "#9ccfd8", "#f6c177", "#c4a7e7", "#7eb8da", "#8cc7a6", "#eb6f92",
                "#e2a478",
            ])),
            ..PaletteColors::default()
        },
    }
}

/// All five built-in default themes in display order.
pub fn builtin_themes() -> Vec<ThemeSpec> {
    vec![
        default_theme(),
        paper_theme(),
        nord_theme(),
        forest_theme(),
        rose_pine_theme(),
    ]
}

/// Look up a built-in theme by id or display name (case-insensitive).
pub fn find_builtin(query: &str) -> Option<ThemeSpec> {
    let needle = normalize_slug(query);
    builtin_themes()
        .into_iter()
        .find(|t| t.id == needle || normalize_slug(&t.name) == needle)
}

/// Normalize a user-supplied theme name/id to a lowercase hyphenated slug.
pub fn normalize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let lower = match ch {
            'é' | 'è' | 'ê' | 'ë' | 'É' => 'e',
            other => other.to_ascii_lowercase(),
        };
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_dash = false;
        } else if (lower == '-' || lower == '_' || lower.is_whitespace())
            && !out.is_empty()
            && !prev_dash
        {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------------------
// Custom TOML theme files (`<data_dir>/themes/<slug>.toml`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct RawPalette {
    background: Option<String>,
    surface: Option<String>,
    surface_raised: Option<String>,
    sidebar: Option<String>,
    chrome: Option<String>,
    panel: Option<String>,
    text: Option<String>,
    text_muted: Option<String>,
    text_faint: Option<String>,
    accent: Option<String>,
    selection: Option<String>,
    border_subtle: Option<String>,
    border: Option<String>,
    border_strong: Option<String>,
    danger: Option<String>,
    warning: Option<String>,
    success: Option<String>,
    star: Option<String>,
    account_colors: Option<Vec<String>>,
    font_ui: Option<String>,
    font_mono: Option<String>,
}

impl RawPalette {
    fn is_empty(&self) -> bool {
        self.background.is_none()
            && self.surface.is_none()
            && self.surface_raised.is_none()
            && self.sidebar.is_none()
            && self.chrome.is_none()
            && self.panel.is_none()
            && self.text.is_none()
            && self.text_muted.is_none()
            && self.text_faint.is_none()
            && self.accent.is_none()
            && self.selection.is_none()
            && self.border_subtle.is_none()
            && self.border.is_none()
            && self.border_strong.is_none()
            && self.danger.is_none()
            && self.warning.is_none()
            && self.success.is_none()
            && self.star.is_none()
            && self.account_colors.is_none()
            && self.font_ui.is_none()
            && self.font_mono.is_none()
    }

    fn into_colors(self) -> Result<PaletteColors, String> {
        let color = |field: &str, value: Option<String>| -> Result<Option<Hsla>, String> {
            match value {
                Some(raw) => parse_hex(&raw)
                    .map(Some)
                    .ok_or_else(|| format!("invalid hex colour for `{field}`: `{raw}`")),
                None => Ok(None),
            }
        };
        let account_colors = match self.account_colors {
            Some(list) if !list.is_empty() => {
                let mut parsed = Vec::with_capacity(list.len());
                for (i, raw) in list.iter().enumerate() {
                    parsed.push(parse_hex(raw).ok_or_else(|| {
                        format!("invalid hex colour in `account_colors[{i}]`: `{raw}`")
                    })?);
                }
                Some(parsed)
            }
            _ => None,
        };
        Ok(PaletteColors {
            background: color("background", self.background)?,
            surface: color("surface", self.surface)?,
            surface_raised: color("surface_raised", self.surface_raised)?,
            sidebar: color("sidebar", self.sidebar)?,
            chrome: color("chrome", self.chrome)?,
            panel: color("panel", self.panel)?,
            glass_sidebar: None,
            glass_chrome: None,
            text: color("text", self.text)?,
            text_muted: color("text_muted", self.text_muted)?,
            text_faint: color("text_faint", self.text_faint)?,
            accent: color("accent", self.accent)?,
            selection: color("selection", self.selection)?,
            border_subtle: color("border_subtle", self.border_subtle)?,
            border: color("border", self.border)?,
            border_strong: color("border_strong", self.border_strong)?,
            danger: color("danger", self.danger)?,
            warning: color("warning", self.warning)?,
            success: color("success", self.success)?,
            star: color("star", self.star)?,
            account_colors,
            font_ui: self
                .font_ui
                .filter(|s| !s.trim().is_empty())
                .map(Into::into),
            font_mono: self
                .font_mono
                .filter(|s| !s.trim().is_empty())
                .map(Into::into),
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawThemeFile {
    name: Option<String>,
    description: Option<String>,
    author: Option<String>,
    /// `"dark"`, `"light"`, or `"adaptive"` (default when `[light]` / `[dark]`
    /// are provided, or inferred from `background` luminance otherwise).
    appearance: Option<String>,
    #[serde(flatten)]
    base: RawPalette,
    light: Option<RawPalette>,
    dark: Option<RawPalette>,
}

fn merge_palettes(base: &PaletteColors, overlay: PaletteColors) -> PaletteColors {
    PaletteColors {
        background: overlay.background.or(base.background),
        surface: overlay.surface.or(base.surface),
        surface_raised: overlay.surface_raised.or(base.surface_raised),
        sidebar: overlay.sidebar.or(base.sidebar),
        chrome: overlay.chrome.or(base.chrome),
        panel: overlay.panel.or(base.panel),
        glass_sidebar: overlay.glass_sidebar.or(base.glass_sidebar),
        glass_chrome: overlay.glass_chrome.or(base.glass_chrome),
        text: overlay.text.or(base.text),
        text_muted: overlay.text_muted.or(base.text_muted),
        text_faint: overlay.text_faint.or(base.text_faint),
        accent: overlay.accent.or(base.accent),
        selection: overlay.selection.or(base.selection),
        border_subtle: overlay.border_subtle.or(base.border_subtle),
        border: overlay.border.or(base.border),
        border_strong: overlay.border_strong.or(base.border_strong),
        danger: overlay.danger.or(base.danger),
        warning: overlay.warning.or(base.warning),
        success: overlay.success.or(base.success),
        star: overlay.star.or(base.star),
        account_colors: overlay
            .account_colors
            .or_else(|| base.account_colors.clone()),
        font_ui: overlay.font_ui.or_else(|| base.font_ui.clone()),
        font_mono: overlay.font_mono.or_else(|| base.font_mono.clone()),
    }
}

/// Parse a custom theme TOML string into a [`ThemeSpec`].
pub fn parse_theme_toml(id: &str, source: &str) -> Result<ThemeSpec, String> {
    let raw: RawThemeFile = toml::from_str(source).map_err(|e| e.to_string())?;
    let slug = normalize_slug(id);
    if slug.is_empty() {
        return Err("theme id cannot be empty".into());
    }
    let has_light_table = raw.light.as_ref().is_some_and(|p| !p.is_empty());
    let has_dark_table = raw.dark.as_ref().is_some_and(|p| !p.is_empty());
    let base = raw.base.into_colors()?;
    let light = match raw.light {
        Some(table) => merge_palettes(&base, table.into_colors()?),
        None => base.clone(),
    };
    let dark = match raw.dark {
        Some(table) => merge_palettes(&base, table.into_colors()?),
        None => base.clone(),
    };
    let forced_dark = match raw.appearance.as_deref().map(str::trim) {
        Some(a) if a.eq_ignore_ascii_case("dark") => Some(true),
        Some(a) if a.eq_ignore_ascii_case("light") => Some(false),
        Some(a) if a.eq_ignore_ascii_case("adaptive") || a.eq_ignore_ascii_case("system") => None,
        Some(other) => {
            return Err(format!(
                "unknown appearance `{other}` (expected \"light\", \"dark\", or \"adaptive\")"
            ));
        }
        None => {
            if has_light_table && has_dark_table {
                None
            } else if has_dark_table && !has_light_table {
                Some(true)
            } else if has_light_table && !has_dark_table {
                Some(false)
            } else {
                // Infer polarity from background luminance, or stay adaptive
                // for accent-only / font-only custom themes.
                base.background
                    .map(|bg| super::relative_luminance(bg) < 0.35)
            }
        }
    };
    let uses_system_accent = light.accent.is_none() && dark.accent.is_none();
    let display_name = raw
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| title_case(&slug));
    let description = raw
        .description
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| "Custom theme".into());
    Ok(ThemeSpec {
        id: slug,
        name: display_name,
        description,
        author: raw.author.filter(|a| !a.trim().is_empty()),
        builtin: false,
        uses_system_accent,
        forced_dark,
        light,
        dark,
    })
}

fn title_case(slug: &str) -> String {
    slug.split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Load a single theme by id. Built-in themes never touch the filesystem;
/// custom themes read `<themes_dir>/<slug>.toml`.
pub fn load_theme_by_id(id: &str, themes_dir: Option<&Path>) -> Option<ThemeSpec> {
    if let Some(builtin) = find_builtin(id) {
        return Some(builtin);
    }
    let dir = themes_dir?;
    let slug = normalize_slug(id);
    if slug.is_empty() {
        return None;
    }
    // Try direct `<slug>.toml` first (fast path: one stat/read, no dir scan).
    let direct = dir.join(format!("{slug}.toml"));
    if let Ok(source) = std::fs::read_to_string(&direct) {
        match parse_theme_toml(&slug, &source) {
            Ok(spec) => return Some(spec),
            Err(error) => {
                tracing::warn!(path = %direct.display(), %error, "ignoring invalid custom theme");
            }
        }
    }
    // Fallback: match by normalized filename stem or `name` across the folder.
    discover_custom_themes(dir)
        .into_iter()
        .find(|t| t.id == slug || normalize_slug(&t.name) == slug)
}

/// Discover all valid custom `.toml` themes in `themes_dir`, sorted by name.
pub fn discover_custom_themes(themes_dir: &Path) -> Vec<ThemeSpec> {
    let Ok(entries) = std::fs::read_dir(themes_dir) else {
        return Vec::new();
    };
    let mut custom = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_toml = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
        if !is_toml {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        match parse_theme_toml(stem, &source) {
            Ok(spec) => {
                // Built-in ids stay reserved so a stray file cannot break defaults.
                if find_builtin(&spec.id).is_none() {
                    custom.push(spec);
                }
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "ignoring invalid custom theme");
            }
        }
    }
    custom.sort_by_key(|a| a.name.to_lowercase());
    custom
}

/// All available themes: the 5 built-in themes followed by any custom themes
/// found in `themes_dir`.
pub fn discover_themes(themes_dir: Option<&Path>) -> Vec<ThemeSpec> {
    let mut themes = builtin_themes();
    if let Some(dir) = themes_dir {
        themes.extend(discover_custom_themes(dir));
    }
    themes
}

/// Example custom theme template written (as `.toml.sample`) when the user
/// opens the themes folder for the first time.
pub const SAMPLE_THEME_TOML: &str = r##"# RumoMail custom theme example
#
# Rename this file to `midnight-amber.toml` (or any `<name>.toml`) in this
# folder, then pick it in Settings -> General -> Color theme or from the
# Command Palette (Cmd+K -> "Theme:").
#
# You can define top-level colours with `appearance = "dark"` or `"light"`,
# or define both `[light]` and `[dark]` sections so the theme adapts with
# System appearance. Any omitted colour is derived automatically with WCAG AA
# contrast checks.

name = "Midnight Amber"
description = "Deep charcoal with warm amber highlights"
author = "You"
appearance = "dark"

background = "#161514"
surface = "#1c1a18"
surface_raised = "#24211e"
sidebar = "#191816"
chrome = "#1e1c1a"
panel = "#262320"

text = "#f2ede4"
text_muted = "#b5aca0"
text_faint = "#948b7f"
accent = "#e59a3c"

# Optional overrides:
# danger = "#ef6c61"
# warning = "#e5a84c"
# success = "#66c289"
# star = "#f0c24b"
# font_ui = ".SystemUIFont"
# font_mono = "Menlo"
# account_colors = ["#e59a3c", "#66c289", "#6ea8dc", "#c48cd6", "#e87886", "#5ec2bc", "#b5c45e", "#df7360"]
"##;

/// Ensure `themes_dir` exists and contains the commented `.toml.sample` guide
/// (without overwriting user files).
pub fn ensure_themes_folder(themes_dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(themes_dir)?;
    let sample = themes_dir.join("example.toml.sample");
    if !sample.exists() {
        std::fs::write(&sample, SAMPLE_THEME_TOML)?;
    }
    Ok(())
}

/// Format an `Hsla` as opaque `#rrggbb`.
pub fn hsla_to_hex(color: Hsla) -> String {
    let rgb = Rgba::from(color);
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", byte(rgb.r), byte(rgb.g), byte(rgb.b))
}

/// Curated accent colour swatches offered in the in-app Theme Builder.
pub const ACCENT_SWATCHES: [&str; 10] = [
    "#0a84ff", // Ocean Blue
    "#e07c54", // Terracotta
    "#5ec796", // Emerald Jade
    "#88c0d0", // Nordic Frost
    "#eb9a9e", // Rosé
    "#a87ffb", // Iris Violet
    "#e5a84c", // Warm Amber
    "#ef6f65", // Coral Red
    "#4db6ac", // Teal
    "#8c95a6", // Graphite Slate
];

/// Curated dark background swatches offered in the in-app Theme Builder.
pub const DARK_BG_SWATCHES: [&str; 8] = [
    "#18181b", // Charcoal
    "#1c1916", // Smoked Walnut
    "#1f242e", // Polar Night
    "#151c18", // Deep Pine
    "#191724", // Midnight Indigo
    "#111318", // Obsidian Blue
    "#1d1619", // Espresso Plum
    "#0f0f10", // Pure Ink
];

/// Curated light background swatches offered in the in-app Theme Builder.
pub const LIGHT_BG_SWATCHES: [&str; 8] = [
    "#ffffff", // Crisp White
    "#fbf8f3", // Warm Paper
    "#f8fafc", // Snow Storm
    "#f7faf6", // Morning Moss
    "#faf4ed", // Dawn Silk
    "#f5f3ef", // Stone Linen
    "#f4f7fb", // Ice Mist
    "#fcf7f8", // Soft Rose
];

/// Recommended UI font families shown at the top of the Font Picker (filtered
/// to those installed on the host macOS machine).
pub const RECOMMENDED_UI_FONTS: [&str; 9] = [
    "SF Pro Text",
    "New York",
    "Inter",
    "Helvetica Neue",
    "Avenir Next",
    "Georgia",
    "Charter",
    "Iowan Old Style",
    "Palatino",
];

/// Recommended monospace font families shown at the top of the Font Picker.
pub const RECOMMENDED_MONO_FONTS: [&str; 8] = [
    "Menlo",
    "SF Mono",
    "JetBrains Mono",
    "Fira Code",
    "IBM Plex Mono",
    "Berkeley Mono",
    "Monaco",
    "Courier New",
];

fn write_toml_string(out: &mut String, key: &str, value: &str) {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    out.push_str(&format!("{key} = \"{escaped}\"\n"));
}

fn write_palette_toml(out: &mut String, pal: &PaletteColors) {
    let mut color = |key: &str, value: Option<Hsla>| {
        if let Some(c) = value {
            out.push_str(&format!("{key} = \"{}\"\n", hsla_to_hex(c)));
        }
    };
    color("background", pal.background);
    color("surface", pal.surface);
    color("surface_raised", pal.surface_raised);
    color("sidebar", pal.sidebar);
    color("chrome", pal.chrome);
    color("panel", pal.panel);
    color("text", pal.text);
    color("text_muted", pal.text_muted);
    color("text_faint", pal.text_faint);
    color("accent", pal.accent);
    color("selection", pal.selection);
    color("danger", pal.danger);
    color("warning", pal.warning);
    color("success", pal.success);
    color("star", pal.star);
    if let Some(ref font) = pal.font_ui {
        write_toml_string(out, "font_ui", font);
    }
    if let Some(ref font) = pal.font_mono {
        write_toml_string(out, "font_mono", font);
    }
    if let Some(ref list) = pal.account_colors
        && !list.is_empty()
    {
        let items: Vec<String> = list
            .iter()
            .map(|c| format!("\"{}\"", hsla_to_hex(*c)))
            .collect();
        out.push_str(&format!("account_colors = [{}]\n", items.join(", ")));
    }
}

impl ThemeSpec {
    /// Serialise this theme to the `.toml` format stored in `<data_dir>/themes/`.
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        write_toml_string(&mut out, "name", &self.name);
        if !self.description.trim().is_empty() {
            write_toml_string(&mut out, "description", &self.description);
        }
        if let Some(ref author) = self.author
            && !author.trim().is_empty()
        {
            write_toml_string(&mut out, "author", author);
        }
        let appearance = match self.forced_dark {
            Some(true) => "dark",
            Some(false) => "light",
            None => "adaptive",
        };
        write_toml_string(&mut out, "appearance", appearance);
        out.push('\n');
        match self.forced_dark {
            Some(true) => write_palette_toml(&mut out, &self.dark),
            Some(false) => write_palette_toml(&mut out, &self.light),
            None => {
                out.push_str("[light]\n");
                write_palette_toml(&mut out, &self.light);
                out.push_str("\n[dark]\n");
                write_palette_toml(&mut out, &self.dark);
            }
        }
        out
    }
}

/// Save a custom theme atomically as `<themes_dir>/<slug>.toml`. Refuses to
/// overwrite built-in theme ids.
pub fn save_custom_theme(
    themes_dir: &Path,
    spec: &ThemeSpec,
) -> Result<std::path::PathBuf, String> {
    let slug = normalize_slug(&spec.id);
    if slug.is_empty() {
        return Err("Theme name must include at least one letter or number.".into());
    }
    if find_builtin(&slug).is_some() {
        return Err(format!(
            "\"{}\" is a built-in theme name. Pick another name for your custom theme.",
            spec.name
        ));
    }
    std::fs::create_dir_all(themes_dir)
        .map_err(|e| format!("could not create themes folder: {e}"))?;
    let path = themes_dir.join(format!("{slug}.toml"));
    let temp = themes_dir.join(format!("{slug}.toml.tmp"));
    let toml_text = spec.to_toml();
    std::fs::write(&temp, toml_text).map_err(|e| format!("could not write theme file: {e}"))?;
    std::fs::rename(&temp, &path).map_err(|e| format!("could not save theme file: {e}"))?;
    Ok(path)
}

/// Delete a custom theme file `<themes_dir>/<slug>.toml`. Built-in themes
/// cannot be deleted.
pub fn delete_custom_theme(themes_dir: &Path, id: &str) -> Result<(), String> {
    let slug = normalize_slug(id);
    if slug.is_empty() || find_builtin(&slug).is_some() {
        return Err("Built-in themes cannot be deleted.".into());
    }
    let path = themes_dir.join(format!("{slug}.toml"));
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("could not delete theme file: {e}")),
    }
}
