//! **(Round 4)** GPU effects that GPUI's primitives cannot draw (owner:
//! **motion**). Contract: ARCHITECTURE.md section 21.5.
//!
//! Most motion is plain GPUI (`ui/components/motion`: springs, timelines,
//! quads, gradients, shadows) and needs nothing here. This module is for
//! the few effects that need a Metal pass of their own (for example a
//! refraction/blur "glass" layer behind the palette), presented through
//! GPUI's `surface` element as a `CVPixelBuffer`, or through a native
//! `NSVisualEffectView` behind the window.
//!
//! Rules: an effect must hold the frame budget (< 8.3 ms total at 120 Hz),
//! render nothing and cost nothing when idle or when Reduce Motion /
//! Reduce Transparency is on, and degrade to a flat fill when Metal is
//! unavailable. STUB (motion): no effects yet; [`available`] says so.

/// Effects the app may ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    /// Frosted, refracting panel behind an overlay (palette, popovers).
    Glass,
    /// Window-level vibrancy (`NSVisualEffectView`) behind the sidebar.
    SidebarVibrancy,
}

/// Whether `effect` can be drawn on this machine and build.
pub fn available(effect: Effect) -> bool {
    let _ = effect;
    false
}

#[cfg(test)]
mod tests {
    #[test]
    fn effects_are_off_until_built() {
        assert!(!super::available(super::Effect::Glass));
        assert!(!super::available(super::Effect::SidebarVibrancy));
    }
}
