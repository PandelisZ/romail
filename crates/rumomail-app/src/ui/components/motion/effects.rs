//! Effect painters: the "glass" light of the design language, drawn with
//! GPUI's own primitives (rounded quads with two-stop linear gradients,
//! blurred and inset shadows, opacity). No custom shader is needed for any
//! of them, and none can sample what is behind a panel: GPUI has no
//! backdrop filter, so refraction is out of reach (see UI_GUIDE "Motion",
//! "The Metal decision").
//!
//! | Effect | Painter / element | Used by |
//! |---|---|---|
//! | Specular sweep (a soft halo with a bright core crossing a surface once) | [`sweep`], [`paint_sweep`], [`paint_band`] | palette open and mode change, toasts arriving, canvas briefings, reader hooks |
//! | Shimmer (a softer sweep on a small surface) | [`sweep`] with [`Effect::Shimmer`] colours | the palette selection, buttons confirming |
//! | Sheen (lit top edge and a soft gradient over the top of a panel) | [`GlassOverlay`] | palette, modals, toasts, context menus |
//! | Glow (an accent halo) | [`glow`] | focused glass, the AI stream caret |
//! | Burst (a ring of sparks) | [`paint_burst`] | the star / copied / sent flourishes |
//! | Fresh-text wash | [`StreamGlow`] | AI stream, canvas agent blocks |
//!
//! All of them paint nothing under Reduce Transparency (sheen, glow) or
//! Reduce Motion (anything that moves), and all are a handful of quads.

use super::{Easing, Prefs, Pulse, envelope, lerp};
use crate::theme::Theme;
use gpui::{
    Bounds, BoxShadow, Corners, Hsla, IntoElement, Pixels, Window, canvas, fill, linear_color_stop,
    linear_gradient, point, prelude::*, px, size,
};
use std::time::{Duration, Instant};

/// Effect descriptors (the contract's vocabulary; each maps to a painter
/// here).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Effect {
    /// A soft highlight band sweeping across a surface once (new content
    /// arrived: the canvas briefing, a fresh row, the palette opening).
    SpecularSweep { duration: Duration },
    /// The selection shimmer: a narrower, brighter sweep on a small surface.
    Shimmer { period: Duration },
    /// A focus glow around the focused block / palette.
    Glow { radius: f32 },
    /// The glass material: sheen, lit edge, shadow ([`GlassOverlay`]).
    Glass,
}

impl Effect {
    /// The palette and toast sweep.
    pub const SWEEP: Effect = Effect::SpecularSweep {
        duration: Duration::from_millis(720),
    };
    /// The selection shimmer.
    pub const SHIMMER: Effect = Effect::Shimmer {
        period: Duration::from_millis(520),
    };

    /// A [`Pulse`] that plays this effect once (sweep, shimmer).
    pub fn pulse(self) -> Pulse {
        match self {
            Effect::SpecularSweep { duration } => Pulse::new(duration),
            Effect::Shimmer { period } => Pulse::new(period),
            Effect::Glow { .. } | Effect::Glass => Pulse::new(Duration::from_millis(400)),
        }
    }
}

/// Light colours for the current palette. Light-mode panels are nearly
/// white, so their "light" is a faint accent-tinted glint rather than
/// white on white.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Light {
    /// Peak colour of a specular sweep on a panel.
    pub specular: Hsla,
    /// Peak colour of the shimmer on the (accent-tinted) selection.
    pub shimmer: Hsla,
    /// The sheen at the top edge of glass.
    pub sheen: Hsla,
    /// The lit rim (1 px inner highlight).
    pub rim: Hsla,
}

impl Light {
    pub fn of(theme: &Theme) -> Light {
        Light {
            specular: theme.light_specular,
            shimmer: theme.light_shimmer,
            sheen: theme.light_sheen,
            rim: theme.light_rim,
        }
    }
}

/// Paint a vertical band of light centred at `center` (window x) with
/// half-width `half`, clipped to `bounds` (corner radius `radius`): two
/// gradient quads, transparent → `color` → transparent.
pub fn paint_band(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    radius: Pixels,
    center: Pixels,
    half: Pixels,
    color: Hsla,
) {
    if color.a <= 0.001 || half <= px(0.5) {
        return;
    }
    let left = bounds.left();
    let right = bounds.right();
    let peak = color.a;
    let alpha_at = |x: Pixels| -> f32 {
        let d = (f32::from(x) - f32::from(center)).abs() / f32::from(half);
        peak * (1.0 - d).clamp(0.0, 1.0)
    };
    for (from, to) in [(center - half, center), (center, center + half)] {
        let x0 = from.max(left);
        let x1 = to.min(right);
        if x1 - x0 < px(0.5) {
            continue;
        }
        let quad_bounds = Bounds::new(point(x0, bounds.top()), size(x1 - x0, bounds.size.height));
        let touches_left = x0 <= left + px(0.5);
        let touches_right = x1 >= right - px(0.5);
        let corner = |touch: bool| if touch { radius } else { px(0.) };
        let corners = Corners {
            top_left: corner(touches_left),
            bottom_left: corner(touches_left),
            top_right: corner(touches_right),
            bottom_right: corner(touches_right),
        };
        let background = linear_gradient(
            90.,
            linear_color_stop(color.alpha(alpha_at(x0)), 0.),
            linear_color_stop(color.alpha(alpha_at(x1)), 1.),
        );
        window.paint_quad(fill(quad_bounds, background).corner_radii(corners));
    }
}

/// Where a sweep's band is at `progress` (0..1) across `bounds`, and how
/// bright it is: the band enters at the left edge, leaves at the right,
/// and swells in the middle.
pub fn sweep_geometry(bounds: Bounds<Pixels>, progress: f32, band: f32) -> (Pixels, Pixels, f32) {
    let width = f32::from(bounds.size.width);
    let half = (width * band).clamp(18., 220.);
    let travel = Easing::EaseInOut.apply(progress);
    let center = f32::from(bounds.left()) - half + travel * (width + 2. * half);
    (px(center), px(half), envelope(progress, 0.45))
}

/// Fraction of the halo's half-width taken by the bright core of a sweep.
pub const SWEEP_CORE: f32 = 0.22;
/// How much brighter than the halo the core is.
pub const SWEEP_CORE_GAIN: f32 = 0.9;

/// Half-width of a sweep's bright core for a halo of half-width `half`:
/// a fraction of it, never thinner than a few points, never wider than it.
pub fn core_half(half: Pixels) -> Pixels {
    (half * SWEEP_CORE).max(px(6.)).min(half)
}

/// Paint one sweep at `progress`: a wide, soft halo and a narrow, brighter
/// core riding in its middle, which is what makes it read as a specular
/// glint on glass rather than a fog passing over (four gradient quads).
pub fn paint_sweep(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    radius: Pixels,
    progress: f32,
    band: f32,
    color: Hsla,
) {
    let (center, half, brightness) = sweep_geometry(bounds, progress, band);
    let halo = color.alpha(color.a * brightness);
    paint_band(window, bounds, radius, center, half, halo);
    paint_band(
        window,
        bounds,
        radius,
        center,
        core_half(half),
        color.alpha((color.a * brightness * SWEEP_CORE_GAIN).min(1.)),
    );
}

/// An absolutely positioned layer that sweeps one band of light across its
/// parent (give the parent `.relative()`). `progress` comes from a
/// [`Pulse`]; `None` paints nothing. `band` is the band's half-width as a
/// fraction of the width (0.18 for panels, 0.35 for rows).
pub fn sweep(progress: Option<f32>, color: Hsla, radius: Pixels, band: f32) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let Some(progress) = progress else {
                return;
            };
            paint_sweep(window, bounds, radius, progress, band, color);
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// A sweep as a value, for views that keep it in a field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sweep {
    pub pulse: Pulse,
}

impl Sweep {
    pub fn new(effect: Effect) -> Self {
        Self {
            pulse: effect.pulse(),
        }
    }
    pub fn play(&mut self, now: Instant, prefs: Prefs) {
        self.pulse.trigger(now, prefs.reduce_motion);
    }
    pub fn play_after(&mut self, now: Instant, delay: Duration, prefs: Prefs) {
        self.pulse.trigger_after(now, delay, prefs.reduce_motion);
    }
    pub fn progress(&self, now: Instant) -> Option<f32> {
        self.pulse.progress(now)
    }
    pub fn active(&self, now: Instant) -> bool {
        self.pulse.active(now)
    }
}

/// An accent halo around a glass surface (use with `.shadow(vec![..])`
/// next to the surface's own shadow). `strength` 0..1.
pub fn glow(color: Hsla, strength: f32) -> BoxShadow {
    BoxShadow {
        color: color.alpha(color.a * 0.35 * strength.clamp(0., 1.)),
        offset: point(px(0.), px(0.)),
        blur_radius: px(lerp(6., 22., strength.clamp(0., 1.))),
        spread_radius: px(0.),
        inset: false,
    }
}

/// The light of a glass panel, painted over its fill and under nothing:
/// add as the **last** child of a `.relative()` panel (it does not take
/// the mouse). Sheen at the top, a lit rim, and the panel's sweep when one
/// is playing. Draws nothing under Reduce Transparency.
pub struct GlassOverlay {
    light: Light,
    radius: Pixels,
    sweep: Option<f32>,
    /// 0..1: extra brightness of the rim (focus, opening).
    lift: f32,
    enabled: bool,
}

impl GlassOverlay {
    pub fn new(theme: &Theme, prefs: Prefs, radius: Pixels) -> Self {
        Self {
            light: Light::of(theme),
            radius,
            sweep: None,
            lift: 0.,
            enabled: !prefs.reduce_transparency,
        }
    }
    /// A sweep at this progress (from a [`Sweep`]).
    pub fn sweep(mut self, progress: Option<f32>) -> Self {
        self.sweep = progress;
        self
    }
    /// Brighten the rim (0..1).
    pub fn lift(mut self, lift: f32) -> Self {
        self.lift = lift.clamp(0., 1.);
        self
    }
}

impl IntoElement for GlassOverlay {
    type Element = gpui::Canvas<()>;

    fn into_element(self) -> Self::Element {
        let GlassOverlay {
            light,
            radius,
            sweep,
            lift,
            enabled,
        } = self;
        canvas(
            |_, _, _| {},
            move |bounds: Bounds<Pixels>, _, window: &mut Window, _| {
                if !enabled || bounds.size.height <= px(2.) {
                    return;
                }
                // Sheen: the top third catches the light.
                let sheen_height = (bounds.size.height * 0.42).min(px(140.));
                let sheen = Bounds::new(bounds.origin, size(bounds.size.width, sheen_height));
                window.paint_quad(
                    fill(
                        sheen,
                        linear_gradient(
                            180.,
                            linear_color_stop(light.sheen, 0.),
                            linear_color_stop(light.sheen.alpha(0.), 1.),
                        ),
                    )
                    .corner_radii(Corners {
                        top_left: radius,
                        top_right: radius,
                        bottom_left: px(0.),
                        bottom_right: px(0.),
                    }),
                );
                // Lit rim: a 1 px highlight along the top edge, brighter in
                // the middle, inset by the radius so it follows the curve.
                let rim_alpha = light.rim.a * (1. + lift * 0.8);
                let inset = radius.min(bounds.size.width / 4.);
                let rim = Bounds::new(
                    point(bounds.left() + inset, bounds.top() + px(1.)),
                    size((bounds.size.width - inset * 2.).max(px(0.)), px(1.)),
                );
                let mid = Bounds::new(rim.origin, size(rim.size.width / 2., px(1.)));
                window.paint_quad(fill(
                    mid,
                    linear_gradient(
                        90.,
                        linear_color_stop(light.rim.alpha(0.), 0.),
                        linear_color_stop(light.rim.alpha(rim_alpha.min(1.)), 1.),
                    ),
                ));
                let mid2 = Bounds::new(
                    point(rim.left() + rim.size.width / 2., rim.top()),
                    size(rim.size.width / 2., px(1.)),
                );
                window.paint_quad(fill(
                    mid2,
                    linear_gradient(
                        90.,
                        linear_color_stop(light.rim.alpha(rim_alpha.min(1.)), 0.),
                        linear_color_stop(light.rim.alpha(0.), 1.),
                    ),
                ));
                if let Some(progress) = sweep {
                    paint_sweep(window, bounds, radius, progress, 0.18, light.specular);
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

/// A ring of `count` sparks around `center`, flying out and fading as `t`
/// goes 0 → 1. Each spark is a tiny rounded quad.
pub fn paint_burst(
    window: &mut Window,
    center: gpui::Point<Pixels>,
    reach: Pixels,
    t: f32,
    count: usize,
    color: Hsla,
) {
    let t = t.clamp(0., 1.);
    if t <= 0. || t >= 1. || count == 0 {
        return;
    }
    let travel = Easing::EaseOutQuint.apply(t);
    let fade = 1. - Easing::EaseInOut.apply(t);
    let spark = lerp(3.2, 1.2, t);
    for ix in 0..count {
        let angle = std::f32::consts::TAU * ix as f32 / count as f32 - std::f32::consts::FRAC_PI_2;
        let distance = f32::from(reach) * lerp(0.45, 1.0, travel);
        let x = f32::from(center.x) + angle.cos() * distance;
        let y = f32::from(center.y) + angle.sin() * distance;
        let bounds = Bounds::new(
            point(px(x - spark / 2.), px(y - spark / 2.)),
            size(px(spark), px(spark)),
        );
        window.paint_quad(fill(bounds, color.alpha(color.a * fade)).corner_radii(px(spark / 2.)));
    }
}

/// The "fresh text" highlight for streamed AI output (the AI panel, canvas
/// agent blocks): when the text grows, the newest block washes in with a
/// faint accent tint that fades over ~0.9 s. Keep one per stream.
///
/// ```text
/// self.glow.note_len(text.len(), motion::now(cx), prefs);   // when text arrives
/// let wash = self.glow.wash(&theme, now);                    // in render
/// block.when_some(wash, |el, bg| el.bg(bg))
/// if self.glow.active(now) { window.request_animation_frame() }
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamGlow {
    len: usize,
    pulse: Pulse,
}

impl Default for StreamGlow {
    fn default() -> Self {
        Self {
            len: 0,
            pulse: Pulse::new(Duration::from_millis(900)),
        }
    }
}

impl StreamGlow {
    /// Report the stream's current length. Growth restarts the wash;
    /// a shorter text (a new stream) resets without a wash.
    pub fn note_len(&mut self, len: usize, now: Instant, prefs: Prefs) {
        if len > self.len {
            self.pulse.trigger(now, prefs.reduce_motion);
        }
        self.len = len;
    }
    /// The block background while the wash runs.
    pub fn wash(&self, theme: &Theme, now: Instant) -> Option<Hsla> {
        let t = self.pulse.progress(now)?;
        let strength = 1. - Easing::EaseOut.apply(t);
        Some(theme.accent.alpha(0.10 * strength))
    }
    /// A soft accent glow for the caret / last line while streaming.
    pub fn caret_glow(&self, theme: &Theme, now: Instant) -> Option<BoxShadow> {
        let t = self.pulse.progress(now)?;
        Some(glow(theme.accent, 1. - t))
    }
    pub fn active(&self, now: Instant) -> bool {
        self.pulse.active(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Bounds;

    #[test]
    fn a_sweep_enters_left_crosses_and_leaves_right() {
        let bounds = Bounds::new(point(px(100.), px(0.)), size(px(600.), px(400.)));
        let (start, half, start_brightness) = sweep_geometry(bounds, 0., 0.18);
        assert!(start + half <= px(100.5), "starts just off the left edge");
        assert_eq!(start_brightness, 0.);
        let (middle, _, middle_brightness) = sweep_geometry(bounds, 0.5, 0.18);
        assert!(middle > px(300.) && middle < px(500.));
        assert!(middle_brightness > 0.9);
        let (end, half, end_brightness) = sweep_geometry(bounds, 1., 0.18);
        assert!(end - half >= px(699.5), "ends just off the right edge");
        assert!(end_brightness < 0.01);
        // The band is wide on a panel but bounded on a huge surface.
        let wide = Bounds::new(point(px(0.), px(0.)), size(px(4000.), px(10.)));
        assert_eq!(sweep_geometry(wide, 0.5, 0.18).1, px(220.));
    }

    #[test]
    fn a_sweep_has_a_narrow_core_inside_its_halo() {
        for half in [px(18.), px(110.), px(220.)] {
            let core = core_half(half);
            assert!(core < half || half <= px(6.), "{core:?} inside {half:?}");
            assert!(core >= px(6.).min(half), "never a hairline: {core:?}");
        }
        assert!(core_half(px(4.)) <= px(4.), "never wider than its halo");
        // Peak light of halo + core stays a glint, not a white-out.
        for theme in [Theme::dark(), Theme::light()] {
            let peak = theme.light_specular.a * (1. + SWEEP_CORE_GAIN);
            assert!(peak > 0.1 && peak < 0.25, "peak {peak}");
        }
    }

    #[test]
    fn stream_glow_washes_on_growth_only() {
        let theme = Theme::dark();
        let start = Instant::now();
        let mut glow = StreamGlow::default();
        assert_eq!(glow.wash(&theme, start), None);
        glow.note_len(10, start, Prefs::FULL);
        let wash = glow.wash(&theme, start).expect("growth washes");
        assert!(wash.a > 0.05);
        let later = start + Duration::from_millis(600);
        assert!(glow.wash(&theme, later).unwrap().a < wash.a, "it fades");
        assert!(!glow.active(start + Duration::from_secs(1)));
        // A new, shorter stream resets quietly.
        glow.note_len(3, start + Duration::from_secs(2), Prefs::FULL);
        assert_eq!(glow.wash(&theme, start + Duration::from_secs(2)), None);
        // Reduce Motion: no wash.
        let mut still = StreamGlow::default();
        still.note_len(
            5,
            start,
            Prefs {
                reduce_motion: true,
                reduce_transparency: false,
            },
        );
        assert_eq!(still.wash(&theme, start), None);
    }

    #[test]
    fn light_reads_on_both_palettes() {
        let dark = Light::of(&Theme::dark());
        let light = Light::of(&Theme::light());
        assert!(
            dark.specular.a > 0. && dark.specular.l > 0.9,
            "white light on dark glass"
        );
        assert!(
            light.specular.a > 0. && light.specular.a < 0.2,
            "a faint tint on white"
        );
        assert!(light.shimmer.a > dark.shimmer.a);
    }
}
