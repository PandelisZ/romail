//! Design tokens: colours, type scale, spacing, radii, metrics. Owner: shell.
//!
//! Views read the theme with `Theme::get(cx)` (a GPUI global) and never
//! hard-code colours or sizes, so light/dark switching is one
//! `cx.set_global` followed by `cx.refresh_windows()`.
//!
//! ## Token groups
//!
//! * **Surfaces**, darkest to lightest in dark mode: [`Theme::sidebar`] (sunken
//!   chrome) < [`Theme::surface`] (thread list) < [`Theme::background`]
//!   (reader/content) < [`Theme::elevated`] (popovers, modals, toasts).
//! * **Fills** on top of a surface: `surface_hover`, `surface_active`,
//!   `selection` (focused pane), `selection_inactive` (unfocused pane).
//! * **Lines**: `border` (hairlines between panes and rows), `border_strong`
//!   (inputs, buttons), `border_focused` (focus ring).
//! * **Text**: `text`, `text_muted`, `text_faint`, `text_on_accent`.
//! * **Semantic**: `accent`, `danger`, `warning`, `success`, `star`.
//! * **Type scale**: [`text`] module (11/12/13/15/19 px). The UI base size is
//!   13 px: dense, like a native mail client.
//! * **Spacing**: [`space`] module, a 4 px grid. **Radii**: [`radius`].
//! * **Metrics**: fixed heights/widths (`row_height`, `titlebar_height`, ...).

use gpui::{
    App, BoxShadow, Global, Hsla, Pixels, SharedString, Window, WindowAppearance, hsla, point, px,
};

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

/// Corner radii. Use with `.rounded(radius::MD)`.
pub mod radius {
    use gpui::{Pixels, px};
    /// Key caps, badges.
    pub const SM: Pixels = px(4.);
    /// Buttons, inputs, rows.
    pub const MD: Pixels = px(6.);
    /// Popovers, cards.
    pub const LG: Pixels = px(8.);
    /// Modals.
    pub const XL: Pixels = px(12.);
    /// Pills and avatars.
    pub const FULL: Pixels = px(999.);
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

#[derive(Clone, Debug)]
pub struct Theme {
    pub dark: bool,
    /// The mode that produced this palette.
    pub mode: ThemeMode,

    // ---- surfaces ----
    /// Content background (reader pane).
    pub background: Hsla,
    /// Thread list background.
    pub surface: Hsla,
    /// Sidebar, titlebar and status bar (sunken chrome).
    pub sidebar: Hsla,
    /// Popovers, modals, toasts, tooltips.
    pub elevated: Hsla,
    /// Dimming layer behind a modal.
    pub scrim: Hsla,

    // ---- fills ----
    /// Hovered row / subtle fill.
    pub surface_hover: Hsla,
    /// Pressed row / button.
    pub surface_active: Hsla,
    /// Cursor row in the focused pane.
    pub selection: Hsla,
    /// Cursor row in an unfocused pane.
    pub selection_inactive: Hsla,
    /// Text-selection highlight inside inputs.
    pub text_selection: Hsla,

    // ---- lines ----
    pub border: Hsla,
    /// Inputs and secondary buttons.
    pub border_strong: Hsla,
    /// Focus ring and the border of the pane that has keyboard focus.
    pub border_focused: Hsla,

    // ---- text ----
    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_faint: Hsla,
    pub text_on_accent: Hsla,

    // ---- semantic ----
    pub accent: Hsla,
    pub accent_hover: Hsla,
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
    let hex = romail_core::color::normalize_hex(hex)?;
    u32::from_str_radix(hex.trim_start_matches('#'), 16)
        .ok()
        .map(|value| gpui::rgb(value).into())
}

impl Theme {
    pub fn dark() -> Self {
        const H: f32 = 222. / 360.;
        const ACCENT: f32 = 214. / 360.;
        Self {
            dark: true,
            mode: ThemeMode::Dark,
            background: hsla(H, 0.10, 0.125, 1.),
            surface: hsla(H, 0.10, 0.105, 1.),
            sidebar: hsla(H, 0.11, 0.085, 1.),
            elevated: hsla(H, 0.10, 0.155, 1.),
            scrim: hsla(H, 0.20, 0.03, 0.55),
            surface_hover: hsla(H, 0.12, 0.92, 0.045),
            surface_active: hsla(H, 0.12, 0.92, 0.08),
            selection: hsla(ACCENT, 0.52, 0.24, 1.),
            selection_inactive: hsla(H, 0.09, 0.175, 1.),
            text_selection: hsla(ACCENT, 0.80, 0.55, 0.38),
            border: hsla(H, 0.09, 0.165, 1.),
            border_strong: hsla(H, 0.09, 0.25, 1.),
            border_focused: hsla(ACCENT, 0.80, 0.58, 1.),
            text: hsla(H, 0.14, 0.91, 1.),
            text_muted: hsla(H, 0.09, 0.66, 1.),
            text_faint: hsla(H, 0.07, 0.46, 1.),
            text_on_accent: hsla(0., 0., 1., 1.),
            accent: hsla(ACCENT, 0.86, 0.62, 1.),
            accent_hover: hsla(ACCENT, 0.90, 0.68, 1.),
            accent_subtle: hsla(ACCENT, 0.70, 0.55, 0.18),
            danger: hsla(2. / 360., 0.74, 0.63, 1.),
            warning: hsla(36. / 360., 0.88, 0.58, 1.),
            success: hsla(148. / 360., 0.52, 0.52, 1.),
            star: hsla(44. / 360., 0.94, 0.58, 1.),
            account_colors: account_palette(0.58, 0.62),
            font_ui: ".SystemUIFont".into(),
            font_mono: "Menlo".into(),
            row_height: px(54.),
            compact_row_height: px(28.),
            sidebar_width: px(224.),
            list_width: px(400.),
            ai_panel_width: px(340.),
            titlebar_height: px(40.),
            statusbar_height: px(24.),
            control_height: px(28.),
        }
    }

    pub fn light() -> Self {
        const H: f32 = 222. / 360.;
        const ACCENT: f32 = 214. / 360.;
        Self {
            dark: false,
            mode: ThemeMode::Light,
            background: hsla(0., 0., 1., 1.),
            surface: hsla(H, 0.20, 0.985, 1.),
            sidebar: hsla(H, 0.16, 0.955, 1.),
            elevated: hsla(0., 0., 1., 1.),
            scrim: hsla(H, 0.25, 0.15, 0.28),
            surface_hover: hsla(H, 0.20, 0.20, 0.05),
            surface_active: hsla(H, 0.20, 0.20, 0.09),
            selection: hsla(ACCENT, 0.92, 0.915, 1.),
            selection_inactive: hsla(H, 0.14, 0.925, 1.),
            text_selection: hsla(ACCENT, 0.90, 0.55, 0.26),
            border: hsla(H, 0.14, 0.905, 1.),
            border_strong: hsla(H, 0.12, 0.82, 1.),
            border_focused: hsla(ACCENT, 0.84, 0.52, 1.),
            text: hsla(H, 0.22, 0.13, 1.),
            text_muted: hsla(H, 0.10, 0.38, 1.),
            text_faint: hsla(H, 0.08, 0.56, 1.),
            text_on_accent: hsla(0., 0., 1., 1.),
            accent: hsla(ACCENT, 0.84, 0.48, 1.),
            accent_hover: hsla(ACCENT, 0.86, 0.42, 1.),
            accent_subtle: hsla(ACCENT, 0.90, 0.50, 0.11),
            danger: hsla(2. / 360., 0.70, 0.48, 1.),
            warning: hsla(32. / 360., 0.90, 0.42, 1.),
            success: hsla(148. / 360., 0.60, 0.34, 1.),
            star: hsla(40. / 360., 0.96, 0.47, 1.),
            account_colors: account_palette(0.62, 0.46),
            ..Self::dark()
        }
    }

    /// The palette for `mode` under the given system appearance.
    pub fn resolve(mode: ThemeMode, appearance: WindowAppearance) -> Self {
        let mut theme = if mode.is_dark(appearance) {
            Self::dark()
        } else {
            Self::light()
        };
        theme.mode = mode;
        theme
    }

    /// The active theme. Panics if [`Theme::install`] has not run, which is a
    /// startup-order bug.
    pub fn get(cx: &App) -> &Theme {
        cx.global::<Theme>()
    }

    pub fn install(theme: Theme, cx: &mut App) {
        cx.set_global(theme);
    }

    /// Switch mode at runtime (settings, `ToggleTheme`). Keeps pane metrics.
    pub fn set_mode(mode: ThemeMode, cx: &mut App) {
        let appearance = cx.window_appearance();
        Self::apply(mode, appearance, cx);
    }

    /// Called when macOS switches appearance. No-op unless the mode is
    /// `System` and the palette actually changes.
    pub fn sync_with_system(window: &Window, cx: &mut App) {
        let current = Theme::get(cx);
        if current.mode != ThemeMode::System {
            return;
        }
        let appearance = window.appearance();
        if ThemeMode::System.is_dark(appearance) != current.dark {
            Self::apply(ThemeMode::System, appearance, cx);
        }
    }

    fn apply(mode: ThemeMode, appearance: WindowAppearance, cx: &mut App) {
        let theme = Theme::resolve(mode, appearance);
        cx.set_global(theme);
        cx.refresh_windows();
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
    pub fn account_tag(&self, account: &romail_core::Account) -> Hsla {
        hex_color(&account.tag_color()).unwrap_or_else(|| self.account_color(account.color_index))
    }

    /// A label's colour: the local override, else Gmail's; `None` when the
    /// label has neither (draw it with `text_faint`).
    pub fn label_color(&self, label: &romail_core::Label) -> Option<Hsla> {
        label
            .effective_color()
            .and_then(|c| hex_color(&c.background))
    }

    /// Shadow for popovers, menus and toasts.
    pub fn shadow_popover(&self) -> Vec<BoxShadow> {
        let a = if self.dark { 0.50 } else { 0.14 };
        vec![
            shadow(0., 8., 24., hsla(0., 0., 0., a)),
            shadow(0., 1., 3., hsla(0., 0., 0., a * 0.6)),
        ]
    }

    /// Shadow for modals (command palette, settings, composer).
    pub fn shadow_modal(&self) -> Vec<BoxShadow> {
        let a = if self.dark { 0.60 } else { 0.20 };
        vec![
            shadow(0., 24., 64., hsla(0., 0., 0., a)),
            shadow(0., 2., 6., hsla(0., 0., 0., a * 0.5)),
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

fn account_palette(saturation: f32, lightness: f32) -> Vec<Hsla> {
    [214., 152., 28., 274., 338., 188., 96., 8.]
        .into_iter()
        .map(|hue: f32| hsla(hue / 360., saturation, lightness, 1.))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_are_complete_and_cycle() {
        for theme in [Theme::dark(), Theme::light()] {
            assert_eq!(theme.account_colors.len(), 8);
            assert_eq!(theme.account_color(0), theme.account_color(8));
            assert_ne!(theme.account_color(0), theme.account_color(1));
            assert!(theme.row_height > px(0.));
            assert_eq!(theme.shadow_popover().len(), 2);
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

    /// Text must stay readable on every surface it is drawn on.
    #[test]
    fn text_contrasts_with_surfaces() {
        for theme in [Theme::dark(), Theme::light()] {
            for surface in [
                theme.background,
                theme.surface,
                theme.sidebar,
                theme.elevated,
            ] {
                assert!((theme.text.l - surface.l).abs() > 0.6);
                assert!((theme.text_muted.l - surface.l).abs() > 0.4);
                assert!((theme.text_faint.l - surface.l).abs() > 0.25);
            }
        }
    }
}
