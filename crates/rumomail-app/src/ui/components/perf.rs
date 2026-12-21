//! Debug performance overlay (`cmd-alt-p`): frame build time and frame rate.
//!
//! * **build** = wall time from the start of the root view's `render` to the
//!   paint of the last element of the frame, i.e. everything GPUI does on the
//!   UI thread for one frame (render, layout, prepaint, paint). The budget is
//!   8.3 ms for 120 Hz.
//! * **fps** = frames presented per second, from the interval between frames.
//!
//! While the overlay is visible it requests a new frame every frame, so the
//! numbers are a continuous worst case: the root view is rebuilt each time
//! (cached views, such as the sidebar, are reused unless they changed).
//! With the overlay hidden GPUI only draws when something changes.
//!
//! Wiring (done once, in the shell): call [`PerfMonitor::begin_frame`] first
//! thing in the root `render`, and add [`PerfMonitor::overlay`] as the last
//! child when visible.

use crate::theme::{Theme, radius, space, text};
use gpui::{
    App, Bounds, IntoElement, Pixels, SharedString, canvas, deferred, div, fill, point, prelude::*,
    px, size,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Instant;

const HISTORY: usize = 120;
/// 120 Hz frame budget in milliseconds.
pub const BUDGET_MS: f32 = 8.33;

#[derive(Default)]
struct PerfState {
    frame_started: Option<Instant>,
    previous_frame_started: Option<Instant>,
    build_ms: VecDeque<f32>,
    interval_ms: VecDeque<f32>,
    frames: u64,
    /// Every frame since [`PerfMonitor::keep_everything`] (`--perf-report`).
    everything: Option<Vec<f32>>,
}

/// The distribution of frame build times over a whole measuring run.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PerfReport {
    pub frames: usize,
    pub median_ms: f32,
    pub p95_ms: f32,
    pub p99_ms: f32,
    pub max_ms: f32,
    /// Frames over the 120 Hz budget ([`BUDGET_MS`]).
    pub over_budget: usize,
    /// Frames over 16.7 ms: visible as a hitch even at 60 Hz.
    pub over_16ms: usize,
}

impl PerfReport {
    pub fn from_samples(samples: &[f32]) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(f32::total_cmp);
        let at = |q: f32| sorted[((sorted.len() as f32 * q) as usize).min(sorted.len() - 1)];
        Self {
            frames: sorted.len(),
            median_ms: at(0.5),
            p95_ms: at(0.95),
            p99_ms: at(0.99),
            max_ms: sorted[sorted.len() - 1],
            over_budget: sorted.iter().filter(|ms| **ms > BUDGET_MS).count(),
            over_16ms: sorted.iter().filter(|ms| **ms > 16.7).count(),
        }
    }
}

impl std::fmt::Display for PerfReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} frames: median {:.1} ms, p95 {:.1}, p99 {:.1}, max {:.1}; {} over {BUDGET_MS:.1} ms, {} over 16.7 ms",
            self.frames,
            self.median_ms,
            self.p95_ms,
            self.p99_ms,
            self.max_ms,
            self.over_budget,
            self.over_16ms
        )
    }
}

/// Aggregates over the last [`HISTORY`] frames.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PerfSnapshot {
    pub frames: u64,
    pub last_ms: f32,
    pub avg_ms: f32,
    pub p95_ms: f32,
    pub max_ms: f32,
    pub fps: f32,
}

/// Cheap to clone; lives in the shell. Not an entity on purpose: recording a
/// sample must not itself schedule a re-render.
#[derive(Clone, Default)]
pub struct PerfMonitor(Rc<RefCell<PerfState>>);

impl PerfMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark the start of a frame. Call at the top of the root view's `render`.
    pub fn begin_frame(&self) {
        self.begin_frame_at(Instant::now());
    }

    fn begin_frame_at(&self, now: Instant) {
        let mut state = self.0.borrow_mut();
        if let Some(previous) = state.previous_frame_started {
            let interval = now.duration_since(previous).as_secs_f32() * 1000.;
            push(&mut state.interval_ms, interval);
        }
        state.previous_frame_started = Some(now);
        state.frame_started = Some(now);
    }

    /// Mark the end of the frame started by `begin_frame`.
    fn end_frame_at(&self, now: Instant) {
        let mut state = self.0.borrow_mut();
        if let Some(started) = state.frame_started.take() {
            let build = now.duration_since(started).as_secs_f32() * 1000.;
            push(&mut state.build_ms, build);
            if let Some(everything) = &mut state.everything {
                everything.push(build);
            }
            state.frames += 1;
        }
    }

    pub fn snapshot(&self) -> PerfSnapshot {
        let state = self.0.borrow();
        if state.build_ms.is_empty() {
            return PerfSnapshot::default();
        }
        let mut sorted: Vec<f32> = state.build_ms.iter().copied().collect();
        sorted.sort_by(f32::total_cmp);
        let avg_interval = if state.interval_ms.is_empty() {
            0.
        } else {
            state.interval_ms.iter().sum::<f32>() / state.interval_ms.len() as f32
        };
        PerfSnapshot {
            frames: state.frames,
            last_ms: *state.build_ms.back().unwrap_or(&0.),
            avg_ms: sorted.iter().sum::<f32>() / sorted.len() as f32,
            p95_ms: sorted[((sorted.len() as f32 * 0.95) as usize).min(sorted.len() - 1)],
            max_ms: *sorted.last().unwrap_or(&0.),
            fps: if avg_interval > 0. {
                1000. / avg_interval
            } else {
                0.
            },
        }
    }

    pub fn reset(&self) {
        *self.0.borrow_mut() = PerfState::default();
    }

    /// Start keeping every frame's build time (from now), for
    /// [`PerfMonitor::report`].
    pub fn keep_everything(&self) {
        self.0.borrow_mut().everything = Some(Vec::new());
    }

    /// The distribution since [`PerfMonitor::keep_everything`].
    pub fn report(&self) -> PerfReport {
        let state = self.0.borrow();
        PerfReport::from_samples(state.everything.as_deref().unwrap_or(&[]))
    }

    /// The overlay element. Add it as the **last** child of the root so its
    /// paint is the end-of-frame marker. Keeps frames coming while shown.
    pub fn overlay(&self, cx: &App) -> impl IntoElement + use<> {
        let theme = Theme::get(cx);
        let snapshot = self.snapshot();
        let samples: Vec<f32> = self.0.borrow().build_ms.iter().copied().collect();
        let monitor = self.clone();
        let (ok, over) = (theme.success, theme.danger);
        let headline: SharedString =
            format!("{:.1} ms  ·  {:.0} fps", snapshot.last_ms, snapshot.fps).into();
        let detail: SharedString = format!(
            "avg {:.1}  p95 {:.1}  max {:.1}",
            snapshot.avg_ms, snapshot.p95_ms, snapshot.max_ms
        )
        .into();
        deferred(
            div()
                .absolute()
                .bottom(theme.statusbar_height + space::S2)
                .left(space::S2)
                .flex()
                .flex_col()
                .gap(space::S1)
                .w(px(196.))
                .p(space::S2)
                .rounded(radius::LG)
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.glass_panel)
                .shadow(theme.shadow_popover())
                .font_family(theme.font_mono.clone())
                .text_size(text::XS)
                .text_color(theme.text)
                .child(headline)
                .child(div().text_color(theme.text_muted).child(detail))
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds: Bounds<Pixels>, _, window, _| {
                            // Sparkline: one bar per frame, full height = 2x budget.
                            let bar = bounds.size.width / HISTORY as f32;
                            for (ix, sample) in samples.iter().enumerate() {
                                let ratio = (sample / (BUDGET_MS * 2.)).clamp(0.03, 1.);
                                let height = bounds.size.height * ratio;
                                let quad = Bounds::new(
                                    point(
                                        bounds.left() + bar * ix as f32,
                                        bounds.bottom() - height,
                                    ),
                                    size(bar.max(px(1.)), height),
                                );
                                let color = if *sample > BUDGET_MS { over } else { ok };
                                window.paint_quad(fill(quad, color.opacity(0.8)));
                            }
                            // End-of-frame marker, then ask for the next frame.
                            monitor.end_frame_at(Instant::now());
                            window.request_animation_frame();
                        },
                    )
                    .w_full()
                    .h(px(28.)),
                ),
        )
        .priority(3)
    }
}

fn push(samples: &mut VecDeque<f32>, value: f32) {
    if samples.len() == HISTORY {
        samples.pop_front();
    }
    samples.push_back(value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn frames_are_measured_and_aggregated() {
        let monitor = PerfMonitor::new();
        assert_eq!(monitor.snapshot(), PerfSnapshot::default());

        let t0 = Instant::now();
        // Ten frames, 10 ms apart, taking 1..=10 ms to build.
        for i in 0..10u64 {
            let start = t0 + Duration::from_millis(i * 10);
            monitor.begin_frame_at(start);
            monitor.end_frame_at(start + Duration::from_millis(i + 1));
        }
        let s = monitor.snapshot();
        assert_eq!(s.frames, 10);
        assert!((s.last_ms - 10.).abs() < 0.01);
        assert!((s.avg_ms - 5.5).abs() < 0.01);
        assert!((s.max_ms - 10.).abs() < 0.01);
        assert!((s.p95_ms - 10.).abs() < 0.01);
        let samples: Vec<f32> = (1..=100).map(|ms| ms as f32 / 5.).collect();
        let report = PerfReport::from_samples(&samples);
        assert_eq!(report.frames, 100);
        assert!((report.median_ms - 10.2).abs() < 0.01, "{report}");
        assert!((report.max_ms - 20.).abs() < 0.01);
        assert_eq!(report.over_budget, 59);
        assert_eq!(report.over_16ms, 17);
        assert_eq!(PerfReport::from_samples(&[]), PerfReport::default());
        assert!((s.fps - 100.).abs() < 0.5, "10 ms interval = 100 fps");

        // An end without a begin is ignored.
        monitor.end_frame_at(t0);
        assert_eq!(monitor.snapshot().frames, 10);

        monitor.reset();
        assert_eq!(monitor.snapshot().frames, 0);
    }

    #[test]
    fn history_is_bounded() {
        let monitor = PerfMonitor::new();
        let t0 = Instant::now();
        for i in 0..(HISTORY as u64 * 3) {
            let start = t0 + Duration::from_millis(i);
            monitor.begin_frame_at(start);
            monitor.end_frame_at(start);
        }
        assert_eq!(monitor.0.borrow().build_ms.len(), HISTORY);
        assert_eq!(monitor.0.borrow().interval_ms.len(), HISTORY);
        assert_eq!(monitor.snapshot().frames, HISTORY as u64 * 3);
    }
}
