//! **(Round 4)** Motion: springs, timelines, idle fades and the effect
//! painters behind the "glass" look. Owner: **motion**
//! (`ui/components/motion/**`, the palette's visuals,
//! `rumomail-platform/src/effects/**`). Contract: ARCHITECTURE.md section
//! 21.5; usage and the Metal decision: `UI_GUIDE.md`, "Motion".
//!
//! Rules every animation follows:
//! * **Decoration, never a gate.** State changes on the key press; motion
//!   only draws the way there. Nothing waits for an animation to finish,
//!   and a new target interrupts the old one mid-flight (springs keep
//!   their velocity).
//! * **Driven by frames, not timers.** A view that is animating calls
//!   `window.request_animation_frame()` from `render` while
//!   [`Animated::advance`] / [`Pulse::active`] / [`IdleFade::animating`]
//!   say something is still moving, and stops asking when they do: an idle
//!   window renders nothing (idle CPU ~0). One-shot wake-ups (the scrollbar
//!   hold) use a single timer, never a frame loop.
//! * **Reduce Motion** ([`Prefs::reduce_motion`]): springs snap, pulses
//!   (sweeps, shimmers, flourishes) do not run, fades are instant.
//!   **Reduce Transparency** ([`Prefs::reduce_transparency`]): no sheen,
//!   no specular light; materials are flat and opaque.
//! * Per-frame work is a few float operations and a handful of quads; no
//!   allocation proportional to content (frames < 8.3 ms).
//! * Time comes from [`now`] (the executor's clock, so tests can advance
//!   it) and is stretched by [`time_scale`] (`RUMOMAIL_MOTION_SCALE=10` plays
//!   every animation ten times slower, for screen captures and tuning).
//!
//! Pieces: [`Spring`] / [`Animated`] (a spring with its own frame clock),
//! [`Tween`] + [`Easing`], [`Pulse`] (one-shot 0→1 timelines),
//! [`IdleFade`] (the hidden-when-idle scrollbar rule), [`effects`]
//! (specular sweep, shimmer, sheen, glow, the glass panel overlay, the AI
//! stream highlight), [`flourish`] (action feedback: archive, trash, send,
//! snooze, star, undo, copied) and [`palette`] (the command palette's
//! liquid-glass motion).

pub mod effects;
pub mod flourish;
pub mod palette;
pub mod slide;

pub use effects::{Effect, GlassOverlay, Sweep, glow};
pub use flourish::{Flourish, FlourishIcon};

use crate::theme::Theme;
use gpui::App;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The user's motion and transparency preferences, as the motion layer
/// reads them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Prefs {
    /// System "Reduce motion" (or GPUI's own flag): no slides, bounces,
    /// sweeps or shimmers; springs snap.
    pub reduce_motion: bool,
    /// System "Reduce transparency": no translucent sheen or light.
    pub reduce_transparency: bool,
}

impl Prefs {
    pub const FULL: Prefs = Prefs {
        reduce_motion: false,
        reduce_transparency: false,
    };
}

/// The preferences in effect (theme + GPUI's global flag).
pub fn prefs(cx: &App) -> Prefs {
    let theme = Theme::get(cx);
    Prefs {
        reduce_motion: theme.reduce_motion || cx.reduce_motion(),
        reduce_transparency: theme.reduce_transparency,
    }
}

/// The clock animations read: the executor's (real time in the app, the
/// controllable fake clock in tests).
pub fn now(cx: &App) -> Instant {
    cx.background_executor().now()
}

/// How many times slower than normal animations play
/// (`RUMOMAIL_MOTION_SCALE`, 1–50, default 1). For screen captures and for
/// judging feel frame by frame; never set in normal use.
pub fn time_scale() -> f32 {
    static SCALE: OnceLock<f32> = OnceLock::new();
    *SCALE.get_or_init(|| {
        rumomail_core::config::env::var_result("RUMOMAIL_MOTION_SCALE")
            .ok()
            .and_then(|value| value.trim().parse::<f32>().ok())
            .filter(|scale| scale.is_finite())
            .map_or(1.0, |scale| scale.clamp(1.0, 50.0))
    })
}

/// `duration` stretched by [`time_scale`].
pub fn scaled(duration: Duration) -> Duration {
    duration.mul_f32(time_scale())
}

/// Spring parameters (mass-spring-damper).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringConfig {
    pub stiffness: f32,
    pub damping: f32,
    pub mass: f32,
}

impl SpringConfig {
    /// UI default: quick, no visible overshoot (selection, panes).
    pub const SNAPPY: SpringConfig = SpringConfig {
        stiffness: 520.0,
        damping: 46.0,
        mass: 1.0,
    };
    /// Overlays and cards appearing.
    pub const GENTLE: SpringConfig = SpringConfig {
        stiffness: 240.0,
        damping: 30.0,
        mass: 1.0,
    };
    /// A little overshoot (playful confirmations only).
    pub const BOUNCY: SpringConfig = SpringConfig {
        stiffness: 300.0,
        damping: 18.0,
        mass: 1.0,
    };
    /// Glass panels opening: fast, with a hint of overshoot (about 4%), so
    /// the panel "lands" rather than slides.
    pub const LIQUID: SpringConfig = SpringConfig {
        stiffness: 420.0,
        damping: 28.0,
        mass: 1.0,
    };
    /// The selection highlight gliding between rows: critically damped
    /// and quick, so holding an arrow key never lags visibly.
    pub const GLIDE: SpringConfig = SpringConfig {
        stiffness: 900.0,
        damping: 60.0,
        mass: 1.0,
    };
    /// A pane sliding in or out (the sidebar, the assistant): quick and
    /// just under critical damping (ζ ≈ 0.91), so it lands firmly with no
    /// visible overshoot (under 0.2%): 60% in ~75 ms, 99% in ~225 ms, at
    /// rest in ~340 ms.
    pub const PANE: SpringConfig = SpringConfig {
        stiffness: 640.0,
        damping: 46.0,
        mass: 1.0,
    };
}

/// A one-dimensional spring. Animate several values with several springs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    pub config: SpringConfig,
    value: f32,
    velocity: f32,
    target: f32,
}

/// Distance and speed below which a spring counts as settled.
const REST_DELTA: f32 = 0.001;
const REST_SPEED: f32 = 0.01;
/// Largest integration step (stable for the configs above).
const MAX_STEP: f32 = 1.0 / 240.0;

impl Spring {
    pub fn new(value: f32, config: SpringConfig) -> Spring {
        Spring {
            config,
            value,
            velocity: 0.0,
            target: value,
        }
    }
    pub fn value(&self) -> f32 {
        self.value
    }
    pub fn target(&self) -> f32 {
        self.target
    }
    pub fn velocity(&self) -> f32 {
        self.velocity
    }
    /// Retarget, keeping the current velocity (interruptible motion).
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }
    /// Jump to the target.
    pub fn snap(&mut self) {
        self.value = self.target;
        self.velocity = 0.0;
    }
    /// Put the spring at `value`, at rest there (no animation).
    pub fn reset(&mut self, value: f32) {
        self.value = value;
        self.target = value;
        self.velocity = 0.0;
    }
    /// Kick the value (a "pop" around the current target).
    pub fn impulse(&mut self, velocity: f32) {
        self.velocity += velocity;
    }
    pub fn is_settled(&self) -> bool {
        (self.value - self.target).abs() < REST_DELTA && self.velocity.abs() < REST_SPEED
    }
    /// Advance by `dt` (time since the last frame, capped at 100 ms so a
    /// stalled frame does not explode). Returns `true` while still moving.
    pub fn step(&mut self, dt: Duration, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.snap();
            return false;
        }
        let mut remaining = dt.as_secs_f32().min(0.1);
        while remaining > 0.0 {
            let h = remaining.min(MAX_STEP);
            let force = -self.config.stiffness * (self.value - self.target)
                - self.config.damping * self.velocity;
            self.velocity += force / self.config.mass.max(0.001) * h;
            self.value += self.velocity * h;
            remaining -= h;
        }
        if self.is_settled() {
            self.snap();
            return false;
        }
        true
    }
}

/// A spring with its own frame clock: what a view keeps in a field (or in
/// keyed element state) to animate one value.
///
/// ```text
/// // on a state change (any thread of control, any time):
/// self.height.set_target(new_height, motion::now(cx));
/// // in render:
/// if self.height.advance(motion::now(cx), prefs.reduce_motion) {
///     window.request_animation_frame();
/// }
/// div().h(px(self.height.value()))
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Animated {
    spring: Spring,
    /// When the spring was last advanced; `None` while it is at rest.
    last: Option<Instant>,
}

impl Animated {
    pub fn new(value: f32, config: SpringConfig) -> Self {
        Self {
            spring: Spring::new(value, config),
            last: None,
        }
    }
    pub fn value(&self) -> f32 {
        self.spring.value()
    }
    pub fn target(&self) -> f32 {
        self.spring.target()
    }
    /// Units per second, signed.
    pub fn velocity(&self) -> f32 {
        self.spring.velocity()
    }
    pub fn is_settled(&self) -> bool {
        self.spring.is_settled()
    }
    /// Move towards `target` from wherever the value is now, keeping its
    /// velocity. The clock starts at `now` if the spring was at rest, so
    /// the first frame does not jump.
    pub fn set_target(&mut self, target: f32, now: Instant) {
        if self.spring.target() == target {
            return;
        }
        if self.last.is_none() {
            self.last = Some(now);
        }
        self.spring.set_target(target);
    }
    /// Be at `value` now, without animating.
    pub fn reset(&mut self, value: f32) {
        self.spring.reset(value);
        self.last = None;
    }
    /// Start from `from` and spring to the current target.
    pub fn start_from(&mut self, from: f32, now: Instant) {
        let target = self.spring.target();
        self.spring.reset(from);
        self.spring.set_target(target);
        self.last = Some(now);
    }
    /// Kick the value (see [`Spring::impulse`]).
    pub fn impulse(&mut self, velocity: f32, now: Instant) {
        if self.last.is_none() {
            self.last = Some(now);
        }
        self.spring.impulse(velocity);
    }
    /// Advance to `now`. Returns `true` while still moving: the caller asks
    /// for another frame then, and only then.
    pub fn advance(&mut self, now: Instant, reduce_motion: bool) -> bool {
        let Some(last) = self.last else {
            if reduce_motion || self.spring.is_settled() {
                self.spring.snap();
                return false;
            }
            // Retargeted through `spring` without a clock: start it now.
            self.last = Some(now);
            return true;
        };
        let dt = now.saturating_duration_since(last).div_f32(time_scale());
        self.last = Some(now);
        let moving = self.spring.step(dt, reduce_motion);
        if !moving {
            self.last = None;
        }
        moving
    }
}

/// Something that appears and disappears with a spring: `progress` runs
/// 0 → 1 on [`Presence::show`] and back on [`Presence::hide`]. Keep the
/// element mounted while [`Presence::is_visible`] so it can animate out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Presence {
    progress: Animated,
}

impl Presence {
    /// Hidden, about to appear.
    pub fn hidden(config: SpringConfig) -> Self {
        Self {
            progress: Animated::new(0.0, config),
        }
    }
    /// Fully shown, at rest (about to be hidden).
    pub fn shown(config: SpringConfig) -> Self {
        Self {
            progress: Animated::new(1.0, config),
        }
    }
    pub fn show(&mut self, now: Instant) {
        self.progress.set_target(1.0, now);
    }
    pub fn hide(&mut self, now: Instant) {
        self.progress.set_target(0.0, now);
    }
    /// Whether it was last asked to show.
    pub fn is_shown(&self) -> bool {
        self.progress.target() > 0.5
    }
    /// Whether anything of it is still on screen.
    pub fn is_visible(&self) -> bool {
        self.is_shown() || self.progress.value() > 0.002
    }
    /// 0 (gone) .. 1 (fully in); may overshoot a little with a bouncy
    /// config.
    pub fn progress(&self) -> f32 {
        self.progress.value()
    }
    pub fn advance(&mut self, now: Instant, reduce_motion: bool) -> bool {
        self.progress.advance(now, reduce_motion)
    }
}

/// A one-shot timeline: [`Pulse::trigger`] starts it, [`Pulse::progress`]
/// runs 0 → 1 over `duration` and is `None` before and after. For
/// decorations that play once (a specular sweep, a shimmer, a flourish):
/// under Reduce Motion they do not play at all.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pulse {
    pub duration: Duration,
    started: Option<Instant>,
}

impl Pulse {
    pub const fn new(duration: Duration) -> Self {
        Self {
            duration,
            started: None,
        }
    }
    /// Start (or restart) now. Does nothing under Reduce Motion.
    pub fn trigger(&mut self, now: Instant, reduce_motion: bool) {
        self.started = (!reduce_motion).then_some(now);
    }
    /// Start after `delay` (staggered decorations).
    pub fn trigger_after(&mut self, now: Instant, delay: Duration, reduce_motion: bool) {
        self.started = (!reduce_motion).then(|| now + scaled(delay));
    }
    pub fn cancel(&mut self) {
        self.started = None;
    }
    /// 0..=1 while running (0 while waiting for a delayed start); `None`
    /// when idle or finished.
    pub fn progress(&self, now: Instant) -> Option<f32> {
        let started = self.started?;
        let length = scaled(self.duration);
        if now < started {
            return Some(0.0);
        }
        let elapsed = now - started;
        if length.is_zero() || elapsed >= length {
            return None;
        }
        Some(elapsed.as_secs_f32() / length.as_secs_f32())
    }
    /// Whether a frame is needed for it.
    pub fn active(&self, now: Instant) -> bool {
        self.progress(now).is_some()
    }
}

/// Easing curves for [`Tween`] and for shaping [`Pulse`] progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Easing {
    Linear,
    /// Cubic ease-out: fast start, gentle stop (most UI).
    EaseOut,
    /// Cubic ease-in-out (cross-fades, sweeps).
    EaseInOut,
    /// Quintic ease-out: a fast reveal that lingers at the end.
    EaseOutQuint,
}

impl Easing {
    pub fn apply(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Easing::Linear => t,
            Easing::EaseOut => 1.0 - (1.0 - t).powi(3),
            Easing::EaseInOut => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
                }
            }
            Easing::EaseOutQuint => 1.0 - (1.0 - t).powi(5),
        }
    }
}

/// A rise-and-fall envelope over 0..1: 0 at both ends, 1 at `peak`.
/// Shapes the brightness of sweeps and flashes.
pub fn envelope(t: f32, peak: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let peak = peak.clamp(0.01, 0.99);
    if t <= peak {
        Easing::EaseOut.apply(t / peak)
    } else {
        1.0 - Easing::EaseInOut.apply((t - peak) / (1.0 - peak))
    }
}

/// Linear interpolation.
pub fn lerp(from: f32, to: f32, t: f32) -> f32 {
    from + (to - from) * t
}

/// A timed interpolation from `from` to `to`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tween {
    pub from: f32,
    pub to: f32,
    pub start: Instant,
    pub duration: Duration,
    pub easing: Easing,
}

impl Tween {
    /// `duration` should come from `Theme::duration` (zero under Reduce
    /// Motion, which makes the tween finish at once).
    pub fn new(from: f32, to: f32, start: Instant, duration: Duration, easing: Easing) -> Tween {
        Tween {
            from,
            to,
            start,
            duration,
            easing,
        }
    }
    pub fn value_at(&self, now: Instant) -> f32 {
        if self.duration.is_zero() {
            return self.to;
        }
        let t =
            now.saturating_duration_since(self.start).as_secs_f32() / self.duration.as_secs_f32();
        self.from + (self.to - self.from) * self.easing.apply(t)
    }
    pub fn is_done(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= self.duration
    }
}

/// Show-on-activity, fade-when-idle: the standing rule for scrollbars
/// (visible while scrolling or hovered, then fade out). `poke` on scroll
/// or hover; read `opacity` in `render`; request frames while `animating`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IdleFade {
    /// Fully visible this long after the last activity.
    pub hold: Duration,
    /// Then fades out over this long (zero under Reduce Motion: it just
    /// disappears).
    pub fade: Duration,
    /// Fades in over this long when activity starts from hidden.
    pub fade_in: Duration,
    last_activity: Option<Instant>,
    /// When the current visible stretch began (for the fade-in).
    shown_at: Option<Instant>,
}

impl IdleFade {
    pub const SCROLLBAR: IdleFade = IdleFade {
        hold: Duration::from_millis(900),
        fade: Duration::from_millis(250),
        fade_in: Duration::from_millis(120),
        last_activity: None,
        shown_at: None,
    };

    /// The same rule with instant transitions (Reduce Motion).
    pub fn instant(mut self) -> IdleFade {
        self.fade = Duration::ZERO;
        self.fade_in = Duration::ZERO;
        self
    }

    pub fn poke(&mut self, now: Instant) {
        if self.opacity(now) <= 0.0 {
            self.shown_at = Some(now);
        }
        self.last_activity = Some(now);
    }
    pub fn opacity(&self, now: Instant) -> f32 {
        let Some(at) = self.last_activity else {
            return 0.0;
        };
        let idle = now.saturating_duration_since(at);
        let out = if idle <= self.hold {
            1.0
        } else if self.fade.is_zero() {
            0.0
        } else {
            let t = (idle - self.hold).as_secs_f32() / self.fade.as_secs_f32();
            1.0 - Easing::EaseInOut.apply(t)
        };
        let fade_in = match self.shown_at {
            Some(shown) if !self.fade_in.is_zero() => Easing::EaseOut.apply(
                now.saturating_duration_since(shown).as_secs_f32() / self.fade_in.as_secs_f32(),
            ),
            _ => 1.0,
        };
        out.min(fade_in)
    }
    /// Whether a frame is needed to keep a fade going (fading in or out;
    /// during `hold` schedule one wake-up at [`Self::fade_starts_at`]).
    pub fn animating(&self, now: Instant) -> bool {
        let Some(at) = self.last_activity else {
            return false;
        };
        let idle = now.saturating_duration_since(at);
        let fading_out = idle > self.hold && idle < self.hold + self.fade;
        let fading_in = self
            .shown_at
            .is_some_and(|shown| now.saturating_duration_since(shown) < self.fade_in);
        fading_out || (fading_in && idle <= self.hold)
    }
    /// When to wake up to start fading (for a one-shot timer while held).
    pub fn fade_starts_at(&self) -> Option<Instant> {
        self.last_activity.map(|at| at + self.hold)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(8_333);

    #[test]
    fn springs_settle_retarget_and_snap_under_reduce_motion() {
        let mut spring = Spring::new(0.0, SpringConfig::SNAPPY);
        spring.set_target(100.0);
        let mut frames = 0;
        while spring.step(FRAME, false) {
            frames += 1;
            assert!(frames < 240, "a snappy spring settles within 2 s");
        }
        assert_eq!(spring.value(), 100.0);
        assert!(frames > 5, "it actually animated");
        // A bouncy spring overshoots, a snappy one does not.
        let mut bouncy = Spring::new(0.0, SpringConfig::BOUNCY);
        bouncy.set_target(1.0);
        let mut peak: f32 = 0.0;
        while bouncy.step(FRAME, false) {
            peak = peak.max(bouncy.value());
        }
        assert!(peak > 1.0);
        // Reduce Motion: one step lands on the target.
        let mut reduced = Spring::new(0.0, SpringConfig::GENTLE);
        reduced.set_target(5.0);
        assert!(!reduced.step(Duration::from_millis(1), true));
        assert_eq!(reduced.value(), 5.0);
        // A huge dt (stalled frame) stays finite.
        let mut stalled = Spring::new(0.0, SpringConfig::SNAPPY);
        stalled.set_target(1.0);
        stalled.step(Duration::from_secs(10), false);
        assert!(stalled.value().is_finite());
    }

    #[test]
    fn every_config_settles_without_runaway() {
        for config in [
            SpringConfig::SNAPPY,
            SpringConfig::GENTLE,
            SpringConfig::BOUNCY,
            SpringConfig::LIQUID,
            SpringConfig::GLIDE,
            SpringConfig::PANE,
        ] {
            let mut spring = Spring::new(0.0, config);
            spring.set_target(1.0);
            let mut frames = 0;
            let mut peak: f32 = 0.0;
            while spring.step(FRAME, false) {
                frames += 1;
                peak = peak.max(spring.value());
                assert!(frames < 360, "{config:?} settles within 3 s");
            }
            assert!(peak < 1.35, "{config:?} overshoots at most 35%");
        }
        // The glide never overshoots (holding an arrow key must not wobble).
        let mut glide = Spring::new(0.0, SpringConfig::GLIDE);
        glide.set_target(32.0);
        while glide.step(FRAME, false) {
            assert!(glide.value() <= 32.0 + 0.01);
        }
    }

    #[test]
    fn a_retargeted_spring_keeps_its_velocity() {
        let start = Instant::now();
        let mut value = Animated::new(0.0, SpringConfig::SNAPPY);
        value.set_target(100.0, start);
        let mut now = start;
        for _ in 0..6 {
            now += FRAME;
            assert!(value.advance(now, false));
        }
        let midway = value.value();
        assert!(midway > 0.0 && midway < 100.0);
        // Interrupt: back to 0. It keeps moving forward for a moment
        // (momentum) instead of reversing instantly.
        value.set_target(0.0, now);
        now += FRAME;
        value.advance(now, false);
        assert!(value.value() > midway, "momentum carries it on");
        while value.advance(now, false) {
            now += FRAME;
        }
        assert_eq!(value.value(), 0.0);
        assert!(value.is_settled());
        // At rest, advancing asks for no frames.
        assert!(!value.advance(now + Duration::from_secs(1), false));
    }

    #[test]
    fn animated_starts_its_clock_on_retarget_and_snaps_under_reduce_motion() {
        let start = Instant::now();
        let mut value = Animated::new(0.0, SpringConfig::GENTLE);
        // A long idle gap before the retarget must not count as elapsed.
        let later = start + Duration::from_secs(30);
        value.set_target(1.0, later);
        assert!(value.advance(later + FRAME, false));
        assert!(
            value.value() < 0.1,
            "one frame in, not 100 ms in: {}",
            value.value()
        );
        let mut reduced = Animated::new(0.0, SpringConfig::GENTLE);
        reduced.set_target(1.0, start);
        assert!(!reduced.advance(start + FRAME, true));
        assert_eq!(reduced.value(), 1.0);
        // An impulse around the target animates and comes back.
        let mut pop = Animated::new(1.0, SpringConfig::BOUNCY);
        pop.impulse(6.0, start);
        let mut now = start;
        let mut peak: f32 = 1.0;
        while pop.advance(now, false) {
            now += FRAME;
            peak = peak.max(pop.value());
        }
        assert!(peak > 1.05);
        assert_eq!(pop.value(), 1.0);
    }

    #[test]
    fn presence_animates_in_and_out_and_stays_mounted_while_leaving() {
        let start = Instant::now();
        let mut presence = Presence::hidden(SpringConfig::LIQUID);
        assert!(!presence.is_visible());
        presence.show(start);
        assert!(presence.is_visible() && presence.is_shown());
        let mut now = start;
        while presence.advance(now, false) {
            now += FRAME;
        }
        assert_eq!(presence.progress(), 1.0);
        presence.hide(now);
        now += FRAME * 3;
        presence.advance(now, false);
        assert!(!presence.is_shown());
        assert!(presence.is_visible(), "still on screen while leaving");
        while presence.advance(now, false) {
            now += FRAME;
        }
        assert!(!presence.is_visible());
    }

    #[test]
    fn pulses_play_once_and_never_under_reduce_motion() {
        let start = Instant::now();
        let mut pulse = Pulse::new(Duration::from_millis(400));
        assert_eq!(pulse.progress(start), None);
        pulse.trigger(start, false);
        assert_eq!(pulse.progress(start), Some(0.0));
        let half = pulse.progress(start + Duration::from_millis(200)).unwrap();
        assert!((half - 0.5).abs() < 0.01);
        assert!(!pulse.active(start + Duration::from_millis(400)));
        pulse.trigger_after(start, Duration::from_millis(100), false);
        assert_eq!(pulse.progress(start + Duration::from_millis(50)), Some(0.0));
        assert!(pulse.active(start + Duration::from_millis(450)));
        pulse.trigger(start, true);
        assert_eq!(pulse.progress(start), None, "Reduce Motion: no decoration");
    }

    #[test]
    fn envelopes_rise_and_fall() {
        assert_eq!(envelope(0.0, 0.3), 0.0);
        assert_eq!(envelope(0.3, 0.3), 1.0);
        assert!(envelope(1.0, 0.3).abs() < 1e-6);
        assert!(envelope(0.15, 0.3) > 0.5);
    }

    #[test]
    fn tweens_and_idle_fades() {
        let start = Instant::now();
        let tween = Tween::new(
            0.0,
            10.0,
            start,
            Duration::from_millis(200),
            Easing::EaseOut,
        );
        assert_eq!(tween.value_at(start), 0.0);
        assert!(
            tween.value_at(start + Duration::from_millis(100)) > 5.0,
            "ease-out is ahead"
        );
        assert_eq!(tween.value_at(start + Duration::from_millis(400)), 10.0);
        assert!(tween.is_done(start + Duration::from_millis(200)));
        let instant = Tween::new(0.0, 1.0, start, Duration::ZERO, Easing::Linear);
        assert_eq!(instant.value_at(start), 1.0);

        let mut fade = IdleFade::SCROLLBAR;
        assert_eq!(fade.opacity(start), 0.0, "hidden until used");
        assert!(!fade.animating(start));
        fade.poke(start);
        // Fades in over ~120 ms, asking for frames meanwhile.
        assert!(fade.opacity(start + Duration::from_millis(40)) < 1.0);
        assert!(fade.animating(start + Duration::from_millis(40)));
        assert_eq!(fade.opacity(start + Duration::from_millis(500)), 1.0);
        assert!(
            !fade.animating(start + Duration::from_millis(500)),
            "no frames while held"
        );
        let mid = start + Duration::from_millis(1025);
        assert!(fade.animating(mid));
        assert!((0.0..1.0).contains(&fade.opacity(mid)));
        assert_eq!(fade.opacity(start + Duration::from_secs(2)), 0.0);
        assert!(!fade.animating(start + Duration::from_secs(2)));
        assert_eq!(
            fade.fade_starts_at(),
            Some(start + Duration::from_millis(900))
        );
        // Continuous activity keeps it fully visible (no flicker of the
        // fade-in on every poke).
        fade.poke(start + Duration::from_millis(700));
        assert_eq!(fade.opacity(start + Duration::from_millis(720)), 1.0);

        // Reduce Motion: on and off with no fades at all.
        let mut instant = IdleFade::SCROLLBAR.instant();
        instant.poke(start);
        assert_eq!(instant.opacity(start), 1.0);
        assert!(!instant.animating(start));
        assert_eq!(instant.opacity(start + Duration::from_millis(901)), 0.0);
        assert!(!instant.animating(start + Duration::from_millis(901)));
    }
}
