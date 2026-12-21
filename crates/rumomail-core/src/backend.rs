//! The remote side: what a mail server can do for one account, the shapes
//! its answers take, and OAuth token storage.
//!
//! Two crates implement [`MailBackend`]: `rumomail-gmail` (`GmailClient`, the
//! Gmail REST API) and `rumomail-imap` (`ImapBackend`, IMAP + SMTP). The sync
//! engine and the outbox (`rumomail-gmail::sync`) are written against the
//! trait and get the backend of an account from its
//! [`crate::account::BackendProvider`], so one engine drives both.
//!
//! ## Vocabulary
//!
//! The trait speaks Gmail's data model (threads, labels, message ids),
//! because that is the product's model. An IMAP backend maps onto it:
//!
//! | Contract | Gmail API | IMAP, Gmail server (`X-GM-EXT-1`) | IMAP, other servers |
//! |---|---|---|---|
//! | `MessageId` | message id | `X-GM-MSGID` (hex, as the API prints it) | `<folder-id>:<uidvalidity>:<uid>` |
//! | `ThreadId` | thread id | `X-GM-THRID` (hex) | id of the thread root from `References`/`In-Reply-To` |
//! | `LabelId` | label id | system labels by their API ids (`INBOX`, `SENT`, … via SPECIAL-USE / `X-GM-LABELS` flags), user labels by name | folder name; SPECIAL-USE folders map to the system ids |
//! | cursor | history id | UIDVALIDITY + HIGHESTMODSEQ + UIDNEXT of `[Gmail]/All Mail` (+ Trash, Spam) | the same per folder |
//!
//! Methods documented with a `users.*` name describe the Gmail call and the
//! behaviour every backend must match.

use crate::account::{Capabilities, SyncCursor};
use crate::cancel::CancelToken;
use crate::error::{Error, Result};
use crate::filters::{FilterSpec, RemoteFilter, VacationSettings};
use crate::ids::{
    AccountId, AttachmentId, DraftId, FilterId, HistoryId, LabelId, MessageId, ThreadId,
};
use crate::model::{LabelColor, LabelKind, Message, MessageBody};
use crate::mutation::LabelDelta;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::fmt;

// ---------------------------------------------------------------------------
// Remote data shapes
// ---------------------------------------------------------------------------

/// `users.getProfile`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub email: String,
    /// The mailbox's current history id (Gmail API). Backends without
    /// history ids report 0; the engine takes its position from
    /// [`MailBackend::current_cursor`], not from here.
    pub history_id: HistoryId,
    pub messages_total: u64,
    pub threads_total: u64,
}

/// A label as the server describes it (no local counts).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLabel {
    pub id: LabelId,
    pub name: String,
    pub kind: LabelKind,
    pub color: Option<LabelColor>,
    pub show_in_sidebar: bool,
}

/// How much of a message to fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageFormat {
    /// Headers, labels, snippet, sizes. No body, **no attachment list**
    /// (Gmail's `format=metadata` omits the part tree). Cheap; used by the
    /// initial sync to fill the list quickly.
    Metadata,
    /// Everything: decoded bodies and the attachment list.
    Full,
}

/// A message from the server. `message.account_id` is already set to the
/// backend's account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMessage {
    pub message: Message,
    /// `Some` iff fetched with [`MessageFormat::Full`].
    pub body: Option<MessageBody>,
    /// Whether `message.attachments` is authoritative (true for `Full`). When
    /// false the store must keep any attachment rows it already has.
    pub attachments_known: bool,
}

/// A thread from the server: all of its messages, oldest first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteThread {
    pub id: ThreadId,
    pub history_id: Option<HistoryId>,
    pub messages: Vec<RemoteMessage>,
}

/// `users.threads.list` parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListThreadsRequest {
    /// Only threads with all of these labels. Empty = whole mailbox.
    pub label_ids: Vec<LabelId>,
    /// Gmail search query (`q`), passed through verbatim.
    pub query: Option<String>,
    pub page_token: Option<String>,
    /// 1..=500. Gmail's default is 100.
    pub max_results: u32,
    pub include_spam_trash: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadIdPage {
    /// Newest first.
    pub thread_ids: Vec<ThreadId>,
    pub next_page_token: Option<String>,
    pub result_size_estimate: u64,
}

/// One entry of `users.history.list`, flattened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HistoryChange {
    MessageAdded {
        message_id: MessageId,
        thread_id: ThreadId,
    },
    MessageDeleted {
        message_id: MessageId,
        thread_id: ThreadId,
    },
    LabelsAdded {
        message_id: MessageId,
        thread_id: ThreadId,
        label_ids: Vec<LabelId>,
    },
    LabelsRemoved {
        message_id: MessageId,
        thread_id: ThreadId,
        label_ids: Vec<LabelId>,
    },
    /// The message's complete label set as of this change (IMAP reports
    /// state, not deltas: `FETCH (FLAGS X-GM-LABELS) (CHANGEDSINCE n)`).
    /// `label_ids` uses the contract's vocabulary, i.e. it includes `UNREAD`
    /// when `\Seen` is absent, `STARRED` for `\Flagged`, and so on.
    /// Applied through `RemoteBatch::label_sets`.
    LabelsReplaced {
        message_id: MessageId,
        thread_id: ThreadId,
        label_ids: Vec<LabelId>,
    },
}

impl HistoryChange {
    pub fn thread_id(&self) -> &ThreadId {
        match self {
            HistoryChange::MessageAdded { thread_id, .. }
            | HistoryChange::MessageDeleted { thread_id, .. }
            | HistoryChange::LabelsAdded { thread_id, .. }
            | HistoryChange::LabelsRemoved { thread_id, .. }
            | HistoryChange::LabelsReplaced { thread_id, .. } => thread_id,
        }
    }
    pub fn message_id(&self) -> &MessageId {
        match self {
            HistoryChange::MessageAdded { message_id, .. }
            | HistoryChange::MessageDeleted { message_id, .. }
            | HistoryChange::LabelsAdded { message_id, .. }
            | HistoryChange::LabelsRemoved { message_id, .. }
            | HistoryChange::LabelsReplaced { message_id, .. } => message_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    /// In server order (oldest first).
    pub changes: Vec<HistoryChange>,
    pub next_page_token: Option<String>,
    /// The mailbox's current history id; becomes the new cursor once the last
    /// page has been applied.
    pub history_id: HistoryId,
}

/// One page of [`MailBackend::changes_since`]: [`HistoryPage`] with an
/// opaque cursor instead of a history id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangePage {
    /// In server order (oldest first).
    pub changes: Vec<HistoryChange>,
    pub next_page_token: Option<String>,
    /// The position to continue from once the **last** page has been
    /// applied (`RemoteBatch::cursor`).
    pub cursor: SyncCursor,
}

/// Why [`MailBackend::wait_for_push`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushSignal {
    /// The server announced a change (IDLE `EXISTS` / `EXPUNGE` / `FETCH`):
    /// run an incremental sync now.
    Changed,
    /// Nothing happened within the timeout. The caller simply waits again
    /// (the backend re-issues IDLE itself, at least every 29 minutes).
    Quiet,
}

/// Result of `messages.send` / `drafts.send`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentMessage {
    pub id: MessageId,
    pub thread_id: ThreadId,
    pub label_ids: Vec<LabelId>,
}

/// Result of `drafts.create` / `drafts.update`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDraftRef {
    /// Gmail draft id.
    pub id: DraftId,
    /// The draft's backing message.
    pub message_id: MessageId,
    pub thread_id: ThreadId,
}

/// Input for creating/updating a label on the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelSpec {
    pub name: String,
    pub color: Option<LabelColor>,
    pub show_in_sidebar: bool,
}

// ---------------------------------------------------------------------------
// MailBackend
// ---------------------------------------------------------------------------

/// Server operations for **one** account. All methods block on network I/O
/// and must be called from background threads only.
///
/// Error contract (see [`crate::Error`]):
/// * transport failures (DNS, TCP, TLS I/O, timeouts, a dropped IMAP
///   connection) -> `Network`; 429/403-rate-limit and IMAP
///   `[UNAVAILABLE]`/`[LIMIT]`/"too many connections" -> `RateLimited`;
/// * 401 after one silent token refresh, or a rejected IMAP/SMTP login ->
///   `AuthRequired`;
/// * a sync position the server can no longer serve (404 on `history`; a
///   changed UIDVALIDITY) -> `HistoryExpired`; other missing things ->
///   `NotFound`;
/// * something this kind of backend cannot do -> `Unsupported`;
/// * any other refusal -> `Http` (IMAP `NO`/`BAD` and SMTP 5xx use status
///   400, SMTP 4xx uses 503 so the outbox retries it).
///
/// Implementations do **not** retry internally (apart from the single token
/// refresh on 401 and transparently reopening a pooled connection that the
/// server closed while idle); the sync engine owns backoff policy.
///
/// Methods with a default body were added when IMAP joined; the Gmail API
/// client overrides those that concern it (filters, vacation, capabilities
/// by scope) and inherits the cursor methods, which are defined in terms of
/// `profile`/`history`.
pub trait MailBackend: Send + Sync {
    /// The local account this backend talks for.
    fn account_id(&self) -> AccountId;

    /// What this backend can do for its account. Cheap; no network.
    fn capabilities(&self) -> Capabilities {
        Capabilities::gmail_api()
    }

    // ----- incremental sync by opaque cursor ---------------------------------

    /// The mailbox's current sync position. The initial sync records it
    /// **before** listing, so whatever changes during the download is
    /// replayed by the first incremental sync.
    fn current_cursor(&self) -> Result<SyncCursor> {
        Ok(SyncCursor::gmail_history(self.profile()?.history_id))
    }

    /// Changes after `cursor`, paged. `Error::HistoryExpired` when the
    /// server cannot serve that position any more (the engine then clears
    /// the mailbox and runs a full resync).
    ///
    /// IMAP: with QRESYNC, `SELECT … (QRESYNC (uidvalidity modseq))` yields
    /// `VANISHED (EARLIER)` -> `MessageDeleted` and changed flags ->
    /// `LabelsReplaced`; new UIDs (`UID FETCH uidnext:*`) -> `MessageAdded`.
    /// With CONDSTORE only, deletions are found by comparing `UID SEARCH ALL`
    /// with the known UIDs; with neither, flags are re-read for the newest
    /// part of the mailbox. A message of a thread the cache does not hold is
    /// reported as `MessageAdded`.
    fn changes_since(&self, cursor: &SyncCursor, page_token: Option<&str>) -> Result<ChangePage> {
        let start = cursor.as_gmail_history().ok_or(Error::HistoryExpired)?;
        let page = self.history(start, page_token)?;
        Ok(ChangePage {
            changes: page.changes,
            next_page_token: page.next_page_token,
            cursor: SyncCursor::gmail_history(page.history_id),
        })
    }

    /// Block until the server announces a change to the Inbox, `timeout`
    /// passes, or `cancel` is set (`Error::Cancelled`). Only for backends
    /// whose capabilities say `push`; the engine's push thread calls it in a
    /// loop on a connection the backend dedicates to it, and runs an
    /// incremental sync on [`PushSignal::Changed`]. A broken connection is
    /// `Error::Network` (the caller backs off and calls again).
    fn wait_for_push(
        &self,
        timeout: std::time::Duration,
        cancel: &CancelToken,
    ) -> Result<PushSignal> {
        let _ = (timeout, cancel);
        Err(Error::unsupported("push"))
    }

    /// Release network resources (pooled connections, the IDLE connection).
    /// Called when the account's worker stops; the backend may be used again
    /// afterwards and reconnects on demand.
    fn close(&self) {}

    /// **(Round 4)** The id the server now uses for the message that `stale`
    /// named before its mailbox was renumbered (IMAP UIDVALIDITY change; see
    /// `Error::StaleTarget`), found by its RFC 5322 `Message-ID` in the same
    /// mailbox. `None` when it is not there any more. Backends whose ids
    /// never go stale keep the default.
    fn find_renumbered(
        &self,
        stale: &MessageId,
        rfc822_message_id: &str,
    ) -> Result<Option<MessageId>> {
        let _ = (stale, rfc822_message_id);
        Ok(None)
    }

    // ----- server-side settings (Gmail API only) -----------------------------

    /// `users.settings.filters.list`. `Error::MissingScope` without
    /// `gmail.settings.basic`; `Error::Unsupported` on IMAP.
    fn list_filters(&self) -> Result<Vec<RemoteFilter>> {
        Err(Error::unsupported("server-side filters"))
    }

    /// `users.settings.filters.create`. A filter identical to an existing
    /// one is answered by Gmail with 400 "Filter already exists": the
    /// implementation looks the existing filter up and returns it, so a
    /// replayed create is idempotent.
    fn create_filter(&self, spec: &FilterSpec) -> Result<RemoteFilter> {
        let _ = spec;
        Err(Error::unsupported("server-side filters"))
    }

    /// `users.settings.filters.delete`. Deleting a filter that no longer
    /// exists is `Ok`.
    fn delete_filter(&self, id: &FilterId) -> Result<()> {
        let _ = id;
        Err(Error::unsupported("server-side filters"))
    }

    /// `users.settings.getVacation`.
    fn get_vacation(&self) -> Result<VacationSettings> {
        Err(Error::unsupported("the vacation responder"))
    }

    /// `users.settings.updateVacation`; returns what the server stored.
    fn set_vacation(&self, settings: &VacationSettings) -> Result<VacationSettings> {
        let _ = settings;
        Err(Error::unsupported("the vacation responder"))
    }

    /// `users.settings.sendAs.list`: the addresses the account may send as
    /// (the primary address included). Needs `gmail.modify` (or
    /// `gmail.readonly` / `gmail.settings.basic`); `Error::Unsupported` on
    /// IMAP.
    fn list_send_as(&self) -> Result<Vec<crate::identity::RemoteIdentity>> {
        Err(Error::unsupported("send-as addresses"))
    }

    // ----- mailbox -----------------------------------------------------------

    /// `users.getProfile`.
    fn profile(&self) -> Result<Profile>;

    /// `users.labels.list`.
    fn list_labels(&self) -> Result<Vec<RemoteLabel>>;

    /// `users.labels.create`.
    fn create_label(&self, spec: &LabelSpec) -> Result<RemoteLabel>;

    /// `users.labels.update`.
    fn update_label(&self, id: &LabelId, spec: &LabelSpec) -> Result<RemoteLabel>;

    /// `users.labels.delete`.
    fn delete_label(&self, id: &LabelId) -> Result<()>;

    /// `users.threads.list`: ids only, newest first. `page_token` is opaque
    /// to the caller. Used by the initial sync, the backfill (which keeps
    /// following `next_page_token` towards older mail) and remote search.
    ///
    /// `query` is Gmail search syntax. Gmail-over-IMAP passes it to
    /// `X-GM-RAW`. Other IMAP servers translate what they can (`from:`,
    /// `to:`, `subject:`, `before:`/`after:`, bare words as `TEXT`) and must
    /// support `rfc822msgid:<id>` (`HEADER Message-ID`), which the outbox
    /// uses to recognise an already-sent message.
    fn list_thread_ids(&self, request: &ListThreadsRequest) -> Result<ThreadIdPage>;

    /// `users.threads.get` for each id. Implementations may fetch
    /// concurrently; the result has one entry per id that still exists, in
    /// the order of `ids` (ids that 404 are skipped, not an error).
    fn get_threads(&self, ids: &[ThreadId], format: MessageFormat) -> Result<Vec<RemoteThread>>;

    /// `users.messages.get` for each id; same skipping rule as `get_threads`.
    fn get_messages(&self, ids: &[MessageId], format: MessageFormat) -> Result<Vec<RemoteMessage>>;

    /// `users.history.list` with `startHistoryId = start`. Returns
    /// `Error::HistoryExpired` when Gmail no longer has history that far back.
    fn history(&self, start: HistoryId, page_token: Option<&str>) -> Result<HistoryPage>;

    /// `users.threads.modify` for each thread.
    fn modify_threads(&self, ids: &[ThreadId], delta: &LabelDelta) -> Result<()>;

    /// `users.messages.batchModify` (chunked to Gmail's 1000-id limit).
    fn modify_messages(&self, ids: &[MessageId], delta: &LabelDelta) -> Result<()>;

    /// `users.threads.trash` for each thread.
    fn trash_threads(&self, ids: &[ThreadId]) -> Result<()>;

    /// `users.threads.untrash` for each thread.
    fn untrash_threads(&self, ids: &[ThreadId]) -> Result<()>;

    /// `users.messages.send` with a complete RFC 5322 message. `thread_id`
    /// keeps a reply in its thread.
    ///
    /// IMAP/SMTP: the message is submitted over SMTP (envelope from the
    /// account address; recipients from To/Cc/Bcc, with the `Bcc` header
    /// removed from the transmitted copy). Gmail files the sent copy itself,
    /// so the backend must **not** `APPEND` it there; on other servers it
    /// appends to the Sent folder. The backend then locates the stored copy
    /// by `Message-ID` to return its ids; if it is not visible yet it
    /// returns a `local:` message id and the next sync supplies the real
    /// one. The backend never re-submits on its own: the outbox decides,
    /// after checking `rfc822msgid:` (see ARCHITECTURE.md, "Outbox").
    fn send_message(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<SentMessage>;

    /// `users.drafts.create`. IMAP: `APPEND` to the Drafts folder with
    /// `\Draft`; the `DraftId` is the appended message's id (via
    /// `APPENDUID`, or a `Message-ID` lookup without UIDPLUS).
    fn create_draft(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<RemoteDraftRef>;

    /// `users.drafts.update`. IMAP has no in-place update: append the new
    /// version, then delete the old one (`\Deleted` + `UID EXPUNGE`), and
    /// return the **new** id (the engine rebinds the draft to it).
    fn update_draft(
        &self,
        id: &DraftId,
        rfc822: &[u8],
        thread_id: Option<&ThreadId>,
    ) -> Result<RemoteDraftRef>;

    /// `users.drafts.delete`. Deleting a draft that no longer exists is `Ok`.
    fn delete_draft(&self, id: &DraftId) -> Result<()>;

    /// `users.drafts.send`. Backends that cannot send a stored draft
    /// directly (IMAP) answer `Error::Unsupported`; the engine then builds
    /// the message itself, calls [`MailBackend::send_message`] and deletes
    /// the server draft.
    fn send_draft(&self, id: &DraftId) -> Result<SentMessage>;

    /// `users.messages.attachments.get`: the decoded bytes.
    fn get_attachment(
        &self,
        message_id: &MessageId,
        attachment_id: &AttachmentId,
    ) -> Result<Vec<u8>>;
}

// ---------------------------------------------------------------------------
// OAuth tokens
// ---------------------------------------------------------------------------

/// OAuth 2.0 tokens for one account.
///
/// `Debug` is implemented by hand and **never prints token values**; do not
/// derive it, and do not log the fields.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthTokens {
    pub access_token: String,
    /// Absent only in refresh responses (the stored one is then kept).
    pub refresh_token: Option<String>,
    /// When the access token stops being valid.
    pub expires_at: Timestamp,
    /// Space-separated granted scopes.
    pub scope: String,
}

impl OAuthTokens {
    /// Whether `scope` (a full scope URL) is among the granted scopes.
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scope.split_whitespace().any(|s| s == scope)
    }

    /// True when the access token is expired or will expire within `skew_secs`.
    pub fn needs_refresh(&self, now: Timestamp, skew_secs: i64) -> bool {
        self.expires_at.as_millis() - now.as_millis() <= skew_secs * 1000
    }
}

impl fmt::Debug for OAuthTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthTokens")
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expires_at", &self.expires_at)
            .field("scope", &self.scope)
            .finish()
    }
}

/// Where tokens are kept. Keyed by account e-mail (lower-case).
///
/// Implementations in `rumomail-gmail`: `KeychainTokenStore` (macOS Keychain,
/// service `"com.rumomail.app"`, reading Romail 0.2.x items under `"sh.roder.romail"` once), `FileTokenStore` (JSON file with mode 0600;
/// tests and demo mode), `MemoryTokenStore` (tests).
pub trait TokenStore: Send + Sync {
    fn load(&self, email: &str) -> Result<Option<OAuthTokens>>;
    fn save(&self, email: &str, tokens: &OAuthTokens) -> Result<()>;
    /// Removing tokens that do not exist is `Ok`.
    fn delete(&self, email: &str) -> Result<()>;
    /// The store holds the user's real sign-ins (the Keychain), as opposed
    /// to a test or demo store. Tokens from such a store are only ever sent
    /// to Google's own HTTPS endpoints, whatever `config.toml` or the
    /// environment says (`rumomail-gmail`).
    fn holds_user_secrets(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_debug_is_redacted() {
        let t = OAuthTokens {
            access_token: "ya29.SECRET".into(),
            refresh_token: Some("1//REFRESH".into()),
            expires_at: Timestamp(1000),
            scope: "gmail.modify".into(),
        };
        let dbg = format!("{t:?}");
        assert!(!dbg.contains("SECRET"));
        assert!(!dbg.contains("REFRESH"));
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("gmail.modify"));
    }

    #[test]
    fn scopes_are_matched_whole() {
        let t = OAuthTokens {
            access_token: String::new(),
            refresh_token: None,
            expires_at: Timestamp(0),
            scope: "https://www.googleapis.com/auth/gmail.modify \
                    https://www.googleapis.com/auth/gmail.settings.basic"
                .into(),
        };
        assert!(t.has_scope(crate::config::GMAIL_SETTINGS_SCOPE));
        assert!(t.has_scope(crate::config::DEFAULT_GMAIL_SCOPE));
        assert!(!t.has_scope("https://www.googleapis.com/auth/gmail"));
    }

    /// A backend that only implements the original (Gmail-shaped) methods
    /// still syncs through the cursor methods.
    #[test]
    fn cursor_defaults_wrap_history() {
        struct Legacy;
        impl MailBackend for Legacy {
            fn account_id(&self) -> AccountId {
                AccountId(1)
            }
            fn profile(&self) -> Result<Profile> {
                Ok(Profile {
                    email: "a@b.c".into(),
                    history_id: HistoryId(10),
                    messages_total: 0,
                    threads_total: 0,
                })
            }
            fn history(&self, start: HistoryId, _: Option<&str>) -> Result<HistoryPage> {
                assert_eq!(start, HistoryId(10));
                Ok(HistoryPage {
                    changes: vec![HistoryChange::MessageAdded {
                        message_id: MessageId::new("m"),
                        thread_id: ThreadId::new("t"),
                    }],
                    next_page_token: None,
                    history_id: HistoryId(12),
                })
            }
            fn list_labels(&self) -> Result<Vec<RemoteLabel>> {
                unreachable!()
            }
            fn create_label(&self, _: &LabelSpec) -> Result<RemoteLabel> {
                unreachable!()
            }
            fn update_label(&self, _: &LabelId, _: &LabelSpec) -> Result<RemoteLabel> {
                unreachable!()
            }
            fn delete_label(&self, _: &LabelId) -> Result<()> {
                unreachable!()
            }
            fn list_thread_ids(&self, _: &ListThreadsRequest) -> Result<ThreadIdPage> {
                unreachable!()
            }
            fn get_threads(&self, _: &[ThreadId], _: MessageFormat) -> Result<Vec<RemoteThread>> {
                unreachable!()
            }
            fn get_messages(
                &self,
                _: &[MessageId],
                _: MessageFormat,
            ) -> Result<Vec<RemoteMessage>> {
                unreachable!()
            }
            fn modify_threads(&self, _: &[ThreadId], _: &LabelDelta) -> Result<()> {
                unreachable!()
            }
            fn modify_messages(&self, _: &[MessageId], _: &LabelDelta) -> Result<()> {
                unreachable!()
            }
            fn trash_threads(&self, _: &[ThreadId]) -> Result<()> {
                unreachable!()
            }
            fn untrash_threads(&self, _: &[ThreadId]) -> Result<()> {
                unreachable!()
            }
            fn send_message(&self, _: &[u8], _: Option<&ThreadId>) -> Result<SentMessage> {
                unreachable!()
            }
            fn create_draft(&self, _: &[u8], _: Option<&ThreadId>) -> Result<RemoteDraftRef> {
                unreachable!()
            }
            fn update_draft(
                &self,
                _: &DraftId,
                _: &[u8],
                _: Option<&ThreadId>,
            ) -> Result<RemoteDraftRef> {
                unreachable!()
            }
            fn delete_draft(&self, _: &DraftId) -> Result<()> {
                unreachable!()
            }
            fn send_draft(&self, _: &DraftId) -> Result<SentMessage> {
                unreachable!()
            }
            fn get_attachment(&self, _: &MessageId, _: &AttachmentId) -> Result<Vec<u8>> {
                unreachable!()
            }
        }
        let b = Legacy;
        let cursor = b.current_cursor().unwrap();
        assert_eq!(cursor, SyncCursor::gmail_history(HistoryId(10)));
        let page = b.changes_since(&cursor, None).unwrap();
        assert_eq!(page.changes.len(), 1);
        assert_eq!(page.cursor.as_gmail_history(), Some(HistoryId(12)));
        // A foreign cursor cannot be served: full resync.
        assert!(matches!(
            b.changes_since(&SyncCursor("{}".into()), None),
            Err(Error::HistoryExpired)
        ));
        assert_eq!(b.capabilities(), Capabilities::gmail_api());
        assert!(matches!(b.list_filters(), Err(Error::Unsupported(_))));
        assert!(matches!(
            b.wait_for_push(std::time::Duration::ZERO, &CancelToken::new()),
            Err(Error::Unsupported(_))
        ));
        b.close();
    }

    #[test]
    fn token_refresh_window() {
        let t = OAuthTokens {
            access_token: String::new(),
            refresh_token: None,
            expires_at: Timestamp::from_secs(1000),
            scope: String::new(),
        };
        assert!(!t.needs_refresh(Timestamp::from_secs(900), 60));
        assert!(t.needs_refresh(Timestamp::from_secs(940), 60));
        assert!(t.needs_refresh(Timestamp::from_secs(2000), 60));
    }

    #[test]
    fn history_change_accessors() {
        let c = HistoryChange::LabelsAdded {
            message_id: MessageId::new("m"),
            thread_id: ThreadId::new("t"),
            label_ids: vec![LabelId::new("STARRED")],
        };
        assert_eq!(c.thread_id().as_str(), "t");
        assert_eq!(c.message_id().as_str(), "m");
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.starts_with(r#"{"type":"labels_added""#));
    }
}
