//! Action feedback: a small, physical animation of the action's own glyph
//! (and, for the happy ones, a ring of sparks) when a toast confirms it or
//! a button completes. Decoration only: the action has already happened
//! when the flourish starts.
//!
//! ```text
//! // A toast for a mail action (the stack plays it as the toast lands):
//! toast::show(Toast::new(text).flourish(Flourish::for_action(&action)), cx);
//! // Anywhere else: keep a Pulse, trigger it, draw the icon with its progress.
//! FlourishIcon::new(Flourish::Copied, self.copied.progress(now)).size(px(14.))
//! ```

use super::effects::paint_burst;
use super::{Easing, envelope, lerp};
use crate::theme::Theme;
use crate::ui::components::{Icon, IconName};
use gpui::{
    App, Hsla, IntoElement, Pixels, RenderOnce, Transformation, Window, canvas, div, point,
    prelude::*, px, radians, size,
};
use rumomail_core::mutation::MailAction;
use std::f32::consts::PI;
use std::time::Duration;

/// Which flourish plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Flourish {
    /// The box catches the conversation: the glyph drops in and settles.
    Archive,
    /// A short shake, as if the lid closed.
    Trash,
    /// The plane flies in from the lower left and overshoots a touch.
    Send,
    /// The clock hands wind forward.
    Snooze,
    /// The star pops, turns and throws sparks.
    Star,
    /// Unstarred: the outline shrinks back.
    Unstar,
    /// The arrow rewinds.
    Undo,
    /// The check pops with sparks (code copied, link copied).
    Copied,
    /// Read / unread, labels, moves, mute, spam: a gentle pop.
    Done,
}

impl Flourish {
    /// How long the glyph animates.
    pub const DURATION: Duration = Duration::from_millis(640);

    /// The flourish for a mail action (toasts of `Mailbox::dispatch`).
    pub fn for_action(action: &MailAction) -> Flourish {
        match action {
            MailAction::Archive { .. } => Flourish::Archive,
            MailAction::Trash { .. } => Flourish::Trash,
            MailAction::Snooze { .. } => Flourish::Snooze,
            MailAction::SetStarred { starred: true, .. } => Flourish::Star,
            MailAction::SetStarred { starred: false, .. } => Flourish::Unstar,
            MailAction::Unarchive { .. }
            | MailAction::Untrash { .. }
            | MailAction::UnmarkSpam { .. }
            | MailAction::Unsnooze { .. } => Flourish::Undo,
            MailAction::MarkSpam { .. }
            | MailAction::SetRead { .. }
            | MailAction::SetImportant { .. }
            | MailAction::ModifyLabels { .. }
            | MailAction::Move { .. }
            | MailAction::ModifySharedLabels { .. }
            | MailAction::SetMuted { .. } => Flourish::Done,
        }
    }

    /// The glyph a toast for this action shows (A14: one icon per action).
    pub fn icon_for_action(action: &MailAction) -> IconName {
        match action {
            MailAction::Archive { .. } => IconName::Archive,
            MailAction::Unarchive { .. } => IconName::Inbox,
            MailAction::Trash { .. } => IconName::Trash,
            MailAction::Untrash { .. } => IconName::Undo,
            MailAction::MarkSpam { .. } => IconName::Spam,
            MailAction::UnmarkSpam { .. } => IconName::Inbox,
            MailAction::SetRead { read: true, .. } => IconName::MailOpen,
            MailAction::SetRead { read: false, .. } => IconName::Mail,
            MailAction::SetStarred { starred: true, .. } => IconName::StarFilled,
            MailAction::SetStarred { starred: false, .. } => IconName::Star,
            MailAction::SetImportant { .. } => IconName::Dot,
            MailAction::ModifyLabels { .. } => IconName::Tag,
            MailAction::Move { .. } => IconName::MoveTo,
            MailAction::ModifySharedLabels { .. } => IconName::SharedLabel,
            MailAction::Snooze { .. } => IconName::Clock,
            MailAction::Unsnooze { .. } => IconName::Inbox,
            MailAction::SetMuted { .. } => IconName::Bell,
        }
    }

    /// The glyph this flourish animates when the caller has no better one.
    pub fn icon(self) -> IconName {
        match self {
            Flourish::Archive => IconName::Archive,
            Flourish::Trash => IconName::Trash,
            Flourish::Send => IconName::Send,
            Flourish::Snooze => IconName::Clock,
            Flourish::Star => IconName::StarFilled,
            Flourish::Unstar => IconName::Star,
            Flourish::Undo => IconName::Undo,
            Flourish::Copied | Flourish::Done => IconName::Check,
        }
    }

    /// The glyph's colour.
    pub fn tint(self, theme: &Theme) -> Hsla {
        match self {
            Flourish::Star => theme.star,
            Flourish::Trash => theme.danger,
            Flourish::Copied | Flourish::Send => theme.success,
            Flourish::Archive | Flourish::Snooze | Flourish::Undo => theme.accent,
            Flourish::Unstar | Flourish::Done => theme.text_muted,
        }
    }

    /// Whether it throws sparks.
    pub fn bursts(self) -> bool {
        matches!(self, Flourish::Star | Flourish::Copied | Flourish::Send)
    }

    /// The glyph's pose at `t` (0..1) of the flourish; [`Pose::REST`] at
    /// `t = 1`, so the last frame is the plain icon.
    pub fn pose(self, t: f32) -> Pose {
        let t = t.clamp(0., 1.);
        let ease = Easing::EaseOutQuint.apply(t);
        // A damped wobble that is exactly 0 at t = 0 and t = 1.
        let wobble = |swings: f32, decay: f32| (t * swings * PI).sin() * (-decay * t).exp();
        let rest = Pose::REST;
        match self {
            Flourish::Archive => Pose {
                dy: lerp(-7., 0., ease) + wobble(3., 6.) * 1.5,
                scale: lerp(0.75, 1., ease),
                ..rest
            },
            Flourish::Trash => Pose {
                rotation: wobble(5., 5.) * 0.32,
                scale: 1. + envelope(t, 0.2) * 0.12,
                ..rest
            },
            Flourish::Send => Pose {
                dx: lerp(-9., 0., ease) + wobble(2., 5.) * 1.5,
                dy: lerp(9., 0., ease) - wobble(2., 5.) * 1.5,
                alpha: lerp(0.2, 1., Easing::EaseOut.apply((t * 3.).min(1.))),
                ..rest
            },
            Flourish::Snooze => Pose {
                rotation: lerp(-PI, 0., Easing::EaseOut.apply(t)),
                scale: 1. + envelope(t, 0.3) * 0.1,
                ..rest
            },
            Flourish::Star => Pose {
                scale: 1. + envelope(t, 0.28) * 0.45 - (1. - ease) * 0.35,
                rotation: lerp(-0.9, 0., ease),
                ..rest
            },
            Flourish::Unstar => Pose {
                scale: 1. - envelope(t, 0.35) * 0.22,
                ..rest
            },
            Flourish::Undo => Pose {
                rotation: lerp(2. * PI, 0., ease),
                ..rest
            },
            Flourish::Copied | Flourish::Done => {
                let strength = if self == Flourish::Copied { 0.35 } else { 0.18 };
                Pose {
                    scale: 1. + envelope(t, 0.3) * strength - (1. - ease) * 0.3,
                    ..rest
                }
            }
        }
    }
}

/// A glyph's pose: offset in points, uniform scale, rotation in radians
/// (clockwise), alpha.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub dx: f32,
    pub dy: f32,
    pub scale: f32,
    pub rotation: f32,
    pub alpha: f32,
}

impl Pose {
    pub const REST: Pose = Pose {
        dx: 0.,
        dy: 0.,
        scale: 1.,
        rotation: 0.,
        alpha: 1.,
    };

    pub fn transformation(self) -> Transformation {
        Transformation::default()
            .with_translation(point(px(self.dx), px(self.dy)))
            .with_scaling(size(self.scale, self.scale))
            .with_rotation(radians(self.rotation))
            .with_alpha(self.alpha)
    }

    #[cfg(test)]
    fn is_finite(self) -> bool {
        [self.dx, self.dy, self.scale, self.rotation, self.alpha]
            .iter()
            .all(|v| v.is_finite())
    }

    #[cfg(test)]
    fn near(self, other: Pose, epsilon: f32) -> bool {
        (self.dx - other.dx).abs() < epsilon
            && (self.dy - other.dy).abs() < epsilon
            && (self.scale - other.scale).abs() < epsilon
            && (self.rotation - other.rotation).abs() < epsilon
            && (self.alpha - other.alpha).abs() < epsilon
    }
}

/// An icon playing a flourish. `progress` is the flourish's [`super::Pulse`]
/// progress (`None` = at rest: the plain icon). The box keeps the icon's
/// size, so the row's alignment never moves while it plays.
#[derive(IntoElement)]
pub struct FlourishIcon {
    flourish: Flourish,
    progress: Option<f32>,
    icon: Option<IconName>,
    size: Pixels,
    color: Option<Hsla>,
}

impl FlourishIcon {
    pub fn new(flourish: Flourish, progress: Option<f32>) -> Self {
        Self {
            flourish,
            progress,
            icon: None,
            size: px(14.),
            color: None,
        }
    }
    /// Animate this glyph instead of the flourish's own.
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl RenderOnce for FlourishIcon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let color = self.color.unwrap_or_else(|| self.flourish.tint(theme));
        let icon = Icon::new(self.icon.unwrap_or_else(|| self.flourish.icon()))
            .size(self.size)
            .color(color);
        let icon = match self.progress {
            Some(t) => icon.transformation(self.flourish.pose(t).transformation()),
            None => icon,
        };
        let sparks = self
            .progress
            .filter(|_| self.flourish.bursts())
            .map(|t| (t, color, self.size));
        div()
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(self.size)
            .child(icon)
            .when_some(sparks, |el, (t, color, side)| {
                el.child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, _, window, _| {
                            // Sparks start a beat after the pop.
                            let spark_t = ((t - 0.12) / 0.8).clamp(0., 1.);
                            paint_burst(window, bounds.center(), side * 1.05, spark_t, 7, color);
                        },
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::{AccountId, ThreadId, ThreadKey, Timestamp};

    fn key() -> ThreadKey {
        ThreadKey {
            account_id: AccountId(1),
            thread_id: ThreadId::new("t1"),
        }
    }

    #[test]
    fn every_action_has_a_flourish_and_its_own_icon() {
        let threads = vec![key()];
        let actions = [
            MailAction::Archive {
                threads: threads.clone(),
            },
            MailAction::Trash {
                threads: threads.clone(),
            },
            MailAction::Snooze {
                threads: threads.clone(),
                wake_at: Timestamp::now(),
            },
            MailAction::SetStarred {
                threads: threads.clone(),
                starred: true,
            },
            MailAction::Unarchive {
                threads: threads.clone(),
            },
        ];
        let flourishes: Vec<Flourish> = actions.iter().map(Flourish::for_action).collect();
        assert_eq!(
            flourishes,
            [
                Flourish::Archive,
                Flourish::Trash,
                Flourish::Snooze,
                Flourish::Star,
                Flourish::Undo
            ]
        );
        let icons: std::collections::HashSet<IconName> =
            actions.iter().map(Flourish::icon_for_action).collect();
        assert_eq!(icons.len(), actions.len(), "one glyph per action");
    }

    #[test]
    fn every_pose_ends_at_rest_moves_in_between_and_stays_finite() {
        for flourish in [
            Flourish::Archive,
            Flourish::Trash,
            Flourish::Send,
            Flourish::Snooze,
            Flourish::Star,
            Flourish::Unstar,
            Flourish::Undo,
            Flourish::Copied,
            Flourish::Done,
        ] {
            let mut moved = false;
            for step in 0..=60 {
                let pose = flourish.pose(step as f32 / 60.);
                assert!(pose.is_finite(), "{flourish:?} at {step}");
                assert!(
                    pose.scale > 0.3 && pose.scale < 1.6,
                    "{flourish:?}: {pose:?}"
                );
                moved |= !pose.near(Pose::REST, 0.02);
            }
            assert!(moved, "{flourish:?} animates");
            assert!(
                flourish.pose(1.).near(Pose::REST, 1e-3),
                "{flourish:?} ends at rest: {:?}",
                flourish.pose(1.)
            );
        }
    }
}
