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

use super::{Icon, IconName, KeyHint};
use crate::theme::{Theme, radius, space, text};
use gpui::{
    Action, App, Context, Entity, FontWeight, Global, IntoElement, Render, SharedString, Task,
    Window, div, prelude::*, px,
};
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
}

impl Toast {
    pub const DEFAULT_DURATION: Duration = Duration::from_secs(5);

    pub fn new(message: impl Into<SharedString>) -> Self {
        Self {
            message: message.into(),
            tone: ToastTone::Info,
            action: None,
            duration: Self::DEFAULT_DURATION,
        }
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
    _expire: Task<()>,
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
            _expire: expire,
        });
        if self.entries.len() > Self::MAX_VISIBLE {
            let excess = self.entries.len() - Self::MAX_VISIBLE;
            self.entries.drain(..excess);
        }
        cx.notify();
        id
    }

    pub fn dismiss(&mut self, id: u64, cx: &mut Context<Self>) {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        if self.entries.len() != before {
            cx.notify();
        }
    }

    pub fn dismiss_all(&mut self, cx: &mut Context<Self>) {
        if !self.entries.is_empty() {
            self.entries.clear();
            cx.notify();
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    /// Messages of the visible toasts, oldest first.
    pub fn messages(&self) -> Vec<SharedString> {
        self.entries
            .iter()
            .map(|e| e.toast.message.clone())
            .collect()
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(space::S2)
            .children(self.entries.iter().map(|entry| {
                let id = entry.id;
                let (icon, tint) = match entry.toast.tone {
                    ToastTone::Info => (IconName::Info, theme.text_muted),
                    ToastTone::Success => (IconName::Check, theme.success),
                    ToastTone::Warning => (IconName::Warning, theme.warning),
                    ToastTone::Error => (IconName::Warning, theme.danger),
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
                .child(Icon::new(icon).size(px(14.)).color(tint))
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
            }))
    }
}
