//! Domain model: accounts, labels, threads, messages, bodies, attachments,
//! drafts.
//!
//! These are plain owned data (`Clone + Send + Sync`, serde-serialisable) so
//! they can cross threads and be cached freely. Field semantics follow the
//! Gmail REST API unless stated otherwise.

use crate::account::{Connection, SyncCursor};
use crate::ids::{
    AccountId, AttachmentId, DraftId, HistoryId, LabelId, MessageId, ThreadId, ThreadKey,
};
use crate::notify::NotifyRule;
use crate::richtext::RichText;
use crate::syncpolicy::BackfillState;
use crate::time::Timestamp;
use crate::unsubscribe::UnsubscribeInfo;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

// ---------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------

/// One mailbox from a From/To/Cc/Bcc/Reply-To header.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Address {
    /// Display name, already RFC 2047-decoded, without quotes. `None` if the
    /// header only had an address.
    pub name: Option<String>,
    /// The addr-spec, e.g. `ada@example.com`. Stored as received; compare with
    /// [`Address::same_mailbox`].
    pub email: String,
}

impl Address {
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            name: if name.trim().is_empty() {
                None
            } else {
                Some(name)
            },
            email: email.into(),
        }
    }

    pub fn bare(email: impl Into<String>) -> Self {
        Self {
            name: None,
            email: email.into(),
        }
    }

    /// What to show in lists: the name if present, otherwise the address.
    pub fn display(&self) -> &str {
        match &self.name {
            Some(n) if !n.trim().is_empty() => n,
            _ => &self.email,
        }
    }

    /// Short form for the thread list: first word of the name, or the local
    /// part of the address.
    pub fn short(&self) -> &str {
        match &self.name {
            Some(n) if !n.trim().is_empty() => n.split_whitespace().next().unwrap_or(n),
            _ => self.email.split('@').next().unwrap_or(&self.email),
        }
    }

    /// Case-insensitive comparison of the addr-spec.
    pub fn same_mailbox(&self, other_email: &str) -> bool {
        self.email.trim().eq_ignore_ascii_case(other_email.trim())
    }

    /// RFC 5322 header form: `"Ada Lovelace" <ada@example.com>` or just the
    /// address. Quotes/backslashes in the name are escaped; non-ASCII names
    /// are left as UTF-8 (the MIME builder is responsible for RFC 2047).
    pub fn to_header(&self) -> String {
        match &self.name {
            Some(n) if !n.trim().is_empty() => {
                let escaped = n.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{}\" <{}>", escaped, self.email)
            }
            _ => self.email.clone(),
        }
    }

    /// Lenient parse of a single mailbox as typed by a user or found in a
    /// header: `a@b.c`, `<a@b.c>`, `Name <a@b.c>`, `"Name" <a@b.c>`.
    /// Returns `None` if there is no plausible address.
    pub fn parse(input: &str) -> Option<Address> {
        let s = input.trim();
        if s.is_empty() {
            return None;
        }
        let (name, email) = match (s.rfind('<'), s.rfind('>')) {
            (Some(open), Some(close)) if open < close => {
                let name = s[..open].trim().trim_matches('"').replace("\\\"", "\"");
                (name, s[open + 1..close].trim().to_owned())
            }
            _ => (String::new(), s.trim_matches('"').to_owned()),
        };
        let valid = {
            let mut parts = email.split('@');
            match (parts.next(), parts.next(), parts.next()) {
                (Some(local), Some(domain), None) => {
                    !local.is_empty()
                        && !domain.is_empty()
                        && !email
                            .chars()
                            .any(|c| c.is_whitespace() || c == ',' || c == ';')
                }
                _ => false,
            }
        };
        valid.then(|| Address::new(name.trim(), email))
    }

    /// Parse a comma/semicolon separated recipient list (the composer's
    /// To/Cc/Bcc fields). Commas inside a quoted name do not split. Entries
    /// that are not valid addresses are returned in the second vector so the
    /// composer can flag them.
    pub fn parse_list(input: &str) -> (Vec<Address>, Vec<String>) {
        let mut ok = Vec::new();
        let mut bad = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        let mut in_angle = false;
        let mut flush = |piece: &mut String| {
            let trimmed = piece.trim();
            if !trimmed.is_empty() {
                match Address::parse(trimmed) {
                    Some(a) => ok.push(a),
                    None => bad.push(trimmed.to_owned()),
                }
            }
            piece.clear();
        };
        for c in input.chars() {
            match c {
                '"' => {
                    in_quotes = !in_quotes;
                    current.push(c);
                }
                '<' if !in_quotes => {
                    in_angle = true;
                    current.push(c);
                }
                '>' if !in_quotes => {
                    in_angle = false;
                    current.push(c);
                }
                ',' | ';' if !in_quotes && !in_angle => flush(&mut current),
                _ => current.push(c),
            }
        }
        flush(&mut current);
        (ok, bad)
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_header())
    }
}

// ---------------------------------------------------------------------------
// Accounts
// ---------------------------------------------------------------------------

/// A connected mail account. Credentials are **not** part of this type:
/// OAuth tokens (`backend::TokenStore`) and app passwords
/// (`mcp::SecretStore`, see [`crate::account`]) live in the Keychain keyed by
/// [`Account::email`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    /// Primary address, lower-cased. Unique across accounts.
    pub email: String,
    /// The user's name for the From header and the sidebar.
    pub display_name: String,
    /// Position in the sidebar and for `cmd-1..9` (0-based, dense).
    pub position: u32,
    /// Index into the account palette ([`crate::color::ACCOUNT_COLORS`]),
    /// assigned by the store; the colour used while `color` is `None`.
    pub color_index: u8,
    /// The account's **tag name**: a short user-chosen alias ("Work") shown
    /// instead of the address wherever space is tight. `None` = not set;
    /// use [`Account::tag`] for display.
    #[serde(default)]
    pub alias: Option<String>,
    /// The account's **tag colour**, `#rrggbb`, chosen by the user. It
    /// identifies the account everywhere (sidebar, row markers in unified
    /// views, From picker, switcher, palette, widget). `None` = use the
    /// palette slot; use [`Account::tag_color`] for display.
    #[serde(default)]
    pub color: Option<String>,
    /// Which new mail of this account produces a notification.
    #[serde(default)]
    pub notify: NotifyRule,
    /// Plain-text signature appended to new drafts (may be empty).
    pub signature: String,
    /// False once the refresh token is known to be invalid; the UI shows a
    /// "sign in again" affordance and sync is paused.
    pub authenticated: bool,
    pub created_at: Timestamp,
    /// How this account reaches its server: Gmail API, or IMAP/SMTP with
    /// its (non-secret) server settings. Fixed when the account is added,
    /// except that IMAP server settings can be edited
    /// (`MailService::update_connection`). What the account can do follows
    /// from it: `MailService::account_capabilities`.
    #[serde(default)]
    pub connection: Connection,
}

impl Account {
    /// What to show where space is tight: the alias if set, otherwise the
    /// local part of the address.
    pub fn tag(&self) -> &str {
        match self.alias.as_deref().map(str::trim) {
            Some(alias) if !alias.is_empty() => alias,
            _ => self.email.split('@').next().unwrap_or(&self.email),
        }
    }

    /// What to show where there is room: the alias if set, otherwise the
    /// full address.
    pub fn label(&self) -> &str {
        match self.alias.as_deref().map(str::trim) {
            Some(alias) if !alias.is_empty() => alias,
            _ => &self.email,
        }
    }

    /// The colour to paint this account with (`#rrggbb`).
    pub fn tag_color(&self) -> String {
        crate::color::account_color(self.color.as_deref(), self.color_index)
    }

    /// Longest alias the UI accepts, in characters.
    pub const MAX_ALIAS_CHARS: usize = 24;

    /// Clean up a user-typed alias: trimmed, control characters removed,
    /// capped at [`Account::MAX_ALIAS_CHARS`]; `None` if nothing is left
    /// (which clears the alias).
    pub fn normalize_alias(input: &str) -> Option<String> {
        let cleaned: String = input
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(Self::MAX_ALIAS_CHARS)
            .collect();
        let cleaned = cleaned.trim().to_owned();
        (!cleaned.is_empty()).then_some(cleaned)
    }
}

/// Input for `MailStore::insert_account`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewAccount {
    pub email: String,
    pub display_name: String,
    #[serde(default)]
    pub connection: Connection,
}

impl NewAccount {
    /// A Gmail API (OAuth) account.
    pub fn gmail_api(email: impl Into<String>, display_name: impl Into<String>) -> Self {
        Self {
            email: email.into(),
            display_name: display_name.into(),
            connection: Connection::GmailApi,
        }
    }
}

/// Pairs of accounts whose tag colour is the same (compared
/// case-insensitively on [`Account::tag_color`]), each pair once, in list
/// order. The accounts settings screen and the add-account screen show a
/// hint next to both ("Same colour as Work") so the user can tell them apart
/// in unified views; it is a hint, never an error.
pub fn accounts_sharing_color(accounts: &[Account]) -> Vec<(AccountId, AccountId)> {
    let mut out = Vec::new();
    for (i, a) in accounts.iter().enumerate() {
        for b in &accounts[i + 1..] {
            if a.tag_color().eq_ignore_ascii_case(&b.tag_color()) {
                out.push((a.id, b.id));
            }
        }
    }
    out
}

/// Per-account sync cursor persisted by the store.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    /// Gmail API accounts: the mailbox version our cache reflects. `None`
    /// until the first initial sync has recorded one. Kept in step with
    /// `cursor` for those accounts; always `None` for other backends.
    pub history_id: Option<HistoryId>,
    /// The backend's incremental-sync position, opaque to everyone but the
    /// backend (`MailBackend::changes_since`). `None` until the initial sync
    /// has recorded one. A row written before this field existed has only
    /// `history_id`; readers use [`SyncState::effective_cursor`].
    #[serde(default)]
    pub cursor: Option<SyncCursor>,
    /// Progressive backfill of older mail; see [`crate::syncpolicy`].
    #[serde(default)]
    pub backfill: BackfillState,
    /// True once the initial sync has completely finished at least once.
    pub initial_sync_done: bool,
    /// Resume point for an interrupted initial sync: the `threads.list`
    /// `pageToken` to continue from.
    pub initial_page_token: Option<String>,
    /// Number of threads fetched so far by the initial sync (for progress).
    pub initial_threads_synced: u64,
    /// When a sync pass last completed successfully.
    pub last_synced_at: Option<Timestamp>,
    /// Human-readable description of the last sync failure, cleared on success.
    pub last_error: Option<String>,
}

impl SyncState {
    /// `cursor`, or the cursor equivalent of a legacy `history_id`.
    pub fn effective_cursor(&self) -> Option<SyncCursor> {
        self.cursor
            .clone()
            .or_else(|| self.history_id.map(SyncCursor::gmail_history))
    }
}

// ---------------------------------------------------------------------------
// Labels
// ---------------------------------------------------------------------------

/// Ids of Gmail's system labels.
pub mod system_labels {
    pub const INBOX: &str = "INBOX";
    pub const SENT: &str = "SENT";
    pub const DRAFT: &str = "DRAFT";
    pub const TRASH: &str = "TRASH";
    pub const SPAM: &str = "SPAM";
    pub const STARRED: &str = "STARRED";
    pub const UNREAD: &str = "UNREAD";
    pub const IMPORTANT: &str = "IMPORTANT";
    pub const CHAT: &str = "CHAT";
    pub const CATEGORY_PERSONAL: &str = "CATEGORY_PERSONAL";
    pub const CATEGORY_SOCIAL: &str = "CATEGORY_SOCIAL";
    pub const CATEGORY_PROMOTIONS: &str = "CATEGORY_PROMOTIONS";
    pub const CATEGORY_UPDATES: &str = "CATEGORY_UPDATES";
    pub const CATEGORY_FORUMS: &str = "CATEGORY_FORUMS";

    /// Not a Gmail label: the store's synthetic "All Mail" view (every thread
    /// that is not in Trash or Spam). Valid in `MailboxView::Label` only;
    /// never sent to Gmail and never stored on a message.
    pub const ALL_MAIL: &str = "ROMAIL_ALL";
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelKind {
    /// Created by Gmail (INBOX, SENT, ...); cannot be renamed or deleted.
    System,
    /// Created by the user; name may contain `/` for nesting.
    User,
}

/// A label colour pair (`#rrggbb` strings), as Gmail reports them
/// (`color.backgroundColor` / `color.textColor`) and as the user picks them.
/// Helpers: [`LabelColor::from_background`], [`LabelColor::normalized`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LabelColor {
    pub background: String,
    pub text: String,
}

/// Local, per-label preferences that Gmail does not know about. Stored by
/// `MailStore::set_label_prefs`; survive label syncs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct LabelPrefs {
    /// A colour chosen in RumoMail that overrides Gmail's for display, without
    /// changing the label in Gmail. (Pushing a colour to Gmail instead goes
    /// through `MailService::set_label_color` with `ColorTarget::Gmail`.)
    pub color_override: Option<LabelColor>,
    /// Notification rule for mail carrying this label; `None` = no override
    /// (the account's rule applies). See [`crate::notify::should_notify`].
    pub notify: Option<NotifyRule>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Label {
    pub account_id: AccountId,
    pub id: LabelId,
    /// Display name. For system labels this is Gmail's raw name (`"INBOX"`);
    /// use [`Label::display_name`] for UI.
    pub name: String,
    pub kind: LabelKind,
    /// The colour the label has **in Gmail** (synced from `labels.list`).
    /// For display use [`Label::effective_color`].
    pub color: Option<LabelColor>,
    /// Gmail's `labelListVisibility != "labelHide"`: show in the sidebar.
    pub show_in_sidebar: bool,
    /// Threads carrying this label, computed **locally** by the store from the
    /// cache (so counts update instantly with optimistic mutations).
    pub threads_total: u32,
    /// Threads carrying this label with at least one unread message; local.
    pub threads_unread: u32,
    /// Local preferences (colour override, notification rule).
    #[serde(default)]
    pub local: LabelPrefs,
}

impl Label {
    /// Human name: system labels get friendly names, user labels their own.
    pub fn display_name(&self) -> &str {
        match self.kind {
            LabelKind::User => &self.name,
            LabelKind::System => system_label_display_name(self.id.as_str()).unwrap_or(&self.name),
        }
    }

    pub fn is_system(&self) -> bool {
        self.kind == LabelKind::System
    }

    /// The colour to draw chips and sidebar entries with: the local override
    /// if there is one, otherwise Gmail's colour, otherwise `None` (the
    /// theme's neutral chip). In merged shared-label views the shared
    /// label's colour takes precedence over both (see [`crate::shared`]).
    pub fn effective_color(&self) -> Option<&LabelColor> {
        self.local.color_override.as_ref().or(self.color.as_ref())
    }

    /// For a nested user label (`a/b/c`) the last segment; otherwise the
    /// display name. See [`crate::labels`] for the hierarchy helpers.
    pub fn leaf_name(&self) -> &str {
        match self.kind {
            LabelKind::User => crate::labels::label_leaf(&self.name),
            LabelKind::System => self.display_name(),
        }
    }
}

/// Friendly names for system label ids; `None` for unknown ids.
pub fn system_label_display_name(id: &str) -> Option<&'static str> {
    use system_labels::*;
    Some(match id {
        INBOX => "Inbox",
        SENT => "Sent",
        DRAFT => "Drafts",
        TRASH => "Trash",
        SPAM => "Spam",
        STARRED => "Starred",
        UNREAD => "Unread",
        IMPORTANT => "Important",
        CHAT => "Chats",
        CATEGORY_PERSONAL => "Personal",
        CATEGORY_SOCIAL => "Social",
        CATEGORY_PROMOTIONS => "Promotions",
        CATEGORY_UPDATES => "Updates",
        CATEGORY_FORUMS => "Forums",
        ALL_MAIL => "All Mail",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Threads and messages
// ---------------------------------------------------------------------------

/// One row of the thread list. Everything the list needs to paint a row is
/// here, denormalised by the store, so painting never touches the database.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub key: ThreadKey,
    /// Subject of the first message, without any `Re:`/`Fwd:` processing.
    pub subject: String,
    /// Gmail's snippet of the newest message (plain text, entities decoded).
    pub snippet: String,
    /// Distinct senders in the thread, oldest first, deduplicated by address.
    pub participants: Vec<Address>,
    /// `internalDate` of the newest message; the list's sort key (descending).
    pub last_date: Timestamp,
    pub message_count: u32,
    /// Any message carries `UNREAD`.
    pub unread: bool,
    /// Any message carries `STARRED`.
    pub starred: bool,
    /// Any message carries `IMPORTANT`.
    pub important: bool,
    /// Any message has a non-inline attachment.
    pub has_attachments: bool,
    /// The thread contains a draft.
    pub has_draft: bool,
    /// Union of the label ids of all messages in the thread.
    pub label_ids: Vec<LabelId>,
    /// State only this Mac knows (snooze wake time, resurfacing, mute).
    #[serde(default)]
    pub local: ThreadLocal,
}

/// Per-thread state kept by the store next to the synced data. `Default` is
/// "nothing special", which is what every thread literal in tests uses.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct ThreadLocal {
    /// The thread is snoozed until this time (it carries the
    /// `Romail/Snoozed` label and is out of the Inbox). `None` for a thread
    /// that is not snoozed **or** that carries the label without a wake time
    /// known to this Mac (snoozed by another RumoMail install).
    pub snoozed_until: Option<Timestamp>,
    /// Set when a snooze ended: the thread sorts as if its newest message
    /// had arrived at this time ([`ThreadSummary::sort_date`]), so it
    /// reappears at the top. Cleared when a newer message arrives.
    pub resurfaced_at: Option<Timestamp>,
    /// The thread carries the `Romail/Muted` label.
    pub muted: bool,
}

impl ThreadSummary {
    /// The list's sort key: `last_date`, or the later time at which a snooze
    /// brought the thread back. This (not `last_date`) is what
    /// `thread_labels.last_date` and [`crate::query::ThreadCursor`] hold.
    pub fn sort_date(&self) -> Timestamp {
        match self.local.resurfaced_at {
            Some(at) if at > self.last_date => at,
            _ => self.last_date,
        }
    }
    pub fn is_snoozed(&self) -> bool {
        self.local.snoozed_until.is_some()
    }
    pub fn has_label(&self, id: &str) -> bool {
        self.label_ids.iter().any(|l| l.as_str() == id)
    }
    pub fn in_inbox(&self) -> bool {
        self.has_label(system_labels::INBOX)
    }
}

/// A thread with all its messages (oldest first), as shown in the reader.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadDetail {
    pub summary: ThreadSummary,
    pub messages: Vec<MessageWithBody>,
}

/// A message plus its body if the body is in the cache.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageWithBody {
    pub message: Message,
    /// `None` when only metadata has been synced so far; the service fetches
    /// it on demand (`MailService::load_thread`).
    pub body: Option<MessageBody>,
}

/// Message metadata (everything except the body text).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub account_id: AccountId,
    pub id: MessageId,
    pub thread_id: ThreadId,
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub reply_to: Vec<Address>,
    pub subject: String,
    pub snippet: String,
    /// Gmail `internalDate`.
    pub date: Timestamp,
    pub label_ids: Vec<LabelId>,
    /// Gmail `sizeEstimate` in bytes.
    pub size_estimate: u64,
    /// RFC 5322 `Message-ID` header including angle brackets, if present.
    pub rfc822_message_id: Option<String>,
    /// RFC 5322 `In-Reply-To` header value, if present.
    pub in_reply_to: Option<String>,
    /// RFC 5322 `References` header, split into individual ids.
    pub references: Vec<String>,
    pub attachments: Vec<Attachment>,
    /// The mailbox version at which Gmail last changed this message
    /// (Gmail API; IMAP backends leave it `None`).
    pub history_id: Option<HistoryId>,
    /// What the message offers for unsubscribing (`List-Unsubscribe`),
    /// parsed by the backend at sync time; `None` for ordinary mail. Present
    /// with `MessageFormat::Metadata` too. Acting on it is always
    /// user-initiated (`MailService::unsubscribe`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsubscribe: Option<UnsubscribeInfo>,
    /// Envelope recipients the receiving server recorded (`Delivered-To`,
    /// `X-Original-To`, `Envelope-To`), lower-cased, in header order. Used
    /// to tell which of the user's addresses a message reached when the
    /// visible headers name a list (`identity::reply_identity`). Empty when
    /// unknown (mail cached by an older build, sent mail).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivered_to: Vec<String>,
}

impl Message {
    pub fn has_label(&self, id: &str) -> bool {
        self.label_ids.iter().any(|l| l.as_str() == id)
    }
    pub fn is_unread(&self) -> bool {
        self.has_label(system_labels::UNREAD)
    }
    pub fn is_starred(&self) -> bool {
        self.has_label(system_labels::STARRED)
    }
    pub fn is_draft(&self) -> bool {
        self.has_label(system_labels::DRAFT)
    }
    pub fn is_sent(&self) -> bool {
        self.has_label(system_labels::SENT)
    }
}

/// The readable content of a message.
///
/// **Untrusted input.** `html` is the raw HTML part exactly as received; it
/// must never be handed to anything that renders or executes it. The reader
/// displays `plain` if present, otherwise the output of the HTML-to-safe-text
/// conversion (rumomail-gmail `mime::html_to_blocks`); see ARCHITECTURE.md,
/// "Security rules".
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageBody {
    /// The `text/plain` part, decoded to UTF-8 with `\n` line endings.
    pub plain: Option<String>,
    /// The `text/html` part, decoded to UTF-8, unsanitised.
    pub html: Option<String>,
}

/// **(R10)** Decode RFC 3676 `format=flowed` text: a line that ends in a
/// space is soft-wrapped and joins the next line of the same quote depth;
/// space-stuffing is removed; with `delsp` the trailing space itself is
/// deleted. The signature separator `-- ` is never joined. Quote markers
/// (`>`) are kept once per output line. Linear in the input. Owner: reader
/// (called by the MIME parsers of both backends so `MessageBody::plain`
/// holds paragraphs, not wrapped lines).
pub fn decode_format_flowed(text: &str, delsp: bool) -> String {
    let mut out = String::with_capacity(text.len());
    // The logical line being assembled: its quote depth and content.
    let mut open: Option<(usize, String)> = None;
    let finish = |out: &mut String, depth: usize, content: &str| {
        for _ in 0..depth {
            out.push('>');
        }
        if depth > 0 && !content.is_empty() {
            out.push(' ');
        }
        out.push_str(content);
        out.push('\n');
    };
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let depth = line.chars().take_while(|c| *c == '>').count();
        let mut content = &line[depth..];
        // Space-stuffing (and the space after the quote markers).
        content = content.strip_prefix(' ').unwrap_or(content);
        let signature = content == "-- ";
        let soft = !signature && content.ends_with(' ');
        let piece = if soft && delsp {
            &content[..content.len() - 1]
        } else {
            content
        };
        match open.take() {
            Some((open_depth, mut acc)) if open_depth == depth && !signature => {
                acc.push_str(piece);
                if soft {
                    open = Some((depth, acc));
                } else {
                    finish(&mut out, depth, &acc);
                }
            }
            previous => {
                if let Some((open_depth, acc)) = previous {
                    finish(&mut out, open_depth, acc.trim_end());
                }
                if soft {
                    open = Some((depth, piece.to_owned()));
                } else {
                    finish(&mut out, depth, piece);
                }
            }
        }
    }
    if let Some((depth, acc)) = open {
        finish(&mut out, depth, acc.trim_end());
    }
    // `split` yields one line more than there are newlines.
    let extra_newline = if text.ends_with('\n') {
        out.ends_with("\n\n")
    } else {
        out.ends_with('\n')
    };
    if extra_newline {
        out.pop();
    }
    out
}

impl MessageBody {
    pub fn is_empty(&self) -> bool {
        self.plain.as_deref().is_none_or(str::is_empty)
            && self.html.as_deref().is_none_or(str::is_empty)
    }
}

/// Attachment metadata. The bytes are fetched on demand and cached on disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// Gmail attachment id. Empty for attachments whose (small) content Gmail
    /// inlined in the message payload; those are addressed by `part_id`.
    pub id: AttachmentId,
    /// MIME part id within the message (`"1"`, `"2.1"`); stable.
    pub part_id: String,
    pub filename: String,
    pub mime_type: String,
    pub size: u64,
    /// `Content-ID` without angle brackets, for `cid:` references.
    pub content_id: Option<String>,
    /// `Content-Disposition: inline` (typically images embedded in HTML).
    pub inline: bool,
}

// ---------------------------------------------------------------------------
// Rendering model for bodies (output of the HTML/plain -> safe text pipeline)
// ---------------------------------------------------------------------------

/// A sanitised, display-ready message body: a flat list of blocks made of
/// styled text runs. Produced by `rumomail-gmail` (`mime::render_body`) from a
/// [`MessageBody`]; consumed by the reader. It contains **no** markup, no
/// remote resources and no executable content: only text, a small set of
/// style flags, and link targets that are opened solely on explicit user
/// action.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedBody {
    pub blocks: Vec<BodyBlock>,
    /// Number of remote images that were *not* loaded (shown as a notice).
    pub blocked_remote_images: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BodyBlock {
    Paragraph {
        spans: Vec<TextSpan>,
    },
    /// `level` is 1..=6.
    Heading {
        level: u8,
        spans: Vec<TextSpan>,
    },
    /// A quoted reply (`<blockquote>` or `>`-prefixed lines). `depth` >= 1.
    Quote {
        depth: u8,
        spans: Vec<TextSpan>,
    },
    /// `ordinal` is `Some(n)` for ordered lists. `depth` >= 1.
    ListItem {
        depth: u8,
        ordinal: Option<u32>,
        spans: Vec<TextSpan>,
    },
    /// Preformatted text, shown in a monospace font, whitespace preserved.
    Preformatted {
        text: String,
    },
    /// A horizontal rule.
    Rule,
    /// Placeholder for an image that was not loaded. `alt` may be empty.
    /// Kept for bodies rendered before round 4 and for the simplest case;
    /// the round-4 converter emits [`BodyBlock::Image`], which carries the
    /// source kind, a link and the declared size.
    ImagePlaceholder {
        alt: String,
    },
    // ---- round 4 (readable mail; ARCHITECTURE.md section 21.3) ----
    /// **(R4)** A real data table (has `th`, a border, or 2..=8 mostly-text
    /// columns and no nested tables). Layout tables never become this: they
    /// are flattened into block flow. Bounded by the `TABLE_MAX_*` caps.
    Table(Box<TableBlock>),
    /// **(R14)** A call-to-action link drawn as a button ("Track package").
    /// `link` has passed `sanitize_url` (http, https, mailto only) and is
    /// opened only on click, through the reader's `is_safe_link`.
    Button {
        label: String,
        link: String,
    },
    /// **(R6, R7, R19)** An image. Nothing is ever fetched because of it:
    /// remote images stay placeholders; `cid:` images are drawn from the
    /// message's own attachment bytes, decoded off the UI thread.
    Image(Box<ImageBlock>),
    /// **(R11)** A "Forwarded message" header block turned into a card.
    Forwarded(Box<ForwardedHeader>),
    /// **(R8, R10, R13, R16, R18)** Presentation attributes for one inner
    /// block. Never nested (use [`BodyBlock::styled`], which flattens), and
    /// never wraps a block whose attributes are all default.
    Styled {
        attrs: BlockAttrs,
        inner: Box<BodyBlock>,
    },
}

/// Caps that keep table conversion linear in the input (R4). A table over
/// a cap keeps its first rows/columns and sets [`TableBlock::truncated`].
pub const TABLE_MAX_COLUMNS: usize = 8;
pub const TABLE_MAX_ROWS: usize = 200;
pub const TABLE_MAX_CELL_CHARS: usize = 500;

/// **(R4)** A data table. `header` may be empty; every row has at most
/// [`TABLE_MAX_COLUMNS`] cells (short rows are padded by the reader).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableBlock {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub header: Vec<TableCell>,
    pub rows: Vec<Vec<TableCell>>,
    /// Per column; numeric columns are `End` (right-aligned).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub align: Vec<CellAlign>,
    /// Rows or columns were dropped by the caps.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCell {
    pub spans: Vec<TextSpan>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellAlign {
    #[default]
    Start,
    Center,
    End,
}

/// **(R6, R7, R19)** An image in a body.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageBlock {
    /// Alt text (may be empty).
    #[serde(default)]
    pub alt: String,
    pub source: ImageSource,
    /// The enclosing `<a href>`, sanitised (http, https, mailto).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Declared size in CSS pixels, if any (capped by the converter).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// Where an image's pixels would come from. **Nothing is fetched**: a
/// `Remote` image is never loaded (decision D2 is open), an `Inline` one is
/// drawn from the message's own attachment with this `Content-ID`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageSource {
    /// An `http(s)` image; `url` has passed `sanitize_url`. Shown as a
    /// "remote image" placeholder.
    Remote { url: String },
    /// `cid:<content_id>` (angle brackets removed).
    Inline { content_id: String },
    /// No usable source (data: URIs, unknown schemes, missing `src`).
    #[default]
    Unknown,
}

/// **(R11)** The parsed header of a forwarded message.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardedHeader {
    /// "Name <address>" as written in the forwarded header.
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

/// **(R8, R10, R13, R16, R18)** How a block is presented. All default =
/// an ordinary block (and then no [`BodyBlock::Styled`] wrapper exists).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlockAttrs {
    /// Right-to-left paragraph (R8): wrapped in logical order and
    /// right-aligned; list markers and quote bars mirrored.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rtl: bool,
    /// Fine print (R18): drawn one step smaller.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub small: bool,
    /// De-emphasised colour (footers, signatures).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
    /// Part of the sender's signature (after `-- `, R10).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub signature: bool,
    /// Part of quoted reply history (R13, R16): the reader may fold it.
    /// Only blocks with this flag (or legacy `Quote` blocks without any
    /// attributes) are folded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history: bool,
    /// A `Quote` that is a pull-quote, never folded (R13).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pull_quote: bool,
    /// A non-`Quote` block (list item, heading, table) that sits inside a
    /// quote of this depth (R13); 0 = not quoted.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub quote_depth: u8,
    /// **(R12)** A later paragraph of the same list item (`<li><p>a</p>
    /// <p>b</p></li>`): drawn indented under the item, without a marker.
    /// Only meaningful on a `ListItem`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continuation: bool,
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

impl BlockAttrs {
    pub fn is_default(&self) -> bool {
        *self == BlockAttrs::default()
    }
}

impl BodyBlock {
    /// `self` with presentation attributes. Flattens: styling a `Styled`
    /// block replaces its attributes; default attributes return the plain
    /// block.
    pub fn styled(self, attrs: BlockAttrs) -> BodyBlock {
        let inner = match self {
            BodyBlock::Styled { inner, .. } => *inner,
            other => other,
        };
        if attrs.is_default() {
            inner
        } else {
            BodyBlock::Styled {
                attrs,
                inner: Box::new(inner),
            }
        }
    }

    /// The attributes and the block they apply to (`self` and defaults for
    /// an unstyled block). Every consumer that matches on blocks should
    /// match on the second element.
    pub fn parts(&self) -> (BlockAttrs, &BodyBlock) {
        match self {
            BodyBlock::Styled { attrs, inner } => (*attrs, inner.as_ref()),
            other => (BlockAttrs::default(), other),
        }
    }

    /// The text runs of a text block (paragraph, heading, quote, list item).
    pub fn spans(&self) -> Option<&[TextSpan]> {
        match self.parts().1 {
            BodyBlock::Paragraph { spans }
            | BodyBlock::Heading { spans, .. }
            | BodyBlock::Quote { spans, .. }
            | BodyBlock::ListItem { spans, .. } => Some(spans),
            _ => None,
        }
    }

    /// One block as plain text (no trailing newline): quoting in replies,
    /// AI context, MCP bodies, print fallbacks and tests.
    ///
    /// A link whose label names another domain than its target keeps the
    /// real target in brackets: plain text (quotes, AI context, MCP) has no
    /// warning badge (R15).
    pub fn plain_text(&self) -> String {
        let join = |spans: &[TextSpan]| {
            let mut out = String::new();
            for span in spans {
                out.push_str(&span.text);
                if let Some(link) = &span.link
                    && crate::links::link_mismatch(&span.text, link)
                {
                    out.push_str(" [");
                    out.push_str(link);
                    out.push(']');
                }
            }
            out
        };
        match self.parts().1 {
            BodyBlock::Paragraph { spans }
            | BodyBlock::Heading { spans, .. }
            | BodyBlock::ListItem { spans, .. } => join(spans),
            BodyBlock::Quote { depth, spans } => {
                let mut out = "> ".repeat(usize::from(*depth));
                out.push_str(&join(spans));
                out
            }
            BodyBlock::Preformatted { text } => text.clone(),
            BodyBlock::Rule => "---".into(),
            BodyBlock::ImagePlaceholder { alt } => {
                if alt.is_empty() {
                    String::new()
                } else {
                    format!("[image: {alt}]")
                }
            }
            BodyBlock::Image(image) => {
                if image.alt.is_empty() {
                    String::new()
                } else {
                    format!("[image: {}]", image.alt)
                }
            }
            BodyBlock::Button { label, link } => format!("[{label}]({link})"),
            BodyBlock::Table(table) => {
                let row = |cells: &[TableCell]| {
                    cells
                        .iter()
                        .map(|c| join(&c.spans))
                        .collect::<Vec<_>>()
                        .join("\t")
                };
                let mut lines = Vec::with_capacity(table.rows.len() + 1);
                if !table.header.is_empty() {
                    lines.push(row(&table.header));
                }
                lines.extend(table.rows.iter().map(|r| row(r)));
                lines.join("\n")
            }
            BodyBlock::Forwarded(fwd) => {
                let mut out = format!(
                    "---------- Forwarded message ----------\nFrom: {}",
                    fwd.from
                );
                for (name, value) in [
                    ("Date", &fwd.date),
                    ("Subject", &fwd.subject),
                    ("To", &fwd.to),
                ] {
                    if let Some(value) = value {
                        out.push_str(&format!("\n{name}: {value}"));
                    }
                }
                out
            }
            // `parts()` never returns a `Styled` block.
            BodyBlock::Styled { inner, .. } => inner.plain_text(),
        }
    }
}

/// **(R1)** Options for turning a [`MessageBody`] into a [`RenderedBody`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RenderOptions {
    /// Settings > Reading "Prefer plain text": use the `text/plain` part
    /// whenever there is one. Default `false`: the HTML part wins unless its
    /// conversion is degenerate (no text blocks, only image placeholders, or
    /// the bounded parser's fallback fired).
    pub prefer_plain: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextSpan {
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub italic: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub underline: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strikethrough: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub code: bool,
    /// Link target. Only `http:`, `https:` and `mailto:` URLs survive
    /// sanitisation; everything else is dropped to `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

impl TextSpan {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Default::default()
        }
    }
}

impl RenderedBody {
    /// Concatenated text of all blocks, one block per line. Used for quoting
    /// in replies, for AI context and for tests.
    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            out.push_str(&block.plain_text());
            out.push('\n');
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Drafts and outgoing mail
// ---------------------------------------------------------------------------

/// How a draft relates to an existing message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComposeMode {
    #[default]
    New,
    Reply,
    ReplyAll,
    Forward,
}

/// A file the user attached to a draft. Read from disk when the message is
/// built for sending.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftAttachment {
    pub path: PathBuf,
    pub filename: String,
    pub mime_type: String,
    pub size: u64,
}

/// A message being composed. Persisted locally on every edit (cheap), pushed
/// to Gmail's Drafts by the outbox, and turned into an RFC 5322 message by
/// `rumomail-gmail` when sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    /// `"local:<uuid>"` until Gmail has assigned an id.
    pub id: DraftId,
    pub account_id: AccountId,
    pub mode: ComposeMode,
    /// Thread this draft belongs to (replies/forwards); `None` for new mail.
    pub thread_id: Option<ThreadId>,
    /// The message being replied to / forwarded.
    pub in_reply_to_message: Option<MessageId>,
    /// Value for the outgoing `In-Reply-To` header.
    pub in_reply_to: Option<String>,
    /// Values for the outgoing `References` header.
    pub references: Vec<String>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub subject: String,
    /// What the user typed (plain text, `\n` line endings).
    pub body: String,
    /// Quoted original appended below `body` when sending (plain text,
    /// already `>`-prefixed for replies / with a forward header block).
    pub quoted: Option<String>,
    pub attachments: Vec<DraftAttachment>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// The RFC 5322 `Message-ID` (without angle brackets) this draft is
    /// sent under. `None` until the outbox first tries to send it; the
    /// worker stores it *before* the request leaves, so a send whose answer
    /// was lost (timeout, crash) can be recognised on the server instead of
    /// being sent a second time. The service clears it when the content
    /// changes: an edited draft is a different message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_message_id: Option<String>,
    /// The `Message-ID` (without angle brackets) every upload of this
    /// draft to the server's Drafts carries, for the whole life of the
    /// draft. It is what makes a draft upload repeatable: when the answer
    /// to an upload is lost, the retry (even of edited content) lets the
    /// backend recognise and replace the copy the server already stored
    /// instead of leaving it behind as a second draft. Never the id the
    /// message is sent under (that is `send_message_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_message_id: Option<String>,
    /// The formatted document when the user used rich text; `body` is then
    /// its plain-text mirror (`RichText::to_plain`). `None` for plain-text
    /// drafts. See [`crate::richtext`] for how it is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rich: Option<RichText>,
    /// The identity chosen in the From picker (`identity::Identity`): its
    /// address and display name. `None` = the account's default identity,
    /// resolved when the message is built. An address that is no longer an
    /// identity of the account is sent from the default instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Address>,
    /// `Reply-To` for the message (from the chosen identity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<Address>,
}

impl Draft {
    /// A blank draft for `account_id` with the given id and timestamps = now.
    pub fn new(id: DraftId, account_id: AccountId) -> Self {
        let now = Timestamp::now();
        Self {
            id,
            account_id,
            mode: ComposeMode::New,
            thread_id: None,
            in_reply_to_message: None,
            in_reply_to: None,
            references: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: String::new(),
            body: String::new(),
            quoted: None,
            attachments: Vec::new(),
            created_at: now,
            updated_at: now,
            send_message_id: None,
            upload_message_id: None,
            rich: None,
            from: None,
            reply_to: None,
        }
    }

    /// Send as `identity` (`None` = the account's default).
    pub fn set_identity(&mut self, from: Option<Address>, reply_to: Option<Address>) {
        self.from = from;
        self.reply_to = reply_to;
    }

    /// Replace the text with a formatted document, keeping `body` in step.
    /// A document without formatting is stored as plain text only.
    pub fn set_rich(&mut self, document: RichText) {
        let document = document.sanitized();
        self.body = document.to_plain();
        self.rich = (!document.is_plain()).then_some(document);
    }

    /// What the composer's title bar says: the subject if there is one,
    /// otherwise what kind of message this is. (A reopened draft is not a
    /// "New message".)
    pub fn title(&self) -> String {
        let subject = self.subject.trim();
        if !subject.is_empty() {
            return subject.to_owned();
        }
        match self.mode {
            ComposeMode::New if self.is_blank() => "New message".into(),
            ComposeMode::New => "Draft".into(),
            ComposeMode::Reply | ComposeMode::ReplyAll => "Reply".into(),
            ComposeMode::Forward => "Forward".into(),
        }
    }

    /// Whether `other` would go out as the same message: recipients,
    /// subject, text, attachments and threading all equal (ids, timestamps
    /// and the send marker are not compared).
    pub fn same_content(&self, other: &Draft) -> bool {
        self.account_id == other.account_id
            && self.thread_id == other.thread_id
            && self.in_reply_to == other.in_reply_to
            && self.references == other.references
            && self.to == other.to
            && self.cc == other.cc
            && self.bcc == other.bcc
            && self.subject == other.subject
            && self.body == other.body
            && self.rich == other.rich
            && self.quoted == other.quoted
            && self.attachments == other.attachments
            && self.from == other.from
            && self.reply_to == other.reply_to
    }

    /// No recipients, subject, body or attachments: safe to discard silently.
    pub fn is_blank(&self) -> bool {
        self.to.is_empty()
            && self.cc.is_empty()
            && self.bcc.is_empty()
            && self.subject.trim().is_empty()
            && self.body.trim().is_empty()
            && self.attachments.is_empty()
    }

    pub fn has_recipients(&self) -> bool {
        !(self.to.is_empty() && self.cc.is_empty() && self.bcc.is_empty())
    }

    /// The full plain-text body as it will be sent: `body` followed by the
    /// quoted original, separated by a blank line.
    pub fn full_text(&self) -> String {
        match self.quoted.as_deref() {
            Some(q) if !q.is_empty() => format!("{}\n\n{}", self.body.trim_end(), q),
            _ => self.body.clone(),
        }
    }
}

/// A snippet without the quoted mail of a reply: the text before the
/// "On … wrote:" attribution line, or, when the snippet starts with that
/// line, what follows it. Without this a sent reply is summarised by the
/// header of the mail it answers instead of by what was written.
///
/// Snippets are cut to a length (by Gmail, or by the backend that made
/// them), and with real mail the attribution is long (date, name and
/// address), so the cut usually falls *inside* it, before "wrote:". Such an
/// unfinished attribution at the end is removed as well: see
/// [`cut_attribution_tail`].
///
/// The store applies it when it writes `messages.snippet` and derives
/// `ThreadSummary::snippet`, so every consumer (thread list, search overlay,
/// MCP, notifications, widget) sees the cleaned text.
pub fn clean_snippet(snippet: &str) -> &str {
    const WROTE: &str = " wrote:";
    let Some(end) = snippet.find(WROTE) else {
        return cut_attribution_tail(snippet);
    };
    // The "On " that starts the attribution: the last one before "wrote:"
    // at the start of the text or after white space.
    let head = &snippet[..end];
    let start = head
        .rmatch_indices("On ")
        .map(|(at, _)| at)
        .find(|at| *at == 0 || head[..*at].ends_with(char::is_whitespace));
    let Some(start) = start else {
        return snippet;
    };
    if end - start > MAX_ATTRIBUTION {
        return snippet;
    }
    let before = snippet[..start].trim_end();
    if !before.is_empty() {
        return before;
    }
    let after =
        snippet[end + WROTE.len()..].trim_start_matches(|c: char| c == '>' || c.is_whitespace());
    if after.is_empty() { snippet } else { after }
}

/// The longest "On … wrote:" line taken for an attribution, in bytes.
const MAX_ATTRIBUTION: usize = 160;

/// `snippet` without an attribution line that the length limit cut off
/// before its "wrote:" ("…thanks On Thu, 17 Dec 2026 at 10:02, Priya Ra").
/// What is removed is the last "On …" that
///
/// * follows other text (an attribution alone is all there is to show),
/// * runs to the end of the snippet without finishing a sentence (a
///   complete "On Friday, we ship." is somebody's own words and stays),
/// * is no longer than an attribution, and
/// * looks like a date and a name: it has a digit or the start of an
///   address, or it has a comma and starts a sentence.
///
/// When the test is wrong, the cost is the last unfinished sentence of a
/// snippet that was cut off anyway.
fn cut_attribution_tail(snippet: &str) -> &str {
    // An ellipsis is how a backend marks the cut: not part of the text.
    let text = snippet
        .trim_end()
        .trim_end_matches('…')
        .trim_end_matches("...")
        .trim_end();
    let candidates = text
        .rmatch_indices("On ")
        .map(|(at, _)| at)
        .filter(|at| text[..*at].ends_with(char::is_whitespace));
    for start in candidates {
        let before = text[..start].trim_end();
        let tail = &text[start..];
        if before.is_empty() || tail.len() > MAX_ATTRIBUTION {
            return snippet;
        }
        if tail_is_cut_attribution(before, tail) {
            return before;
        }
    }
    snippet
}

fn tail_is_cut_attribution(before: &str, tail: &str) -> bool {
    // A sentence ends inside the tail, or the tail is a finished sentence:
    // prose. A full stop inside an address ("<priya@x.") is neither.
    let last_word = tail.rsplit(char::is_whitespace).next().unwrap_or(tail);
    let in_address = last_word.contains(['@', '<']);
    let finished = tail.ends_with(['?', '!']) || (tail.ends_with('.') && !in_address);
    let sentence_inside = tail.contains("? ")
        || tail.contains("! ")
        || tail
            .match_indices(". ")
            .any(|(at, _)| tail[at + 2..].starts_with(char::is_uppercase));
    if finished || sentence_inside {
        return false;
    }
    let dated = tail.contains(|c: char| c == '@' || c == '<' || c.is_ascii_digit());
    let starts_sentence = before.ends_with(['.', '?', '!', ':', '…', ')']);
    dated || (tail.contains(',') && starts_sentence)
}

/// Subject for a reply: prefixes `Re: ` unless already present (any case).
pub fn reply_subject(subject: &str) -> String {
    let s = subject.trim();
    if s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("re:")) {
        s.to_owned()
    } else {
        format!("Re: {s}")
    }
}

/// Subject for a forward: prefixes `Fwd: ` unless already `Fwd:`/`Fw:`.
pub fn forward_subject(subject: &str) -> String {
    let s = subject.trim();
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("fwd:") || lower.starts_with("fw:") {
        s.to_owned()
    } else {
        format!("Fwd: {s}")
    }
}

/// Recipients for a reply to `message` written by the user, whose addresses
/// (every account and identity) are `me`.
///
/// * Reply: `Reply-To` if present, else `From`; if the message is one I sent,
///   reply to its `To` instead.
/// * Reply-all: the above plus every other `To`/`Cc` address, minus all of
///   my addresses, deduplicated; the extra ones go to Cc.
///
/// Returns `(to, cc)`.
pub fn reply_recipients(
    message: &Message,
    me: &crate::identity::Me,
    reply_all: bool,
) -> (Vec<Address>, Vec<Address>) {
    let from_me = me.is_me(&message.from.email);
    let mut to: Vec<Address> = if from_me {
        let others: Vec<Address> = message
            .to
            .iter()
            .filter(|a| !me.is_me(&a.email))
            .cloned()
            .collect();
        // A note to myself is answered to myself.
        if others.is_empty() {
            message.to.clone()
        } else {
            others
        }
    } else if !message.reply_to.is_empty() {
        message.reply_to.clone()
    } else {
        vec![message.from.clone()]
    };
    dedup_addresses(&mut to);
    let mut cc = Vec::new();
    if reply_all {
        let others: Vec<&Address> = if from_me {
            message.cc.iter().collect()
        } else {
            message.to.iter().chain(message.cc.iter()).collect()
        };
        for a in others {
            if me.is_me(&a.email) || to.iter().any(|t| t.same_mailbox(&a.email)) {
                continue;
            }
            cc.push(a.clone());
        }
        dedup_addresses(&mut cc);
    }
    (to, cc)
}

fn dedup_addresses(list: &mut Vec<Address>) {
    let mut seen: Vec<String> = Vec::new();
    list.retain(|a| {
        let key = a.email.trim().to_ascii_lowercase();
        if seen.contains(&key) {
            false
        } else {
            seen.push(key);
            true
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Me;

    #[test]
    fn reply_snippets_lose_the_quote_header() {
        assert_eq!(
            clean_snippet(
                "Agreed, Saturday works. On Thu, 17 Dec 2026 at 10:02, Priya <p@x.example> wrote: > Shall we"
            ),
            "Agreed, Saturday works."
        );
        assert_eq!(
            clean_snippet("On Thu, 17 Dec 2026, Priya Raman wrote: > > Shall we meet?"),
            "Shall we meet?"
        );
        for text in [
            "",
            "Morning! I went through the document.",
            "She wrote: yes",
            "Once upon a time someone wrote: hello",
            "On Thursday wrote:",
        ] {
            assert_eq!(clean_snippet(text), text);
        }
        assert_eq!(
            clean_snippet("Très bien — à samedi. On Fri, Zoë wrote: > d’accord"),
            "Très bien — à samedi."
        );
    }

    #[test]
    fn an_attribution_cut_off_by_the_snippet_length_is_removed() {
        // What Gmail and the mock store keep: the first N characters, which
        // end inside the attribution, before "wrote:".
        for (cut, clean) in [
            (
                "Who owns the rollout plan? On an earlier day, someone ",
                "Who owns the rollout plan?",
            ),
            (
                "Sounds great, thanks On Thu, Dec 17, 2026 at 10:02 AM Priya Raman <priya.ra",
                "Sounds great, thanks",
            ),
            ("Sounds good!\nOn 17/12/2026 10:02, Priya", "Sounds good!"),
            (
                "Thanks (see below) On Thu, Dec 17, 2026 at 10:02 AM Priya…",
                "Thanks (see below)",
            ),
            (
                "Très bien — à samedi. On Fri, 18 déc. 2026 à",
                "Très bien — à samedi.",
            ),
        ] {
            assert_eq!(clean_snippet(cut), clean, "{cut:?}");
        }
        // Wherever the limit falls in a full attribution, none of it is left.
        let full = "See you then. On Thu, 17 Dec 2026 at 10:02, Priya Raman <priya@x.example> wrote: > Shall we";
        let attribution = full.find(" On ").unwrap();
        for end in attribution + " On Thu,".len()..=full.len() {
            assert_eq!(clean_snippet(&full[..end]), "See you then.", "cut at {end}");
        }
        // Somebody's own words stay, finished or not; so does an
        // attribution that is all there is.
        for text in [
            "On Friday, we ship.",
            "We are late. On Friday, 18 December we ship.",
            "We are late. On Friday we ship and then",
            "It Depends On the plan, as always",
            "Let us talk. On reflection I would rather wait",
            "Fine. On Monday, yes. Then we",
            "On Thu, 17 Dec 2026 at 10:02, Priya",
        ] {
            assert_eq!(clean_snippet(text), text, "{text:?}");
        }
    }

    #[test]
    fn draft_titles_and_rich_text() {
        let mut draft = Draft::new(DraftId::new("local:1"), AccountId(1));
        assert_eq!(draft.title(), "New message");
        draft.body = "half-written".into();
        assert_eq!(draft.title(), "Draft", "a reopened draft is not new");
        draft.mode = ComposeMode::ReplyAll;
        assert_eq!(draft.title(), "Reply");
        draft.subject = "  Q3 plan ".into();
        assert_eq!(draft.title(), "Q3 plan");

        let plain = draft.clone();
        draft.set_rich(RichText::from_plain("just text"));
        assert_eq!(draft.body, "just text");
        assert_eq!(draft.rich, None, "unformatted documents stay plain");
        draft.set_rich(RichText {
            blocks: vec![BodyBlock::Paragraph {
                spans: vec![TextSpan {
                    text: "half-written".into(),
                    bold: true,
                    ..TextSpan::default()
                }],
            }],
        });
        assert_eq!(draft.body, "half-written");
        assert!(draft.rich.is_some());
        let mut same_text = plain.clone();
        same_text.subject = draft.subject.clone();
        same_text.mode = draft.mode;
        assert!(!draft.same_content(&same_text), "formatting is content");
    }

    #[test]
    fn local_thread_state_and_legacy_rows() {
        let json = r#"{"key":{"account_id":1,"thread_id":"t"},"subject":"s","snippet":"",
            "participants":[],"last_date":100,"message_count":1,"unread":false,
            "starred":false,"important":false,"has_attachments":false,"has_draft":false,
            "label_ids":[]}"#;
        let mut t: ThreadSummary = serde_json::from_str(json).unwrap();
        assert_eq!(t.local, ThreadLocal::default());
        assert_eq!(t.sort_date(), Timestamp(100));
        t.local.resurfaced_at = Some(Timestamp(500));
        assert_eq!(t.sort_date(), Timestamp(500));
        t.last_date = Timestamp(900);
        assert_eq!(t.sort_date(), Timestamp(900), "a newer message wins");
        assert!(!t.is_snoozed());

        let state: SyncState = serde_json::from_str(
            r#"{"history_id":7,"initial_sync_done":true,
                "initial_page_token":null,"initial_threads_synced":3,
                "last_synced_at":null,"last_error":null}"#,
        )
        .unwrap();
        assert_eq!(state.cursor, None);
        assert_eq!(
            state.effective_cursor(),
            Some(SyncCursor::gmail_history(HistoryId(7)))
        );
        assert!(!state.backfill.complete);

        let account: Account = serde_json::from_str(
            r#"{"id":1,"email":"a@b.c","display_name":"A","position":0,"color_index":0,
                "signature":"","authenticated":true,"created_at":0}"#,
        )
        .unwrap();
        assert_eq!(account.connection, Connection::GmailApi);
    }

    #[test]
    fn drafts_saved_before_the_send_marker_existed_still_load() {
        let mut draft = Draft::new(DraftId::new("local:1"), AccountId(1));
        draft.subject = "Hi".into();
        let mut json = serde_json::to_value(&draft).unwrap();
        // Unset, the field is not written at all (old readers are fine).
        assert!(json.get("send_message_id").is_none());
        assert_eq!(
            serde_json::from_value::<Draft>(json.clone()).unwrap(),
            draft
        );
        json["send_message_id"] = "abc@example.com".into();
        let marked: Draft = serde_json::from_value(json).unwrap();
        assert_eq!(marked.send_message_id.as_deref(), Some("abc@example.com"));
        // The marker is not part of what the message says.
        assert!(marked.same_content(&draft));
        let mut edited = marked.clone();
        edited.body.push('!');
        assert!(!edited.same_content(&marked));
    }

    fn msg(from: &str, to: &[&str], cc: &[&str]) -> Message {
        Message {
            account_id: AccountId(1),
            id: MessageId::new("m1"),
            thread_id: ThreadId::new("t1"),
            from: Address::bare(from),
            to: to.iter().map(|e| Address::bare(*e)).collect(),
            cc: cc.iter().map(|e| Address::bare(*e)).collect(),
            bcc: vec![],
            reply_to: vec![],
            subject: "Hello".into(),
            snippet: String::new(),
            date: Timestamp(1),
            label_ids: vec![LabelId::new("INBOX"), LabelId::new("UNREAD")],
            size_estimate: 0,
            rfc822_message_id: None,
            in_reply_to: None,
            references: vec![],
            attachments: vec![],
            history_id: None,
            unsubscribe: None,
            delivered_to: Vec::new(),
        }
    }

    #[test]
    fn address_parse_forms() {
        assert_eq!(Address::parse("a@b.c"), Some(Address::bare("a@b.c")));
        assert_eq!(Address::parse(" <a@b.c> "), Some(Address::bare("a@b.c")));
        assert_eq!(
            Address::parse("Ada L <a@b.c>"),
            Some(Address::new("Ada L", "a@b.c"))
        );
        assert_eq!(
            Address::parse("\"Lovelace, Ada\" <a@b.c>"),
            Some(Address::new("Lovelace, Ada", "a@b.c"))
        );
        assert_eq!(Address::parse("not an address"), None);
        assert_eq!(Address::parse("a@"), None);
        assert_eq!(Address::parse("@b"), None);
        assert_eq!(Address::parse("a@b@c"), None);
        assert_eq!(Address::parse(""), None);
    }

    #[test]
    fn address_list_respects_quotes() {
        let (ok, bad) = Address::parse_list(
            "\"Lovelace, Ada\" <ada@x.org>, bob@x.org; nope ,, Carol <c@x.org>",
        );
        assert_eq!(
            ok,
            vec![
                Address::new("Lovelace, Ada", "ada@x.org"),
                Address::bare("bob@x.org"),
                Address::new("Carol", "c@x.org"),
            ]
        );
        assert_eq!(bad, vec!["nope".to_string()]);
    }

    #[test]
    fn address_display_and_header() {
        let a = Address::new("Ada \"The Countess\" Lovelace", "ada@x.org");
        assert_eq!(a.display(), "Ada \"The Countess\" Lovelace");
        assert_eq!(a.short(), "Ada");
        assert_eq!(
            a.to_header(),
            "\"Ada \\\"The Countess\\\" Lovelace\" <ada@x.org>"
        );
        let b = Address::bare("bob.smith@x.org");
        assert_eq!(b.display(), "bob.smith@x.org");
        assert_eq!(b.short(), "bob.smith");
        assert_eq!(b.to_header(), "bob.smith@x.org");
        assert!(b.same_mailbox(" Bob.Smith@X.org "));
        // Header form round-trips through parse.
        assert_eq!(Address::parse(&a.to_header()), Some(a));
    }

    #[test]
    fn subjects() {
        assert_eq!(reply_subject("Hello"), "Re: Hello");
        assert_eq!(reply_subject("RE: Hello"), "RE: Hello");
        assert_eq!(reply_subject("  re: x "), "re: x");
        assert_eq!(forward_subject("Hello"), "Fwd: Hello");
        assert_eq!(forward_subject("FW: Hello"), "FW: Hello");
        assert_eq!(forward_subject("fwd: Hello"), "fwd: Hello");
        // Non-ASCII subjects shorter than 3 bytes of prefix must not panic.
        assert_eq!(reply_subject("日"), "Re: 日");
        assert_eq!(reply_subject("é日本"), "Re: é日本");
    }

    #[test]
    fn reply_and_reply_all_recipients() {
        let m = msg(
            "ada@x.org",
            &["me@x.org", "bob@x.org"],
            &["carol@x.org", "ME@x.org"],
        );
        let (to, cc) = reply_recipients(&m, &Me::single("me@x.org"), false);
        assert_eq!(to, vec![Address::bare("ada@x.org")]);
        assert!(cc.is_empty());

        let (to, cc) = reply_recipients(&m, &Me::single("me@x.org"), true);
        assert_eq!(to, vec![Address::bare("ada@x.org")]);
        assert_eq!(
            cc,
            vec![Address::bare("bob@x.org"), Address::bare("carol@x.org")]
        );
    }

    #[test]
    fn reply_honours_reply_to_and_own_messages() {
        let mut m = msg("list@x.org", &["me@x.org"], &[]);
        m.reply_to = vec![Address::bare("author@x.org")];
        assert_eq!(
            reply_recipients(&m, &Me::single("me@x.org"), false).0,
            vec![Address::bare("author@x.org")]
        );

        // Replying to my own sent message goes to the original recipients.
        let mine = msg("me@x.org", &["bob@x.org"], &["carol@x.org"]);
        let (to, cc) = reply_recipients(&mine, &Me::single("me@x.org"), true);
        assert_eq!(to, vec![Address::bare("bob@x.org")]);
        assert_eq!(cc, vec![Address::bare("carol@x.org")]);
    }

    #[test]
    fn reply_all_leaves_out_every_one_of_my_addresses() {
        let me = Me::from_emails([
            ("me@x.org", AccountId(1)),
            ("sales@x.org", AccountId(1)),
            ("me@home.example", AccountId(2)),
        ]);
        let m = msg(
            "ada@x.org",
            &["Sales@x.org", "bob@x.org", "me+tag@home.example"],
            &["carol@x.org", "me@x.org"],
        );
        let (to, cc) = reply_recipients(&m, &me, true);
        assert_eq!(to, vec![Address::bare("ada@x.org")]);
        assert_eq!(
            cc,
            vec![Address::bare("bob@x.org"), Address::bare("carol@x.org")]
        );
        // My own message, sent from an alias to another of my addresses and
        // a colleague: the colleague only.
        let mine = msg("sales@x.org", &["me@home.example", "bob@x.org"], &[]);
        let (to, cc) = reply_recipients(&mine, &me, true);
        assert_eq!(to, vec![Address::bare("bob@x.org")]);
        assert!(cc.is_empty());
    }

    #[test]
    fn message_flags_and_labels() {
        let m = msg("a@x.org", &[], &[]);
        assert!(m.is_unread());
        assert!(!m.is_starred());
        assert!(m.has_label(system_labels::INBOX));
    }

    #[test]
    fn label_display_names() {
        let mut l = Label {
            account_id: AccountId(1),
            id: LabelId::new("INBOX"),
            name: "INBOX".into(),
            kind: LabelKind::System,
            color: None,
            show_in_sidebar: true,
            threads_total: 0,
            threads_unread: 0,
            local: LabelPrefs::default(),
        };
        assert_eq!(l.display_name(), "Inbox");
        assert_eq!(l.leaf_name(), "Inbox");
        l.id = LabelId::new("Label_7");
        l.name = "Work/Invoices".into();
        l.kind = LabelKind::User;
        assert_eq!(l.display_name(), "Work/Invoices");
        assert_eq!(l.leaf_name(), "Invoices");
        assert_eq!(system_label_display_name("NOPE"), None);
    }

    #[test]
    fn label_effective_colour_prefers_the_local_override() {
        let gmail = LabelColor {
            background: "#16a766".into(),
            text: "#ffffff".into(),
        };
        let mine = LabelColor {
            background: "#123456".into(),
            text: "#ffffff".into(),
        };
        let mut l = Label {
            account_id: AccountId(1),
            id: LabelId::new("Label_7"),
            name: "Work".into(),
            kind: LabelKind::User,
            color: None,
            show_in_sidebar: true,
            threads_total: 0,
            threads_unread: 0,
            local: LabelPrefs::default(),
        };
        assert_eq!(l.effective_color(), None);
        l.color = Some(gmail.clone());
        assert_eq!(l.effective_color(), Some(&gmail));
        l.local.color_override = Some(mine.clone());
        assert_eq!(l.effective_color(), Some(&mine));
        assert_eq!(l.color.as_ref(), Some(&gmail), "Gmail's colour is kept");

        // Labels cached before local prefs existed still deserialise.
        let old = r#"{"account_id":1,"id":"Label_7","name":"Work","kind":"user","color":null,
            "show_in_sidebar":true,"threads_total":0,"threads_unread":0}"#;
        let parsed: Label = serde_json::from_str(old).unwrap();
        assert_eq!(parsed.local, LabelPrefs::default());
    }

    #[test]
    fn account_tag_alias_and_colour() {
        let mut a = Account {
            id: AccountId(1),
            email: "ada.lovelace@example.com".into(),
            display_name: "Ada Lovelace".into(),
            position: 0,
            color_index: 1,
            alias: None,
            color: None,
            notify: NotifyRule::default(),
            signature: String::new(),
            authenticated: true,
            created_at: Timestamp(0),
            connection: Connection::default(),
        };
        let mut b = a.clone();
        b.id = AccountId(2);
        b.color_index = 2;
        assert!(accounts_sharing_color(&[a.clone(), b.clone()]).is_empty());
        b.color = Some(a.tag_color().to_uppercase());
        assert_eq!(
            accounts_sharing_color(&[a.clone(), b.clone()]),
            vec![(AccountId(1), AccountId(2))],
            "same colour, different spelling"
        );
        assert_eq!(a.tag(), "ada.lovelace");
        assert_eq!(a.label(), "ada.lovelace@example.com");
        assert_eq!(a.tag_color(), crate::color::ACCOUNT_COLORS[1]);
        assert_eq!(a.notify, NotifyRule::InboxOnly);

        a.alias = Some("Work".into());
        a.color = Some("#FF8800".into());
        assert_eq!(a.tag(), "Work");
        assert_eq!(a.label(), "Work");
        assert_eq!(a.tag_color(), "#ff8800");
        // A blank alias counts as unset.
        a.alias = Some("   ".into());
        assert_eq!(a.tag(), "ada.lovelace");

        assert_eq!(Account::normalize_alias("  Work \n"), Some("Work".into()));
        assert_eq!(Account::normalize_alias(" \t "), None);
        assert_eq!(
            Account::normalize_alias(&"x".repeat(100))
                .unwrap()
                .chars()
                .count(),
            Account::MAX_ALIAS_CHARS
        );

        // Accounts stored before tags existed still deserialise.
        let old = r#"{"id":1,"email":"a@x.org","display_name":"A","position":0,"color_index":0,
            "signature":"","authenticated":true,"created_at":0}"#;
        let parsed: Account = serde_json::from_str(old).unwrap();
        assert_eq!((parsed.alias, parsed.color), (None, None));
    }

    #[test]
    fn draft_helpers() {
        let mut d = Draft::new(DraftId::new("local:1"), AccountId(1));
        assert!(d.is_blank());
        assert!(!d.has_recipients());
        d.body = "Thanks!\n".into();
        d.quoted = Some("> earlier".into());
        d.to.push(Address::bare("a@x.org"));
        assert!(!d.is_blank());
        assert!(d.has_recipients());
        assert_eq!(d.full_text(), "Thanks!\n\n> earlier");
    }

    #[test]
    fn rendered_body_plain_text() {
        let body = RenderedBody {
            blocks: vec![
                BodyBlock::Heading {
                    level: 1,
                    spans: vec![TextSpan::plain("Title")],
                },
                BodyBlock::Paragraph {
                    spans: vec![
                        TextSpan::plain("Hello "),
                        TextSpan {
                            text: "world".into(),
                            bold: true,
                            ..Default::default()
                        },
                    ],
                },
                BodyBlock::Quote {
                    depth: 2,
                    spans: vec![TextSpan::plain("old")],
                },
                BodyBlock::Rule,
                BodyBlock::ImagePlaceholder { alt: "logo".into() },
            ],
            blocked_remote_images: 1,
        };
        assert_eq!(
            body.to_plain_text(),
            "Title\nHello world\n> > old\n---\n[image: logo]\n"
        );
        // Style flags that are false are omitted from the serialised form.
        let json = serde_json::to_string(&TextSpan::plain("x")).unwrap();
        assert_eq!(json, r#"{"text":"x"}"#);
    }

    #[test]
    fn format_flowed_joins_soft_breaks_only() {
        let text = "Hi team,\n\nThis is a long paragraph that \nwas soft-wrapped by the \nclient.\nHard break here.\n> quoted that \n> continues\n>> deeper\n-- \nSig line\n";
        assert_eq!(
            decode_format_flowed(text, false),
            "Hi team,\n\nThis is a long paragraph that was soft-wrapped by the client.\nHard break here.\n> quoted that continues\n>> deeper\n-- \nSig line\n"
        );
        // DelSp: the space that marks the soft break is not content.
        assert_eq!(decode_format_flowed("abc \ndef", true), "abcdef");
        assert_eq!(decode_format_flowed("abc \ndef", false), "abc def");
        // Space-stuffed lines lose the stuffing; depth changes end a line.
        assert_eq!(
            decode_format_flowed(" From here \n>quoted", false),
            "From here\n> quoted"
        );
        assert_eq!(decode_format_flowed("", false), "");
    }

    #[test]
    fn round4_blocks_round_trip_flatten_and_read_as_text() {
        let quoted_list = BodyBlock::ListItem {
            depth: 1,
            ordinal: None,
            spans: vec![TextSpan::plain("a charger")],
        }
        .styled(BlockAttrs {
            quote_depth: 1,
            history: true,
            ..Default::default()
        });
        // Styling twice replaces, never nests; default attributes unwrap.
        let restyled = quoted_list.clone().styled(BlockAttrs {
            muted: true,
            ..Default::default()
        });
        assert!(matches!(
            &restyled,
            BodyBlock::Styled { inner, attrs } if !matches!(**inner, BodyBlock::Styled { .. }) && attrs.muted && !attrs.history
        ));
        assert!(matches!(
            restyled.clone().styled(BlockAttrs::default()),
            BodyBlock::ListItem { .. }
        ));
        let (attrs, inner) = quoted_list.parts();
        assert_eq!(attrs.quote_depth, 1);
        assert!(matches!(inner, BodyBlock::ListItem { .. }));
        assert_eq!(quoted_list.spans().map(|s| s.len()), Some(1));

        let body = RenderedBody {
            blocks: vec![
                quoted_list,
                BodyBlock::Table(Box::new(TableBlock {
                    header: vec![
                        TableCell {
                            spans: vec![TextSpan::plain("Date")],
                        },
                        TableCell {
                            spans: vec![TextSpan::plain("Amount")],
                        },
                    ],
                    rows: vec![vec![
                        TableCell {
                            spans: vec![TextSpan::plain("Dec 01")],
                        },
                        TableCell {
                            spans: vec![TextSpan::plain("24.90")],
                        },
                    ]],
                    align: vec![CellAlign::Start, CellAlign::End],
                    truncated: false,
                })),
                BodyBlock::Button {
                    label: "Track package".into(),
                    link: "https://example.com/t".into(),
                },
                BodyBlock::Image(Box::new(ImageBlock {
                    alt: "chart".into(),
                    source: ImageSource::Inline {
                        content_id: "c1@x".into(),
                    },
                    ..Default::default()
                })),
                BodyBlock::Forwarded(Box::new(ForwardedHeader {
                    from: "Ada <ada@example.com>".into(),
                    subject: Some("Plans".into()),
                    ..Default::default()
                })),
            ],
            blocked_remote_images: 0,
        };
        let json = serde_json::to_string(&body).unwrap();
        let back: RenderedBody = serde_json::from_str(&json).unwrap();
        assert_eq!(back, body);
        assert_eq!(
            body.to_plain_text(),
            "a charger\nDate\tAmount\nDec 01\t24.90\n[Track package](https://example.com/t)\n[image: chart]\n---------- Forwarded message ----------\nFrom: Ada <ada@example.com>\nSubject: Plans\n"
        );
        // Bodies stored before round 4 still deserialise.
        let old: RenderedBody = serde_json::from_str(
            r#"{"blocks":[{"type":"image_placeholder","alt":"x"},{"type":"rule"}],"blocked_remote_images":2}"#,
        )
        .unwrap();
        assert_eq!(old.blocks.len(), 2);
    }
}
