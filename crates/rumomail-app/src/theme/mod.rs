//! Design tokens: colours, glass layers, type scale, spacing, radii, motion,
//! metrics. Owner: design (G1).
//!
//! Views read the theme with `Theme::get(cx)` (a GPUI global) and never
//! hard-code colours or sizes (a test below scans `src/ui` for colour
//! literals), so light/dark, the system accent, Reduce Transparency and
//! Increase Contrast are each one `cx.set_global` + `cx.refresh_windows()`.
//!
//! ## The look
//!
//! A first-party macOS window: the **sidebar and chrome are glass** (the
//! window is opened with `WindowBackgroundAppearance::Blurred`, which at the
//! pinned GPUI rev puts a real `NSVisualEffectView`, behind-window blending,
//! under the content view; our translucent neutral fills are painted on top
//! of it), the **list and reader are calm, nearly opaque content surfaces**,
//! and palettes, popovers, toasts and the composer are **floating panels**:
//! rounded, hairline-bordered, with a one-pixel inner highlight and a soft
//! shadow. Greys are neutral. Colour is the system accent (selection, focus,
//! primary actions) and small account/label markers, nothing else.
//!
//! GPUI has no in-window backdrop filter, so a panel floating over the list
//! cannot blur the mail under it (and text bleeding through an unblurred
//! panel is illegible): [`Theme::glass_panel`] is therefore opaque and gets
//! its glass character from edge, highlight and shadow. Only
//! what sits directly on the window background ([`Theme::sidebar`],
//! [`Theme::glass_chrome`]) shows the blurred desktop.
//!
//! ## Token groups
//!
//! * **Glass** (translucent when [`Theme::glass`], else their solid
//!   fallbacks): `sidebar` = `glass_sidebar`, `glass_chrome` (toolbar, status
//!   bar), `elevated` = `glass_panel`. Solid fallbacks are always available
//!   as `sidebar_solid`, `chrome_solid`, `panel_solid`.
//! * **Content**: `background` = `surface_content` (reader), `surface`
//!   (thread list), `surface_raised` (cards on content).
//! * **Fills** on top of a surface: `surface_hover`, `surface_active`,
//!   `selection` (focused pane), `selection_inactive` (unfocused pane),
//!   `control_fill` / `control_fill_hover` (raised controls), `clear`.
//! * **Lines**: `border_subtle` < `border` (hairlines) < `border_strong`
//!   (inputs, buttons, panel edges), `border_focused` (focus ring),
//!   `highlight_inner` (the lit top edge of a panel or control).
//! * **Text**: `text`, `text_muted`, `text_faint`, `text_on_accent`.
//! * **Accent**: `accent` (readable as text and icons on every surface),
//!   `accent_fill` / `accent_fill_hover` (button fills; `text_on_accent`
//!   reads on them), `accent_subtle` (tinted backgrounds).
//! * **Semantic**: `danger`, `warning`, `success`, `star`.
//! * **Elevation**: [`Theme::shadow_popover`], [`Theme::shadow_modal`],
//!   [`Theme::shadow_panel`], [`Theme::shadow_control`].
//! * **Type scale**: [`text`] (11/12/13/14/15/19 px; the UI base is 13 px,
//!   the macOS body size). **Spacing**: [`space`], a 4 px grid. **Radii**:
//!   [`radius`]. **Motion**: [`motion`] + [`Theme::duration`].
//! * **Metrics**: fixed heights/widths (`row_height`, `titlebar_height`, ...).
//!
//! ## Following the system
//!
//! [`follow_system`] (called where the main window is created) reads the
//! system appearance through `rumomail-platform` (dark/light, accent colour,
//! Reduce Transparency, Increase Contrast, Reduce Motion), rebuilds the theme
//! and keeps doing so on every change. Tests and `--screenshot` never call
//! it: [`Theme::dark`] / [`Theme::light`] / [`Theme::resolve`] are pure and
//! solid (no glass, built-in accent), so renders are deterministic.

pub mod catalog;

pub use catalog::{
    ACCENT_SWATCHES, DARK_BG_SWATCHES, DEFAULT_THEME_ID, LIGHT_BG_SWATCHES, PaletteColors,
    RECOMMENDED_MONO_FONTS, RECOMMENDED_UI_FONTS, ThemePreview, ThemeSpec, builtin_themes,
    default_theme, delete_custom_theme, discover_themes, ensure_themes_folder, find_builtin,
    hsla_to_hex, load_theme_by_id, normalize_slug, parse_hex, parse_theme_toml, save_custom_theme,
};

use gpui::{
    App, BoxShadow, Global, Hsla, Pixels, Rgba, SharedString, Task, Window, WindowAppearance,
    WindowBackgroundAppearance, hsla, point, px,
};
use rumomail_core::platform::SystemAppearance;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Type scale in pixels. Use with `.text_size(text::SM)`.
pub mod text {
    use gpui::{Pixels, px};
    /// Counts, key hints, section headers.
    pub const XS: Pixels = px(11.);
    /// Secondary text: snippets, dates, metadata.
    pub const SM: Pixels = px(12.);
    /// Base UI size.
    pub const BASE: Pixels = px(13.);
    /// Message body text.
    pub const BODY: Pixels = px(14.);
    /// Pane titles.
    pub const LG: Pixels = px(15.);
    /// Conversation subject.
    pub const XL: Pixels = px(19.);
}

/// Spacing on a 4 px grid. Use with `.p(space::S2)`, `.gap(space::S1)`.
pub mod space {
    use gpui::{Pixels, px};
    pub const S0_5: Pixels = px(2.);
    pub const S1: Pixels = px(4.);
    pub const S1_5: Pixels = px(6.);
    pub const S2: Pixels = px(8.);
    pub const S3: Pixels = px(12.);
    pub const S4: Pixels = px(16.);
    pub const S5: Pixels = px(20.);
    pub const S6: Pixels = px(24.);
    pub const S8: Pixels = px(32.);
}

/// Corner radii, matched to current macOS. Use with `.rounded(radius::MD)`.
pub mod radius {
    use gpui::{Pixels, px};
    /// Key caps, badges.
    pub const SM: Pixels = px(5.);
    /// Buttons, inputs, rows.
    pub const MD: Pixels = px(7.);
    /// Popovers, cards, toasts.
    pub const LG: Pixels = px(11.);
    /// Modals, sheets.
    pub const XL: Pixels = px(16.);
    /// Pills and avatars.
    pub const FULL: Pixels = px(999.);

    /// Same scale by role.
    pub const CHIP: Pixels = SM;
    pub const CONTROL: Pixels = MD;
    pub const PANEL: Pixels = LG;
    pub const SHEET: Pixels = XL;
    /// The window's own corner (drawn by the system); inset panels that
    /// follow the window edge use this.
    pub const WINDOW: Pixels = px(16.);
}

/// Motion: short and restrained. Always go through [`Theme::duration`], which
/// returns zero under Reduce Motion.
pub mod motion {
    use std::time::Duration;
    /// Hover and press feedback.
    pub const FAST: Duration = Duration::from_millis(110);
    /// Popovers, toasts.
    pub const BASE: Duration = Duration::from_millis(180);
    /// Modals, pane changes.
    pub const SLOW: Duration = Duration::from_millis(260);
}

/// What the user asked for; `System` follows the macOS appearance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    /// Parse `UiConfig::theme` (`"dark"`, `"light"`, anything else = system).
    pub fn from_config(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "dark" => ThemeMode::Dark,
            "light" => ThemeMode::Light,
            _ => ThemeMode::System,
        }
    }

    pub fn as_config(self) -> &'static str {
        match self {
            ThemeMode::System => "system",
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::System => "System",
            ThemeMode::Light => "Light",
            ThemeMode::Dark => "Dark",
        }
    }

    /// The next mode in the cycle System → Light → Dark → System.
    pub fn next(self) -> Self {
        match self {
            ThemeMode::System => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::System,
        }
    }

    /// Whether this mode resolves to the dark palette under `appearance`.
    pub fn is_dark(self, appearance: WindowAppearance) -> bool {
        match self {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => matches!(
                appearance,
                WindowAppearance::Dark | WindowAppearance::VibrantDark
            ),
        }
    }
}

/// The inputs of the palette besides light/dark: what the system (and the
/// user's overrides in `UiConfig`) say. The default is the deterministic
/// one used by tests: solid, built-in accent, normal contrast.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ThemeEnv {
    /// The system accent colour; `None` uses the built-in accent.
    pub accent: Option<Hsla>,
    /// Glass sidebar/chrome over a blurred window. Off under Reduce
    /// Transparency, Increase Contrast, or when the user turned it off.
    pub translucent: bool,
    /// Increase Contrast: stronger lines, no low-contrast text.
    pub high_contrast: bool,
    /// Reduce Motion: [`Theme::duration`] returns zero.
    pub reduce_motion: bool,
    /// Reduce Transparency (the system setting itself, not the user's glass
    /// override): the motion layer drops its translucent sheen, specular
    /// sweeps and shimmers and draws flat, opaque materials
    /// (`ui/components/motion`).
    pub reduce_transparency: bool,
}

impl ThemeEnv {
    /// From the system's settings and the user's overrides
    /// (`UiConfig::translucency`, `UiConfig::high_contrast`).
    pub fn from_system(
        system: &SystemAppearance,
        translucency: Option<bool>,
        high_contrast: Option<bool>,
    ) -> Self {
        let high_contrast = system.high_contrast(high_contrast);
        Self {
            accent: system.accent.as_deref().and_then(hex_color),
            // Increase Contrast implies solid surfaces, as it does system-wide,
            // unless the user explicitly forces glass.
            translucent: system.translucent(translucency)
                && (!high_contrast || translucency == Some(true)),
            high_contrast,
            reduce_motion: system.reduce_motion,
            reduce_transparency: system.reduce_transparency,
        }
    }
}

/// User-configured font overrides from `[ui]` in `config.toml`. Kept
/// orthogonal to [`ThemeEnv`] so [`ThemeEnv`] stays `Copy` and font choices
/// survive switching colour themes or light/dark modes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FontOverrides {
    /// UI font family override (`None` = theme's font or `.SystemUIFont`).
    pub ui: Option<SharedString>,
    /// Monospace font family override (`None` = theme's font or `Menlo`).
    pub mono: Option<SharedString>,
    /// Reading body font size in pixels (`None` = default 15 px).
    pub body_size: Option<u32>,
}

impl FontOverrides {
    pub fn from_ui_config(ui: &rumomail_core::config::UiConfig) -> Self {
        let clean = |s: &Option<String>| -> Option<SharedString> {
            s.as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(|v| SharedString::from(v.to_owned()))
        };
        Self {
            ui: clean(&ui.font_ui),
            mono: clean(&ui.font_mono),
            // `UiConfig::default().font_size` is 14; treat 12..=20 as explicit
            // reading scale (default 14 maps to 15 px reading body for parity
            // with existing layout, or any custom size maps cleanly).
            body_size: (ui.font_size != 14).then_some(ui.font_size.clamp(12, 20)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Theme {
    /// Stable theme identifier (`"default"`, `"paper"`, `"nord"`, ...).
    pub id: SharedString,
    /// Display name of the active colour theme (`"Default"`, `"Paper"`, ...).
    pub name: SharedString,
    /// Full specification of the active colour theme (kept so mode changes
    /// and system appearance flips rebuild the same theme cleanly).
    pub spec: Arc<ThemeSpec>,
    /// Active user font overrides (preserved across theme & mode switches).
    pub fonts: FontOverrides,
    pub dark: bool,
    /// The mode that produced this palette.
    pub mode: ThemeMode,
    /// The system inputs that produced this palette.
    pub env: ThemeEnv,
    /// Whether the glass tokens are translucent (the window is blurred).
    pub glass: bool,
    pub high_contrast: bool,
    pub reduce_motion: bool,
    /// See [`ThemeEnv::reduce_transparency`].
    pub reduce_transparency: bool,

    // ---- surfaces ----
    /// Content background (reader pane). Opaque.
    pub background: Hsla,
    /// Same as `background`: the calm content surface.
    pub surface_content: Hsla,
    /// Thread list background. Nearly opaque.
    pub surface: Hsla,
    /// Cards and wells drawn on a content surface.
    pub surface_raised: Hsla,
    /// Sidebar (glass when [`Theme::glass`]). Same as `glass_sidebar`.
    pub sidebar: Hsla,
    /// Popovers, modals, toasts, tooltips. Same as `glass_panel`.
    pub elevated: Hsla,
    /// Dimming layer behind a modal.
    pub scrim: Hsla,

    // ---- glass ----
    /// Sidebar material: the blurred desktop shows through.
    pub glass_sidebar: Hsla,
    /// Toolbar and status bar material.
    pub glass_chrome: Hsla,
    /// Floating panels (palette, popovers, toasts, composer).
    pub glass_panel: Hsla,
    /// Solid fallbacks (Reduce Transparency), also usable for anything that
    /// must be opaque regardless.
    pub sidebar_solid: Hsla,
    pub chrome_solid: Hsla,
    pub panel_solid: Hsla,

    // ---- fills ----
    /// Hovered row / subtle fill.
    pub surface_hover: Hsla,
    /// Pressed row / button.
    pub surface_active: Hsla,
    /// Cursor row in the focused pane: a tint of the accent.
    pub selection: Hsla,
    /// Cursor row in an unfocused pane: neutral.
    pub selection_inactive: Hsla,
    /// Text-selection highlight inside inputs.
    pub text_selection: Hsla,
    /// Fully transparent (for "no fill" branches).
    pub clear: Hsla,
    /// The page a mail shown as designed (full HTML) is drawn on as its
    /// sender designed it: white in both modes. In dark mode the page is
    /// usually darkened instead ("Darken emails in dark mode"), and drawn
    /// on the card's own colour; the HTML is never inverted.
    pub mail_page: Hsla,
    /// Quiet text on [`Theme::mail_page`] ("Loading…").
    pub mail_page_text: Hsla,
    /// Where an image of a page shown as designed is loading, blocked or
    /// broken.
    pub mail_page_placeholder: Hsla,
    /// Selected text on [`Theme::mail_page`] (the page is light in both
    /// modes).
    pub mail_page_selection: Hsla,
    /// Over a photo on a darkened page: dims it to about 90 %.
    pub mail_page_dark_veil: Hsla,
    /// Under a dark logo on transparency on a darkened page, so it does
    /// not vanish: a soft light grey.
    pub mail_page_dark_plate: Hsla,
    /// Fill of a raised control (secondary button, search field, segmented
    /// control) on any surface, glass included.
    pub control_fill: Hsla,
    pub control_fill_hover: Hsla,

    // ---- lines ----
    /// The faintest separator (between rows, inside panels).
    pub border_subtle: Hsla,
    /// Hairlines between panes.
    pub border: Hsla,
    /// Inputs, secondary buttons, the edge of floating panels.
    pub border_strong: Hsla,
    /// Focus ring and the border of the pane that has keyboard focus.
    pub border_focused: Hsla,
    /// The lit inner top edge of panels and raised controls.
    pub highlight_inner: Hsla,
    /// **Light** of the glass (motion effects, `ui/components/motion`):
    /// peak of a specular sweep crossing a panel. Light panels are nearly
    /// white, so theirs is a faint accent glint rather than white on white.
    pub light_specular: Hsla,
    /// Peak of the shimmer crossing the (accent-tinted) selection.
    pub light_shimmer: Hsla,
    /// The sheen over the top of a glass panel.
    pub light_sheen: Hsla,
    /// The lit rim along a glass panel's top edge.
    pub light_rim: Hsla,

    // ---- text ----
    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_faint: Hsla,
    /// Text on `accent_fill` (and on `accent`).
    pub text_on_accent: Hsla,
    /// Glyphs on a saturated gradient tile (the Canvas mark), and the light
    /// plate under sender logos: white in both themes.
    pub on_tile: Hsla,

    // ---- semantic ----
    /// The system accent, adjusted so it reads as text and icons on every
    /// surface of this palette.
    pub accent: Hsla,
    pub accent_hover: Hsla,
    /// Same as `accent`: the accent as a text colour.
    pub accent_text: Hsla,
    /// The accent as a button fill; `text_on_accent` reads on it.
    pub accent_fill: Hsla,
    pub accent_fill_hover: Hsla,
    /// Tinted background for accent badges and the unread pill.
    pub accent_subtle: Hsla,
    pub danger: Hsla,
    pub warning: Hsla,
    pub success: Hsla,
    pub star: Hsla,
    /// One colour per account (`Account::color_index` modulo the length).
    pub account_colors: Vec<Hsla>,

    // ---- typography ----
    pub font_ui: SharedString,
    pub font_mono: SharedString,
    /// Reading body text size in pixels (default 15 px, configurable via
    /// Settings → General → Appearance → Reading text size).
    pub body_font_size: Pixels,

    // ---- metrics ----
    /// Height of one thread-list row. The list is a `uniform_list`, so every
    /// row must be exactly this tall.
    pub row_height: Pixels,
    /// Height of a compact row (sidebar entries, palette results, menus).
    pub compact_row_height: Pixels,
    pub sidebar_width: Pixels,
    pub list_width: Pixels,
    pub ai_panel_width: Pixels,
    pub titlebar_height: Pixels,
    pub statusbar_height: Pixels,
    /// Height of inputs and medium buttons.
    pub control_height: Pixels,
}

impl Global for Theme {}

/// `#rrggbb` / `#rgb` (any case) to a colour; `None` for anything else.
/// Colours stored by the app (account tags, label colours) are hex strings.
pub fn hex_color(hex: &str) -> Option<Hsla> {
    let hex = rumomail_core::color::normalize_hex(hex)?;
    u32::from_str_radix(hex.trim_start_matches('#'), 16)
        .ok()
        .map(|value| gpui::rgb(value).into())
}

// ---------------------------------------------------------------------------
// Colour maths (WCAG 2.x)
// ---------------------------------------------------------------------------

/// WCAG relative luminance of an opaque colour (alpha ignored).
pub fn relative_luminance(color: Hsla) -> f32 {
    let rgb = Rgba::from(color);
    let linear = |c: f32| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b)
}

/// WCAG contrast ratio of two opaque colours (1.0 ..= 21.0).
pub fn contrast_ratio(a: Hsla, b: Hsla) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// `top` painted over the opaque `bottom` (source-over, in sRGB space, which
/// is how the renderer blends).
pub fn composite(top: Hsla, bottom: Hsla) -> Hsla {
    let (t, b) = (Rgba::from(top), Rgba::from(bottom));
    let mix = |t: f32, b: f32| t * top.a + b * (1. - top.a);
    Rgba {
        r: mix(t.r, b.r),
        g: mix(t.g, b.g),
        b: mix(t.b, b.b),
        a: 1.,
    }
    .into()
}

/// Move `color`'s lightness (towards white when `lighten`, else towards
/// black) until it has at least `min` contrast with every one of `against`.
fn ensure_contrast(color: Hsla, against: &[Hsla], min: f32, lighten: bool) -> Hsla {
    let mut out = color;
    for _ in 0..100 {
        if against.iter().all(|bg| contrast_ratio(out, *bg) >= min) {
            break;
        }
        out.l = if lighten {
            (out.l + 0.01).min(1.)
        } else {
            (out.l - 0.01).max(0.)
        };
    }
    out
}

const WHITE: Hsla = Hsla {
    h: 0.,
    s: 0.,
    l: 1.,
    a: 1.,
};
const BLACK: Hsla = Hsla {
    h: 0.,
    s: 0.,
    l: 0.,
    a: 1.,
};

/// A neutral grey with the faint cool cast of the system greys.
fn grey(lightness: f32, alpha: f32) -> Hsla {
    hsla(240. / 360., 0.025, lightness, alpha)
}

impl Theme {
    /// The solid dark palette with the built-in accent (tests, screenshots).
    pub fn dark() -> Self {
        Self::build(ThemeMode::Dark, true, ThemeEnv::default())
    }

    /// The solid light palette with the built-in accent.
    pub fn light() -> Self {
        Self::build(ThemeMode::Light, false, ThemeEnv::default())
    }

    /// The palette for the built-in Default theme: a pure function of mode,
    /// darkness and the system inputs.
    pub fn build(mode: ThemeMode, dark: bool, env: ThemeEnv) -> Self {
        Self::build_from_spec(Arc::new(default_theme()), mode, dark, env)
    }

    /// Build a complete token palette from any built-in or custom [`ThemeSpec`],
    /// preserving glass translucency, High Contrast mode, and WCAG AA contrast
    /// guarantees over any wallpaper.
    pub fn build_from_spec(
        spec: Arc<ThemeSpec>,
        mode: ThemeMode,
        requested_dark: bool,
        env: ThemeEnv,
    ) -> Self {
        Self::build_with_fonts(spec, mode, requested_dark, env, FontOverrides::default())
    }

    /// [`Self::build_from_spec`] with user-configured [`FontOverrides`].
    pub fn build_with_fonts(
        spec: Arc<ThemeSpec>,
        mode: ThemeMode,
        requested_dark: bool,
        env: ThemeEnv,
        fonts: FontOverrides,
    ) -> Self {
        let dark = spec.resolve_dark(requested_dark);
        let glass = env.translucent;
        let hc = env.high_contrast;
        let pal = spec.palette(dark);

        // ---- base surfaces (theme overrides fall back to neutral macOS greys) ----
        let (default_bg, default_list, default_raised) = if dark {
            (grey(0.118, 1.), grey(0.132, 0.95), grey(0.165, 1.))
        } else {
            (grey(1.0, 1.), grey(0.972, 0.95), grey(0.962, 1.))
        };
        let (default_sidebar_solid, default_chrome_solid, default_panel_solid) = if dark {
            (grey(0.145, 1.), grey(0.158, 1.), grey(0.172, 1.))
        } else {
            (grey(0.948, 1.), grey(0.962, 1.), grey(0.992, 1.))
        };
        let background = pal.background.map(|c| c.alpha(1.)).unwrap_or(default_bg);
        let list_solid = pal
            .surface
            .map(|c| c.alpha(1.))
            .unwrap_or_else(|| default_list.alpha(1.));
        let list = list_solid.alpha(0.95);
        let raised = pal
            .surface_raised
            .map(|c| c.alpha(1.))
            .unwrap_or(default_raised);
        let sidebar_solid = pal
            .sidebar
            .map(|c| c.alpha(1.))
            .unwrap_or(default_sidebar_solid);
        let chrome_solid = pal
            .chrome
            .map(|c| c.alpha(1.))
            .unwrap_or(default_chrome_solid);
        let panel_solid = pal
            .panel
            .map(|c| c.alpha(1.))
            .unwrap_or(default_panel_solid);

        // Alphas are as low as WCAG AA allows for `text_muted` over the
        // worst backdrop (white behind dark glass, black behind light
        // glass); see `glass_keeps_text_readable_over_any_wallpaper`.
        let (glass_sidebar, glass_chrome, glass_panel) = if dark {
            let gs = pal.glass_sidebar.unwrap_or_else(|| {
                if pal.sidebar.is_some() {
                    sidebar_solid.alpha(0.86)
                } else {
                    grey(0.10, 0.82)
                }
            });
            let gc = pal.glass_chrome.unwrap_or_else(|| {
                if pal.chrome.is_some() {
                    chrome_solid.alpha(0.89)
                } else {
                    grey(0.125, 0.86)
                }
            });
            (gs, gc, panel_solid)
        } else {
            let gs = pal.glass_sidebar.unwrap_or_else(|| {
                if pal.sidebar.is_some() {
                    sidebar_solid.alpha(0.86)
                } else {
                    grey(0.955, 0.83)
                }
            });
            let gc = pal.glass_chrome.unwrap_or_else(|| {
                if pal.chrome.is_some() {
                    chrome_solid.alpha(0.89)
                } else {
                    grey(0.975, 0.87)
                }
            });
            (gs, gc, panel_solid)
        };
        let surface = if glass { list } else { list_solid };
        let (sidebar, chrome, panel) = if glass {
            (glass_sidebar, glass_chrome, glass_panel)
        } else {
            (sidebar_solid, chrome_solid, panel_solid)
        };

        // ---- worst-case composited surfaces for contrast verification ----
        let worst = if dark { WHITE } else { BLACK };
        let seen = |surfaces: &[Hsla]| -> Vec<Hsla> {
            surfaces.iter().map(|s| composite(*s, worst)).collect()
        };
        let content = seen(&[
            background,
            surface,
            raised,
            panel,
            sidebar_solid,
            chrome_solid,
            panel_solid,
        ]);
        let glassy = seen(&[sidebar, chrome]);
        let mut all_seen = content.clone();
        all_seen.extend_from_slice(&glassy);

        // ---- text ----
        let (mut text, mut text_muted, mut text_faint) = if dark {
            (
                pal.text.map(|c| c.alpha(1.)).unwrap_or(grey(0.93, 1.)),
                pal.text_muted
                    .map(|c| c.alpha(1.))
                    .unwrap_or(grey(0.70, 1.)),
                pal.text_faint
                    .map(|c| c.alpha(1.))
                    .unwrap_or(grey(0.585, 1.)),
            )
        } else {
            (
                pal.text.map(|c| c.alpha(1.)).unwrap_or(grey(0.105, 1.)),
                pal.text_muted
                    .map(|c| c.alpha(1.))
                    .unwrap_or(grey(0.33, 1.)),
                pal.text_faint
                    .map(|c| c.alpha(1.))
                    .unwrap_or(grey(0.435, 1.)),
            )
        };
        if hc {
            text = if dark { WHITE } else { BLACK };
            text_faint = text_muted;
            text_muted = if dark { grey(0.84, 1.) } else { grey(0.20, 1.) };
        }
        // Guarantee WCAG contrast even on custom or tinted palettes.
        text = ensure_contrast(text, &all_seen, 7.0, dark);
        text_muted = ensure_contrast(text_muted, &all_seen, 4.5, dark);
        text_faint = ensure_contrast(text_faint, &content, 4.5, dark);
        text_faint = ensure_contrast(text_faint, &glassy, 3.0, dark);

        // ---- lines and fills: translucent ink, so they sit on any surface ----
        let ink = if dark { WHITE } else { BLACK };
        let line = |normal: f32, strong: f32| ink.alpha(if hc { strong } else { normal });
        let (default_border_subtle, default_border, default_border_strong) = if dark {
            (line(0.055, 0.22), line(0.09, 0.34), line(0.16, 0.55))
        } else {
            (line(0.055, 0.25), line(0.10, 0.38), line(0.17, 0.60))
        };
        let border_subtle = if hc {
            default_border_subtle
        } else {
            pal.border_subtle.unwrap_or(default_border_subtle)
        };
        let border = if hc {
            default_border
        } else {
            pal.border.unwrap_or(default_border)
        };
        let border_strong = if hc {
            default_border_strong
        } else {
            pal.border_strong.unwrap_or(default_border_strong)
        };
        let (surface_hover, surface_active, selection_inactive) = if dark {
            (ink.alpha(0.06), ink.alpha(0.10), ink.alpha(0.10))
        } else {
            (ink.alpha(0.045), ink.alpha(0.08), ink.alpha(0.075))
        };
        let highlight_inner = WHITE.alpha(if dark { 0.09 } else { 0.75 });
        let (light_shimmer, light_sheen, light_rim) = if dark {
            (WHITE.alpha(0.16), WHITE.alpha(0.045), WHITE.alpha(0.10))
        } else {
            (WHITE.alpha(0.55), WHITE.alpha(0.65), WHITE.alpha(0.9))
        };
        let (control_fill, control_fill_hover) = if dark {
            (WHITE.alpha(0.075), WHITE.alpha(0.12))
        } else {
            (WHITE.alpha(0.78), WHITE.alpha(0.98))
        };

        // ---- accent ----
        let default_accent = if dark {
            hsla(211. / 360., 1.0, 0.52, 1.)
        } else {
            hsla(211. / 360., 1.0, 0.50, 1.)
        };
        let system = if let Some(theme_accent) = pal.accent {
            theme_accent
        } else if spec.uses_system_accent {
            env.accent.unwrap_or(default_accent)
        } else {
            default_accent
        };
        let system = Hsla { a: 1., ..system };
        // As text and icons: readable on the content surfaces (AA), and at
        // least "large text" readable on glass over the worst backdrop.
        let accent = ensure_contrast(system, &content, 4.5, dark);
        let accent = ensure_contrast(accent, &glassy, 3.0, dark);
        let accent_hover = Hsla {
            l: if dark {
                (accent.l + 0.06).min(0.95)
            } else {
                (accent.l - 0.06).max(0.05)
            },
            ..accent
        };
        // As a fill: white text when the hue allows it, dark text otherwise
        // (yellow, light graphite, bright frost).
        let dark_ink = grey(0.08, 1.);
        let (accent_fill, text_on_accent) = {
            let darkened = ensure_contrast(system, &[WHITE], 4.5, false);
            if (system.l - darkened.l) <= 0.16 {
                (darkened, WHITE)
            } else {
                (ensure_contrast(system, &[dark_ink], 4.5, true), dark_ink)
            }
        };
        let accent_fill_hover = Hsla {
            l: if text_on_accent == WHITE {
                (accent_fill.l - 0.05).max(0.)
            } else {
                (accent_fill.l + 0.05).min(1.)
            },
            ..accent_fill
        };
        let tint = |alpha: f32| Hsla { a: alpha, ..system };
        // The cursor row: an opaque wash of the accent's hue whose lightness
        // is set so `text_muted` (snippets, dates) still meets AA on it,
        // whatever the hue and whatever is behind the surface.
        let base_selection = pal.selection.map(|c| c.alpha(1.)).unwrap_or_else(|| {
            if dark {
                hsla(system.h, system.s.min(0.62) * 0.85, 0.27, 1.)
            } else {
                hsla(system.h, system.s.min(0.95), 0.905, 1.)
            }
        });
        let selection = ensure_contrast(base_selection, &[text_muted], 4.6, !dark);

        let mut semantic = if dark {
            [
                pal.danger.unwrap_or(hsla(3. / 360., 0.92, 0.66, 1.)),
                pal.warning.unwrap_or(hsla(36. / 360., 0.92, 0.60, 1.)),
                pal.success.unwrap_or(hsla(140. / 360., 0.55, 0.56, 1.)),
                pal.star.unwrap_or(hsla(46. / 360., 0.96, 0.58, 1.)),
            ]
        } else {
            [
                pal.danger.unwrap_or(hsla(3. / 360., 0.78, 0.46, 1.)),
                pal.warning.unwrap_or(hsla(30. / 360., 0.94, 0.36, 1.)),
                pal.success.unwrap_or(hsla(142. / 360., 0.64, 0.29, 1.)),
                pal.star.unwrap_or(hsla(40. / 360., 0.96, 0.44, 1.)),
            ]
        };
        for color in &mut semantic[..3] {
            *color = ensure_contrast(color.alpha(1.), &content, 4.5, dark);
        }
        let [danger, warning, success, star] = semantic;

        let account_colors = pal
            .account_colors
            .clone()
            .filter(|list| !list.is_empty())
            .unwrap_or_else(|| account_palette(dark));
        let font_ui = fonts
            .ui
            .clone()
            .or_else(|| pal.font_ui.clone())
            .unwrap_or_else(|| ".SystemUIFont".into());
        let font_mono = fonts
            .mono
            .clone()
            .or_else(|| pal.font_mono.clone())
            .unwrap_or_else(|| "Menlo".into());
        let body_font_size = px(fonts.body_size.map_or(15., |s| s.clamp(12, 20) as f32));

        Self {
            id: SharedString::from(spec.id.clone()),
            name: SharedString::from(spec.name.clone()),
            spec,
            fonts,
            dark,
            mode,
            env,
            glass,
            high_contrast: hc,
            reduce_motion: env.reduce_motion,
            reduce_transparency: env.reduce_transparency,
            background,
            surface_content: background,
            surface,
            surface_raised: raised,
            sidebar,
            elevated: panel,
            scrim: BLACK.alpha(if dark { 0.42 } else { 0.20 }),
            glass_sidebar: sidebar,
            glass_chrome: chrome,
            glass_panel: panel,
            sidebar_solid,
            chrome_solid,
            panel_solid,
            surface_hover,
            surface_active,
            selection,
            selection_inactive,
            text_selection: tint(if dark { 0.42 } else { 0.28 }),
            clear: ink.alpha(0.),
            mail_page: gpui::white(),
            mail_page_text: gpui::hsla(0., 0., 0.42, 1.),
            mail_page_placeholder: gpui::hsla(0., 0., 0.5, 0.12),
            mail_page_selection: gpui::hsla(0.58, 0.9, 0.55, 0.3),
            mail_page_dark_veil: BLACK.alpha(0.1),
            mail_page_dark_plate: grey(0.8, 1.),
            control_fill,
            control_fill_hover,
            border_subtle,
            border,
            border_strong,
            border_focused: accent,
            highlight_inner,
            light_specular: if dark {
                WHITE.alpha(0.085)
            } else {
                accent.alpha(0.07)
            },
            light_shimmer,
            light_sheen,
            light_rim,
            text,
            text_muted,
            text_faint,
            text_on_accent,
            on_tile: WHITE,
            accent,
            accent_hover,
            accent_text: accent,
            accent_fill,
            accent_fill_hover,
            accent_subtle: tint(if dark { 0.22 } else { 0.13 }),
            danger,
            warning,
            success,
            star,
            account_colors,
            font_ui,
            font_mono,
            body_font_size,
            row_height: px(54.),
            compact_row_height: px(28.),
            sidebar_width: px(224.),
            list_width: px(400.),
            ai_panel_width: px(340.),
            titlebar_height: px(44.),
            statusbar_height: px(24.),
            control_height: px(28.),
        }
    }

    /// The solid palette for `mode` under the given window appearance.
    pub fn resolve(mode: ThemeMode, appearance: WindowAppearance) -> Self {
        Self::build(mode, mode.is_dark(appearance), ThemeEnv::default())
    }

    /// The solid palette for a specific [`ThemeSpec`], `mode`, and font overrides.
    pub fn resolve_with_fonts(
        spec: Arc<ThemeSpec>,
        mode: ThemeMode,
        appearance: WindowAppearance,
        fonts: FontOverrides,
    ) -> Self {
        Self::build_with_fonts(
            spec,
            mode,
            mode.is_dark(appearance),
            ThemeEnv::default(),
            fonts,
        )
    }

    /// The solid palette for a specific [`ThemeSpec`] and `mode`.
    pub fn resolve_with_spec(
        spec: Arc<ThemeSpec>,
        mode: ThemeMode,
        appearance: WindowAppearance,
    ) -> Self {
        Self::resolve_with_fonts(spec, mode, appearance, FontOverrides::default())
    }

    /// The palette for `mode` under the system's settings and the user's
    /// overrides (`UiConfig::translucency`, `UiConfig::high_contrast`).
    pub fn from_system(
        mode: ThemeMode,
        system: &SystemAppearance,
        translucency: Option<bool>,
        high_contrast: Option<bool>,
    ) -> Self {
        Self::from_system_with_spec(
            Arc::new(default_theme()),
            mode,
            system,
            translucency,
            high_contrast,
        )
    }

    /// [`Self::from_system`] for an explicit [`ThemeSpec`] and font overrides.
    pub fn from_system_with_fonts(
        spec: Arc<ThemeSpec>,
        mode: ThemeMode,
        system: &SystemAppearance,
        translucency: Option<bool>,
        high_contrast: Option<bool>,
        fonts: FontOverrides,
    ) -> Self {
        let dark = match mode {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => system.dark,
        };
        Self::build_with_fonts(
            spec,
            mode,
            dark,
            ThemeEnv::from_system(system, translucency, high_contrast),
            fonts,
        )
    }

    /// [`Self::from_system`] for an explicit [`ThemeSpec`].
    pub fn from_system_with_spec(
        spec: Arc<ThemeSpec>,
        mode: ThemeMode,
        system: &SystemAppearance,
        translucency: Option<bool>,
        high_contrast: Option<bool>,
    ) -> Self {
        Self::from_system_with_fonts(
            spec,
            mode,
            system,
            translucency,
            high_contrast,
            FontOverrides::default(),
        )
    }

    /// The same palette with other system inputs.
    pub fn with_env(&self, env: ThemeEnv) -> Self {
        Self::build_with_fonts(
            self.spec.clone(),
            self.mode,
            self.dark,
            env,
            self.fonts.clone(),
        )
    }

    /// The active theme. Panics if [`Theme::install`] has not run, which is a
    /// startup-order bug.
    pub fn get(cx: &App) -> &Theme {
        cx.global::<Theme>()
    }

    pub fn install(theme: Theme, cx: &mut App) {
        cx.set_global(theme);
    }

    /// Switch mode at runtime (settings, `ToggleTheme`). Keeps the active
    /// colour theme, font overrides, and system inputs (accent, glass, contrast).
    pub fn set_mode(mode: ThemeMode, cx: &mut App) {
        let (spec, env, fonts) = cx
            .try_global::<Theme>()
            .map(|t| (t.spec.clone(), t.env, t.fonts.clone()))
            .unwrap_or_else(|| {
                (
                    Arc::new(default_theme()),
                    ThemeEnv::default(),
                    FontOverrides::default(),
                )
            });
        let dark = match (mode, cx.try_global::<SystemFollower>()) {
            (ThemeMode::System, Some(follower)) => follower.last.dark,
            _ => mode.is_dark(cx.window_appearance()),
        };
        Self::apply(Self::build_with_fonts(spec, mode, dark, env, fonts), cx);
    }

    /// Switch the active colour theme at runtime. Keeps the current mode
    /// (System / Light / Dark), font overrides, and system inputs.
    pub fn set_spec(spec: Arc<ThemeSpec>, cx: &mut App) {
        let (mode, env, fonts) = cx
            .try_global::<Theme>()
            .map(|t| (t.mode, t.env, t.fonts.clone()))
            .unwrap_or_default();
        let dark = match (mode, cx.try_global::<SystemFollower>()) {
            (ThemeMode::System, Some(follower)) => follower.last.dark,
            _ => mode.is_dark(cx.window_appearance()),
        };
        Self::apply(Self::build_with_fonts(spec, mode, dark, env, fonts), cx);
    }

    /// Update the user's font overrides at runtime, keeping the active colour
    /// theme, mode, and system inputs.
    pub fn set_fonts(fonts: FontOverrides, cx: &mut App) {
        let (spec, mode, env, dark) = cx
            .try_global::<Theme>()
            .map(|t| (t.spec.clone(), t.mode, t.env, t.dark))
            .unwrap_or_else(|| {
                (
                    Arc::new(default_theme()),
                    ThemeMode::default(),
                    ThemeEnv::default(),
                    false,
                )
            });
        Self::apply(Self::build_with_fonts(spec, mode, dark, env, fonts), cx);
    }

    /// Switch to the theme named `id` (built-in or custom in `themes_dir`).
    /// Falls back to Default if `id` is not found; returns the applied spec.
    pub fn set_by_id(id: &str, themes_dir: Option<&Path>, cx: &mut App) -> Arc<ThemeSpec> {
        let spec = Arc::new(load_theme_by_id(id, themes_dir).unwrap_or_else(default_theme));
        Self::set_spec(spec.clone(), cx);
        spec
    }

    /// Cycle to the next available colour theme (built-in + custom). Returns
    /// the newly applied [`ThemeSpec`].
    pub fn cycle_theme(themes_dir: Option<&Path>, cx: &mut App) -> Arc<ThemeSpec> {
        let all = discover_themes(themes_dir);
        let current_id = cx
            .try_global::<Theme>()
            .map(|t| t.id.as_ref())
            .unwrap_or(DEFAULT_THEME_ID);
        let next_index = all
            .iter()
            .position(|t| t.id == current_id)
            .map_or(0, |i| (i + 1) % all.len());
        let spec = Arc::new(
            all.into_iter()
                .nth(next_index)
                .unwrap_or_else(default_theme),
        );
        Self::set_spec(spec.clone(), cx);
        spec
    }

    /// Called when the window's appearance flips. No-op unless the mode is
    /// `System` and the palette actually changes.
    pub fn sync_with_system(window: &Window, cx: &mut App) {
        let current = Theme::get(cx);
        if current.mode != ThemeMode::System {
            return;
        }
        let requested_dark = ThemeMode::System.is_dark(window.appearance());
        let dark = current.spec.resolve_dark(requested_dark);
        if dark != current.dark {
            let theme = Self::build_with_fonts(
                current.spec.clone(),
                ThemeMode::System,
                requested_dark,
                current.env,
                current.fonts.clone(),
            );
            Self::apply(theme, cx);
        }
    }

    /// The system's settings changed (`PlatformEvent::AppearanceChanged`):
    /// rebuild with the current theme, mode, fonts and stored overrides.
    pub fn apply_system(system: &SystemAppearance, cx: &mut App) {
        let (translucency, high_contrast) = cx
            .try_global::<SystemFollower>()
            .map(|f| (f.translucency, f.high_contrast))
            .unwrap_or_default();
        if cx.has_global::<SystemFollower>() {
            cx.global_mut::<SystemFollower>().last = system.clone();
        }
        let (spec, mode, fonts) = cx
            .try_global::<Theme>()
            .map(|t| (t.spec.clone(), t.mode, t.fonts.clone()))
            .unwrap_or_else(|| {
                (
                    Arc::new(default_theme()),
                    ThemeMode::default(),
                    FontOverrides::default(),
                )
            });
        Self::apply(
            Self::from_system_with_fonts(spec, mode, system, translucency, high_contrast, fonts),
            cx,
        );
    }

    fn apply(theme: Theme, cx: &mut App) {
        let background = theme.window_background();
        cx.set_global(theme);
        // After the current update, when no window is borrowed.
        cx.defer(move |cx| {
            for handle in cx.windows() {
                handle
                    .update(cx, |_, window, _| {
                        window.set_background_appearance(background);
                    })
                    .ok();
            }
        });
        cx.refresh_windows();
    }

    /// What `WindowOptions::window_background` must be for this palette:
    /// blurred while the glass tokens are translucent, opaque otherwise.
    pub fn window_background(&self) -> WindowBackgroundAppearance {
        if self.glass {
            WindowBackgroundAppearance::Blurred
        } else {
            WindowBackgroundAppearance::Opaque
        }
    }

    /// `duration`, or zero under Reduce Motion.
    pub fn duration(&self, duration: Duration) -> Duration {
        if self.reduce_motion {
            Duration::ZERO
        } else {
            duration
        }
    }

    /// A decorative colour from the theme's own palette (avatars of
    /// correspondents). For an **account**, use [`Self::account_tag`].
    pub fn account_color(&self, color_index: u8) -> Hsla {
        self.account_colors[color_index as usize % self.account_colors.len()]
    }

    /// The colour that identifies an account everywhere (sidebar, row
    /// markers, From picker, palette): the user's choice, else the
    /// account's palette slot. Always goes through `Account::tag_color`, so
    /// every surface agrees.
    pub fn account_tag(&self, account: &rumomail_core::Account) -> Hsla {
        hex_color(&account.tag_color()).unwrap_or_else(|| self.account_color(account.color_index))
    }

    /// A label's colour: the local override, else Gmail's; `None` when the
    /// label has neither (draw it with `text_faint`).
    pub fn label_color(&self, label: &rumomail_core::Label) -> Option<Hsla> {
        label
            .effective_color()
            .and_then(|c| hex_color(&c.background))
    }

    /// The lit top edge drawn inside a panel or raised control.
    fn inner_highlight(&self) -> BoxShadow {
        BoxShadow {
            color: self.highlight_inner,
            offset: point(px(0.), px(1.)),
            blur_radius: px(0.),
            spread_radius: px(0.),
            inset: true,
        }
    }

    /// Shadow for popovers, menus, toasts and tooltips: soft and close, with
    /// the inner highlight.
    pub fn shadow_popover(&self) -> Vec<BoxShadow> {
        let a = if self.dark { 0.42 } else { 0.13 };
        vec![
            shadow(0., 10., 30., hsla(0., 0., 0., a)),
            shadow(0., 1., 3., hsla(0., 0., 0., a * 0.55)),
            self.inner_highlight(),
        ]
    }

    /// Shadow for modals (command palette, settings, composer): wide and
    /// soft, with the inner highlight.
    pub fn shadow_modal(&self) -> Vec<BoxShadow> {
        let a = if self.dark { 0.50 } else { 0.18 };
        vec![
            shadow(0., 28., 72., hsla(0., 0., 0., a)),
            shadow(0., 4., 12., hsla(0., 0., 0., a * 0.45)),
            self.inner_highlight(),
        ]
    }

    /// Same as [`Self::shadow_popover`]: the elevation of a floating glass
    /// panel.
    pub fn shadow_panel(&self) -> Vec<BoxShadow> {
        self.shadow_popover()
    }

    /// A raised control (secondary button, search field): a whisper of
    /// depth and the inner highlight.
    pub fn shadow_control(&self) -> Vec<BoxShadow> {
        let a = if self.dark { 0.28 } else { 0.07 };
        vec![
            shadow(0., 1., 1.5, hsla(0., 0., 0., a)),
            self.inner_highlight(),
        ]
    }

    /// The shadow a sliding pane's edge casts on the content beside it, at
    /// full speed (`ui/components/motion/slide`).
    pub fn shadow_edge(&self) -> Hsla {
        hsla(0., 0., 0., if self.dark { 0.75 } else { 0.26 })
    }

    /// A shortcut-hint badge: lifted just off whatever it overlaps. No
    /// inner highlight (its fill is the text colour).
    pub fn shadow_badge(&self) -> Vec<BoxShadow> {
        let a = if self.dark { 0.55 } else { 0.20 };
        vec![
            shadow(0., 1., 2., hsla(0., 0., 0., a)),
            shadow(0., 2., 6., hsla(0., 0., 0., a * 0.6)),
        ]
    }
}

fn shadow(x: f32, y: f32, blur: f32, color: Hsla) -> BoxShadow {
    BoxShadow {
        color,
        offset: point(px(x), px(y)),
        blur_radius: px(blur),
        spread_radius: px(0.),
        inset: false,
    }
}

/// Eight marker colours in the order of the system palette (blue, green,
/// orange, purple, pink, teal, yellow-green, red), tuned per appearance.
fn account_palette(dark: bool) -> Vec<Hsla> {
    let (saturation, lightness) = if dark { (0.62, 0.64) } else { (0.66, 0.45) };
    [211., 142., 28., 274., 338., 188., 96., 4.]
        .into_iter()
        .map(|hue: f32| hsla(hue / 360., saturation, lightness, 1.))
        .collect()
}

// ---------------------------------------------------------------------------
// Following the system
// ---------------------------------------------------------------------------

/// Keeps the theme in step with the system. Installed by [`follow_system`].
struct SystemFollower {
    last: SystemAppearance,
    translucency: Option<bool>,
    high_contrast: Option<bool>,
    _source: Option<rumomail_platform::appearance::SystemAppearanceSource>,
    _task: Option<Task<()>>,
}

impl Global for SystemFollower {}

/// Read the current system appearance once (no notification observers yet)
/// and install the matching theme. Call [`watch_system`] after the first frame
/// to start observing live changes without paying for
/// `NSDistributedNotificationCenter` IPC before the window paints.
pub fn apply_system_snapshot(
    translucency: Option<bool>,
    high_contrast: Option<bool>,
    cx: &mut App,
) {
    if cx.has_global::<SystemFollower>() {
        set_overrides(translucency, high_contrast, cx);
        return;
    }
    let system = rumomail_platform::appearance::read();
    cx.set_global(SystemFollower {
        last: system.clone(),
        translucency,
        high_contrast,
        _source: None,
        _task: None,
    });
    Theme::apply_system(&system, cx);
}

/// Start watching the system appearance for live changes. Call after the first
/// frame when [`apply_system_snapshot`] was used at startup. Idempotent.
pub fn watch_system(cx: &mut App) {
    let already_watching = cx
        .try_global::<SystemFollower>()
        .is_some_and(|f| f._source.is_some());
    if already_watching {
        return;
    }
    let events = std::sync::Arc::new(rumomail_core::event::EventBus::default());
    let changes = events.subscribe();
    let source = rumomail_platform::appearance::SystemAppearanceSource::new(Some(events));
    let system = rumomail_core::platform::AppearanceSource::appearance(&source);
    let task = cx.spawn(async move |cx| {
        while let Ok(event) = changes.recv().await {
            if let rumomail_core::platform::PlatformEvent::AppearanceChanged { appearance } = event
            {
                cx.update(|cx| Theme::apply_system(&appearance, cx));
            }
        }
    });
    if cx.has_global::<SystemFollower>() {
        let changed = {
            let follower = cx.global_mut::<SystemFollower>();
            let changed = follower.last != system;
            follower.last = system.clone();
            follower._source = Some(source);
            follower._task = Some(task);
            changed
        };
        if changed {
            Theme::apply_system(&system, cx);
        }
    } else {
        cx.set_global(SystemFollower {
            last: system.clone(),
            translucency: None,
            high_contrast: None,
            _source: Some(source),
            _task: Some(task),
        });
        Theme::apply_system(&system, cx);
    }
}

/// Adopt the system's appearance now (dark/light, accent colour, Reduce
/// Transparency, Increase Contrast, Reduce Motion) and rebuild the theme on
/// every later change. `translucency` / `high_contrast` are the user's
/// overrides from `UiConfig` (`None` follows the system). Idempotent; call
/// it before the main window is created so [`Theme::window_background`] is
/// already right for `WindowOptions`. Main thread only (it is the app
/// thread). Not called by tests: they keep the deterministic solid palette.
pub fn follow_system(translucency: Option<bool>, high_contrast: Option<bool>, cx: &mut App) {
    apply_system_snapshot(translucency, high_contrast, cx);
    watch_system(cx);
}

/// Change the user's overrides (Settings: "Translucent sidebar", "Increase
/// contrast"; `None` follows the system) and rebuild the theme. Works with
/// or without [`follow_system`].
pub fn set_overrides(translucency: Option<bool>, high_contrast: Option<bool>, cx: &mut App) {
    if !cx.has_global::<SystemFollower>() {
        cx.set_global(SystemFollower {
            last: SystemAppearance {
                dark: cx.try_global::<Theme>().is_none_or(|t| t.dark),
                // Without a system source the baseline is solid.
                reduce_transparency: true,
                ..SystemAppearance::default()
            },
            translucency: None,
            high_contrast: None,
            _source: None,
            _task: None,
        });
    }
    let follower = cx.global_mut::<SystemFollower>();
    follower.translucency = translucency;
    follower.high_contrast = high_contrast;
    let system = follower.last.clone();
    Theme::apply_system(&system, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accents() -> Vec<Option<Hsla>> {
        // None, then the system's choices: blue, purple, pink, red, orange,
        // yellow, green, graphite (light and dark variants are close).
        let mut all = vec![None];
        for hex in [
            "#007aff", "#0a84ff", "#a550a7", "#f74f9e", "#ff5257", "#f7821b", "#ffc600", "#62ba46",
            "#8c8c8c", "#989898",
        ] {
            all.push(Some(hex_color(hex).unwrap()));
        }
        all
    }

    fn variants() -> Vec<Theme> {
        let mut all = Vec::new();
        for dark in [true, false] {
            for translucent in [false, true] {
                for high_contrast in [false, true] {
                    for accent in accents() {
                        all.push(Theme::build(
                            ThemeMode::System,
                            dark,
                            ThemeEnv {
                                accent,
                                translucent,
                                high_contrast,
                                reduce_motion: false,
                                reduce_transparency: false,
                            },
                        ));
                    }
                }
            }
        }
        all
    }

    #[test]
    fn palettes_are_complete_and_cycle() {
        for theme in [Theme::dark(), Theme::light()] {
            assert_eq!(theme.account_colors.len(), 8);
            assert_eq!(theme.account_color(0), theme.account_color(8));
            assert_ne!(theme.account_color(0), theme.account_color(1));
            assert!(theme.row_height > px(0.));
            // Two outer shadows and the inner highlight.
            assert_eq!(theme.shadow_popover().len(), 3);
            assert!(theme.shadow_modal().iter().any(|s| s.inset));
            assert!(!theme.glass, "the default palette is solid");
            assert_eq!(
                theme.window_background(),
                WindowBackgroundAppearance::Opaque
            );
        }
        assert!(Theme::dark().dark);
        assert!(!Theme::light().dark);
    }

    #[test]
    fn mode_resolution_follows_the_system_only_when_asked() {
        use WindowAppearance::*;
        assert!(ThemeMode::System.is_dark(Dark));
        assert!(ThemeMode::System.is_dark(VibrantDark));
        assert!(!ThemeMode::System.is_dark(Light));
        assert!(ThemeMode::Dark.is_dark(Light));
        assert!(!ThemeMode::Light.is_dark(Dark));
        let theme = Theme::resolve(ThemeMode::System, Dark);
        assert!(theme.dark);
        assert_eq!(theme.mode, ThemeMode::System);
        assert_eq!(ThemeMode::from_config("Dark"), ThemeMode::Dark);
        assert_eq!(ThemeMode::from_config("nonsense"), ThemeMode::System);
        assert_eq!(ThemeMode::Light.next().next().next(), ThemeMode::Light);
        for mode in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
            assert_eq!(ThemeMode::from_config(mode.as_config()), mode);
        }
    }

    #[test]
    fn colour_maths_matches_wcag() {
        assert!((contrast_ratio(WHITE, BLACK) - 21.).abs() < 0.01);
        assert!((contrast_ratio(WHITE, WHITE) - 1.).abs() < 0.001);
        // #767676 on white is the canonical 4.54:1.
        let grey = hex_color("#767676").unwrap();
        assert!((contrast_ratio(grey, WHITE) - 4.54).abs() < 0.03);
        let half = composite(BLACK.alpha(0.5), WHITE);
        assert!((half.l - 0.5).abs() < 0.01);
        assert_eq!(composite(BLACK, WHITE).l, 0.);
    }

    /// The surfaces text is drawn on, each over white and over black (what
    /// a translucent surface can have behind it), as opaque colours.
    fn seen_surfaces(theme: &Theme) -> Vec<(&'static str, Hsla)> {
        let mut seen = Vec::new();
        for (name, surface) in [
            ("background", theme.background),
            ("surface", theme.surface),
            ("surface_raised", theme.surface_raised),
            ("sidebar", theme.sidebar),
            ("glass_chrome", theme.glass_chrome),
            ("elevated", theme.elevated),
            ("sidebar_solid", theme.sidebar_solid),
            ("chrome_solid", theme.chrome_solid),
            ("panel_solid", theme.panel_solid),
        ] {
            for backdrop in [WHITE, BLACK] {
                seen.push((name, composite(surface, backdrop)));
            }
        }
        seen
    }

    /// WCAG AA for body text (4.5:1) for `text` and `text_muted`, and the
    /// large-text / UI-component level (3:1) for `text_faint`, on every
    /// surface, over a white and over a black wallpaper, in every variant:
    /// light/dark, glass/solid, normal/high contrast, every system accent.
    #[test]
    fn glass_keeps_text_readable_over_any_wallpaper() {
        for theme in variants() {
            let which = format!(
                "dark={} glass={} hc={} accent={:?}",
                theme.dark, theme.glass, theme.high_contrast, theme.env.accent
            );
            for (name, surface) in seen_surfaces(&theme) {
                let on = |color: Hsla| contrast_ratio(color, surface);
                assert!(on(theme.text) >= 7.0, "text on {name}: {which}");
                assert!(
                    on(theme.text_muted) >= 4.5,
                    "text_muted on {name} is {:.2}: {which}",
                    on(theme.text_muted)
                );
                assert!(
                    on(theme.text_faint) >= 3.0,
                    "text_faint on {name} is {:.2}: {which}",
                    on(theme.text_faint)
                );
                assert!(
                    on(theme.accent) >= 3.0,
                    "accent on {name} is {:.2}: {which}",
                    on(theme.accent)
                );
                // Rows under the cursor keep their primary text at AA even on
                // glass over the worst wallpaper.
                for fill in [
                    theme.selection,
                    theme.selection_inactive,
                    theme.surface_active,
                ] {
                    let selected = composite(fill, surface);
                    assert!(
                        contrast_ratio(theme.text, selected) >= 4.5,
                        "text on selected {name} is {:.2}: {which}",
                        contrast_ratio(theme.text, selected)
                    );
                }
            }
            // On the content surfaces (thread list, reader, cards, panels),
            // where rows carry secondary text, that stays at AA under the
            // cursor too.
            for (name, surface) in [
                ("background", theme.background),
                ("surface", theme.surface),
                ("surface_raised", theme.surface_raised),
                ("elevated", theme.elevated),
            ] {
                for backdrop in [WHITE, BLACK] {
                    let surface = composite(surface, backdrop);
                    for fill in [
                        theme.selection,
                        theme.selection_inactive,
                        theme.surface_active,
                    ] {
                        let selected = composite(fill, surface);
                        assert!(
                            contrast_ratio(theme.text_muted, selected) >= 4.5,
                            "text_muted on selected {name} is {:.2}: {which}",
                            contrast_ratio(theme.text_muted, selected)
                        );
                    }
                }
            }
            // On the calm content surfaces everything meets AA outright.
            for surface in [theme.background, theme.surface_raised, theme.panel_solid] {
                for (name, color) in [
                    ("accent", theme.accent),
                    ("danger", theme.danger),
                    ("warning", theme.warning),
                    ("success", theme.success),
                    ("text_faint", theme.text_faint),
                ] {
                    assert!(
                        contrast_ratio(color, surface) >= 4.5,
                        "{name} on content is {:.2}: {which}",
                        contrast_ratio(color, surface)
                    );
                }
            }
            assert!(
                contrast_ratio(theme.text_on_accent, theme.accent_fill) >= 4.5,
                "text_on_accent on accent_fill: {which}"
            );
            assert!(
                contrast_ratio(theme.text_on_accent, theme.accent_fill_hover) >= 4.0,
                "text_on_accent on accent_fill_hover: {which}"
            );
        }
    }

    #[test]
    fn surfaces_are_neutral_and_only_glass_is_translucent() {
        for theme in variants() {
            for surface in [
                theme.background,
                theme.surface,
                theme.surface_raised,
                theme.sidebar,
                theme.glass_chrome,
                theme.elevated,
                theme.sidebar_solid,
                theme.chrome_solid,
                theme.panel_solid,
            ] {
                assert!(surface.s <= 0.04, "surfaces carry no colour: {surface:?}");
            }
            assert_eq!(theme.background.a, 1., "the reader is always opaque");
            for solid in [theme.sidebar_solid, theme.chrome_solid, theme.panel_solid] {
                assert_eq!(solid.a, 1.);
            }
            if theme.glass {
                assert!(theme.sidebar.a < 0.9 && theme.glass_chrome.a < 0.95);
                assert_eq!(
                    theme.elevated.a, 1.,
                    "panels cannot blur what is under them"
                );
                assert!(theme.surface.a >= 0.94, "content stays calm");
                assert_eq!(
                    theme.window_background(),
                    WindowBackgroundAppearance::Blurred
                );
            } else {
                for surface in [
                    theme.surface,
                    theme.sidebar,
                    theme.glass_chrome,
                    theme.elevated,
                ] {
                    assert_eq!(surface.a, 1., "Reduce Transparency: everything solid");
                }
                assert_eq!(theme.sidebar, theme.sidebar_solid);
                assert_eq!(theme.glass_chrome, theme.chrome_solid);
                assert_eq!(theme.elevated, theme.panel_solid);
                assert_eq!(
                    theme.window_background(),
                    WindowBackgroundAppearance::Opaque
                );
            }
        }
    }

    #[test]
    fn the_system_drives_accent_glass_contrast_and_motion() {
        let mut system = SystemAppearance {
            dark: false,
            accent: Some("#a550a7".into()),
            reduce_transparency: false,
            increase_contrast: false,
            reduce_motion: false,
        };
        let theme = Theme::from_system(ThemeMode::System, &system, None, None);
        assert!(!theme.dark && theme.glass && !theme.high_contrast);
        // The accent keeps the system's hue.
        let purple = hex_color("#a550a7").unwrap();
        assert!((theme.accent.h - purple.h).abs() < 0.01);
        assert!((theme.accent_fill.h - purple.h).abs() < 0.01);
        assert!((theme.selection.h - purple.h).abs() < 0.01);
        assert_eq!(theme.duration(motion::BASE), motion::BASE);

        // A forced mode wins over the system's darkness, not over its accent.
        let forced = Theme::from_system(ThemeMode::Dark, &system, None, None);
        assert!(forced.dark);
        assert!((forced.accent.h - purple.h).abs() < 0.01);

        system.reduce_transparency = true;
        let solid = Theme::from_system(ThemeMode::System, &system, None, None);
        assert!(!solid.glass);
        assert!(solid.reduce_transparency && !theme.reduce_transparency);
        // The user's override beats the system either way.
        assert!(Theme::from_system(ThemeMode::System, &system, Some(true), None).glass);
        system.reduce_transparency = false;
        assert!(!Theme::from_system(ThemeMode::System, &system, Some(false), None).glass);

        system.increase_contrast = true;
        let contrast = Theme::from_system(ThemeMode::System, &system, None, None);
        assert!(contrast.high_contrast && !contrast.glass);
        assert!(contrast.border.a > theme.border.a * 2.);
        assert!(
            contrast_ratio(contrast.text_faint, contrast.background)
                > contrast_ratio(theme.text_faint, theme.background)
        );
        assert!(!Theme::from_system(ThemeMode::System, &system, None, Some(false)).high_contrast);

        system.reduce_motion = true;
        let still = Theme::from_system(ThemeMode::System, &system, None, None);
        assert_eq!(still.duration(motion::SLOW), Duration::ZERO);

        // No readable accent (tests, odd values): the built-in one.
        system.accent = Some("not a colour".into());
        let fallback = Theme::from_system(ThemeMode::System, &system, None, None);
        assert_eq!(fallback.accent, fallback.with_env(fallback.env).accent);
        assert!(fallback.env.accent.is_none());
    }

    #[test]
    fn a_light_accent_gets_dark_text() {
        let yellow = Theme::build(
            ThemeMode::Light,
            false,
            ThemeEnv {
                accent: hex_color("#ffc600"),
                ..ThemeEnv::default()
            },
        );
        assert!(yellow.text_on_accent.l < 0.2, "dark text on a yellow fill");
        let blue = Theme::light();
        assert_eq!(blue.text_on_accent, WHITE);
        // As text the yellow is darkened until it reads on white.
        assert!(contrast_ratio(yellow.accent, yellow.background) >= 4.5);
    }

    #[gpui::test]
    fn mode_changes_keep_the_system_inputs(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let env = ThemeEnv {
                accent: hex_color("#62ba46"),
                translucent: true,
                high_contrast: false,
                reduce_motion: true,
                reduce_transparency: false,
            };
            Theme::install(Theme::build(ThemeMode::Light, false, env), cx);
            Theme::set_mode(ThemeMode::Dark, cx);
            let theme = Theme::get(cx);
            assert!(theme.dark && theme.glass && theme.reduce_motion);
            assert_eq!(theme.env, env);

            // Overrides without a system source: solid unless forced.
            set_overrides(Some(false), Some(true), cx);
            let theme = Theme::get(cx);
            assert!(!theme.glass && theme.high_contrast && theme.dark);
            set_overrides(Some(true), None, cx);
            assert!(Theme::get(cx).glass);
            assert!(!Theme::get(cx).high_contrast);
        });
    }

    /// Views use tokens only: no colour literal anywhere under `src/ui`
    /// (ARCHITECTURE.md section 19). `#[cfg(test)]` modules are exempt.
    #[test]
    fn views_contain_no_colour_literals() {
        const PATTERNS: [&str; 12] = [
            "rgb(",
            "rgba(",
            "hsla(",
            "hsl(",
            "gpui::black()",
            "gpui::white()",
            "gpui::red()",
            "gpui::green()",
            "gpui::blue()",
            "gpui::yellow()",
            "transparent_black()",
            "transparent_white()",
        ];
        fn visit(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, found);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                for (number, line) in source.lines().enumerate() {
                    // Unit tests at the bottom of a file may build colours.
                    if line.trim_start().starts_with("#[cfg(test)]") {
                        break;
                    }
                    let code = line.split("//").next().unwrap_or("");
                    for pattern in PATTERNS {
                        let hit = code.match_indices(pattern).any(|(at, _)| {
                            // `rgb(` must not be the tail of another name.
                            !code[..at]
                                .chars()
                                .next_back()
                                .is_some_and(|c| c.is_alphanumeric() || c == '_')
                        });
                        if hit {
                            found.push(format!(
                                "{}:{}: {}",
                                path.display(),
                                number + 1,
                                line.trim()
                            ));
                        }
                    }
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui");
        let mut found = Vec::new();
        visit(&root, &mut found);
        // Known, reported to the owners (use `theme.clear`): shrink this
        // list, never grow it.
        const KNOWN: [&str; 2] = ["src/ui/accounts.rs", "src/ui/settings.rs"];
        found.retain(|hit| {
            !(hit.contains("transparent_black()") && KNOWN.iter().any(|file| hit.contains(file)))
        });
        assert!(
            found.is_empty(),
            "colour literals in views:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn five_builtin_themes_exist_and_meet_wcag_aa_in_all_variants() {
        let builtins = builtin_themes();
        assert_eq!(builtins.len(), 5, "five default themes");
        let ids: Vec<&str> = builtins.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["default", "paper", "nord", "forest", "rose-pine"]);

        for spec in builtins {
            let spec = Arc::new(spec);
            for dark in [true, false] {
                for translucent in [false, true] {
                    for high_contrast in [false, true] {
                        let theme = Theme::build_from_spec(
                            spec.clone(),
                            if dark {
                                ThemeMode::Dark
                            } else {
                                ThemeMode::Light
                            },
                            dark,
                            ThemeEnv {
                                accent: None,
                                translucent,
                                high_contrast,
                                reduce_motion: false,
                                reduce_transparency: false,
                            },
                        );
                        let which = format!(
                            "theme={} dark={dark} glass={translucent} hc={high_contrast}",
                            spec.id
                        );
                        assert_eq!(theme.id.as_ref(), spec.id.as_str());
                        assert_eq!(theme.name.as_ref(), spec.name.as_str());
                        assert_eq!(theme.dark, dark);
                        assert_eq!(theme.account_colors.len(), 8);

                        for (name, surface) in seen_surfaces(&theme) {
                            let on = |color: Hsla| contrast_ratio(color, surface);
                            assert!(
                                on(theme.text) >= 7.0,
                                "text on {name} is {:.2}: {which}",
                                on(theme.text)
                            );
                            assert!(
                                on(theme.text_muted) >= 4.5,
                                "text_muted on {name} is {:.2}: {which}",
                                on(theme.text_muted)
                            );
                            assert!(
                                on(theme.text_faint) >= 3.0,
                                "text_faint on {name} is {:.2}: {which}",
                                on(theme.text_faint)
                            );
                            assert!(
                                on(theme.accent) >= 3.0,
                                "accent on {name} is {:.2}: {which}",
                                on(theme.accent)
                            );
                            for fill in [
                                theme.selection,
                                theme.selection_inactive,
                                theme.surface_active,
                            ] {
                                let selected = composite(fill, surface);
                                assert!(
                                    contrast_ratio(theme.text, selected) >= 4.5,
                                    "text on selected {name} is {:.2}: {which}",
                                    contrast_ratio(theme.text, selected)
                                );
                            }
                        }

                        for surface in [theme.background, theme.surface_raised, theme.panel_solid] {
                            for (name, color) in [
                                ("accent", theme.accent),
                                ("danger", theme.danger),
                                ("warning", theme.warning),
                                ("success", theme.success),
                                ("text_faint", theme.text_faint),
                            ] {
                                assert!(
                                    contrast_ratio(color, surface) >= 4.5,
                                    "{name} on content is {:.2}: {which}",
                                    contrast_ratio(color, surface)
                                );
                            }
                        }
                        assert!(
                            contrast_ratio(theme.text_on_accent, theme.accent_fill) >= 4.5,
                            "text_on_accent on accent_fill: {which}"
                        );
                        assert!(
                            contrast_ratio(theme.text_on_accent, theme.accent_fill_hover) >= 4.0,
                            "text_on_accent on accent_fill_hover: {which}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn custom_toml_themes_parse_discover_and_enforce_contrast() {
        let dir = tempfile::tempdir().unwrap();
        ensure_themes_folder(dir.path()).unwrap();
        assert!(dir.path().join("example.toml.sample").is_file());

        // Single-polarity dark theme with inferred dark appearance.
        std::fs::write(
            dir.path().join("midnight-amber.toml"),
            r##"
name = "Midnight Amber"
description = "Warm dark studio"
author = "Tester"
background = "#141312"
surface = "#1a1816"
accent = "#f0a030"
font_mono = "JetBrains Mono"
"##,
        )
        .unwrap();

        // Adaptive theme with both [light] and [dark].
        std::fs::write(
            dir.path().join("ocean.toml"),
            r##"
name = "Ocean"
[light]
background = "#f4f9fb"
accent = "#0077b6"
[dark]
background = "#0e1a22"
accent = "#48cae4"
"##,
        )
        .unwrap();

        // Invalid theme file is ignored cleanly.
        std::fs::write(dir.path().join("broken.toml"), "accent = \"not-hex\"").unwrap();

        let all = discover_themes(Some(dir.path()));
        assert_eq!(all.len(), 7, "5 built-in + 2 valid custom");
        assert!(all.iter().any(|t| t.id == "midnight-amber" && !t.builtin));
        assert!(all.iter().any(|t| t.id == "ocean" && !t.builtin));

        let amber = load_theme_by_id("midnight-amber", Some(dir.path())).unwrap();
        assert_eq!(amber.forced_dark, Some(true));
        let built = Theme::build_from_spec(
            Arc::new(amber),
            ThemeMode::Light,
            false,
            ThemeEnv::default(),
        );
        assert!(built.dark, "dark-only custom theme stays dark");
        assert_eq!(built.font_mono.as_ref(), "JetBrains Mono");
        assert!(contrast_ratio(built.text, built.background) >= 7.0);
        assert!(contrast_ratio(built.accent, built.background) >= 4.5);

        let ocean = load_theme_by_id("ocean", Some(dir.path())).unwrap();
        assert_eq!(ocean.forced_dark, None);
        let ocean = Arc::new(ocean);
        let light =
            Theme::build_from_spec(ocean.clone(), ThemeMode::Light, false, ThemeEnv::default());
        let dark = Theme::build_from_spec(ocean, ThemeMode::Dark, true, ThemeEnv::default());
        assert!(!light.dark && dark.dark);
        assert_ne!(light.background, dark.background);

        assert!(parse_theme_toml("bad", "background = 'nope'").is_err());
        assert!(parse_theme_toml("bad", "appearance = 'neon'").is_err());
    }

    #[gpui::test]
    fn switching_colour_theme_and_mode_preserve_each_other(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let env = ThemeEnv {
                translucent: true,
                high_contrast: false,
                reduce_motion: true,
                ..ThemeEnv::default()
            };
            Theme::install(Theme::build(ThemeMode::Dark, true, env), cx);
            assert_eq!(Theme::get(cx).id.as_ref(), DEFAULT_THEME_ID);

            Theme::set_by_id("nord", None, cx);
            let theme = Theme::get(cx);
            assert_eq!(theme.id.as_ref(), "nord");
            assert!(theme.dark && theme.glass && theme.reduce_motion);

            Theme::set_mode(ThemeMode::Light, cx);
            let theme = Theme::get(cx);
            assert_eq!(theme.id.as_ref(), "nord", "mode change keeps colour theme");
            assert!(!theme.dark && theme.glass);

            let next = Theme::cycle_theme(None, cx);
            assert_eq!(next.id, "forest");
            assert_eq!(Theme::get(cx).id.as_ref(), "forest");
            assert!(!Theme::get(cx).dark);
        });
    }

    #[test]
    fn custom_theme_toml_round_trips_and_saves_and_deletes_safely() {
        let dir = tempfile::tempdir().unwrap();
        let spec = ThemeSpec {
            id: "studio-warm".into(),
            name: "Studio Warm".into(),
            description: "Hand-built theme".into(),
            author: Some("Alex".into()),
            builtin: false,
            uses_system_accent: false,
            forced_dark: Some(true),
            light: PaletteColors::default(),
            dark: PaletteColors {
                background: parse_hex("#181614"),
                surface: parse_hex("#201d1a"),
                sidebar: parse_hex("#1c1917"),
                text: parse_hex("#f2ece2"),
                accent: parse_hex("#e07c54"),
                font_ui: Some("Georgia".into()),
                font_mono: Some("JetBrains Mono".into()),
                ..PaletteColors::default()
            },
        };
        let path = save_custom_theme(dir.path(), &spec).unwrap();
        assert!(path.is_file());
        let loaded = load_theme_by_id("studio-warm", Some(dir.path())).unwrap();
        assert_eq!(loaded.name, "Studio Warm");
        assert_eq!(loaded.forced_dark, Some(true));
        assert_eq!(loaded.dark.font_ui.as_deref(), Some("Georgia"));
        assert_eq!(loaded.dark.font_mono.as_deref(), Some("JetBrains Mono"));
        assert_eq!(hsla_to_hex(loaded.dark.accent.unwrap()), "#e07c54");

        // Built-in names cannot be overwritten or deleted.
        let mut bad = spec.clone();
        bad.id = "nord".into();
        assert!(save_custom_theme(dir.path(), &bad).is_err());
        assert!(delete_custom_theme(dir.path(), "nord").is_err());

        delete_custom_theme(dir.path(), "studio-warm").unwrap();
        assert!(!path.exists());
    }
}
