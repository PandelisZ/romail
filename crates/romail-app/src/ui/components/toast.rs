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
//! **Motion (A7, A14).** A toast springs up into place and a band of light
//! crosses it as it lands; its icon plays the action's [`Flourish`]
//! (`Toast::flourish`, `Toast::for_action`). Dismissed toasts spring back
//! down and fade before they are removed; [`ToastStack::messages`] and
//! [`ToastStack::len`] count only the toasts that are not leaving. Under
//! Reduce Motion toasts simply appear and disappear.

use super::motion::{
    self, Flourish, FlourishIcon, GlassOverlay, Presence, Pulse, SpringConfig, Sweep,
    effects::Effect,
};
use super::{Icon, IconName, KeyHint};
use crate::theme::{Theme, radius, space, text};
use gpui::{
    Action, App, Context, Entity, FontWeight, Global, IntoElement, Render, SharedString, Task,
    Window, div, prelude::*, px,
};
use romail_core::mutation::MailAction;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToastTone {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

pub struct Toast {
    pub message: SharedString,
    pub tone: ToastTone,
    /// Button label, shortcut in display form, action to dispatch.
    pub action: Option<(SharedString, SharedString, Box<dyn Action>)>,
    pub duration: Duration,
    /// The glyph instead of the tone's (A14: one icon per action).
    pub icon: Option<IconName>,
    /// Played on the icon as the toast lands.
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
    /// The toast confirming a mail action: its own icon and flourish
    /// (A14). `message` comes from `MailAction::toast_text`.
    pub fn for_action(action: &MailAction, message: impl Into<SharedString>) -> Self {
        Self::new(message)
            .icon(Flourish::icon_for_action(action))
            .flourish(Flourish::for_action(action))
    }
    /// Something went to the clipboard (a code, a link, an address): the
    /// check pops with sparks.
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
    /// Play `flourish` on the icon as the toast lands (sent, copied, …).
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
    /// Errors stay twice as long.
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
}

struct Entry {
    id: u64,
    toast: Toast,
    /// Springs in on arrival, out on dismissal.
    presence: Presence,
    /// The light crossing it as it lands.
    sweep: Sweep,
    /// The icon's flourish.
    flourish: Pulse,
    /// Started on the first frame it was drawn.
    started: bool,
    _expire: Task<()>,
}

impl Entry {
    fn leaving(&self) -> bool {
        !self.presence.is_shown() && self.started
    }
}

/// The stack of visible toasts (newest at the bottom). At most
/// [`ToastStack::MAX_VISIBLE`] are kept; older ones are dropped.
pub struct ToastStack {
    entries: Vec<Entry>,
    next_id: u64,
}

struct GlobalToasts(Entity<ToastStack>);
impl Global for GlobalToasts {}

impl ToastStack {
    pub const MAX_VISIBLE: usize = 3;

    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            next_id: 1,
        }
    }

    /// Create the stack and make it the target of [`show`].
    pub fn install(cx: &mut App) -> Entity<ToastStack> {
        let stack = cx.new(|_| ToastStack::new());
        cx.set_global(GlobalToasts(stack.clone()));
        stack
    }

    pub fn push(&mut self, toast: Toast, cx: &mut Context<Self>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let duration = toast.duration;
        let expire = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            this.update(cx, |this, cx| this.dismiss(id, cx)).ok();
        });
        self.entries.push(Entry {
            id,
            toast,
            presence: Presence::hidden(SpringConfig::LIQUID),
            sweep: Sweep::new(Effect::SWEEP),
            flourish: Pulse::new(Flourish::DURATION),
            started: false,
            _expire: expire,
        });
        // The oldest beyond the limit leave (animated); they no longer count.
        let staying: Vec<u64> = self.current().map(|entry| entry.id).collect();
        if staying.len() > Self::MAX_VISIBLE {
            let excess = staying.len() - Self::MAX_VISIBLE;
            for old in &staying[..excess] {
                self.leave(*old, cx);
            }
        }
        cx.notify();
        id
    }

    /// Toasts that are shown and not on their way out.
    fn current(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|entry| !entry.leaving())
    }

    fn leave(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        let now = motion::now(cx);
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        if !entry.started {
            // Never drawn: nothing to animate.
            self.entries.retain(|entry| entry.id != id);
            return true;
        }
        if entry.leaving() {
            return false;
        }
        entry.presence.hide(now);
        true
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

    pub fn len(&self) -> usize {
        self.current().count()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Messages of the visible toasts (not those leaving), oldest first.
    pub fn messages(&self) -> Vec<SharedString> {
        self.current().map(|e| e.toast.message.clone()).collect()
    }

    /// Advance every toast's motion to `now`; drop the ones that finished
    /// leaving. Returns whether another frame is needed.
    fn animate(&mut self, cx: &App) -> bool {
        let now = motion::now(cx);
        let prefs = motion::prefs(cx);
        let mut animating = false;
        for entry in &mut self.entries {
            if !entry.started {
                entry.started = true;
                entry.presence.show(now);
                entry
                    .sweep
                    .play_after(now, Duration::from_millis(90), prefs);
                if entry.toast.flourish.is_some() {
                    entry.flourish.trigger_after(
                        now,
                        Duration::from_millis(60),
                        prefs.reduce_motion,
                    );
                }
            }
            animating |= entry.presence.advance(now, prefs.reduce_motion);
            animating |= entry.sweep.active(now) || entry.flourish.active(now);
        }
        self.entries.retain(|entry| entry.presence.is_visible());
        animating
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

impl Render for ToastStack {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.animate(cx) {
            window.request_animation_frame();
        }
        let theme = Theme::get(cx).clone();
        let prefs = motion::prefs(cx);
        let now = motion::now(cx);
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(space::S2)
            .children(self.entries.iter().map(|entry| {
                let id = entry.id;
                let (tone_icon, tone_tint) = match entry.toast.tone {
                    ToastTone::Info => (IconName::Info, theme.text_muted),
                    ToastTone::Success => (IconName::Check, theme.success),
                    ToastTone::Warning => (IconName::Warning, theme.warning),
                    ToastTone::Error => (IconName::Warning, theme.danger),
                };
                let icon = entry.toast.icon.unwrap_or(tone_icon);
                let tint = match (entry.toast.flourish, entry.toast.tone) {
                    (Some(flourish), ToastTone::Info) => flourish.tint(&theme),
                    _ => tone_tint,
                };
                let appear = entry.presence.progress();
                let leaving = entry.leaving();
                let opacity = if leaving {
                    appear.clamp(0., 1.)
                } else {
                    (appear * 1.8).clamp(0., 1.)
                };
                // Up from below as it lands; down a little as it leaves.
                let offset = (1. - appear) * if leaving { 10. } else { 22. };
                let icon_element = match entry.toast.flourish {
                    Some(flourish) => FlourishIcon::new(flourish, entry.flourish.progress(now))
                        .icon(icon)
                        .color(tint)
                        .size(px(14.))
                        .into_any_element(),
                    None => Icon::new(icon).size(px(14.)).color(tint).into_any_element(),
                };
                let hover = theme.surface_hover;
                // A live region: spoken when it appears. Failures interrupt.
                crate::ui::a11y::live(
                    div()
                        .id(("toast", id as usize))
                        .role(gpui::Role::Status)
                        .aria_label(entry.toast.message.clone()),
                    entry.toast.tone == ToastTone::Error,
                )
                .relative()
                .top(px(offset))
                .opacity(opacity)
                .flex()
                .items_center()
                .gap(space::S2)
                .min_h(px(36.))
                .max_w(px(520.))
                .pl(space::S4)
                .pr(space::S2)
                .py(space::S1_5)
                // 36 px tall with the sheet radius: all but a capsule.
                .rounded(radius::SHEET)
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.glass_panel)
                .shadow(theme.shadow_panel())
                .font_family(theme.font_ui.clone())
                .text_size(text::BASE)
                .text_color(theme.text)
                .occlude()
                .child(icon_element)
                .child(div().flex_1().min_w_0().child(entry.toast.message.clone()))
                .when_some(entry.toast.action.as_ref(), |el, (label, key, action)| {
                    let action = action.boxed_clone();
                    el.child(
                        div()
                            .id(("toast-action", id as usize))
                            .role(gpui::Role::Button)
                            .aria_label(label.clone())
                            .when(!key.is_empty(), |el| el.aria_keyshortcuts(key.clone()))
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(space::S1_5)
                            .h(px(24.))
                            .px(space::S2)
                            .rounded(radius::FULL)
                            .cursor_pointer()
                            .text_color(theme.accent_text)
                            .font_weight(FontWeight::MEDIUM)
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                window.dispatch_action(action.boxed_clone(), cx);
                                this.dismiss(id, cx);
                            }))
                            .child(label.clone())
                            .when(!key.is_empty(), |el| el.child(KeyHint::new(key.clone()))),
                    )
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
                        .size(px(22.))
                        .rounded(radius::FULL)
                        .cursor_pointer()
                        .text_color(theme.text_faint)
                        .hover(move |style| style.bg(hover))
                        .on_click(cx.listener(move |this, _, _, cx| this.dismiss(id, cx)))
                        .child(Icon::new(IconName::Close).size(px(12.))),
                )
                .child(
                    GlassOverlay::new(&theme, prefs, radius::SHEET)
                        .sweep(entry.sweep.progress(now)),
                )
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use romail_core::{AccountId, ThreadId, ThreadKey};

    #[gpui::test]
    fn toasts_spring_in_and_leave_before_they_are_removed(cx: &mut TestAppContext) {
        cx.update(|cx| Theme::install(Theme::dark(), cx));
        let stack = cx.update(ToastStack::install);
        let (_root, cx) = cx.add_window_view(|_, _| Host(stack.clone()));
        let action = MailAction::Archive {
            threads: vec![ThreadKey {
                account_id: AccountId(1),
                thread_id: ThreadId::new("t1"),
            }],
        };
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
            let entry = &stack.entries[0];
            assert_eq!(entry.toast.icon, Some(IconName::Archive));
            assert_eq!(entry.toast.flourish, Some(Flourish::Archive));
            assert!(entry.started && entry.presence.is_shown());
        });
        // It is animating in: frames are requested until it has landed.
        assert!(cx.update(|window, cx| window.simulate_next_frame(cx)) > 0);
        for _ in 0..60 {
            cx.executor().advance_clock(Duration::from_millis(16));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
            });
            cx.run_until_parked();
        }
        stack.read_with(cx, |stack, _| {
            assert_eq!(stack.entries[0].presence.progress(), 1.);
        });

        // Dismissed: no longer counted, but still drawn while it leaves.
        stack.update(cx, |stack, cx| stack.dismiss(id, cx));
        stack.read_with(cx, |stack, _| {
            assert!(stack.is_empty() && stack.messages().is_empty());
            assert_eq!(stack.entries.len(), 1, "still on screen, leaving");
        });
        // Let it finish: frames until it settles, then it is gone.
        for _ in 0..120 {
            cx.executor().advance_clock(Duration::from_millis(16));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            });
            cx.run_until_parked();
        }
        stack.read_with(cx, |stack, _| assert!(stack.entries.is_empty()));
        assert_eq!(
            cx.update(|window, cx| window.simulate_next_frame(cx)),
            0,
            "idle once gone"
        );
    }

    #[gpui::test]
    fn the_oldest_toast_leaves_when_too_many_are_shown(cx: &mut TestAppContext) {
        cx.update(|cx| Theme::install(Theme::dark(), cx));
        let stack = cx.update(ToastStack::install);
        let (_root, cx) = cx.add_window_view(|_, _| Host(stack.clone()));
        for n in 0..5 {
            cx.update(|_, cx| show(Toast::new(format!("toast {n}")), cx));
            cx.run_until_parked();
        }
        stack.read_with(cx, |stack, _| {
            assert_eq!(stack.messages(), ["toast 2", "toast 3", "toast 4"]);
        });
    }

    struct Host(Entity<ToastStack>);
    impl Render for Host {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.0.clone())
        }
    }
}
