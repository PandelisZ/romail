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
//! contact cache ([`recipients::RecipientField`]), subject, a formatted
//! body (bold, italic, underline, strikethrough, inline code, lists,
//! quotes and links; a toolbar and `cmd-b` / `cmd-i` / `cmd-u` and friends;
//! `cmd-shift-u` edits a link; `cmd-shift-t` switches to plain text), the
//! quoted original (below a reply area of a few lines, inside the same
//! scrolling column; a long one is folded to its attribution, `cmd-alt-e`
//! shows it; `cmd-shift-e` makes it editable), send later
//! (`cmd-shift-enter`: presets or a typed time; a scheduled message that is
//! reopened is taken off the schedule while it is edited and put back on it
//! when the composer closes, unless it is sent, rescheduled or unscheduled),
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
//! The body is a `rumomail_core::RichText` document (`Draft::rich`, with
//! `Draft::body` as its plain mirror); a message without formatting is
//! stored and sent as plain text exactly as before.
//!
//! Entry points: [`Composer::new`], [`Composer::inline`], [`open_window`],
//! [`ComposeIntent`], [`send::undo_last_send`].

pub mod draft_ops;
pub mod recipients;
pub mod schedule;
pub mod send;

use crate::format;
use crate::keymap::{
    AiCancel, AiRewrite, AttachFile, Cancel, DiscardDraft, Send, ToggleCcBcc, context, display_keys,
};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::modal::{popover, popover_panel};
use crate::ui::components::scroll;
use crate::ui::components::shortcut_hints::{self, Placement, ShortcutBadge};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::tooltip;
use crate::ui::components::{
    Button, Chip, ContextMenu, Icon, IconButton, IconName, KeyHint, MenuItem, ModalFrame,
};
use crate::ui::text_input::rich::normalize_link;
use crate::ui::text_input::{TextField, TextInput, TextInputEvent, format_keys};
use draft_ops::{
    attachment_from_path, inline_quote, merge_attachments, quote_content, same_content,
    swap_signature, title_for, total_attachment_bytes, validate_for_send,
};
use gpui::{
    Anchor, AnyElement, AnyWindowHandle, App, Bounds, Context, DismissEvent, Entity, EventEmitter,
    ExternalPaths, FocusHandle, Focusable, FontWeight, PathPromptOptions, Role, ScrollHandle,
    SharedString, Subscription, Task, TitlebarOptions, Window, WindowBounds, WindowControlArea,
    WindowOptions, anchored, deferred, div, point, prelude::*, px, size,
};
use recipients::{RecipientEvent, RecipientField};
use rumomail_core::ai::{AiEvent, AiOutput, AiRequest, AiTask, RewriteStyle};
use rumomail_core::identity::Identity;
use rumomail_core::query::AccountScope;
use rumomail_core::quote::{QuoteBlock, split_quote};
use rumomail_core::richtext::{BlockStyle, InlineStyle, RichText};
use rumomail_core::service::{MailService, validate_send_time};
use rumomail_core::{
    AccountId, Address, ComposeMode, Draft, DraftId, MessageId, ThreadKey, Timestamp,
};
use schedule::{Picked, SendLaterPicker};
use send::{
    ChooseFrom, EditLink, EditQuotedText, KeepUnscheduled, PopOut, RemoveLastAttachment, SendLater,
    TogglePlainText, ToggleQuotedText,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Pause in typing after which the draft is saved.
pub const AUTOSAVE_DELAY: Duration = Duration::from_millis(1200);
/// A quoted original longer than this many lines starts folded to its
/// attribution and a "Show quoted text" toggle (display only: it is always
/// sent in full).
pub const QUOTE_FOLD_LINES: usize = 12;
/// Height of the reply area above a quoted original, in lines: room to
/// write, then the quote, not a page of empty space.
pub const REPLY_ROWS: usize = 3;
/// Height of the modal's scrolling column (body and quote), when the
/// window has room for it.
const COLUMN_HEIGHT: f32 = 380.;
/// Tallest the inline composer's scrolling column gets.
const INLINE_COLUMN_MAX: f32 = 320.;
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
    /// A new message with fields filled in (`mailto:` and `rumomail://compose`
    /// links, "write to this person").
    Prefilled {
        account: AccountId,
        to: Vec<Address>,
        cc: Vec<Address>,
        /// `mailto:?bcc=` (A3).
        bcc: Vec<Address>,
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

/// What the composer shows of a quoted original ([`Composer::quote_view`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuoteView {
    /// A reply's attribution or a forward's header.
    pub head: Vec<String>,
    pub body: QuoteBody,
    /// Lines of the quoted text below the head.
    pub lines: usize,
    /// Longer than [`QUOTE_FOLD_LINES`]: it has a show / hide toggle.
    pub long: bool,
    /// Folded to the head and the toggle.
    pub collapsed: bool,
}

/// The quoted text as shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuoteBody {
    /// Folded away.
    Hidden,
    /// Plain-text mode: the lines as sent, `> ` in front of each.
    Plain(String),
    /// Formatted: paragraphs behind a rule, no `>` markers.
    Rich(Vec<QuoteBlock>),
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

/// What [`prepare_draft`] found.
struct Prepared {
    draft: Draft,
    /// The draft was created by this call (an untouched one is removed
    /// again on close).
    created: bool,
    /// The draft was waiting to be sent at this time. It has been taken off
    /// the schedule so it cannot leave half-edited.
    scheduled: Option<Timestamp>,
}

/// Take `draft` off the send-later schedule if it is on it, and say when it
/// was due.
fn unschedule(
    service: &dyn MailService,
    draft: &Draft,
) -> rumomail_core::Result<Option<Timestamp>> {
    let Some(entry) = service
        .list_scheduled(AccountScope::One(draft.account_id))?
        .into_iter()
        .find(|entry| entry.draft_id == draft.id)
    else {
        return Ok(None);
    };
    Ok(service
        .cancel_scheduled_send(draft.account_id, &draft.id)?
        .then_some(entry.send_at))
}

/// What becomes of the draft when the composer closes without sending.
/// Blocking; call on the background executor.
fn store_on_close(
    service: &dyn MailService,
    draft: &Draft,
    disposable: bool,
    reschedule: Option<Timestamp>,
) {
    let result = match reschedule {
        _ if disposable => service.discard_draft(draft.account_id, &draft.id),
        Some(at) => service
            .schedule_send(draft, at)
            .map(|_| ())
            .or_else(|error| {
                // Never lose the text because it could not be scheduled again.
                tracing::warn!(%error, "could not put the message back on the schedule");
                service.save_draft(draft)
            }),
        None => service.save_draft(draft),
    };
    if let Err(error) = result {
        tracing::warn!(%error, "could not store the draft");
    }
}

/// Create (or load) the draft for an intent. Blocking; call on the
/// background executor.
fn prepare_draft(
    service: &dyn MailService,
    intent: &ComposeIntent,
) -> rumomail_core::Result<Prepared> {
    let (draft, created) = prepare_content(service, intent)?;
    // Only a draft that existed before can be on the schedule.
    let scheduled = if created {
        None
    } else {
        unschedule(service, &draft)?
    };
    Ok(Prepared {
        draft,
        created,
        scheduled,
    })
}

fn prepare_content(
    service: &dyn MailService,
    intent: &ComposeIntent,
) -> rumomail_core::Result<(Draft, bool)> {
    let respond = |thread: &ThreadKey, message: Option<&MessageId>, mode: ComposeMode| {
        // Loading the thread also makes sure the body to quote is cached.
        let detail = service.load_thread(thread)?;
        let message = match message {
            Some(id) => id.clone(),
            None => detail
                .messages
                .last()
                .map(|m| m.message.id.clone())
                .ok_or_else(|| rumomail_core::Error::not_found("the thread has no messages"))?,
        };
        // Screenshots of a reply to real mail: the corpus `.eml` the reader
        // shows in place of the message (`RUMOMAIL_READER_SAMPLE`) is what
        // gets quoted.
        #[cfg(feature = "screenshot")]
        if let Ok(path) = rumomail_core::config::env::var_result("RUMOMAIL_READER_SAMPLE")
            && path.ends_with(".eml")
            && let Some(body) = crate::ui::reader::sample::eml_message_body(&path)
        {
            service
                .store()
                .put_body(thread.account_id, &message, &body)?;
        }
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
            .ok_or_else(|| rumomail_core::Error::not_found("that draft no longer exists")),
        ComposeIntent::Prefilled {
            account,
            to,
            cc,
            bcc,
            subject,
            body,
        } => {
            let mut draft = service.new_draft(*account)?;
            draft.to = to.clone();
            draft.cc = cc.clone();
            draft.bcc = bcc.clone();
            draft.subject = subject.clone();
            // `new_draft` put the signature in the body; keep it below.
            draft.body = format!("{body}{}", draft.body);
            service.save_draft(&draft)?;
            Ok((draft, false))
        }
        ComposeIntent::Adopt(draft) => Ok(((**draft).clone(), false)),
    }
}

/// The link popover: one field for the target.
struct LinkEditor {
    input: Entity<TextInput>,
    /// The caret was in a link when it opened (so it can be removed).
    had_link: bool,
    problem: Option<String>,
    _subscription: Subscription,
}

/// One formatting button: how it looks and what it is called.
struct FormatControl<'a> {
    id: &'static str,
    /// Drawn the way the formatting looks.
    glyph: gpui::Div,
    label: &'static str,
    keys: &'a str,
    /// Where its shortcut badge goes: the buttons are too narrow for their
    /// badges side by side, so every other one shows it above.
    badge: Placement,
}

/// What the format toolbar reflects: the formatting at the caret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatState {
    pub formatting: bool,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub code: bool,
    pub link: bool,
    pub block: BlockStyle,
}

impl FormatState {
    fn read(input: &TextInput) -> Self {
        FormatState {
            formatting: input.formatting_enabled(),
            bold: input.inline_active(InlineStyle::Bold),
            italic: input.inline_active(InlineStyle::Italic),
            underline: input.inline_active(InlineStyle::Underline),
            strikethrough: input.inline_active(InlineStyle::Strikethrough),
            code: input.inline_active(InlineStyle::Code),
            link: input.link_at_selection().is_some(),
            block: input.block_active(),
        }
    }

    fn inline(&self, style: InlineStyle) -> bool {
        match style {
            InlineStyle::Bold => self.bold,
            InlineStyle::Italic => self.italic,
            InlineStyle::Underline => self.underline,
            InlineStyle::Strikethrough => self.strikethrough,
            InlineStyle::Code => self.code,
        }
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
    /// The scrolling column with the body, the quoted original and the
    /// attachments (the header, toolbar and footer stay put).
    body_scroll: ScrollHandle,
    /// A long quoted original is shown in full.
    quote_expanded: bool,
    show_cc: bool,
    sending: bool,
    switching_from: bool,
    /// The From picker (`cmd-shift-f`), while it is open.
    from_menu: Option<(Entity<ContextMenu>, Subscription)>,
    /// Where the From row was drawn (the picker opens under it).
    from_bounds: std::rc::Rc<std::cell::Cell<Option<Bounds<gpui::Pixels>>>>,
    rewriting: bool,
    /// The time a reopened scheduled message was due. While it is being
    /// edited it is off the schedule; closing puts it back.
    was_scheduled: Option<Timestamp>,
    /// What an AI draft left to fill in ("[by when]"); asked about once
    /// before the message goes out with it.
    blanks: Vec<String>,
    /// The send-later popover, while it is open.
    send_later: Option<(Entity<SendLaterPicker>, Vec<Subscription>)>,
    /// The link popover, while it is open.
    link: Option<LinkEditor>,
    /// What the format toolbar shows as switched on.
    format: FormatState,
    /// An inline reply starts with its recipients summarised in one row.
    header_collapsed: bool,
    /// The title the window was last given.
    window_title: SharedString,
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
        let subject = cx.new(|cx| TextInput::single_line(window, cx).labelled("Subject"));
        // The body grows with its text inside the scrolling column; a reply
        // or forward starts with a few lines above the quoted original.
        let rows = match intent.mode() {
            ComposeMode::Reply | ComposeMode::ReplyAll | ComposeMode::Forward => REPLY_ROWS,
            ComposeMode::New => Self::new_message_rows(layout),
        };
        let body_scroll = ScrollHandle::new();
        let body = cx.new(|cx| {
            TextInput::multi_line(window, cx)
                .rich_text()
                .placeholder("Write your message…")
                .labelled("Message")
                .min_rows(rows)
                .scroll_within(&body_scroll)
        });
        let format = FormatState::read(body.read(cx));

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
        // The toolbar follows the caret; only a real change re-renders.
        subscriptions.push(cx.observe(&body, |this, body, cx| {
            let format = FormatState::read(body.read(cx));
            if format != this.format {
                this.format = format;
                cx.notify();
            }
        }));
        // Dropped without being closed (another overlay replaced the modal,
        // the window was closed with the mouse): still keep what was written.
        subscriptions.push(cx.on_release(|this, cx| this.persist_on_release(cx)));
        // A window of its own: hold ⌘ there to see the shortcuts.
        if layout == ComposerLayout::Window {
            subscriptions.push(cx.observe_window_activation(window, |_, window, cx| {
                shortcut_hints::window_activation_changed(window, cx);
            }));
        }

        let background = (service.clone(), intent.clone());
        cx.spawn_in(window, async move |this, cx| {
            let prepared = cx
                .background_spawn(
                    async move { prepare_draft(background.0.as_ref(), &background.1) },
                )
                .await;
            this.update_in(cx, |this, window, cx| match prepared {
                Ok(prepared) => this.fill_from(prepared, window, cx),
                Err(error) => {
                    this.error = Some(format!("Could not start the draft: {error}"));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();

        let header_collapsed = layout == ComposerLayout::Inline
            && matches!(intent.mode(), ComposeMode::Reply | ComposeMode::ReplyAll);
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
            body_scroll,
            quote_expanded: false,
            show_cc: false,
            sending: false,
            switching_from: false,
            from_menu: None,
            from_bounds: Default::default(),
            rewriting: false,
            was_scheduled: None,
            blanks: Vec::new(),
            send_later: None,
            link: None,
            format,
            header_collapsed,
            window_title: SharedString::default(),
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

    fn fill_from(&mut self, prepared: Prepared, window: &mut Window, cx: &mut Context<Self>) {
        let Prepared {
            draft,
            created,
            scheduled,
        } = prepared;
        // A popped-out composer inherits the time from the one it replaces.
        self.was_scheduled = scheduled.or_else(|| send::take_schedule(&draft.id, cx));
        self.to
            .update(cx, |field, cx| field.set_addresses(&draft.to, cx));
        self.cc
            .update(cx, |field, cx| field.set_addresses(&draft.cc, cx));
        self.bcc
            .update(cx, |field, cx| field.set_addresses(&draft.bcc, cx));
        self.subject
            .update(cx, |input, cx| input.set_text(draft.subject.clone(), cx));
        let quoting = draft.quoted.as_deref().is_some_and(|q| !q.is_empty());
        let rows = if quoting {
            REPLY_ROWS
        } else {
            Self::new_message_rows(self.layout)
        };
        self.body.update(cx, |input, cx| {
            match &draft.rich {
                Some(document) => input.load_document(document, cx),
                None => input.load_document(&RichText::from_plain(&draft.body), cx),
            }
            input.set_min_rows(rows, cx);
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

    /// Height of the body of a message without a quote, in lines: about
    /// the scrolling column of the layout.
    fn new_message_rows(layout: ComposerLayout) -> usize {
        match layout {
            ComposerLayout::Modal => 14,
            ComposerLayout::Window => 14,
            ComposerLayout::Inline => 5,
        }
    }

    // ---- reading ----

    /// The scrolling column holding the body and the quoted original.
    pub fn body_scroll(&self) -> &ScrollHandle {
        &self.body_scroll
    }
    /// Whether the quoted original is long enough to be folded.
    pub fn quote_is_long(&self) -> bool {
        self.draft
            .as_ref()
            .and_then(|draft| {
                let quoted = draft.quoted.as_deref().filter(|q| !q.is_empty())?;
                Some(
                    split_quote(quoted, draft.mode == ComposeMode::Forward).lines
                        > QUOTE_FOLD_LINES,
                )
            })
            .unwrap_or(false)
    }
    /// Whether the quoted original is folded to its attribution.
    pub fn quote_collapsed(&self) -> bool {
        self.quote_is_long() && !self.quote_expanded
    }

    /// What the quote block under the body shows, `None` without a quote.
    pub fn quote_view(&self, cx: &App) -> Option<QuoteView> {
        let draft = self.draft.as_ref()?;
        let quoted = draft.quoted.as_deref().filter(|q| !q.is_empty())?;
        let parts = split_quote(quoted, draft.mode == ComposeMode::Forward);
        let long = parts.lines > QUOTE_FOLD_LINES;
        let collapsed = long && !self.quote_expanded;
        let body = if collapsed {
            QuoteBody::Hidden
        } else if self.is_plain_text(cx) {
            // Exactly the lines the text part carries.
            let lines: Vec<&str> = quoted
                .trim_end()
                .lines()
                .skip_while(|line| !line.starts_with('>') && draft.mode != ComposeMode::Forward)
                .collect();
            let text = if draft.mode == ComposeMode::Forward {
                lines[parts.head.len().min(lines.len())..].join("\n")
            } else {
                lines.join("\n")
            };
            QuoteBody::Plain(text.trim_start_matches('\n').to_owned())
        } else {
            QuoteBody::Rich(parts.blocks)
        };
        Some(QuoteView {
            head: parts.head,
            body,
            lines: parts.lines,
            long,
            collapsed,
        })
    }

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

    /// The identity the message is sent as: the draft's chosen From when it
    /// is still one of its account's identities, else the account default.
    pub fn from_identity(&self, cx: &App) -> Option<Identity> {
        let draft = self.draft.as_ref()?;
        let mailbox = self.mailbox.read(cx);
        draft
            .from
            .as_ref()
            .and_then(|from| {
                mailbox
                    .identities_of(draft.account_id)
                    .find(|i| i.email.eq_ignore_ascii_case(from.email.trim()))
            })
            .or_else(|| mailbox.default_identity(draft.account_id))
            .cloned()
    }

    /// The From picker, while it is open.
    pub fn from_menu(&self) -> Option<&Entity<ContextMenu>> {
        self.from_menu.as_ref().map(|(menu, _)| menu)
    }

    /// The draft with everything the fields hold that is usable: text that
    /// is not an address is left out. `None` until the draft exists.
    pub fn draft_lenient(&self, cx: &App) -> Option<Draft> {
        let mut draft = self.draft.clone()?;
        draft.to = self.to.read(cx).resolve(cx).0;
        draft.cc = self.cc.read(cx).resolve(cx).0;
        draft.bcc = self.bcc.read(cx).resolve(cx).0;
        draft.subject = self.subject.read(cx).text().to_owned();
        let body = self.body.read(cx);
        if body.formatting_enabled() {
            // Keeps `body` as the plain mirror and drops a document that
            // has no formatting.
            draft.set_rich(body.document());
        } else {
            draft.body = body.text().to_owned();
            draft.rich = None;
        }
        Some(draft)
    }

    /// What the title bar says: the subject once there is one (a reopened
    /// draft is not a "New message"), otherwise the kind of message.
    pub fn title(&self, cx: &App) -> String {
        match self.draft_lenient(cx) {
            Some(draft) => draft.title(),
            None => title_for(self.intent.mode()).to_owned(),
        }
    }

    /// The formatting at the caret, as the toolbar shows it.
    pub fn format_state(&self) -> FormatState {
        self.format
    }
    /// The time a reopened scheduled message goes back on the schedule for
    /// when the composer closes.
    pub fn scheduled_for(&self) -> Option<Timestamp> {
        self.was_scheduled
    }
    /// The send-later popover, while it is open.
    pub fn send_later_picker(&self) -> Option<&Entity<SendLaterPicker>> {
        self.send_later.as_ref().map(|(picker, _)| picker)
    }
    /// The link popover's field, while it is open.
    pub fn link_input(&self) -> Option<&Entity<TextInput>> {
        self.link.as_ref().map(|link| &link.input)
    }
    /// Whether an inline reply still shows its recipients as one row.
    pub fn header_collapsed(&self) -> bool {
        self.header_collapsed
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
        let reschedule = self.reschedule_time();
        if !disposable
            && reschedule.is_none()
            && self
                .saved
                .as_ref()
                .is_some_and(|saved| same_content(saved, &draft))
        {
            return;
        }
        let service = self.service.clone();
        cx.background_spawn(async move {
            store_on_close(service.as_ref(), &draft, disposable, reschedule);
        })
        .detach();
    }

    /// The time to put a reopened scheduled message back on the schedule
    /// for, if that time can still be met.
    fn reschedule_time(&self) -> Option<Timestamp> {
        self.was_scheduled
            .filter(|at| validate_send_time(*at, Timestamp::now()).is_ok())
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
        if let Some(draft) = self.sendable_draft(cx) {
            self.dispatch(draft, None, cx);
        }
    }

    /// The draft if it can be sent now; otherwise the reason is shown.
    fn sendable_draft(&mut self, cx: &mut Context<Self>) -> Option<Draft> {
        if self.sending || self.switching_from {
            return None;
        }
        // Text still in a recipient input counts.
        for field in [&self.to, &self.cc, &self.bcc] {
            field.update(cx, |field, cx| {
                field.commit_pending(cx);
            });
        }
        match self
            .current_draft(cx)
            .and_then(|draft| validate_for_send(&draft).map(|()| draft))
        {
            Ok(draft) => {
                let body = self.body.read(cx).text();
                let blanks = std::mem::take(&mut self.blanks);
                if let Some(blank) = blanks.into_iter().find(|blank| body.contains(blank)) {
                    self.error = Some(format!("Still to fill in: {blank}. Send again to send it."));
                    cx.notify();
                    return None;
                }
                Some(draft)
            }
            Err(message) => {
                self.error = Some(message);
                cx.notify();
                None
            }
        }
    }

    /// An AI draft was written into the body with these blanks in it.
    pub fn expect_filled(&mut self, blanks: Vec<String>) {
        self.blanks = blanks;
    }

    /// Queue the message: now (with the undo window) or for `at`.
    fn dispatch(&mut self, draft: Draft, at: Option<Timestamp>, cx: &mut Context<Self>) {
        self.sending = true;
        self.error = None;
        self.autosave = Task::ready(());
        cx.notify();
        let service = self.service.clone();
        // A reply or forward goes into the activity log once it is queued.
        let answered = draft.thread_id.clone().map(|thread| {
            let subject = draft.subject.trim_start().to_ascii_lowercase();
            let kind = if subject.starts_with("fwd:") || subject.starts_with("fw:") {
                rumomail_core::learn::ActivityKind::Forwarded
            } else {
                rumomail_core::learn::ActivityKind::Replied
            };
            let mut note = rumomail_core::learn::ActivityNote::new(
                kind,
                crate::ui::learn::source(cx),
                vec![rumomail_core::ThreadKey::new(draft.account_id, thread)],
            );
            if let Some(message) = draft.in_reply_to_message.clone() {
                note = note.message(message);
            }
            note
        });
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    match at {
                        Some(at) => service.schedule_send(&draft, at),
                        None => service.send_draft(&draft),
                    }
                })
                .await;
            if result.is_ok()
                && let Some(note) = answered
            {
                cx.update(|cx| crate::ui::learn::note(note, cx));
            }
            this.update(cx, |this, cx| {
                this.sending = false;
                match (result, at) {
                    (Ok(receipt), None) => {
                        this.was_scheduled = None;
                        send::sent(receipt, cx);
                        this.finish(cx);
                    }
                    (Ok(receipt), Some(_)) => {
                        this.was_scheduled = None;
                        send::scheduled(receipt.sends_at, cx);
                        this.finish(cx);
                    }
                    (Err(error), None) => this.error = Some(format!("Could not send: {error}")),
                    (Err(error), Some(_)) => {
                        this.error = Some(format!("Could not schedule the message: {error}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- send later ----

    /// `cmd-shift-enter`: open the picker (only for a message that could be
    /// sent as it is).
    fn send_later(&mut self, _: &SendLater, window: &mut Window, cx: &mut Context<Self>) {
        if self.send_later.is_some() || self.sendable_draft(cx).is_none() {
            return;
        }
        let picker = cx.new(|cx| SendLaterPicker::new(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&picker, window, |this, _, picked: &Picked, window, cx| {
                this.schedule_at(picked.0, window, cx);
            }),
            cx.subscribe_in(&picker, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_send_later(window, cx);
            }),
        ];
        window.focus(&picker.focus_handle(cx), cx);
        self.send_later = Some((picker, subscriptions));
        cx.notify();
    }

    fn close_send_later(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.send_later.take().is_some() {
            let body = self.body.focus_handle(cx);
            window.focus(&body, cx);
            cx.notify();
        }
    }

    /// Put the message on the schedule for `at` and close.
    pub fn schedule_at(&mut self, at: Timestamp, window: &mut Window, cx: &mut Context<Self>) {
        self.close_send_later(window, cx);
        if let Err(error) = validate_send_time(at, Timestamp::now()) {
            self.error = Some(error.to_string());
            cx.notify();
            return;
        }
        if let Some(draft) = self.sendable_draft(cx) {
            self.dispatch(draft, Some(at), cx);
        }
    }

    /// A reopened scheduled message stays a plain draft from now on.
    fn keep_unscheduled(&mut self, _: &KeepUnscheduled, _: &mut Window, cx: &mut Context<Self>) {
        if self.was_scheduled.take().is_some() {
            toast::show(Toast::new("Taken off the schedule. It stays in Drafts"), cx);
            cx.notify();
        }
    }

    // ---- formatting ----

    fn focus_body(&self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.body.focus_handle(cx);
        window.focus(&body, cx);
    }

    /// `cmd-shift-t`: formatted or plain text. Switching to plain text
    /// turns the formatting into characters (`- item`, `> quote`).
    fn toggle_plain_text(&mut self, _: &TogglePlainText, _: &mut Window, cx: &mut Context<Self>) {
        self.link = None;
        self.body.update(cx, |input, cx| {
            let enabled = input.formatting_enabled();
            input.set_formatting_enabled(!enabled, cx);
        });
        self.edited(cx);
    }

    /// Whether the body is in plain-text mode.
    pub fn is_plain_text(&self, cx: &App) -> bool {
        !self.body.read(cx).formatting_enabled()
    }

    /// `cmd-shift-u`: open the link popover for the link at the caret, the
    /// selection, or a new link.
    fn edit_link(&mut self, _: &EditLink, window: &mut Window, cx: &mut Context<Self>) {
        if !self.body.read(cx).formatting_enabled() {
            toast::show(
                Toast::new(format!(
                    "Links need formatting. {} switches plain text off",
                    display_keys(send::keys::PLAIN_TEXT)
                )),
                cx,
            );
            return;
        }
        let existing = self
            .body
            .read(cx)
            .link_at_selection()
            .map(|(_, target)| target);
        let had_link = existing.is_some();
        let input = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder("https://… or name@example.com")
                .labelled("Link address")
                .with_text(existing.unwrap_or_default())
        });
        input.update(cx, |input, cx| input.select_all_text(cx));
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this, _, event: &TextInputEvent, window, cx| match event {
                TextInputEvent::Submitted => this.commit_link(window, cx),
                TextInputEvent::Changed => {
                    if let Some(link) = this.link.as_mut()
                        && link.problem.take().is_some()
                    {
                        cx.notify();
                    }
                }
                _ => {}
            },
        );
        window.focus(&input.focus_handle(cx), cx);
        self.link = Some(LinkEditor {
            input,
            had_link,
            problem: None,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// `enter` in the link popover: set the link, or remove it when the
    /// field was emptied.
    fn commit_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(link) = self.link.as_mut() else {
            return;
        };
        let typed = link.input.read(cx).text().trim().to_owned();
        if typed.is_empty() {
            if link.had_link {
                self.body.update(cx, |input, cx| input.apply_link(None, cx));
            }
        } else {
            match normalize_link(&typed) {
                Some(target) => self
                    .body
                    .update(cx, |input, cx| input.apply_link(Some(&target), cx)),
                None => {
                    link.problem = Some(
                        "A link can point to a web address (https://…) or a mail address.".into(),
                    );
                    cx.notify();
                    return;
                }
            }
        }
        self.close_link(window, cx);
    }

    fn remove_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.body.update(cx, |input, cx| input.apply_link(None, cx));
        self.close_link(window, cx);
    }

    fn close_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.link.take().is_some() {
            self.focus_body(window, cx);
            cx.notify();
        }
    }

    /// `escape`: keep the draft (unless nothing was written) and close.
    fn close(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        // `escape` first closes a popover.
        if self.link.is_some() {
            self.close_link(window, cx);
            return;
        }
        if self.send_later.is_some() {
            self.close_send_later(window, cx);
            return;
        }
        if let Some(draft) = self.draft_lenient(cx) {
            let service = self.service.clone();
            let disposable = self.is_disposable(&draft);
            let reschedule = self.reschedule_time();
            cx.background_spawn(async move {
                store_on_close(service.as_ref(), &draft, disposable, reschedule);
            })
            .detach();
            let message = match (disposable, reschedule, self.was_scheduled) {
                (true, _, _) => None,
                (false, Some(at), _) => Some(Toast::new(format!(
                    "Still scheduled: will be sent {}",
                    schedule::describe(at, schedule::local_clock())
                ))),
                (false, None, Some(_)) => Some(Toast::warning(
                    "Its scheduled time has passed. The message is kept in Drafts",
                )),
                (false, None, None) => Some(Toast::new("Draft saved")),
            };
            if let Some(message) = message {
                toast::show(message, cx);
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
        if self.header_collapsed {
            // An inline reply first shows its header fields.
            self.expand_header(window, cx);
            return;
        }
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

    /// Show From, To, Cc/Bcc and Subject of an inline reply.
    pub fn expand_header(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.header_collapsed = false;
        let to = self.to.focus_handle(cx);
        window.focus(&to, cx);
        cx.notify();
    }

    /// `cmd-shift-f` (or a click on the From row): the From picker, every
    /// identity of every account, grouped by account, the current one
    /// highlighted. `up`/`down`, `enter`, `escape`.
    fn choose_from(&mut self, _: &ChooseFrom, window: &mut Window, cx: &mut Context<Self>) {
        self.open_from_menu(window, cx);
    }

    pub fn open_from_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.draft.is_none() || self.switching_from || self.sending {
            return;
        }
        let current = self.from_identity(cx);
        let mailbox = self.mailbox.read(cx);
        let several = mailbox.accounts().len() > 1;
        let groups: Vec<(String, Vec<(Identity, String)>)> = mailbox
            .accounts()
            .iter()
            .map(|account| {
                let items = mailbox
                    .identities_of(account.id)
                    .map(|identity| {
                        let name = identity.display_name(Some(account)).to_owned();
                        (identity.clone(), name)
                    })
                    .collect();
                (account.tag().to_owned(), items)
            })
            .collect();
        if groups.iter().map(|(_, items)| items.len()).sum::<usize>() < 2 {
            toast::show(Toast::new("There is only one address to send from"), cx);
            return;
        }
        let position = self
            .from_bounds
            .get()
            .map(|b| point(b.left() + px(LABEL_WIDTH), b.bottom()))
            .unwrap_or_default();
        let entity = cx.entity().downgrade();
        let menu = ContextMenu::build(position, window, cx, move |mut menu| {
            for (ix, (tag, items)) in groups.into_iter().enumerate() {
                if items.is_empty() {
                    continue;
                }
                if ix > 0 {
                    menu = menu.separator();
                }
                if several {
                    menu = menu.header(tag);
                }
                for (identity, name) in items {
                    let checked = current.as_ref().is_some_and(|c| {
                        c.account_id == identity.account_id && c.email == identity.email
                    });
                    let label = if name.is_empty() {
                        identity.email.clone()
                    } else {
                        name
                    };
                    let detail = if label == identity.email {
                        None
                    } else {
                        Some(identity.email.clone())
                    };
                    let entity = entity.clone();
                    let mut item = MenuItem::new(label)
                        .checked(checked)
                        .disabled(!identity.verified)
                        .on_select(move |_, cx| {
                            let identity = identity.clone();
                            entity
                                .update(cx, |this, cx| this.set_identity(identity, cx))
                                .ok();
                        });
                    if let Some(detail) = detail {
                        item = item.detail(detail);
                    }
                    menu = menu.item(item);
                }
            }
            menu
        });
        let subscription = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.from_menu = None;
            cx.notify();
        });
        self.from_menu = Some((menu, subscription));
        cx.notify();
    }

    /// Send from the default identity of another account (see
    /// [`Composer::set_identity`]).
    pub fn set_from(&mut self, account: AccountId, cx: &mut Context<Self>) {
        let Some(identity) = self.mailbox.read(cx).default_identity(account).cloned() else {
            return;
        };
        self.set_identity(identity, cx);
    }

    /// Send as `identity`. Within the account only the From (and Reply-To)
    /// change; another account's identity moves the draft to that
    /// account's Drafts, replies and forwards too (they keep their
    /// In-Reply-To and References, so the recipients' mail still threads
    /// them; the conversation in the old account does not get the reply).
    /// The signature is exchanged either way.
    pub fn set_identity(&mut self, identity: Identity, cx: &mut Context<Self>) {
        let Some(mut old) = self.draft_lenient(cx) else {
            return;
        };
        if self.switching_from || self.sending {
            return;
        }
        let current = self.from_identity(cx);
        if current
            .as_ref()
            .is_some_and(|c| c.account_id == identity.account_id && c.email == identity.email)
            && old.from.is_some()
        {
            return;
        }
        // The signature is exchanged in the editor's own text (which has no
        // list or quote markers), so the formatting around it survives.
        old.body = self.body.read(cx).text().to_owned();
        let (old_signature, new_signature, from) = {
            let mailbox = self.mailbox.read(cx);
            let signature = |identity: Option<&Identity>, account: AccountId| {
                let account_signature = mailbox
                    .account(account)
                    .map_or_else(String::new, |a| a.signature.clone());
                match identity {
                    Some(identity) => identity.signature_or(&account_signature).to_owned(),
                    None => account_signature,
                }
            };
            (
                signature(current.as_ref(), old.account_id),
                signature(Some(&identity), identity.account_id),
                identity.from_address(mailbox.account(identity.account_id)),
            )
        };
        let reply_to = identity.reply_to_address();
        if identity.account_id == old.account_id {
            let body = swap_signature(&old.body, &old_signature, &new_signature);
            if let Some(draft) = self.draft.as_mut() {
                draft.set_identity(Some(from), reply_to);
            }
            if body != old.body {
                self.body.update(cx, |input, cx| {
                    let caret = input.cursor().min(body.len());
                    input.set_text(body.clone(), cx);
                    let caret = if body.is_char_boundary(caret) {
                        caret
                    } else {
                        0
                    };
                    input.set_selection(caret..caret, cx);
                });
            }
            self.edited(cx);
            cx.notify();
            return;
        }
        let account = identity.account_id;
        let was_pristine = self.is_disposable(&old);
        self.switching_from = true;
        self.autosave = Task::ready(());
        cx.notify();
        let service = self.service.clone();
        cx.spawn(async move |this, cx| {
            let moved = cx
                .background_spawn(async move {
                    let mut fresh = service.new_draft(account)?;
                    fresh.mode = old.mode;
                    fresh.in_reply_to = old.in_reply_to.clone();
                    fresh.references = old.references.clone();
                    fresh.to = old.to.clone();
                    fresh.cc = old.cc.clone();
                    fresh.bcc = old.bcc.clone();
                    fresh.subject = old.subject.clone();
                    fresh.attachments = old.attachments.clone();
                    fresh.quoted = old.quoted.clone();
                    fresh.body = swap_signature(&old.body, &old_signature, &new_signature);
                    fresh.set_identity(Some(from), reply_to);
                    service.save_draft(&fresh)?;
                    if let Err(error) = service.discard_draft(old.account_id, &old.id) {
                        tracing::warn!(%error, "could not remove the draft from the old account");
                    }
                    Ok::<_, rumomail_core::Error>(fresh)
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
                        this.draft = Some(fresh.clone());
                        // What is stored is the plain text; formatting that
                        // was kept is saved by the next autosave.
                        let current = this.draft_lenient(cx).unwrap_or(fresh.clone());
                        this.pristine = was_pristine.then(|| current.clone());
                        this.saved = Some(if same_content(&current, &fresh) {
                            current
                        } else {
                            fresh
                        });
                        this.edited(cx);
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
        if let Some(at) = self.was_scheduled.take() {
            send::hand_over_schedule(draft.id.clone(), at, cx);
        }
        open_window(ComposeIntent::Adopt(Box::new(draft)), cx);
        self.finish(cx);
    }

    /// `cmd-alt-e` or the "Show quoted text" button: unfold or fold a long
    /// quoted original. Only what is shown changes.
    fn toggle_quote(&mut self, _: &ToggleQuotedText, _: &mut Window, cx: &mut Context<Self>) {
        if self.quote_is_long() {
            self.quote_expanded = !self.quote_expanded;
            cx.notify();
        }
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
            let kept = input.text().trim_end().len();
            let caret = input.cursor().min(kept);
            if input.formatting_enabled() {
                // The quote becomes real quote lines below the text.
                let end = input.text().len();
                input.set_selection(kept..end, cx);
                input.insert_formatted(quote_content(&quoted), cx);
            } else {
                let merged = inline_quote(input.text(), &quoted);
                input.set_text(merged, cx);
            }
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
    pub fn attachments(&self) -> &[rumomail_core::DraftAttachment] {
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

    /// One toolbar button. `glyph` is drawn the way the formatting looks.
    fn format_button(
        &self,
        control: FormatControl,
        on: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
        apply: impl Fn(&mut TextInput, &mut Context<TextInput>) + 'static,
    ) -> AnyElement {
        let FormatControl {
            id,
            glyph,
            label,
            keys,
            badge,
        } = control;
        let shortcut = display_keys(keys);
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .aria_keyshortcuts(shortcut.clone())
            .aria_selected(on)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .h(px(22.))
            .min_w(px(24.))
            .px(space::S1)
            .rounded(radius::MD)
            .text_size(text::SM)
            .text_color(if on { theme.text } else { theme.text_muted })
            .when(on, |el| el.bg(theme.accent_subtle))
            .cursor_pointer()
            .hover(|style| style.bg(theme.surface_hover))
            .active(|style| style.bg(theme.surface_active))
            .tooltip(tooltip::text(label, Some(&shortcut)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.body.update(cx, |input, cx| apply(input, cx));
                this.focus_body(window, cx);
            }))
            .child(glyph)
            .child(ShortcutBadge::new(id, shortcut, badge))
            .into_any_element()
    }

    /// The format toolbar: character styles, blocks, link, plain-text mode.
    fn render_toolbar(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let format = self.format;
        let separator = || {
            div()
                .flex_none()
                .w(px(1.))
                .h(px(14.))
                .mx(space::S1)
                .bg(theme.border)
        };
        let mut row = div()
            .id("composer-format")
            .role(Role::Toolbar)
            .aria_label("Formatting")
            .flex()
            .flex_none()
            .items_center()
            .gap(space::S0_5)
            .px(space::S3)
            .min_h(px(30.))
            .border_b_1()
            .border_color(theme.border);
        if format.formatting {
            let inline: [(&'static str, gpui::Div, &'static str, &str, InlineStyle); 5] = [
                (
                    "composer-bold",
                    div().font_weight(FontWeight::BOLD).child("B"),
                    "Bold",
                    format_keys::BOLD,
                    InlineStyle::Bold,
                ),
                (
                    "composer-italic",
                    div().italic().child("I"),
                    "Italic",
                    format_keys::ITALIC,
                    InlineStyle::Italic,
                ),
                (
                    "composer-underline",
                    div().underline().child("U"),
                    "Underline",
                    format_keys::UNDERLINE,
                    InlineStyle::Underline,
                ),
                (
                    "composer-strikethrough",
                    div().line_through().child("S"),
                    "Strikethrough",
                    format_keys::STRIKETHROUGH,
                    InlineStyle::Strikethrough,
                ),
                (
                    "composer-code",
                    div().font_family(theme.font_mono.clone()).child("</>"),
                    "Inline code",
                    format_keys::CODE,
                    InlineStyle::Code,
                ),
            ];
            let staggered = |n: usize| {
                if n.is_multiple_of(2) {
                    Placement::Below
                } else {
                    Placement::Above
                }
            };
            let count = inline.len();
            for (n, (id, glyph, label, keys, style)) in inline.into_iter().enumerate() {
                row = row.child(self.format_button(
                    FormatControl {
                        id,
                        glyph,
                        label,
                        keys,
                        badge: staggered(n),
                    },
                    format.inline(style),
                    theme,
                    cx,
                    move |input, cx| input.toggle_inline(style, cx),
                ));
            }
            row = row.child(separator());
            let blocks: [(&'static str, &'static str, &'static str, &str, BlockStyle); 3] = [
                (
                    "composer-bullets",
                    "•",
                    "Bulleted list",
                    format_keys::BULLETS,
                    BlockStyle::BulletList,
                ),
                (
                    "composer-numbers",
                    "1.",
                    "Numbered list",
                    format_keys::NUMBERED,
                    BlockStyle::NumberedList,
                ),
                (
                    "composer-quote",
                    "❞",
                    "Quote",
                    format_keys::QUOTE,
                    BlockStyle::Quote,
                ),
            ];
            for (n, (id, glyph, label, keys, style)) in blocks.into_iter().enumerate() {
                row = row.child(self.format_button(
                    FormatControl {
                        id,
                        glyph: div().child(glyph),
                        label,
                        keys,
                        badge: staggered(count + n),
                    },
                    format.block == style,
                    theme,
                    cx,
                    move |input, cx| input.set_block(style, cx),
                ));
            }
            row = row.child(separator()).child(
                Button::new("composer-link", "Link")
                    .ghost()
                    .small()
                    .selected(format.link || self.link.is_some())
                    .tooltip(
                        if format.link { "Edit link" } else { "Add link" },
                        Some(&display_keys(send::keys::EDIT_LINK)),
                    )
                    .action(Box::new(EditLink)),
            );
        } else {
            row = row.child(
                div()
                    .px(space::S1)
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .child("Plain text: no formatting is sent"),
            );
        }
        row.child(div().flex_1())
            .child(
                Button::new("composer-plain-text", "Plain text")
                    .ghost()
                    .small()
                    .selected(!format.formatting)
                    .tooltip(
                        if format.formatting {
                            "Switch to plain text"
                        } else {
                            "Switch formatting back on"
                        },
                        Some(&display_keys(send::keys::PLAIN_TEXT)),
                    )
                    .action(Box::new(TogglePlainText)),
            )
            .into_any_element()
    }

    /// The link popover, floating under the caret.
    fn render_link_popover(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let link = self.link.as_ref()?;
        let panel = popover_panel(cx)
            .id("composer-link-popover")
            .role(Role::Dialog)
            .aria_label("Link")
            .w(px(340.))
            .gap(space::S1_5)
            .p(space::S2)
            .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close_link(window, cx)))
            .child(TextField::new(&link.input).label("Link"))
            .when_some(link.problem.clone(), |el, problem| {
                el.child(
                    div()
                        .text_size(text::SM)
                        .text_color(theme.danger)
                        .child(problem),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .when(link.had_link, |el| {
                        el.child(
                            Button::new("composer-link-remove", "Remove link")
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.remove_link(window, cx);
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .child(KeyHint::keys("escape").subtle())
                    .child(
                        Button::new("composer-link-apply", "Apply")
                            .primary()
                            .small()
                            .key(display_keys("enter"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.commit_link(window, cx);
                            })),
                    ),
            );
        let floating = match self.body.read(cx).caret_bounds() {
            Some(caret) => anchored()
                .position(point(
                    caret.origin.x,
                    caret.origin.y + caret.size.height + px(4.),
                ))
                .anchor(Anchor::TopLeft)
                .snap_to_window_with_margin(px(8.))
                .child(panel),
            // Not painted yet (a test without a frame): next to the body.
            None => anchored()
                .anchor(Anchor::TopLeft)
                .snap_to_window_with_margin(px(8.))
                .child(panel),
        };
        Some(deferred(floating).priority(1).into_any_element())
    }

    /// The banner of a reopened scheduled message.
    fn render_schedule_banner(&self, theme: &Theme) -> Option<AnyElement> {
        let at = self.was_scheduled?;
        let clock = schedule::local_clock();
        let message = if self.reschedule_time().is_some() {
            format!(
                "Scheduled: will be sent {}. Closing keeps it scheduled.",
                schedule::describe(at, clock)
            )
        } else {
            format!(
                "Was scheduled for {}. That time has passed while it was open.",
                schedule::describe(at, clock)
            )
        };
        Some(
            div()
                .id("composer-scheduled")
                .role(Role::Status)
                .aria_label(message.clone())
                .flex()
                .items_center()
                .gap(space::S2)
                .px(space::S4)
                .min_h(px(34.))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.accent_subtle)
                .text_size(text::SM)
                .child(Icon::new(IconName::Clock).size(px(14.)).color(theme.accent))
                .child(div().flex_1().min_w_0().child(message))
                .child(
                    Button::new("composer-reschedule", "Change time")
                        .ghost()
                        .small()
                        .key(display_keys(send::keys::SEND_LATER))
                        .action(Box::new(SendLater)),
                )
                .child(
                    Button::new("composer-unschedule", "Don't schedule")
                        .ghost()
                        .small()
                        .tooltip("Keep it as an ordinary draft", None)
                        .action(Box::new(KeepUnscheduled)),
                )
                .into_any_element(),
        )
    }

    /// The header of an inline reply before it is expanded: who it goes to.
    fn render_collapsed_header(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let names: Vec<String> = [&self.to, &self.cc, &self.bcc]
            .into_iter()
            .flat_map(|field| field.read(cx).resolve(cx).0)
            .map(|address| address.display().to_owned())
            .collect();
        let summary = if names.is_empty() {
            "No recipients yet".to_owned()
        } else {
            names.join(", ")
        };
        Self::header_row(theme)
            .id("composer-recipient-summary")
            .role(Role::Button)
            .aria_label(format!("To {summary}. Edit recipients and subject"))
            .cursor_pointer()
            .hover(|style| style.bg(theme.surface_hover))
            .on_click(cx.listener(|this, _, window, cx| this.expand_header(window, cx)))
            .child(Self::header_label("To", theme))
            .child(div().flex_1().min_w_0().truncate().child(summary))
            .child(
                div()
                    .flex_none()
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .child("Recipients and subject"),
            )
            .child(KeyHint::keys("cmd-shift-c").subtle())
            .into_any_element()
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
        let identity = self.from_identity(cx);
        let mailbox = self.mailbox.read(cx);
        let current = self.from_account();
        let choices = mailbox
            .identities()
            .iter()
            .filter(|i| mailbox.account(i.account_id).is_some())
            .count();
        let switchable = self.draft.is_some() && choices > 1;
        let selected = current.and_then(|id| mailbox.account(id));
        let several_accounts = mailbox.accounts().len() > 1;
        let (name, email) = match (&identity, selected) {
            (Some(identity), account) => (
                identity.display_name(account).to_owned(),
                identity.email.clone(),
            ),
            (None, Some(account)) => (account.display_name.clone(), account.email.clone()),
            (None, None) => (String::new(), String::new()),
        };
        let spoken = match (name.is_empty(), selected) {
            (true, _) => email.clone(),
            (false, Some(account)) if several_accounts => {
                format!("{name}, {email}, {} account", account.tag())
            }
            (false, _) => format!("{name}, {email}"),
        };
        let bounds = self.from_bounds.clone();
        let mut row = Self::header_row(theme)
            .relative()
            .child(
                gpui::canvas(move |b, _, _| bounds.set(Some(b)), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(Self::header_label("From", theme));
        let mut value = div()
            .id("composer-from")
            .flex()
            .flex_none()
            .min_w_0()
            .items_center()
            .gap(space::S1_5)
            .h(px(22.))
            .px(space::S1_5)
            .rounded(radius::MD)
            .when_some(selected, |el, account| {
                el.child(
                    div()
                        .flex_none()
                        .size(px(8.))
                        .rounded(radius::FULL)
                        .bg(theme.account_tag(account)),
                )
            })
            .when(!name.is_empty(), |el| {
                el.child(div().flex_none().text_color(theme.text).child(name.clone()))
            })
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .child(email.clone()),
            )
            .when(several_accounts, |el| {
                el.when_some(selected, |el, account| {
                    el.child(
                        div()
                            .flex_none()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(format!("via {}", account.tag())),
                    )
                })
            });
        if switchable {
            value = value
                .role(Role::Button)
                .aria_label(format!("From: {spoken}. Choose the address to send from"))
                .cursor_pointer()
                .hover(|style| style.bg(theme.surface_hover))
                .on_click(cx.listener(|this, _, window, cx| this.open_from_menu(window, cx)))
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(px(12.))
                        .color(theme.text_faint),
                );
        } else {
            value = value.aria_label(format!("From: {spoken}"));
        }
        row = row.child(value).child(div().flex_1());
        if self.switching_from {
            row = row.child(
                div()
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .child("Switching…"),
            );
        } else if switchable {
            row = row.child(KeyHint::keys(send::keys::CHOOSE_FROM).subtle());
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
        let header: Vec<AnyElement> = if self.header_collapsed {
            vec![self.render_collapsed_header(&theme, cx)]
        } else {
            let mut rows = vec![
                self.render_from(&theme, cx),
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
                    })
                    .into_any_element(),
            ];
            if self.show_cc {
                rows.push(
                    Self::header_row(&theme)
                        .child(self.cc.clone())
                        .into_any_element(),
                );
                rows.push(
                    Self::header_row(&theme)
                        .child(self.bcc.clone())
                        .into_any_element(),
                );
            }
            rows.push(
                Self::header_row(&theme)
                    .child(Self::header_label("Subject", &theme))
                    .child(TextField::new(&self.subject).borderless())
                    .into_any_element(),
            );
            rows
        };
        let quote = quoted
            .and_then(|_| self.quote_view(cx))
            .map(|view| self.render_quote(view, &theme));
        // The body, the quoted original and the attachments scroll together
        // (wheel, trackpad, and the caret: typing or moving it scrolls the
        // column so it stays in view); the header and toolbar stay put.
        let column = div()
            .id("composer-scroll")
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .overflow_y_scroll()
            .track_scroll(&self.body_scroll)
            .child(
                div()
                    .flex_none()
                    .px(space::S4)
                    .py(space::S2)
                    .min_w_0()
                    .child(TextField::new(&self.body).borderless())
                    .children(self.render_link_popover(&theme, cx)),
            )
            .children(quote)
            .when(!attachments.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_none()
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
            });
        let column = match self.layout {
            // The modal keeps one size while the text grows; it gives way
            // when the window is short.
            ComposerLayout::Modal => div()
                .h(px(COLUMN_HEIGHT))
                .flex_shrink_1()
                .child(column.flex_1().min_h_0()),
            ComposerLayout::Window => div().flex_1().child(column.flex_1().min_h_0()),
            // Under a conversation: as tall as its content, up to a limit.
            ComposerLayout::Inline => div().child(column.max_h(px(INLINE_COLUMN_MAX))),
        }
        .relative()
        .flex()
        .flex_col()
        .min_h_0()
        .min_w_0()
        .child(scroll::scrollbar(&self.body_scroll, cx));
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .text_size(text::BASE)
            .children(
                self.render_schedule_banner(&theme)
                    .map(|banner| div().flex_none().child(banner)),
            )
            .children(header.into_iter().map(|row| div().flex_none().child(row)))
            .child(div().flex_none().child(self.render_toolbar(&theme, cx)))
            .child(column)
            // Never in the scrolling part: under a long message it would be
            // out of sight, and Send would seem to do nothing.
            .when_some(self.error.clone(), |el, error| {
                el.child(
                    div()
                        .debug_selector(|| "composer-error".into())
                        .flex_none()
                        .px(space::S4)
                        .py(space::S1)
                        .text_size(text::SM)
                        .text_color(theme.danger)
                        .child(crate::ui::a11y::text("composer-error", error)),
                )
            })
    }

    /// The quoted original under the body. Formatted: the attribution, then
    /// the original's paragraphs set off by a rule on the left, without
    /// `>` markers. Plain text: exactly the lines that are sent, `> ` in
    /// front of each. Longer than [`QUOTE_FOLD_LINES`]: only the attribution
    /// and a "Show quoted text (n lines)" toggle until it is unfolded.
    fn render_quote(&self, view: QuoteView, theme: &Theme) -> AnyElement {
        let QuoteView {
            head,
            body,
            lines,
            long,
            collapsed,
        } = view;
        let head = (!head.is_empty()).then(|| {
            div()
                .min_w_0()
                .text_color(theme.text_faint)
                .child(head.join("\n"))
        });
        let body: Option<AnyElement> = match body {
            QuoteBody::Hidden => None,
            QuoteBody::Plain(text) => Some(div().min_w_0().child(text).into_any_element()),
            QuoteBody::Rich(blocks) => Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(space::S2)
                    .min_w_0()
                    .children(Self::quote_blocks(&blocks, theme))
                    .into_any_element(),
            ),
        };
        let toggle = long.then(|| {
            let label = if collapsed {
                format!(
                    "Show quoted text ({})",
                    format::count_noun(lines as u64, "line", "lines")
                )
            } else {
                "Hide quoted text".to_owned()
            };
            Button::new("composer-quote-toggle", label)
                .ghost()
                .small()
                .icon(if collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .key(display_keys(send::keys::TOGGLE_QUOTE))
                .action(Box::new(ToggleQuotedText))
        });
        div()
            .id("composer-quote")
            .role(Role::Group)
            .aria_label(if collapsed {
                "Quoted text, hidden"
            } else {
                "Quoted text"
            })
            .flex()
            .flex_col()
            .flex_none()
            .gap(space::S2)
            .mx(space::S4)
            .mb(space::S3)
            .min_w_0()
            .text_size(text::SM)
            .text_color(theme.text_muted)
            .children(head)
            .children(body)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(space::S2)
                    .children(toggle)
                    .child(
                        Button::new("composer-edit-quote", "Edit quoted text")
                            .ghost()
                            .small()
                            .key(display_keys(send::keys::EDIT_QUOTE))
                            .action(Box::new(EditQuotedText)),
                    ),
            )
            .into_any_element()
    }

    /// Quoted paragraphs as text blocks; each deeper level behind a rule.
    fn quote_blocks(blocks: &[QuoteBlock], theme: &Theme) -> Vec<AnyElement> {
        blocks
            .iter()
            .map(|block| match block {
                QuoteBlock::Paragraph(lines) => {
                    div().min_w_0().child(lines.join("\n")).into_any_element()
                }
                QuoteBlock::Cited(inner) => div()
                    .flex()
                    .flex_col()
                    .gap(space::S2)
                    .min_w_0()
                    .pl(space::S3)
                    .border_l_2()
                    .border_color(theme.border_strong)
                    .children(Self::quote_blocks(inner, theme))
                    .into_any_element(),
            })
            .collect()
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
                // The picker floats above the button that opens it.
                div()
                    .flex()
                    .flex_none()
                    .when_some(self.send_later_picker().cloned(), |el, picker| {
                        el.child(popover(Anchor::BottomRight, picker))
                    })
                    .child(
                        IconButton::new("composer-send-later", IconName::Clock)
                            .tooltip("Send later…", Some(&display_keys(send::keys::SEND_LATER)))
                            .selected(self.send_later.is_some())
                            .disabled(self.sending || self.switching_from || self.draft.is_none())
                            .action(Box::new(SendLater)),
                    ),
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let title = SharedString::from(self.title(cx));
        if self.layout == ComposerLayout::Window && self.window_title != title {
            // The window (and the Window menu) is named after the message.
            window.set_window_title(&title);
            self.window_title = title.clone();
        }
        let form = self.render_form(cx);
        let footer = self.render_footer(cx);
        let key_context = match self.layout {
            // The window has no shell root; `escape` and friends are bound
            // in the root context.
            ComposerLayout::Window => "RumoMail Composer Modal",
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
            .on_action(cx.listener(Self::choose_from))
            .on_action(cx.listener(Self::pop_out))
            .on_action(cx.listener(Self::edit_quote))
            .on_action(cx.listener(Self::toggle_quote))
            .on_action(cx.listener(Self::attach))
            .on_action(cx.listener(Self::ai_rewrite))
            .on_action(cx.listener(Self::ai_cancel))
            .on_action(cx.listener(Self::send_later))
            .on_action(cx.listener(Self::keep_unscheduled))
            .on_action(cx.listener(Self::edit_link))
            .on_action(cx.listener(Self::toggle_plain_text))
            // The rebindable shortcuts of `keymap.rs` (help overlay,
            // palette, Settings > Shortcuts) run the editor's own actions.
            .on_action(
                cx.listener(|this, _: &crate::keymap::SendLater, window, cx| {
                    this.send_later(&SendLater, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::keymap::InsertLink, window, cx| {
                    this.edit_link(&EditLink, window, cx);
                }),
            )
            .on_action(|_: &crate::keymap::FormatBold, window, cx| {
                window.dispatch_action(Box::new(crate::ui::text_input::Bold), cx);
            })
            .on_action(|_: &crate::keymap::FormatItalic, window, cx| {
                window.dispatch_action(Box::new(crate::ui::text_input::Italic), cx);
            })
            .on_action(|_: &crate::keymap::FormatUnderline, window, cx| {
                window.dispatch_action(Box::new(crate::ui::text_input::Underline), cx);
            })
            .on_action(|_: &crate::keymap::FormatStrikethrough, window, cx| {
                window.dispatch_action(Box::new(crate::ui::text_input::Strikethrough), cx);
            })
            .on_action(|_: &crate::keymap::FormatNumberedList, window, cx| {
                window.dispatch_action(Box::new(crate::ui::text_input::NumberedList), cx);
            })
            .on_action(|_: &crate::keymap::FormatBulletedList, window, cx| {
                window.dispatch_action(Box::new(crate::ui::text_input::BulletList), cx);
            })
            .on_action(|_: &crate::keymap::FormatQuote, window, cx| {
                window.dispatch_action(Box::new(crate::ui::text_input::BlockQuote), cx);
            })
            .on_action(|_: &crate::keymap::FormatCode, window, cx| {
                window.dispatch_action(Box::new(crate::ui::text_input::InlineCode), cx);
            })
            .on_action(cx.listener(|this, _: &RemoveLastAttachment, _, cx| {
                let count = this.attachments().len();
                if count > 0 {
                    this.remove_attachment(count - 1, cx);
                }
            }))
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(drop_tint))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add_attachments(paths.paths().to_vec(), cx);
            }))
            // The From picker floats above everything (also over a
            // collapsed reply header).
            .children(self.from_menu.as_ref().map(|(menu, _)| menu.clone()));
        match self.layout {
            ComposerLayout::Modal => root.child(
                ModalFrame::new()
                    .title(title.clone())
                    .width(px(700.))
                    // Room for the assistant strip the shell stacks above.
                    .reserve(px(48.))
                    .flush()
                    .child(form)
                    .footer(footer),
            ),
            ComposerLayout::Window => root
                .map(shortcut_hints::listen)
                .role(Role::Form)
                .aria_label(title.clone())
                .size_full()
                .flex()
                .flex_col()
                .bg(theme.elevated)
                .text_color(theme.text)
                .font_family(theme.font_ui.clone())
                .text_size(text::BASE)
                .when(!cfg!(windows), |root| {
                    root.child(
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
                            .pr(space::S4)
                            .font_weight(FontWeight::SEMIBOLD)
                            .window_control_area(WindowControlArea::Drag)
                            .child(div().min_w_0().truncate().child(title)),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .overflow_hidden()
                        .child(form),
                )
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
                .role(Role::Form)
                .aria_label(title.clone())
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
                        .gap(space::S2)
                        .child(div().flex_1().min_w_0().truncate().child(title))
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

/// **(A3)** A `mailto:` link clicked in a message: a composer filled in
/// from the link (to, cc, bcc, subject, body; nothing else of it is used),
/// written from `from` (the address the message arrived at) when that is
/// one of the user's accounts. It never sends: the user reviews and sends.
/// Returns `false` (and does nothing) when the link is refused as unsafe
/// or malformed; the caller then treats it like any other link.
pub fn open_mailto(url: &str, from: Option<&str>, window: &mut Window, cx: &mut App) -> bool {
    let Some(link) = mailto_link(url, from) else {
        return false;
    };
    crate::ui::help::local::with_shell(window, cx, move |shell, window, cx| {
        shell.open_deep_link(link, window, cx);
    });
    true
}

/// The deep link a clicked `mailto:` URL opens, with `from` as the
/// account; `None` when the link is refused.
pub fn mailto_link(url: &str, from: Option<&str>) -> Option<rumomail_core::deeplink::DeepLink> {
    use rumomail_core::deeplink::DeepLink;
    match DeepLink::parse_mailto(url)? {
        DeepLink::Compose {
            account,
            to,
            cc,
            bcc,
            subject,
            body,
        } => Some(DeepLink::Compose {
            account: account.or_else(|| from.map(str::to_owned)),
            to,
            cc,
            bcc,
            subject,
            body,
        }),
        _ => None,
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
            appears_transparent: !cfg!(windows),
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
