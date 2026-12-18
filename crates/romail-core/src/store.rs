//! The local cache contract, implemented by `romail-store` (`SqliteStore`).
//!
//! The store is the single source of truth for the UI: every pixel of mail
//! the app shows was read from here. The network only ever *writes* to it
//! (via the sync engine), which is what makes startup and navigation instant
//! and offline use work.
//!
//! ## Contract summary
//!
//! * All methods are synchronous, internally synchronised and safe to call
//!   from any thread concurrently (`Send + Sync`). Reads must not be blocked
//!   by a long write (WAL + a separate read connection pool).
//! * Every write method is atomic (one transaction).
//! * **Derived data is the store's job.** Callers write messages; the store
//!   maintains the per-thread aggregate ([`ThreadSummary`]), per-label thread
//!   membership, label counts, the full-text index and the contact table.
//! * Deleting an account cascades to everything it owns.
//!
//! ## Thread/label membership rule
//!
//! A thread is listed under label `L` iff at least one of its messages
//! *contributes* `L`. A message carrying `TRASH` contributes only `TRASH`; a
//! message carrying `SPAM` contributes only `SPAM`; any other message
//! contributes all its labels. So a thread whose messages are all trashed
//! appears only in Trash, and a thread with one trashed message still appears
//! in its other labels (minus that message). `ThreadSummary` fields (unread,
//! starred, snippet, last_date, participants, counts, `label_ids`) are
//! computed over the contributing messages of the *view-independent* set:
//! all non-trash, non-spam messages if any exist, otherwise all messages.
//! `ROMAIL_ALL` (All Mail) = threads with at least one non-trash, non-spam
//! message.

use crate::backend::{RemoteLabel, RemoteMessage, RemoteThread};
use crate::error::Result;
use crate::ids::{
    AccountId, DraftId, HistoryId, LabelId, MessageId, MutationId, ThreadId, ThreadKey,
};
use crate::model::{
    Account, Address, Draft, Label, Message, MessageBody, NewAccount, SyncState, ThreadDetail,
    ThreadSummary,
};
use crate::mutation::{LabelDelta, Mutation, PendingMutation};
use crate::query::{AccountScope, PageRequest, ThreadPage, ThreadQuery};
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// A batch of server state to merge into the cache in one transaction.
/// Produced by the sync engine from `threads.get` / `history.list` results.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteBatch {
    /// Complete threads. For each one the cached message set is **replaced**:
    /// cached messages of that thread that are absent from `messages` are
    /// deleted (except local, not-yet-sent messages with `local:` ids).
    pub threads: Vec<RemoteThread>,
    /// Individual messages to insert or update (their thread may be partial).
    pub messages: Vec<RemoteMessage>,
    /// Label changes for messages already in the cache; unknown ids are
    /// ignored (the engine fetches those messages separately).
    pub label_changes: Vec<(MessageId, LabelDelta)>,
    /// Messages deleted on the server. Unknown ids are ignored.
    pub deleted_messages: Vec<MessageId>,
    /// Threads deleted on the server (all their messages go too).
    pub deleted_threads: Vec<ThreadId>,
    /// If set, `SyncState::history_id` is advanced to this value in the same
    /// transaction (never moved backwards).
    pub history_id: Option<HistoryId>,
}

impl RemoteBatch {
    pub fn is_empty(&self) -> bool {
        self.threads.is_empty()
            && self.messages.is_empty()
            && self.label_changes.is_empty()
            && self.deleted_messages.is_empty()
            && self.deleted_threads.is_empty()
            && self.history_id.is_none()
    }
}

/// What a write changed; the service turns it into `ServiceEvent`s so views
/// refresh only what they show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeSet {
    pub account_id: AccountId,
    /// Threads inserted or whose summary/messages changed.
    pub threads_changed: Vec<ThreadId>,
    /// Threads that no longer exist in the cache.
    pub threads_removed: Vec<ThreadId>,
    /// Labels whose membership or counts changed.
    pub labels_changed: Vec<LabelId>,
    /// Messages that were not in the cache before (for "new mail" signals).
    pub messages_added: Vec<MessageId>,
}

impl ChangeSet {
    pub fn empty(account_id: AccountId) -> Self {
        Self {
            account_id,
            threads_changed: Vec::new(),
            threads_removed: Vec::new(),
            labels_changed: Vec::new(),
            messages_added: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.threads_changed.is_empty()
            && self.threads_removed.is_empty()
            && self.labels_changed.is_empty()
            && self.messages_added.is_empty()
    }

    /// Merge `other` (same account) into `self`, deduplicating ids.
    pub fn merge(&mut self, other: ChangeSet) {
        fn extend<T: PartialEq>(into: &mut Vec<T>, from: Vec<T>) {
            for item in from {
                if !into.contains(&item) {
                    into.push(item);
                }
            }
        }
        extend(&mut self.threads_changed, other.threads_changed);
        extend(&mut self.threads_removed, other.threads_removed);
        extend(&mut self.labels_changed, other.labels_changed);
        extend(&mut self.messages_added, other.messages_added);
        self.threads_changed
            .retain(|t| !self.threads_removed.contains(t));
    }
}

/// What a local (optimistic) mutation targets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalMutationResult {
    /// The outbox entry that was appended.
    pub mutation_id: MutationId,
    pub changes: ChangeSet,
}

/// Size/health numbers for the settings screen and for benchmarks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreStats {
    pub accounts: u64,
    pub threads: u64,
    pub messages: u64,
    /// Messages whose body is cached.
    pub bodies: u64,
    pub pending_mutations: u64,
    /// Size of the database file(s) on disk, in bytes (0 for in-memory).
    pub db_bytes: u64,
    /// `PRAGMA user_version`.
    pub schema_version: u32,
}

/// The local cache. See the module docs for the overall contract.
pub trait MailStore: Send + Sync + 'static {
    // ----- accounts --------------------------------------------------------

    /// All accounts ordered by `position`.
    fn list_accounts(&self) -> Result<Vec<Account>>;

    fn get_account(&self, id: AccountId) -> Result<Option<Account>>;

    /// Lookup by e-mail, case-insensitive.
    fn find_account_by_email(&self, email: &str) -> Result<Option<Account>>;

    /// Create an account. The e-mail is lower-cased; `position` is appended
    /// at the end; `color_index` is the lowest index not in use;
    /// `authenticated` starts true. Fails with `Error::Invalid` if an account
    /// with that e-mail already exists.
    fn insert_account(&self, new: &NewAccount) -> Result<Account>;

    /// Update the mutable fields (`display_name`, `position`, `color_index`,
    /// `signature`, `authenticated`). `Error::NotFound` if it does not exist.
    fn update_account(&self, account: &Account) -> Result<()>;

    /// Delete the account and everything it owns (labels, threads, messages,
    /// bodies, drafts, outbox, sync state); remaining accounts' positions are
    /// re-densified. Deleting a missing account is `Ok`.
    fn delete_account(&self, id: AccountId) -> Result<()>;

    // ----- sync state ------------------------------------------------------

    /// The account's sync cursor; `SyncState::default()` if never synced.
    fn sync_state(&self, account: AccountId) -> Result<SyncState>;

    fn set_sync_state(&self, account: AccountId, state: &SyncState) -> Result<()>;

    // ----- labels ----------------------------------------------------------

    /// Labels of one account with locally computed counts, system labels
    /// first (in Gmail's conventional order: Inbox, Starred, Sent, Drafts,
    /// Important, Spam, Trash, categories), then user labels by name
    /// (case-insensitive).
    fn list_labels(&self, account: AccountId) -> Result<Vec<Label>>;

    fn get_label(&self, account: AccountId, id: &LabelId) -> Result<Option<Label>>;

    /// Make the account's label set equal to `labels` (insert, update, delete
    /// missing). Messages keep label ids that no longer exist until the next
    /// sync removes them. Returns whether anything changed.
    fn replace_labels(&self, account: AccountId, labels: &[RemoteLabel]) -> Result<bool>;

    /// Insert or update one label (after `labels.create`/`update`).
    fn upsert_label(&self, account: AccountId, label: &RemoteLabel) -> Result<()>;

    /// Delete one label and strip it from every cached message.
    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<ChangeSet>;

    // ----- threads: reads --------------------------------------------------

    /// One window of the thread list. See [`crate::query`] for ordering and
    /// paging and the module docs for the membership rule.
    ///
    /// For `MailboxView::Search` the string is parsed with
    /// [`crate::search::SearchQuery::parse`]; free text is matched with FTS5
    /// against subject, body text, senders and recipients; results are whole
    /// threads (a thread matches if any of its messages does), still ordered
    /// newest first. An empty search returns an empty page.
    ///
    /// Performance budget: <= 2 ms for a 100-row label page and <= 30 ms for
    /// a search page on a 100k-message cache.
    fn list_threads(&self, query: &ThreadQuery, page: &PageRequest) -> Result<ThreadPage>;

    /// Number of threads `list_threads` would return in total for `query`.
    /// Must be cheap for label views (maintained counter or index-only scan).
    fn count_threads(&self, query: &ThreadQuery) -> Result<u64>;

    /// Summaries for specific threads (missing ones are skipped), in input
    /// order. Used to refresh visible rows after a `ThreadsChanged` event.
    fn get_thread_summaries(&self, keys: &[ThreadKey]) -> Result<Vec<ThreadSummary>>;

    /// A thread with all its messages (oldest first) and whichever bodies are
    /// cached. `None` if the thread is not in the cache.
    fn get_thread(&self, key: &ThreadKey) -> Result<Option<ThreadDetail>>;

    fn get_message(&self, account: AccountId, id: &MessageId) -> Result<Option<Message>>;

    fn get_body(&self, account: AccountId, id: &MessageId) -> Result<Option<MessageBody>>;

    /// Ids of messages in `thread` whose body is not cached yet.
    fn messages_missing_body(&self, key: &ThreadKey) -> Result<Vec<MessageId>>;

    // ----- threads: writes from sync ----------------------------------------

    /// Merge server state into the cache atomically and return what changed.
    ///
    /// Rules:
    /// * Upserting a message with `body: None` keeps an existing cached body;
    ///   with `attachments_known == false` it keeps existing attachment rows.
    /// * After merging, the label deltas of every **pending** outbox entry
    ///   (`Mutation::label_delta`) that targets a touched thread/message are
    ///   re-applied on top, in outbox order, so optimistic state survives
    ///   stale server data.
    /// * Thread aggregates, label membership, counts, FTS rows and contacts
    ///   are updated for every touched thread. Threads left with no messages
    ///   are removed.
    fn apply_remote_batch(&self, account: AccountId, batch: &RemoteBatch) -> Result<ChangeSet>;

    /// Store a fetched body (and index its text for search). `Ok` even if
    /// the message has meanwhile disappeared.
    fn put_body(&self, account: AccountId, id: &MessageId, body: &MessageBody) -> Result<()>;

    /// Drop every cached thread/message/body of the account (labels, drafts,
    /// outbox and the account row stay) and reset its `SyncState`. Used when
    /// the history id expired and a full resync starts.
    fn clear_mailbox(&self, account: AccountId) -> Result<()>;

    // ----- optimistic local mutations + outbox ------------------------------

    /// Apply `mutation`'s local effect (its `label_delta` to the targeted
    /// threads' messages or the targeted messages; nothing for draft
    /// mutations) **and** append it to the outbox, in one transaction.
    /// `next_attempt_at` is when the outbox may first replay it (now, or the
    /// end of the undo-send window for `SendDraft`).
    fn apply_local_mutation(
        &self,
        account: AccountId,
        mutation: &Mutation,
        next_attempt_at: Timestamp,
    ) -> Result<LocalMutationResult>;

    /// Pending (not failed) outbox entries of the account whose
    /// `next_attempt_at <= now`, oldest first, at most `limit`.
    fn due_mutations(
        &self,
        account: AccountId,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<PendingMutation>>;

    /// Every outbox entry (pending and failed) of the scope, oldest first.
    fn list_mutations(&self, scope: AccountScope) -> Result<Vec<PendingMutation>>;

    /// The server accepted the mutation: delete the entry.
    fn complete_mutation(&self, id: MutationId) -> Result<()>;

    /// A transient failure: bump `attempts`, record the error, and do not
    /// retry before `next_attempt_at`.
    fn retry_mutation(&self, id: MutationId, error: &str, next_attempt_at: Timestamp)
    -> Result<()>;

    /// A permanent failure: mark the entry `Failed` (it stops being replayed
    /// and stops being overlaid on incoming sync data).
    fn fail_mutation(&self, id: MutationId, error: &str) -> Result<()>;

    /// Remove an entry without sending it (undo-send, dismissing a failure).
    /// Returns whether it existed.
    fn cancel_mutation(&self, id: MutationId) -> Result<bool>;

    // ----- drafts ----------------------------------------------------------

    /// Insert or update a local draft (keyed by `account_id` + `id`).
    fn save_draft(&self, draft: &Draft) -> Result<()>;

    fn get_draft(&self, account: AccountId, id: &DraftId) -> Result<Option<Draft>>;

    /// Drafts of the scope, most recently updated first.
    fn list_drafts(&self, scope: AccountScope) -> Result<Vec<Draft>>;

    /// Delete a local draft. Returns whether it existed.
    fn delete_draft(&self, account: AccountId, id: &DraftId) -> Result<bool>;

    /// Gmail assigned an id to a locally created draft: rename `local_id` to
    /// `remote_id` in the drafts table **and inside pending outbox entries**
    /// that reference it, atomically.
    fn rebind_draft(
        &self,
        account: AccountId,
        local_id: &DraftId,
        remote_id: &DraftId,
    ) -> Result<()>;

    // ----- contacts --------------------------------------------------------

    /// Address autocomplete for the composer: correspondents whose name or
    /// address contains a word starting with `prefix` (case-insensitive),
    /// best first (people the user has written to rank above people who only
    /// wrote to the user; then by frequency and recency). An empty prefix
    /// returns the top contacts.
    fn suggest_contacts(
        &self,
        scope: AccountScope,
        prefix: &str,
        limit: u32,
    ) -> Result<Vec<Address>>;

    // ----- settings --------------------------------------------------------

    /// Small persistent UI state (last view, pane widths, theme). Keys are
    /// namespaced by the caller, e.g. `"ui.sidebar_width"`.
    fn get_setting(&self, key: &str) -> Result<Option<String>>;

    fn set_setting(&self, key: &str, value: &str) -> Result<()>;

    fn delete_setting(&self, key: &str) -> Result<()>;

    // ----- maintenance -----------------------------------------------------

    fn stats(&self) -> Result<StoreStats>;

    /// Run cheap housekeeping (`PRAGMA optimize`, FTS merge, WAL checkpoint).
    /// Called by the service when idle; must not block readers.
    fn optimize(&self) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changeset_merge_dedups_and_prefers_removal() {
        let acct = AccountId(1);
        let mut a = ChangeSet::empty(acct);
        assert!(a.is_empty());
        a.threads_changed = vec![ThreadId::new("t1"), ThreadId::new("t2")];
        a.labels_changed = vec![LabelId::new("INBOX")];
        let mut b = ChangeSet::empty(acct);
        b.threads_changed = vec![ThreadId::new("t2"), ThreadId::new("t3")];
        b.threads_removed = vec![ThreadId::new("t1")];
        b.labels_changed = vec![LabelId::new("INBOX"), LabelId::new("UNREAD")];
        b.messages_added = vec![MessageId::new("m9")];
        a.merge(b);
        assert_eq!(
            a.threads_changed,
            vec![ThreadId::new("t2"), ThreadId::new("t3")]
        );
        assert_eq!(a.threads_removed, vec![ThreadId::new("t1")]);
        assert_eq!(
            a.labels_changed,
            vec![LabelId::new("INBOX"), LabelId::new("UNREAD")]
        );
        assert_eq!(a.messages_added, vec![MessageId::new("m9")]);
        assert!(!a.is_empty());
    }

    #[test]
    fn remote_batch_emptiness() {
        let mut b = RemoteBatch::default();
        assert!(b.is_empty());
        b.history_id = Some(HistoryId(7));
        assert!(!b.is_empty());
    }

    /// The trait must stay object-safe: the app holds `Arc<dyn MailStore>`.
    #[test]
    fn mail_store_is_object_safe() {
        fn _takes(_: &dyn MailStore) {}
    }
}
