//! **(Round 4)** Motion: springs, timelines, idle fades and effect
//! primitives. Owner: **motion** (`ui/components/motion/**`, the palette's
//! visuals, `romail-platform/src/effects/**`). Contract: ARCHITECTURE.md
//! section 21.5; usage: `UI_GUIDE.md`, "Motion".
//!
//! Rules every animation follows:
//! * **Driven by frames, not timers.** A view that is animating calls
//!   `window.request_animation_frame()` from `render` while
//!   [`Spring::is_settled`] / [`Tween::is_done`] / [`IdleFade::animating`]
//!   say it is still moving, and stops asking when they do: an idle window
//!   renders nothing (idle CPU ~0).
//! * **Reduce Motion** (`Theme::reduce_motion`): springs snap
//!   ([`Spring::step`] with `reduce_motion = true`), tweens jump to the
//!   end, fades become instant; nothing slides or bounces.
//! * Per-frame work is a few float operations; no allocation, no layout
//!   changes driven by animation other than transforms/opacity where GPUI
//!   allows (frames < 8.3 ms).
//!
//! Real and tested here: [`Spring`], [`Tween`] + [`Easing`], [`IdleFade`]
//! (the standing "scrollbars hidden when idle" rule). STUB (motion): the
//! effect primitives ([`Effect`]) describe the look; their painters are the
//! motion agent's to build.

use std::time::{Duration, Instant};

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
    /// Retarget, keeping the current velocity (interruptible motion).
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }
    /// Jump to the target.
    pub fn snap(&mut self) {
        self.value = self.target;
        self.velocity = 0.0;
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

/// Easing curves for [`Tween`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Easing {
    Linear,
    /// Cubic ease-out: fast start, gentle stop (most UI).
    EaseOut,
    /// Cubic ease-in-out (cross-fades).
    EaseInOut,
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
        }
    }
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
    last_activity: Option<Instant>,
}

impl IdleFade {
    pub const SCROLLBAR: IdleFade = IdleFade {
        hold: Duration::from_millis(900),
        fade: Duration::from_millis(250),
        last_activity: None,
    };

    pub fn poke(&mut self, now: Instant) {
        self.last_activity = Some(now);
    }
    pub fn opacity(&self, now: Instant) -> f32 {
        let Some(at) = self.last_activity else {
            return 0.0;
        };
        let idle = now.saturating_duration_since(at);
        if idle <= self.hold {
            1.0
        } else if self.fade.is_zero() {
            0.0
        } else {
            let t = (idle - self.hold).as_secs_f32() / self.fade.as_secs_f32();
            1.0 - Easing::EaseInOut.apply(t)
        }
    }
    /// Whether a frame is needed to keep the fade going (during the fade
    /// only; during `hold` schedule one wake-up at `hold` instead).
    pub fn animating(&self, now: Instant) -> bool {
        self.last_activity.is_some_and(|at| {
            let idle = now.saturating_duration_since(at);
            idle > self.hold && idle < self.hold + self.fade
        })
    }
    /// When to wake up to start fading (for a one-shot timer while held).
    pub fn fade_starts_at(&self) -> Option<Instant> {
        self.last_activity.map(|at| at + self.hold)
    }
}

/// Effect primitives (STUB, motion): what the look is, for the painters the
/// motion agent builds on GPUI quads/gradients/shadows (or a Metal pass in
/// `romail_platform::effects` when GPUI cannot draw it).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Effect {
    /// A soft highlight band sweeping across a surface once (new content
    /// arrived: the canvas briefing, a fresh row).
    SpecularSweep { duration: Duration },
    /// Loading shimmer on placeholder blocks while the agent writes.
    Shimmer { period: Duration },
    /// A focus glow around the focused block / palette.
    Glow { radius: f32 },
    /// Frosted glass behind overlays (`glass::panel` today; refraction
    /// later via `romail_platform::effects::Effect::Glass`).
    Glass,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn springs_settle_retarget_and_snap_under_reduce_motion() {
        let mut spring = Spring::new(0.0, SpringConfig::SNAPPY);
        spring.set_target(100.0);
        let mut frames = 0;
        while spring.step(Duration::from_micros(8_333), false) {
            frames += 1;
            assert!(frames < 240, "a snappy spring settles within 2 s");
        }
        assert_eq!(spring.value(), 100.0);
        assert!(frames > 5, "it actually animated");
        // A bouncy spring overshoots, a snappy one does not.
        let mut bouncy = Spring::new(0.0, SpringConfig::BOUNCY);
        bouncy.set_target(1.0);
        let mut peak: f32 = 0.0;
        while bouncy.step(Duration::from_micros(8_333), false) {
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
        fade.poke(start);
        assert_eq!(fade.opacity(start + Duration::from_millis(500)), 1.0);
        assert!(!fade.animating(start + Duration::from_millis(500)));
        let mid = start + Duration::from_millis(1025);
        assert!(fade.animating(mid));
        assert!((0.0..1.0).contains(&fade.opacity(mid)));
        assert_eq!(fade.opacity(start + Duration::from_secs(2)), 0.0);
        assert!(!fade.animating(start + Duration::from_secs(2)));
        assert_eq!(
            fade.fade_starts_at(),
            Some(start + Duration::from_millis(900))
        );
    }
}
