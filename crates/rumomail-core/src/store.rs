//! The local cache contract, implemented by `rumomail-store` (`SqliteStore`).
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

use crate::account::SyncCursor;
use crate::backend::{RemoteLabel, RemoteMessage, RemoteThread};
use crate::cancel::CancelToken;
use crate::channels::{Channel, ChannelExample, ChannelSpec, FiledBy, Filing};
use crate::contacts::{
    Contact, ContactAttachment, ContactMeta, ContactQuery, ContactStats, CrmEntry, PersonContext,
};
use crate::error::Error;
use crate::error::Result;
use crate::filters::{BlockedSender, Filter, RemoteFilter, VacationSettings};
use crate::identity::{Identity, Me, RemoteIdentity};
use crate::ids::{
    AccountId, ChannelId, DraftId, FilterId, HistoryId, LabelId, MessageId, MutationId,
    SharedLabelId, ThreadId, ThreadKey,
};
use crate::labels::ReservedLabel;
use crate::mcp::McpAuditEntry;
use crate::model::{
    Account, Address, Draft, Label, LabelPrefs, Message, MessageBody, NewAccount, SyncState,
    ThreadDetail, ThreadSummary,
};
use crate::mutation::{LabelDelta, Mutation, PendingMutation};
use crate::query::{AccountScope, PageRequest, ThreadPage, ThreadQuery};
use crate::shared::{SharedLabel, SharedLabelSpec};
use crate::snooze::SnoozedThread;
use crate::syncpolicy::{BackfillPolicy, BackfillState};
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
    /// Complete label sets for messages already in the cache
    /// (`HistoryChange::LabelsReplaced`, i.e. IMAP flag/label state): the
    /// message's labels become exactly this set, then pending outbox deltas
    /// are re-overlaid as for everything else. Unknown ids are ignored.
    #[serde(default)]
    pub label_sets: Vec<(MessageId, Vec<LabelId>)>,
    /// If set, `SyncState::cursor` becomes this value in the same
    /// transaction (the opaque counterpart of `history_id`; an engine
    /// driving a Gmail API account sets both).
    #[serde(default)]
    pub cursor: Option<SyncCursor>,
    /// If set, `SyncState::backfill` becomes this value in the same
    /// transaction, so a backfill page and its resume point are never out of
    /// step.
    #[serde(default)]
    pub backfill: Option<BackfillState>,
}

impl RemoteBatch {
    pub fn is_empty(&self) -> bool {
        self.threads.is_empty()
            && self.messages.is_empty()
            && self.label_changes.is_empty()
            && self.deleted_messages.is_empty()
            && self.deleted_threads.is_empty()
            && self.history_id.is_none()
            && self.label_sets.is_empty()
            && self.cursor.is_none()
            && self.backfill.is_none()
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
///
/// Methods with a default body that returns `Error::unimplemented` were added
/// after the first implementations existed (requirements A-I); **every real
/// store must override all of them**. They are listed in `ARCHITECTURE.md`,
/// section 3.
pub trait MailStore: Send + Sync + 'static {
    // ----- accounts --------------------------------------------------------

    /// All accounts ordered by `position`.
    fn list_accounts(&self) -> Result<Vec<Account>>;

    fn get_account(&self, id: AccountId) -> Result<Option<Account>>;

    /// Lookup by e-mail, case-insensitive.
    fn find_account_by_email(&self, email: &str) -> Result<Option<Account>>;

    /// Create an account with `new.connection` (kind and, for IMAP, server
    /// settings; no secrets). The e-mail is lower-cased; `position` is appended
    /// at the end; `color_index` is the lowest index not in use; `alias` and
    /// `color` start `None`; `notify` starts at its default;
    /// `authenticated` starts true. Fails with `Error::Invalid` if an account
    /// with that e-mail already exists.
    fn insert_account(&self, new: &NewAccount) -> Result<Account>;

    /// Update the mutable fields (`display_name`, `position`, `color_index`,
    /// `alias`, `color`, `notify`, `signature`, `authenticated`,
    /// `connection`). `alias` is
    /// stored as given (callers clean it with `Account::normalize_alias`);
    /// `color` must be `None` or a valid `#rrggbb` (`Error::Invalid`
    /// otherwise). `Error::NotFound` if the account does not exist.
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
    ///
    /// Local state survives: [`LabelPrefs`] of labels that still exist are
    /// kept; labels with a `local:` id (creation still queued) are not
    /// deleted; and the local effects of **pending** `Mutation::UpdateLabel`
    /// / `DeleteLabel` entries are re-applied on top, in outbox order (same
    /// idea as the label-delta overlay in `apply_remote_batch`). Shared-label
    /// links to labels that disappeared are removed.
    fn replace_labels(&self, account: AccountId, labels: &[RemoteLabel]) -> Result<bool>;

    /// Insert or update one label (after `labels.create`/`update`). Keeps
    /// the label's [`LabelPrefs`].
    fn upsert_label(&self, account: AccountId, label: &RemoteLabel) -> Result<()>;

    /// Delete one label, strip it from every cached message, and remove
    /// shared-label links to it.
    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<ChangeSet>;

    /// Set a label's local preferences (colour override, notification
    /// rule). Works for system and user labels. `Error::NotFound` if the
    /// label does not exist.
    fn set_label_prefs(&self, account: AccountId, id: &LabelId, prefs: &LabelPrefs) -> Result<()> {
        let _ = (account, id, prefs);
        Err(Error::unimplemented("MailStore::set_label_prefs"))
    }

    /// Gmail assigned `remote_id` to the locally created label `local_id`:
    /// rename it everywhere, atomically: the label row (keeping prefs),
    /// message label sets and thread aggregates/membership, shared-label
    /// links, and **pending outbox entries** (`Mutation::rebind_label`).
    /// If a label `remote_id` already exists (the sync saw it first) the two
    /// rows are merged, the local row's prefs winning. A missing `local_id`
    /// is `Ok` (already rebound).
    fn rebind_label(
        &self,
        account: AccountId,
        local_id: &LabelId,
        remote_id: &LabelId,
    ) -> Result<ChangeSet> {
        let _ = (account, local_id, remote_id);
        Err(Error::unimplemented("MailStore::rebind_label"))
    }

    // ----- shared labels (see `crate::shared`) -------------------------------

    /// Every shared label with its links and summed counts, by `position`.
    fn list_shared_labels(&self) -> Result<Vec<SharedLabel>> {
        Err(Error::unimplemented("MailStore::list_shared_labels"))
    }

    fn get_shared_label(&self, id: SharedLabelId) -> Result<Option<SharedLabel>> {
        Ok(self.list_shared_labels()?.into_iter().find(|s| s.id == id))
    }

    /// Create a shared label without links, appended at the end. The name is
    /// trimmed; `Error::Invalid` if it is empty or another shared label has
    /// the same name (case-insensitive).
    fn create_shared_label(&self, spec: &SharedLabelSpec) -> Result<SharedLabel> {
        let _ = spec;
        Err(Error::unimplemented("MailStore::create_shared_label"))
    }

    /// Update `name`, `color`, `position` and `show_in_sidebar` (links and
    /// counts in the argument are ignored). Same name rules as create.
    /// `Error::NotFound` if it does not exist.
    fn update_shared_label(&self, label: &SharedLabel) -> Result<()> {
        let _ = label;
        Err(Error::unimplemented("MailStore::update_shared_label"))
    }

    /// Delete the shared label and its links (the Gmail labels stay).
    /// Returns whether it existed.
    fn delete_shared_label(&self, id: SharedLabelId) -> Result<bool> {
        let _ = id;
        Err(Error::unimplemented("MailStore::delete_shared_label"))
    }

    /// Link `label` of `account` to the shared label, replacing that
    /// account's previous link if any. `Error::Invalid` if the label is a
    /// system label or is already linked to a *different* shared label;
    /// `Error::NotFound` if the shared label or the label does not exist.
    fn link_shared_label(
        &self,
        id: SharedLabelId,
        account: AccountId,
        label: &LabelId,
    ) -> Result<()> {
        let _ = (id, account, label);
        Err(Error::unimplemented("MailStore::link_shared_label"))
    }

    /// Remove the account's link. Returns whether there was one.
    fn unlink_shared_label(&self, id: SharedLabelId, account: AccountId) -> Result<bool> {
        let _ = (id, account);
        Err(Error::unimplemented("MailStore::unlink_shared_label"))
    }

    // ----- channels (see `crate::channels`) ----------------------------------

    /// Every channel in sidebar order, with its Inbox counts in `scope`.
    /// The default has none (stores without channels).
    fn list_channels(&self, scope: AccountScope) -> Result<Vec<Channel>> {
        let _ = scope;
        Ok(Vec::new())
    }

    /// Create the starter channels if there is no channel yet. Returns
    /// whether it did.
    fn ensure_starter_channels(&self) -> Result<bool> {
        Err(Error::unimplemented("MailStore::ensure_starter_channels"))
    }

    /// Create a channel at the end. The name is normalised
    /// (`channels::normalize_name`); `Error::Invalid` if empty or taken.
    fn create_channel(&self, spec: &ChannelSpec) -> Result<Channel> {
        let _ = spec;
        Err(Error::unimplemented("MailStore::create_channel"))
    }

    /// Change name and description. `Error::Invalid` for a bad or taken
    /// name, or for renaming the fallback channel.
    fn update_channel(&self, id: ChannelId, spec: &ChannelSpec) -> Result<Channel> {
        let _ = (id, spec);
        Err(Error::unimplemented("MailStore::update_channel"))
    }

    /// Delete a channel. Its mail stays in the Inbox, unfiled (it is sorted
    /// again). `Error::Invalid` for the fallback channel. Returns the
    /// threads it held.
    fn delete_channel(&self, id: ChannelId) -> Result<Vec<ChangeSet>> {
        let _ = id;
        Err(Error::unimplemented("MailStore::delete_channel"))
    }

    /// File threads. `FiledBy::User` moves them and records them as examples
    /// of the channel; `FiledBy::Sorter` never touches a thread that is
    /// already filed. Threads that are gone are skipped, and so is a channel
    /// that is gone when the sorter files (the user may delete one while it
    /// works); the user gets `Error::NotFound`.
    fn file_threads(
        &self,
        threads: &[(ThreadKey, ChannelId)],
        by: FiledBy,
    ) -> Result<Vec<ChangeSet>> {
        let _ = (threads, by);
        Err(Error::unimplemented("MailStore::file_threads"))
    }

    /// What the rumomail.com sync remembers, as opaque rows.
    fn cloud_rows(&self) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }

    /// Write rows of [`Self::cloud_rows`] (`None`: delete), all or none.
    fn save_cloud_rows(&self, rows: &[(String, Option<String>)]) -> Result<()> {
        let _ = rows;
        Err(Error::unimplemented("MailStore::save_cloud_rows"))
    }

    /// Every filing of `account`, also of threads that are not cached.
    fn channel_filings(&self, account: AccountId) -> Result<Vec<Filing>> {
        let _ = account;
        Ok(Vec::new())
    }

    /// Take over filings made on another computer, whoever filed the thread
    /// here before. A channel that is gone is skipped.
    fn put_channel_filings(&self, filings: &[Filing]) -> Result<Vec<ChangeSet>> {
        let _ = filings;
        Err(Error::unimplemented("MailStore::put_channel_filings"))
    }

    /// Every channel with its place, without counts.
    fn channel_places(&self) -> Result<Vec<(ChannelSpec, u32)>> {
        Ok(Vec::new())
    }

    /// Create the channel called `spec.name`, or give it this description
    /// and place. Unlike [`Self::create_channel`] it brings no starter
    /// channels, only `#general`.
    fn put_channel(&self, spec: &ChannelSpec, position: u32) -> Result<()> {
        let _ = (spec, position);
        Err(Error::unimplemented("MailStore::put_channel"))
    }

    /// The channel of each thread that is filed.
    fn channels_of(&self, threads: &[ThreadKey]) -> Result<Vec<(ThreadKey, ChannelId)>> {
        let _ = threads;
        Ok(Vec::new())
    }

    /// The unfiled threads among the newest `window` Inbox threads (`None` =
    /// all) with mail since `since`, newest first, at most `limit`.
    fn unfiled_threads(
        &self,
        since: Option<Timestamp>,
        window: Option<usize>,
        limit: usize,
    ) -> Result<Vec<ThreadKey>> {
        let _ = (since, window, limit);
        Ok(Vec::new())
    }

    /// Take everything the sorter filed out of its channel, so that it is
    /// sorted again. What the user filed stays.
    fn unfile_sorted(&self) -> Result<Vec<ChangeSet>> {
        Err(Error::unimplemented("MailStore::unfile_sorted"))
    }

    /// When the user last filed mail in a channel, if the channels' notes
    /// ([`Channel::learned`]) should be written again: some channel gained a
    /// tenth of its mail (at least one) from the user since.
    fn channel_notes_due(&self) -> Result<Option<Timestamp>> {
        Ok(None)
    }

    /// Replace the notes of all channels with those given (none: empty).
    /// `upto`: the filing they were written from, as
    /// [`Self::channel_notes_due`] said.
    fn save_channel_notes(&self, notes: &[(ChannelId, String)], upto: Timestamp) -> Result<()> {
        let _ = (notes, upto);
        Err(Error::unimplemented("MailStore::save_channel_notes"))
    }

    /// What the user filed in each channel themselves, newest first, at most
    /// `per_channel` each.
    fn channel_examples(&self, per_channel: usize) -> Result<Vec<ChannelExample>> {
        let _ = per_channel;
        Ok(Vec::new())
    }

    /// The conversations the sorter filed and the user left there, newest
    /// first.
    fn channel_left_alone(&self, limit: usize) -> Result<Vec<ChannelExample>> {
        let _ = limit;
        Ok(Vec::new())
    }

    // ----- MCP audit trail (see `crate::mcp`) --------------------------------

    /// Append an audit entry (its `id` is ignored); returns the assigned id.
    fn append_mcp_audit(&self, entry: &McpAuditEntry) -> Result<i64> {
        let _ = entry;
        Err(Error::unimplemented("MailStore::append_mcp_audit"))
    }

    /// Newest entries first. `before` continues after the entry with that id
    /// (keyset paging); `limit` is clamped to 1..=500.
    fn list_mcp_audit(&self, before: Option<i64>, limit: u32) -> Result<Vec<McpAuditEntry>> {
        let _ = (before, limit);
        Err(Error::unimplemented("MailStore::list_mcp_audit"))
    }

    /// Keep only the newest `keep` entries (0 deletes all). Returns how many
    /// were deleted.
    fn prune_mcp_audit(&self, keep: u32) -> Result<u64> {
        let _ = keep;
        Err(Error::unimplemented("MailStore::prune_mcp_audit"))
    }

    // ----- snooze (see `crate::snooze`) --------------------------------------
    //
    // Wake times are written only by `apply_local_mutation`
    // (`SnoozeThreads` sets, `UnsnoozeThreads` clears) and cleared by
    // `apply_remote_batch` when server data shows a snoozed thread without
    // the `Romail/Snoozed` label or back in the Inbox (un-snoozed in another
    // client). `ThreadSummary::local` is filled from them on every read.

    /// The account's label for a RumoMail feature, found **by name** among its
    /// user labels (`None` until it has been created on first use). The
    /// default implementation is complete.
    fn reserved_label(&self, account: AccountId, which: ReservedLabel) -> Result<Option<Label>> {
        let labels = self.list_labels(account)?;
        Ok(which.find_in(&labels).cloned())
    }

    /// Snoozed threads of the account whose wake time is `<= now`, soonest
    /// first, at most `limit`. Threads with a **pending** `UnsnoozeThreads`
    /// entry are excluded (they are already on their way back).
    fn due_snoozes(
        &self,
        account: AccountId,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<SnoozedThread>> {
        let _ = (account, now, limit);
        Err(Error::unimplemented("MailStore::due_snoozes"))
    }

    /// Every snoozed thread with a known wake time in the scope, soonest
    /// first (the Snoozed view's "wakes at" column; the worker's next
    /// timer).
    fn list_snoozes(&self, scope: AccountScope) -> Result<Vec<SnoozedThread>> {
        let _ = scope;
        Err(Error::unimplemented("MailStore::list_snoozes"))
    }

    // ----- sender identities (`crate::identity`) ------------------------------

    /// Every account's identities in the scope, resolved
    /// (`identity::resolve_identities`): per account (sidebar order) the
    /// primary address first, then the stored ones, exactly one default.
    /// The default implementation lists only the primary addresses.
    fn list_identities(&self, scope: AccountScope) -> Result<Vec<Identity>> {
        let mut out = Vec::new();
        for account in self.list_accounts()? {
            if scope.includes(account.id) {
                let local = self
                    .get_setting(&crate::identity::default_identity_key(account.id))
                    .ok()
                    .flatten();
                out.extend(crate::identity::resolve_identities(
                    &account,
                    &[],
                    local.as_deref(),
                ));
            }
        }
        Ok(out)
    }

    /// Insert or replace a manual identity (keyed by account and address).
    /// Imported (Gmail) identities cannot be overwritten this way.
    fn save_identity(&self, identity: &Identity) -> Result<()> {
        let _ = identity;
        Err(Error::unimplemented("MailStore::save_identity"))
    }

    /// Remove a manual identity. Returns whether one was removed.
    fn delete_identity(&self, account: AccountId, email: &str) -> Result<bool> {
        let _ = (account, email);
        Err(Error::unimplemented("MailStore::delete_identity"))
    }

    /// Make the account's imported identities equal to what the server
    /// reported (manual ones are kept). Returns whether anything changed.
    fn replace_remote_identities(
        &self,
        account: AccountId,
        identities: &[RemoteIdentity],
    ) -> Result<bool> {
        let _ = (account, identities);
        Err(Error::unimplemented("MailStore::replace_remote_identities"))
    }

    /// The user's choice of default identity for new mail of `account`
    /// (`None` = the server's default, else the primary address).
    fn set_default_identity(&self, account: AccountId, email: Option<&str>) -> Result<()> {
        let key = crate::identity::default_identity_key(account);
        match email {
            Some(email) => self.set_setting(&key, &crate::contacts::normalize_email(email)),
            None => self.delete_setting(&key),
        }
    }

    /// Every address of the user (`identity::Me`), from the accounts and
    /// their identities.
    fn me(&self) -> Result<Me> {
        let accounts = self.list_accounts()?;
        let identities = self.list_identities(AccountScope::All)?;
        Ok(Me::new(&accounts, &identities))
    }

    // ----- filters, vacation responder, blocked senders (`crate::filters`) ---

    /// The account's cached Gmail filters (including `local:` ones whose
    /// creation is queued), in a stable order (by id).
    fn list_filters(&self, account: AccountId) -> Result<Vec<Filter>> {
        let _ = account;
        Err(Error::unimplemented("MailStore::list_filters"))
    }

    /// Make the cached filters equal to the server's list, keeping `local:`
    /// filters and re-applying pending `CreateFilter`/`DeleteFilter` entries
    /// on top (as `replace_labels` does for labels). Blocked-sender rows
    /// whose filter disappeared lose their `filter_id` link but stay (the
    /// local rule is the user's intent). Returns whether anything changed.
    fn replace_filters(&self, account: AccountId, filters: &[RemoteFilter]) -> Result<bool> {
        let _ = (account, filters);
        Err(Error::unimplemented("MailStore::replace_filters"))
    }

    /// Gmail assigned `remote_id` to the locally created filter: rename the
    /// row, blocked-sender links and **pending outbox entries**
    /// (`Mutation::rebind_filter`), atomically. A missing `local_id` is `Ok`.
    fn rebind_filter(
        &self,
        account: AccountId,
        local_id: &FilterId,
        remote_id: &FilterId,
    ) -> Result<()> {
        let _ = (account, local_id, remote_id);
        Err(Error::unimplemented("MailStore::rebind_filter"))
    }

    /// The cached vacation responder settings; `None` until first fetched.
    fn vacation(&self, account: AccountId) -> Result<Option<VacationSettings>> {
        let _ = account;
        Err(Error::unimplemented("MailStore::vacation"))
    }

    /// Replace the cached vacation settings with what the server reported.
    /// A pending `UpdateVacation` entry is re-applied on top.
    fn put_vacation(&self, account: AccountId, settings: &VacationSettings) -> Result<()> {
        let _ = (account, settings);
        Err(Error::unimplemented("MailStore::put_vacation"))
    }

    /// Senders blocked in the scope, by address.
    fn list_blocked_senders(&self, scope: AccountScope) -> Result<Vec<BlockedSender>> {
        let _ = scope;
        Err(Error::unimplemented("MailStore::list_blocked_senders"))
    }

    /// Add (or update the filter link of) a blocked sender. The address is
    /// lower-cased. Returns whether the row is new.
    fn block_sender(&self, sender: &BlockedSender) -> Result<bool> {
        let _ = sender;
        Err(Error::unimplemented("MailStore::block_sender"))
    }

    /// Remove a blocked sender; returns the row that was removed (its
    /// `filter_id` tells the service which Gmail filter to delete).
    fn unblock_sender(&self, account: AccountId, email: &str) -> Result<Option<BlockedSender>> {
        let _ = (account, email);
        Err(Error::unimplemented("MailStore::unblock_sender"))
    }

    /// Whether mail from `email` is blocked in `account` (exact address,
    /// case-insensitive). Called by the sync worker for every newly arrived
    /// message, so it must be an indexed lookup.
    fn is_sender_blocked(&self, account: AccountId, email: &str) -> Result<bool> {
        let _ = (account, email);
        Err(Error::unimplemented("MailStore::is_sender_blocked"))
    }

    // ----- VIPs (see `crate::contacts`, A18) --------------------------------

    /// Addresses the user marked VIP (normalised with
    /// `contacts::normalize_email`), sorted.
    fn list_vips(&self) -> Result<Vec<String>> {
        Err(Error::unimplemented("MailStore::list_vips"))
    }

    /// Mark (`vip = true`) or unmark an address as VIP. Kept on this Mac,
    /// for every account; survives the address leaving the cache. Returns
    /// whether anything changed. `Error::Invalid` for an empty address.
    fn set_vip(&self, email: &str, vip: bool) -> Result<bool> {
        let _ = (email, vip);
        Err(Error::unimplemented("MailStore::set_vip"))
    }

    /// Whether `email` is a VIP (case-insensitive). Called by the
    /// notification pipeline for every new message.
    fn is_vip(&self, email: &str) -> Result<bool> {
        let email = crate::contacts::normalize_email(email);
        Ok(self.list_vips()?.contains(&email))
    }

    // ----- contacts view (see `crate::contacts`) -----------------------------

    /// Correspondents aggregated by address across the scope's accounts,
    /// filtered, ordered (`contacts::sort_contacts`) and paged as the query
    /// says.
    fn list_contacts(&self, query: &ContactQuery) -> Result<Vec<Contact>> {
        let _ = query;
        Err(Error::unimplemented("MailStore::list_contacts"))
    }

    /// One correspondent by address (case-insensitive) within the scope.
    fn get_contact(&self, scope: AccountScope, email: &str) -> Result<Option<Contact>> {
        let _ = (scope, email);
        Err(Error::unimplemented("MailStore::get_contact"))
    }

    // ----- contacts CRM (see `crate::contacts`) -------------------------------
    //
    // The user's own data about people, keyed by the normalised address
    // (an alias resolves to its primary first). Local to this Mac, never
    // queued for a mail server.

    /// The CRM record of `email` (or of the person it is an alias of).
    fn get_contact_meta(&self, email: &str) -> Result<Option<ContactMeta>> {
        let _ = email;
        Err(Error::unimplemented("MailStore::get_contact_meta"))
    }

    /// Store `meta` ([`ContactMeta::sanitized`], keyed by the primary
    /// address, `updated_at` bumped); a record with no data
    /// ([`ContactMeta::is_empty`]) is deleted. Returns what was stored.
    fn put_contact_meta(&self, meta: &ContactMeta) -> Result<ContactMeta> {
        let _ = meta;
        Err(Error::unimplemented("MailStore::put_contact_meta"))
    }

    /// Delete the CRM record (aliases stay). Returns whether one existed.
    fn delete_contact_meta(&self, email: &str) -> Result<bool> {
        let _ = email;
        Err(Error::unimplemented("MailStore::delete_contact_meta"))
    }

    /// Every tag with the number of people carrying it, most used first.
    fn list_contact_tags(&self) -> Result<Vec<(String, u32)>> {
        Err(Error::unimplemented("MailStore::list_contact_tags"))
    }

    /// Hide `email` from (or show it again in) composer suggestions.
    /// Returns whether anything changed.
    fn set_suggestions_hidden(&self, email: &str, hidden: bool) -> Result<bool> {
        let _ = (email, hidden);
        Err(Error::unimplemented("MailStore::set_suggestions_hidden"))
    }

    /// Make `alias` another address of `primary`: its own aliases move to
    /// `primary`, its CRM record is folded into `primary`'s (the primary's
    /// values win) and a VIP on either side makes the primary a VIP.
    /// `Error::Invalid` when the two are the same, when `primary` is itself
    /// an alias, or when `alias` already belongs to someone else.
    fn merge_contacts(&self, primary: &str, alias: &str) -> Result<()> {
        let _ = (primary, alias);
        Err(Error::unimplemented("MailStore::merge_contacts"))
    }

    /// Split `alias` off its primary again (the merged CRM data stays with
    /// the primary). Returns whether it was an alias.
    fn unmerge_contact(&self, alias: &str) -> Result<bool> {
        let _ = alias;
        Err(Error::unimplemented("MailStore::unmerge_contact"))
    }

    /// Every address of the person `email` belongs to: the primary first,
    /// then its aliases, sorted.
    fn contact_emails(&self, email: &str) -> Result<Vec<String>> {
        Ok(vec![crate::contacts::normalize_email(email)])
    }

    /// The people list: correspondents of the scope folded over aliases,
    /// plus people that only have a CRM record, filtered (text and
    /// [`ContactQuery::filter_by`]), ordered ([`crate::contacts::sort_crm`])
    /// and paged.
    fn list_crm(&self, query: &ContactQuery) -> Result<Vec<CrmEntry>> {
        let _ = query;
        Err(Error::unimplemented("MailStore::list_crm"))
    }

    /// The correspondence with the person `email` belongs to, in the scope.
    fn contact_stats(&self, scope: AccountScope, email: &str) -> Result<ContactStats> {
        let _ = (scope, email);
        Err(Error::unimplemented("MailStore::contact_stats"))
    }

    /// Files the person sent (not inline images), newest first.
    fn contact_attachments(
        &self,
        scope: AccountScope,
        email: &str,
        limit: u32,
    ) -> Result<Vec<ContactAttachment>> {
        let _ = (scope, email, limit);
        Err(Error::unimplemented("MailStore::contact_attachments"))
    }

    /// What the AI may read about these people
    /// ([`crate::contacts::person_contexts`] within `budget` characters).
    /// Never fails by default: no CRM, no context.
    fn people_context(&self, emails: &[String], budget: usize) -> Result<Vec<PersonContext>> {
        let _ = (emails, budget);
        Ok(Vec::new())
    }

    // ----- threads: reads --------------------------------------------------

    /// One window of the thread list. See [`crate::query`] for ordering and
    /// paging and the module docs for the membership rule.
    ///
    /// For `MailboxView::Search` the string is parsed with
    /// [`crate::search::SearchQuery::parse`]; free text is matched with FTS5
    /// against subject, body text, senders and recipients; results are whole
    /// threads (a thread matches if any of its messages does), still ordered
    /// newest first. An empty search returns an empty page. A `label:` term
    /// is resolved **per account** by name or id, and additionally against
    /// shared-label names (matching the linked label in each account), so in
    /// unified scope it spans accounts.
    ///
    /// For `MailboxView::SharedLabel` the result is the union of the linked
    /// labels' threads within the scope (an unknown id or a shared label
    /// without links in scope gives an empty page).
    ///
    /// Performance budget: <= 2 ms for a 100-row label page and <= 30 ms for
    /// a search page on a 100k-message cache.
    fn list_threads(&self, query: &ThreadQuery, page: &PageRequest) -> Result<ThreadPage>;

    /// [`MailStore::list_threads`] that can be abandoned: search-as-you-type
    /// starts a query per keystroke and cancels the previous one
    /// ([`crate::cancel::Supersede`]). When `cancel` is set the running
    /// SQLite statement is interrupted (progress handler /
    /// `sqlite3_interrupt` on that reader connection only) and the call
    /// returns `Error::Cancelled` promptly (target: within 5 ms), leaving the
    /// connection usable.
    ///
    /// Budget: <= 30 ms for a first page of any query on a 100k-message
    /// cache, **including one- and two-letter prefixes and very common
    /// words**; the implementation bounds the work (e.g. newest-first early
    /// termination) instead of materialising every match.
    ///
    /// The default implementation only checks the token before and after an
    /// uninterruptible `list_threads`; real stores override it.
    fn list_threads_cancellable(
        &self,
        query: &ThreadQuery,
        page: &PageRequest,
        cancel: &CancelToken,
    ) -> Result<ThreadPage> {
        cancel.check()?;
        let result = self.list_threads(query, page)?;
        cancel.check()?;
        Ok(result)
    }

    /// Number of threads `list_threads` would return in total for `query`.
    /// Must be cheap for label views (maintained counter or index-only scan).
    fn count_threads(&self, query: &ThreadQuery) -> Result<u64>;

    /// Summaries for specific threads (missing ones are skipped), in input
    /// order. Used to refresh visible rows after a `ThreadsChanged` event.
    fn get_thread_summaries(&self, keys: &[ThreadKey]) -> Result<Vec<ThreadSummary>>;

    /// Who the newest message of each thread went to: its first `To` (else
    /// `Cc`) address that is not its sender, for the threads that have one
    /// (missing ones are skipped). The thread list shows this person's
    /// picture on rows where the user is the only sender (Sent). One small
    /// indexed read per thread; call it off the UI thread. The default
    /// knows nobody (the rows fall back to the user's own picture).
    fn thread_recipients(&self, keys: &[ThreadKey]) -> Result<Vec<(ThreadKey, Address)>> {
        let _ = keys;
        Ok(Vec::new())
    }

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
    /// the sync cursor expired and a full resync starts. Snooze wake times
    /// are **kept** (the threads come back with the resync and must still
    /// wake on time).
    fn clear_mailbox(&self, account: AccountId) -> Result<()>;

    /// Narrow the cache to `policy` ("how much mail to keep" was reduced):
    /// delete cached threads that fall outside it (older than its cut-off /
    /// beyond its newest-N), except threads that are starred, contain a
    /// draft, are snoozed, or are targeted by a pending outbox entry.
    /// Nothing on the server is touched. Resets `SyncState::backfill` so the
    /// walk's bookkeeping matches what is left. Runs in bounded batches so
    /// readers are never blocked for long.
    fn prune_mailbox(
        &self,
        account: AccountId,
        policy: BackfillPolicy,
        now: Timestamp,
    ) -> Result<ChangeSet> {
        let _ = (account, policy, now);
        Err(Error::unimplemented("MailStore::prune_mailbox"))
    }

    // ----- optimistic local mutations + outbox ------------------------------

    /// Apply `mutation`'s local effect **and** append it to the outbox, in
    /// one transaction. The local effect is: its `label_delta` applied to
    /// the targeted threads' messages or the targeted messages; nothing for
    /// draft mutations; for label definition mutations the label row is
    /// inserted (`CreateLabel`: user label with the given `local:` id),
    /// updated (`UpdateLabel`: name, Gmail colour, visibility) or deleted
    /// (`DeleteLabel`: as [`MailStore::delete_label`]), with the label
    /// reported in `ChangeSet::labels_changed`.
    /// `SnoozeThreads` / `UnsnoozeThreads` additionally record / forget the
    /// wake time and set `ThreadLocal::resurfaced_at` (see the variants);
    /// `CreateFilter` / `DeleteFilter` insert / delete the filter row;
    /// `UpdateVacation` replaces the cached settings; `SendScheduled` has no
    /// local effect.
    /// `next_attempt_at` is when the outbox may first replay it (now, the
    /// end of the undo-send window for `SendDraft`, or the scheduled time
    /// for `SendScheduled`).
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

    /// One outbox entry by id. The default scans `list_mutations`.
    fn get_mutation(&self, id: MutationId) -> Result<Option<PendingMutation>> {
        Ok(self
            .list_mutations(AccountScope::All)?
            .into_iter()
            .find(|m| m.id == id))
    }

    /// The server accepted the mutation: delete the entry.
    fn complete_mutation(&self, id: MutationId) -> Result<()>;

    /// A transient failure: bump `attempts`, record the error, and do not
    /// retry before `next_attempt_at`.
    fn retry_mutation(&self, id: MutationId, error: &str, next_attempt_at: Timestamp)
    -> Result<()>;

    /// A permanent failure: mark the entry `Failed` (it stops being replayed
    /// and stops being overlaid on incoming sync data).
    fn fail_mutation(&self, id: MutationId, error: &str) -> Result<()>;

    /// **(Round 4)** [`MailStore::fail_mutation`] recording why, so the
    /// Outbox can offer the right buttons (`PendingMutation::failure`). The
    /// default ignores `kind`.
    fn fail_mutation_as(
        &self,
        id: MutationId,
        error: &str,
        kind: crate::mutation::FailureKind,
    ) -> Result<()> {
        let _ = kind;
        self.fail_mutation(id, error)
    }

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
        let b = RemoteBatch {
            label_sets: vec![(MessageId::new("m"), vec![])],
            ..RemoteBatch::default()
        };
        assert!(!b.is_empty());
        let b = RemoteBatch {
            cursor: Some(SyncCursor("x".into())),
            ..RemoteBatch::default()
        };
        assert!(!b.is_empty());
        // Batches serialised before the new fields existed still load.
        let old = r#"{"threads":[],"messages":[],"label_changes":[],"deleted_messages":[],
            "deleted_threads":[],"history_id":null}"#;
        assert!(serde_json::from_str::<RemoteBatch>(old).unwrap().is_empty());
    }

    /// The trait must stay object-safe: the app holds `Arc<dyn MailStore>`.
    #[test]
    fn mail_store_is_object_safe() {
        fn _takes(_: &dyn MailStore) {}
    }
}
