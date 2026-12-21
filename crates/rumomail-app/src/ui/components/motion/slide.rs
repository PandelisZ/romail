//! Panes that slide in and out at the side of the window: the sidebar on
//! the left, the assistant on the right ([`crate::ui::components::SplitPane`]
//! draws them with [`SplitPane::reveal`](crate::ui::components::SplitPane::reveal)).
//!
//! ```text
//!  closed          sliding (progress ≈ 0.5)              open
//!  |list…          |▓▓▓side|░ list…                      |sidebar |list…
//!                   ^ content laid out at full width, clipped by the
//!                     column; it moves 24 pt less than the edge (parallax)
//!                          ^ the edge: a lit 1 px rim on the pane, a
//!                            blurred shadow cast on the content, both as
//!                            strong as the edge is fast
//! ```
//!
//! * **Geometry.** The column's width springs from 0 to the pane's width
//!   ([`SpringConfig::PANE`]); the pane's content stays laid out at its
//!   full width, so its text never re-wraps, and is translated with the
//!   edge and clipped. Only the flexible pane beside it reflows.
//! * **Light.** GPUI has no custom shaders (see UI_GUIDE, "The Metal
//!   decision"), so the "shader" is native primitives whose parameters
//!   follow the spring: a Gaussian drop shadow (blur radius and opacity
//!   follow the edge's speed) clipped to the content side, a rim light on
//!   the edge, a slight fade and parallax of the content and, as the pane
//!   arrives, one specular sweep across its glass, driven by progress
//!   rather than time so it lands with the pane. Reduce Transparency drops
//!   the rim and the sweep.
//! * **Only on the user's toggles.** [`PaneSlide::follow`] animates a
//!   change only when nothing else about the layout changed in the same
//!   frame (no resize, no other pane coming or going, not the first
//!   frame): the window opening, a restored layout, a live resize and a
//!   narrow window re-arranging itself all snap.
//! * **Reduce Motion:** the pane is there (or gone) at once; one that
//!   arrives fades in over [`FADE`].
//! * Frames are asked for only while the spring moves or the fade runs.

use super::{Animated, Easing, Prefs, SpringConfig, envelope, lerp};
use crate::theme::Theme;
use gpui::{
    Bounds, BoxShadow, ContentMask, Corners, Hsla, IntoElement, Pixels, Styled, Window, canvas,
    fill, linear_color_stop, linear_gradient, point, px, size,
};
use std::time::{Duration, Instant};

/// How much less than its edge a sliding pane's content travels, in points.
pub const PARALLAX: f32 = 24.;

/// Under Reduce Motion, how long an arriving pane takes to fade in.
pub const FADE: Duration = Duration::from_millis(140);

/// The edge's speed (progress per second) taken as "full speed" for the
/// light and shadow; [`SpringConfig::PANE`] peaks at about 10.
const FULL_SPEED: f32 = 9.;

/// Which side of the window the pane slides from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The left (the sidebar): its right edge moves.
    Start,
    /// The right (the assistant): its left edge moves.
    End,
}

/// One frame of a slide, for drawing it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlideFrame {
    /// How much of the pane is on screen: 0 (none) ..= 1 (all of it).
    pub progress: f32,
    /// How fast the edge moves now, 0..=1: drives its shadow and light.
    pub speed: f32,
    /// On its way in (false: on its way out, and not to be clicked).
    pub opening: bool,
    /// Opacity of the pane's content.
    pub opacity: f32,
}

impl SlideFrame {
    /// The pane's content's offset from the column's leading edge for a
    /// pane `width` wide (see [`PARALLAX`]).
    pub fn content_offset(&self, side: Side, width: Pixels) -> Pixels {
        let hidden = 1. - self.progress;
        let parallax = px(PARALLAX).min(width);
        match side {
            Side::Start => -(width - parallax) * hidden,
            Side::End => -parallax * hidden,
        }
    }
}

/// A pane's slide: what the layout wants, and the spring on its way there.
/// The shell keeps one per pane and calls [`Self::follow`] and
/// [`Self::advance`] every frame.
#[derive(Clone, Debug)]
pub struct PaneSlide {
    reveal: Animated,
    /// What the layout wanted at the last frame; `None` before the first.
    wanted: Option<bool>,
    /// Reduce Motion: when the pane began to fade in.
    fade_from: Option<Instant>,
    /// Screenshots: a slide held at one point of its course.
    frozen: Option<SlideFrame>,
}

impl Default for PaneSlide {
    fn default() -> Self {
        Self::new()
    }
}

impl PaneSlide {
    pub fn new() -> Self {
        Self {
            reveal: Animated::new(0., SpringConfig::PANE),
            wanted: None,
            fade_from: None,
            frozen: None,
        }
    }

    /// What the layout wants this frame. `stable`: nothing else about the
    /// layout changed since the last frame (same window width, the same
    /// other panes, not the first frame), so a change of `wanted` is a
    /// toggle and slides; otherwise the pane snaps (an in-flight slide
    /// included: a live resize stops it where it is going).
    pub fn follow(&mut self, wanted: bool, stable: bool, now: Instant, prefs: Prefs) {
        let target = if wanted { 1. } else { 0. };
        let changed = self.wanted.is_some_and(|before| before != wanted);
        self.wanted = Some(wanted);
        if !stable {
            if self.reveal.target() != target || !self.reveal.is_settled() || changed {
                self.snap(target);
            }
            return;
        }
        if !changed {
            return;
        }
        self.frozen = None;
        if prefs.reduce_motion {
            self.snap(target);
            self.fade_from = wanted.then_some(now);
            return;
        }
        if let Some(at) = frozen_progress() {
            self.snap(target);
            self.frozen = Some(frozen_frame(at, wanted));
            return;
        }
        self.reveal.set_target(target, now);
    }

    fn snap(&mut self, target: f32) {
        self.reveal.reset(target);
        self.fade_from = None;
        self.frozen = None;
    }

    /// Advance to `now`. Returns `true` while a frame is needed.
    pub fn advance(&mut self, now: Instant, prefs: Prefs) -> bool {
        let moving = self.reveal.advance(now, prefs.reduce_motion);
        if let Some(from) = self.fade_from
            && now.saturating_duration_since(from) >= super::scaled(FADE)
        {
            self.fade_from = None;
        }
        moving || self.fade_from.is_some()
    }

    /// Whether any of the pane is on screen (it stays drawn while it slides
    /// out).
    pub fn visible(&self) -> bool {
        self.wanted == Some(true) || self.reveal.value() > 0.001 || self.frozen.is_some()
    }

    /// Whether the layout wants the pane.
    pub fn wanted(&self) -> bool {
        self.wanted == Some(true)
    }

    /// How much of the pane is on screen, 0..=1.
    pub fn progress(&self) -> f32 {
        match self.frozen {
            Some(frame) => frame.progress,
            None => self.reveal.value().clamp(0., 1.),
        }
    }

    /// The frame to draw while sliding or fading; `None` at rest.
    pub fn frame(&self, now: Instant) -> Option<SlideFrame> {
        if let Some(frame) = self.frozen {
            return Some(frame);
        }
        if let Some(from) = self.fade_from {
            let length = super::scaled(FADE).as_secs_f32().max(0.001);
            let t = now.saturating_duration_since(from).as_secs_f32() / length;
            return Some(SlideFrame {
                progress: 1.,
                speed: 0.,
                opening: true,
                opacity: Easing::EaseOut.apply(t),
            });
        }
        if self.reveal.is_settled() {
            return None;
        }
        let progress = self.reveal.value().clamp(0., 1.);
        Some(SlideFrame {
            progress,
            speed: (self.reveal.velocity().abs() / FULL_SPEED).min(1.),
            opening: self.reveal.target() > 0.5,
            opacity: sliding_opacity(progress),
        })
    }
}

/// The content's opacity while it slides: a slight fade, mostly gone by
/// the time half the pane is out.
fn sliding_opacity(progress: f32) -> f32 {
    lerp(0.45, 1., Easing::EaseOut.apply(progress))
}

/// `RUMOMAIL_PANE_FREEZE=0.3` (screenshot builds only): a slide stops at
/// that point of its course (0..1, from where it was to where it is going)
/// so a still frame of it can be captured and looked at.
#[cfg(feature = "screenshot")]
fn frozen_progress() -> Option<f32> {
    static AT: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    *AT.get_or_init(|| {
        rumomail_core::config::env::var_result("RUMOMAIL_PANE_FREEZE")
            .ok()
            .and_then(|value| value.trim().parse::<f32>().ok())
            .filter(|at| at.is_finite())
            .map(|at| at.clamp(0.01, 0.99))
    })
}

#[cfg(not(feature = "screenshot"))]
fn frozen_progress() -> Option<f32> {
    None
}

/// The frame a slide shows `at` (0..1) of its course: the spring is run
/// from rest until it gets there, so the edge's speed is the real one.
fn frozen_frame(at: f32, opening: bool) -> SlideFrame {
    let mut spring = super::Spring::new(0., SpringConfig::PANE);
    spring.set_target(1.);
    let step = Duration::from_micros(4_167);
    for _ in 0..480 {
        if spring.value() >= at {
            break;
        }
        spring.step(step, false);
    }
    let progress = if opening { at } else { 1. - at };
    SlideFrame {
        progress,
        speed: (spring.velocity().abs() / FULL_SPEED).min(1.),
        opening,
        opacity: sliding_opacity(progress),
    }
}

/// The colours of a sliding edge, from the theme.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EdgeLight {
    /// The shadow cast on the content beside the pane.
    pub shadow: Hsla,
    /// The lit rim along the edge.
    pub rim: Hsla,
    /// The sweep across the arriving pane.
    pub specular: Hsla,
    /// Reduce Transparency: no rim, no sweep.
    pub flat: bool,
}

impl EdgeLight {
    pub fn of(theme: &Theme, prefs: Prefs) -> Self {
        Self {
            shadow: theme.shadow_edge(),
            rim: theme.light_rim,
            specular: theme.light_specular,
            flat: prefs.reduce_transparency,
        }
    }
}

/// The light and shadow of a sliding edge, painted over the whole split
/// (give it `.absolute().size_full()` as the split's last child; it takes
/// no mouse). `width` is the pane's full width; the edge is at
/// `width * progress` from `side`.
pub fn edge_effects(
    side: Side,
    frame: SlideFrame,
    width: Pixels,
    light: EdgeLight,
) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| paint_edge(window, bounds, side, frame, width, light),
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// See [`edge_effects`]. A handful of primitives: one blurred shadow, two
/// gradient quads for the rim and its glow, four for the sweep.
pub fn paint_edge(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    side: Side,
    frame: SlideFrame,
    width: Pixels,
    light: EdgeLight,
) {
    let shown = width * frame.progress;
    let height = bounds.size.height;
    // The pane's visible part, and the content beside it (past the 1 px
    // divider).
    let (pane, content) = match side {
        Side::Start => (
            Bounds::new(bounds.origin, size(shown, height)),
            Bounds::new(
                point(bounds.left() + shown + px(1.), bounds.top()),
                size((bounds.size.width - shown - px(1.)).max(px(0.)), height),
            ),
        ),
        Side::End => (
            Bounds::new(
                point(bounds.right() - shown, bounds.top()),
                size(shown, height),
            ),
            Bounds::new(
                bounds.origin,
                size((bounds.size.width - shown - px(1.)).max(px(0.)), height),
            ),
        ),
    };
    let speed = frame.speed;
    if speed > 0.01 && content.size.width > px(0.) {
        // A Gaussian shadow from a tall block ending at the edge, seen
        // only on the content side: deeper and softer the faster it goes.
        let block = px(80.);
        let shape = match side {
            Side::Start => Bounds::new(
                point(pane.right() - block, bounds.top() - px(60.)),
                size(block, height + px(120.)),
            ),
            Side::End => Bounds::new(
                point(pane.left(), bounds.top() - px(60.)),
                size(block, height + px(120.)),
            ),
        };
        let push = match side {
            Side::Start => px(1. + 3. * speed),
            Side::End => px(-1. - 3. * speed),
        };
        let shadow = BoxShadow {
            color: light.shadow.alpha(light.shadow.a * speed),
            offset: point(push, px(0.)),
            blur_radius: px(lerp(6., 24., speed)),
            spread_radius: px(0.),
            inset: false,
        };
        window.with_content_mask(Some(ContentMask { bounds: content }), |window| {
            window.paint_drop_shadows(shape, Corners::default(), &[shadow]);
        });
    }
    if light.flat || pane.size.width < px(1.) {
        return;
    }
    // The rim: the pane's moving edge catches the light, brightest at the
    // top, as bright as it is fast.
    if speed > 0.01 {
        let x = match side {
            Side::Start => pane.right() - px(1.),
            Side::End => pane.left(),
        };
        let alpha = (light.rim.a * (1. + 3. * speed)).min(0.9) * speed.sqrt();
        window.paint_quad(fill(
            Bounds::new(point(x, pane.top()), size(px(1.), height)),
            linear_gradient(
                180.,
                linear_color_stop(light.rim.alpha(alpha), 0.),
                linear_color_stop(light.rim.alpha(alpha * 0.15), 1.),
            ),
        ));
        // And a soft glow just inside it, as if the glass's edge bent the
        // light: wider and brighter the faster it moves.
        let glow = px(lerp(6., 18., speed)).min(pane.size.width);
        let glow_alpha = alpha * 0.35;
        let (glow_bounds, angle) = match side {
            Side::Start => (
                Bounds::new(point(pane.right() - glow, pane.top()), size(glow, height)),
                90.,
            ),
            Side::End => (Bounds::new(pane.origin, size(glow, height)), 270.),
        };
        window.paint_quad(fill(
            glow_bounds,
            linear_gradient(
                angle,
                linear_color_stop(light.rim.alpha(0.), 0.),
                linear_color_stop(light.rim.alpha(glow_alpha), 1.),
            ),
        ));
    }
    // One sweep of light across the arriving glass, from the edge it
    // comes in by, finishing as the pane lands.
    if frame.opening {
        let t = ((frame.progress - 0.08) / 0.92).clamp(0., 1.);
        if t > 0. && t < 1. {
            // Swept over the pane's full width as laid out, so the band
            // keeps its size while the pane opens.
            let course = match side {
                Side::Start => Bounds::new(pane.origin, size(width, height)),
                Side::End => {
                    Bounds::new(point(pane.right() - width, pane.top()), size(width, height))
                }
            };
            let along = match side {
                Side::Start => t,
                Side::End => 1. - t,
            };
            let (center, half, _) = super::effects::sweep_geometry(course, along, 0.4);
            // Fainter than a panel's sweep: it rides on moving content.
            let brightness = envelope(t, 0.45) * 0.6;
            let halo = light.specular.alpha(light.specular.a * brightness);
            window.with_content_mask(Some(ContentMask { bounds: pane }), |window| {
                super::effects::paint_band(window, pane, px(0.), center, half, halo);
                super::effects::paint_band(
                    window,
                    pane,
                    px(0.),
                    center,
                    super::effects::core_half(half),
                    halo.alpha((halo.a * (1. + super::effects::SWEEP_CORE_GAIN)).min(1.)),
                );
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(8_333);

    fn run(slide: &mut PaneSlide, mut now: Instant) -> (Instant, usize) {
        let mut frames = 0;
        while slide.advance(now, Prefs::FULL) {
            now += FRAME;
            frames += 1;
            assert!(frames < 120, "settles within a second");
        }
        (now, frames)
    }

    #[test]
    fn the_first_frame_and_unstable_frames_snap_toggles_slide() {
        let start = Instant::now();
        let mut slide = PaneSlide::new();
        // The window opens with the pane shown: no animation.
        slide.follow(true, false, start, Prefs::FULL);
        assert!(!slide.advance(start, Prefs::FULL));
        assert_eq!(slide.progress(), 1.);
        assert!(slide.frame(start).is_none());
        // A toggle slides out, staying drawn on the way.
        slide.follow(false, true, start, Prefs::FULL);
        let mut now = start;
        for _ in 0..4 {
            now += FRAME;
            assert!(slide.advance(now, Prefs::FULL));
        }
        let frame = slide.frame(now).expect("sliding");
        assert!(frame.progress > 0. && frame.progress < 1., "{frame:?}");
        assert!(!frame.opening && frame.speed > 0.);
        assert!(slide.visible() && !slide.wanted());
        let (now, frames) = run(&mut slide, now);
        assert!(frames > 10, "it took a while: {frames}");
        assert_eq!(slide.progress(), 0.);
        assert!(!slide.visible());
        // A resize that changes what is wanted snaps.
        slide.follow(true, false, now, Prefs::FULL);
        assert!(!slide.advance(now, Prefs::FULL));
        assert_eq!(slide.progress(), 1.);
    }

    #[test]
    fn a_reversed_slide_continues_from_where_it_is() {
        let start = Instant::now();
        let mut slide = PaneSlide::new();
        slide.follow(false, true, start, Prefs::FULL);
        slide.follow(true, true, start, Prefs::FULL);
        let mut now = start;
        for _ in 0..6 {
            now += FRAME;
            slide.advance(now, Prefs::FULL);
        }
        let midway = slide.progress();
        assert!(midway > 0.1 && midway < 0.95, "{midway}");
        slide.follow(false, true, now, Prefs::FULL);
        now += FRAME;
        slide.advance(now, Prefs::FULL);
        let next = slide.progress();
        assert!(
            (next - midway).abs() < 0.12,
            "no jump: {midway} then {next}"
        );
        run(&mut slide, now);
        assert_eq!(slide.progress(), 0.);
    }

    #[test]
    fn reduce_motion_is_instant_with_a_short_fade_in() {
        let start = Instant::now();
        let reduced = Prefs {
            reduce_motion: true,
            reduce_transparency: false,
        };
        let mut slide = PaneSlide::new();
        slide.follow(false, true, start, reduced);
        slide.follow(true, true, start, reduced);
        assert_eq!(slide.progress(), 1.);
        assert!(slide.advance(start, reduced), "the fade wants frames");
        let frame = slide.frame(start + FADE / 2).unwrap();
        assert_eq!(frame.progress, 1.);
        assert!(frame.opacity > 0. && frame.opacity < 1.);
        assert!(!slide.advance(start + FADE, reduced));
        assert!(slide.frame(start + FADE).is_none());
        slide.follow(false, true, start + FADE, reduced);
        assert_eq!(slide.progress(), 0.);
        assert!(!slide.visible(), "gone at once");
    }

    #[test]
    fn the_content_moves_less_than_its_edge() {
        let width = px(220.);
        let frame = |progress| SlideFrame {
            progress,
            speed: 0.,
            opening: true,
            opacity: 1.,
        };
        assert_eq!(frame(1.).content_offset(Side::Start, width), px(0.));
        assert_eq!(frame(1.).content_offset(Side::End, width), px(0.));
        // Halfway the edge has moved 110 pt, the content 98.
        assert_eq!(frame(0.5).content_offset(Side::Start, width), px(-98.));
        assert_eq!(frame(0.5).content_offset(Side::End, width), px(-12.));
        let frozen = frozen_frame(0.3, true);
        assert!((frozen.progress - 0.3).abs() < 1e-6 && frozen.speed > 0.5);
        assert!((frozen_frame(0.3, false).progress - 0.7).abs() < 1e-6);
    }
}
