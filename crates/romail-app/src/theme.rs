//! Colours and metrics. Owner: shell agent.
//!
//! Views read the theme with `Theme::get(cx)` (a GPUI global) and never
//! hard-code colours, so light/dark switching is one `cx.set_global`.

use gpui::{App, Global, Hsla, Pixels, hsla, px};

#[derive(Clone, Debug)]
pub struct Theme {
    pub dark: bool,
    /// Window background (reader pane).
    pub background: Hsla,
    /// Sidebar and list pane background.
    pub surface: Hsla,
    /// Hovered row / subtle fills.
    pub surface_hover: Hsla,
    /// Selected row in an unfocused pane.
    pub selection_inactive: Hsla,
    /// Selected row in the focused pane.
    pub selection: Hsla,
    pub border: Hsla,
    /// Border of the pane that has keyboard focus.
    pub border_focused: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_faint: Hsla,
    pub accent: Hsla,
    pub danger: Hsla,
    pub star: Hsla,
    /// One colour per account (`Account::color_index` modulo the length).
    pub account_colors: Vec<Hsla>,

    /// Height of one thread-list row. The list is a `uniform_list`, so every
    /// row must be exactly this tall.
    pub row_height: Pixels,
    pub sidebar_width: Pixels,
    pub list_width: Pixels,
    pub titlebar_height: Pixels,
}

impl Global for Theme {}

impl Theme {
    pub fn dark() -> Self {
        Self {
            dark: true,
            background: hsla(220. / 360., 0.13, 0.11, 1.),
            surface: hsla(220. / 360., 0.13, 0.14, 1.),
            surface_hover: hsla(220. / 360., 0.13, 0.18, 1.),
            selection_inactive: hsla(220. / 360., 0.13, 0.21, 1.),
            selection: hsla(217. / 360., 0.55, 0.30, 1.),
            border: hsla(220. / 360., 0.13, 0.20, 1.),
            border_focused: hsla(217. / 360., 0.70, 0.55, 1.),
            text: hsla(220. / 360., 0.15, 0.90, 1.),
            text_muted: hsla(220. / 360., 0.10, 0.65, 1.),
            text_faint: hsla(220. / 360., 0.08, 0.45, 1.),
            accent: hsla(217. / 360., 0.90, 0.65, 1.),
            danger: hsla(0., 0.70, 0.60, 1.),
            star: hsla(45. / 360., 0.95, 0.55, 1.),
            account_colors: account_palette(0.62),
            row_height: px(56.),
            sidebar_width: px(220.),
            list_width: px(420.),
            titlebar_height: px(36.),
        }
    }

    pub fn light() -> Self {
        Self {
            dark: false,
            background: hsla(0., 0., 1., 1.),
            surface: hsla(220. / 360., 0.20, 0.97, 1.),
            surface_hover: hsla(220. / 360., 0.20, 0.94, 1.),
            selection_inactive: hsla(220. / 360., 0.20, 0.91, 1.),
            selection: hsla(217. / 360., 0.90, 0.88, 1.),
            border: hsla(220. / 360., 0.15, 0.88, 1.),
            border_focused: hsla(217. / 360., 0.85, 0.55, 1.),
            text: hsla(220. / 360., 0.25, 0.12, 1.),
            text_muted: hsla(220. / 360., 0.10, 0.38, 1.),
            text_faint: hsla(220. / 360., 0.08, 0.58, 1.),
            accent: hsla(217. / 360., 0.85, 0.50, 1.),
            danger: hsla(0., 0.70, 0.48, 1.),
            star: hsla(42. / 360., 0.95, 0.48, 1.),
            account_colors: account_palette(0.48),
            ..Self::dark()
        }
    }

    /// The active theme. Panics if [`Theme::install`] has not run, which is a
    /// startup-order bug.
    pub fn get(cx: &App) -> &Theme {
        cx.global::<Theme>()
    }

    pub fn install(theme: Theme, cx: &mut App) {
        cx.set_global(theme);
    }

    pub fn account_color(&self, color_index: u8) -> Hsla {
        self.account_colors[color_index as usize % self.account_colors.len()]
    }
}

fn account_palette(lightness: f32) -> Vec<Hsla> {
    [217., 150., 28., 280., 340., 190., 95., 5.]
        .into_iter()
        .map(|hue: f32| hsla(hue / 360., 0.70, lightness, 1.))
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
        }
        assert!(Theme::dark().dark);
        assert!(!Theme::light().dark);
    }
}
