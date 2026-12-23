//! The paper envelope of the first run: the app icon, which opens and lets a
//! letter out, then travels along from page to page.
//!
//! GPUI turns no pictures in depth; the flap folds by its height (the cosine
//! of its angle), showing its outer side below the fold and its lining above.

use crate::brand::Envelope as Layer;
use crate::theme::{Theme, radius};
use crate::ui::components::motion::{Animated, SpringConfig, lerp};
use gpui::{
    AnyElement, App, BoxShadow, IntoElement, ObjectFit, Styled, StyledImage as _, Window, div, img,
    point, prelude::*, px,
};
use std::f32::consts::PI;
use std::time::Instant;

/// Heights of the layers for a width of 1.
pub const BODY: f32 = 760. / 1024.;
pub const FLAP: f32 = 600. / 1024.;
/// The shadow's picture is this much larger than the flap, all round.
const BLUR: f32 = 60. / 1024.;

/// Where the envelope is, in points of the page. `y` is the top of its body.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub y: f32,
    pub width: f32,
    /// 0 shut, 1 open.
    pub open: f32,
    /// How far the letter is out.
    pub letter: f32,
}

pub struct Envelope {
    y: Animated,
    width: Animated,
    open: Animated,
    letter: Animated,
    /// When it dropped in.
    placed: Option<Instant>,
}

impl Envelope {
    pub fn new() -> Self {
        let at = |config| Animated::new(0., config);
        Self {
            y: at(SpringConfig::GENTLE),
            width: at(SpringConfig::GENTLE),
            open: at(SpringConfig::GENTLE),
            letter: at(SpringConfig::BOUNCY),
            placed: None,
        }
    }

    /// Head for `pose`; the first time, drop in from a little above it.
    pub fn move_to(&mut self, pose: Pose, now: Instant) {
        if self.placed.is_none() {
            self.placed = Some(now);
            self.y.reset(pose.y - 90.);
            self.width.reset(pose.width * 0.86);
        }
        self.y.set_target(pose.y, now);
        self.width.set_target(pose.width, now);
        self.open.set_target(pose.open, now);
        self.letter.set_target(pose.letter, now);
    }

    /// Whether every layer is decoded. Until then none is drawn: the letter
    /// would hang in the air. GPUI redraws the view when they are.
    pub fn ready(window: &mut Window, cx: &mut App) -> bool {
        // Ask for all of them each time, so they decode side by side.
        let mut ready = true;
        for layer in Layer::ALL {
            ready &= layer.image().use_render_image(window, cx).is_some();
        }
        ready
    }

    pub fn placed(&self) -> Option<Instant> {
        self.placed
    }

    /// A small hop: something landed in it, or came out of it.
    pub fn nudge(&mut self, down: f32, now: Instant) {
        self.y.impulse(down, now);
    }

    pub fn advance(&mut self, now: Instant, reduce_motion: bool) -> bool {
        // Every one of them, also when an earlier one still moves.
        let mut moving = false;
        for value in [
            &mut self.y,
            &mut self.width,
            &mut self.open,
            &mut self.letter,
        ] {
            moving |= value.advance(now, reduce_motion);
        }
        moving
    }

    pub fn pose(&self) -> Pose {
        Pose {
            y: self.y.value(),
            width: self.width.value().max(0.),
            open: self.open.value().clamp(0., 1.),
            letter: self.letter.value(),
        }
    }

    /// Draw it centred on `center`, in the page's own coordinates.
    pub fn render(&self, center: f32, theme: &Theme) -> AnyElement {
        let Pose {
            y,
            width,
            open,
            letter,
        } = self.pose();
        // Too small to be anything but dirt.
        if width < 24. || self.placed.is_none() {
            return div().into_any_element();
        }
        let left = center - width / 2.;
        let body = width * BODY;
        let flap = width * FLAP;
        let layer = |layer: Layer, left: f32, top: f32, width: f32, height: f32| {
            img(layer.image())
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(width))
                .h(px(height))
                .object_fit(ObjectFit::Fill)
        };
        // 1 shut flat on the front, 0 on edge, -1 open flat above it.
        let fold = (open * PI).cos();
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .when(fold < 0., |el| {
                let height = flap * -fold;
                // Half a point into the body, so no gap shows at the fold.
                el.child(layer(Layer::Lining, left, y - height + 0.5, width, height))
            })
            .child(
                // The shadow of the whole envelope on the page.
                div()
                    .absolute()
                    .left(px(left + width * 0.06))
                    .top(px(y + body * 0.3))
                    .w(px(width * 0.88))
                    .h(px(body * 0.66))
                    .rounded(px(width * 0.08))
                    .shadow(vec![BoxShadow {
                        color: theme.scrim.opacity(if theme.dark { 0.9 } else { 0.7 }),
                        offset: point(px(0.), px(width * 0.06)),
                        blur_radius: px(width * 0.13),
                        spread_radius: px(0.),
                        inset: false,
                    }]),
            )
            .child(layer(Layer::Back, left, y, width, body))
            .child(self.render_letter(center, y, width, letter, theme))
            .child(layer(Layer::Pocket, left, y, width, body))
            .when(fold > 0., |el| {
                let blur = width * BLUR;
                el.child(
                    layer(
                        Layer::Shadow,
                        left - blur,
                        y - blur * 0.75,
                        width + blur * 2.,
                        flap * fold + blur * 2.,
                    )
                    .opacity(fold),
                )
                .child(layer(Layer::Flap, left, y, width, flap * fold))
            })
            .into_any_element()
    }

    /// The letter: a small inbox. Its lower part stays behind the pocket.
    fn render_letter(
        &self,
        center: f32,
        y: f32,
        width: f32,
        out: f32,
        theme: &Theme,
    ) -> AnyElement {
        let paper = width * 0.84;
        let top = y + lerp(width * 0.09, -width * 0.42, out);
        // As long as it takes to end behind the pocket.
        let height = y + width * BODY * 0.96 - top;
        let row = width * 0.124;
        let ink = theme.mail_page_text;
        div()
            .absolute()
            .left(px(center - paper / 2.))
            .top(px(top))
            .w(px(paper))
            .h(px(height))
            .rounded_t(px((width * 0.03).min(f32::from(radius::LG))))
            .bg(theme.mail_page)
            .border_1()
            .border_color(ink.opacity(0.16))
            .overflow_hidden()
            .children((0..4).map(|ix| {
                let ix_f = ix as f32;
                // The rows come in one after another as the letter rises.
                let shown = ((out - 0.35 - ix_f * 0.13) / 0.25).clamp(0., 1.);
                let bar = |left: f32, top: f32, wide: f32, strength: f32| {
                    div()
                        .absolute()
                        .left(px(paper * left))
                        .top(px(row * top))
                        .w(px(paper * wide))
                        .h(px((row * 0.15).max(1.)))
                        .rounded(radius::FULL)
                        .bg(ink.opacity(strength))
                };
                let unread = ix < 2;
                div()
                    .absolute()
                    .left(px(lerp(paper * 0.08, 0., shown)))
                    .top(px(row * 0.35 + row * 1.02 * ix_f))
                    .w(px(paper))
                    .h(px(row))
                    .opacity(shown)
                    .when(unread, |el| {
                        el.child(
                            div()
                                .absolute()
                                .left(px(paper * 0.045))
                                .top(px(row * 0.38))
                                .size(px(row * 0.2))
                                .rounded(radius::FULL)
                                .bg(theme.accent),
                        )
                    })
                    .child(
                        div()
                            .absolute()
                            .left(px(paper * 0.1))
                            .top(px(row * 0.14))
                            .size(px(row * 0.66))
                            .rounded(radius::FULL)
                            .bg(theme.account_colors[ix % theme.account_colors.len()]),
                    )
                    .child(bar(
                        0.22,
                        0.22,
                        [0.3, 0.22, 0.34, 0.26][ix],
                        if unread { 0.95 } else { 0.55 },
                    ))
                    .child(bar(0.22, 0.56, [0.62, 0.5, 0.56, 0.44][ix], 0.35))
                    .child(bar(0.86, 0.22, 0.07, 0.35))
            }))
            .into_any_element()
    }
}

/// How much height the open flap or the letter takes above the body, for a
/// width of 1.
pub fn above(open: bool) -> f32 {
    if open { FLAP } else { 0. }
}

/// The largest width up to `most` that fits `space`, and nothing rather than
/// a tiny one.
pub fn fitting(most: f32, open: bool, space: f32) -> f32 {
    let width = (space / (BODY + above(open))).min(most);
    if width < 52. { 0. } else { width }
}
