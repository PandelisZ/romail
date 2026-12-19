//! The conversation reader. Owner: reader agent.
//!
//! Shows [`Mailbox::open_thread`]: the thread is loaded and every body is
//! rendered to [`RenderedBody`] blocks and then to ready-to-draw text
//! ([`body::PreparedBody`]) on the background executor. Read messages are
//! collapsed to one line; unread ones and the newest are expanded.
//!
//! ## Keys (the `Reader` context)
//!
//! | Key | Does |
//! |---|---|
//! | `j` / `k`, `space` / `shift-space`, `g g` / `shift-g` | scroll |
//! | `n` / `p` | next / previous message (expands it) |
//! | `enter` / `o` | collapse or expand the current message; preview the selected attachment |
//! | `;` / `:` | expand all / collapse all |
//! | `q` | show or hide quoted text in the current message |
//! | `i` | show or hide the full recipient details |
//! | `.` / `,` | select the next / previous attachment |
//! | `d` | save the selected attachment (or the message's first) |
//! | `shift-o` | open it in its default application |
//! | `w` | pick a link of the current message to open |
//! | `cmd-c` | copy the current message as text |
//! | `l` / `v` | label as… / move to… |
//! | `r` `a` `f`, `e` `#` `s` `shift-u` | reply, reply all, forward and thread actions (handled by the shell) |
//!
//! A thread is marked read when it is opened from the list (the shell does
//! that) and when the reader takes focus while showing an unread thread.
//!
//! **Security:** this view never renders HTML or fetches anything. It draws
//! the sanitised block model that `MailService::render_body` returns; links
//! open only on a click or through the `w` picker and only for `http`,
//! `https` and `mailto`; attachments are fetched, previewed, opened or saved
//! only when asked, and files that would run code are never opened
//! (`ARCHITECTURE.md` §6, [`attachments`]).
//!
//! Entry points: [`Reader::new`], [`Reader::thread`], [`render_body`].

pub mod attachments;
pub mod body;
pub mod extras;
pub mod sample;

pub use extras::{print_thread, set_printer};

pub use body::{is_safe_link, render_body};

use crate::format;
use crate::keymap::{
    AiSummarize, ApplyLabel, Archive, Forward, MarkUnread, MoveTo, NextMessage, OpenSelected,
    PageDown, PageUp, PrevMessage, Reply, ReplyAll, SelectFirst, SelectLast, SelectNext,
    SelectPrev, ToggleStar, Trash, context, display_keys,
};
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::{self, Accessible as _};
use crate::ui::components::scroll::list_scrollbar;
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Avatar, Button, Chip, Icon, IconButton, IconName, KeyHint, tooltip};
use crate::ui::thread_list::label_picker::{LabelPicker, PickerKind};
use crate::ui::thread_list::picker::{self, Picker, PickerEvent, PickerItem};
use crate::ui::thread_list::row::{ChipDisplay, label_chips, one_line};
use attachments::{AttachmentDisplay, AttachmentOpener, SystemOpener};
use body::{BodyRow, PreparedBody, ToggleQuotes, body_text_style, render_body_row};
use gpui::{
    AnyElement, App, ClipboardItem, Context, DismissEvent, Entity, FocusHandle, Focusable,
    FontWeight, Global, Hsla, KeyBinding, ListAlignment, ListOffset, ListState, Role, SharedString,
    Subscription, Window, actions, div, list, prelude::*, px,
};
use romail_core::mutation::MailAction;
use romail_core::service::MailService;
use romail_core::{
    Address, CancelToken, MessageId, MessageWithBody, RenderedBody, ThreadDetail, ThreadKey,
    Timestamp,
};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

actions!(
    romail_reader,
    [
        /// `q`: show or hide quoted text in the current message.
        ToggleQuotedText,
        /// `i`: show or hide full recipient details of the current message.
        ToggleDetails,
        /// `;`
        ExpandAllMessages,
        /// `:`
        CollapseAllMessages,
        /// `.`
        NextAttachment,
        /// `,`
        PrevAttachment,
        /// `d`
        SaveAttachment,
        /// `shift-o`
        OpenAttachment,
        /// `w`: pick a link of the current message to open.
        OpenLink,
        /// `cmd-c`: copy the current message as plain text.
        CopyMessage,
        /// `b`: the sender of the current message (history, conversations,
        /// block).
        PeekSender,
    ]
);

struct ReaderKeysBound;
impl Global for ReaderKeysBound {}

/// The reader's own key bindings (they are not in `keymap.rs`, which belongs
/// to another owner; see the integrator notes).
pub fn key_bindings() -> Vec<KeyBinding> {
    let reader = Some(context::READER);
    vec![
        KeyBinding::new("q", ToggleQuotedText, reader),
        KeyBinding::new("i", ToggleDetails, reader),
        KeyBinding::new(";", ExpandAllMessages, reader),
        KeyBinding::new(":", CollapseAllMessages, reader),
        KeyBinding::new(".", NextAttachment, reader),
        KeyBinding::new(",", PrevAttachment, reader),
        KeyBinding::new("d", SaveAttachment, reader),
        KeyBinding::new("shift-o", OpenAttachment, reader),
        KeyBinding::new("w", OpenLink, reader),
        KeyBinding::new("cmd-c", CopyMessage, reader),
        KeyBinding::new("b", PeekSender, reader),
    ]
}

fn bind_keys(cx: &mut App) {
    if !cx.has_global::<ReaderKeysBound>() {
        cx.set_global(ReaderKeysBound);
        cx.bind_keys(key_bindings());
    }
}

/// Everything a message card draws, as ready-made strings.
#[derive(Clone, Debug, PartialEq)]
pub struct MessageDisplay {
    pub from_name: SharedString,
    pub from_email: SharedString,
    /// `to me, Jonas +2`.
    pub recipients: SharedString,
    pub date_full: SharedString,
    pub date_short: SharedString,
    /// One line for the collapsed card.
    pub snippet: SharedString,
    /// `(label, value)` rows of the recipient details panel.
    pub details: Vec<(SharedString, SharedString)>,
    pub body: PreparedBody,
    pub attachments: Vec<AttachmentDisplay>,
    /// The body is not in the cache (offline, not downloaded yet).
    pub body_missing: bool,
    pub unread: bool,
    pub draft: bool,
}

/// A thread ready to draw.
pub struct LoadedThread {
    /// The messages' metadata. The raw bodies are dropped once they have
    /// been prepared (`messages[n].body` holds what is drawn): a large HTML
    /// mail would otherwise be kept three times over.
    pub detail: ThreadDetail,
    /// One per message: the display data.
    pub messages: Vec<MessageDisplay>,
}

/// One item of the reader's virtualised list. A conversation is flattened
/// into rows so that only what is on screen is built and laid out, however
/// long a body is: an expanded message is a top (who, when, details), one
/// row per body block, and a bottom (attachments).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReaderRow {
    Header,
    Summary,
    /// A collapsed message: one line.
    Collapsed(usize),
    MessageTop(usize),
    Body {
        message: usize,
        row: BodyRow,
    },
    MessageBottom(usize),
    Footer,
}

impl ReaderRow {
    fn message(&self) -> Option<usize> {
        match self {
            ReaderRow::Collapsed(m) | ReaderRow::MessageTop(m) | ReaderRow::MessageBottom(m) => {
                Some(*m)
            }
            ReaderRow::Body { message, .. } => Some(*message),
            _ => None,
        }
    }
}

/// Flatten a conversation into list rows.
pub fn build_rows(
    messages: &[MessageDisplay],
    expanded: &[bool],
    quotes_shown: &HashSet<usize>,
) -> Vec<ReaderRow> {
    let mut rows = vec![ReaderRow::Header, ReaderRow::Summary];
    for (index, display) in messages.iter().enumerate() {
        if !expanded.get(index).copied().unwrap_or(true) {
            rows.push(ReaderRow::Collapsed(index));
            continue;
        }
        rows.push(ReaderRow::MessageTop(index));
        rows.extend(
            display
                .body
                .rows(quotes_shown.contains(&index))
                .into_iter()
                .map(|row| ReaderRow::Body {
                    message: index,
                    row,
                }),
        );
        rows.push(ReaderRow::MessageBottom(index));
    }
    rows.push(ReaderRow::Footer);
    rows
}

/// What the rows were built from; they are rebuilt when it changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RowsKey {
    /// Identity of the loaded thread (its allocation).
    thread: usize,
    expanded: Vec<bool>,
    quotes: Vec<usize>,
    details: Vec<usize>,
}

/// Height assumed for rows that have not been drawn yet (scrollbar extent
/// and long jumps); a row gets its real height the first time it is laid out.
const ROW_HEIGHT_HINT: f32 = 56.;
/// Rows kept laid out above and below the pane, so scrolling does not pop.
const LIST_OVERDRAW: f32 = 400.;
/// Below this pane width the toolbar drops its duplicated buttons and the
/// message header shows the short date.
const NARROW_PANE: f32 = 460.;

/// `Name <address>` for reading (no header quoting), or the bare address.
fn address_text(address: &Address) -> String {
    match address.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => format!("{name} <{}>", address.email),
        _ => address.email.clone(),
    }
}

fn address_list(addresses: &[Address]) -> String {
    addresses
        .iter()
        .map(address_text)
        .collect::<Vec<_>>()
        .join(", ")
}

/// `to me, Jonas, Priya +2`.
fn recipients_line(to: &[Address], cc: &[Address], me: Option<&str>) -> String {
    const SHOWN: usize = 3;
    let all: Vec<&Address> = to.iter().chain(cc).collect();
    if all.is_empty() {
        return "to undisclosed recipients".to_owned();
    }
    let names: Vec<&str> = all
        .iter()
        .take(SHOWN)
        .map(|address| {
            if me.is_some_and(|me| address.same_mailbox(me)) {
                "me"
            } else {
                address.short()
            }
        })
        .collect();
    let mut line = format!("to {}", names.join(", "));
    if all.len() > SHOWN {
        line.push_str(&format!(" +{}", all.len() - SHOWN));
    }
    line
}

impl MessageDisplay {
    pub fn build(
        entry: &MessageWithBody,
        rendered: &RenderedBody,
        me: Option<&str>,
        now: Timestamp,
    ) -> Self {
        let message = &entry.message;
        let body = PreparedBody::new(rendered);
        let mut details: Vec<(SharedString, SharedString)> =
            vec![("From".into(), address_text(&message.from).into())];
        for (label, addresses) in [
            ("To", &message.to),
            ("Cc", &message.cc),
            ("Bcc", &message.bcc),
            ("Reply-To", &message.reply_to),
        ] {
            if !addresses.is_empty() {
                details.push((label.into(), address_list(addresses).into()));
            }
        }
        details.push(("Date".into(), format::full_date(message.date).into()));
        if !message.subject.trim().is_empty() {
            details.push(("Subject".into(), one_line(&message.subject)));
        }
        let snippet = if message.snippet.trim().is_empty() {
            let text = body.to_plain_text();
            one_line(&text.chars().take(160).collect::<String>())
        } else {
            one_line(&message.snippet)
        };
        Self {
            from_name: message.from.display().to_owned().into(),
            from_email: message.from.email.clone().into(),
            recipients: recipients_line(&message.to, &message.cc, me).into(),
            date_full: format::full_date(message.date).into(),
            date_short: format::list_date(message.date, now).into(),
            snippet,
            details,
            body,
            attachments: AttachmentDisplay::for_message(&message.attachments),
            body_missing: entry.body.is_none(),
            unread: message.is_unread(),
            draft: message.is_draft(),
        }
    }
}

/// Which messages start expanded: the unread ones and the newest.
pub fn default_expanded(detail: &ThreadDetail) -> Vec<bool> {
    let count = detail.messages.len();
    detail
        .messages
        .iter()
        .enumerate()
        .map(|(index, entry)| index + 1 == count || entry.message.is_unread())
        .collect()
}

fn load_thread(
    service: &dyn MailService,
    key: &ThreadKey,
    me: Option<&str>,
) -> romail_core::Result<LoadedThread> {
    Ok(prepare_thread(service, service.load_thread(key)?, me))
}

/// The cached thread, ready to draw, when some of its bodies still have to
/// be downloaded (`None` when it is complete or not cached: then the full
/// load is just as fast).
fn load_cached_thread(
    service: &dyn MailService,
    key: &ThreadKey,
    me: Option<&str>,
) -> Option<LoadedThread> {
    let detail = service.load_thread_cached(key).ok().flatten()?;
    let incomplete = detail
        .messages
        .iter()
        .any(|entry| entry.body.is_none() && !entry.message.id.is_local());
    incomplete.then(|| prepare_thread(service, detail, me))
}

fn prepare_thread(
    service: &dyn MailService,
    detail: ThreadDetail,
    me: Option<&str>,
) -> LoadedThread {
    #[allow(unused_mut)]
    let mut bodies: Vec<RenderedBody> = detail
        .messages
        .iter()
        .map(|message| {
            message
                .body
                .as_ref()
                .map(|body| service.render_body(body))
                .unwrap_or_default()
        })
        .collect();
    // Looking at the rich rendering needs a body the demo data does not have.
    #[cfg(feature = "screenshot")]
    if std::env::var_os("ROMAIL_READER_SAMPLE").is_some()
        && let Some(last) = bodies.last_mut()
    {
        *last = sample::rich_body();
    }
    let now = Timestamp::now();
    let messages = detail
        .messages
        .iter()
        .zip(&bodies)
        .map(|(entry, rendered)| MessageDisplay::build(entry, rendered, me, now))
        .collect();
    // Only the prepared form is drawn; do not keep the raw text and the
    // intermediate block model alive next to it.
    drop(bodies);
    let mut detail = detail;
    for entry in &mut detail.messages {
        entry.body = None;
    }
    LoadedThread { detail, messages }
}

/// What to do with an attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttachmentIntent {
    Preview,
    Open,
    Save,
}

struct HostedLabelPicker {
    view: Entity<LabelPicker>,
    _subscription: Subscription,
}

struct HostedLinkPicker {
    view: Entity<Picker>,
    urls: Vec<SharedString>,
    _subscriptions: [Subscription; 2],
}

pub struct Reader {
    focus_handle: FocusHandle,
    /// See [`Reader::return_focus_to`].
    picker_return: Option<FocusHandle>,
    mailbox: Entity<Mailbox>,
    service: Arc<dyn MailService>,
    /// The conversation as a virtualised list: see [`ReaderRow`].
    list: ListState,
    rows: Vec<ReaderRow>,
    rows_key: RowsKey,
    /// Rows built since the last `render` (see [`Reader::rows_drawn`]).
    rows_drawn: usize,
    /// Width of the pane at the last draw. Read in `render`, never while
    /// the list lays its rows out (its state is borrowed then).
    pane_width: f32,
    thread: Option<Arc<LoadedThread>>,
    loading: bool,
    /// The cached thread is on screen and its missing bodies are being
    /// downloaded.
    fetching_bodies: bool,
    error: Option<SharedString>,
    generation: u64,
    /// The message `n`/`p` last moved to.
    message_cursor: usize,
    /// One per message of `thread`.
    expanded: Vec<bool>,
    /// Messages whose recipient details are open.
    details_open: HashSet<usize>,
    /// Messages whose quoted text is shown.
    quotes_shown: HashSet<usize>,
    /// `(message, chip)` of the attachment selected with `.` / `,`.
    attachment_cursor: Option<(usize, usize)>,
    /// Attachments being fetched: `(message id, part id)`.
    busy_attachments: HashSet<(MessageId, String)>,
    opener: Arc<dyn AttachmentOpener>,
    /// Cancels attachment downloads of a thread that was left.
    cancel: CancelToken,
    header_chips: Vec<ChipDisplay>,
    /// The AI summary of the open thread (draws nothing until asked for).
    summary: Entity<crate::ui::ai_panel::summary::SummaryBanner>,
    /// The thread already marked read by taking focus (do not fight a later
    /// "mark unread").
    marked_read: Option<ThreadKey>,
    /// A message to bring to the top of the pane at the next draw.
    pending_scroll: Option<usize>,
    label_picker: Option<HostedLabelPicker>,
    link_picker: Option<HostedLinkPicker>,
    /// Snooze, unsubscribe, block, print, the sender card ([`extras`]).
    extras: extras::Extras,
    /// The reply being written under the conversation (`shift-r`).
    inline_reply: Option<InlineReply>,
    _subscriptions: Vec<Subscription>,
}

/// A composer docked at the bottom of the reader.
struct InlineReply {
    thread: ThreadKey,
    composer: Entity<crate::ui::composer::Composer>,
    _dismissed: Subscription,
}

impl Focusable for Reader {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Reader {
    pub fn new(cx: &mut Context<Self>) -> Self {
        bind_keys(cx);
        let mailbox = AppState::mailbox(cx);
        let subscription = cx.subscribe(&mailbox, Self::on_mailbox_event);
        let (extras, extras_subscription) = extras::Extras::new(cx);
        let views = crate::ui::thread_list::views::MailViews::global(cx);
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            picker_return: None,
            service: AppState::service(cx),
            mailbox,
            list: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
            rows: Vec::new(),
            rows_key: RowsKey::default(),
            rows_drawn: 0,
            pane_width: 0.,
            thread: None,
            loading: false,
            fetching_bodies: false,
            error: None,
            generation: 0,
            message_cursor: 0,
            expanded: Vec::new(),
            details_open: HashSet::new(),
            quotes_shown: HashSet::new(),
            attachment_cursor: None,
            busy_attachments: HashSet::new(),
            opener: Arc::new(SystemOpener),
            cancel: CancelToken::new(),
            header_chips: Vec::new(),
            summary: cx.new(crate::ui::ai_panel::summary::SummaryBanner::in_reader),
            marked_read: None,
            pending_scroll: None,
            label_picker: None,
            link_picker: None,
            extras,
            inline_reply: None,
            _subscriptions: vec![
                subscription,
                extras_subscription,
                // With the Outbox or Scheduled list in the list pane, the
                // reader shows the entry under its cursor.
                cx.observe(&views, |_, _, cx| cx.notify()),
            ],
        };
        this.load(true, cx);
        this
    }

    // ---- model ----

    /// The thread on screen, once loaded.
    pub fn thread(&self) -> Option<&LoadedThread> {
        self.thread.as_deref()
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Why the open thread could not be loaded, if it could not.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The message `n` / `p` and the message keys act on.
    pub fn message_cursor(&self) -> usize {
        self.message_cursor
    }

    /// Which messages are expanded, in thread order.
    pub fn expanded(&self) -> &[bool] {
        &self.expanded
    }

    pub fn quotes_shown(&self, message: usize) -> bool {
        self.quotes_shown.contains(&message)
    }

    pub fn details_shown(&self, message: usize) -> bool {
        self.details_open.contains(&message)
    }

    /// `(message, attachment chip)` selected with `.` / `,`.
    pub fn attachment_cursor(&self) -> Option<(usize, usize)> {
        self.attachment_cursor
    }

    /// How far the conversation is scrolled, in pixels from the top.
    pub fn scroll_top(&self) -> f32 {
        let top = -f32::from(self.list.scroll_px_offset_for_scrollbar().y);
        top.clamp(0., f32::from(self.list.max_offset_for_scrollbar().y))
    }

    /// How many rows were built for the frame drawn last: the rows in the
    /// pane plus the overdraw, not the length of the conversation.
    pub fn rows_drawn(&self) -> usize {
        self.rows_drawn
    }

    /// The rows of the virtualised list, top to bottom.
    pub fn rows(&self) -> &[ReaderRow] {
        &self.rows
    }

    /// Bring the rows in line with the thread and what is expanded. Called
    /// before every draw and before anything that scrolls to a row; cheap
    /// when nothing changed. The scroll position stays on the row it was on.
    fn sync_rows(&mut self) {
        let Some(thread) = self.thread.clone() else {
            if !self.rows.is_empty() {
                self.rows.clear();
                self.rows_key = RowsKey::default();
                self.list.reset(0);
            }
            return;
        };
        let sorted = |set: &HashSet<usize>| {
            let mut all: Vec<usize> = set.iter().copied().collect();
            all.sort_unstable();
            all
        };
        let key = RowsKey {
            thread: Arc::as_ptr(&thread) as usize,
            expanded: self.expanded.clone(),
            quotes: sorted(&self.quotes_shown),
            details: sorted(&self.details_open),
        };
        if key == self.rows_key {
            return;
        }
        let top = self.list.logical_scroll_top();
        let anchor = self.rows.get(top.item_ix).copied();
        self.rows = build_rows(&thread.messages, &self.expanded, &self.quotes_shown);
        self.rows_key = key;
        self.list
            .reset_with_uniform_height(self.rows.len(), px(ROW_HEIGHT_HINT));
        let Some(anchor) = anchor else {
            return;
        };
        let position = match self.rows.iter().position(|row| *row == anchor) {
            Some(ix) => Some((ix, top.offset_in_item)),
            // The row is gone (its message was collapsed, its quote folded):
            // stay at the start of that message.
            None => anchor.message().and_then(|message| {
                self.rows
                    .iter()
                    .position(|row| row.message() == Some(message))
                    .map(|ix| (ix, px(0.)))
            }),
        };
        if let Some((item_ix, offset_in_item)) = position
            && (item_ix > 0 || offset_in_item > px(0.))
        {
            self.list.scroll_to(ListOffset {
                item_ix,
                offset_in_item,
            });
        }
    }

    fn scroll_to_message(&mut self, message: usize) {
        self.sync_rows();
        if let Some(item_ix) = self.rows.iter().position(|row| {
            matches!(row, ReaderRow::MessageTop(m) | ReaderRow::Collapsed(m) if *m == message)
        }) {
            self.list.scroll_to(ListOffset {
                item_ix,
                offset_in_item: px(0.),
            });
        }
    }

    pub fn label_picker(&self) -> Option<&Entity<LabelPicker>> {
        self.label_picker.as_ref().map(|hosted| &hosted.view)
    }

    pub fn link_picker(&self) -> Option<&Entity<Picker>> {
        self.link_picker.as_ref().map(|hosted| &hosted.view)
    }

    /// Replace what launches Quick Look and default applications (tests).
    pub fn set_opener(&mut self, opener: Arc<dyn AttachmentOpener>) {
        self.opener = opener;
    }

    // ---- loading ----

    fn on_mailbox_event(
        &mut self,
        mailbox: Entity<Mailbox>,
        event: &MailboxEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            MailboxEvent::OpenThreadChanged => {
                // A reply belongs to its conversation: leaving it closes the
                // card (what was typed is in Drafts already).
                let open = mailbox.read(cx).open_thread().cloned();
                if self
                    .inline_reply
                    .as_ref()
                    .is_some_and(|reply| Some(&reply.thread) != open.as_ref())
                {
                    self.inline_reply = None;
                }
                self.load(true, cx)
            }
            MailboxEvent::ThreadsChanged(changes) => {
                let affected = mailbox.read(cx).open_thread().is_some_and(|open| {
                    open.account_id == changes.account_id
                        && changes.threads_changed.contains(&open.thread_id)
                });
                if affected {
                    self.load(false, cx);
                }
            }
            MailboxEvent::LabelsChanged(_)
            | MailboxEvent::SharedLabelsChanged
            | MailboxEvent::AccountsChanged => {
                self.rebuild_header_chips(cx);
                cx.notify();
            }
            _ => {}
        }
    }

    /// `shift-r`: write the reply under the conversation instead of in an
    /// overlay. A second press moves the keyboard back into the card.
    fn reply_inline(
        &mut self,
        _: &crate::keymap::ReplyInline,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::composer::{ComposeIntent, Composer};
        let Some(thread) = self.thread.as_ref().map(|t| t.detail.summary.key.clone()) else {
            return;
        };
        if let Some(reply) = &self.inline_reply
            && reply.thread == thread
        {
            let handle = reply.composer.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
            return;
        }
        let intent = ComposeIntent::Respond {
            thread: thread.clone(),
            mode: romail_core::model::ComposeMode::Reply,
        };
        let composer = cx.new(|cx| Composer::inline(intent, window, cx));
        let dismissed = cx.subscribe_in(
            &composer,
            window,
            |this, _, _: &gpui::DismissEvent, window, cx| {
                this.inline_reply = None;
                this.remeasure_footer();
                window.focus(&this.focus_handle, cx);
                cx.notify();
            },
        );
        let handle = composer.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        self.inline_reply = Some(InlineReply {
            thread,
            composer,
            _dismissed: dismissed,
        });
        self.remeasure_footer();
        cx.notify();
    }

    /// The footer row (the reply buttons) is drawn differently while a
    /// reply is written inline: its measured height is stale.
    fn remeasure_footer(&self) {
        if let Some(last) = self.rows.len().checked_sub(1) {
            self.list.remeasure_items(last..last + 1);
        }
    }

    /// Whether a reply is being written under the conversation.
    pub fn has_inline_reply(&self) -> bool {
        self.inline_reply.is_some()
    }

    /// The docked composer, for tests.
    pub fn inline_composer(&self) -> Option<Entity<crate::ui::composer::Composer>> {
        self.inline_reply
            .as_ref()
            .map(|reply| reply.composer.clone())
    }

    fn rebuild_header_chips(&mut self, cx: &App) {
        let mailbox = self.mailbox.read(cx);
        self.header_chips = self.thread.as_ref().map_or_else(Vec::new, |thread| {
            let summary = &thread.detail.summary;
            label_chips(
                summary,
                mailbox.labels(summary.key.account_id),
                None,
                mailbox.shared_labels(),
            )
        });
    }

    /// Load the open thread. `reset` is a different thread; otherwise the
    /// current one is refreshed in place (scroll position, expanded
    /// messages and open details are kept).
    fn load(&mut self, reset: bool, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let Some(key) = self.mailbox.read(cx).open_thread().cloned() else {
            self.cancel.cancel();
            self.thread = None;
            self.loading = false;
            self.fetching_bodies = false;
            self.error = None;
            self.header_chips.clear();
            self.marked_read = None;
            cx.notify();
            return;
        };
        if reset {
            // Downloads belong to the thread that asked for them.
            self.cancel.cancel();
            self.cancel = CancelToken::new();
            self.busy_attachments.clear();
        }
        self.loading = true;
        let service = self.service.clone();
        let me = self
            .mailbox
            .read(cx)
            .account(key.account_id)
            .map(|account| account.email.clone());
        cx.spawn(async move |this, cx| {
            // Draw what the cache has at once (headers, snippets, the bodies
            // already downloaded); the rest follows from the network.
            let (early_service, early_key, early_me) = (service.clone(), key.clone(), me.clone());
            let early = cx
                .background_spawn(async move {
                    load_cached_thread(early_service.as_ref(), &early_key, early_me.as_deref())
                })
                .await;
            if let Some(thread) = early {
                let current = this
                    .update(cx, |this, cx| {
                        if this.generation != generation {
                            return false;
                        }
                        this.fetching_bodies = true;
                        this.show(thread, cx);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !current {
                    return;
                }
            }
            let loaded = cx
                .background_spawn(async move { load_thread(service.as_ref(), &key, me.as_deref()) })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                this.fetching_bodies = false;
                match loaded {
                    Ok(thread) => this.show(thread, cx),
                    Err(error) => {
                        tracing::warn!(%error, "loading the thread failed");
                        // Keep a thread that is merely being refreshed.
                        let same = this.thread.as_ref().is_some_and(|thread| {
                            Some(&thread.detail.summary.key) == this.mailbox.read(cx).open_thread()
                        });
                        if !same {
                            this.thread = None;
                            this.header_chips.clear();
                        }
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Put a loaded thread on screen, carrying view state over when it is
    /// the thread already shown.
    fn show(&mut self, thread: LoadedThread, cx: &mut Context<Self>) {
        self.error = None;
        let same = self
            .thread
            .as_ref()
            .is_some_and(|old| old.detail.summary.key == thread.detail.summary.key);
        if same {
            let old = self.thread.as_ref().expect("checked above");
            let index_of = |id: &MessageId| {
                thread
                    .detail
                    .messages
                    .iter()
                    .position(|entry| &entry.message.id == id)
            };
            // Follow messages by id: a draft may have been inserted or sent.
            let remap = |set: &HashSet<usize>| -> HashSet<usize> {
                set.iter()
                    .filter_map(|ix| old.detail.messages.get(*ix))
                    .filter_map(|entry| index_of(&entry.message.id))
                    .collect()
            };
            let mut expanded = default_expanded(&thread.detail);
            for (index, entry) in thread.detail.messages.iter().enumerate() {
                let before = old
                    .detail
                    .messages
                    .iter()
                    .position(|o| o.message.id == entry.message.id);
                if let Some(before) = before {
                    expanded[index] = self.expanded.get(before).copied().unwrap_or(true);
                }
            }
            let cursor_id = old
                .detail
                .messages
                .get(self.message_cursor)
                .map(|entry| entry.message.id.clone());
            self.details_open = remap(&self.details_open);
            self.quotes_shown = remap(&self.quotes_shown);
            self.expanded = expanded;
            self.message_cursor = cursor_id
                .and_then(|id| index_of(&id))
                .unwrap_or_else(|| thread.detail.messages.len().saturating_sub(1));
            if let Some((message, chip)) = self.attachment_cursor {
                let still_there = thread
                    .messages
                    .get(message)
                    .is_some_and(|display| chip < display.attachments.len());
                if !still_there {
                    self.attachment_cursor = None;
                }
            }
        } else {
            self.expanded = default_expanded(&thread.detail);
            self.details_open.clear();
            self.quotes_shown.clear();
            self.attachment_cursor = None;
            // Start at the first message there is something new in.
            self.message_cursor = self.expanded.iter().position(|open| *open).unwrap_or(0);
            // A different conversation starts at the top.
            self.rows.clear();
            self.rows_key = RowsKey::default();
            self.list.reset(0);
            self.pending_scroll = (self.message_cursor > 0).then_some(self.message_cursor);
            self.marked_read = None;
            self.label_picker = None;
            self.link_picker = None;
            self.extras.close();
        }
        self.thread = Some(Arc::new(thread));
        self.rebuild_header_chips(cx);
    }

    // ---- scrolling ----

    fn scroll_lines(&mut self, lines: f32, cx: &mut Context<Self>) {
        self.sync_rows();
        self.list.scroll_by(px(56. * lines));
        cx.notify();
    }

    fn scroll_pages(&mut self, pages: f32, cx: &mut Context<Self>) {
        self.sync_rows();
        let height = f32::from(self.list.viewport_bounds().size.height).max(200.);
        self.list.scroll_by(px(height * 0.85 * pages));
        cx.notify();
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_lines(1., cx);
    }
    fn select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_lines(-1., cx);
    }
    fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_pages(1., cx);
    }
    fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_pages(-1., cx);
    }
    fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.sync_rows();
        self.list.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.),
        });
        self.message_cursor = 0;
        self.attachment_cursor = None;
        cx.notify();
    }
    fn select_last(&mut self, _: &SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        self.sync_rows();
        self.list.scroll_to_end();
        self.message_cursor = self.message_count().saturating_sub(1);
        self.attachment_cursor = None;
        cx.notify();
    }

    // ---- messages ----

    fn message_count(&self) -> usize {
        self.thread.as_ref().map_or(0, |t| t.detail.messages.len())
    }

    /// Move the message cursor, expand the message and bring it to the top.
    fn go_to_message(&mut self, index: usize, cx: &mut Context<Self>) {
        let count = self.message_count();
        if count == 0 {
            return;
        }
        self.message_cursor = index.min(count - 1);
        self.attachment_cursor = None;
        if let Some(open) = self.expanded.get_mut(self.message_cursor) {
            *open = true;
        }
        // Expanding changes the layout: scroll once it has been measured.
        self.pending_scroll = Some(self.message_cursor);
        cx.notify();
    }
    fn next_message(&mut self, _: &NextMessage, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_message(self.message_cursor + 1, cx);
    }
    fn prev_message(&mut self, _: &PrevMessage, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_message(self.message_cursor.saturating_sub(1), cx);
    }

    fn toggle_expanded(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(open) = self.expanded.get_mut(index) {
            *open = !*open;
            self.message_cursor = index;
            if self
                .attachment_cursor
                .is_some_and(|(message, _)| message == index)
            {
                self.attachment_cursor = None;
            }
            cx.notify();
        }
    }

    fn open_selected(&mut self, _: &OpenSelected, window: &mut Window, cx: &mut Context<Self>) {
        if self.thread.is_none() && self.error.is_some() {
            self.load(true, cx);
        } else if let Some((message, chip)) = self.attachment_cursor {
            self.run_attachment(message, chip, AttachmentIntent::Preview, window, cx);
        } else {
            self.toggle_expanded(self.message_cursor, cx);
        }
    }

    fn expand_all(&mut self, _: &ExpandAllMessages, _: &mut Window, cx: &mut Context<Self>) {
        self.expanded.iter_mut().for_each(|open| *open = true);
        cx.notify();
    }
    fn collapse_all(&mut self, _: &CollapseAllMessages, _: &mut Window, cx: &mut Context<Self>) {
        self.expanded.iter_mut().for_each(|open| *open = false);
        self.attachment_cursor = None;
        cx.notify();
    }

    fn toggle_quotes_of(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.quotes_shown.remove(&index) {
            self.quotes_shown.insert(index);
        }
        cx.notify();
    }
    fn toggle_quoted(&mut self, _: &ToggleQuotedText, _: &mut Window, cx: &mut Context<Self>) {
        let index = self.message_cursor;
        let has_folds = self
            .thread
            .as_ref()
            .and_then(|thread| thread.messages.get(index))
            .is_some_and(|message| !message.body.folds.is_empty());
        if has_folds {
            if let Some(open) = self.expanded.get_mut(index) {
                *open = true;
            }
            self.toggle_quotes_of(index, cx);
        }
    }

    fn toggle_details_of(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.details_open.remove(&index) {
            self.details_open.insert(index);
        }
        cx.notify();
    }
    fn toggle_details(&mut self, _: &ToggleDetails, _: &mut Window, cx: &mut Context<Self>) {
        if self.message_cursor < self.message_count() {
            if let Some(open) = self.expanded.get_mut(self.message_cursor) {
                *open = true;
            }
            self.toggle_details_of(self.message_cursor, cx);
        }
    }

    fn copy_message(&mut self, _: &CopyMessage, _: &mut Window, cx: &mut Context<Self>) {
        let Some(message) = self
            .thread
            .as_ref()
            .and_then(|thread| thread.messages.get(self.message_cursor))
        else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(message.body.to_plain_text()));
        toast::show(Toast::new("Copied the message text"), cx);
    }

    // ---- attachments ----

    /// Every attachment chip of the thread as `(message, chip)`.
    fn attachment_positions(&self) -> Vec<(usize, usize)> {
        self.thread.as_ref().map_or_else(Vec::new, |thread| {
            thread
                .messages
                .iter()
                .enumerate()
                .flat_map(|(message, display)| {
                    (0..display.attachments.len()).map(move |chip| (message, chip))
                })
                .collect()
        })
    }

    fn step_attachment(&mut self, delta: isize, cx: &mut Context<Self>) {
        let positions = self.attachment_positions();
        if positions.is_empty() {
            toast::show(Toast::new("This conversation has no attachments"), cx);
            return;
        }
        let next = match self
            .attachment_cursor
            .and_then(|current| positions.iter().position(|p| *p == current))
        {
            Some(current) => {
                (current as isize + delta).rem_euclid(positions.len() as isize) as usize
            }
            // Start from the current message, in the direction asked.
            None if delta > 0 => positions
                .iter()
                .position(|(message, _)| *message >= self.message_cursor)
                .unwrap_or(0),
            None => positions
                .iter()
                .rposition(|(message, _)| *message <= self.message_cursor)
                .unwrap_or(positions.len() - 1),
        };
        let (message, chip) = positions[next];
        self.message_cursor = message;
        if let Some(open) = self.expanded.get_mut(message) {
            *open = true;
        }
        self.attachment_cursor = Some((message, chip));
        self.pending_scroll = Some(message);
        cx.notify();
    }

    /// The attachment the attachment keys act on: the selected one, else
    /// the first of the current message.
    fn attachment_target(&self) -> Option<(usize, usize)> {
        self.attachment_cursor.or_else(|| {
            let message = self.message_cursor;
            self.thread
                .as_ref()
                .and_then(|thread| thread.messages.get(message))
                .filter(|display| !display.attachments.is_empty())
                .map(|_| (message, 0))
        })
    }

    fn attachment_key(
        &mut self,
        intent: AttachmentIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.attachment_target() {
            Some((message, chip)) => self.run_attachment(message, chip, intent, window, cx),
            None => {
                toast::show(Toast::new("This message has no attachments"), cx);
            }
        }
    }

    /// Fetch an attachment in the background, then preview, open or save it.
    fn run_attachment(
        &mut self,
        message_index: usize,
        chip: usize,
        intent: AttachmentIntent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.thread.clone() else {
            return;
        };
        let (Some(entry), Some(display)) = (
            thread.detail.messages.get(message_index),
            thread
                .messages
                .get(message_index)
                .and_then(|message| message.attachments.get(chip)),
        ) else {
            return;
        };
        let Some(attachment) = entry.message.attachments.get(display.index) else {
            return;
        };
        self.attachment_cursor = Some((message_index, chip));
        let name = display.name.clone();
        if display.risky && intent != AttachmentIntent::Save {
            toast::show(
                Toast::warning(format!(
                    "“{name}” can run code when opened, so Romail will not open or preview it. \
                     Press d to save it instead."
                )),
                cx,
            );
            cx.notify();
            return;
        }
        let busy_key = (entry.message.id.clone(), attachment.part_id.clone());
        if self.busy_attachments.contains(&busy_key) {
            return;
        }
        // Ask where to save before downloading: the dialog is the user's
        // answer to the key press, the download can run behind it.
        let destination = (intent == AttachmentIntent::Save)
            .then(|| cx.prompt_for_new_path(&attachments::default_save_dir(), Some(name.as_ref())));
        let (service, opener, cancel) = (
            self.service.clone(),
            self.opener.clone(),
            self.cancel.clone(),
        );
        let (account, message_id, part_id) = (
            entry.message.account_id,
            entry.message.id.clone(),
            attachment.part_id.clone(),
        );
        self.busy_attachments.insert(busy_key.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let fetch = cx.background_spawn({
                let cancel = cancel.clone();
                async move { service.fetch_attachment(account, &message_id, &part_id, &cancel) }
            });
            let destination = match destination {
                Some(receiver) => match receiver.await {
                    Ok(Ok(Some(path))) => Some(path),
                    // Dialog dismissed (or failed): nothing to do. The
                    // download finishes into the cache regardless.
                    _ => {
                        fetch.detach();
                        this.update(cx, |this, cx| {
                            this.busy_attachments.remove(&busy_key);
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                },
                None => None,
            };
            let outcome: Result<SharedString, String> = match fetch.await {
                Err(error) => Err(format!("Could not download “{name}”: {error}")),
                Ok(_) if cancel.is_cancelled() => Err(String::new()),
                Ok(path) => {
                    let name = name.clone();
                    cx.background_spawn(async move {
                        match (intent, destination) {
                            (AttachmentIntent::Save, Some(destination)) => {
                                attachments::save_copy(&path, &destination)
                                    .map(|_| {
                                        let folder = destination
                                            .parent()
                                            .and_then(|p| p.file_name())
                                            .map(|f| f.to_string_lossy().into_owned())
                                            .unwrap_or_default();
                                        SharedString::from(format!("Saved “{name}” to {folder}"))
                                    })
                                    .map_err(|error| format!("Could not save “{name}”: {error}"))
                            }
                            (AttachmentIntent::Open, _) => opener
                                .open(&path)
                                .map(|()| SharedString::default())
                                .map_err(|error| format!("Could not open “{name}”: {error}")),
                            _ => opener
                                .preview(&path)
                                .map(|()| SharedString::default())
                                .map_err(|error| format!("Could not preview “{name}”: {error}")),
                        }
                    })
                    .await
                }
            };
            this.update(cx, |this, cx| {
                this.busy_attachments.remove(&busy_key);
                match outcome {
                    Ok(message) if !message.is_empty() => {
                        toast::show(Toast::success(message), cx);
                    }
                    Err(message) if !message.is_empty() => {
                        toast::show(Toast::error(message), cx);
                    }
                    _ => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- pickers ----

    fn open_label_picker(&mut self, kind: PickerKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.thread.clone() else {
            return;
        };
        let summary = thread.detail.summary.clone();
        let view = cx
            .new(|cx| LabelPicker::new(kind, vec![summary.key.clone()], vec![summary], window, cx));
        let subscription =
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_pickers(window, cx);
            });
        window.focus(&view.focus_handle(cx), cx);
        self.link_picker = None;
        self.extras.close();
        self.label_picker = Some(HostedLabelPicker {
            view,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn open_link_picker(&mut self, _: &OpenLink, window: &mut Window, cx: &mut Context<Self>) {
        let Some(message) = self
            .thread
            .as_ref()
            .and_then(|thread| thread.messages.get(self.message_cursor))
        else {
            return;
        };
        if message.body.links.is_empty() {
            toast::show(Toast::new("This message has no links"), cx);
            return;
        }
        let (items, urls): (Vec<PickerItem>, Vec<SharedString>) = message
            .body
            .links
            .iter()
            .map(|(visible, link)| {
                let host = body::link_host(&link.url).unwrap_or_else(|| link.url.to_string());
                let item = PickerItem::new(
                    one_line(visible),
                    if link.mismatch {
                        format!("goes to {host}")
                    } else {
                        host
                    },
                )
                .icon(if link.mismatch {
                    IconName::Warning
                } else {
                    IconName::Send
                });
                (item, link.url.clone())
            })
            .unzip();
        let view = cx.new(|cx| {
            Picker::new("Open a link…", items, window, cx)
                .confirm_hint("open in the browser")
                .empty_text("No link matches")
        });
        let subscriptions = [
            cx.subscribe(&view, |this, _, event: &PickerEvent, cx| {
                let PickerEvent::Chosen { index, .. } = event else {
                    return;
                };
                let url = this
                    .link_picker
                    .as_ref()
                    .and_then(|hosted| hosted.urls.get(*index).cloned());
                // The user picked this link by name and destination.
                if let Some(url) = url.filter(|url| is_safe_link(url)) {
                    cx.open_url(&url);
                }
            }),
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_pickers(window, cx);
            }),
        ];
        window.focus(&view.focus_handle(cx), cx);
        self.label_picker = None;
        self.extras.close();
        self.link_picker = Some(HostedLinkPicker {
            view,
            urls,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    fn close_pickers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.label_picker.take().is_some()
            | self.link_picker.take().is_some()
            | self.extras.close();
        if open {
            // Back to where the dialog was asked for (the conversation
            // list, when the command came from there).
            let back = self
                .picker_return
                .take()
                .unwrap_or_else(|| self.focus_handle.clone());
            window.focus(&back, cx);
            cx.notify();
        }
    }

    /// One of the reader's dialogs (snooze, block, unsubscribe, labels,
    /// links) is on screen.
    pub fn has_dialog(&self) -> bool {
        self.label_picker.is_some() || self.link_picker.is_some() || self.extras.overlay().is_some()
    }

    /// Where the keyboard goes when the dialog on screen closes, instead of
    /// into the reader: for a dialog opened from another pane.
    pub fn return_focus_to(&mut self, handle: Option<FocusHandle>) {
        self.picker_return = handle;
    }

    // ---- rendering ----

    /// The pane is too narrow for the full toolbar and the long date.
    fn is_narrow(&self) -> bool {
        self.pane_width > 0. && self.pane_width < NARROW_PANE
    }

    fn render_toolbar(&self, starred: bool, cx: &App) -> impl IntoElement + use<> {
        let theme = Theme::get(cx);
        let key = |keys: &str| display_keys(keys);
        let divider = || div().w(px(1.)).h(px(16.)).mx(space::S1).bg(theme.border);
        // A narrow pane keeps the buttons without a duplicate: reply all and
        // forward are at the end of the conversation, label and move are
        // `l` and `v`.
        let narrow = self.is_narrow();
        div()
            .a11y("reader-toolbar", Role::Toolbar, "Conversation actions")
            .flex()
            .flex_none()
            .items_center()
            .gap(space::S0_5)
            .child(
                IconButton::new("reader-archive", IconName::Archive)
                    .tooltip("Archive", Some(&key("e")))
                    .action(Box::new(Archive)),
            )
            .child(
                IconButton::new("reader-trash", IconName::Trash)
                    .tooltip("Move to Trash", Some(&key("#")))
                    .action(Box::new(Trash)),
            )
            .child(
                IconButton::new("reader-unread", IconName::Mail)
                    .tooltip("Mark unread", Some(&key("shift-u")))
                    .action(Box::new(MarkUnread)),
            )
            .child(
                IconButton::new(
                    "reader-star",
                    if starred {
                        IconName::StarFilled
                    } else {
                        IconName::Star
                    },
                )
                .color(if starred {
                    theme.star
                } else {
                    theme.text_muted
                })
                .tooltip(if starred { "Unstar" } else { "Star" }, Some(&key("s")))
                .action(Box::new(ToggleStar)),
            )
            .when(!narrow, |el| {
                el.child(
                    IconButton::new("reader-label", IconName::Tag)
                        .tooltip("Label as…", Some(&key("l")))
                        .action(Box::new(ApplyLabel)),
                )
                .child(
                    IconButton::new("reader-move", IconName::Layers)
                        .tooltip("Move to…", Some(&key("v")))
                        .action(Box::new(MoveTo)),
                )
            })
            .child(
                IconButton::new("reader-snooze", IconName::Clock)
                    .tooltip("Snooze…", Some(&key("h")))
                    .action(Box::new(crate::keymap::Snooze)),
            )
            .child(divider())
            .child(
                IconButton::new("reader-reply", IconName::Reply)
                    .tooltip("Reply", Some(&key("r")))
                    .action(Box::new(Reply)),
            )
            .when(!narrow, |el| {
                el.child(
                    IconButton::new("reader-reply-all", IconName::ReplyAll)
                        .tooltip("Reply all", Some(&key("a")))
                        .action(Box::new(ReplyAll)),
                )
                .child(
                    IconButton::new("reader-forward", IconName::Forward)
                        .tooltip("Forward", Some(&key("f")))
                        .action(Box::new(Forward)),
                )
            })
            .child(divider())
            .child(
                IconButton::new("reader-summarize", IconName::Sparkles)
                    .tooltip("Summarize with AI", Some(&key("cmd-shift-s")))
                    .action(Box::new(AiSummarize)),
            )
            .when(!narrow, |el| {
                el.child(
                    IconButton::new("reader-sender", IconName::User)
                        .tooltip("About the sender", Some(&key("b")))
                        .action(Box::new(PeekSender)),
                )
                .child(
                    IconButton::new("reader-print", IconName::File)
                        .tooltip("Print or save as PDF", Some(&key("cmd-p")))
                        .action(Box::new(crate::keymap::Print)),
                )
            })
    }

    fn render_header(&self, thread: &LoadedThread, cx: &mut Context<Self>) -> AnyElement {
        let notices = self.render_notices(thread, cx);
        let theme = Theme::get(cx);
        let mailbox = self.mailbox.read(cx);
        let summary = &thread.detail.summary;
        let subject: SharedString = if summary.subject.trim().is_empty() {
            "(no subject)".into()
        } else {
            one_line(&summary.subject)
        };
        // Whose mail this is, when there is more than one account.
        let account = mailbox
            .account(summary.key.account_id)
            .filter(|_| mailbox.accounts().len() > 1)
            .map(|account| (account.tag().to_owned(), theme.account_tag(account)));
        let count = thread.detail.messages.len();
        // The line under the subject, as one sentence.
        let mut meta = format::count_noun(count as u64, "message", "messages");
        if let Some((tag, _)) = &account {
            meta = format!("Account {tag}, {meta}");
        }
        if !self.header_chips.is_empty() {
            let names: Vec<&str> = self
                .header_chips
                .iter()
                .map(|chip| chip.tooltip.as_ref())
                .collect();
            meta.push_str(&format!(", Labels: {}", names.join(", ")));
        }
        let chips = self.header_chips.iter().enumerate().map(|(n, chip)| {
            let pill = match chip.color {
                Some(color) => Chip::new(chip.text.clone()).color(color),
                None => Chip::new(chip.text.clone()),
            };
            div()
                .id(("reader-chip", n))
                .child(pill)
                .tooltip(tooltip::text(chip.tooltip.clone(), None))
        });
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(space::S2)
            .px(space::S6)
            .pt(space::S5)
            .pb(space::S3)
            .child(
                div()
                    .a11y_heading("reader-subject", 1, subject.clone())
                    .text_size(text::XL)
                    .line_height(px(26.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(subject),
            )
            .child(
                div()
                    .a11y_text("reader-meta", meta)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(space::S2)
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .when_some(account, |el, (tag, color)| {
                        el.child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(space::S1)
                                .text_color(theme.text_muted)
                                .child(div().size(px(7.)).rounded_full().bg(color))
                                .child(tag),
                        )
                    })
                    .child(format::count_noun(count as u64, "message", "messages"))
                    .children(chips),
            )
            .children(notices)
            .into_any_element()
    }

    fn render_attachments(
        &self,
        thread: &LoadedThread,
        index: usize,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let display = &thread.messages[index];
        let message = &thread.detail.messages[index].message;
        let chips = display.attachments.iter().enumerate().map(|(chip, item)| {
            let selected = self.attachment_cursor == Some((index, chip));
            let busy = message
                .attachments
                .get(item.index)
                .is_some_and(|attachment| {
                    self.busy_attachments
                        .contains(&(message.id.clone(), attachment.part_id.clone()))
                });
            let hover = theme.surface_hover;
            div()
                .a11y(
                    ("attachment", index * 1_000 + chip),
                    Role::Button,
                    format!(
                        "Attachment {}, {}{}",
                        item.name,
                        item.detail,
                        if item.risky {
                            ", can run code when opened"
                        } else {
                            ""
                        }
                    ),
                )
                .aria_selected(selected)
                .flex()
                .items_center()
                .gap(space::S2)
                .h(px(40.))
                .max_w(px(320.))
                .pl(space::S2)
                .pr(space::S1)
                .rounded(radius::MD)
                .border_1()
                .border_color(if selected && focused {
                    theme.border_focused
                } else if selected {
                    theme.border_strong
                } else {
                    theme.border
                })
                .when(selected, |el| el.bg(theme.selection_inactive))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    this.message_cursor = index;
                    this.run_attachment(index, chip, AttachmentIntent::Preview, window, cx);
                }))
                .tooltip(tooltip::text(
                    if item.risky {
                        "Can run code when opened: save only"
                    } else {
                        "Quick Look"
                    },
                    Some("↵"),
                ))
                .child(
                    Icon::new(if item.risky {
                        IconName::Warning
                    } else {
                        IconName::Paperclip
                    })
                    .size(px(14.))
                    .color(if item.risky {
                        theme.warning
                    } else {
                        theme.text_faint
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .text_size(text::SM)
                                .text_color(theme.text)
                                .child(item.name.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(if busy {
                                    SharedString::from("Downloading…")
                                } else {
                                    item.detail.clone()
                                }),
                        ),
                )
                .child(
                    IconButton::new(("attachment-save", index * 1_000 + chip), IconName::Archive)
                        .small()
                        .label(format!("Save {} as…", item.name))
                        .tooltip("Save as…", Some("d"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            window.focus(&this.focus_handle, cx);
                            this.message_cursor = index;
                            this.run_attachment(index, chip, AttachmentIntent::Save, window, cx);
                            cx.stop_propagation();
                        })),
                )
        });
        div()
            .flex()
            .flex_col()
            .gap(space::S2)
            .pt(space::S2)
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(a11y::text(
                        ("attachment-count", index),
                        format::count_noun(
                            display.attachments.len() as u64,
                            "attachment",
                            "attachments",
                        ),
                    )),
            )
            .child(div().flex().flex_wrap().gap(space::S2).children(chips))
            .into_any_element()
    }

    /// The border colour of a message card: the focus ring on the message
    /// the keys act on.
    fn card_ring(&self, index: usize, focused: bool, theme: &Theme) -> Hsla {
        if index == self.message_cursor && focused {
            theme.border_focused
        } else {
            theme.border
        }
    }

    /// One list row. A message card is drawn in segments (top, one per body
    /// block, bottom) that share the card's side borders and background.
    fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let (Some(row), Some(thread)) = (self.rows.get(ix).copied(), self.thread.clone()) else {
            return div().into_any_element();
        };
        let focused = self.focus_handle.is_focused(window);
        self.rows_drawn += 1;
        // A list item is sized to its content: the wrapper gives every row
        // the full width of the pane.
        div()
            .w_full()
            .child(self.render_row_content(row, &thread, focused, cx))
            .into_any_element()
    }

    fn render_row_content(
        &mut self,
        row: ReaderRow,
        thread: &Arc<LoadedThread>,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match row {
            ReaderRow::Header => self.render_header(thread, cx),
            ReaderRow::Summary => self.summary.clone().into_any_element(),
            ReaderRow::Footer => self.render_footer(cx),
            ReaderRow::Collapsed(index) | ReaderRow::MessageTop(index) => {
                if index < thread.messages.len() {
                    self.render_message(thread, index, focused, cx)
                } else {
                    div().into_any_element()
                }
            }
            ReaderRow::Body { message, row } => {
                let Some(display) = thread.messages.get(message) else {
                    return div().into_any_element();
                };
                let theme = Theme::get(cx).clone();
                let reader = cx.weak_entity();
                let on_toggle: Rc<ToggleQuotes> = Rc::new(move |_, window, cx| {
                    reader
                        .update(cx, |this, cx| {
                            window.focus(&this.focus_handle, cx);
                            this.message_cursor = message;
                            this.toggle_quotes_of(message, cx);
                        })
                        .ok();
                });
                body_text_style(div(), &theme)
                    .mx(space::S4)
                    .px(space::S4)
                    .pb(space::S2)
                    .border_l_1()
                    .border_r_1()
                    .border_color(self.card_ring(message, focused, &theme))
                    .bg(theme.surface)
                    .child(render_body_row(
                        &display.body,
                        row,
                        message,
                        self.quotes_shown.contains(&message),
                        &on_toggle,
                        cx,
                    ))
                    .into_any_element()
            }
            ReaderRow::MessageBottom(index) => {
                let Some(display) = thread.messages.get(index) else {
                    return div().into_any_element();
                };
                let theme = Theme::get(cx).clone();
                let has_attachments = !display.attachments.is_empty();
                div()
                    .mx(space::S4)
                    .mb(space::S2)
                    .px(space::S4)
                    .pb(if has_attachments {
                        space::S4
                    } else {
                        space::S2
                    })
                    .rounded_b(radius::LG)
                    .border_l_1()
                    .border_r_1()
                    .border_b_1()
                    .border_color(self.card_ring(index, focused, &theme))
                    .bg(theme.surface)
                    .when(has_attachments, |el| {
                        el.pt(space::S1)
                            .child(self.render_attachments(thread, index, focused, cx))
                    })
                    .into_any_element()
            }
        }
    }

    /// A collapsed message (the whole one-line card) or the top segment of
    /// an expanded one.
    fn render_message(
        &self,
        thread: &LoadedThread,
        index: usize,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let display = &thread.messages[index];
        let expanded = self.expanded.get(index).copied().unwrap_or(true);
        let ring: Hsla = self.card_ring(index, focused, &theme);
        let card = div()
            .flex()
            .flex_col()
            .flex_none()
            .mx(space::S4)
            .border_color(ring)
            .bg(theme.surface);
        let name_weight = if display.unread {
            FontWeight::BOLD
        } else {
            FontWeight::SEMIBOLD
        };
        let draft_tag = display.draft.then(|| {
            div()
                .flex_none()
                .text_size(text::XS)
                .text_color(theme.danger)
                .child("Draft")
        });
        if !expanded {
            // One line: who, what, when.
            let hover = theme.surface_hover;
            return card
                .mb(space::S2)
                .rounded(radius::LG)
                .border_1()
                .child(
                    div()
                        .a11y(
                            ("message-collapsed", index),
                            Role::Button,
                            format!(
                                "{}{}, {}, {}, collapsed message",
                                if display.draft { "Draft, " } else { "" },
                                display.from_name,
                                display.snippet,
                                display.date_full
                            ),
                        )
                        .aria_expanded(false)
                        .flex()
                        .items_center()
                        .gap(space::S3)
                        .h(px(44.))
                        .px(space::S4)
                        .rounded(radius::LG)
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            window.focus(&this.focus_handle, cx);
                            this.toggle_expanded(index, cx);
                        }))
                        .child(Avatar::new(display.from_name.clone()).size(px(22.)))
                        .child(
                            div()
                                .flex_none()
                                .max_w(px(180.))
                                .truncate()
                                .text_size(text::BASE)
                                .font_weight(name_weight)
                                .text_color(theme.text)
                                .child(display.from_name.clone()),
                        )
                        .children(draft_tag)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(text::SM)
                                .text_color(theme.text_faint)
                                .child(display.snippet.clone()),
                        )
                        .when(!display.attachments.is_empty(), |el| {
                            el.child(
                                Icon::new(IconName::Paperclip)
                                    .size(px(12.))
                                    .color(theme.text_faint),
                            )
                        })
                        .child(
                            div()
                                .flex_none()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(display.date_short.clone()),
                        ),
                )
                .into_any_element();
        }
        let details_open = self.details_open.contains(&index);
        // A heading per message: screen readers move between messages by
        // heading, and activating it collapses the message.
        let header = div()
            .a11y_heading(
                ("message-header", index),
                2,
                format!(
                    "{}{}{} <{}>, {}, {}",
                    if display.unread { "Unread, " } else { "" },
                    if display.draft { "Draft, " } else { "" },
                    display.from_name,
                    display.from_email,
                    display.recipients,
                    display.date_full
                ),
            )
            .aria_expanded(true)
            .flex()
            .items_center()
            .gap(space::S3)
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.toggle_expanded(index, cx);
            }))
            .child(Avatar::new(display.from_name.clone()).size(px(30.)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        // Everything here can shrink: in a narrow pane the
                        // address gives way first, then the name is cut
                        // short, and neither runs into the date.
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .min_w_0()
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_shrink_1()
                                    .min_w(px(48.))
                                    .max_w(px(260.))
                                    .truncate()
                                    .text_size(text::BASE)
                                    .font_weight(name_weight)
                                    .text_color(theme.text)
                                    .child(display.from_name.clone()),
                            )
                            .children(draft_tag)
                            .child(
                                div()
                                    .flex_1()
                                    .flex_basis(px(0.))
                                    .min_w_0()
                                    .truncate()
                                    .text_size(text::SM)
                                    .text_color(theme.text_faint)
                                    .child(display.from_email.clone()),
                            ),
                    )
                    .child(
                        div().flex().child(
                            div()
                                .a11y(
                                    ("message-recipients", index),
                                    Role::Button,
                                    "Recipient details",
                                )
                                .aria_expanded(details_open)
                                .aria_keyshortcuts("i")
                                .flex()
                                .items_center()
                                .gap(space::S1)
                                .min_w_0()
                                .text_size(text::SM)
                                .text_color(theme.text_faint)
                                .hover(|style| style.text_color(theme.text_muted))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    window.focus(&this.focus_handle, cx);
                                    this.message_cursor = index;
                                    this.toggle_details_of(index, cx);
                                    cx.stop_propagation();
                                }))
                                .tooltip(tooltip::text("Recipient details", Some("i")))
                                .child(div().min_w_0().truncate().child(display.recipients.clone()))
                                .child(
                                    Icon::new(if details_open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .size(px(10.))
                                    .color(theme.text_faint),
                                ),
                        ),
                    ),
            )
            .child(
                // The long date when there is room for it, else the short
                // one (the full date is in the details panel, `i`).
                div()
                    .flex_none()
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .child(if self.is_narrow() {
                        display.date_short.clone()
                    } else {
                        display.date_full.clone()
                    }),
            );
        let details = details_open.then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .p(space::S3)
                .rounded(radius::MD)
                .bg(theme.surface_hover)
                .text_size(text::SM)
                .children(
                    display
                        .details
                        .iter()
                        .enumerate()
                        .map(|(n, (label, value))| {
                            div()
                                .a11y_text(
                                    ("message-detail", index * 100 + n),
                                    format!("{label}: {value}"),
                                )
                                .flex()
                                .gap(space::S3)
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(64.))
                                        .text_color(theme.text_faint)
                                        .child(label.clone()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_color(theme.text_muted)
                                        .child(value.clone()),
                                )
                        }),
                )
        });
        let blocked = (display.body.blocked_remote_images > 0).then(|| {
            div()
                .flex()
                .items_center()
                .gap(space::S1_5)
                .text_size(text::XS)
                .text_color(theme.text_faint)
                .child(
                    Icon::new(IconName::Info)
                        .size(px(12.))
                        .color(theme.text_faint),
                )
                .child(a11y::text(
                    ("message-blocked", index),
                    format!(
                        "{} not loaded. Romail never loads remote content.",
                        format::count_noun(
                            u64::from(display.body.blocked_remote_images),
                            "remote image",
                            "remote images"
                        )
                    ),
                ))
        });
        // The body follows as list rows of its own; only the note that
        // there is none belongs to this segment.
        let no_body = display.body.is_empty().then(|| {
            let downloading = display.body_missing && self.fetching_bodies;
            div()
                .flex()
                .flex_col()
                .gap(space::S2)
                .text_size(text::BODY)
                .when(downloading && !display.snippet.is_empty(), |d| {
                    d.child(
                        div()
                            .text_color(theme.text_muted)
                            .child(display.snippet.clone()),
                    )
                })
                .child(div().text_color(theme.text_faint).child(a11y::text(
                    ("message-no-body", index),
                    if downloading {
                        "Downloading…"
                    } else if display.body_missing {
                        "This message has not been downloaded yet."
                    } else {
                        "(empty message)"
                    },
                )))
        });
        card.rounded_t(radius::LG)
            .border_t_1()
            .border_l_1()
            .border_r_1()
            .px(space::S4)
            .pt(space::S4)
            .pb(space::S3)
            .gap(space::S3)
            .child(header)
            .children(details)
            .children(blocked)
            .children(no_body)
            .into_any_element()
    }

    /// Reply entry points at the end of the conversation. A conversation
    /// that ends in a draft offers to continue it first.
    fn render_footer(&self, cx: &App) -> AnyElement {
        let _ = cx;
        // The reply being written sits right below: its buttons would only
        // be cut off by it, and they would start another reply.
        if self.inline_reply.is_some() {
            return div().h(space::S4).flex_none().into_any_element();
        }
        let ends_in_draft = self
            .thread
            .as_ref()
            .and_then(|thread| thread.messages.last())
            .is_some_and(|message| message.draft);
        let only_drafts = self
            .thread
            .as_ref()
            .is_some_and(|thread| thread.messages.iter().all(|message| message.draft));
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap(space::S2)
            .mx(space::S4)
            .mt(space::S1)
            .mb(space::S6)
            .when(ends_in_draft, |el| {
                el.child(
                    Button::new("reader-footer-edit-draft", "Edit draft")
                        .icon(IconName::Compose)
                        .primary()
                        .action(Box::new(crate::keymap::EditDraft)),
                )
            })
            // Replying to one's own unsent draft makes no sense.
            .when(!only_drafts, |el| {
                el.child(
                    Button::new("reader-footer-reply", "Reply")
                        .icon(IconName::Reply)
                        .key(display_keys("r"))
                        .action(Box::new(Reply)),
                )
                .child(
                    Button::new("reader-footer-reply-all", "Reply all")
                        .icon(IconName::ReplyAll)
                        .key(display_keys("a"))
                        .action(Box::new(ReplyAll)),
                )
                .child(
                    Button::new("reader-footer-forward", "Forward")
                        .icon(IconName::Forward)
                        .key(display_keys("f"))
                        .action(Box::new(Forward)),
                )
            })
            .into_any_element()
    }

    /// An Outbox or Scheduled entry: what it is, where it stands, and the
    /// server's whole answer when it failed (the list row cuts it off).
    fn render_entry(
        entry: &crate::ui::thread_list::views::OutboxRow,
        in_scheduled: bool,
        frame: gpui::Div,
        theme: &Theme,
    ) -> AnyElement {
        let hint = |keys: &str, label: &'static str| {
            div()
                .flex()
                .items_center()
                .gap(space::S2)
                .child(KeyHint::keys(keys))
                .child(label)
        };
        let failed = entry.is_failed();
        let title = if entry.subject.is_empty() {
            entry.title.clone()
        } else {
            entry.subject.clone()
        };
        let error = entry.entry.last_error.clone().filter(|_| failed);
        frame
            .child(
                Icon::new(if failed {
                    IconName::Warning
                } else {
                    IconName::Clock
                })
                .size(px(26.))
                .color(if failed {
                    theme.danger
                } else {
                    theme.text_muted
                }),
            )
            .child(
                div()
                    .text_color(theme.text)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(a11y::text("reader-entry-title", title)),
            )
            .child(
                div()
                    .max_w(px(420.))
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(a11y::text(
                        "reader-entry-detail",
                        format!("{} · {}", entry.detail, entry.state),
                    )),
            )
            .when_some(error, |el, error| {
                el.child(
                    div()
                        .max_w(px(420.))
                        .text_size(text::SM)
                        .text_color(theme.danger)
                        .child(a11y::text(
                            "reader-entry-error",
                            format!("The server said: {error}"),
                        )),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_center()
                    .gap_x(space::S5)
                    .gap_y(space::S2)
                    .pt(space::S2)
                    .text_size(text::SM)
                    // What the list's keys do here (`ThreadList`, `MailViews::activate`).
                    .when(in_scheduled, |el| {
                        el.child(hint("enter", "edit"))
                            .child(hint("#", "cancel sending"))
                    })
                    .when(!in_scheduled, |el| {
                        el.when(failed, |el| el.child(hint("enter", "try again")))
                            .child(hint("#", "discard"))
                    }),
            )
            .into_any_element()
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let hint = |keys: &str, label: &'static str| {
            div()
                .flex()
                .items_center()
                .gap(space::S2)
                .child(KeyHint::keys(keys))
                .child(label)
        };
        let frame = div()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(space::S3)
            .px(space::S6)
            .text_size(text::BASE)
            .text_color(theme.text_faint);
        if let Some(error) = &self.error {
            return frame
                .child(
                    Icon::new(IconName::Warning)
                        .size(px(26.))
                        .color(theme.danger),
                )
                .child(div().text_color(theme.text_muted).child(a11y::text(
                    "reader-error-title",
                    "Could not load this conversation",
                )))
                .child(
                    div()
                        .max_w(px(380.))
                        .text_size(text::SM)
                        .child(a11y::text("reader-error-detail", error.clone())),
                )
                .child(
                    Button::new("reader-retry", "Retry")
                        .key(display_keys("enter"))
                        .on_click(cx.listener(|this, _, _, cx| this.load(true, cx))),
                )
                .into_any_element();
        }
        if let Some((kind, entry)) = crate::ui::thread_list::views::MailViews::try_global(cx)
            .and_then(|views| {
                let views = views.read(cx);
                Some((views.kind()?, views.selected_entry()?))
            })
        {
            let scheduled = kind == crate::ui::thread_list::views::AuxKind::Scheduled;
            return Self::render_entry(&entry, scheduled, frame, &theme);
        }
        frame
            // The mark, quietly: decorative, the text below says it.
            .child(
                gpui::img(crate::brand::mark(theme.dark))
                    .flex_none()
                    .size(px(36.))
                    .opacity(0.7),
            )
            .child(a11y::text(
                "reader-empty",
                if self.loading {
                    "Loading…"
                } else {
                    "No conversation selected"
                },
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_center()
                    .max_w_full()
                    .gap_x(space::S5)
                    .gap_y(space::S2)
                    .pt(space::S2)
                    .text_size(text::SM)
                    .child(hint("j", "next"))
                    .child(hint("k", "previous"))
                    .child(hint("enter", "open"))
                    .child(hint("cmd-k", "commands")),
            )
            .into_any_element()
    }
}

impl Render for Reader {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let focused = self.focus_handle.is_focused(window);

        // Reading a thread marks it read: once per thread, when the reader
        // has focus (a later "mark unread" is left alone).
        if focused
            && let Some(thread) = &self.thread
            && thread.detail.summary.unread
            && self.marked_read.as_ref() != Some(&thread.detail.summary.key)
        {
            let key = thread.detail.summary.key.clone();
            self.marked_read = Some(key.clone());
            let mailbox = self.mailbox.clone();
            cx.defer(move |cx| {
                mailbox.update(cx, |mailbox, cx| {
                    mailbox.dispatch_quiet(
                        MailAction::SetRead {
                            threads: vec![key],
                            read: true,
                        },
                        cx,
                    );
                });
            });
        } else if focused
            && let Some(thread) = &self.thread
            && self.marked_read.is_none()
        {
            // Opened already read: remember it so a later "mark unread"
            // while reading sticks.
            self.marked_read = Some(thread.detail.summary.key.clone());
        }

        // A message to bring to the top of the pane.
        self.sync_rows();
        self.rows_drawn = 0;
        self.pane_width = f32::from(self.list.viewport_bounds().size.width);
        if let Some(message) = self.pending_scroll.take() {
            self.scroll_to_message(message);
        }

        let content = match self.thread.clone() {
            Some(thread) => {
                // Only the rows in (and just around) the pane are built and
                // laid out each frame, whatever the size of the bodies.
                let area = div()
                    .relative()
                    .size_full()
                    .child(
                        list(
                            self.list.clone(),
                            cx.processor(|this, ix: usize, window, cx| {
                                this.render_row(ix, window, cx)
                            }),
                        )
                        .size_full(),
                    )
                    .child(list_scrollbar(&self.list, cx));
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(36.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px(space::S3)
                            .border_b_1()
                            .border_color(theme.border)
                            .bg(theme.surface)
                            .child(self.render_toolbar(thread.detail.summary.starred, cx))
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(text::XS)
                                    .text_color(if self.error.is_some() {
                                        theme.danger
                                    } else {
                                        theme.text_faint
                                    })
                                    .children(
                                        if self.error.is_some() {
                                            Some("Could not refresh")
                                        } else if self.loading {
                                            Some("Loading…")
                                        } else {
                                            None
                                        }
                                        .map(|status| a11y::text("reader-status", status)),
                                    ),
                            ),
                    )
                    .child(div().flex_1().min_h_0().child(area))
                    .into_any_element()
            }
            None => self.render_empty(cx),
        };
        let reader = cx.weak_entity();
        let dismiss = move |window: &mut Window, cx: &mut App| {
            reader
                .update(cx, |reader, cx| reader.close_pickers(window, cx))
                .ok();
        };
        let picker = if let Some(view) = self.extras.overlay() {
            Some(picker::window_layer(view, dismiss, window, cx))
        } else if let Some(hosted) = &self.label_picker {
            Some(picker::window_layer(
                hosted.view.clone(),
                dismiss,
                window,
                cx,
            ))
        } else {
            self.link_picker
                .as_ref()
                .map(|hosted| picker::window_layer(hosted.view.clone(), dismiss, window, cx))
        };
        // The outer element carries no key context: a picker's text field
        // must not sit inside `MailNav`.
        let reader_name: SharedString = match &self.thread {
            Some(thread) if thread.detail.summary.subject.trim().is_empty() => {
                "Conversation".into()
            }
            Some(thread) => {
                format!("Conversation: {}", one_line(&thread.detail.summary.subject)).into()
            }
            None => "Conversation".into(),
        };
        let frame = div()
            .id("reader")
            .role(Role::Document)
            .aria_label(reader_name)
            .key_context(format!("{} {}", context::MAIL_NAV, context::READER).as_str())
            .track_focus(&self.focus_handle);
        // The inline reply sits under the conversation, outside `MailNav`:
        // letters typed into it are text, not mail shortcuts.
        let inline = self.inline_reply.as_ref().map(|reply| {
            div()
                .flex_none()
                .max_h(gpui::relative(0.6))
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.background)
                .p(space::S3)
                .child(reply.composer.clone())
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                crate::ui::thread_list::views::navigation(frame, &self.mailbox)
                    .on_action(cx.listener(Self::reply_inline))
                    .on_action(cx.listener(Self::snooze))
                    .on_action(cx.listener(Self::unsnooze))
                    .on_action(cx.listener(Self::toggle_mute))
                    .on_action(cx.listener(Self::print))
                    .on_action(cx.listener(Self::retry_failed))
                    .on_action(cx.listener(|this, _: &PeekSender, window, cx| {
                        this.peek_current_sender(window, cx);
                    }))
                    .on_action(
                        cx.listener(|this, _: &crate::keymap::Unsubscribe, window, cx| {
                            this.confirm_unsubscribe(window, cx);
                        }),
                    )
                    .on_action(
                        cx.listener(|this, _: &crate::keymap::BlockSender, window, cx| {
                            this.confirm_block_current(window, cx);
                        }),
                    )
                    .on_action(cx.listener(Self::select_next))
                    .on_action(cx.listener(Self::select_prev))
                    .on_action(cx.listener(Self::select_first))
                    .on_action(cx.listener(Self::select_last))
                    .on_action(cx.listener(Self::page_down))
                    .on_action(cx.listener(Self::page_up))
                    .on_action(cx.listener(Self::next_message))
                    .on_action(cx.listener(Self::prev_message))
                    .on_action(cx.listener(Self::open_selected))
                    .on_action(cx.listener(Self::expand_all))
                    .on_action(cx.listener(Self::collapse_all))
                    .on_action(cx.listener(Self::toggle_quoted))
                    .on_action(cx.listener(Self::toggle_details))
                    .on_action(cx.listener(Self::copy_message))
                    .on_action(cx.listener(Self::open_link_picker))
                    .on_action(cx.listener(|this, _: &NextAttachment, _, cx| {
                        this.step_attachment(1, cx);
                    }))
                    .on_action(cx.listener(|this, _: &PrevAttachment, _, cx| {
                        this.step_attachment(-1, cx);
                    }))
                    .on_action(cx.listener(|this, _: &SaveAttachment, window, cx| {
                        this.attachment_key(AttachmentIntent::Save, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &OpenAttachment, window, cx| {
                        this.attachment_key(AttachmentIntent::Open, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &ApplyLabel, window, cx| {
                        this.open_label_picker(PickerKind::Label, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &MoveTo, window, cx| {
                        this.open_label_picker(PickerKind::Move, window, cx);
                    }))
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .bg(theme.background)
                    .child(content),
            )
            .children(inline)
            .children(picker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use romail_core::{AccountId, LabelId, Message, MessageBody, ThreadId, ThreadSummary};

    fn message(id: &str, unread: bool) -> MessageWithBody {
        MessageWithBody {
            message: Message {
                unsubscribe: None,
                account_id: AccountId(1),
                id: MessageId::new(id),
                thread_id: ThreadId::new("t"),
                from: Address::new("Maya Okafor", "maya@example.com"),
                to: vec![
                    Address::new("Ada Lovelace", "ada@example.com"),
                    Address::new("Jonas Weber", "jonas@example.com"),
                ],
                cc: vec![
                    Address::new("Priya Shah", "priya@example.com"),
                    Address::bare("ops@example.com"),
                ],
                bcc: Vec::new(),
                reply_to: vec![Address::bare("replies@example.com")],
                subject: "Launch\nplan".into(),
                snippet: String::new(),
                date: Timestamp::from_millis(1_770_000_000_000),
                label_ids: if unread {
                    vec![LabelId::new("UNREAD")]
                } else {
                    Vec::new()
                },
                size_estimate: 0,
                rfc822_message_id: None,
                in_reply_to: None,
                references: Vec::new(),
                attachments: Vec::new(),
                history_id: None,
            },
            body: Some(MessageBody {
                plain: Some("Hello".into()),
                html: None,
            }),
        }
    }

    fn detail(unread: &[bool]) -> ThreadDetail {
        ThreadDetail {
            summary: ThreadSummary {
                local: Default::default(),
                key: ThreadKey::new(AccountId(1), "t"),
                subject: "Launch plan".into(),
                snippet: String::new(),
                participants: Vec::new(),
                last_date: Timestamp::from_millis(0),
                message_count: unread.len() as u32,
                unread: unread.iter().any(|u| *u),
                starred: false,
                important: false,
                has_attachments: false,
                has_draft: false,
                label_ids: Vec::new(),
            },
            messages: unread
                .iter()
                .enumerate()
                .map(|(ix, unread)| message(&format!("m{ix}"), *unread))
                .collect(),
        }
    }

    #[test]
    fn read_messages_start_collapsed_unread_and_newest_expanded() {
        assert_eq!(
            default_expanded(&detail(&[false, false, false])),
            vec![false, false, true]
        );
        assert_eq!(
            default_expanded(&detail(&[false, true, false, true])),
            vec![false, true, false, true]
        );
        assert_eq!(default_expanded(&detail(&[false])), vec![true]);
        assert!(default_expanded(&detail(&[])).is_empty());
    }

    #[test]
    fn message_display_is_precomputed() {
        let entry = message("m0", true);
        let display = MessageDisplay::build(
            &entry,
            &sample::rich_body(),
            Some("ADA@example.com"),
            Timestamp::from_millis(1_770_000_000_000),
        );
        assert_eq!(display.from_name.as_ref(), "Maya Okafor");
        assert_eq!(display.from_email.as_ref(), "maya@example.com");
        assert_eq!(display.recipients.as_ref(), "to me, Jonas, Priya +1");
        assert!(display.unread && !display.draft && !display.body_missing);
        // No snippet from the server: the first line of the body stands in.
        assert!(
            display.snippet.starts_with("Launch checklist"),
            "{}",
            display.snippet
        );
        assert!(!display.snippet.contains('\n'));
        let labels: Vec<&str> = display.details.iter().map(|(l, _)| l.as_ref()).collect();
        assert_eq!(labels, ["From", "To", "Cc", "Reply-To", "Date", "Subject"]);
        assert_eq!(
            display.details[0].1.as_ref(),
            "Maya Okafor <maya@example.com>"
        );
        assert!(display.details[1].1.contains("jonas@example.com"));
        assert_eq!(display.details[5].1.as_ref(), "Launch plan");
        // The sample body: its trailing quote folds with the attribution,
        // the mismatched link is flagged, remote images are counted.
        assert_eq!(display.body.folds.len(), 1);
        assert_eq!(display.body.blocked_remote_images, 3);
        let flagged: Vec<&str> = display
            .body
            .links
            .iter()
            .filter(|(_, link)| link.mismatch)
            .map(|(visible, _)| visible.as_ref())
            .collect();
        assert_eq!(flagged, ["accounts.example.com"]);
        assert_eq!(display.body.links.len(), 3);

        let mut missing = message("m1", false);
        missing.body = None;
        missing.message.to.clear();
        missing.message.cc.clear();
        let display = MessageDisplay::build(
            &missing,
            &RenderedBody::default(),
            None,
            Timestamp::from_millis(0),
        );
        assert!(display.body_missing && display.body.is_empty());
        assert_eq!(display.recipients.as_ref(), "to undisclosed recipients");
    }
}
