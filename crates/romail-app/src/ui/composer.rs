//! The composer. Owner: composer agent.
//!
//! One view, three layouts ([`ComposerLayout`]):
//!
//! * **Modal**: the overlay the shell opens for `c` / `r` / `a` / `f`
//!   ([`Composer::new`], unchanged entry point).
//! * **Window**: a composer in its own OS window ([`open_window`], or
//!   `cmd-shift-o` from the modal). Any number can be open at once.
//! * **Inline**: a card without modal chrome, meant to sit under the open
//!   conversation ([`Composer::inline`]). The host must mount it *outside*
//!   any `MailNav` element (UI_GUIDE rule 3).
//!
//! What it does: From account pills (account colour + alias; `cmd-shift-f`
//! cycles), To / Cc / Bcc as address chips with completion from the local
//! contact cache ([`recipients::RecipientField`]), subject, a multi-line
//! body, the quoted original (collapsed; `cmd-shift-e` makes it editable),
//! attachments from the file picker (`cmd-shift-a`) or dropped onto the
//! composer, autosave to Drafts while typing (local first, the service
//! queues the upload), `cmd-enter` to send with an undo window
//! ([`send::UndoSend`], `cmd-shift-z`), `escape` to keep the draft and close,
//! `cmd-shift-backspace` to discard, AI rewrite of the selection or the
//! whole body (`AiRewrite`).
//!
//! Every store/service/AI call runs on the background executor. Recipients,
//! subject and quoting of replies and forwards come from
//! `MailService::new_reply` (the core rules), never from this view.
//!
//! Entry points: [`Composer::new`], [`Composer::inline`], [`open_window`],
//! [`ComposeIntent`], [`send::undo_last_send`].

pub mod draft_ops;
pub mod recipients;
pub mod send;

use crate::format;
use crate::keymap::{
    AiCancel, AiRewrite, AttachFile, Cancel, DiscardDraft, Send, ToggleCcBcc, context, display_keys,
};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Button, Chip, IconButton, IconName, KeyHint, ModalFrame};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use draft_ops::{
    attachment_from_path, inline_quote, merge_attachments, quote_preview, same_content,
    swap_signature, title_for, total_attachment_bytes, validate_for_send,
};
use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, Context, DismissEvent, Entity, EventEmitter,
    ExternalPaths, FocusHandle, Focusable, FontWeight, PathPromptOptions, Subscription, Task,
    TitlebarOptions, Window, WindowBounds, WindowControlArea, WindowOptions, div, point,
    prelude::*, px, size,
};
use recipients::{RecipientEvent, RecipientField};
use romail_core::ai::{AiEvent, AiOutput, AiRequest, AiTask, RewriteStyle};
use romail_core::service::MailService;
use romail_core::{AccountId, Address, ComposeMode, Draft, DraftId, MessageId, ThreadKey};
use send::{EditQuotedText, NextFromAccount, PopOut, RemoveLastAttachment};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Pause in typing after which the draft is saved.
pub const AUTOSAVE_DELAY: Duration = Duration::from_millis(1200);
/// Lines of quoted text shown before "… n more lines".
const QUOTE_PREVIEW_LINES: usize = 4;
/// Width of the header labels (From / To / Subject), so the fields line up.
const LABEL_WIDTH: f32 = 52.;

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
    /// Reply / reply all / forward of one specific message.
    RespondTo {
        thread: ThreadKey,
        message: MessageId,
        mode: ComposeMode,
    },
    /// Continue an existing draft (the Drafts mailbox, "Undo send").
    Edit { account: AccountId, draft: DraftId },
    /// A new message with fields filled in (`mailto:` and `romail://compose`
    /// links, "write to this person").
    Prefilled {
        account: AccountId,
        to: Vec<Address>,
        cc: Vec<Address>,
        subject: String,
        body: String,
    },
    /// Take over a draft another composer was editing (pop-out).
    Adopt(Box<Draft>),
}

impl ComposeIntent {
    fn mode(&self) -> ComposeMode {
        match self {
            ComposeIntent::Respond { mode, .. } | ComposeIntent::RespondTo { mode, .. } => *mode,
            ComposeIntent::Adopt(draft) => draft.mode,
            _ => ComposeMode::New,
        }
    }
}

/// How the composer is presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ComposerLayout {
    Modal,
    Window,
    Inline,
}

/// Where the draft stands relative to the Drafts mailbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveState {
    /// Nothing written yet beyond what the draft started with.
    Untouched,
    /// Edited since the last save; a save is scheduled.
    Unsaved,
    Saving,
    Saved,
    Failed(String),
}

/// Create (or load) the draft for an intent. Blocking; call on the
/// background executor. The flag says whether the draft was created by this
/// call (an untouched one is then removed again on close).
fn prepare_draft(
    service: &dyn MailService,
    intent: &ComposeIntent,
) -> romail_core::Result<(Draft, bool)> {
    let respond = |thread: &ThreadKey, message: Option<&MessageId>, mode: ComposeMode| {
        // Loading the thread also makes sure the body to quote is cached.
        let detail = service.load_thread(thread)?;
        let message = match message {
            Some(id) => id.clone(),
            None => detail
                .messages
                .last()
                .map(|m| m.message.id.clone())
                .ok_or_else(|| romail_core::Error::not_found("the thread has no messages"))?,
        };
        service.new_reply(thread, &message, mode)
    };
    match intent {
        ComposeIntent::New { account } => Ok((service.new_draft(*account)?, true)),
        ComposeIntent::Respond { thread, mode } => Ok((respond(thread, None, *mode)?, true)),
        ComposeIntent::RespondTo {
            thread,
            message,
            mode,
        } => Ok((respond(thread, Some(message), *mode)?, true)),
        ComposeIntent::Edit { account, draft } => service
            .store()
            .get_draft(*account, draft)?
            .map(|draft| (draft, false))
            .ok_or_else(|| romail_core::Error::not_found("that draft no longer exists")),
        ComposeIntent::Prefilled {
            account,
            to,
            cc,
            subject,
            body,
        } => {
            let mut draft = service.new_draft(*account)?;
            draft.to = to.clone();
            draft.cc = cc.clone();
            draft.subject = subject.clone();
            // `new_draft` put the signature in the body; keep it below.
            draft.body = format!("{body}{}", draft.body);
            service.save_draft(&draft)?;
            Ok((draft, false))
        }
        ComposeIntent::Adopt(draft) => Ok(((**draft).clone(), false)),
    }
}

pub struct Composer {
    service: Arc<dyn MailService>,
    mailbox: Entity<Mailbox>,
    layout: ComposerLayout,
    intent: ComposeIntent,
    /// `None` until the service has created it.
    draft: Option<Draft>,
    /// The content the Drafts mailbox holds (last save, or the initial draft).
    saved: Option<Draft>,
    /// The draft as it was created here; closing without a change removes it.
    pristine: Option<Draft>,
    to: Entity<RecipientField>,
    cc: Entity<RecipientField>,
    bcc: Entity<RecipientField>,
    subject: Entity<TextInput>,
    body: Entity<TextInput>,
    show_cc: bool,
    sending: bool,
    switching_from: bool,
    rewriting: bool,
    /// Closed on purpose (sent, saved, discarded, popped out): the release
    /// hook has nothing left to do.
    closed: bool,
    save_state: SaveState,
    error: Option<String>,
    window_handle: AnyWindowHandle,
    autosave: Task<()>,
    rewrite: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for Composer {}

impl Focusable for Composer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        // Replies start in the body, everything else in "To".
        match self.intent.mode() {
            ComposeMode::Reply | ComposeMode::ReplyAll => self.body.focus_handle(cx),
            _ => self.to.focus_handle(cx),
        }
    }
}

impl Composer {
    /// The modal composer (what the shell's overlay shows).
    pub fn new(intent: ComposeIntent, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_layout(intent, ComposerLayout::Modal, window, cx)
    }

    /// A composer card for mounting under a conversation.
    pub fn inline(intent: ComposeIntent, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_layout(intent, ComposerLayout::Inline, window, cx)
    }

    pub fn with_layout(
        intent: ComposeIntent,
        layout: ComposerLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        send::register(cx.weak_entity(), cx);
        let service = AppState::service(cx);
        let mailbox = AppState::mailbox(cx);
        let to = cx.new(|cx| RecipientField::new("To", window, cx));
        let cc = cx.new(|cx| RecipientField::new("Cc", window, cx));
        let bcc = cx.new(|cx| RecipientField::new("Bcc", window, cx));
        let subject = cx.new(|cx| TextInput::single_line(window, cx));
        let (rows, height) = match layout {
            ComposerLayout::Modal => (10, 300.),
            ComposerLayout::Window => (14, 420.),
            ComposerLayout::Inline => (5, 220.),
        };
        let body = cx.new(|cx| {
            TextInput::multi_line(window, cx)
                .placeholder("Write your message…")
                .min_rows(rows)
                .max_height(px(height))
        });

        let mut subscriptions = vec![cx.observe(&mailbox, |_, _, cx| cx.notify())];
        for field in [&to, &cc, &bcc] {
            subscriptions.push(cx.subscribe_in(field, window, Self::on_recipient_event));
        }
        subscriptions.push(cx.subscribe_in(
            &subject,
            window,
            |this, _, event: &TextInputEvent, window, cx| match event {
                TextInputEvent::Changed => this.edited(cx),
                TextInputEvent::Submitted => {
                    let body = this.body.focus_handle(cx);
                    window.focus(&body, cx);
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe(&body, |this, _, event: &TextInputEvent, cx| {
            if *event == TextInputEvent::Changed {
                this.edited(cx);
            }
        }));
        // Dropped without being closed (another overlay replaced the modal,
        // the window was closed with the mouse): still keep what was written.
        subscriptions.push(cx.on_release(|this, cx| this.persist_on_release(cx)));

        let background = (service.clone(), intent.clone());
        cx.spawn_in(window, async move |this, cx| {
            let prepared = cx
                .background_spawn(
                    async move { prepare_draft(background.0.as_ref(), &background.1) },
                )
                .await;
            this.update_in(cx, |this, window, cx| match prepared {
                Ok((draft, created)) => this.fill_from(draft, created, window, cx),
                Err(error) => {
                    this.error = Some(format!("Could not start the draft: {error}"));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();

        let this = Self {
            service,
            mailbox,
            layout,
            intent,
            draft: None,
            saved: None,
            pristine: None,
            to,
            cc,
            bcc,
            subject,
            body,
            show_cc: false,
            sending: false,
            switching_from: false,
            rewriting: false,
            closed: false,
            save_state: SaveState::Untouched,
            error: None,
            window_handle: window.window_handle(),
            autosave: Task::ready(()),
            rewrite: Task::ready(()),
            _subscriptions: subscriptions,
        };
        if layout != ComposerLayout::Modal {
            // The shell focuses its overlay itself; the other hosts do not.
            window.focus(&this.focus_handle(cx), cx);
        }
        this
    }

    fn fill_from(
        &mut self,
        draft: Draft,
        created: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.to
            .update(cx, |field, cx| field.set_addresses(&draft.to, cx));
        self.cc
            .update(cx, |field, cx| field.set_addresses(&draft.cc, cx));
        self.bcc
            .update(cx, |field, cx| field.set_addresses(&draft.bcc, cx));
        self.subject
            .update(cx, |input, cx| input.set_text(draft.subject.clone(), cx));
        self.body.update(cx, |input, cx| {
            input.set_text(draft.body.clone(), cx);
            input.set_selection(0..0, cx);
        });
        self.show_cc = !draft.cc.is_empty() || !draft.bcc.is_empty();
        // An existing draft opens where writing continues.
        if matches!(
            self.intent,
            ComposeIntent::Edit { .. } | ComposeIntent::Adopt(_) | ComposeIntent::Prefilled { .. }
        ) && draft.has_recipients()
        {
            let body = self.body.focus_handle(cx);
            window.focus(&body, cx);
        }
        self.pristine = created.then(|| draft.clone());
        self.saved = Some(draft.clone());
        self.draft = Some(draft);
        cx.notify();
    }

    // ---- reading ----

    pub fn layout(&self) -> ComposerLayout {
        self.layout
    }
    pub fn is_ready(&self) -> bool {
        self.draft.is_some()
    }
    pub fn is_sending(&self) -> bool {
        self.sending
    }
    pub fn save_state(&self) -> &SaveState {
        &self.save_state
    }
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub fn shows_cc(&self) -> bool {
        self.show_cc
    }
    pub fn to(&self) -> &Entity<RecipientField> {
        &self.to
    }
    pub fn cc(&self) -> &Entity<RecipientField> {
        &self.cc
    }
    pub fn bcc(&self) -> &Entity<RecipientField> {
        &self.bcc
    }
    pub fn subject(&self) -> &Entity<TextInput> {
        &self.subject
    }
    pub fn body(&self) -> &Entity<TextInput> {
        &self.body
    }
    /// The account the message will be sent from.
    pub fn from_account(&self) -> Option<AccountId> {
        self.draft.as_ref().map(|draft| draft.account_id)
    }

    /// The draft with everything the fields hold that is usable: text that
    /// is not an address is left out. `None` until the draft exists.
    pub fn draft_lenient(&self, cx: &App) -> Option<Draft> {
        let mut draft = self.draft.clone()?;
        draft.to = self.to.read(cx).resolve(cx).0;
        draft.cc = self.cc.read(cx).resolve(cx).0;
        draft.bcc = self.bcc.read(cx).resolve(cx).0;
        draft.subject = self.subject.read(cx).text().to_owned();
        draft.body = self.body.read(cx).text().to_owned();
        Some(draft)
    }

    /// The draft exactly as it would be sent, or the first problem.
    pub fn current_draft(&self, cx: &App) -> Result<Draft, String> {
        let draft = self
            .draft_lenient(cx)
            .ok_or_else(|| "The draft is still being prepared.".to_owned())?;
        for field in [&self.to, &self.cc, &self.bcc] {
            if let Some(bad) = field.read(cx).resolve(cx).1.first() {
                return Err(format!("\"{bad}\" is not a valid address."));
            }
        }
        Ok(draft)
    }

    /// Nothing worth keeping: blank, or exactly what a reply started with.
    fn is_disposable(&self, draft: &Draft) -> bool {
        draft.is_blank()
            || self
                .pristine
                .as_ref()
                .is_some_and(|pristine| same_content(pristine, draft))
    }

    // ---- autosave ----

    fn on_recipient_event(
        &mut self,
        field: &Entity<RecipientField>,
        event: &RecipientEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            RecipientEvent::Changed => self.edited(cx),
            RecipientEvent::Advance => {
                // `enter` on an empty line: on to the next field.
                let next = if *field == self.to && self.show_cc {
                    self.cc.focus_handle(cx)
                } else if *field == self.cc {
                    self.bcc.focus_handle(cx)
                } else {
                    self.subject.focus_handle(cx)
                };
                window.focus(&next, cx);
            }
        }
    }

    /// Something in the form changed: schedule a save if it really differs
    /// from what the Drafts mailbox holds.
    fn edited(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.sending {
            return;
        }
        let Some(current) = self.draft_lenient(cx) else {
            return;
        };
        if self.error.take().is_some() {
            cx.notify();
        }
        if self
            .saved
            .as_ref()
            .is_some_and(|saved| same_content(saved, &current))
        {
            return;
        }
        if self.save_state != SaveState::Saving {
            self.save_state = SaveState::Unsaved;
        }
        cx.notify();
        self.autosave = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_DELAY).await;
            this.update(cx, |this, cx| this.save_now(cx)).ok();
        });
    }

    /// Write the draft to the Drafts mailbox now (the service stores it
    /// locally and queues the upload).
    pub fn save_now(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.sending || self.switching_from {
            return;
        }
        let Some(draft) = self.draft_lenient(cx) else {
            return;
        };
        if self
            .saved
            .as_ref()
            .is_some_and(|saved| same_content(saved, &draft))
        {
            return;
        }
        self.save_state = SaveState::Saving;
        cx.notify();
        let service = self.service.clone();
        cx.spawn(async move |this, cx| {
            let to_save = draft.clone();
            let result = cx
                .background_spawn(async move { service.save_draft(&to_save) })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.saved = Some(draft);
                        this.save_state = SaveState::Saved;
                        // Typed on while the save ran: go again.
                        this.edited(cx);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not save the draft");
                        this.save_state = SaveState::Failed(error.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Keep or drop the draft when the composer goes away without `escape`.
    fn persist_on_release(&mut self, cx: &mut App) {
        if self.closed {
            return;
        }
        self.closed = true;
        let Some(draft) = self.draft_lenient(cx) else {
            return;
        };
        let disposable = self.is_disposable(&draft);
        if !disposable
            && self
                .saved
                .as_ref()
                .is_some_and(|saved| same_content(saved, &draft))
        {
            return;
        }
        let service = self.service.clone();
        cx.background_spawn(async move {
            let result = if disposable {
                service.discard_draft(draft.account_id, &draft.id)
            } else {
                service.save_draft(&draft)
            };
            if let Err(error) = result {
                tracing::warn!(%error, "could not store the draft");
            }
        })
        .detach();
    }

    /// Leave: the modal and inline layouts tell their host, a window closes.
    fn finish(&mut self, cx: &mut Context<Self>) {
        self.closed = true;
        self.autosave = Task::ready(());
        self.rewrite = Task::ready(());
        match self.layout {
            ComposerLayout::Window => {
                let handle = self.window_handle;
                cx.defer(move |cx| {
                    handle
                        .update(cx, |_, window, _| window.remove_window())
                        .ok();
                });
            }
            ComposerLayout::Modal | ComposerLayout::Inline => cx.emit(DismissEvent),
        }
    }

    // ---- actions ----

    fn send(&mut self, _: &Send, _: &mut Window, cx: &mut Context<Self>) {
        if self.sending || self.switching_from {
            return;
        }
        // Text still in a recipient input counts.
        for field in [&self.to, &self.cc, &self.bcc] {
            field.update(cx, |field, cx| {
                field.commit_pending(cx);
            });
        }
        let draft = match self
            .current_draft(cx)
            .and_then(|draft| validate_for_send(&draft).map(|()| draft))
        {
            Ok(draft) => draft,
            Err(message) => {
                self.error = Some(message);
                cx.notify();
                return;
            }
        };
        self.sending = true;
        self.error = None;
        self.autosave = Task::ready(());
        cx.notify();
        let service = self.service.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.send_draft(&draft) })
                .await;
            this.update(cx, |this, cx| {
                this.sending = false;
                match result {
                    Ok(receipt) => {
                        send::sent(receipt, cx);
                        this.finish(cx);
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
        if let Some(draft) = self.draft_lenient(cx) {
            let service = self.service.clone();
            let disposable = self.is_disposable(&draft);
            cx.background_spawn(async move {
                let result = if disposable {
                    service.discard_draft(draft.account_id, &draft.id)
                } else {
                    service.save_draft(&draft)
                };
                if let Err(error) = result {
                    tracing::warn!(%error, "could not store the draft");
                }
            })
            .detach();
            if !disposable {
                toast::show(Toast::new("Draft saved"), cx);
            }
        }
        self.finish(cx);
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
        self.finish(cx);
    }

    fn toggle_cc(&mut self, _: &ToggleCcBcc, window: &mut Window, cx: &mut Context<Self>) {
        let empty = self.cc.read(cx).is_empty(cx) && self.bcc.read(cx).is_empty(cx);
        if self.show_cc && !empty {
            // Never hide addresses that will be sent to.
            let cc = self.cc.focus_handle(cx);
            window.focus(&cc, cx);
            return;
        }
        self.show_cc = !self.show_cc;
        let target = if self.show_cc {
            self.cc.focus_handle(cx)
        } else {
            self.to.focus_handle(cx)
        };
        window.focus(&target, cx);
        cx.notify();
    }

    /// `cmd-shift-f`: the next account in sidebar order.
    fn next_from(&mut self, _: &NextFromAccount, _: &mut Window, cx: &mut Context<Self>) {
        let Some(current) = self.from_account() else {
            return;
        };
        let accounts: Vec<AccountId> = self
            .mailbox
            .read(cx)
            .accounts()
            .iter()
            .map(|a| a.id)
            .collect();
        if accounts.len() < 2 {
            return;
        }
        let at = accounts.iter().position(|id| *id == current).unwrap_or(0);
        self.set_from(accounts[(at + 1) % accounts.len()], cx);
    }

    /// Send from another account. The draft moves to that account's Drafts
    /// and the signature is exchanged. Replies and forwards stay with the
    /// account that holds the conversation.
    pub fn set_from(&mut self, account: AccountId, cx: &mut Context<Self>) {
        let Some(old) = self.draft_lenient(cx) else {
            return;
        };
        if old.account_id == account || self.switching_from || self.sending {
            return;
        }
        if old.thread_id.is_some() {
            toast::show(
                Toast::new("A reply is sent from the account that received the conversation"),
                cx,
            );
            return;
        }
        let (old_signature, new_signature) = {
            let mailbox = self.mailbox.read(cx);
            let signature = |id| {
                mailbox
                    .account(id)
                    .map_or_else(String::new, |a| a.signature.clone())
            };
            (signature(old.account_id), signature(account))
        };
        let was_pristine = self.is_disposable(&old);
        self.switching_from = true;
        self.autosave = Task::ready(());
        cx.notify();
        let service = self.service.clone();
        cx.spawn(async move |this, cx| {
            let moved = cx
                .background_spawn(async move {
                    let mut fresh = service.new_draft(account)?;
                    fresh.to = old.to.clone();
                    fresh.cc = old.cc.clone();
                    fresh.bcc = old.bcc.clone();
                    fresh.subject = old.subject.clone();
                    fresh.attachments = old.attachments.clone();
                    fresh.quoted = old.quoted.clone();
                    fresh.body = swap_signature(&old.body, &old_signature, &new_signature);
                    service.save_draft(&fresh)?;
                    if let Err(error) = service.discard_draft(old.account_id, &old.id) {
                        tracing::warn!(%error, "could not remove the draft from the old account");
                    }
                    Ok::<_, romail_core::Error>(fresh)
                })
                .await;
            this.update(cx, |this, cx| {
                this.switching_from = false;
                match moved {
                    Ok(fresh) => {
                        this.body.update(cx, |input, cx| {
                            let caret = input.cursor().min(fresh.body.len());
                            input.set_text(fresh.body.clone(), cx);
                            let caret = if fresh.body.is_char_boundary(caret) {
                                caret
                            } else {
                                0
                            };
                            input.set_selection(caret..caret, cx);
                        });
                        this.pristine = was_pristine.then(|| fresh.clone());
                        this.saved = Some(fresh.clone());
                        this.draft = Some(fresh);
                    }
                    Err(error) => {
                        this.error = Some(format!("Could not switch the account: {error}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// `cmd-shift-o`: continue in a window of its own.
    fn pop_out(&mut self, _: &PopOut, _: &mut Window, cx: &mut Context<Self>) {
        if self.layout == ComposerLayout::Window {
            return;
        }
        let Some(draft) = self.draft_lenient(cx) else {
            return;
        };
        let service = self.service.clone();
        let to_save = draft.clone();
        cx.background_spawn(async move {
            if let Err(error) = service.save_draft(&to_save) {
                tracing::warn!(%error, "could not save the draft");
            }
        })
        .detach();
        open_window(ComposeIntent::Adopt(Box::new(draft)), cx);
        self.finish(cx);
    }

    /// `cmd-shift-e`: make the quoted original part of the editable text.
    fn edit_quote(&mut self, _: &EditQuotedText, window: &mut Window, cx: &mut Context<Self>) {
        let Some(quoted) = self
            .draft
            .as_mut()
            .and_then(|draft| draft.quoted.take())
            .filter(|quoted| !quoted.is_empty())
        else {
            return;
        };
        self.body.update(cx, |input, cx| {
            let caret = input.cursor();
            let merged = inline_quote(input.text(), &quoted);
            input.set_text(merged, cx);
            input.set_selection(caret..caret, cx);
        });
        let body = self.body.focus_handle(cx);
        window.focus(&body, cx);
        self.edited(cx);
        cx.notify();
    }

    // ---- attachments ----

    fn attach(&mut self, _: &AttachFile, _: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                this.update(cx, |this, cx| this.add_attachments(paths, cx))
                    .ok();
            }
        })
        .detach();
    }

    /// Attach files (from the picker or dropped onto the composer). The
    /// files are only described here; the service reads them when sending.
    pub fn add_attachments(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let described = cx
                .background_spawn(async move {
                    paths
                        .iter()
                        .map(|path| attachment_from_path(path))
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| {
                let Some(draft) = this.draft.as_mut() else {
                    return;
                };
                let (ok, failed): (Vec<_>, Vec<_>) = described.into_iter().partition(Result::is_ok);
                let added = merge_attachments(
                    &mut draft.attachments,
                    ok.into_iter().filter_map(Result::ok).collect(),
                );
                let problem = failed.into_iter().find_map(Result::err);
                if added > 0 {
                    this.edited(cx);
                }
                // Set after `edited`, which clears a stale message.
                this.error = problem.or_else(|| {
                    let draft = this.draft.as_ref()?;
                    validate_attachments(draft)
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        if index < draft.attachments.len() {
            draft.attachments.remove(index);
            self.edited(cx);
            cx.notify();
        }
    }

    /// The files attached so far.
    pub fn attachments(&self) -> &[romail_core::DraftAttachment] {
        self.draft
            .as_ref()
            .map_or(&[], |draft| draft.attachments.as_slice())
    }

    // ---- AI ----

    /// Proofread the selection (or the whole body) with the AI engine and
    /// put the result in its place. `cmd-z` in the body brings the original
    /// back; nothing is sent anywhere by this.
    fn ai_rewrite(&mut self, _: &AiRewrite, _: &mut Window, cx: &mut Context<Self>) {
        if self.rewriting {
            return;
        }
        let (range, original) = {
            let input = self.body.read(cx);
            let selection = input.selection();
            if selection.is_empty() {
                (0..input.text().len(), input.text().to_owned())
            } else {
                (selection, input.selected_text().to_owned())
            }
        };
        if original.trim().is_empty() {
            toast::show(Toast::new("Write something to rewrite first"), cx);
            return;
        }
        self.rewriting = true;
        cx.notify();
        let ai = AppState::ai(cx);
        self.rewrite = cx.spawn(async move |this, cx| {
            let request = AiRequest::new(AiTask::Rewrite {
                text: original.clone(),
                style: RewriteStyle::Proofread,
            });
            let stream = cx.background_spawn(async move { ai.start(request) }).await;
            let outcome = match stream {
                Err(error) => Err(error.to_string()),
                Ok(stream) => loop {
                    match stream.events.recv().await {
                        Ok(AiEvent::Done { output }) => {
                            break match output {
                                AiOutput::Text { text } | AiOutput::Draft { body: text, .. } => {
                                    Ok(text)
                                }
                                _ => Err("The assistant returned something unexpected.".into()),
                            };
                        }
                        Ok(AiEvent::Failed { message }) => break Err(message),
                        Ok(AiEvent::Cancelled) | Err(_) => break Err("Rewrite cancelled.".into()),
                        Ok(_) => {}
                    }
                },
            };
            this.update(cx, |this, cx| {
                this.rewriting = false;
                match outcome {
                    Ok(rewritten) => {
                        let unchanged =
                            this.body.read(cx).text().get(range.clone()) == Some(original.as_str());
                        if unchanged {
                            this.body.update(cx, |input, cx| {
                                input.replace_range(range, rewritten.trim_end(), cx);
                            });
                            toast::show(
                                Toast::new(format!(
                                    "Rewritten. {} brings your text back",
                                    display_keys("cmd-z")
                                )),
                                cx,
                            );
                        } else {
                            this.error =
                                Some("The text changed while it was being rewritten.".into());
                        }
                    }
                    Err(message) => this.error = Some(message),
                }
                cx.notify();
            })
            .ok();
        });
    }

    fn ai_cancel(&mut self, _: &AiCancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.rewriting {
            // Dropping the task drops the stream, which cancels the request.
            self.rewrite = Task::ready(());
            self.rewriting = false;
            cx.notify();
        }
    }

    // ---- rendering ----

    fn title(&self) -> &'static str {
        title_for(
            self.draft
                .as_ref()
                .map_or_else(|| self.intent.mode(), |draft| draft.mode),
        )
    }

    fn header_row(theme: &Theme) -> gpui::Div {
        div()
            .flex()
            .items_center()
            .gap(space::S2)
            .px(space::S4)
            .min_h(px(34.))
            .border_b_1()
            .border_color(theme.border)
    }

    fn header_label(label: &'static str, theme: &Theme) -> gpui::Div {
        div()
            .flex_none()
            .w(px(LABEL_WIDTH))
            .text_color(theme.text_faint)
            .child(label)
    }

    fn render_from(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mailbox = self.mailbox.read(cx);
        let current = self.from_account();
        let switchable = self
            .draft
            .as_ref()
            .is_some_and(|draft| draft.thread_id.is_none())
            && mailbox.accounts().len() > 1;
        let selected = current.and_then(|id| mailbox.account(id));
        let mut row = Self::header_row(theme).child(Self::header_label("From", theme));
        if switchable {
            let pills: Vec<AnyElement> = mailbox
                .accounts()
                .iter()
                .map(|account| {
                    let id = account.id;
                    let color = theme.account_tag(account);
                    let active = Some(id) == current;
                    div()
                        .id(("composer-from", id.0 as usize))
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(space::S1_5)
                        .h(px(22.))
                        .px(space::S2)
                        .rounded(radius::MD)
                        .border_1()
                        .border_color(if active { color } else { theme.border })
                        .when(active, |el| el.bg(theme.surface_active))
                        .text_color(if active { theme.text } else { theme.text_muted })
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.surface_hover))
                        .on_click(cx.listener(move |this, _, _, cx| this.set_from(id, cx)))
                        .child(div().size(px(8.)).rounded(radius::FULL).bg(color))
                        .child(account.tag().to_owned())
                        .into_any_element()
                })
                .collect();
            row = row.child(div().flex().flex_wrap().gap(space::S1).children(pills));
        } else if let Some(account) = selected {
            row = row
                .child(
                    div()
                        .size(px(8.))
                        .rounded(radius::FULL)
                        .bg(theme.account_tag(account)),
                )
                .child(div().flex_none().child(account.tag().to_owned()));
        }
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(text::SM)
                .text_color(theme.text_faint)
                .child(selected.map_or_else(String::new, |a| a.email.clone())),
        );
        if self.switching_from {
            row = row.child(
                div()
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .child("Switching…"),
            );
        } else if switchable {
            row = row.child(KeyHint::keys(send::keys::NEXT_FROM).subtle());
        }
        row.into_any_element()
    }

    fn render_form(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = Theme::get(cx).clone();
        let quoted = self
            .draft
            .as_ref()
            .and_then(|draft| draft.quoted.clone())
            .filter(|quoted| !quoted.is_empty());
        let attachments: Vec<AnyElement> = self
            .attachments()
            .iter()
            .enumerate()
            .map(|(index, attachment)| {
                let entity = cx.entity();
                Chip::new(format!(
                    "{}  {}",
                    attachment.filename,
                    format::file_size(attachment.size)
                ))
                .on_remove(("composer-attachment", index), move |_, _, cx| {
                    entity.update(cx, |this, cx| this.remove_attachment(index, cx));
                })
                .into_any_element()
            })
            .collect();
        let total = total_attachment_bytes(self.attachments());
        div()
            .flex()
            .flex_col()
            .min_h_0()
            .text_size(text::BASE)
            .child(self.render_from(&theme, cx))
            .child(
                Self::header_row(&theme)
                    .child(div().flex_1().min_w_0().child(self.to.clone()))
                    .when(!self.show_cc, |el| {
                        el.child(
                            Button::new("composer-cc", "Cc Bcc")
                                .ghost()
                                .small()
                                .tooltip("Show Cc and Bcc", Some(&display_keys("cmd-shift-c")))
                                .action(Box::new(ToggleCcBcc)),
                        )
                    }),
            )
            .when(self.show_cc, |el| {
                el.child(Self::header_row(&theme).child(self.cc.clone()))
                    .child(Self::header_row(&theme).child(self.bcc.clone()))
            })
            .child(
                Self::header_row(&theme)
                    .child(Self::header_label("Subject", &theme))
                    .child(TextField::new(&self.subject).borderless()),
            )
            .child(
                div()
                    .px(space::S4)
                    .py(space::S2)
                    .child(TextField::new(&self.body).borderless()),
            )
            .when_some(quoted, |el, quoted| {
                let (preview, hidden) = quote_preview(&quoted, QUOTE_PREVIEW_LINES);
                el.child(
                    div()
                        .mx(space::S4)
                        .mb(space::S2)
                        .pl(space::S3)
                        .border_l_2()
                        .border_color(theme.border_strong)
                        .text_size(text::SM)
                        .text_color(theme.text_faint)
                        .child(preview)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S2)
                                .pt(space::S1)
                                .when(hidden > 0, |el| {
                                    el.child(format!(
                                        "… {} quoted",
                                        format::count_noun(
                                            hidden as u64,
                                            "more line",
                                            "more lines"
                                        )
                                    ))
                                })
                                .child(
                                    Button::new("composer-edit-quote", "Edit quoted text")
                                        .ghost()
                                        .small()
                                        .key(display_keys(send::keys::EDIT_QUOTE))
                                        .action(Box::new(EditQuotedText)),
                                ),
                        ),
                )
            })
            .when(!attachments.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(space::S1)
                        .px(space::S4)
                        .pb(space::S2)
                        .children(attachments)
                        .child(
                            div()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(format!("{} attached", format::file_size(total))),
                        ),
                )
            })
            .when_some(self.error.clone(), |el, error| {
                el.child(
                    div()
                        .px(space::S4)
                        .pb(space::S2)
                        .text_size(text::SM)
                        .text_color(theme.danger)
                        .child(error),
                )
            })
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = Theme::get(cx).clone();
        let status = if self.rewriting {
            "Rewriting…".to_owned()
        } else {
            match &self.save_state {
                SaveState::Untouched => String::new(),
                SaveState::Unsaved => "Not saved yet".to_owned(),
                SaveState::Saving => "Saving…".to_owned(),
                SaveState::Saved => "Saved to Drafts".to_owned(),
                SaveState::Failed(message) => format!("Not saved: {message}"),
            }
        };
        let failed = matches!(self.save_state, SaveState::Failed(_));
        div()
            .flex()
            .flex_1()
            .items_center()
            .gap(space::S1)
            .child(
                Button::new("composer-discard", "Discard")
                    .ghost()
                    .icon(IconName::Trash)
                    .tooltip(
                        "Discard this draft",
                        Some(&display_keys("cmd-shift-backspace")),
                    )
                    .action(Box::new(DiscardDraft)),
            )
            .child(
                IconButton::new("composer-attach", IconName::Paperclip)
                    .tooltip("Attach files", Some(&display_keys("cmd-shift-a")))
                    .action(Box::new(AttachFile)),
            )
            .child(
                IconButton::new("composer-rewrite", IconName::Sparkles)
                    .tooltip("Proofread with AI", None)
                    .selected(self.rewriting)
                    .action(if self.rewriting {
                        Box::new(AiCancel)
                    } else {
                        Box::new(AiRewrite)
                    }),
            )
            .when(self.layout != ComposerLayout::Window, |el| {
                el.child(
                    IconButton::new("composer-pop-out", IconName::Layers)
                        .tooltip(
                            "Open in a separate window",
                            Some(&display_keys(send::keys::POP_OUT)),
                        )
                        .action(Box::new(PopOut)),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .px(space::S2)
                    .text_size(text::SM)
                    .text_color(if failed {
                        theme.danger
                    } else {
                        theme.text_faint
                    })
                    .child(status),
            )
            .child(
                Button::new(
                    "composer-send",
                    if self.sending { "Sending…" } else { "Send" },
                )
                .primary()
                .icon(IconName::Send)
                .key(display_keys("cmd-enter"))
                .disabled(self.sending || self.switching_from || self.draft.is_none())
                .action(Box::new(Send)),
            )
    }
}

/// The attachment-size problem of a draft, if it has one.
fn validate_attachments(draft: &Draft) -> Option<String> {
    (total_attachment_bytes(&draft.attachments) > draft_ops::MAX_ATTACHMENT_BYTES)
        .then(|| validate_for_send(draft).err())
        .flatten()
        .filter(|message| message.contains("attachments"))
}

impl Render for Composer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let title = self.title();
        let form = self.render_form(cx);
        let footer = self.render_footer(cx);
        let key_context = match self.layout {
            // The window has no shell root; `escape` and friends are bound
            // in the root context.
            ComposerLayout::Window => "Romail Composer Modal",
            ComposerLayout::Modal | ComposerLayout::Inline => context::COMPOSER,
        };
        let drop_tint = theme.accent_subtle;
        let root = div()
            .id(("composer", cx.entity_id()))
            .key_context(key_context)
            .on_action(cx.listener(Self::send))
            .on_action(cx.listener(Self::close))
            .on_action(cx.listener(Self::discard))
            .on_action(cx.listener(Self::toggle_cc))
            .on_action(cx.listener(Self::next_from))
            .on_action(cx.listener(Self::pop_out))
            .on_action(cx.listener(Self::edit_quote))
            .on_action(cx.listener(Self::attach))
            .on_action(cx.listener(Self::ai_rewrite))
            .on_action(cx.listener(Self::ai_cancel))
            .on_action(cx.listener(|this, _: &RemoveLastAttachment, _, cx| {
                let count = this.attachments().len();
                if count > 0 {
                    this.remove_attachment(count - 1, cx);
                }
            }))
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(drop_tint))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add_attachments(paths.paths().to_vec(), cx);
            }));
        match self.layout {
            ComposerLayout::Modal => root.child(
                ModalFrame::new()
                    .title(title)
                    .width(px(700.))
                    // Room for the assistant strip the shell stacks above.
                    .reserve(px(48.))
                    .flush()
                    .child(form)
                    .footer(footer),
            ),
            ComposerLayout::Window => root
                .size_full()
                .flex()
                .flex_col()
                .bg(theme.elevated)
                .text_color(theme.text)
                .font_family(theme.font_ui.clone())
                .text_size(text::BASE)
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(theme.titlebar_height)
                        // Room for the traffic lights.
                        .pl(px(78.))
                        .border_b_1()
                        .border_color(theme.border)
                        .bg(theme.sidebar)
                        .font_weight(FontWeight::SEMIBOLD)
                        .window_control_area(WindowControlArea::Drag)
                        .child(title),
                )
                .child(div().flex_1().min_h_0().overflow_hidden().child(form))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .min_h(px(44.))
                        .px(space::S3)
                        .border_t_1()
                        .border_color(theme.border)
                        .bg(theme.surface_hover)
                        .child(footer),
                ),
            ComposerLayout::Inline => root
                .flex()
                .flex_col()
                .rounded(radius::LG)
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.elevated)
                .text_color(theme.text)
                .font_family(theme.font_ui.clone())
                .text_size(text::BASE)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .h(px(30.))
                        .px(space::S4)
                        .border_b_1()
                        .border_color(theme.border)
                        .text_size(text::SM)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .child(title)
                        .child(KeyHint::keys("escape").subtle()),
                )
                .child(form)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .min_h(px(40.))
                        .px(space::S3)
                        .border_t_1()
                        .border_color(theme.border)
                        .child(footer),
                ),
        }
    }
}

/// Open a composer in its own window. Any number may be open; each saves,
/// sends and closes on its own.
pub fn open_window(intent: ComposeIntent, cx: &mut App) {
    send::init(cx);
    let title = title_for(intent.mode());
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(720.), px(640.)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(13.), px(13.))),
        }),
        window_min_size: Some(size(px(480.), px(380.))),
        ..Default::default()
    };
    let opened = cx.open_window(options, move |window, cx| {
        cx.new(|cx| Composer::with_layout(intent, ComposerLayout::Window, window, cx))
    });
    cx.spawn(async move |cx| {
        if let Err(error) = opened.await {
            tracing::error!(%error, "could not open a composer window");
            cx.update(|cx| {
                toast::show(Toast::error("Could not open a new window"), cx);
            });
        }
    })
    .detach();
}
