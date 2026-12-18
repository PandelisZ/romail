//! The remote side: what a mail server (Gmail) can do for one account, the
//! shapes its answers take, and OAuth token storage.
//!
//! `romail-gmail` implements [`MailBackend`] with its REST client; the sync
//! engine is written against the trait so it can be driven by the real
//! client (pointed at Google or at the mock server) without changes.

use crate::error::Result;
use crate::ids::{AccountId, AttachmentId, DraftId, HistoryId, LabelId, MessageId, ThreadId};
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
    /// The mailbox's current history id.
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
}

impl HistoryChange {
    pub fn thread_id(&self) -> &ThreadId {
        match self {
            HistoryChange::MessageAdded { thread_id, .. }
            | HistoryChange::MessageDeleted { thread_id, .. }
            | HistoryChange::LabelsAdded { thread_id, .. }
            | HistoryChange::LabelsRemoved { thread_id, .. } => thread_id,
        }
    }
    pub fn message_id(&self) -> &MessageId {
        match self {
            HistoryChange::MessageAdded { message_id, .. }
            | HistoryChange::MessageDeleted { message_id, .. }
            | HistoryChange::LabelsAdded { message_id, .. }
            | HistoryChange::LabelsRemoved { message_id, .. } => message_id,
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
/// * transport failures -> `Network`; 429/403-rate-limit -> `RateLimited`;
/// * 401 after one silent token refresh -> `AuthRequired`;
/// * 404 on `history` -> `HistoryExpired`; other 404s -> `NotFound`;
/// * anything else non-2xx -> `Http`.
///
/// Implementations do **not** retry internally (apart from the single token
/// refresh on 401); the sync engine owns backoff policy.
pub trait MailBackend: Send + Sync {
    /// The local account this backend talks for.
    fn account_id(&self) -> AccountId;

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

    /// `users.threads.list`: ids only, newest first.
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
    fn send_message(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<SentMessage>;

    /// `users.drafts.create`.
    fn create_draft(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<RemoteDraftRef>;

    /// `users.drafts.update`.
    fn update_draft(
        &self,
        id: &DraftId,
        rfc822: &[u8],
        thread_id: Option<&ThreadId>,
    ) -> Result<RemoteDraftRef>;

    /// `users.drafts.delete`. Deleting a draft that no longer exists is `Ok`.
    fn delete_draft(&self, id: &DraftId) -> Result<()>;

    /// `users.drafts.send`.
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
/// Implementations in `romail-gmail`: `KeychainTokenStore` (macOS Keychain,
/// service `"sh.roder.romail"`), `FileTokenStore` (JSON file with mode 0600;
/// tests and demo mode), `MemoryTokenStore` (tests).
pub trait TokenStore: Send + Sync {
    fn load(&self, email: &str) -> Result<Option<OAuthTokens>>;
    fn save(&self, email: &str, tokens: &OAuthTokens) -> Result<()>;
    /// Removing tokens that do not exist is `Ok`.
    fn delete(&self, email: &str) -> Result<()>;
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
