//! **(Round 4)** GPU effects that GPUI's primitives cannot draw (owner:
//! **motion**). Contract: ARCHITECTURE.md section 21.5; the decision and
//! its reasons: `crates/rumomail-app/UI_GUIDE.md`, "Motion" → "The Metal
//! decision".
//!
//! **Decision (round 4): no Metal pass of our own.** Every effect the app
//! draws (springs, liquid-glass panels with a sheen, a lit rim and a
//! specular sweep, the selection shimmer, glows, spark bursts, the AI
//! stream wash) is built from GPUI's own primitives in
//! `rumomail-app/src/ui/components/motion` and costs a handful of quads per
//! frame. The one effect that would need more, real refraction or blur of
//! the mail *behind* a floating panel, cannot be had from any layer we
//! could add, because it would have to sit between two parts of GPUI's
//! single Metal layer:
//!
//! * GPUI renders the whole window into **one** `CAMetalLayer`. Nothing
//!   outside GPUI can read that layer's drawable to blur or refract it, and
//!   the pinned rev exposes no custom-shader or backdrop hook (its scene
//!   primitives are shadows, quads with two-stop gradients, paths,
//!   underlines, sprites, surfaces and native views; see
//!   `gpui/src/scene.rs`, `Primitive`).
//! * A `NativeView` (an `NSView` such as `NSVisualEffectView` or a view
//!   hosting a `CAMetalLayer`) is composited **beneath** GPUI's content
//!   and treated as opaque (`gpui/src/window/native_view.rs`): it cannot
//!   blur GPUI-drawn mail, and the palette's own text would have to be
//!   painted under it.
//! * A layer added **above** GPUI's view through AppKit would cover the
//!   palette's text as well as the mail; `NSVisualEffectView`'s
//!   within-window blending would blur the palette itself.
//! * A `surface` (`CVPixelBuffer`) we render with our own Metal pipeline
//!   composites correctly, but it can only draw procedural content (it
//!   still cannot sample GPUI's frame), which the gradient quads already
//!   do at a fraction of the cost: a second command buffer and an
//!   `IOSurface` upload per animated frame, more memory, and new failure
//!   modes on resize, fullscreen, Spaces and display changes, for no
//!   visible gain.
//!
//! So [`available`] stays `false` for [`Effect::Glass`]. The window-level
//! vibrancy behind the sidebar is not ours to add either: GPUI already puts
//! a behind-window `NSVisualEffectView` under the content when the window
//! is opened with `WindowBackgroundAppearance::Blurred` (the theme's glass
//! sidebar uses it), so [`Effect::SidebarVibrancy`] is reported as not
//! provided *here* as well.
//!
//! Rules, should an effect ever be added: hold the frame budget (< 8.3 ms
//! total at 120 Hz), render nothing and cost nothing when idle or when
//! Reduce Motion / Reduce Transparency is on, and degrade to a flat fill
//! when Metal is unavailable.

/// Effects the app may ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    /// Frosted, refracting panel behind an overlay (palette, popovers).
    Glass,
    /// Window-level vibrancy (`NSVisualEffectView`) behind the sidebar.
    SidebarVibrancy,
}

/// Whether `effect` is drawn by a pass of this module. Always `false`:
/// see the module documentation for why (the app draws its glass with
/// GPUI primitives, and GPUI itself provides the window vibrancy).
pub fn available(effect: Effect) -> bool {
    match effect {
        Effect::Glass | Effect::SidebarVibrancy => false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn no_effect_needs_a_metal_pass_of_its_own() {
        assert!(!super::available(super::Effect::Glass));
        assert!(!super::available(super::Effect::SidebarVibrancy));
    }
}
