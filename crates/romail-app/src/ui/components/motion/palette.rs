//! The command palette's motion: a liquid-glass panel that springs open
//! with a specular sweep, a selection highlight that glides between rows
//! and shimmers where it lands, and a height that morphs as results and
//! modes change. The palette view keeps one [`PaletteMotion`] and asks it
//! for a [`PaletteFrame`] in every `render`; the selection itself (what
//! `enter` runs) changes on the key press, the highlight only follows.

use super::effects::{Effect, Sweep};
use super::{Animated, Prefs, Presence, SpringConfig};
use std::time::{Duration, Instant};

/// What the palette shows this frame (inputs to the motion).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaletteInput {
    /// The selected row, if any.
    pub selected: Option<usize>,
    /// Height of one row.
    pub row_height: f32,
    /// Height the result list wants (content, capped).
    pub list_height: f32,
    /// Changes when the palette changes mode (scope prefix, labels picker).
    pub mode: u8,
}

/// What to draw this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaletteFrame {
    /// 0..1 (may overshoot slightly): how far the panel has opened.
    pub appear: f32,
    /// Panel opacity.
    pub opacity: f32,
    /// How far above its resting place the panel is (points).
    pub lift: f32,
    /// Width factor (0.97 → 1 while opening).
    pub scale: f32,
    /// The panel's specular sweep.
    pub sweep: Option<f32>,
    /// Top of the selection highlight inside the rows (points).
    pub glide_top: f32,
    /// The shimmer on the selection highlight.
    pub shimmer: Option<f32>,
    /// Height of the result list (points).
    pub list_height: f32,
    /// Whether another frame is needed.
    pub animating: bool,
}

/// Rows the highlight glides across at most; a longer jump (wrapping from
/// the last row to the first) moves it at once.
const MAX_GLIDE_ROWS: f32 = 8.;

#[derive(Clone, Debug)]
pub struct PaletteMotion {
    open: Presence,
    sweep: Sweep,
    glide: Animated,
    shimmer: Sweep,
    height: Animated,
    selected: Option<usize>,
    mode: Option<u8>,
}

impl Default for PaletteMotion {
    fn default() -> Self {
        Self::new()
    }
}

impl PaletteMotion {
    pub fn new() -> Self {
        Self {
            open: Presence::hidden(SpringConfig::LIQUID),
            sweep: Sweep::new(Effect::SWEEP),
            glide: Animated::new(0., SpringConfig::GLIDE),
            shimmer: Sweep::new(Effect::SHIMMER),
            height: Animated::new(0., SpringConfig::SNAPPY),
            selected: None,
            mode: None,
        }
    }

    /// Advance to `now` for this frame's input.
    pub fn frame(&mut self, now: Instant, prefs: Prefs, input: PaletteInput) -> PaletteFrame {
        let selected_top = input.selected.map(|ix| ix as f32 * input.row_height);
        match self.mode {
            None => {
                // First frame: open, light sweeps across once it has landed.
                self.open.show(now);
                self.sweep.play_after(now, Duration::from_millis(70), prefs);
                self.glide.reset(selected_top.unwrap_or(0.));
                self.height.reset(input.list_height);
            }
            Some(mode) if mode != input.mode => {
                // A new mode: the light sweeps again while the list morphs.
                self.sweep.play(now, prefs);
                self.glide.reset(selected_top.unwrap_or(0.));
                self.shimmer.play(now, prefs);
            }
            Some(_) => {
                if input.selected != self.selected
                    && let Some(top) = selected_top
                {
                    let distance = (top - self.glide.value()).abs() / input.row_height.max(1.);
                    if self.selected.is_none() || distance > MAX_GLIDE_ROWS {
                        self.glide.reset(top);
                    } else {
                        self.glide.set_target(top, now);
                    }
                    self.shimmer.play(now, prefs);
                }
            }
        }
        self.mode = Some(input.mode);
        self.selected = input.selected;
        self.height.set_target(input.list_height, now);

        let reduce = prefs.reduce_motion;
        let mut animating = self.open.advance(now, reduce);
        animating |= self.glide.advance(now, reduce);
        animating |= self.height.advance(now, reduce);
        animating |= self.sweep.active(now) || self.shimmer.active(now);

        let appear = self.open.progress();
        PaletteFrame {
            appear,
            opacity: (appear * 1.6).clamp(0., 1.),
            lift: (1. - appear).max(0.) * 10.,
            scale: 0.97 + 0.03 * appear,
            sweep: self.sweep.progress(now),
            glide_top: self.glide.value(),
            shimmer: self.shimmer.progress(now),
            list_height: self.height.value().max(0.),
            animating,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(8_333);

    fn input(selected: usize, rows: usize) -> PaletteInput {
        PaletteInput {
            selected: Some(selected),
            row_height: 32.,
            list_height: (rows as f32 * 32. + 8.).min(360.),
            mode: 0,
        }
    }

    fn settle(
        motion: &mut PaletteMotion,
        mut now: Instant,
        input: PaletteInput,
    ) -> (Instant, PaletteFrame) {
        let mut frames = 0;
        loop {
            let frame = motion.frame(now, Prefs::FULL, input);
            if !frame.animating {
                return (now, frame);
            }
            frames += 1;
            assert!(frames < 400, "settles");
            now += FRAME;
        }
    }

    #[test]
    fn opens_with_a_spring_and_a_sweep_then_goes_idle() {
        let start = Instant::now();
        let mut motion = PaletteMotion::new();
        let first = motion.frame(start, Prefs::FULL, input(0, 20));
        assert!(first.animating);
        assert!(first.opacity < 0.05 && first.lift >= 9.9 && first.scale < 0.98);
        assert_eq!(first.list_height, 360., "no height morph on open");
        let mid = motion.frame(
            start + Duration::from_millis(250),
            Prefs::FULL,
            input(0, 20),
        );
        assert!(mid.sweep.is_some(), "the light crosses while it lands");
        let (_, rest) = settle(&mut motion, start, input(0, 20));
        assert_eq!(rest.appear, 1.);
        assert_eq!(rest.opacity, 1.);
        assert_eq!(rest.lift, 0.);
        assert_eq!(rest.sweep, None);
        assert!(!rest.animating, "idle: no frames");
    }

    #[test]
    fn the_highlight_glides_shimmers_and_can_be_interrupted() {
        let start = Instant::now();
        let mut motion = PaletteMotion::new();
        let (now, _) = settle(&mut motion, start, input(0, 20));
        // Down twice quickly: the selection is row 2 at once, the highlight
        // follows and is retargeted mid-flight.
        let frame = motion.frame(now, Prefs::FULL, input(1, 20));
        assert!(frame.animating && frame.shimmer.is_some());
        let frame = motion.frame(now + FRAME * 2, Prefs::FULL, input(2, 20));
        assert!(frame.glide_top > 0. && frame.glide_top < 64.);
        let (_, rest) = settle(&mut motion, now + FRAME * 2, input(2, 20));
        assert_eq!(rest.glide_top, 64.);
        // Wrapping from the last row to the first jumps.
        let (now, _) = settle(&mut motion, now, input(19, 20));
        let wrap = motion.frame(now, Prefs::FULL, input(0, 20));
        assert_eq!(wrap.glide_top, 0.);
    }

    #[test]
    fn the_height_morphs_when_results_change() {
        let start = Instant::now();
        let mut motion = PaletteMotion::new();
        let (now, _) = settle(&mut motion, start, input(0, 20));
        let frame = motion.frame(now + FRAME, Prefs::FULL, input(0, 2));
        assert_eq!(frame.list_height, 360., "the morph starts where it was");
        assert!(frame.animating);
        let frame = motion.frame(now + FRAME * 4, Prefs::FULL, input(0, 2));
        assert!(
            frame.list_height < 360. && frame.list_height > 72.,
            "{}",
            frame.list_height
        );
        let (_, rest) = settle(&mut motion, now + FRAME, input(0, 2));
        assert_eq!(rest.list_height, 72.);
        // A new mode sweeps again.
        let mut changed = input(0, 2);
        changed.mode = 1;
        let frame = motion.frame(now + FRAME * 200, Prefs::FULL, changed);
        assert!(frame.animating && frame.sweep.is_some());
    }

    #[test]
    fn reduce_motion_lands_at_once_with_no_light() {
        let start = Instant::now();
        let mut motion = PaletteMotion::new();
        let still = Prefs {
            reduce_motion: true,
            reduce_transparency: false,
        };
        let frame = motion.frame(start, still, input(0, 20));
        assert_eq!(frame.opacity, 1.);
        assert_eq!(frame.lift, 0.);
        assert_eq!(frame.sweep, None);
        assert!(!frame.animating);
        let frame = motion.frame(start + FRAME, still, input(3, 2));
        assert_eq!(frame.glide_top, 96.);
        assert_eq!(frame.list_height, 72.);
        assert_eq!(frame.shimmer, None);
        assert!(!frame.animating);
    }
}
