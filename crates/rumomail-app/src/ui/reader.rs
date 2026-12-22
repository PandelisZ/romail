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
//! **Security:** the readable view never renders HTML or fetches anything.
//! It draws the sanitised block model that `MailService::render_body`
//! returns. The one exception, on by default: with Settings > Reading
//! "Show emails as designed" (or "Designed" on the toolbar's switch), an
//! HTML message is laid out by litehtml and drawn by the app instead
//! ([`designed`]: sanitised, nothing runs, no style sheet or font is
//! fetched; remote images unless "Load remote images" is off). Links open
//! only on a click or through the `w` picker and only for `http`, `https`,
//! `mailto` (and `tel` from a message shown as designed); attachments are fetched, previewed, opened or saved
//! only when asked, and files that would run code are never opened
//! (`ARCHITECTURE.md` §6, [`attachments`]).
//!
//! Entry points: [`Reader::new`], [`Reader::thread`], [`render_body`].

pub mod attachments;
pub mod body;
pub mod designed;
pub mod extras;
pub mod home;
pub mod inline_images;
pub mod nested;
pub mod sample;
pub mod warm;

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
use crate::ui::components::motion;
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
    FontWeight, Global, Hsla, KeyBinding, ListAlignment, ListOffset, ListState, Pixels, Role,
    SharedString, Subscription, Transformation, Window, actions, canvas, div, list, prelude::*, px,
    radians,
};
use rumomail_core::identity::Me;
use rumomail_core::mutation::MailAction;
use rumomail_core::service::MailService;
use rumomail_core::{
    Address, CancelToken, MessageId, MessageWithBody, RenderOptions, RenderedBody, ThreadDetail,
    ThreadKey, Timestamp,
};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

actions!(
    rumomail_reader,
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
        crate::keymap::bind_local_keys(cx, key_bindings());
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
    /// The HTML part to show as designed (full HTML), when there is one
    /// and "Prefer plain text" does not pick the plain part instead. Kept
    /// raw (untrusted); only [`designed`] reads it.
    pub html: Option<Arc<str>>,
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
    /// (R7) The `cid:` images the bodies show, to fetch after the thread is
    /// on screen.
    pub inline_requests: Vec<inline_images::InlineRequest>,
    /// Messages shown as designed, laid out with the thread (empty until
    /// [`designed::prelay`] ran; `None` for the others).
    pub prelaid: Vec<Option<Arc<designed::Prelaid>>>,
}

/// The Designed / Readable switch: segment width and the gap between.
const VIEW_SWITCH_SEGMENT: f32 = 30.;
const VIEW_SWITCH_GAP: f32 = 2.;

/// Space between a message card and the pane's sides.
pub(crate) const CARD_MARGIN: Pixels = space::S3;

/// A recipient-details panel on its way open or closed: the spring, and
/// the panel's natural height as last laid out (0 until measured).
struct DetailsMotion {
    presence: motion::Presence,
    natural: Rc<Cell<f32>>,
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
    /// The body of a message shown as designed (full HTML): one row, the
    /// laid-out page as tall as its content.
    Designed(usize),
    MessageBottom(usize),
    Footer,
}

impl ReaderRow {
    fn message(&self) -> Option<usize> {
        match self {
            ReaderRow::Collapsed(m)
            | ReaderRow::MessageTop(m)
            | ReaderRow::Designed(m)
            | ReaderRow::MessageBottom(m) => Some(*m),
            ReaderRow::Body { message, .. } => Some(*message),
            _ => None,
        }
    }
}

/// Flatten a conversation into list rows. `designed` marks the messages
/// shown as designed (full HTML); missing entries are readable.
pub fn build_rows(
    messages: &[MessageDisplay],
    expanded: &[bool],
    quotes_shown: &HashSet<usize>,
    designed: &[bool],
) -> Vec<ReaderRow> {
    let mut rows = vec![ReaderRow::Header, ReaderRow::Summary];
    for (index, display) in messages.iter().enumerate() {
        if !expanded.get(index).copied().unwrap_or(true) {
            rows.push(ReaderRow::Collapsed(index));
            continue;
        }
        rows.push(ReaderRow::MessageTop(index));
        if designed.get(index).copied().unwrap_or(false) {
            rows.push(ReaderRow::Designed(index));
            rows.push(ReaderRow::MessageBottom(index));
            continue;
        }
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
    designed: Vec<bool>,
}

/// Height assumed for rows that have not been drawn yet (scrollbar extent
/// and long jumps); a row gets its real height the first time it is laid out.
const ROW_HEIGHT_HINT: f32 = 56.;
/// Rows kept laid out above and below the pane, so scrolling does not pop.
const LIST_OVERDRAW: f32 = 400.;
/// Below this pane width the toolbar drops its duplicated buttons and the
/// message header shows the short date.
const NARROW_PANE: f32 = 460.;

/// The checked conversations, for the selection summary (A15).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionSummary {
    pub count: usize,
    /// Subject and sender of the first few, for the stacked cards.
    pub cards: Vec<(SharedString, SharedString)>,
}

/// Cards drawn in the selection summary's stack.
const SUMMARY_CARDS: usize = 3;

/// A hidden toolbar action in the "…" menu: label, icon, keys, action.
type OverflowItem = (SharedString, IconName, String, Box<dyn gpui::Action>);

/// One action of the reader's toolbar (A8).
struct ToolbarItem {
    id: &'static str,
    icon: IconName,
    label: &'static str,
    keys: &'static str,
    action: Box<dyn gpui::Action>,
}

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
fn recipients_line(to: &[Address], cc: &[Address], me: Option<&Me>) -> String {
    const SHOWN: usize = 3;
    let all: Vec<&Address> = to.iter().chain(cc).collect();
    if all.is_empty() {
        return "to undisclosed recipients".to_owned();
    }
    let names: Vec<&str> = all
        .iter()
        .take(SHOWN)
        .map(|address| {
            if me.is_some_and(|me| me.is_me(&address.email)) {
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
        me: Option<&Me>,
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
            html: None,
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
    me: Option<&Me>,
    options: &RenderOptions,
) -> rumomail_core::Result<LoadedThread> {
    Ok(prepare_thread(
        service,
        service.load_thread(key)?,
        me,
        options,
    ))
}

/// The cached thread, ready to draw, when some of its bodies still have to
/// be downloaded (`None` when it is complete or not cached: then the full
/// load is just as fast).
fn load_cached_thread(
    service: &dyn MailService,
    key: &ThreadKey,
    me: Option<&Me>,
    options: &RenderOptions,
) -> Option<LoadedThread> {
    let detail = service.load_thread_cached(key).ok().flatten()?;
    let incomplete = detail
        .messages
        .iter()
        .any(|entry| entry.body.is_none() && !entry.message.id.is_local());
    incomplete.then(|| prepare_thread(service, detail, me, options))
}

/// The HTML a message would show as designed: its HTML part, unless
/// "Prefer plain text" picks a plain part it has, or it is too large.
pub fn designed_source(
    body: &rumomail_core::MessageBody,
    options: &RenderOptions,
) -> Option<Arc<str>> {
    let html = body
        .html
        .as_deref()
        .filter(|html| !html.trim().is_empty())?;
    let has_plain = body
        .plain
        .as_deref()
        .is_some_and(|plain| !plain.trim().is_empty());
    if (options.prefer_plain && has_plain) || html.len() > designed::MAX_DOCUMENT_BYTES {
        return None;
    }
    Some(Arc::from(html))
}

fn prepare_thread(
    service: &dyn MailService,
    detail: ThreadDetail,
    me: Option<&Me>,
    options: &RenderOptions,
) -> LoadedThread {
    // (R1) The display form prefers the HTML part; quoting and AI context
    // keep using `render_body` (the plain part).
    #[allow(unused_mut)]
    let mut bodies: Vec<RenderedBody> = detail
        .messages
        .iter()
        .map(|message| {
            message
                .body
                .as_ref()
                .map(|body| service.render_body_with(body, options))
                .unwrap_or_default()
        })
        .collect();
    // Looking at the rich rendering needs a body the demo data does not have.
    #[cfg(feature = "screenshot")]
    if rumomail_core::config::env::var_os("RUMOMAIL_READER_SAMPLE").is_some()
        && let Some(last) = bodies.last_mut()
    {
        *last = match rumomail_core::config::env::var_result("RUMOMAIL_READER_SAMPLE") {
            // A path: render that message (a corpus .eml) as the reader
            // would, for screenshots of real mail.
            Ok(path) if path.ends_with(".eml") => sample::eml_body(&path, options),
            _ => sample::rich_body(),
        };
    }
    let now = Timestamp::now();
    let messages: Vec<MessageDisplay> = detail
        .messages
        .iter()
        .zip(&bodies)
        .map(|(entry, rendered)| {
            let mut display = MessageDisplay::build(entry, rendered, me, now);
            display.html = entry
                .body
                .as_ref()
                .and_then(|body| designed_source(body, options));
            display
        })
        .collect();
    // A corpus `.eml` sample is shown as designed from its own HTML part.
    #[cfg(feature = "screenshot")]
    let mut messages = messages;
    #[cfg(feature = "screenshot")]
    if let Ok(path) = rumomail_core::config::env::var_result("RUMOMAIL_READER_SAMPLE")
        && path.ends_with(".eml")
        && let Some(last) = messages.last_mut()
    {
        last.html =
            sample::eml_message_body(&path).and_then(|body| designed_source(&body, options));
    }
    let prepared: Vec<&PreparedBody> = messages.iter().map(|m| &m.body).collect();
    #[allow(unused_mut)]
    let mut inline_requests = inline_images::requests(&detail, &prepared);
    // A corpus `.eml` sample brings its own inline parts.
    #[cfg(feature = "screenshot")]
    if let Ok(path) = rumomail_core::config::env::var_result("RUMOMAIL_READER_SAMPLE")
        && path.ends_with(".eml")
        && let (Some(entry), Some(display)) = (detail.messages.last(), messages.last())
    {
        inline_requests.extend(sample::eml_inline_requests(
            &path,
            entry.message.account_id,
            &entry.message.id,
            &display.body,
        ));
    }
    // Only the prepared form is drawn; do not keep the raw text and the
    // intermediate block model alive next to it.
    drop(bodies);
    let mut detail = detail;
    for entry in &mut detail.messages {
        entry.body = None;
    }
    LoadedThread {
        detail,
        messages,
        inline_requests,
        prelaid: Vec::new(),
    }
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
    /// Message text in those rows (see [`Reader::text_bytes_drawn`]).
    text_bytes_drawn: usize,
    /// Width of the pane at the last draw. Read in `render`, never while
    /// the list lays its rows out (its state is borrowed then).
    pane_width: f32,
    /// Room the window controls take in the top row when the reader
    /// starts the window (see `crate::ui::chrome`), as of the last frame.
    leading_width: f32,
    /// Whether the window has no room for the list beside the reader (A8):
    /// the toolbar then leads with a back button.
    list_hidden: bool,
    /// The toolbar's "…" menu of actions that did not fit (A8).
    toolbar_menu: Option<Entity<crate::ui::components::ContextMenu>>,
    /// While several conversations are checked: what the reader shows
    /// instead of one (A15).
    selection_summary: Option<SelectionSummary>,
    selection_generation: u64,
    thread: Option<Arc<LoadedThread>>,
    /// The user's addresses the open conversation was drawn with.
    me_emails: Vec<String>,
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
    /// Details panels sliding open or closed (only while they move).
    details_motion: HashMap<usize, DetailsMotion>,
    /// The Designed / Readable switch's highlight: 0 Designed, 1 Readable.
    view_switch: motion::Animated,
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
    /// (R7) Decoded `cid:` images of the open conversation.
    pictures: inline_images::ThreadPictures,
    /// Bumped when the conversation changes: late pictures of the one left
    /// are dropped.
    pictures_generation: u64,
    /// The thread's `cid:` images; fetched when their message is expanded.
    inline_requests: Vec<inline_images::InlineRequest>,
    /// `expanded` when the pictures to fetch were last worked out.
    pictures_for: Vec<bool>,
    /// (R11) Attached messages opened in place: `(message, part id)`.
    nested: std::collections::HashMap<(MessageId, String), nested::NestedState>,
    /// Full HTML ([`designed`]): what the reader knows about it.
    designed: designed::DesignedState,
    /// The conversations near the list's cursor, made ready to show
    /// ([`warm`]).
    warm: warm::WarmState,
    /// What the pane shows with no conversation open ([`home`]).
    home: Entity<home::Home>,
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
        let focus_handle = cx.focus_handle();
        let home = {
            let focus = focus_handle.clone();
            cx.new(|cx| home::Home::new(focus, cx))
        };
        let me_emails = mailbox.read(cx).me().emails();
        let mut this = Self {
            focus_handle,
            home,
            picker_return: None,
            service: AppState::service(cx),
            mailbox,
            list: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
            rows: Vec::new(),
            rows_key: RowsKey::default(),
            rows_drawn: 0,
            text_bytes_drawn: 0,
            pane_width: 0.,
            leading_width: 0.,
            list_hidden: false,
            toolbar_menu: None,
            selection_summary: None,
            selection_generation: 0,
            me_emails,
            thread: None,
            loading: false,
            fetching_bodies: false,
            error: None,
            generation: 0,
            message_cursor: 0,
            expanded: Vec::new(),
            details_open: HashSet::new(),
            details_motion: HashMap::new(),
            view_switch: motion::Animated::new(0., motion::SpringConfig::SNAPPY),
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
            pictures: inline_images::ThreadPictures::default(),
            pictures_generation: 0,
            inline_requests: Vec::new(),
            pictures_for: Vec::new(),
            nested: Default::default(),
            designed: designed::DesignedState::new(),
            warm: warm::WarmState::default(),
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

    /// Home: what the pane shows with no conversation open.
    pub fn home(&self) -> &Entity<home::Home> {
        &self.home
    }

    /// Whether the pane shows Home now: no conversation open or loading,
    /// no selection summary, no Outbox or Scheduled entry, no error, and
    /// `[reading] home` on.
    pub fn shows_home(&self, cx: &App) -> bool {
        self.thread.is_none()
            && self.selection_summary.is_none()
            && self.error.is_none()
            && self.mailbox.read(cx).open_thread().is_none()
            && AppState::get(cx).config.reading.home
            && !crate::ui::thread_list::views::MailViews::try_global(cx).is_some_and(|views| {
                let views = views.read(cx);
                views.kind().is_some() && views.selected_entry().is_some()
            })
    }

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

    /// How far open a recipient-details panel is while it slides (0..1);
    /// `None` at rest.
    pub fn details_sliding(&self, message: usize) -> Option<f32> {
        self.details_motion
            .get(&message)
            .map(|entry| entry.presence.progress())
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
    /// Width of the pane at the last draw (tests).
    pub fn pane_width(&self) -> f32 {
        self.pane_width
    }

    /// Whether the list was off screen at the last draw (A8, tests).
    pub fn list_hidden(&self) -> bool {
        self.list_hidden
    }

    pub fn rows_drawn(&self) -> usize {
        self.rows_drawn
    }

    /// The bytes of message text in the rows built for the frame drawn
    /// last: the text that frame shaped or looked up (performance tests).
    pub fn text_bytes_drawn(&self) -> usize {
        self.text_bytes_drawn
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
        let designed: Vec<bool> = (0..thread.messages.len())
            .map(|index| self.shows_designed_in(&thread, index))
            .collect();
        let key = RowsKey {
            thread: Arc::as_ptr(&thread) as usize,
            expanded: self.expanded.clone(),
            quotes: sorted(&self.quotes_shown),
            details: sorted(&self.details_open),
            designed,
        };
        if key == self.rows_key {
            return;
        }
        let top = self.list.logical_scroll_top();
        let anchor = self.rows.get(top.item_ix).copied();
        self.rows = build_rows(
            &thread.messages,
            &self.expanded,
            &self.quotes_shown,
            &key.designed,
        );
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
            MailboxEvent::UpcomingChanged => self.warm_upcoming_changed(cx),
            MailboxEvent::ThreadsChanged(changes) => {
                self.warm_threads_changed(changes, cx);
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
                if matches!(event, MailboxEvent::AccountsChanged) {
                    // An address that became (or stopped being) one of the
                    // user's reads "me" (or its name): draw the open
                    // conversation again.
                    let me = mailbox.read(cx).me().emails();
                    if me != self.me_emails {
                        self.me_emails = me;
                        self.warm_me_changed(cx);
                        if self.thread.is_some() {
                            self.load(false, cx);
                        }
                    }
                }
                self.rebuild_header_chips(cx);
                cx.notify();
            }
            MailboxEvent::SelectionChanged => self.load_selection_summary(cx),
            _ => {}
        }
    }

    /// The selection summary in effect (tests).
    pub fn selection_summary(&self) -> Option<&SelectionSummary> {
        self.selection_summary.as_ref()
    }

    /// (A15) Several conversations checked: summarise them instead of
    /// showing one. The subjects come from the store, off the UI thread.
    fn load_selection_summary(&mut self, cx: &mut Context<Self>) {
        let selection = self.mailbox.read(cx).selection().to_vec();
        self.selection_generation += 1;
        if selection.len() < 2 {
            if self.selection_summary.take().is_some() {
                cx.notify();
            }
            return;
        }
        let count = selection.len();
        let generation = self.selection_generation;
        // The count shows at once; the cards follow.
        let cards = self
            .selection_summary
            .as_ref()
            .map(|s| s.cards.clone())
            .unwrap_or_default();
        self.selection_summary = Some(SelectionSummary { count, cards });
        cx.notify();
        let service = self.service.clone();
        let keys: Vec<ThreadKey> = selection.into_iter().take(SUMMARY_CARDS).collect();
        cx.spawn(async move |this, cx| {
            let summaries = cx
                .background_spawn(async move { service.store().get_thread_summaries(&keys) })
                .await
                .unwrap_or_default();
            this.update(cx, |this, cx| {
                if this.selection_generation != generation {
                    return;
                }
                if let Some(summary) = &mut this.selection_summary {
                    summary.cards = summaries
                        .iter()
                        .map(|t| {
                            let subject = if t.subject.trim().is_empty() {
                                "(no subject)".into()
                            } else {
                                one_line(&t.subject)
                            };
                            let from = t
                                .participants
                                .first()
                                .map(|a| a.display().to_owned())
                                .unwrap_or_default();
                            (subject, from.into())
                        })
                        .collect();
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// (A15) What the reader shows while several conversations are
    /// checked: a stack of their cards, the count, and what can be done to
    /// all of them, with keys.
    fn render_selection_summary(&self, summary: &SelectionSummary, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        let stack_height = 64. + 8. * (summary.cards.len().max(1) - 1) as f32;
        let mut stack = div().relative().w(px(300.)).h(px(stack_height));
        // Back cards first, each a little narrower and higher.
        for (n, (subject, from)) in summary.cards.iter().enumerate().rev() {
            let inset = 12. * n as f32;
            stack = stack.child(
                div()
                    .absolute()
                    .top(px(8. * (summary.cards.len() - 1 - n) as f32))
                    .left(px(inset))
                    .right(px(inset))
                    .h(px(56.))
                    .px(space::S3)
                    .py(space::S2)
                    .flex()
                    .flex_col()
                    .justify_center()
                    .rounded(radius::LG)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.surface_raised)
                    .when(n > 0, |el| el.opacity(0.6))
                    .child(
                        div()
                            .text_size(text::BASE)
                            .text_color(theme.text)
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(subject.clone()),
                    )
                    .child(
                        div()
                            .text_size(text::SM)
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(from.clone()),
                    ),
            );
        }
        let button = |id: &'static str,
                      label: &'static str,
                      icon: IconName,
                      keys: &str,
                      action: Box<dyn gpui::Action>| {
            Button::new(id, label)
                .icon(icon)
                .key(display_keys(keys))
                .action(action)
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(space::S4)
            .px(space::S6)
            .child(stack)
            .child(
                div()
                    .text_size(text::XL)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(a11y::text(
                        "reader-selection-count",
                        format!(
                            "{} selected",
                            format::count_noun(
                                summary.count as u64,
                                "conversation",
                                "conversations"
                            )
                        ),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_center()
                    .gap(space::S2)
                    .max_w(px(460.))
                    .child(button(
                        "reader-selection-archive",
                        "Archive",
                        IconName::Archive,
                        "e",
                        Box::new(Archive),
                    ))
                    .child(button(
                        "reader-selection-trash",
                        "Trash",
                        IconName::Trash,
                        "#",
                        Box::new(Trash),
                    ))
                    .child(button(
                        "reader-selection-read",
                        "Mark read",
                        IconName::MailOpen,
                        "shift-i",
                        Box::new(crate::keymap::MarkRead),
                    ))
                    .child(button(
                        "reader-selection-label",
                        "Label…",
                        IconName::Tag,
                        "l",
                        Box::new(ApplyLabel),
                    ))
                    .child(button(
                        "reader-selection-move",
                        "Move…",
                        IconName::Layers,
                        "v",
                        Box::new(MoveTo),
                    ))
                    .child(button(
                        "reader-selection-snooze",
                        "Snooze…",
                        IconName::Clock,
                        "h",
                        Box::new(crate::keymap::Snooze),
                    )),
            )
            .child(
                Button::new("reader-selection-clear", "Clear selection")
                    .ghost()
                    .small()
                    .key(display_keys("escape"))
                    .action(Box::new(crate::keymap::ClearSelection)),
            )
            .into_any_element()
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
            mode: rumomail_core::model::ComposeMode::Reply,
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
            self.drop_pictures(cx);
            self.nested.clear();
            self.designed.reset();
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
            // Warmed ([`warm`]): shown finished in the next frame.
            if let Some(entry) = self.take_warm(&key, cx) {
                self.loading = false;
                self.fetching_bodies = false;
                self.adopt_warm(entry, cx);
                self.schedule_warm(cx);
                cx.notify();
                return;
            }
        }
        self.loading = true;
        let service = self.service.clone();
        // Every address of the user (accounts and aliases) reads "me".
        let me = Some(self.mailbox.read(cx).me().clone());
        let options = crate::integration::ui::backend(cx)
            .map(|backend| backend.config().reading.render_options())
            .unwrap_or_default();
        // Normal-size mail shown as designed is laid out with the thread, so
        // it appears laid out (no placeholder, no swap).
        let prelay = self.designed_prelay(cx);
        let early_prelay = prelay.clone();
        cx.spawn(async move |this, cx| {
            // Draw what the cache has at once (headers, snippets, the bodies
            // already downloaded); the rest follows from the network.
            let (early_service, early_key, early_me, early_options) =
                (service.clone(), key.clone(), me.clone(), options);
            let early = cx
                .background_spawn(async move {
                    load_cached_thread(
                        early_service.as_ref(),
                        &early_key,
                        early_me.as_ref(),
                        &early_options,
                    )
                    .map(|thread| designed::prelay(thread, early_prelay.as_ref()))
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
                .background_spawn(async move {
                    load_thread(service.as_ref(), &key, me.as_ref(), &options)
                        .map(|thread| designed::prelay(thread, prelay.as_ref()))
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                this.fetching_bodies = false;
                // The open conversation is in: warm the ones near it.
                this.schedule_warm(cx);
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
                            this.designed.reset();
                            this.drop_pictures(cx);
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
        self.show_shared(Arc::new(thread), Vec::new(), cx);
    }

    /// [`Reader::show`], with inline pictures decoded ahead of time
    /// ([`warm`]).
    fn show_shared(
        &mut self,
        thread: Arc<LoadedThread>,
        pictures: Vec<(MessageId, SharedString, inline_images::InlinePicture)>,
        cx: &mut Context<Self>,
    ) {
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
            self.details_motion.clear();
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
            self.details_motion.clear();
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
        if !same {
            // Still near the cursor: kept to come back to.
            self.stash_current(cx);
            self.drop_pictures(cx);
            self.nested.clear();
            self.designed.reset();
        }
        for (message, content_id, picture) in pictures {
            self.pictures.adopt(message, content_id, picture);
        }
        self.inline_requests = thread.inline_requests.clone();
        self.thread = Some(thread);
        self.rebuild_header_chips(cx);
        self.load_visible_pictures(cx);
    }

    /// Fetch the inline images of the expanded messages (a collapsed
    /// message's are fetched when it is opened).
    fn load_visible_pictures(&mut self, cx: &mut Context<Self>) {
        self.pictures_for = self.expanded.clone();
        let Some(thread) = &self.thread else {
            return;
        };
        let open: HashSet<&MessageId> = thread
            .detail
            .messages
            .iter()
            .zip(&self.expanded)
            .filter(|(_, open)| **open)
            .map(|(entry, _)| &entry.message.id)
            .collect();
        let wanted: Vec<inline_images::InlineRequest> = self
            .inline_requests
            .iter()
            .filter(|request| open.contains(&request.message))
            .cloned()
            .collect();
        self.load_pictures(wanted, cx);
    }

    /// An attached message read in place (R11), if open.
    pub fn nested_message(
        &self,
        message: &MessageId,
        part_id: &str,
    ) -> Option<&nested::NestedState> {
        self.nested.get(&(message.clone(), part_id.to_owned()))
    }

    /// (R11) Open or close the attached message behind chip `chip` of
    /// message `message_index` in place.
    fn toggle_nested(&mut self, message_index: usize, chip: usize, cx: &mut Context<Self>) {
        let Some(thread) = self.thread.clone() else {
            return;
        };
        let Some(entry) = thread.detail.messages.get(message_index) else {
            return;
        };
        let Some(attachment) = thread
            .messages
            .get(message_index)
            .and_then(|display| display.attachments.get(chip))
            .and_then(|display| entry.message.attachments.get(display.index))
        else {
            return;
        };
        let key = (entry.message.id.clone(), attachment.part_id.clone());
        self.remeasure_bottom_of(message_index);
        if self.nested.remove(&key).is_some() {
            cx.notify();
            return;
        }
        self.nested
            .insert(key.clone(), nested::NestedState::Loading);
        cx.notify();
        let service = self.service.clone();
        let cancel = self.cancel.clone();
        let account = entry.message.account_id;
        let options = crate::integration::ui::backend(cx)
            .map(|backend| backend.config().reading.render_options())
            .unwrap_or_default();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn({
                    let key = key.clone();
                    async move {
                        nested::load(service.as_ref(), account, &key.0, &key.1, &options, &cancel)
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                // Closed (or the thread left) meanwhile: drop the result.
                let Some(state) = this.nested.get_mut(&key) else {
                    return;
                };
                *state = match loaded {
                    Ok(message) => nested::NestedState::Ready(Arc::new(message)),
                    Err(error) => {
                        tracing::debug!(%error, "attached message not shown");
                        nested::NestedState::Failed(
                            format!("This message could not be shown here: {error}").into(),
                        )
                    }
                };
                if let Some(index) = this.thread.as_ref().and_then(|thread| {
                    thread
                        .detail
                        .messages
                        .iter()
                        .position(|entry| entry.message.id == key.0)
                }) {
                    this.remeasure_bottom_of(index);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The attachments row of a message changed height.
    fn remeasure_bottom_of(&self, message_index: usize) {
        if let Some(ix) = self
            .rows
            .iter()
            .position(|row| *row == ReaderRow::MessageBottom(message_index))
        {
            self.list.remeasure_items(ix..ix + 1);
        }
    }

    /// The decoded inline images of a message (R7).
    pub fn inline_pictures(&self, message: &MessageId) -> Option<&inline_images::InlinePictures> {
        self.pictures.get(message)
    }

    /// Release the textures of the conversation that was left.
    fn drop_pictures(&mut self, cx: &mut Context<Self>) {
        self.pictures_generation += 1;
        for image in self.pictures.take_images() {
            cx.drop_image(image, None);
        }
    }

    /// (R7) Fetch and decode the `cid:` images of the open conversation,
    /// one at a time on the background executor; each one is drawn as soon
    /// as it is ready.
    fn load_pictures(
        &mut self,
        requests: Vec<inline_images::InlineRequest>,
        cx: &mut Context<Self>,
    ) {
        let todo = self.pictures.begin(requests);
        if todo.is_empty() {
            return;
        }
        let generation = self.pictures_generation;
        let service = self.service.clone();
        let cancel = self.cancel.clone();
        cx.spawn(async move |this, cx| {
            for request in todo {
                let loaded = {
                    let service = service.clone();
                    let cancel = cancel.clone();
                    let request = request.clone();
                    cx.background_spawn(async move {
                        inline_images::load(service.as_ref(), &request, &cancel)
                            .map_err(|error| {
                                tracing::debug!(%error, "inline image not shown");
                            })
                            .ok()
                            .and_then(inline_images::picture)
                    })
                    .await
                };
                let alive = this.update(cx, |this, cx| {
                    if this.pictures_generation != generation {
                        // Left meanwhile: the texture was never shown.
                        if let Some(picture) = loaded {
                            cx.drop_image(picture.image, None);
                        }
                        return false;
                    }
                    let refused = loaded.as_ref().map(|p| p.image.clone());
                    if !this.pictures.finish(&request, loaded)
                        && let Some(image) = refused
                    {
                        cx.drop_image(image, None);
                    }
                    this.remeasure_images_of(&request.message);
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    return;
                }
            }
        })
        .detach();
    }

    /// Rows holding images of `message` change height when a picture
    /// replaces its placeholder.
    fn remeasure_images_of(&self, message: &MessageId) {
        let Some(thread) = &self.thread else {
            return;
        };
        let Some(index) = thread
            .detail
            .messages
            .iter()
            .position(|entry| &entry.message.id == message)
        else {
            return;
        };
        let Some(display) = thread.messages.get(index) else {
            return;
        };
        for (ix, row) in self.rows.iter().enumerate() {
            if let ReaderRow::Body {
                message: m,
                row: BodyRow::Block(block),
            } = row
                && *m == index
                && matches!(
                    display.body.blocks.get(*block),
                    Some(body::PreparedBlock::Images(_))
                )
            {
                self.list.remeasure_items(ix..ix + 1);
            }
        }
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

    pub fn message_count(&self) -> usize {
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
    /// `n`: the next message; past the last one, the list's next
    /// conversation (so `n` walks a list of one-message threads, search
    /// results included).
    fn next_message(&mut self, _: &NextMessage, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.message_count();
        if count == 0 {
            // Nothing shown (loading, or an error): `n` is not a way out.
        } else if self.message_cursor + 1 >= count {
            window.dispatch_action(Box::new(crate::keymap::NextConversation), cx);
        } else {
            self.go_to_message(self.message_cursor + 1, cx);
        }
    }
    /// `p`: the previous message; before the first, the previous
    /// conversation.
    fn prev_message(&mut self, _: &PrevMessage, window: &mut Window, cx: &mut Context<Self>) {
        if self.message_count() == 0 {
        } else if self.message_cursor == 0 {
            window.dispatch_action(Box::new(crate::keymap::PrevConversation), cx);
        } else {
            self.go_to_message(self.message_cursor - 1, cx);
        }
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
        let opening = !self.details_open.remove(&index);
        if opening {
            self.details_open.insert(index);
        }
        // Slide the panel rather than pop it (decoration only: the state
        // above has already changed).
        let now = motion::now(cx);
        let entry = self.details_motion.entry(index).or_insert_with(|| {
            let config = motion::SpringConfig::SNAPPY;
            DetailsMotion {
                presence: if opening {
                    motion::Presence::hidden(config)
                } else {
                    motion::Presence::shown(config)
                },
                natural: Rc::new(Cell::new(0.)),
            }
        });
        if opening {
            entry.presence.show(now);
        } else {
            entry.presence.hide(now);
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
        // Text selected in a message shown as designed is what is copied.
        let selected = self
            .thread
            .as_ref()
            .map_or(0, |thread| thread.messages.len());
        if let Some(text) = (0..selected).find_map(|index| self.designed_selection(index)) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            toast::show(Toast::copied("Copied the selected text"), cx);
            return;
        }
        let Some(message) = self
            .thread
            .as_ref()
            .and_then(|thread| thread.messages.get(self.message_cursor))
        else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(message.body.to_plain_text()));
        toast::show(Toast::copied("Copied the message text"), cx);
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
                    "“{name}” can run code when opened, so RumoMail will not open or preview it. \
                     Press d to save it instead."
                )),
                cx,
            );
            cx.notify();
            return;
        }
        // (R11) An attached message opens in place instead of Quick Look.
        if intent == AttachmentIntent::Preview && nested::is_message(&attachment.mime_type) {
            self.toggle_nested(message_index, chip, cx);
            return;
        }
        let busy_key = (entry.message.id.clone(), attachment.part_id.clone());
        if self.busy_attachments.contains(&busy_key) {
            return;
        }
        // The activity log keeps the file type only, never the name.
        let extension = std::path::Path::new(name.as_ref())
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        crate::ui::learn::note(
            rumomail_core::learn::ActivityNote::new(
                rumomail_core::learn::ActivityKind::AttachmentOpened,
                crate::ui::learn::source(cx),
                vec![rumomail_core::ThreadKey::new(
                    entry.message.account_id,
                    entry.message.thread_id.clone(),
                )],
            )
            .message(entry.message.id.clone())
            .value(extension),
            cx,
        );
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
        if kind == PickerKind::Channel && !AppState::get(cx).config.channels.enabled {
            // Not set up yet: ask that first.
            window.dispatch_action(Box::new(crate::keymap::NewChannel), cx);
            return;
        }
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
            .flat_map(|(visible, link)| {
                // (R3) The host the link really leads to, through tracking
                // redirects decoded locally, and the redirector a click
                // opens first when it is not a well-known one.
                let host = link.host.to_string();
                let detail = if link.mismatch {
                    format!("goes to {host}")
                } else if let Some(via) = &link.via {
                    format!("{host} via {via}")
                } else {
                    host.clone()
                };
                let item = PickerItem::new(one_line(visible), detail).icon(if link.mismatch {
                    IconName::Warning
                } else {
                    IconName::Send
                });
                // A click opens the link as written; the real destination of
                // a redirect is a choice of its own (never for a link whose
                // text names another site).
                let direct = link
                    .destination
                    .clone()
                    .filter(|real| !link.mismatch && is_safe_link(real))
                    .map(|real| {
                        let through = body::link_host(&link.url).unwrap_or_default();
                        let item = PickerItem::new(
                            format!("{} (real destination)", one_line(visible)),
                            format!("{host}, skipping {through}"),
                        )
                        .icon(IconName::Link);
                        (item, real)
                    });
                std::iter::once((item, link.url.clone())).chain(direct)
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

    /// The conversation's actions in toolbar order. `true` marks the first
    /// of a group (a divider goes before it).
    fn toolbar_actions(starred: bool) -> Vec<(ToolbarItem, bool)> {
        let item =
            |id, icon, label: &'static str, keys: &'static str, action: Box<dyn gpui::Action>| {
                ToolbarItem {
                    id,
                    icon,
                    label,
                    keys,
                    action,
                }
            };
        vec![
            (
                item(
                    "reader-archive",
                    IconName::Archive,
                    "Archive",
                    "e",
                    Box::new(Archive),
                ),
                false,
            ),
            (
                item(
                    "reader-trash",
                    IconName::Trash,
                    "Move to Trash",
                    "#",
                    Box::new(Trash),
                ),
                false,
            ),
            (
                item(
                    "reader-unread",
                    IconName::Mail,
                    "Mark unread",
                    "shift-u",
                    Box::new(MarkUnread),
                ),
                false,
            ),
            (
                item(
                    "reader-star",
                    if starred {
                        IconName::StarFilled
                    } else {
                        IconName::Star
                    },
                    if starred { "Unstar" } else { "Star" },
                    "s",
                    Box::new(ToggleStar),
                ),
                false,
            ),
            (
                item(
                    "reader-label",
                    IconName::Tag,
                    "Label as…",
                    "l",
                    Box::new(ApplyLabel),
                ),
                false,
            ),
            (
                item(
                    "reader-move",
                    IconName::Layers,
                    "Move to…",
                    "v",
                    Box::new(MoveTo),
                ),
                false,
            ),
            (
                item(
                    "reader-snooze",
                    IconName::Clock,
                    "Snooze…",
                    "h",
                    Box::new(crate::keymap::Snooze),
                ),
                false,
            ),
            (
                item(
                    "reader-reply",
                    IconName::Reply,
                    "Reply",
                    "r",
                    Box::new(Reply),
                ),
                true,
            ),
            (
                item(
                    "reader-reply-all",
                    IconName::ReplyAll,
                    "Reply all",
                    "a",
                    Box::new(ReplyAll),
                ),
                false,
            ),
            (
                item(
                    "reader-forward",
                    IconName::Forward,
                    "Forward",
                    "f",
                    Box::new(Forward),
                ),
                false,
            ),
            (
                item(
                    "reader-summarize",
                    IconName::Sparkles,
                    "Summarize with AI",
                    "cmd-shift-s",
                    Box::new(AiSummarize),
                ),
                true,
            ),
            (
                item(
                    "reader-sender",
                    IconName::User,
                    "About the sender",
                    "b",
                    Box::new(PeekSender),
                ),
                false,
            ),
            (
                item(
                    "reader-print",
                    IconName::File,
                    "Print or save as PDF",
                    "cmd-shift-p",
                    Box::new(crate::keymap::Print),
                ),
                false,
            ),
        ]
    }

    /// Room for toolbar buttons: the pane less its padding, the status
    /// text and the back button.
    fn toolbar_room(&self) -> Pixels {
        if self.pane_width <= 0. {
            return px(10_000.);
        }
        let back = if self.list_hidden { 140. } else { 0. };
        // The Designed / Readable switch, when the conversation has HTML.
        let switch = if self.conversation_designed().is_some() {
            2. * VIEW_SWITCH_SEGMENT + VIEW_SWITCH_GAP + 6. + 8.
        } else {
            0.
        };
        // The dark-mode button beside it, when offered.
        let switch = switch
            + if self.conversation_darkened().is_some() {
                22. + 8.
            } else {
                0.
            };
        // The assistant's button and, when the reader starts the window,
        // the window controls (see `render_header_row`).
        let chrome = 36. + self.leading_width;
        // Padding (2 × 12), the status text (~90) and two dividers.
        px((self.pane_width - 24. - 90. - 18. - back - switch - chrome).max(0.))
    }

    /// Labels of the actions behind the "…" button (tests).
    pub fn hidden_toolbar_actions(&self) -> Vec<&'static str> {
        let actions = Self::toolbar_actions(false);
        let shown = crate::ui::components::toolbar_overflow::visible_count(
            actions.len(),
            self.toolbar_room(),
        );
        actions[shown..]
            .iter()
            .map(|(item, _)| item.label)
            .collect()
    }

    /// The pane's top row, the window's title bar here (see
    /// [`crate::ui::chrome`]): the conversation's toolbar and its status
    /// when one is open, and the assistant's show / hide button.
    fn render_header_row(
        &self,
        toolbar: Option<(impl IntoElement, impl IntoElement)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::ui::chrome;
        let theme = Theme::get(cx);
        let leading = chrome::leading_controls(crate::ui::shell::Pane::Reader, px(0.), cx);
        let (toolbar, status) = match toolbar {
            Some((toolbar, status)) => (Some(toolbar), Some(status)),
            None => (None, None),
        };
        chrome::header_row("reader-header", cx)
            .justify_between()
            .gap(space::S2)
            .px(space::S3)
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .children(leading)
                    .children(toolbar.map(|toolbar| chrome::pane_controls().child(toolbar))),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(space::S2)
                    .children(status.map(|status| chrome::pane_controls().child(status)))
                    .child(
                        chrome::controls().child(chrome::assistant_button("reader-assistant", cx)),
                    ),
            )
            .into_any_element()
    }

    /// The toolbar (A8): every action is reachable. What does not fit goes
    /// behind a trailing "…" button that lists the rest with their keys;
    /// when the list is not on screen, a leading "‹ Inbox" button goes
    /// back to it.
    fn render_toolbar(&self, starred: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = Theme::get(cx).clone();
        let divider = || div().w(px(1.)).h(px(16.)).mx(space::S1).bg(theme.border);
        let mut actions = Self::toolbar_actions(starred);
        let shown = crate::ui::components::toolbar_overflow::visible_count(
            actions.len(),
            self.toolbar_room(),
        );
        let hidden: Vec<(ToolbarItem, bool)> = actions.split_off(shown);
        let back = self.list_hidden.then(|| {
            let title = self.mailbox.read(cx).title();
            Button::new("reader-back", format!("‹ {}", one_line(&title)))
                .ghost()
                .small()
                .tooltip("Back to the list", Some(&display_keys("u")))
                .action(Box::new(crate::keymap::BackToList))
        });
        let more = (!hidden.is_empty()).then(|| {
            let count = hidden.len();
            let items: Rc<Vec<OverflowItem>> = Rc::new(
                hidden
                    .into_iter()
                    .map(|(item, _)| {
                        (
                            item.label.into(),
                            item.icon,
                            display_keys(item.keys),
                            item.action,
                        )
                    })
                    .collect(),
            );
            let reader = cx.weak_entity();
            IconButton::new("reader-more", IconName::More)
                .tooltip(format!("{count} more actions"), None)
                .label(format!("{count} more actions"))
                .on_click(move |event, window, cx| {
                    let items = items.clone();
                    let menu = crate::ui::components::ContextMenu::build(
                        event.position(),
                        window,
                        cx,
                        |mut menu| {
                            for (label, icon, keys, action) in items.iter() {
                                menu = menu.item(
                                    crate::ui::components::MenuItem::new(label.clone())
                                        .icon(*icon)
                                        .keys(keys.clone())
                                        .action(action.boxed_clone()),
                                );
                            }
                            menu
                        },
                    );
                    reader
                        .update(cx, |reader, cx| {
                            cx.subscribe(&menu, |reader, _, _: &gpui::DismissEvent, cx| {
                                reader.toolbar_menu = None;
                                cx.notify();
                            })
                            .detach();
                            reader.toolbar_menu = Some(menu);
                            cx.notify();
                        })
                        .ok();
                })
        });
        let mut bar = div()
            .a11y("reader-toolbar", Role::Toolbar, "Conversation actions")
            .flex()
            .flex_none()
            .items_center()
            .gap(space::S0_5)
            .children(back)
            .when(self.list_hidden, |el| el.child(divider()));
        for (n, (item, group)) in actions.into_iter().enumerate() {
            if group && n > 0 {
                bar = bar.child(divider());
            }
            let star = item.id == "reader-star";
            bar = bar.child(
                IconButton::new(item.id, item.icon)
                    .when(star, |b| {
                        b.color(if starred {
                            theme.star
                        } else {
                            theme.text_muted
                        })
                    })
                    .tooltip(item.label, Some(&display_keys(item.keys)))
                    .action(item.action),
            );
        }
        bar.children(more).children(self.toolbar_menu.clone())
    }

    /// Where the view switch's highlight is: 0 over Designed, 1 over
    /// Readable, in between while it slides (tests).
    pub fn view_switch_at(&self) -> f32 {
        self.view_switch.value()
    }

    /// The toolbar's Designed / Readable switch: how the conversation's
    /// HTML mail is shown, as two icons with a highlight that slides
    /// between them. Absent when none of it is HTML.
    fn render_view_switch(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let designed = self.conversation_designed()?;
        let theme = Theme::get(cx).clone();
        // 0 = Designed, 1 = Readable; springs on a click (see `render`).
        let at = self.view_switch.value().clamp(0., 1.);
        let segment = |id: &'static str,
                       icon: IconName,
                       label: &'static str,
                       tip: &'static str,
                       on: bool,
                       nearness: f32| {
            div()
                .a11y(id, Role::Button, label)
                .debug_selector(move || id.to_owned())
                .aria_selected(designed == on)
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .w(px(VIEW_SWITCH_SEGMENT))
                .h(px(22.))
                .rounded(radius::SM)
                .cursor_pointer()
                .child(
                    Icon::new(icon)
                        .size(px(14.))
                        // The icon under the highlight is bright, the other
                        // faint, blending as the highlight passes.
                        .color(theme.text_faint.blend(theme.text.opacity(nearness))),
                )
                .tooltip(tooltip::text(tip, None))
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    this.set_conversation_designed(on, cx);
                    this.view_switch
                        .set_target(if on { 0. } else { 1. }, motion::now(cx));
                    cx.notify();
                }))
        };
        Some(
            div()
                .a11y("reader-view-switch", Role::Group, "Message view")
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(VIEW_SWITCH_GAP))
                .p(px(2.))
                .rounded(radius::MD)
                .border_1()
                .border_color(theme.border)
                // The highlight, under both icons.
                .child(
                    div()
                        .absolute()
                        .top(px(2.))
                        .left(px(2. + at * (VIEW_SWITCH_SEGMENT + VIEW_SWITCH_GAP)))
                        .w(px(VIEW_SWITCH_SEGMENT))
                        .h(px(22.))
                        .rounded(radius::SM)
                        .bg(theme.surface_active)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .shadow_sm(),
                )
                .child(segment(
                    "reader-view-designed",
                    IconName::Layout,
                    "Designed",
                    "Designed: HTML mail as its sender designed it",
                    true,
                    1. - at,
                ))
                .child(segment(
                    "reader-view-readable",
                    IconName::Text,
                    "Readable",
                    "Readable: the text restyled, nothing remote loaded",
                    false,
                    at,
                ))
                .into_any_element(),
        )
    }

    /// The dark-mode button beside the view switch: a moon while the
    /// message's mail is darkened, a sun while its sender is kept in its
    /// original colours (`shift-d`). Only in dark mode, with "Darken emails
    /// in dark mode" on, for mail shown as designed.
    fn render_dark_toggle(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let darkened = self.conversation_darkened()?;
        let keys = crate::keymap::hint::<crate::keymap::ToggleOriginalColors>();
        let (icon, tip) = if darkened {
            (
                IconName::Moon,
                "Darkened for dark mode: show this sender's original colours",
            )
        } else {
            (
                IconName::Sun,
                "Original colours: darken this sender's mail again",
            )
        };
        Some(
            IconButton::new("reader-dark-toggle", icon)
                .small()
                .selected(!darkened)
                .label(if darkened {
                    "Show original colours"
                } else {
                    "Darken for dark mode"
                })
                .tooltip(tip, (!keys.is_empty()).then_some(keys.as_str()))
                .on_click(cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    this.toggle_original_colors(cx);
                }))
                .into_any_element(),
        )
    }

    pub(super) fn toggle_original_colors_action(
        &mut self,
        _: &crate::keymap::ToggleOriginalColors,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_original_colors(cx);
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
            .gap(space::S1)
            .px(space::S4)
            .pt(space::S4)
            .pb(space::S2)
            .child(
                div()
                    .a11y_heading("reader-subject", 1, subject.clone())
                    .text_size(text::XL)
                    .line_height(px(26.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(subject),
            )
            .when(
                count > 1 || account.is_some() || !self.header_chips.is_empty(),
                |header| {
                    header.child(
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
                            .when(count > 1, |el| {
                                el.child(format::count_noun(count as u64, "message", "messages"))
                            })
                            .children(chips),
                    )
                },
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
        let part_of = |item: &AttachmentDisplay| {
            message
                .attachments
                .get(item.index)
                .map(|attachment| (attachment.part_id.clone(), attachment.mime_type.clone()))
        };
        let chips = display.attachments.iter().enumerate().map(|(chip, item)| {
            let selected = self.attachment_cursor == Some((index, chip));
            // (R11) An attached message is read in place.
            let readable = part_of(item).filter(|(_, mime)| nested::is_message(mime));
            let open_here = readable.as_ref().is_some_and(|(part, _)| {
                self.nested
                    .contains_key(&(message.id.clone(), part.clone()))
            });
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
                .when(readable.is_some(), |el| el.aria_expanded(open_here))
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
                    } else if open_here {
                        "Close the message"
                    } else if readable.is_some() {
                        "Read the message here"
                    } else {
                        "Quick Look"
                    },
                    Some("↵"),
                ))
                .child(
                    Icon::new(if item.risky {
                        IconName::Warning
                    } else if readable.is_some() {
                        IconName::Mail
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
                    IconButton::new(
                        ("attachment-save", index * 1_000 + chip),
                        IconName::Download,
                    )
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
            .children(
                display
                    .attachments
                    .iter()
                    .enumerate()
                    .filter_map(|(chip, item)| {
                        let (part, _) = part_of(item)?;
                        let state = self.nested.get(&(message.id.clone(), part))?;
                        Some(self.render_nested(state, index, chip, cx))
                    }),
            )
            .into_any_element()
    }

    /// (R11) An attached message, read in place under its chip.
    fn render_nested(
        &self,
        state: &nested::NestedState,
        index: usize,
        chip: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let id = index * 1_000 + chip;
        let card = div()
            .id(("nested-message", id))
            .debug_selector(|| "nested-message".to_owned())
            .flex()
            .flex_col()
            .gap(space::S2)
            .max_w(body::WIDE_MEASURE + space::S4 * 2.)
            .p(space::S4)
            .rounded(radius::MD)
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface_hover);
        let close = IconButton::new(("nested-close", id), IconName::Close)
            .small()
            .label("Close the attached message")
            .tooltip("Close", Some("↵"))
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.toggle_nested(index, chip, cx);
                cx.stop_propagation();
            }));
        let message = match state {
            nested::NestedState::Loading => {
                return card
                    .child(
                        div()
                            .text_size(text::SM)
                            .text_color(theme.text_faint)
                            .child("Opening the attached message…"),
                    )
                    .into_any_element();
            }
            nested::NestedState::Failed(why) => {
                return card
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(text::SM)
                                    .text_color(theme.text_muted)
                                    .child(why.clone()),
                            )
                            .child(close),
                    )
                    .into_any_element();
            }
            nested::NestedState::Ready(message) => message.clone(),
        };
        let line = |label: &'static str, value: SharedString| {
            div()
                .flex()
                .gap(space::S2)
                .text_size(text::SM)
                .child(
                    div()
                        .flex_none()
                        .w(px(56.))
                        .text_color(theme.text_faint)
                        .child(label),
                )
                .child(div().min_w_0().text_color(theme.text_muted).child(value))
        };
        card.child(
            div()
                .flex()
                .items_start()
                .gap(space::S2)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(space::S1)
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(text::BASE)
                                .text_color(theme.text)
                                .child(message.subject.clone()),
                        )
                        .child(line("From", message.from.clone()))
                        .when(!message.to.is_empty(), |el| {
                            el.child(line("To", message.to.clone()))
                        })
                        .when(!message.date.is_empty(), |el| {
                            el.child(line("Date", message.date.clone()))
                        }),
                )
                .child(close),
        )
        .child(div().h(px(1.)).bg(theme.border))
        .child(body::render_prepared(
            &message.body,
            10_000 + id,
            true,
            |_, _, _| {},
            cx,
        ))
        .when(message.truncated, |el| {
            el.child(
                div()
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child("The rest of this message is in the attachment: press d to save it."),
            )
        })
        .when(!message.attachments.is_empty(), |el| {
            el.child(
                div()
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(format!(
                        "Attached to it: {}",
                        message
                            .attachments
                            .iter()
                            .map(|n| n.as_ref())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
            )
        })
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
            .child(self.render_row_content(row, &thread, focused, window, cx))
            .into_any_element()
    }

    fn render_row_content(
        &mut self,
        row: ReaderRow,
        thread: &Arc<LoadedThread>,
        focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match row {
            ReaderRow::Header => self.render_header(thread, cx),
            ReaderRow::Designed(message) => {
                self.render_designed(thread, message, focused, window, cx)
            }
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
                self.text_bytes_drawn += display.body.row_text_bytes(row);
                let theme = Theme::get(cx).clone();
                let pictures = thread
                    .detail
                    .messages
                    .get(message)
                    .and_then(|entry| self.pictures.get(&entry.message.id));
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
                // (R2) Spacing and the reading measure come with the row.
                body_text_style(div(), &theme)
                    .mx(CARD_MARGIN)
                    .px(space::S5)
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
                        pictures,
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
                    .mx(CARD_MARGIN)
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
            .mx(CARD_MARGIN)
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
                        .child(
                            Avatar::new(display.from_name.clone())
                                .email(display.from_email.clone())
                                .slot(rumomail_avatars::AvatarSlot::ListRow)
                                .size(px(22.)),
                        )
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
        let chevron_turn = self
            .details_motion
            .get(&index)
            .map_or(if details_open { 1. } else { 0. }, |entry| {
                entry.presence.progress()
            });
        // A18: a VIP sender is marked after the name.
        let sender_vip = self.extras.views.read(cx).is_vip(&display.from_email);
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
            .child(
                Avatar::new(display.from_name.clone())
                    .email(display.from_email.clone())
                    .slot(rumomail_avatars::AvatarSlot::ReaderHeader)
                    .size(px(30.)),
            )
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
                            .children(sender_vip.then(|| {
                                crate::ui::components::avatar::VipMarker::new(
                                    ("message-vip", index),
                                    "message-vip",
                                )
                            }))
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
                                    // Turns with the panel: right (closed)
                                    // to down (open).
                                    Icon::new(IconName::ChevronRight)
                                        .size(px(10.))
                                        .color(theme.text_faint)
                                        .transformation(Transformation::rotate(radians(
                                            std::f32::consts::FRAC_PI_2 * chevron_turn,
                                        ))),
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
        // While it slides: 0 (closed) .. 1 (open), and where to record its
        // natural height. At rest it is simply there or not.
        let sliding = self.details_motion.get(&index).map(|entry| {
            (
                entry.presence.progress().clamp(0., 1.),
                entry.natural.clone(),
            )
        });
        let shown = match &sliding {
            Some((progress, _)) => *progress > 0.001,
            None => details_open,
        };
        let details = shown.then(|| {
            div()
                .flex_none()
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
        // Sliding: clip the panel to its eased height, ease the card's gap
        // in with it, and let the content settle down into place.
        let details = match (details, sliding) {
            (Some(panel), Some((progress, natural))) => {
                let measured = natural.get();
                // Until the first layout: a line per detail plus padding.
                let full = if measured > 0. {
                    measured
                } else {
                    display.details.len() as f32 * 22. + 26.
                };
                Some(
                    div()
                        .flex_none()
                        .overflow_hidden()
                        .h(px(full * progress))
                        .mt(space::S3 * -(1. - progress))
                        .child(
                            panel
                                .relative()
                                .top(px(-6. * (1. - progress)))
                                .opacity(progress)
                                .child(
                                    canvas(
                                        move |bounds, _, _| {
                                            natural.set(f32::from(bounds.size.height));
                                        },
                                        |_, _, _, _| {},
                                    )
                                    .absolute()
                                    .size_full(),
                                ),
                        )
                        .into_any_element(),
                )
            }
            (panel, _) => panel.map(IntoElement::into_any_element),
        };
        // Remote images left out (the Designed / Readable switch is on the
        // toolbar).
        let designed = self.shows_designed_in(thread, index);
        let blocked_count = display.body.blocked_remote_images;
        let notice_text = if designed {
            let blocked_count = self
                .designed_blocked_images(index)
                .map_or(blocked_count, |count| count.min(u32::MAX as usize) as u32);
            (!self.designed.remote && blocked_count > 0).then(|| {
                format!(
                    "{} not loaded (Settings > Reading).",
                    format::count_noun(u64::from(blocked_count), "remote image", "remote images")
                )
            })
        } else {
            (blocked_count > 0).then(|| {
                format!(
                    "{} not loaded. The readable view never loads remote content.",
                    format::count_noun(u64::from(blocked_count), "remote image", "remote images")
                )
            })
        };
        let blocked = notice_text.map(|notice| {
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
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(a11y::text(("message-blocked", index), notice)),
                )
        });
        // (R6) A body that is mostly images (never loaded) says so and
        // offers its first link, so it is not a dead end.
        let mostly_images = (!designed)
            .then_some(())
            .and(display.body.mostly_images.clone())
            .map(|link| {
                let url = link.url.clone();
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(space::S2)
                    .px(space::S3)
                    .py(space::S2)
                    .rounded(radius::MD)
                    .bg(theme.surface_hover)
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(a11y::text(
                        ("message-mostly-images", index),
                        "This message is mostly images, which RumoMail does not load.",
                    ))
                    .child(
                        Button::new(("message-open-link", index), format!("Open {}", link.host))
                            .small()
                            .icon(IconName::Link)
                            .tooltip(link.tooltip.clone(), None)
                            .on_click(move |_, _, cx| {
                                if is_safe_link(&url) {
                                    cx.open_url(&url);
                                }
                            }),
                    )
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
            .pt(space::S3)
            .pb(space::S3)
            .gap(space::S3)
            .child(header)
            .children(details)
            .children(blocked)
            .children(self.render_slow_note(thread, index, cx))
            .children(mostly_images)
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
            .mx(CARD_MARGIN)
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

    /// An Outbox or Scheduled entry: what it is, where it stands (a badge),
    /// the server's whole answer when it failed (the list row cuts it off),
    /// and labelled buttons for what can be done (A10). The primary action
    /// follows why it failed: "Try again" only when trying again can work,
    /// "Edit message" when the server refused the message itself.
    fn render_entry(
        &self,
        entry: &crate::ui::thread_list::views::OutboxRow,
        in_scheduled: bool,
        frame: gpui::Div,
        theme: &Theme,
    ) -> AnyElement {
        use crate::ui::components::{Badge, BadgeTone};
        use crate::ui::thread_list::views::{MailViews, ViewsEvent};
        let failed = entry.is_failed();
        let failure = entry.entry.failure_kind();
        let title = if entry.subject.is_empty() {
            entry.title.clone()
        } else {
            entry.subject.clone()
        };
        let error = entry.entry.last_error.clone().filter(|_| failed);
        let draft = entry.entry.mutation.draft_id().cloned();
        let account = entry.entry.account_id;
        // What the list's keys do here (`ThreadList`, `MailViews::activate`)
        // is what the buttons do.
        let activate = |cx: &mut App| {
            if let Some(views) = MailViews::try_global(cx) {
                views.update(cx, |views, cx| views.activate(cx));
            }
        };
        let discard = |cx: &mut App| {
            if let Some(views) = MailViews::try_global(cx) {
                views.update(cx, |views, cx| views.discard_selected(cx));
            }
        };
        let edit = {
            let draft = draft.clone();
            move |cx: &mut App| {
                if let (Some(views), Some(draft)) = (MailViews::try_global(cx), draft.clone()) {
                    views.update(cx, |_, cx| {
                        cx.emit(ViewsEvent::EditScheduled { account, draft })
                    });
                }
            }
        };
        let mut buttons: Vec<AnyElement> = Vec::new();
        if in_scheduled {
            buttons.push(
                Button::new("reader-entry-edit", "Edit")
                    .primary()
                    .key(display_keys("enter"))
                    .on_click(move |_, _, cx| activate(cx))
                    .into_any_element(),
            );
            if let Some(draft) = draft.clone() {
                let service = self.service.clone();
                buttons.push(
                    Button::new("reader-entry-send-now", "Send now")
                        .icon(IconName::Send)
                        .on_click(move |_, _, cx| {
                            let (service, draft) = (service.clone(), draft.clone());
                            cx.spawn(async move |cx| {
                                let result = cx
                                    .background_spawn(async move {
                                        service.reschedule_send(account, &draft, Timestamp::now())
                                    })
                                    .await;
                                cx.update(|cx| {
                                    let toast = match result {
                                        Ok(_) => Toast::new("Sending now"),
                                        Err(error) => {
                                            Toast::error(format!("Could not send it now: {error}"))
                                        }
                                    };
                                    // The Outbox and Scheduled lists follow the
                                    // service's `OutboxChanged` event.
                                    toast::show(toast, cx);
                                });
                            })
                            .detach();
                        })
                        .into_any_element(),
                );
            }
            buttons.push(
                Button::new("reader-entry-discard", "Cancel sending")
                    .danger()
                    .key(display_keys("#"))
                    .on_click(move |_, _, cx| discard(cx))
                    .into_any_element(),
            );
        } else {
            let retry_first = failure.is_some_and(|kind| kind.retry_is_default());
            // `enter` does what the primary button does (`OutboxRow::enter_edits`).
            let can_edit = entry.enter_edits();
            if failed && retry_first {
                buttons.push(
                    Button::new("reader-entry-retry", "Try again")
                        .primary()
                        .key(display_keys("enter"))
                        .on_click(move |_, _, cx| activate(cx))
                        .into_any_element(),
                );
            }
            if can_edit {
                buttons.push(
                    Button::new("reader-entry-edit", "Edit message")
                        .primary()
                        .icon(IconName::Compose)
                        .key(display_keys("enter"))
                        .on_click(move |_, _, cx| edit(cx))
                        .into_any_element(),
                );
            }
            if failed && !retry_first {
                // Still possible, but not the default: the same message
                // would most likely be refused again (or may have gone).
                let label = if failure == Some(rumomail_core::mutation::FailureKind::MaybeSent) {
                    "Send again"
                } else {
                    "Try again"
                };
                let retry = {
                    let id = entry.entry.id;
                    move |cx: &mut App| {
                        if let Some(views) = MailViews::try_global(cx) {
                            views.update(cx, |views, cx| views.retry(id, cx));
                        }
                    }
                };
                buttons.push(
                    Button::new("reader-entry-retry", label)
                        .when(!can_edit, |button| button.key(display_keys("enter")))
                        .on_click(
                            move |_, _, cx| {
                                if can_edit { retry(cx) } else { activate(cx) }
                            },
                        )
                        .into_any_element(),
                );
            }
            buttons.push(
                Button::new("reader-entry-discard", "Discard")
                    .danger()
                    .key(display_keys("#"))
                    .on_click(move |_, _, cx| discard(cx))
                    .into_any_element(),
            );
        }
        let tone = if failed {
            BadgeTone::Danger
        } else if in_scheduled {
            BadgeTone::Accent
        } else {
            BadgeTone::Neutral
        };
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
            .child(Badge::new(entry.state.clone()).tone(tone))
            .child(
                div()
                    .max_w(px(420.))
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(a11y::text("reader-entry-detail", entry.detail.clone())),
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
                    .items_center()
                    .gap(space::S2)
                    .pt(space::S2)
                    .children(buttons),
            )
            .into_any_element()
    }

    /// While Home is shown, the reader's keys move through its rows: `j`
    /// / `k`, `g g` / `shift-g`, `enter` opens, `r` replies (or nudges),
    /// `/` and `i` go to Ask. Captured before the reader (and the shell)
    /// see them; anything Home cannot do carries on as usual.
    fn capture_home_keys(&self, pane: gpui::Div, cx: &mut Context<Self>) -> gpui::Div {
        let home = self.home.clone();
        let step = move |delta: isize, home: &Entity<home::Home>, cx: &mut App| {
            home.update(cx, |home, cx| home.step(delta, cx));
        };
        let (h1, h2, h3, h4, h5, h6, h7, h8) = (
            home.clone(),
            home.clone(),
            home.clone(),
            home.clone(),
            home.clone(),
            home.clone(),
            home.clone(),
            home,
        );
        let in_nav = cx.entity().downgrade();
        // Keys typed into Ask are text, never Home's: only when the
        // reader's navigation element has the keyboard.
        let nav = move |window: &Window, cx: &App| {
            in_nav
                .upgrade()
                .is_some_and(|reader| reader.read(cx).focus_handle.is_focused(window))
        };
        // `j` / `k` are the next / previous conversation in the reader;
        // over Home they move through its rows, like the arrows.
        let (h9, h10, n9, n10) = (h1.clone(), h1.clone(), nav.clone(), nav.clone());
        let (n1, n2, n3, n4, n5, n6, n7, n8) = (
            nav.clone(),
            nav.clone(),
            nav.clone(),
            nav.clone(),
            nav.clone(),
            nav.clone(),
            nav.clone(),
            nav,
        );
        pane.capture_action(move |_: &crate::keymap::NextConversation, window, cx| {
            if n9(window, cx) {
                step(1, &h9, cx);
                cx.stop_propagation();
            }
        })
        .capture_action(move |_: &crate::keymap::PrevConversation, window, cx| {
            if n10(window, cx) {
                step(-1, &h10, cx);
                cx.stop_propagation();
            }
        })
        .capture_action(move |_: &SelectNext, window, cx| {
            if n1(window, cx) {
                step(1, &h1, cx);
                cx.stop_propagation();
            }
        })
        .capture_action(move |_: &SelectPrev, window, cx| {
            if n2(window, cx) {
                step(-1, &h2, cx);
                cx.stop_propagation();
            }
        })
        .capture_action(move |_: &SelectFirst, window, cx| {
            if n3(window, cx) {
                h3.update(cx, |home, cx| home.select_edge(false, cx));
                cx.stop_propagation();
            }
        })
        .capture_action(move |_: &SelectLast, window, cx| {
            if n4(window, cx) {
                h4.update(cx, |home, cx| home.select_edge(true, cx));
                cx.stop_propagation();
            }
        })
        .capture_action(move |_: &OpenSelected, window, cx| {
            if n5(window, cx) && h5.update(cx, |home, cx| home.open_current(cx)) {
                cx.stop_propagation();
            }
        })
        .capture_action(move |_: &Reply, window, cx| {
            if n6(window, cx) && h6.update(cx, |home, cx| home.reply_current(cx)) {
                cx.stop_propagation();
            }
        })
        .capture_action(move |_: &crate::keymap::Search, window, cx| {
            if n7(window, cx) && h7.update(cx, |home, cx| home.focus_ask(window, cx)) {
                cx.stop_propagation();
            }
        })
        .capture_action(move |_: &ToggleDetails, window, cx| {
            if n8(window, cx) && h8.update(cx, |home, cx| home.focus_ask(window, cx)) {
                cx.stop_propagation();
            }
        })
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
            return self.render_entry(&entry, scheduled, frame, &theme);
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

        // The view switch's highlight: springs after a click; otherwise it
        // sits where the conversation's mode is (a thread change snaps).
        if let Some(designed) = self.conversation_designed() {
            let goal = if designed { 0. } else { 1. };
            if self.view_switch.is_settled() && self.view_switch.value() != goal {
                self.view_switch.reset(goal);
            }
            if self
                .view_switch
                .advance(motion::now(cx), motion::prefs(cx).reduce_motion)
            {
                window.request_animation_frame();
            }
        }

        // Recipient-details panels sliding open or closed: step their
        // springs, re-measure their rows (the list caches row heights) and
        // keep frames coming only while one moves.
        if !self.details_motion.is_empty() {
            let now = motion::now(cx);
            let reduce = motion::prefs(cx).reduce_motion;
            let mut moving = false;
            for (index, entry) in self.details_motion.iter_mut() {
                moving |= entry.presence.advance(now, reduce);
                if let Some(ix) = self
                    .rows
                    .iter()
                    .position(|row| *row == ReaderRow::MessageTop(*index))
                {
                    self.list.remeasure_items(ix..ix + 1);
                }
            }
            if moving {
                window.request_animation_frame();
            } else {
                // Settled: `details_open` alone says what is shown.
                self.details_motion.clear();
            }
        }

        // Seeing a thread marks it read: once per thread, as soon as it is
        // on screen in the reader (a preview from the list counts, not just
        // opening it), while the window is in front. Several checked
        // conversations show a summary instead, which does not count. A
        // later "mark unread" is left alone.
        let looked_at = self.selection_summary.is_none() && (focused || window.is_window_active());
        // How long the conversation is in view (the activity log's "seen").
        crate::ui::learn::viewing(
            self.thread
                .as_ref()
                .filter(|_| looked_at)
                .map(|thread| &thread.detail.summary.key),
            cx,
        );
        if looked_at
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
        } else if looked_at
            && let Some(thread) = &self.thread
            && self.marked_read.is_none()
        {
            // Opened already read: remember it so a later "mark unread"
            // while reading sticks.
            self.marked_read = Some(thread.detail.summary.key.clone());
        }

        // A message to bring to the top of the pane.
        self.sync_designed_settings(cx);
        self.sync_rows();
        self.release_designed();
        // (R7) A message just expanded fetches its inline images.
        if self.thread.is_some() && self.pictures_for != self.expanded {
            self.load_visible_pictures(cx);
        }
        self.rows_drawn = 0;
        self.text_bytes_drawn = 0;
        self.pane_width = f32::from(self.list.viewport_bounds().size.width);
        self.warm_frame(cx);
        self.leading_width = crate::ui::chrome::leading_width(crate::ui::shell::Pane::Reader, cx);
        // The list sits beside the reader only when the window has room for
        // both (shell `visible_panes`).
        self.list_hidden = self.pane_width > 0.
            && f32::from(window.viewport_size().width)
                < self.pane_width + f32::from(theme.list_width);
        if let Some(message) = self.pending_scroll.take() {
            self.scroll_to_message(message);
        }

        let content = match self.thread.clone() {
            // (A15) Several conversations checked: their summary, no
            // per-conversation toolbar.
            _ if self.selection_summary.is_some() => {
                let summary = self.selection_summary.clone().unwrap_or_default();
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(self.render_header_row(None::<(gpui::Div, gpui::Div)>, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(self.render_selection_summary(&summary, cx)),
                    )
                    .into_any_element()
            }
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
                let status = div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .text_size(text::XS)
                    .children(self.render_view_switch(cx))
                    .children(self.render_dark_toggle(cx))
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
                    );
                let toolbar = self.render_toolbar(thread.detail.summary.starred, cx);
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(self.render_header_row(Some((toolbar, status)), cx))
                    .child(div().flex_1().min_h_0().child(area))
                    .into_any_element()
            }
            None if self.shows_home(cx) => div()
                .size_full()
                .child(self.render_header_row(None::<(gpui::Div, gpui::Div)>, cx))
                .into_any_element(),
            None => div()
                .size_full()
                .flex()
                .flex_col()
                .child(self.render_header_row(None::<(gpui::Div, gpui::Div)>, cx))
                .child(div().flex_1().min_h_0().child(self.render_empty(cx)))
                .into_any_element(),
        };
        let shows_home = self.thread.is_none() && self.shows_home(cx);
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
        let pane = div().size_full().flex().flex_col().relative();
        // Home sits over the (empty) navigation element, outside `MailNav`:
        // letters typed into its Ask field are text. The reader's keys
        // reach it through the capture phase below.
        let pane = if shows_home {
            self.capture_home_keys(pane, cx)
        } else {
            pane
        };
        pane.child(
            crate::ui::thread_list::views::navigation(frame, &self.mailbox)
                .on_action(cx.listener(Self::reply_inline))
                .on_action(cx.listener(Self::snooze))
                .on_action(cx.listener(Self::unsnooze))
                .on_action(cx.listener(Self::toggle_mute))
                .on_action(cx.listener(Self::print))
                .on_action(cx.listener(Self::toggle_original_colors_action))
                .on_action(cx.listener(Self::retry_failed))
                .on_action(cx.listener(|this, _: &PeekSender, window, cx| {
                    this.peek_current_sender(window, cx);
                }))
                .on_action(
                    cx.listener(|this, _: &crate::keymap::Unsubscribe, window, cx| {
                        this.confirm_unsubscribe(window, cx);
                    }),
                )
                .on_action(cx.listener(|this, _: &crate::keymap::BlockSender, _, cx| {
                    this.block_current(cx);
                }))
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
                .on_action(
                    cx.listener(|this, _: &crate::keymap::MoveToChannel, window, cx| {
                        this.open_label_picker(PickerKind::Channel, window, cx);
                    }),
                )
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
        .when(shows_home, |el| {
            // Under the pane's top row, which stays the title bar.
            el.child(
                div()
                    .absolute()
                    .top(theme.titlebar_height)
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .child(self.home.clone()),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::{AccountId, LabelId, Message, MessageBody, ThreadId, ThreadSummary};

    fn message(id: &str, unread: bool) -> MessageWithBody {
        MessageWithBody {
            message: Message {
                unsubscribe: None,
                delivered_to: Vec::new(),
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
            Some(&Me::single("ADA@example.com")),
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
