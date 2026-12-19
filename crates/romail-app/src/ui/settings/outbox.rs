//! The Outbox: changes that have not reached the server. Failed entries
//! with the reason, sends waiting for their time (undo window, "send
//! later"), and anything that is being retried.
//!
//! Keyboard: `up`/`down` (or `j`/`k`) move, `enter` or `r` retries the
//! selected entry, `shift-r` retries everything that failed, `backspace` or
//! `d` discards (press twice), `escape` closes. Opened with `g o` or
//! "Go to Outbox" in the palette (`settings::chrome`).

use crate::format;
use crate::keymap::{Cancel, Confirm, SelectNext, SelectPrev, display_keys};
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, hex_color, radius, space, text};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Button, Icon, IconName, KeyHint, ModalFrame};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    KeyDownEvent, ScrollHandle, Subscription, Window, div, prelude::*, px,
};
use romail_core::ids::MutationId;
use romail_core::mutation::PendingMutation;
use romail_core::query::AccountScope;
use romail_core::{ServiceEvent, Timestamp};

/// How an entry stands, for its line.
pub fn state_text(entry: &PendingMutation, now: Timestamp) -> String {
    if entry.is_failed() {
        return match &entry.last_error {
            Some(error) => format!("Failed: {error}"),
            None => "Failed".to_owned(),
        };
    }
    if let Some(at) = entry.mutation.sends_at()
        && at > now
    {
        return format!("Sends {}", format::full_date(at));
    }
    match (&entry.last_error, entry.attempts) {
        (Some(error), attempts) if attempts > 0 => {
            format!("Retrying (attempt {}): {error}", attempts + 1)
        }
        (_, attempts) if attempts > 0 => format!("Retrying (attempt {})", attempts + 1),
        _ if entry.mutation.is_send() => "Sending".to_owned(),
        _ => "Waiting".to_owned(),
    }
}

pub struct Outbox {
    focus_handle: FocusHandle,
    mailbox: Entity<Mailbox>,
    entries: Vec<PendingMutation>,
    loaded: bool,
    selected: usize,
    /// The entry `backspace` was pressed on once.
    confirm: Option<MutationId>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for Outbox {}

impl Focusable for Outbox {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Outbox {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mailbox = AppState::mailbox(cx);
        let subscriptions = vec![cx.subscribe(&mailbox, |this, _, event, cx| {
            if let MailboxEvent::Service(
                ServiceEvent::OutboxChanged { .. } | ServiceEvent::AccountsChanged,
            ) = event
            {
                this.reload(cx);
            }
        })];
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            mailbox,
            entries: Vec::new(),
            loaded: false,
            selected: 0,
            confirm: None,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        this.reload(cx);
        this
    }

    pub fn entries(&self) -> &[PendingMutation] {
        &self.entries
    }

    pub fn selected(&self) -> Option<&PendingMutation> {
        self.entries.get(self.selected)
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Read the queue again (off the UI thread).
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        cx.spawn(async move |this, cx| {
            let listed = cx
                .background_spawn(async move { store.list_mutations(AccountScope::All) })
                .await;
            this.update(cx, |this, cx| {
                let keep = this.selected().map(|entry| entry.id);
                let mut entries: Vec<PendingMutation> = listed
                    .unwrap_or_default()
                    .into_iter()
                    .filter(PendingMutation::shows_in_outbox)
                    .collect();
                // Failures first: they are what needs the user.
                entries.sort_by_key(|entry| (!entry.is_failed(), entry.created_at));
                this.entries = entries;
                this.loaded = true;
                this.selected = keep
                    .and_then(|id| this.entries.iter().position(|entry| entry.id == id))
                    .unwrap_or(this.selected)
                    .min(this.entries.len().saturating_sub(1));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            return;
        }
        let last = self.entries.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, last) as usize;
        self.confirm = None;
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn run(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&dyn romail_core::service::MailService) -> romail_core::Result<String>
        + Send
        + 'static,
    ) {
        let service = AppState::service(cx);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { work(service.as_ref()) })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(message) => toast::show(Toast::new(message), cx),
                    Err(error) => toast::show(Toast::error(error.to_string()), cx),
                };
                this.reload(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Try the selected entry again now.
    pub fn retry_selected(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.selected() else {
            return;
        };
        let id = entry.id;
        self.confirm = None;
        self.run(cx, move |service| {
            Ok(if service.retry_mutation(id)? {
                "Trying again".to_owned()
            } else {
                "That change is already gone".to_owned()
            })
        });
    }

    /// Try everything that failed again.
    pub fn retry_all(&mut self, cx: &mut Context<Self>) {
        self.confirm = None;
        self.run(cx, |service| {
            Ok(match service.retry_all_failed(AccountScope::All)? {
                0 => "Nothing has failed".to_owned(),
                1 => "Retrying 1 change".to_owned(),
                count => format!("Retrying {count} changes"),
            })
        });
    }

    /// Drop the selected entry (the change is not made). Asks twice.
    pub fn discard_selected(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.selected() else {
            return;
        };
        let id = entry.id;
        if self.confirm != Some(id) {
            self.confirm = Some(id);
            cx.notify();
            return;
        }
        self.confirm = None;
        self.run(cx, move |service| {
            Ok(if service.cancel_mutation(id)? {
                "Discarded".to_owned()
            } else {
                "That change is already gone".to_owned()
            })
        });
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.alt {
            return;
        }
        match event.keystroke.key.as_str() {
            "j" | "down" => self.step(1, cx),
            "k" | "up" => self.step(-1, cx),
            "r" if modifiers.shift => self.retry_all(cx),
            "r" => self.retry_selected(cx),
            "d" | "backspace" | "delete" => self.discard_selected(cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for Outbox {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let now = Timestamp::now();
        let mailbox = self.mailbox.read(cx);
        let failed = self.entries.iter().filter(|e| e.is_failed()).count();
        let body = if !self.loaded {
            div()
                .p(space::S4)
                .text_color(theme.text_muted)
                .child("Loading…")
                .into_any_element()
        } else if self.entries.is_empty() {
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(space::S2)
                .p(space::S6)
                .child(
                    Icon::new(IconName::Check)
                        .size(px(20.))
                        .color(theme.success),
                )
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Everything has been sent"),
                )
                .child(
                    div()
                        .text_size(text::SM)
                        .text_color(theme.text_muted)
                        .child("Changes that fail or wait for their time are listed here."),
                )
                .into_any_element()
        } else {
            div()
                .id("outbox-scroll")
                .flex()
                .flex_col()
                .max_h(px(420.))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .children(self.entries.iter().enumerate().map(|(index, entry)| {
                    let selected = index == self.selected;
                    let account = mailbox.account(entry.account_id);
                    let tag = account.map(|a| a.tag().to_owned()).unwrap_or_default();
                    let color = account.and_then(|a| hex_color(&a.tag_color()));
                    let confirming = self.confirm == Some(entry.id);
                    div()
                        .id(("outbox-entry", index))
                        .flex()
                        .items_center()
                        .gap(space::S3)
                        .px(space::S3)
                        .py(space::S2)
                        .rounded(radius::MD)
                        .when(selected, |el| el.bg(theme.selection))
                        .hover(|el| el.bg(theme.surface_hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected = index;
                            this.confirm = None;
                            cx.notify();
                        }))
                        .child(
                            Icon::new(if entry.is_failed() {
                                IconName::Warning
                            } else {
                                IconName::Clock
                            })
                            .size(px(14.))
                            .color(if entry.is_failed() {
                                theme.danger
                            } else {
                                theme.text_faint
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .truncate()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(entry.mutation.title()),
                                )
                                .child(
                                    div()
                                        .text_size(text::SM)
                                        .text_color(if confirming {
                                            theme.danger
                                        } else if entry.is_failed() {
                                            theme.warning
                                        } else {
                                            theme.text_muted
                                        })
                                        .child(if confirming {
                                            "Press again to discard: the change will not be made"
                                                .to_owned()
                                        } else {
                                            state_text(entry, now)
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S1)
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .children(
                                    color.map(|c| div().size(px(7.)).rounded(radius::FULL).bg(c)),
                                )
                                .child(tag),
                        )
                }))
                .into_any_element()
        };
        let footer = div()
            .flex()
            .flex_1()
            .items_center()
            .gap(space::S2)
            .child(
                div()
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(match failed {
                        0 => format::count_noun(self.entries.len() as u64, "entry", "entries"),
                        failed => format!("{failed} failed"),
                    }),
            )
            .child(div().flex_1())
            .child(KeyHint::new(display_keys("shift-r")).subtle())
            .child(
                Button::new("outbox-retry-all", "Retry all failed")
                    .disabled(failed == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.retry_all(cx))),
            )
            .child(
                Button::new("outbox-discard", "Discard")
                    .key(display_keys("backspace"))
                    .disabled(self.entries.is_empty())
                    .on_click(cx.listener(|this, _, _, cx| this.discard_selected(cx))),
            )
            .child(
                Button::new("outbox-retry", "Retry")
                    .primary()
                    .key("R")
                    .disabled(self.entries.is_empty())
                    .on_click(cx.listener(|this, _, _, cx| this.retry_selected(cx))),
            );
        div()
            .id("outbox")
            .key_context("Outbox Modal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &Confirm, _, cx| this.retry_selected(cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.step(-1, cx)))
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                ModalFrame::new()
                    .title("Outbox")
                    .width(px(620.))
                    .child(
                        div()
                            .text_size(text::BASE)
                            .text_color(theme.text)
                            .child(body),
                    )
                    .footer(footer),
            )
    }
}
