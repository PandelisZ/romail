//! Toasts: short, self-dismissing messages with an optional action.
//!
//! ```text
//! toast::show(Toast::new("Archived").action("Undo", "z", Box::new(Undo)), cx);
//! toast::show(Toast::error("Could not send: offline"), cx);
//! ```
//!
//! The shell creates the one [`ToastStack`] and installs it as a global, so
//! `toast::show` works from any view or `App` callback. It does nothing when
//! no stack is installed (unit tests of a single view).
//!
//! **Where they appear.** Two homes, by [`Toast::placement`]:
//! * **The status bar's line** ([`ToastPlacement::Bar`]): every
//!   confirmation and notice ("Archived · Undo z", "Copied", "Will be sent
//!   …", warnings). One quiet line on the left of the shell's status bar
//!   ([`bar_line`]): the icon, the message (cut short with an ellipsis), its
//!   action, no close button. One at a time: a newer one replaces it in
//!   place. It clears when its time is up or as soon as the user's next
//!   keystroke runs an action (that action's own confirmation, if any,
//!   takes its place). Nothing covers the mail.
//! * **Floating** ([`ToastPlacement::Floating`]): errors, the failures that
//!   must not be missed ("A change could not be saved", "Sign-in failed").
//!   They stack (at most [`ToastStack::MAX_VISIBLE`]) at the bottom left of
//!   the content, each with a close button, and stay twice as long. The line
//!   floats there too while nothing can show it: a dialog's scrim covers the
//!   bar, or a single view is tested without a shell ([`ToastStack::set_bar_present`]).
//!
//! **Motion.** None but a short opacity fade ([`theme::motion::FAST`]) as a
//! message comes and goes; a newer line replaces the old one at full
//! strength. No slide, spring, sweep or flourish. Under Reduce Motion
//! messages simply appear and disappear. [`ToastStack::messages`] and
//! [`ToastStack::len`] count only the messages that are not fading out.
//!
//! **Accessibility.** Each message is a live region (`Role::Status`): it is
//! spoken when it appears; errors interrupt.
//!
//! [`theme::motion::FAST`]: crate::theme::motion::FAST

use super::motion::{self, Easing, Flourish, Tween};
use super::{Icon, IconName, KeyHint};
use crate::theme::{self, Theme, radius, space, text};
use gpui::{
    Action, AnyElement, App, Context, Entity, FontWeight, Global, Hsla, IntoElement, Render,
    SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use rumomail_core::mutation::MailAction;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToastTone {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

/// Where a toast is shown (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastPlacement {
    /// The one line on the left of the status bar.
    Bar,
    /// Floating at the bottom left of the content, until dismissed or
    /// expired.
    Floating,
}

pub struct Toast {
    pub message: SharedString,
    pub tone: ToastTone,
    /// Button label, shortcut in display form, action to dispatch.
    pub action: Option<(SharedString, SharedString, Box<dyn Action>)>,
    pub duration: Duration,
    /// The glyph instead of the tone's (A14: one icon per action).
    pub icon: Option<IconName>,
    /// The action this confirms (sent, copied, archived, …): it tints the
    /// icon. Nothing plays.
    pub flourish: Option<Flourish>,
}

impl Toast {
    pub const DEFAULT_DURATION: Duration = Duration::from_secs(5);

    pub fn new(message: impl Into<SharedString>) -> Self {
        Self {
            message: message.into(),
            tone: ToastTone::Info,
            action: None,
            duration: Self::DEFAULT_DURATION,
            icon: None,
            flourish: None,
        }
    }
    /// The toast confirming a mail action: its own icon and tint (A14).
    /// `message` comes from `MailAction::toast_text`.
    pub fn for_action(action: &MailAction, message: impl Into<SharedString>) -> Self {
        Self::new(message)
            .icon(Flourish::icon_for_action(action))
            .flourish(Flourish::for_action(action))
    }
    /// Something went to the clipboard (a code, a link, an address).
    pub fn copied(message: impl Into<SharedString>) -> Self {
        Self::new(message)
            .icon(Flourish::Copied.icon())
            .flourish(Flourish::Copied)
    }
    /// Show this glyph instead of the tone's.
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
    /// The action this confirms (sent, copied, …), for the icon's tint.
    pub fn flourish(mut self, flourish: Flourish) -> Self {
        self.flourish = Some(flourish);
        self
    }
    pub fn success(message: impl Into<SharedString>) -> Self {
        Self::new(message).tone(ToastTone::Success)
    }
    pub fn warning(message: impl Into<SharedString>) -> Self {
        Self::new(message).tone(ToastTone::Warning)
    }
    /// Errors float (they must not be missed) and stay twice as long.
    pub fn error(message: impl Into<SharedString>) -> Self {
        let mut toast = Self::new(message).tone(ToastTone::Error);
        toast.duration = Self::DEFAULT_DURATION * 2;
        toast
    }
    pub fn tone(mut self, tone: ToastTone) -> Self {
        self.tone = tone;
        self
    }
    /// An inline button. `key` is its shortcut in display form (may be empty).
    pub fn action(
        mut self,
        label: impl Into<SharedString>,
        key: impl Into<SharedString>,
        action: Box<dyn Action>,
    ) -> Self {
        self.action = Some((label.into(), key.into(), action));
        self
    }
    pub fn duration(mut self, duration: Duration) -> Self {
        self.duration = duration;
        self
    }
    /// Errors float; everything else is the status bar's line.
    pub fn placement(&self) -> ToastPlacement {
        match self.tone {
            ToastTone::Error => ToastPlacement::Floating,
            ToastTone::Info | ToastTone::Success | ToastTone::Warning => ToastPlacement::Bar,
        }
    }

    /// The glyph and its colour.
    fn glyph(&self, theme: &Theme) -> (IconName, Hsla) {
        let (tone_icon, tone_tint) = match self.tone {
            ToastTone::Info => (IconName::Info, theme.text_muted),
            ToastTone::Success => (IconName::Check, theme.success),
            ToastTone::Warning => (IconName::Warning, theme.warning),
            ToastTone::Error => (IconName::Warning, theme.danger),
        };
        let tint = match (self.flourish, self.tone) {
            (Some(flourish), ToastTone::Info) => flourish.tint(theme),
            _ => tone_tint,
        };
        (self.icon.unwrap_or(tone_icon), tint)
    }
}

struct Entry {
    id: u64,
    toast: Toast,
    /// 0 → 1 as it appears, back to 0 as it leaves.
    opacity: Tween,
    /// Expiry while shown; removal once faded out.
    _timer: Task<()>,
}

impl Entry {
    fn leaving(&self) -> bool {
        self.opacity.to == 0.
    }
}

/// The status bar's line and the floating errors.
pub struct ToastStack {
    /// The current confirmation, or the last one while it fades out.
    line: Option<Entry>,
    /// Errors, oldest first.
    floating: Vec<Entry>,
    next_id: u64,
    /// Whether a status bar can show the line this frame (set by the
    /// shell); without one the line floats.
    bar_present: bool,
    /// The line that was up when the keystroke being dispatched arrived.
    armed: Option<u64>,
    _keys: Vec<Subscription>,
}

struct GlobalToasts(Entity<ToastStack>);
impl Global for GlobalToasts {}

/// How long a message takes to fade in or out: zero under Reduce Motion.
fn fade_duration(cx: &App) -> Duration {
    if motion::prefs(cx).reduce_motion {
        Duration::ZERO
    } else {
        motion::scaled(theme::motion::FAST)
    }
}

impl ToastStack {
    /// Errors floating at once; older ones leave.
    pub const MAX_VISIBLE: usize = 3;

    pub fn new() -> Self {
        Self {
            line: None,
            floating: Vec::new(),
            next_id: 1,
            bar_present: false,
            armed: None,
            _keys: Vec::new(),
        }
    }

    /// Create the stack and make it the target of [`show`]. The line clears
    /// when a later keystroke runs an action.
    pub fn install(cx: &mut App) -> Entity<ToastStack> {
        let stack = cx.new(|_| ToastStack::new());
        cx.set_global(GlobalToasts(stack.clone()));
        let weak = stack.downgrade();
        let intercept = cx.intercept_keystrokes({
            let weak = weak.clone();
            move |_, _, cx| {
                weak.update(cx, |stack, _| stack.armed = stack.live_line())
                    .ok();
            }
        });
        // After the keystroke: if it ran an action and the line it found is
        // still up (the action did not replace it), the line has had its
        // moment. Confirmations that arrive later (an archive's) are newer.
        let observe = cx.observe_keystrokes(move |event, _, cx| {
            weak.update(cx, |stack, cx| {
                let armed = stack.armed.take();
                if event.action.is_some()
                    && let Some(id) = armed
                    && stack.live_line() == Some(id)
                {
                    stack.dismiss(id, cx);
                }
            })
            .ok();
        });
        stack.update(cx, |stack, _| stack._keys = vec![intercept, observe]);
        stack
    }

    pub fn push(&mut self, toast: Toast, cx: &mut Context<Self>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let now = motion::now(cx);
        let fade = fade_duration(cx);
        let duration = toast.duration;
        let expire = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            this.update(cx, |this, cx| this.dismiss(id, cx)).ok();
        });
        match toast.placement() {
            ToastPlacement::Bar => {
                // In place: from wherever the line is (full strength when
                // one is up, so the text simply changes).
                let from = self
                    .line
                    .as_ref()
                    .map_or(0., |line| line.opacity.value_at(now));
                self.line = Some(Entry {
                    id,
                    toast,
                    opacity: Tween::new(from, 1., now, fade, Easing::EaseOut),
                    _timer: expire,
                });
            }
            ToastPlacement::Floating => {
                self.floating.push(Entry {
                    id,
                    toast,
                    opacity: Tween::new(0., 1., now, fade, Easing::EaseOut),
                    _timer: expire,
                });
                // The oldest beyond the limit leave; they no longer count.
                let staying: Vec<u64> = self
                    .floating
                    .iter()
                    .filter(|entry| !entry.leaving())
                    .map(|entry| entry.id)
                    .collect();
                if staying.len() > Self::MAX_VISIBLE {
                    let excess = staying.len() - Self::MAX_VISIBLE;
                    for old in &staying[..excess] {
                        self.leave(*old, cx);
                    }
                }
            }
        }
        cx.notify();
        id
    }

    /// The id of the line, unless it is fading out.
    fn live_line(&self) -> Option<u64> {
        self.line
            .as_ref()
            .filter(|line| !line.leaving())
            .map(|line| line.id)
    }

    fn entry_mut(&mut self, id: u64) -> Option<&mut Entry> {
        self.line
            .iter_mut()
            .chain(self.floating.iter_mut())
            .find(|entry| entry.id == id)
    }

    /// Start `id` fading out; it is removed once faded. Whether it was up.
    fn leave(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        let now = motion::now(cx);
        let fade = fade_duration(cx);
        let Some(entry) = self.entry_mut(id) else {
            return false;
        };
        if entry.leaving() {
            return false;
        }
        if fade.is_zero() {
            self.remove(id);
            return true;
        }
        entry.opacity = Tween::new(entry.opacity.value_at(now), 0., now, fade, Easing::EaseOut);
        entry._timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(fade).await;
            this.update(cx, |this, cx| {
                this.remove(id);
                cx.notify();
            })
            .ok();
        });
        true
    }

    fn remove(&mut self, id: u64) {
        if self.line.as_ref().is_some_and(|line| line.id == id) {
            self.line = None;
        }
        self.floating.retain(|entry| entry.id != id);
    }

    pub fn dismiss(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.leave(id, cx) {
            cx.notify();
        }
    }

    pub fn dismiss_all(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<u64> = self.current().map(|entry| entry.id).collect();
        let mut changed = false;
        for id in ids {
            changed |= self.leave(id, cx);
        }
        if changed {
            cx.notify();
        }
    }

    /// Messages that are up and not on their way out.
    fn current(&self) -> impl Iterator<Item = &Entry> {
        self.line
            .iter()
            .chain(self.floating.iter())
            .filter(|entry| !entry.leaving())
    }

    pub fn len(&self) -> usize {
        self.current().count()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Messages that are up (not those fading out), oldest first: the line
    /// and the floating errors.
    pub fn messages(&self) -> Vec<SharedString> {
        let mut current: Vec<&Entry> = self.current().collect();
        current.sort_by_key(|entry| entry.id);
        current
            .into_iter()
            .map(|entry| entry.toast.message.clone())
            .collect()
    }
    /// The status bar's line, unless it is fading out.
    pub fn line_message(&self) -> Option<SharedString> {
        self.line
            .as_ref()
            .filter(|line| !line.leaving())
            .map(|line| line.toast.message.clone())
    }
    /// The floating messages that are up, oldest first (errors, and the
    /// line while no bar can show it).
    pub fn floating_messages(&self) -> Vec<SharedString> {
        let line = self.line.iter().filter(|_| !self.bar_present);
        let mut floating: Vec<&Entry> = line
            .chain(self.floating.iter())
            .filter(|entry| !entry.leaving())
            .collect();
        floating.sort_by_key(|entry| entry.id);
        floating
            .into_iter()
            .map(|entry| entry.toast.message.clone())
            .collect()
    }

    /// Whether a status bar shows the line ([`bar_line`]). The shell sets
    /// this every frame: off while a dialog's scrim covers the bar.
    pub fn set_bar_present(&mut self, present: bool) {
        self.bar_present = present;
    }
    pub fn bar_present(&self) -> bool {
        self.bar_present
    }

    /// Whether a fade is under way at `now`.
    fn fading(&self, now: Instant) -> bool {
        self.line
            .iter()
            .chain(self.floating.iter())
            .any(|entry| !entry.opacity.is_done(now))
    }
}

impl Default for ToastStack {
    fn default() -> Self {
        Self::new()
    }
}

/// Show a toast on the installed stack. Returns its id, or `None` when no
/// stack is installed.
pub fn show(toast: Toast, cx: &mut App) -> Option<u64> {
    let stack = cx.try_global::<GlobalToasts>()?.0.clone();
    Some(stack.update(cx, |stack, cx| stack.push(toast, cx)))
}

/// The installed stack, if any.
pub fn stack(cx: &App) -> Option<Entity<ToastStack>> {
    cx.try_global::<GlobalToasts>().map(|g| g.0.clone())
}

/// A toast's action as a link: its label in the accent colour and its key.
fn action_link(
    stack: &Entity<ToastStack>,
    id: u64,
    (label, key, action): &(SharedString, SharedString, Box<dyn Action>),
    theme: &Theme,
) -> impl IntoElement {
    let action = action.boxed_clone();
    let stack = stack.downgrade();
    let hover = theme.surface_hover;
    div()
        .id(("toast-action", id as usize))
        .debug_selector(|| "toast-action".to_owned())
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .when(!key.is_empty(), |el| el.aria_keyshortcuts(key.clone()))
        .flex()
        .flex_none()
        .items_center()
        .gap(space::S1)
        .px(space::S1)
        .rounded(radius::SM)
        .cursor_pointer()
        .text_color(theme.accent_text)
        .font_weight(FontWeight::MEDIUM)
        .hover(move |style| style.bg(hover))
        .on_click(move |_, window, cx| {
            window.dispatch_action(action.boxed_clone(), cx);
            stack.update(cx, |stack, cx| stack.dismiss(id, cx)).ok();
        })
        .child(label.clone())
        .when(!key.is_empty(), |el| el.child(KeyHint::new(key.clone())))
}

/// The status bar's line (icon, message, action), for the left of the
/// shell's status bar; `None` while there is none. Asks for frames while it
/// fades. The message is cut short with an ellipsis; give it a parent that
/// can shrink.
pub fn bar_line(stack: &Entity<ToastStack>, window: &Window, cx: &App) -> Option<AnyElement> {
    let this = stack.read(cx);
    let entry = this.line.as_ref()?;
    let now = motion::now(cx);
    if !entry.opacity.is_done(now) {
        window.request_animation_frame();
    }
    let theme = Theme::get(cx);
    let (icon, tint) = entry.toast.glyph(theme);
    let id = entry.id;
    let message = entry.toast.message.clone();
    Some(
        // A live region: spoken when it appears and when it changes.
        crate::ui::a11y::live(
            div()
                .id(("toast", id as usize))
                .role(gpui::Role::Status)
                .aria_label(message.clone()),
            false,
        )
        .debug_selector(|| "toast-line".to_owned())
        .flex()
        .min_w_0()
        .items_center()
        .gap(space::S1_5)
        .opacity(entry.opacity.value_at(now).clamp(0., 1.))
        .text_size(text::SM)
        .text_color(theme.text)
        .child(
            div()
                .flex_none()
                .child(Icon::new(icon).size(px(12.)).color(tint)),
        )
        .child(div().min_w_0().truncate().child(message))
        .when_some(entry.toast.action.as_ref(), |el, action| {
            el.child(action_link(stack, id, action, theme))
        })
        .into_any_element(),
    )
}

impl Render for ToastStack {
    /// The floating toasts: errors, and the line while no bar shows it.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = motion::now(cx);
        if self.fading(now) {
            window.request_animation_frame();
        }
        let theme = Theme::get(cx).clone();
        let stack = cx.entity();
        let line = self.line.iter().filter(|_| !self.bar_present);
        let mut entries: Vec<&Entry> = line.chain(self.floating.iter()).collect();
        entries.sort_by_key(|entry| entry.id);
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap(space::S2)
            .children(entries.into_iter().map(|entry| {
                let id = entry.id;
                let (icon, tint) = entry.toast.glyph(&theme);
                let hover = theme.surface_hover;
                let error = entry.toast.tone == ToastTone::Error;
                // A live region: spoken when it appears. Failures interrupt.
                crate::ui::a11y::live(
                    div()
                        .id(("toast", id as usize))
                        .role(gpui::Role::Status)
                        .aria_label(entry.toast.message.clone()),
                    error,
                )
                .opacity(entry.opacity.value_at(now).clamp(0., 1.))
                .flex()
                .items_center()
                .gap(space::S2)
                .min_h(px(32.))
                .max_w(px(520.))
                .pl(space::S3)
                .pr(space::S1_5)
                .py(space::S1)
                .rounded(radius::LG)
                .border_1()
                .border_color(if error {
                    theme.danger.opacity(0.45)
                } else {
                    theme.border_strong
                })
                .bg(theme.glass_panel)
                .shadow(theme.shadow_panel())
                .font_family(theme.font_ui.clone())
                .text_size(text::SM)
                .text_color(theme.text)
                .occlude()
                .child(
                    div()
                        .flex_none()
                        .child(Icon::new(icon).size(px(13.)).color(tint)),
                )
                .child(div().flex_1().min_w_0().child(entry.toast.message.clone()))
                .when_some(entry.toast.action.as_ref(), |el, action| {
                    el.child(action_link(&stack, id, action, &theme))
                })
                .child(
                    div()
                        .id(("toast-close", id as usize))
                        .role(gpui::Role::Button)
                        .aria_label("Dismiss")
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .size(px(20.))
                        .rounded(radius::FULL)
                        .cursor_pointer()
                        .text_color(theme.text_faint)
                        .hover(move |style| style.bg(hover))
                        .on_click(cx.listener(move |this, _, _, cx| this.dismiss(id, cx)))
                        .child(Icon::new(IconName::Close).size(px(11.))),
                )
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use rumomail_core::{AccountId, ThreadId, ThreadKey};

    fn archive() -> MailAction {
        MailAction::Archive {
            threads: vec![ThreadKey {
                account_id: AccountId(1),
                thread_id: ThreadId::new("t1"),
            }],
        }
    }

    fn settle(cx: &mut gpui::VisualTestContext) {
        for _ in 0..20 {
            cx.executor().advance_clock(Duration::from_millis(16));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            });
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn confirmations_fade_in_and_out_and_errors_float(cx: &mut TestAppContext) {
        cx.update(|cx| Theme::install(Theme::dark(), cx));
        let stack = cx.update(ToastStack::install);
        let (_root, cx) = cx.add_window_view(|_, _| Host(stack.clone()));
        let action = archive();
        let id = cx.update(|_, cx| {
            show(
                Toast::for_action(&action, "Archived").action(
                    "Undo",
                    "z",
                    Box::new(crate::keymap::Undo),
                ),
                cx,
            )
        });
        cx.run_until_parked();
        let id = id.expect("installed");
        stack.read_with(cx, |stack, _| {
            assert_eq!(stack.messages(), ["Archived"]);
            assert_eq!(stack.line_message().as_deref(), Some("Archived"));
            let line = stack.line.as_ref().unwrap();
            assert_eq!(line.toast.icon, Some(IconName::Archive));
            assert_eq!(line.toast.placement(), ToastPlacement::Bar);
            // A short fade, nothing else.
            assert_eq!(line.opacity.duration, theme::motion::FAST);
        });
        // It fades in: frames are requested until it is at full strength.
        assert!(cx.update(|window, cx| window.simulate_next_frame(cx)) > 0);
        settle(cx);
        let now = cx.update(|_, cx| motion::now(cx));
        stack.read_with(cx, |stack, _| {
            assert_eq!(stack.line.as_ref().unwrap().opacity.value_at(now), 1.);
        });

        // Dismissed: no longer counted, but still drawn while it fades.
        stack.update(cx, |stack, cx| stack.dismiss(id, cx));
        stack.read_with(cx, |stack, _| {
            assert!(stack.is_empty() && stack.messages().is_empty());
            assert!(stack.line.is_some(), "still on screen, fading");
        });
        settle(cx);
        stack.read_with(cx, |stack, _| assert!(stack.line.is_none()));
        assert_eq!(
            cx.update(|window, cx| window.simulate_next_frame(cx)),
            0,
            "idle once gone"
        );

        // Errors float; only they have a close button.
        cx.update(|_, cx| show(Toast::error("Could not send"), cx));
        cx.run_until_parked();
        stack.read_with(cx, |stack, _| {
            assert!(stack.line.is_none());
            assert_eq!(stack.floating_messages(), ["Could not send"]);
        });
    }

    #[gpui::test]
    fn a_newer_line_replaces_the_old_one_in_place(cx: &mut TestAppContext) {
        cx.update(|cx| Theme::install(Theme::dark(), cx));
        let stack = cx.update(ToastStack::install);
        let (_root, cx) = cx.add_window_view(|_, _| Host(stack.clone()));
        cx.update(|_, cx| show(Toast::new("Archived"), cx));
        settle(cx);
        cx.update(|_, cx| show(Toast::new("Moved to Trash"), cx));
        cx.run_until_parked();
        let now = cx.update(|_, cx| motion::now(cx));
        stack.read_with(cx, |stack, _| {
            assert_eq!(stack.messages(), ["Moved to Trash"]);
            // At full strength at once: the text changes, nothing moves.
            assert_eq!(stack.line.as_ref().unwrap().opacity.value_at(now), 1.);
        });
    }

    #[gpui::test]
    fn reduce_motion_shows_and_clears_at_once(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut theme = Theme::dark();
            theme.reduce_motion = true;
            Theme::install(theme, cx);
        });
        let stack = cx.update(ToastStack::install);
        let (_root, cx) = cx.add_window_view(|_, _| Host(stack.clone()));
        let id = cx.update(|_, cx| show(Toast::new("Archived"), cx)).unwrap();
        let now = cx.update(|_, cx| motion::now(cx));
        stack.read_with(cx, |stack, _| {
            assert_eq!(stack.line.as_ref().unwrap().opacity.value_at(now), 1.);
        });
        assert_eq!(cx.update(|window, cx| window.simulate_next_frame(cx)), 0);
        stack.update(cx, |stack, cx| stack.dismiss(id, cx));
        stack.read_with(cx, |stack, _| assert!(stack.line.is_none()));
    }

    #[gpui::test]
    fn the_oldest_error_leaves_when_too_many_float(cx: &mut TestAppContext) {
        cx.update(|cx| Theme::install(Theme::dark(), cx));
        let stack = cx.update(ToastStack::install);
        let (_root, cx) = cx.add_window_view(|_, _| Host(stack.clone()));
        for n in 0..5 {
            cx.update(|_, cx| show(Toast::error(format!("error {n}")), cx));
            cx.run_until_parked();
        }
        stack.read_with(cx, |stack, _| {
            assert_eq!(stack.messages(), ["error 2", "error 3", "error 4"]);
        });
    }

    struct Host(Entity<ToastStack>);
    impl Render for Host {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.0.clone())
        }
    }
}
