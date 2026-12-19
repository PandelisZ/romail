//! The glass surfaces of the design language, as ready-styled `Div`s.
//!
//! ```text
//! glass::panel(cx).p(space::S2).child(..)      // floating: menu, picker, toast
//! glass::card(cx).p(space::S4).child(..)       // a card on a content surface
//! glass::well(cx).p(space::S3).child(..)       // a sunken area inside a panel
//! ```
//!
//! All colours, edges and shadows come from [`Theme`], so Reduce
//! Transparency and Increase Contrast apply without the caller doing
//! anything.

use crate::theme::{Theme, radius};
use gpui::{App, Div, div, prelude::*};

/// A floating glass panel: `glass_panel` fill, hairline edge, inner
/// highlight, soft shadow, panel radius. For modals use
/// [`super::ModalFrame`], which is the same material at sheet size.
pub fn panel(cx: &App) -> Div {
    let theme = Theme::get(cx);
    div()
        .rounded(radius::PANEL)
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.glass_panel)
        .shadow(theme.shadow_panel())
}

/// A card resting on a content surface (callouts, grouped settings):
/// `surface_raised`, a faint edge, no shadow.
pub fn card(cx: &App) -> Div {
    let theme = Theme::get(cx);
    div()
        .rounded(radius::PANEL)
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.surface_raised)
}

/// A sunken area inside a panel or card (code, quoted text, a preview).
pub fn well(cx: &App) -> Div {
    let theme = Theme::get(cx);
    div()
        .rounded(radius::CONTROL)
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.surface_hover)
}

/// A one-pixel horizontal separator.
pub fn hairline(cx: &App) -> Div {
    div()
        .flex_none()
        .w_full()
        .h(gpui::px(1.))
        .bg(Theme::get(cx).border_subtle)
}
