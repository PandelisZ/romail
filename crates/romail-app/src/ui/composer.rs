//! The composer. Owner: composer agent.
//!
//! **Baseline (shell):** a modal with To / Cc / Subject fields and a
//! multi-line body. The draft is created by `MailService::new_draft` /
//! `new_reply` off the UI thread (so reply recipients, subject and quoted
//! text follow the core rules), `cmd-enter` sends through
//! `MailService::send_draft`, `escape` saves the draft and closes,
//! `cmd-shift-backspace` discards it.
//!
//! Left for the owner: recipient chips with contact completion
//! (`MailStore::suggest_contacts`), Bcc, choosing the From account,
//! attachments (`AttachFile`), autosave while typing, "Undo send" from the
//! `SendReceipt`, opening an existing draft from the Drafts mailbox, inline
//! (non-modal) reply, AI rewrite of the selection.
//!
//! Entry points: [`Composer::new`], [`ComposeIntent`].

use crate::keymap::{Cancel, DiscardDraft, Send, ToggleCcBcc, context};
use crate::state::AppState;
use crate::theme::{Theme, space, text};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Button, IconName, ModalFrame};
use crate::ui::text_input::{TextField, TextInput};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Window, div,
    prelude::*, px,
};
use romail_core::service::MailService;
use romail_core::{AccountId, Address, ComposeMode, Draft, MessageId, ThreadKey};
use std::sync::Arc;

/// What to compose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposeIntent {
    /// A blank message from this account.
    New { account: AccountId },
    /// Reply / reply all / forward of the newest message of a thread.
    Respond {
        thread: ThreadKey,
        mode: ComposeMode,
    },
}

fn join_addresses(addresses: &[Address]) -> String {
    addresses
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Create the draft for an intent. Blocking; call on the background executor.
fn create_draft(service: &dyn MailService, intent: &ComposeIntent) -> romail_core::Result<Draft> {
    match intent {
        ComposeIntent::New { account } => service.new_draft(*account),
        ComposeIntent::Respond { thread, mode } => {
            let detail = service.load_thread(thread)?;
            let newest: MessageId = detail
                .messages
                .last()
                .map(|m| m.message.id.clone())
                .ok_or_else(|| romail_core::Error::not_found("the thread has no messages"))?;
            service.new_reply(thread, &newest, *mode)
        }
    }
}

pub struct Composer {
    service: Arc<dyn MailService>,
    intent: ComposeIntent,
    /// `None` until the service has created it.
    draft: Option<Draft>,
    to: Entity<TextInput>,
    cc: Entity<TextInput>,
    subject: Entity<TextInput>,
    body: Entity<TextInput>,
    show_cc: bool,
    sending: bool,
    error: Option<String>,
}

impl EventEmitter<DismissEvent> for Composer {}

impl Focusable for Composer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        // Replies start in the body, new messages in "To".
        match self.intent {
            ComposeIntent::Respond {
                mode: ComposeMode::Reply | ComposeMode::ReplyAll,
                ..
            } => self.body.focus_handle(cx),
            _ => self.to.focus_handle(cx),
        }
    }
}

impl Composer {
    pub fn new(intent: ComposeIntent, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let service = AppState::service(cx);
        let to = cx.new(|cx| TextInput::single_line(window, cx).placeholder("Recipients"));
        let cc = cx.new(|cx| TextInput::single_line(window, cx));
        let subject = cx.new(|cx| TextInput::single_line(window, cx));
        let body = cx.new(|cx| {
            TextInput::multi_line(window, cx)
                .placeholder("Write your message…")
                .min_rows(10)
                .max_height(px(340.))
        });
        let background = (service.clone(), intent.clone());
        cx.spawn(async move |this, cx| {
            let draft = cx
                .background_spawn(async move { create_draft(background.0.as_ref(), &background.1) })
                .await;
            this.update(cx, |this, cx| match draft {
                Ok(draft) => this.fill_from(draft, cx),
                Err(error) => {
                    this.error = Some(format!("Could not start the draft: {error}"));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        Self {
            service,
            intent,
            draft: None,
            to,
            cc,
            subject,
            body,
            show_cc: false,
            sending: false,
            error: None,
        }
    }

    fn fill_from(&mut self, draft: Draft, cx: &mut Context<Self>) {
        self.to.update(cx, |input, cx| {
            input.set_text(join_addresses(&draft.to), cx)
        });
        self.cc.update(cx, |input, cx| {
            input.set_text(join_addresses(&draft.cc), cx)
        });
        self.subject
            .update(cx, |input, cx| input.set_text(draft.subject.clone(), cx));
        self.body.update(cx, |input, cx| {
            input.set_text(draft.body.clone(), cx);
            input.set_selection(0..0, cx);
        });
        self.show_cc = !draft.cc.is_empty();
        self.draft = Some(draft);
        cx.notify();
    }

    pub fn fields(&self) -> [&Entity<TextInput>; 4] {
        [&self.to, &self.cc, &self.subject, &self.body]
    }

    pub fn is_ready(&self) -> bool {
        self.draft.is_some()
    }

    /// The draft with the fields' current contents, or the first problem.
    pub fn current_draft(&self, cx: &App) -> Result<Draft, String> {
        let mut draft = self
            .draft
            .clone()
            .ok_or_else(|| "The draft is still being prepared.".to_owned())?;
        let (to, bad_to) = Address::parse_list(self.to.read(cx).text());
        let (cc, bad_cc) = Address::parse_list(self.cc.read(cx).text());
        if let Some(bad) = bad_to.first().or(bad_cc.first()) {
            return Err(format!("\"{bad}\" is not a valid address."));
        }
        draft.to = to;
        draft.cc = cc;
        draft.subject = self.subject.read(cx).text().to_owned();
        draft.body = self.body.read(cx).text().to_owned();
        Ok(draft)
    }

    fn is_blank(draft: &Draft) -> bool {
        draft.to.is_empty()
            && draft.cc.is_empty()
            && draft.body.trim().is_empty()
            && draft.mode == ComposeMode::New
            && draft.subject.trim().is_empty()
    }

    fn send(&mut self, _: &Send, _: &mut Window, cx: &mut Context<Self>) {
        if self.sending {
            return;
        }
        let draft = match self.current_draft(cx) {
            Ok(draft) if draft.has_recipients() => draft,
            Ok(_) => {
                self.error = Some("Add at least one recipient.".into());
                cx.notify();
                return;
            }
            Err(message) => {
                self.error = Some(message);
                cx.notify();
                return;
            }
        };
        self.sending = true;
        self.error = None;
        cx.notify();
        let service = self.service.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.send_draft(&draft) })
                .await;
            this.update(cx, |this, cx| {
                this.sending = false;
                match result {
                    Ok(_receipt) => {
                        toast::show(Toast::success("Message sent"), cx);
                        cx.emit(DismissEvent);
                    }
                    Err(error) => this.error = Some(format!("Could not send: {error}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// `escape`: keep the draft (unless nothing was written) and close.
    fn close(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if let Ok(draft) = self.current_draft(cx) {
            let service = self.service.clone();
            let blank = Self::is_blank(&draft);
            cx.background_spawn(async move {
                let result = if blank {
                    service.discard_draft(draft.account_id, &draft.id)
                } else {
                    service.save_draft(&draft)
                };
                if let Err(error) = result {
                    tracing::warn!(%error, "could not store the draft");
                }
            })
            .detach();
            if !blank {
                toast::show(Toast::new("Draft saved"), cx);
            }
        }
        cx.emit(DismissEvent);
    }

    fn discard(&mut self, _: &DiscardDraft, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(draft) = self.draft.take() {
            let service = self.service.clone();
            cx.background_spawn(async move {
                if let Err(error) = service.discard_draft(draft.account_id, &draft.id) {
                    tracing::warn!(%error, "could not discard the draft");
                }
            })
            .detach();
            toast::show(Toast::new("Draft discarded"), cx);
        }
        cx.emit(DismissEvent);
    }

    fn toggle_cc(&mut self, _: &ToggleCcBcc, window: &mut Window, cx: &mut Context<Self>) {
        self.show_cc = !self.show_cc;
        if self.show_cc {
            let cc = self.cc.focus_handle(cx);
            window.focus(&cc, cx);
        }
        cx.notify();
    }
}

impl Render for Composer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let title = match &self.intent {
            ComposeIntent::New { .. } => "New message",
            ComposeIntent::Respond { mode, .. } => match mode {
                ComposeMode::ReplyAll => "Reply all",
                ComposeMode::Forward => "Forward",
                _ => "Reply",
            },
        };
        let from = self
            .draft
            .as_ref()
            .and_then(|draft| {
                AppState::mailbox(cx)
                    .read(cx)
                    .account(draft.account_id)
                    .map(|account| account.email.clone())
            })
            .unwrap_or_default();
        let quoted = self
            .draft
            .as_ref()
            .and_then(|draft| draft.quoted.clone())
            .filter(|quoted| !quoted.is_empty());
        div()
            .key_context(context::COMPOSER)
            .on_action(cx.listener(Self::send))
            .on_action(cx.listener(Self::close))
            .on_action(cx.listener(Self::discard))
            .on_action(cx.listener(Self::toggle_cc))
            .child(
                ModalFrame::new()
                    .title(title)
                    .width(px(660.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(text::SM)
                            .text_color(theme.text_faint)
                            .child(format!("From {from}"))
                            .when(!self.show_cc, |el| {
                                el.child(
                                    Button::new("composer-cc", "Cc")
                                        .ghost()
                                        .small()
                                        .action(Box::new(ToggleCcBcc)),
                                )
                            }),
                    )
                    .child(TextField::new(&self.to).label("To"))
                    .when(self.show_cc, |el| {
                        el.child(TextField::new(&self.cc).label("Cc"))
                    })
                    .child(TextField::new(&self.subject).label("Subject"))
                    .child(TextField::new(&self.body))
                    .when_some(quoted, |el, quoted| {
                        el.child(
                            div()
                                .max_h(px(72.))
                                .overflow_hidden()
                                .pl(space::S3)
                                .border_l_2()
                                .border_color(theme.border_strong)
                                .text_size(text::SM)
                                .text_color(theme.text_faint)
                                .child(quoted),
                        )
                    })
                    .when_some(self.error.clone(), |el, error| {
                        el.child(
                            div()
                                .text_size(text::SM)
                                .text_color(theme.danger)
                                .child(error),
                        )
                    })
                    .footer(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .justify_between()
                            .child(
                                Button::new("composer-discard", "Discard")
                                    .ghost()
                                    .icon(IconName::Trash)
                                    .action(Box::new(DiscardDraft)),
                            )
                            .child(
                                Button::new(
                                    "composer-send",
                                    if self.sending { "Sending…" } else { "Send" },
                                )
                                .primary()
                                .icon(IconName::Send)
                                .key(crate::keymap::display_keys("cmd-enter"))
                                .disabled(self.sending || self.draft.is_none())
                                .action(Box::new(Send)),
                            ),
                    ),
            )
    }
}
