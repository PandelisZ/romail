//! In-app Custom Theme Builder state for Settings > General > Appearance.
//!
//! Clones the active theme into an editable [`ThemeDraft`], builds a live
//! [`ThemeSpec`] on every colour/font edit so the whole window previews changes
//! in real time, and saves to `<data_dir>/themes/<slug>.toml` on confirmation.

use crate::theme::{
    PaletteColors, Theme, ThemeEnv, ThemeMode, ThemeSpec, hsla_to_hex, normalize_slug, parse_hex,
};
use gpui::{Hsla, SharedString};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemePolarity {
    Dark,
    Light,
    Adaptive,
}

impl ThemePolarity {
    pub const ALL: [ThemePolarity; 3] = [
        ThemePolarity::Dark,
        ThemePolarity::Light,
        ThemePolarity::Adaptive,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ThemePolarity::Dark => "Dark",
            ThemePolarity::Light => "Light",
            ThemePolarity::Adaptive => "Adaptive",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftColors {
    pub background: String,
    pub surface: String,
    pub sidebar: String,
    pub text: String,
    pub accent: String,
    pub font_ui: Option<String>,
    pub font_mono: Option<String>,
}

impl DraftColors {
    fn from_built(theme: &Theme, pal: &PaletteColors) -> Self {
        Self {
            background: hsla_to_hex(theme.background),
            surface: hsla_to_hex(theme.surface.alpha(1.)),
            sidebar: hsla_to_hex(theme.sidebar_solid),
            text: hsla_to_hex(theme.text),
            accent: hsla_to_hex(theme.accent),
            font_ui: pal.font_ui.as_ref().map(|s| s.to_string()),
            font_mono: pal.font_mono.as_ref().map(|s| s.to_string()),
        }
    }

    /// Shift `color`'s lightness by `delta` (clamped), used to derive stepped
    /// surfaces (`surface_raised`, `chrome`, `panel`) from the user's chosen
    /// `background` so changing one colour keeps the full pane hierarchy intact.
    fn shifted(color: Hsla, delta: f32) -> Hsla {
        Hsla {
            l: (color.l + delta).clamp(0.02, 0.99),
            a: 1.0,
            ..color
        }
    }

    fn to_palette(&self, dark: bool) -> PaletteColors {
        let bg = parse_hex(&self.background);
        let surface = parse_hex(&self.surface)
            .or_else(|| bg.map(|c| Self::shifted(c, if dark { 0.025 } else { -0.025 })));
        let sidebar = parse_hex(&self.sidebar)
            .or_else(|| bg.map(|c| Self::shifted(c, if dark { 0.035 } else { -0.045 })));
        let surface_raised = bg.map(|c| Self::shifted(c, if dark { 0.05 } else { -0.04 }));
        let chrome = sidebar
            .or(bg)
            .map(|c| Self::shifted(c, if dark { 0.012 } else { 0.014 }));
        let panel = bg.map(|c| Self::shifted(c, if dark { 0.065 } else { 0.01 }));
        let text = parse_hex(&self.text);
        let accent = parse_hex(&self.accent);
        PaletteColors {
            background: bg,
            surface,
            surface_raised,
            sidebar,
            chrome,
            panel,
            text,
            accent,
            font_ui: self
                .font_ui
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| SharedString::from(s.to_owned())),
            font_mono: self
                .font_mono
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| SharedString::from(s.to_owned())),
            ..PaletteColors::default()
        }
    }
}

/// Live editing session for creating or modifying a custom theme.
#[derive(Clone, Debug)]
pub struct ThemeDraft {
    /// Original slug when editing an existing custom theme (`None` for a new one).
    pub editing_id: Option<String>,
    pub name: String,
    pub description: String,
    pub polarity: ThemePolarity,
    pub light: DraftColors,
    pub dark: DraftColors,
    /// Theme active before the builder opened, restored on Cancel.
    pub previous: Arc<ThemeSpec>,
}

impl ThemeDraft {
    /// Start creating a new theme cloned from `current`, or editing `current`
    /// in place when `edit_existing` is true and `current` is custom.
    pub fn from_current(current: &Theme, edit_existing: bool) -> Self {
        let base_spec = current.spec.clone();
        let light_built = Theme::build_from_spec(
            base_spec.clone(),
            ThemeMode::Light,
            false,
            ThemeEnv::default(),
        );
        let dark_built = Theme::build_from_spec(
            base_spec.clone(),
            ThemeMode::Dark,
            true,
            ThemeEnv::default(),
        );
        let light = DraftColors::from_built(&light_built, &base_spec.light);
        let dark = DraftColors::from_built(&dark_built, &base_spec.dark);

        if edit_existing && !base_spec.builtin {
            let polarity = match base_spec.forced_dark {
                Some(true) => ThemePolarity::Dark,
                Some(false) => ThemePolarity::Light,
                None => ThemePolarity::Adaptive,
            };
            Self {
                editing_id: Some(base_spec.id.clone()),
                name: base_spec.name.clone(),
                description: base_spec.description.clone(),
                polarity,
                light,
                dark,
                previous: base_spec,
            }
        } else {
            let name = if base_spec.id == crate::theme::DEFAULT_THEME_ID {
                "My Theme".to_owned()
            } else {
                format!("My {}", base_spec.name)
            };
            Self {
                editing_id: None,
                name,
                description: "Custom theme".to_owned(),
                polarity: if current.dark {
                    ThemePolarity::Dark
                } else {
                    ThemePolarity::Light
                },
                light,
                dark,
                previous: base_spec,
            }
        }
    }

    /// Which polarity is being edited right now (for Adaptive themes, follows
    /// the window's current `window_dark` state).
    pub fn editing_dark(&self, window_dark: bool) -> bool {
        match self.polarity {
            ThemePolarity::Dark => true,
            ThemePolarity::Light => false,
            ThemePolarity::Adaptive => window_dark,
        }
    }

    pub fn colors(&self, window_dark: bool) -> &DraftColors {
        if self.editing_dark(window_dark) {
            &self.dark
        } else {
            &self.light
        }
    }

    pub fn colors_mut(&mut self, window_dark: bool) -> &mut DraftColors {
        if self.editing_dark(window_dark) {
            &mut self.dark
        } else {
            &mut self.light
        }
    }

    /// Set the background colour and re-derive stepped `surface` & `sidebar`
    /// automatically so clicking a single background swatch updates the entire
    /// pane hierarchy harmoniously.
    pub fn set_background_preset(&mut self, hex: &str, window_dark: bool) {
        let dark = self.editing_dark(window_dark);
        let colors = self.colors_mut(window_dark);
        colors.background = hex.to_owned();
        if let Some(bg) = parse_hex(hex) {
            colors.surface =
                hsla_to_hex(DraftColors::shifted(bg, if dark { 0.025 } else { -0.025 }));
            colors.sidebar =
                hsla_to_hex(DraftColors::shifted(bg, if dark { 0.035 } else { -0.045 }));
        }
    }

    /// Build a live preview / saveable [`ThemeSpec`].
    pub fn to_spec(&self) -> ThemeSpec {
        let raw_name = self.name.trim();
        let display_name = if raw_name.is_empty() {
            "Custom Theme".to_owned()
        } else {
            raw_name.to_owned()
        };
        let mut slug = normalize_slug(&display_name);
        if slug.is_empty() {
            slug = "custom-theme".to_owned();
        }
        let forced_dark = match self.polarity {
            ThemePolarity::Dark => Some(true),
            ThemePolarity::Light => Some(false),
            ThemePolarity::Adaptive => None,
        };
        ThemeSpec {
            id: slug,
            name: display_name,
            description: self.description.trim().to_owned(),
            author: None,
            builtin: false,
            uses_system_accent: false,
            forced_dark,
            light: self.light.to_palette(false),
            dark: self.dark.to_palette(true),
        }
    }
}
