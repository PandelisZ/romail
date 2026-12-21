//! The per-account sync engine and its worker thread.
//!
//! [`SyncEngine`] is written against [`MailBackend`] and [`MailStore`] only,
//! so it runs unchanged against Google, the mock server, SQLite or an
//! in-memory store. One cycle ([`SyncEngine::sync_once`]) does:
//!
//! 1. replay due outbox entries (optimistic local mutations) in order;
//! 2. re-fetch threads queued for reconciliation (failed/cancelled mutations);
//! 3. the initial sync (resumable, newest mail first) or, once that is
//!    done, an incremental sync from `history.list`, falling back to a full
//!    resync when the history id has expired;
//! 4. wake snoozed threads whose time has come; archive new mail in muted
//!    threads and trash new mail from blocked senders (through the outbox);
//! 5. a few pages of the progressive backfill of older mail, until the
//!    account's `BackfillPolicy` is satisfied (`sync_r3.rs`);
//! 6. pre-fetch bodies of the newest inbox threads.
//!
//! [`SyncWorker`] owns a plain OS thread that runs cycles when woken, at the
//! interval the adaptive polling policy gives (or a fixed one), sleeping on a
//! condvar in between (no busy polling). For backends with push it also owns
//! a second thread blocked in `MailBackend::wait_for_push`.

use crate::mime::build::{new_message_id, new_upload_message_id};
use crate::mime::build_rfc822;
use crate::util::backoff_delay;
use parking_lot::{Condvar, Mutex};
use rumomail_core::account::SyncCursor;
use rumomail_core::backend::{
    HistoryChange, LabelSpec, ListThreadsRequest, MailBackend, MessageFormat, RemoteMessage,
    SentMessage,
};
use rumomail_core::config::SyncConfig;
use rumomail_core::labels::label_names_match;
use rumomail_core::mutation::{FailureKind, LabelDelta, Mutation, MutationState, PendingMutation};
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::store::{ChangeSet, MailStore, RemoteBatch};
use rumomail_core::system_labels;
use rumomail_core::{
    AccountId, Address, CancelToken, Draft, DraftId, Error, EventBus, LabelId, LabelKind,
    MessageId, MutationId, Result, ServiceEvent, SyncPhase, SyncStatus, ThreadId, ThreadKey,
    Timestamp,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Settings key holding the user's sidebar visibility for system labels of
/// one account: a JSON object `{"<label id>": bool}`.
pub(crate) fn system_visibility_key(account: AccountId) -> String {
    format!("labels.system_visibility.{}", account.0)
}

pub(crate) fn load_system_visibility(
    store: &dyn MailStore,
    account: AccountId,
) -> HashMap<String, bool> {
    store
        .get_setting(&system_visibility_key(account))
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

pub(crate) fn save_system_visibility(
    store: &dyn MailStore,
    account: AccountId,
    overrides: &HashMap<String, bool>,
) -> Result<()> {
    let json = serde_json::to_string(overrides).map_err(Error::internal)?;
    store.set_setting(&system_visibility_key(account), &json)
}

/// Local draft ids that Gmail has since replaced: `(account, old id) -> new id`.
/// Shared between the engine (which rebinds) and the service (which resolves
/// ids still held by an open composer).
pub type DraftAliases = Arc<Mutex<HashMap<(AccountId, DraftId), DraftId>>>;

/// `local:` label ids that Gmail has since replaced:
/// `(account, local id) -> id`. Outbox entries read before the rename and
/// undo receipts held by the UI still carry the old id; the engine and the
/// service follow this map. (Stored entries are rewritten by
/// `MailStore::rebind_label`, so nothing depends on it across restarts.)
pub type LabelAliases = Arc<Mutex<HashMap<(AccountId, LabelId), LabelId>>>;

/// Held while a queued send is checked, sent and removed from the outbox,
/// and by "undo send" while it cancels: an undo either wins (nothing is
/// sent) or loses (it reports that the message has gone), never both.
pub type SendGate = Arc<Mutex<()>>;

/// Labels whose newest threads are fetched before the full backfill, so the
/// views people open first are usable within seconds.
const PRIORITY_LABELS: [&str; 4] = [
    system_labels::INBOX,
    system_labels::STARRED,
    system_labels::DRAFT,
    system_labels::SENT,
];

/// Draft uploads leave out attachments beyond this total; the local draft
/// keeps them and the final send includes them.
const DRAFT_UPLOAD_ATTACHMENT_LIMIT: u64 = 2 * 1024 * 1024;

/// Knobs that are constants in production and shortened in tests.
#[derive(Clone, Debug)]
pub struct EngineTuning {
    /// First retry delay for a failed outbox entry (doubles per attempt).
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// Server errors (5xx answers) an outbox entry may collect before it is
    /// given up, together with [`Self::give_up_after`]. Being offline or
    /// rate limited never counts: those entries wait for as long as it
    /// takes.
    pub max_attempts: u32,
    /// An entry is not given up before the server has kept failing it for
    /// this long (a short Gmail outage must not undo the user's changes or
    /// drop a queued message).
    pub give_up_after: Duration,
    /// Newest inbox threads whose bodies are fetched ahead of time, so
    /// opening one draws at once instead of waiting on the server.
    pub prefetch_threads: u32,
    /// Bodies fetched per request; a cycle keeps requesting until the
    /// newest [`Self::prefetch_threads`] are complete (at most
    /// [`PREFETCH_ROUNDS`] requests).
    pub prefetch_messages_per_cycle: usize,
    /// Threads per `apply_remote_batch` transaction.
    pub batch_threads: usize,
}

/// Prefetch requests per sync cycle at most (each of
/// [`EngineTuning::prefetch_messages_per_cycle`] bodies).
pub const PREFETCH_ROUNDS: usize = 5;

impl Default for EngineTuning {
    fn default() -> Self {
        EngineTuning {
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(300),
            max_attempts: 8,
            give_up_after: Duration::from_secs(15 * 60),
            prefetch_threads: 150,
            prefetch_messages_per_cycle: 100,
            batch_threads: 100,
        }
    }
}

/// What one outbox pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutboxReport {
    pub completed: usize,
    pub failed: usize,
    /// A transient failure stopped the pass; entries behind it wait.
    pub deferred: bool,
}

#[path = "sync_r3.rs"]
mod r3;
pub use r3::{ActivityTracker, CycleOutcome, applied_policy_key};

/// Sync logic for one account. Cheap to share (`Arc`); all methods block.
pub struct SyncEngine {
    account_id: AccountId,
    backend: Arc<dyn MailBackend>,
    store: Arc<dyn MailStore>,
    events: Arc<EventBus<ServiceEvent>>,
    config: SyncConfig,
    tuning: EngineTuning,
    status: Mutex<SyncStatus>,
    cancel: CancelToken,
    refetch: Mutex<Vec<ThreadId>>,
    aliases: DraftAliases,
    label_aliases: LabelAliases,
    send_gate: SendGate,
    /// One cycle at a time (worker thread vs. explicit `sync_once` callers).
    cycle_lock: Mutex<()>,
    /// Server errors per outbox entry in this run: `(count, first seen)`.
    server_errors: Mutex<HashMap<MutationId, (u32, Instant)>>,
    /// Entries waiting only for the network to come back.
    offline: Mutex<OfflineQueue>,
    /// `local:` filter ids Gmail has since replaced (entries read before the
    /// rename still carry the old id).
    filter_aliases: Mutex<HashMap<rumomail_core::ids::FilterId, rumomail_core::ids::FilterId>>,
    /// What the Outbox view showed last (`(id, failed)`), to publish
    /// `OutboxChanged` only when that set changes.
    outbox_view: Mutex<Vec<(MutationId, bool)>>,
    /// Filters and vacation settings were downloaded once in this run.
    settings_loaded: std::sync::atomic::AtomicBool,
    /// When the send-as addresses were last imported in this run.
    identities_refreshed: Mutex<Option<Instant>>,
    /// The user's latest pause/resume of the backfill, re-asserted after
    /// each cycle in case a concurrent state write lost it.
    pause_wish: Mutex<Option<bool>>,
}

/// Outbox entries that failed because the server could not be reached,
/// with the time of that failure. They are retried as soon as a download
/// proves the network is back, whatever their backoff schedule says.
struct OfflineQueue {
    ids: HashMap<MutationId, Instant>,
    /// Treat every retried entry as waiting for the network. Set at start:
    /// what an earlier run left behind was most likely cut off the same way,
    /// and the user expects it to go out when the app is opened.
    all_retried: bool,
}

impl OfflineQueue {
    fn is_empty(&self) -> bool {
        self.ids.is_empty() && !self.all_retried
    }

    /// Whether `entry` gets an early attempt now. A send is the exception
    /// to "at once": its failed attempt may have reached Gmail, and the
    /// check for that should not run in the same instant, so it waits at
    /// least `send_grace` (the first backoff step).
    fn holds(&self, entry: &PendingMutation, send_grace: Duration) -> bool {
        if entry.attempts == 0 {
            return false;
        }
        match self.ids.get(&entry.id) {
            Some(failed_at) => !entry.mutation.is_send() || failed_at.elapsed() >= send_grace,
            None => self.all_retried,
        }
    }
}

impl SyncEngine {
    pub fn new(
        account_id: AccountId,
        backend: Arc<dyn MailBackend>,
        store: Arc<dyn MailStore>,
        events: Arc<EventBus<ServiceEvent>>,
        config: SyncConfig,
    ) -> Self {
        SyncEngine {
            account_id,
            backend,
            store,
            events,
            config,
            tuning: EngineTuning::default(),
            status: Mutex::new(SyncStatus::default()),
            cancel: CancelToken::new(),
            refetch: Mutex::new(Vec::new()),
            aliases: DraftAliases::default(),
            label_aliases: LabelAliases::default(),
            send_gate: SendGate::default(),
            cycle_lock: Mutex::new(()),
            server_errors: Mutex::new(HashMap::new()),
            offline: Mutex::new(OfflineQueue {
                ids: HashMap::new(),
                all_retried: true,
            }),
            filter_aliases: Mutex::new(HashMap::new()),
            outbox_view: Mutex::new(Vec::new()),
            settings_loaded: std::sync::atomic::AtomicBool::new(false),
            identities_refreshed: Mutex::new(None),
            pause_wish: Mutex::new(None),
        }
    }

    fn set_next_poll(&self, at: Option<Timestamp>) {
        self.update_status(|s| s.next_poll_at = at);
    }

    /// A backfill step on its own (the worker runs these between polls).
    /// Returns whether more remains.
    pub fn backfill_once(&self) -> Result<bool> {
        let _cycle = self.cycle_lock.lock();
        let result = self.backfill_step();
        if let Err(e) = &result
            && !matches!(e, Error::Cancelled)
        {
            self.record_outcome(&Err(clone_error(e)));
        } else {
            self.set_phase(SyncPhase::Idle);
        }
        result
    }

    /// The backend this engine drives.
    pub fn backend(&self) -> &Arc<dyn MailBackend> {
        &self.backend
    }

    pub fn with_tuning(mut self, tuning: EngineTuning) -> Self {
        self.tuning = tuning;
        self
    }

    pub fn with_aliases(mut self, aliases: DraftAliases) -> Self {
        self.aliases = aliases;
        self
    }

    pub fn with_label_aliases(mut self, aliases: LabelAliases) -> Self {
        self.label_aliases = aliases;
        self
    }

    pub fn with_send_gate(mut self, gate: SendGate) -> Self {
        self.send_gate = gate;
        self
    }

    pub fn account_id(&self) -> AccountId {
        self.account_id
    }

    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    pub fn status(&self) -> SyncStatus {
        self.status.lock().clone()
    }

    /// Threads to re-download at the start of the next cycle (the cache may
    /// hold optimistic state the server never accepted).
    pub fn queue_refetch(&self, ids: impl IntoIterator<Item = ThreadId>) {
        let mut queue = self.refetch.lock();
        for id in ids {
            if !queue.contains(&id) {
                queue.push(id);
            }
        }
    }

    // ----- status plumbing ---------------------------------------------------

    fn update_status(&self, update: impl FnOnce(&mut SyncStatus)) {
        let snapshot = {
            let mut status = self.status.lock();
            let before = status.clone();
            update(&mut status);
            if *status == before {
                return;
            }
            status.clone()
        };
        self.events.publish(ServiceEvent::SyncStatusChanged {
            account_id: self.account_id,
            status: snapshot,
        });
    }

    fn set_phase(&self, phase: SyncPhase) {
        self.update_status(|s| s.phase = phase);
    }

    fn refresh_pending_count(&self) {
        if let Ok(all) = self
            .store
            .list_mutations(AccountScope::One(self.account_id))
        {
            let pending = all
                .iter()
                .filter(|m| m.state == MutationState::Pending)
                .count() as u32;
            let failed = all.iter().filter(|m| m.is_failed()).count() as u32;
            self.update_status(|s| {
                s.pending_mutations = pending;
                s.failed_mutations = failed;
            });
            // The Outbox view and per-thread failure badges re-read only
            // when what they show changed.
            let view: Vec<(MutationId, bool)> = all
                .iter()
                .filter(|m| m.shows_in_outbox())
                .map(|m| (m.id, m.is_failed()))
                .collect();
            let changed = {
                let mut last = self.outbox_view.lock();
                let changed = *last != view;
                *last = view;
                changed
            };
            if changed {
                self.events.publish(ServiceEvent::OutboxChanged {
                    account_id: self.account_id,
                });
            }
        }
    }

    fn publish_changes(&self, changes: ChangeSet) {
        if changes.is_empty() {
            return;
        }
        let labels = !changes.labels_changed.is_empty();
        self.events
            .publish(ServiceEvent::ThreadsChanged { changes });
        if labels {
            self.events.publish(ServiceEvent::LabelsChanged {
                account_id: self.account_id,
            });
        }
    }

    fn record_outcome(&self, result: &Result<()>) {
        let mut state = match self.store.sync_state(self.account_id) {
            Ok(state) => state,
            Err(_) => return,
        };
        match result {
            Ok(()) => {
                state.last_synced_at = Some(Timestamp::now());
                state.last_error = None;
                let _ = self.store.set_sync_state(self.account_id, &state);
                self.update_status(|s| {
                    s.phase = SyncPhase::Idle;
                    s.error = None;
                });
            }
            Err(error) => {
                let phase = match error {
                    Error::Cancelled => SyncPhase::Stopped,
                    Error::AuthRequired { .. } => SyncPhase::AuthRequired,
                    Error::Network(_) => SyncPhase::Offline,
                    _ => SyncPhase::Backoff,
                };
                if !matches!(error, Error::Cancelled) {
                    state.last_error = Some(error.to_string());
                    let _ = self.store.set_sync_state(self.account_id, &state);
                }
                let message = (!matches!(error, Error::Cancelled)).then(|| error.to_string());
                self.update_status(|s| {
                    s.phase = phase;
                    s.error = message;
                });
            }
        }
    }

    // ----- cycles --------------------------------------------------------------

    /// One full cycle: outbox, reconciliation, initial or incremental sync,
    /// body pre-fetch. Updates `SyncState` and publishes status events.
    pub fn sync_once(&self) -> Result<()> {
        self.sync_cycle().map(|_| ())
    }

    /// [`Self::sync_once`], also saying what the cycle found (the worker's
    /// polling backoff and backfill pacing depend on it).
    pub fn sync_cycle(&self) -> Result<CycleOutcome> {
        let _cycle = self.cycle_lock.lock();
        let result = self.full_cycle();
        self.refresh_pending_count();
        self.record_outcome(&result.as_ref().map(|_| ()).map_err(clone_error));
        if result.is_ok() {
            self.refresh_backfill_status();
        }
        result
    }

    /// Only push local changes (and reconcile); no download. Used when the
    /// worker is woken by a user action between polls.
    pub fn outbox_once(&self) -> Result<OutboxReport> {
        let _cycle = self.cycle_lock.lock();
        self.wake_due_snoozes();
        let result = self
            .drain_outbox()
            .and_then(|report| self.process_refetch().map(|()| report));
        self.refresh_pending_count();
        match &result {
            Ok(_) => self.update_status(|s| {
                if s.phase == SyncPhase::Outbox {
                    s.phase = SyncPhase::Idle;
                }
            }),
            Err(e) => self.record_outcome(&Err(clone_error(e))),
        }
        result
    }

    fn full_cycle(&self) -> Result<CycleOutcome> {
        self.cancel.check()?;
        self.wake_due_snoozes();
        self.drain_outbox()?;
        self.process_refetch()?;
        let mut outcome = CycleOutcome::default();
        let state = self.store.sync_state(self.account_id)?;
        if !state.initial_sync_done || state.effective_cursor().is_none() {
            self.initial_sync()?;
            outcome.changed = true;
        } else {
            match self.incremental_sync() {
                Err(Error::HistoryExpired) => {
                    tracing::info!(account = %self.account_id, "history expired; starting a full resync");
                    self.full_resync()?;
                    outcome.changed = true;
                }
                other => outcome.changed = other?,
            }
        }
        // The download worked, so the network is back: push what was
        // queued while it was away now rather than at its backoff time.
        // (Also pushes what the sync itself queued: archiving new mail in a
        // muted thread, trashing mail from a blocked sender.)
        if !self.offline.lock().is_empty() {
            self.drain(true)?;
            self.process_refetch()?;
        } else {
            self.drain(false)?;
        }
        self.load_settings_once();
        self.refresh_identities_if_due();
        // Older mail, a few pages at a time, only once everything current
        // has been dealt with.
        outcome.backfill_pending = self.backfill_step()?;
        self.prefetch_bodies()?;
        Ok(outcome)
    }

    /// Drop the cached mailbox and download it again.
    fn full_resync(&self) -> Result<()> {
        let before = self
            .store
            .list_labels(self.account_id)
            .map(|labels| labels.into_iter().map(|l| l.id).collect::<Vec<_>>())
            .unwrap_or_default();
        // The user's pause outlives a resync.
        let paused = self
            .store
            .sync_state(self.account_id)
            .map(|s| s.backfill.paused)
            .unwrap_or(false);
        self.store.clear_mailbox(self.account_id)?;
        if paused {
            let mut state = self.store.sync_state(self.account_id)?;
            state.backfill.paused = true;
            self.store.set_sync_state(self.account_id, &state)?;
        }
        // Every list is now stale.
        let mut changes = ChangeSet::empty(self.account_id);
        changes.labels_changed = before;
        self.publish_changes(changes);
        self.initial_sync()
    }

    // ----- initial sync ----------------------------------------------------------

    fn sync_labels(&self) -> Result<()> {
        let mut labels = self.backend.list_labels()?;
        // Sidebar visibility the user chose for system labels is local
        // (Gmail does not let clients edit system labels).
        let overrides = load_system_visibility(self.store.as_ref(), self.account_id);
        if !overrides.is_empty() {
            for label in labels.iter_mut().filter(|l| l.kind == LabelKind::System) {
                if let Some(show) = overrides.get(label.id.as_str()) {
                    label.show_in_sidebar = *show;
                }
            }
        }
        if self.store.replace_labels(self.account_id, &labels)? {
            self.events.publish(ServiceEvent::LabelsChanged {
                account_id: self.account_id,
            });
            // Links to labels deleted in Gmail went with them.
            if self
                .store
                .list_shared_labels()
                .is_ok_and(|shared| !shared.is_empty())
            {
                self.events
                    .publish(ServiceEvent::SharedLabelsChanged { id: None });
            }
        }
        Ok(())
    }

    /// Download `ids` (metadata) and merge them. Ids the server no longer
    /// has are removed from the cache.
    fn fetch_threads(&self, ids: &[ThreadId], format: MessageFormat) -> Result<()> {
        for chunk in ids.chunks(self.tuning.batch_threads.max(1)) {
            self.cancel.check()?;
            let threads = self.backend.get_threads(chunk, format)?;
            let returned: HashSet<&ThreadId> = threads.iter().map(|t| &t.id).collect();
            let deleted_threads: Vec<ThreadId> = chunk
                .iter()
                .filter(|id| !returned.contains(id))
                .cloned()
                .collect();
            let batch = RemoteBatch {
                threads,
                deleted_threads,
                ..Default::default()
            };
            let changes = self.store.apply_remote_batch(self.account_id, &batch)?;
            self.publish_changes(changes);
        }
        Ok(())
    }

    /// The (resumable) first download of the mailbox: labels, the newest
    /// page of the views people open first, then the newest
    /// `SyncConfig::initial_sync_threads` conversations. That makes the
    /// account usable (`initial_sync_done`); everything older is left to the
    /// background backfill ([`Self::backfill_step`]), which continues from
    /// the page this stops at.
    pub fn initial_sync(&self) -> Result<()> {
        self.set_phase(SyncPhase::Initial);
        let mut state = self.store.sync_state(self.account_id)?;
        let profile = self.backend.profile()?;
        if state.effective_cursor().is_none() {
            // Remember the mailbox version *before* listing: whatever changes
            // while we download is replayed by the first incremental sync.
            let cursor = if profile.history_id.0 > 0 {
                SyncCursor::gmail_history(profile.history_id)
            } else {
                self.backend.current_cursor()?
            };
            state.history_id = cursor.as_gmail_history();
            state.cursor = Some(cursor);
        } else if state.cursor.is_none() {
            state.cursor = state.effective_cursor();
        }
        state.initial_sync_done = false;
        self.store.set_sync_state(self.account_id, &state)?;

        // How many of the newest conversations this phase downloads.
        let limit = self.initial_limit();
        let total = profile.threads_total.min(limit);
        let done_before = state.initial_threads_synced;
        self.update_status(|s| {
            s.threads_total = total;
            s.threads_done = done_before;
            s.next_poll_at = None;
        });

        self.sync_labels()?;

        let page_size = self.config.page_size.clamp(1, 500);
        let mut seen: HashSet<ThreadId> = HashSet::new();
        let fresh = state.initial_page_token.is_none() && state.initial_threads_synced == 0;
        if fresh {
            // Newest threads of the views people open first.
            for label in PRIORITY_LABELS {
                self.cancel.check()?;
                let page = self.backend.list_thread_ids(&ListThreadsRequest {
                    label_ids: vec![label.into()],
                    max_results: page_size,
                    ..Default::default()
                })?;
                let new: Vec<ThreadId> = page
                    .thread_ids
                    .into_iter()
                    .filter(|id| seen.insert(id.clone()))
                    .collect();
                self.fetch_threads(&new, MessageFormat::Metadata)?;
                let done = seen.len() as u64;
                self.update_status(|s| s.threads_done = done.min(s.threads_total.max(done)));
            }
        }

        // The newest part of the whole mailbox, page by page.
        let mut reached_end = false;
        let mut oldest: Option<Timestamp> = state.backfill.oldest_synced;
        loop {
            self.cancel.check()?;
            let remaining = limit.saturating_sub(state.initial_threads_synced);
            if remaining == 0 {
                break;
            }
            let page = self.backend.list_thread_ids(&ListThreadsRequest {
                label_ids: Vec::new(),
                query: None,
                page_token: state.initial_page_token.clone(),
                max_results: (page_size as u64).min(remaining) as u32,
                include_spam_trash: true,
            })?;
            let listed = page.thread_ids.len() as u64;
            let new: Vec<ThreadId> = page
                .thread_ids
                .iter()
                .filter(|id| !seen.contains(*id))
                .cloned()
                .collect();
            self.fetch_threads(&new, MessageFormat::Metadata)?;
            if let Some(date) = self.oldest_of(&page.thread_ids) {
                oldest = Some(oldest.map_or(date, |o| o.min(date)));
            }
            state.initial_threads_synced += listed;
            state.initial_page_token = page.next_page_token;
            state.backfill.oldest_synced = oldest;
            if state.initial_page_token.is_none() || listed == 0 {
                reached_end = true;
                break;
            }
            // Persist the resume point after every page.
            self.store.set_sync_state(self.account_id, &state)?;
            let done = state.initial_threads_synced.max(seen.len() as u64);
            self.update_status(|s| {
                s.threads_done = done;
                s.threads_total = s.threads_total.max(done);
            });
        }

        // `apply_remote_batch` may have advanced nothing; keep our cursor.
        let current = self.store.sync_state(self.account_id)?;
        state.history_id = match (state.history_id, current.history_id) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        if let Some(history) = state.history_id {
            state.cursor = Some(SyncCursor::gmail_history(history));
        }
        // Hand over to the backfill exactly where this walk stopped.
        state.backfill = rumomail_core::syncpolicy::BackfillState {
            page_token: state.initial_page_token.take(),
            threads_synced: state.initial_threads_synced,
            oldest_synced: oldest,
            complete: reached_end,
            paused: current.backfill.paused || state.backfill.paused,
            estimated_total: profile.threads_total,
        };
        state.initial_sync_done = true;
        state.last_synced_at = Some(Timestamp::now());
        state.last_error = None;
        self.store.set_sync_state(self.account_id, &state)?;
        let done = state.initial_threads_synced.max(seen.len() as u64);
        self.update_status(|s| {
            s.threads_done = done;
            s.threads_total = s.threads_total.max(done);
        });
        Ok(())
    }

    // ----- incremental sync --------------------------------------------------------

    /// Apply everything the backend reports since the stored cursor
    /// (`history.list` for the Gmail API). Returns whether anything had
    /// changed. `Error::HistoryExpired` means the caller must resync from
    /// scratch.
    pub fn incremental_sync(&self) -> Result<bool> {
        self.set_phase(SyncPhase::Incremental);
        let state = self.store.sync_state(self.account_id)?;
        let start = state
            .effective_cursor()
            .ok_or_else(|| Error::Internal("incremental sync without a cursor".into()))?;

        let mut changes: Vec<HistoryChange> = Vec::new();
        let mut latest: SyncCursor = start.clone();
        let mut page_token: Option<String> = None;
        loop {
            self.cancel.check()?;
            let page = self.backend.changes_since(&start, page_token.as_deref())?;
            changes.extend(page.changes);
            latest = match (latest.as_gmail_history(), page.cursor.as_gmail_history()) {
                (Some(a), Some(b)) if a >= b => latest,
                _ => page.cursor,
            };
            page_token = page.next_page_token;
            if page_token.is_none() {
                break;
            }
        }

        self.sync_labels()?;

        if changes.is_empty() {
            if latest != start {
                let batch = RemoteBatch {
                    history_id: latest.as_gmail_history(),
                    cursor: Some(latest),
                    ..Default::default()
                };
                self.store.apply_remote_batch(self.account_id, &batch)?;
            }
            return Ok(false);
        }

        // Compact per message, keeping server order.
        let mut fetch: Vec<MessageId> = Vec::new();
        let mut fetch_set: HashSet<MessageId> = HashSet::new();
        let mut deleted: Vec<MessageId> = Vec::new();
        let mut label_changes: Vec<(MessageId, LabelDelta)> = Vec::new();
        let mut label_sets: Vec<(MessageId, Vec<LabelId>)> = Vec::new();
        let mut cached: HashMap<MessageId, bool> = HashMap::new();
        // Messages the history reports as *added* since the last sync. Only
        // these can be new mail: an old message that is merely downloaded
        // now (a label changed on something outside the cache) is not.
        let mut arrived: HashSet<MessageId> = HashSet::new();
        for change in changes {
            match change {
                HistoryChange::MessageAdded { message_id, .. } => {
                    deleted.retain(|id| id != &message_id);
                    arrived.insert(message_id.clone());
                    if fetch_set.insert(message_id.clone()) {
                        fetch.push(message_id);
                    }
                }
                HistoryChange::MessageDeleted { message_id, .. } => {
                    arrived.remove(&message_id);
                    if fetch_set.remove(&message_id) {
                        fetch.retain(|id| id != &message_id);
                    }
                    label_changes.retain(|(id, _)| id != &message_id);
                    label_sets.retain(|(id, _)| id != &message_id);
                    if !deleted.contains(&message_id) {
                        deleted.push(message_id);
                    }
                }
                HistoryChange::LabelsAdded {
                    message_id,
                    label_ids,
                    ..
                }
                | HistoryChange::LabelsRemoved {
                    message_id,
                    label_ids,
                    ..
                } if fetch_set.contains(&message_id) || label_ids.is_empty() => {
                    // Will be fetched in its final state anyway.
                    let _ = (message_id, label_ids);
                }
                HistoryChange::LabelsAdded {
                    message_id,
                    label_ids,
                    ..
                } => {
                    if self.is_cached(&mut cached, &message_id)? {
                        label_changes.push((
                            message_id,
                            LabelDelta {
                                add: label_ids,
                                remove: Vec::new(),
                            },
                        ));
                    } else if fetch_set.insert(message_id.clone()) {
                        fetch.push(message_id);
                    }
                }
                HistoryChange::LabelsRemoved {
                    message_id,
                    label_ids,
                    ..
                } => {
                    if self.is_cached(&mut cached, &message_id)? {
                        label_changes.push((
                            message_id,
                            LabelDelta {
                                add: Vec::new(),
                                remove: label_ids,
                            },
                        ));
                    } else if fetch_set.insert(message_id.clone()) {
                        fetch.push(message_id);
                    }
                }
                // A complete label set (IMAP reports state, not deltas): it
                // supersedes whatever deltas came before it. A message the
                // cache does not hold is downloaded instead.
                HistoryChange::LabelsReplaced {
                    message_id,
                    label_ids,
                    ..
                } => {
                    if fetch_set.contains(&message_id) {
                        continue;
                    }
                    label_changes.retain(|(id, _)| id != &message_id);
                    label_sets.retain(|(id, _)| id != &message_id);
                    if self.is_cached(&mut cached, &message_id)? {
                        label_sets.push((message_id, label_ids));
                    } else if fetch_set.insert(message_id.clone()) {
                        fetch.push(message_id);
                    }
                }
            }
        }
        // A message queued for fetching must not also get stale label deltas.
        label_changes.retain(|(id, _)| !fetch_set.contains(id));
        label_sets.retain(|(id, _)| !fetch_set.contains(id));

        self.cancel.check()?;
        // New mail is fetched in full: it is what the user opens next, and
        // only the full format carries the attachment list.
        let messages: Vec<RemoteMessage> = if fetch.is_empty() {
            Vec::new()
        } else {
            self.backend.get_messages(&fetch, MessageFormat::Full)?
        };
        // A message of a conversation the cache does not hold yet (older
        // than the backfill has reached, or outside the policy) would leave
        // a partial thread behind: those conversations are completed below.
        let mut partial: Vec<ThreadId> = Vec::new();
        for remote in &messages {
            let message = &remote.message;
            let starts_thread =
                arrived.contains(&message.id) && message.thread_id.as_str() == message.id.as_str();
            if starts_thread || partial.contains(&message.thread_id) {
                continue; // new mail that begins its own conversation
            }
            let known = self
                .store
                .get_thread_summaries(&[self.key(&message.thread_id)])?;
            if known.is_empty() {
                partial.push(message.thread_id.clone());
            }
        }
        let candidates: Vec<MessageId> = messages
            .iter()
            .filter(|m| {
                let msg = &m.message;
                // "Just arrived": added to the mailbox since the last sync,
                // unread and not the user's own or junk.
                // Deliberately not Inbox-only (filters may skip the inbox);
                // consumers narrow it down with `notify::should_notify`.
                arrived.contains(&msg.id)
                    && msg.is_unread()
                    && !msg.is_sent()
                    && !msg.is_draft()
                    && !msg.has_label(system_labels::SPAM)
                    && !msg.has_label(system_labels::TRASH)
            })
            .map(|m| m.message.id.clone())
            .collect();
        let batch = RemoteBatch {
            messages,
            label_changes,
            label_sets,
            deleted_messages: deleted,
            history_id: latest.as_gmail_history(),
            cursor: Some(latest),
            ..Default::default()
        };
        let applied = self.store.apply_remote_batch(self.account_id, &batch)?;
        let new_mail: Vec<MessageId> = candidates
            .into_iter()
            .filter(|id| applied.messages_added.contains(id))
            .collect();
        self.publish_changes(applied);
        if !partial.is_empty() {
            self.fetch_threads(&partial, MessageFormat::Metadata)?;
        }
        // Mail in muted threads and from blocked senders is dealt with
        // quietly; the rest is announced.
        let new_mail = self.screen_new_mail(new_mail);
        if !new_mail.is_empty() {
            self.events.publish(ServiceEvent::NewMail {
                account_id: self.account_id,
                message_ids: new_mail,
            });
        }
        Ok(true)
    }

    fn is_cached(&self, memo: &mut HashMap<MessageId, bool>, id: &MessageId) -> Result<bool> {
        if let Some(known) = memo.get(id) {
            return Ok(*known);
        }
        let known = self.store.get_message(self.account_id, id)?.is_some();
        memo.insert(id.clone(), known);
        Ok(known)
    }

    // ----- reconciliation and prefetch ------------------------------------------------

    fn process_refetch(&self) -> Result<()> {
        let ids: Vec<ThreadId> = std::mem::take(&mut *self.refetch.lock());
        if ids.is_empty() {
            return Ok(());
        }
        if let Err(e) = self.fetch_threads(&ids, MessageFormat::Metadata) {
            // Keep them for the next cycle.
            self.queue_refetch(ids);
            return Err(e);
        }
        Ok(())
    }

    /// Fetch bodies for the newest inbox threads that lack them, a batch
    /// at a time, until they are complete or [`PREFETCH_ROUNDS`] batches
    /// have gone this cycle.
    fn prefetch_bodies(&self) -> Result<()> {
        for _ in 0..PREFETCH_ROUNDS {
            if !self.prefetch_batch()? {
                break;
            }
        }
        Ok(())
    }

    /// One batch of [`Self::prefetch_bodies`]; `false` when nothing was
    /// left to fetch.
    fn prefetch_batch(&self) -> Result<bool> {
        if self.tuning.prefetch_threads == 0 {
            return Ok(false);
        }
        let query = ThreadQuery::new(
            AccountScope::One(self.account_id),
            MailboxView::label(system_labels::INBOX),
        );
        let page = self
            .store
            .list_threads(&query, &PageRequest::top(self.tuning.prefetch_threads))?;
        let mut wanted: Vec<MessageId> = Vec::new();
        for summary in &page.threads {
            for id in self.store.messages_missing_body(&summary.key)? {
                if !id.is_local() {
                    wanted.push(id);
                }
            }
            if wanted.len() >= self.tuning.prefetch_messages_per_cycle {
                break;
            }
        }
        wanted.truncate(self.tuning.prefetch_messages_per_cycle);
        if wanted.is_empty() {
            return Ok(false);
        }
        self.cancel.check()?;
        let messages = self.backend.get_messages(&wanted, MessageFormat::Full)?;
        let loaded: Vec<(ThreadId, MessageId)> = messages
            .iter()
            .map(|m| (m.message.thread_id.clone(), m.message.id.clone()))
            .collect();
        // Messages the server no longer has would be asked for again and
        // again: go on only while every one asked for arrives.
        let complete = loaded.len() == wanted.len();
        let batch = RemoteBatch {
            messages,
            ..Default::default()
        };
        let changes = self.store.apply_remote_batch(self.account_id, &batch)?;
        self.publish_changes(changes);
        for (thread_id, message_id) in loaded {
            self.events.publish(ServiceEvent::BodyLoaded {
                account_id: self.account_id,
                thread_id,
                message_id,
            });
        }
        Ok(complete)
    }

    // ----- outbox ------------------------------------------------------------------------

    /// When the next outbox entry becomes due, if any is waiting.
    pub fn next_outbox_due(&self) -> Option<Timestamp> {
        let all = self
            .store
            .list_mutations(AccountScope::One(self.account_id))
            .ok()?;
        let pending: Vec<&PendingMutation> = all
            .iter()
            .filter(|m| m.state == MutationState::Pending)
            .collect();
        // A retried entry blocks everything behind it.
        if let Some(blocker) = pending.iter().find(|m| m.attempts > 0) {
            let first_before = pending
                .iter()
                .filter(|m| m.id < blocker.id)
                .map(|m| m.next_attempt_at)
                .min();
            return Some(
                first_before.map_or(blocker.next_attempt_at, |t| t.min(blocker.next_attempt_at)),
            );
        }
        pending
            .iter()
            .map(|m| match m.mutation.sends_at() {
                Some(at) if m.attempts == 0 => m.next_attempt_at.max(at),
                _ => m.next_attempt_at,
            })
            .min()
    }

    /// Replay due outbox entries in id order.
    ///
    /// * success: the entry is deleted;
    /// * the server could not be reached, or asked us to slow down: the
    ///   entry is rescheduled with exponential backoff (or the server's
    ///   `Retry-After`) and the pass stops, so later entries never overtake
    ///   it. This never turns into a failure, however long it lasts: work
    ///   queued on a plane is still there after landing. Entries stopped by
    ///   the network are retried as soon as a download succeeds again;
    /// * the server answered with an error of its own (5xx): rescheduled
    ///   the same way, and given up only after `max_attempts` such answers
    ///   spread over at least `give_up_after`;
    /// * the target no longer exists on the server: treated as done;
    /// * permanent failure (the server refused the change): the entry is
    ///   marked failed, `MutationFailed` is published and the affected
    ///   threads are re-downloaded so the cache stops showing a change the
    ///   server refused. `MailService::retry_mutation` queues it again;
    /// * `AuthRequired`: returned to the caller, the entry stays queued.
    pub fn drain_outbox(&self) -> Result<OutboxReport> {
        self.drain(false)
    }

    /// Whether a server error on `entry` has used up its allowance.
    fn server_gave_up(&self, entry: &PendingMutation) -> bool {
        let mut errors = self.server_errors.lock();
        let (count, since) = errors.entry(entry.id).or_insert((0, Instant::now()));
        *count += 1;
        *count >= self.tuning.max_attempts && since.elapsed() >= self.tuning.give_up_after
    }

    /// [`Self::drain_outbox`]; with `network_is_back`, entries that were
    /// only waiting for the network are due at once.
    fn drain(&self, network_is_back: bool) -> Result<OutboxReport> {
        let mut report = OutboxReport::default();
        // Each waiting entry gets one early attempt per reconnect.
        let mut early = if network_is_back {
            let mut offline = self.offline.lock();
            OfflineQueue {
                ids: std::mem::take(&mut offline.ids),
                all_retried: std::mem::take(&mut offline.all_retried),
            }
        } else {
            OfflineQueue {
                ids: HashMap::new(),
                all_retried: false,
            }
        };
        let result = self.drain_pass(&mut early, &mut report);
        // Entries that did not get their early attempt (queued behind one
        // that is not due) keep waiting for the next proof of connectivity.
        if !early.ids.is_empty() {
            self.offline.lock().ids.extend(early.ids);
        }
        result.map(|()| report)
    }

    fn drain_pass(&self, early: &mut OfflineQueue, report: &mut OutboxReport) -> Result<()> {
        loop {
            self.cancel.check()?;
            let now = Timestamp::now();
            let all = self
                .store
                .list_mutations(AccountScope::One(self.account_id))?;
            // Cancelled or finished elsewhere meanwhile.
            early.ids.retain(|id, _| all.iter().any(|m| m.id == *id));
            let send_grace = self.tuning.backoff_base;
            let is_due =
                |m: &PendingMutation| m.next_attempt_at <= now || early.holds(m, send_grace);
            let blocked_from = all
                .iter()
                .filter(|m| m.state == MutationState::Pending && m.attempts > 0 && !is_due(m))
                .map(|m| m.id)
                .min();
            let mut due = if early.is_empty() {
                self.store.due_mutations(self.account_id, now, 25)?
            } else {
                // Not yet due by the clock: pick them from the whole queue.
                all.iter()
                    .filter(|m| m.state == MutationState::Pending && is_due(m))
                    .take(25)
                    .cloned()
                    .collect()
            };
            if let Some(blocker) = blocked_from {
                due.retain(|m| m.id < blocker);
                report.deferred = true;
            }
            // A send never leaves before its time (the undo window, or the
            // moment a scheduled send was set for), whatever the queue says.
            due.retain(|m| !held_back(m, now));
            if due.is_empty() {
                break;
            }
            self.set_phase(SyncPhase::Outbox);
            for entry in due {
                self.cancel.check()?;
                // A send and its removal from the outbox are one step as
                // far as "undo send" is concerned.
                let sending = entry.mutation.is_send().then(|| self.send_gate.lock());
                if sending.is_some()
                    && !self
                        .store
                        .list_mutations(AccountScope::One(self.account_id))?
                        .iter()
                        .any(|m| m.id == entry.id)
                {
                    continue; // undone a moment ago
                }
                // Whatever happens next, its early attempt is used up.
                early.ids.remove(&entry.id);
                let mut result = self.replay(&entry.mutation);
                // The server renumbered the mailbox the change names
                // messages in: find them again by Message-ID and replay
                // once; otherwise it fails visibly below.
                if let Err(Error::StaleTarget(mailbox)) = &result {
                    let mailbox = mailbox.clone();
                    result = match self.remap_renumbered(&entry.mutation) {
                        Ok(Some(remapped)) => self.replay(&remapped),
                        Ok(None) => Err(Error::StaleTarget(mailbox)),
                        Err(e) => Err(e),
                    };
                }
                match result {
                    Ok(()) => {
                        self.store.complete_mutation(entry.id)?;
                        self.server_errors.lock().remove(&entry.id);
                        report.completed += 1;
                    }
                    Err(e @ (Error::AuthRequired { .. } | Error::Cancelled)) => return Err(e),
                    Err(e)
                        if matches!(e, Error::Network(_) | Error::RateLimited { .. })
                            || (e.is_transient() && !self.server_gave_up(&entry)) =>
                    {
                        let delay = match &e {
                            Error::RateLimited {
                                retry_after: Some(after),
                            } => *after,
                            _ => backoff_delay(
                                entry.attempts,
                                self.tuning.backoff_base,
                                self.tuning.backoff_max,
                            ),
                        };
                        tracing::debug!(mutation = %entry.id, ?delay, error = %e, "outbox entry deferred");
                        self.store.retry_mutation(
                            entry.id,
                            &e.to_string(),
                            Timestamp::now().plus(delay),
                        )?;
                        if matches!(e, Error::Network(_)) {
                            self.offline.lock().ids.insert(entry.id, Instant::now());
                        }
                        report.deferred = true;
                        self.refresh_pending_count();
                        return Ok(());
                    }
                    Err(e) => {
                        let message = user_message(&entry.mutation, &e);
                        let kind = failure_kind(&e);
                        tracing::warn!(mutation = %entry.id, error = %e, ?kind, "outbox entry failed");
                        self.store.fail_mutation_as(entry.id, &message, kind)?;
                        self.server_errors.lock().remove(&entry.id);
                        report.failed += 1;
                        self.events.publish(ServiceEvent::MutationFailed {
                            account_id: self.account_id,
                            mutation_id: entry.id,
                            message,
                        });
                        self.queue_refetch(self.threads_of(&entry.mutation));
                        if entry.mutation.is_label_edit() {
                            self.revert_label_edit(&entry.mutation);
                        }
                        self.after_failed(&entry.mutation);
                    }
                }
            }
            // Entries that got their early attempt are back on the clock.
            early.all_retried = false;
        }
        self.refresh_pending_count();
        Ok(())
    }

    /// [`Mutation::ModifyMessages`] with every message id replaced by the
    /// one the server uses after renumbering the mailbox (found by the
    /// cached message's `Message-ID`). `None` when any message cannot be
    /// found again: the entry then fails as `StaleTarget`, never silently.
    fn remap_renumbered(&self, mutation: &Mutation) -> Result<Option<Mutation>> {
        let Mutation::ModifyMessages { message_ids, delta } = mutation else {
            return Ok(None);
        };
        let mut remapped = Vec::with_capacity(message_ids.len());
        for id in message_ids {
            let Some(rfc822_id) = self
                .store
                .get_message(self.account_id, id)?
                .and_then(|m| m.rfc822_message_id)
            else {
                return Ok(None);
            };
            match self.backend.find_renumbered(id, &rfc822_id)? {
                Some(new_id) => remapped.push(new_id),
                None => return Ok(None),
            }
        }
        tracing::info!(account = %self.account_id, count = remapped.len(), "outbox change remapped after a UIDVALIDITY change");
        Ok(Some(Mutation::ModifyMessages {
            message_ids: remapped,
            delta: delta.clone(),
        }))
    }

    /// Thread ids a label mutation touches (for reconciliation).
    pub fn threads_of(&self, mutation: &Mutation) -> Vec<ThreadId> {
        let mut out: Vec<ThreadId> = mutation.thread_ids().to_vec();
        for id in mutation.message_ids() {
            if let Ok(Some(message)) = self.store.get_message(self.account_id, id)
                && !out.contains(&message.thread_id)
            {
                out.push(message.thread_id);
            }
        }
        out
    }

    fn replay(&self, mutation: &Mutation) -> Result<()> {
        let gone_is_fine = |result: Result<()>| match result {
            Err(Error::NotFound(_)) => Ok(()),
            other => other,
        };
        match mutation {
            Mutation::ModifyThreads { thread_ids, delta } => {
                let delta = self.remote_delta(delta);
                if delta.is_empty() {
                    return Ok(());
                }
                gone_is_fine(self.backend.modify_threads(thread_ids, &delta))
            }
            Mutation::ModifyMessages { message_ids, delta } => {
                let remote: Vec<MessageId> = message_ids
                    .iter()
                    .filter(|id| !id.is_local())
                    .cloned()
                    .collect();
                let delta = self.remote_delta(delta);
                if remote.is_empty() || delta.is_empty() {
                    return Ok(());
                }
                gone_is_fine(self.backend.modify_messages(&remote, &delta))
            }
            Mutation::TrashThreads { thread_ids } => {
                gone_is_fine(self.backend.trash_threads(thread_ids))
            }
            Mutation::UntrashThreads { thread_ids } => {
                gone_is_fine(self.backend.untrash_threads(thread_ids))
            }
            // An entry read before an earlier upload renamed its draft still
            // carries the local id; follow the rename.
            Mutation::SaveDraft { draft_id } => self.push_draft(&self.current_draft_id(draft_id)),
            Mutation::DeleteDraft { draft_id } => {
                let draft_id = self.current_draft_id(draft_id);
                if draft_id.is_local() {
                    Ok(()) // never reached the server
                } else {
                    self.backend.delete_draft(&draft_id)
                }
            }
            Mutation::SendDraft { draft_id, .. } => {
                self.send_draft(&self.current_draft_id(draft_id))
            }
            Mutation::CreateLabel { label_id, spec } => self.push_new_label(label_id, spec),
            Mutation::UpdateLabel { label_id, spec } => {
                let id = self.current_label_id(label_id);
                if id.is_local() {
                    return Ok(()); // its creation never reached the server
                }
                gone_is_fine(self.backend.update_label(&id, spec).map(|_| ()))
            }
            Mutation::DeleteLabel { label_id } => {
                let id = self.current_label_id(label_id);
                if id.is_local() {
                    return Ok(());
                }
                gone_is_fine(self.backend.delete_label(&id))
            }
            // Snooze and its end are label changes on the server: the
            // `Romail/Snoozed` label on or off, `INBOX` the other way. A
            // label that never reached the server is left out of the delta.
            Mutation::SnoozeThreads { thread_ids, .. }
            | Mutation::UnsnoozeThreads { thread_ids, .. } => {
                let delta = self.remote_delta(&mutation.label_delta().unwrap_or_default());
                if delta.is_empty() {
                    return Ok(());
                }
                gone_is_fine(self.backend.modify_threads(thread_ids, &delta))
            }
            // A scheduled send is an ordinary send whose time has come; the
            // same exactly-once rules apply.
            Mutation::SendScheduled { draft_id, .. } => {
                self.send_draft(&self.current_draft_id(draft_id))
            }
            Mutation::CreateFilter { filter_id, spec } => self.push_new_filter(filter_id, spec),
            Mutation::DeleteFilter { filter_id } => self.push_filter_delete(filter_id),
            Mutation::UpdateVacation { settings } => self.push_vacation(settings),
        }
    }

    /// The id a label has now (local ids are replaced once Gmail assigns one).
    fn current_label_id(&self, id: &LabelId) -> LabelId {
        self.label_aliases
            .lock()
            .get(&(self.account_id, id.clone()))
            .cloned()
            .unwrap_or_else(|| id.clone())
    }

    /// `delta` as the server can take it: renamed local label ids followed,
    /// and labels that never reached the server left out.
    fn remote_delta(&self, delta: &LabelDelta) -> LabelDelta {
        let map = |ids: &[LabelId]| -> Vec<LabelId> {
            let mut out: Vec<LabelId> = Vec::new();
            for id in ids {
                let id = self.current_label_id(id);
                if !id.is_local() && !out.contains(&id) {
                    out.push(id);
                }
            }
            out
        };
        LabelDelta {
            add: map(&delta.add),
            remove: map(&delta.remove),
        }
    }

    /// `labels.create` for a locally created label, then rename the local id
    /// to the one Gmail assigned everywhere (`MailStore::rebind_label`).
    fn push_new_label(&self, local_id: &LabelId, spec: &LabelSpec) -> Result<()> {
        if !local_id.is_local() {
            return Ok(()); // already created and rebound (replayed after a crash)
        }
        if self.store.get_label(self.account_id, local_id)?.is_none() {
            return Ok(()); // deleted again before it was ever uploaded
        }
        let remote = match self.backend.create_label(spec) {
            Ok(remote) => remote,
            // The name exists on the server (created elsewhere meanwhile, or
            // by an earlier attempt whose answer was lost): adopt that label.
            Err(Error::Http {
                status: 409,
                message,
            }) => self
                .backend
                .list_labels()?
                .into_iter()
                .find(|l| l.kind == LabelKind::User && label_names_match(&l.name, &spec.name))
                .ok_or(Error::Http {
                    status: 409,
                    message,
                })?,
            Err(e) => return Err(e),
        };
        let changes = self
            .store
            .rebind_label(self.account_id, local_id, &remote.id)?;
        self.label_aliases
            .lock()
            .insert((self.account_id, local_id.clone()), remote.id.clone());
        self.events.publish(ServiceEvent::LabelIdAssigned {
            account_id: self.account_id,
            local_id: local_id.clone(),
            label_id: remote.id.clone(),
        });
        if changes.threads_changed.is_empty() {
            self.events.publish(ServiceEvent::LabelsChanged {
                account_id: self.account_id,
            });
        } else {
            self.publish_changes(changes);
        }
        // A shared-label link may have been rewritten too.
        if self.store.list_shared_labels().is_ok_and(|shared| {
            shared
                .iter()
                .any(|s| s.links_label(self.account_id, &remote.id))
        }) {
            self.events
                .publish(ServiceEvent::SharedLabelsChanged { id: None });
        }
        Ok(())
    }

    /// The server refused a label edit for good: make the cache stop showing
    /// it. A label that was never created is removed; for the rest the
    /// server's label list is authoritative again (the failed entry is no
    /// longer overlaid) and threads of a label we wrongly removed are
    /// downloaded again. Best effort; the next sync finishes the job.
    fn revert_label_edit(&self, mutation: &Mutation) {
        match mutation {
            Mutation::CreateLabel { label_id, .. } => {
                if let Ok(changes) = self.store.delete_label(self.account_id, label_id) {
                    self.publish_changes(changes);
                }
            }
            Mutation::DeleteLabel { label_id } => {
                let id = self.current_label_id(label_id);
                if !id.is_local()
                    && let Ok(page) = self.backend.list_thread_ids(&ListThreadsRequest {
                        label_ids: vec![id],
                        max_results: 100,
                        include_spam_trash: true,
                        ..Default::default()
                    })
                {
                    self.queue_refetch(page.thread_ids);
                }
            }
            _ => {}
        }
        if let Err(e) = self.sync_labels() {
            tracing::debug!(error = %e, "label list not refreshed after a failed label edit");
        }
        self.events.publish(ServiceEvent::LabelsChanged {
            account_id: self.account_id,
        });
        self.events
            .publish(ServiceEvent::SharedLabelsChanged { id: None });
    }

    /// The id a draft has now (local ids are replaced once Gmail assigns one).
    fn current_draft_id(&self, id: &DraftId) -> DraftId {
        let aliases = self.aliases.lock();
        let mut current = id.clone();
        for _ in 0..4 {
            match aliases.get(&(self.account_id, current.clone())) {
                Some(next) => current = next.clone(),
                None => break,
            }
        }
        current
    }

    /// The `From` a draft goes out with: its chosen identity
    /// (`Draft::from`) when that is still one of the account's identities,
    /// else the account's default identity. `strict` (sending) refuses a
    /// chosen address the account can no longer send as instead of quietly
    /// sending from another one; uploads to Drafts are not strict.
    fn sender_for(&self, draft: &Draft, strict: bool) -> Result<(Address, Option<Address>)> {
        let account = self
            .store
            .get_account(self.account_id)?
            .ok_or_else(|| Error::not_found(format!("account {}", self.account_id)))?;
        let identities = self
            .store
            .list_identities(AccountScope::One(self.account_id))
            .unwrap_or_default();
        if let Some(chosen) = &draft.from {
            if let Some(identity) = identities
                .iter()
                .find(|i| i.email.eq_ignore_ascii_case(chosen.email.trim()))
            {
                let name = chosen
                    .name
                    .clone()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| identity.display_name(Some(&account)).to_owned());
                return Ok((
                    Address::new(name, identity.email.clone()),
                    draft.reply_to.clone(),
                ));
            }
            if strict {
                return Err(Error::Invalid(format!(
                    "{} is no longer an address {} can send as. Choose another From address.",
                    chosen.email, account.email
                )));
            }
            return Ok((chosen.clone(), draft.reply_to.clone()));
        }
        match identities.iter().find(|i| i.is_default) {
            Some(identity) => Ok((
                identity.from_address(Some(&account)),
                draft
                    .reply_to
                    .clone()
                    .or_else(|| identity.reply_to_address()),
            )),
            None => Ok((
                Address::new(account.display_name, account.email),
                draft.reply_to.clone(),
            )),
        }
    }

    /// Import the account's send-as addresses (Gmail API accounts): after
    /// the first successful sync of a run, then every few hours. Accounts
    /// without them (IMAP) are skipped silently.
    fn refresh_identities_if_due(&self) {
        const EVERY: Duration = Duration::from_secs(6 * 3600);
        if self
            .identities_refreshed
            .lock()
            .is_some_and(|at| at.elapsed() < EVERY)
        {
            return;
        }
        *self.identities_refreshed.lock() = Some(Instant::now());
        match self.refresh_identities() {
            Ok(_) => {}
            Err(e) if e.is_unavailable() => {}
            Err(e) => {
                tracing::debug!(error = %e, "send-as addresses not refreshed");
                // Try again in a later cycle.
                *self.identities_refreshed.lock() = None;
            }
        }
    }

    /// `users.settings.sendAs.list` into the store. Returns whether
    /// anything changed (and then publishes `AccountsChanged`).
    pub fn refresh_identities(&self) -> Result<bool> {
        let remote = self.backend.list_send_as()?;
        let changed = self
            .store
            .replace_remote_identities(self.account_id, &remote)?;
        if changed {
            self.events.publish(ServiceEvent::AccountsChanged);
        }
        Ok(changed)
    }

    /// Upload the draft's current content (`drafts.create` for a local id,
    /// `drafts.update` otherwise) and rebind the id Gmail assigned.
    fn push_draft(&self, draft_id: &DraftId) -> Result<()> {
        let Some(mut draft) = self.store.get_draft(self.account_id, draft_id)? else {
            return Ok(()); // discarded or already sent
        };
        if draft.is_blank() {
            return Ok(());
        }
        let (from, reply_to) = self.sender_for(&draft, false)?;
        // Every upload of one draft carries the same `Message-ID`, stored
        // before the first request leaves: when the answer to an upload is
        // lost (dropped connection, the app quitting) the retry lets the
        // backend recognise the copy the server already stored and replace
        // it, instead of leaving it behind as a second draft.
        for _ in 0..3 {
            if draft.upload_message_id.is_some() {
                break;
            }
            draft.upload_message_id = Some(new_upload_message_id(&from));
            match self.store.get_draft(self.account_id, &draft.id)? {
                Some(current) if current.updated_at == draft.updated_at => {
                    self.store.save_draft(&draft)?;
                }
                // Edited this instant: mark what is there now.
                Some(current) => draft = current,
                None => return Ok(()), // discarded
            }
        }
        if draft.is_blank() {
            return Ok(());
        }
        for _ in 0..3 {
            let mut upload: Draft = draft.clone();
            // The server's draft copy gets an id of its own (never the one
            // the message is sent under), so looking a sent message up by
            // `send_message_id` can never find a draft.
            upload.send_message_id = draft.upload_message_id.clone();
            let attachment_bytes: u64 = upload.attachments.iter().map(|a| a.size).sum();
            if attachment_bytes > DRAFT_UPLOAD_ATTACHMENT_LIMIT {
                upload.attachments.clear();
            }
            upload.reply_to = reply_to.clone();
            let raw = match build_rfc822(&upload, &from) {
                Ok(raw) => raw,
                // Half-typed recipients, a vanished attachment: nothing to
                // upload yet. The draft stays local; sending validates again.
                Err(Error::Invalid(reason)) => {
                    tracing::debug!(%reason, "draft not uploaded");
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            let thread = draft.thread_id.as_ref();
            let reference = if draft.id.is_local() {
                self.backend.create_draft(&raw, thread)?
            } else {
                match self.backend.update_draft(&draft.id, &raw, thread) {
                    Err(Error::NotFound(_)) => self.backend.create_draft(&raw, thread)?,
                    other => other?,
                }
            };
            if reference.id != draft.id {
                if self.store.get_draft(self.account_id, &draft.id)?.is_none() {
                    // Discarded while we were uploading: undo the upload.
                    let _ = self.backend.delete_draft(&reference.id);
                    return Ok(());
                }
                self.store
                    .rebind_draft(self.account_id, &draft.id, &reference.id)?;
                self.aliases
                    .lock()
                    .insert((self.account_id, draft.id.clone()), reference.id.clone());
                self.events.publish(ServiceEvent::DraftsChanged {
                    account_id: self.account_id,
                });
            }
            // Edited while we were uploading? Upload the newer content too.
            match self.store.get_draft(self.account_id, &reference.id)? {
                Some(mut latest) if latest.updated_at != draft.updated_at => {
                    if latest.upload_message_id.is_none() {
                        latest.upload_message_id = draft.upload_message_id.clone();
                    }
                    draft = latest;
                }
                _ => break,
            }
        }
        Ok(())
    }

    /// The message sent under `message_id`, if Gmail has it.
    fn find_sent(&self, message_id: &str) -> Result<Option<SentMessage>> {
        let page = self.backend.list_thread_ids(&ListThreadsRequest {
            query: Some(format!("rfc822msgid:{message_id}")),
            max_results: 10,
            include_spam_trash: true,
            ..Default::default()
        })?;
        if page.thread_ids.is_empty() {
            return Ok(None);
        }
        let wanted = message_id.trim_start_matches('<').trim_end_matches('>');
        let threads = self
            .backend
            .get_threads(&page.thread_ids, MessageFormat::Metadata)?;
        Ok(threads
            .into_iter()
            .flat_map(|thread| thread.messages)
            .map(|remote| remote.message)
            .find(|message| {
                !message.is_draft()
                    && message.rfc822_message_id.as_deref().is_some_and(|id| {
                        id.trim().trim_start_matches('<').trim_end_matches('>') == wanted
                    })
            })
            .map(|message| SentMessage {
                id: message.id,
                thread_id: message.thread_id,
                label_ids: message.label_ids,
            }))
    }

    /// Build and send the draft, then drop it and pull the sent thread.
    ///
    /// Sending is the one outbox step that must not simply be repeated: if
    /// the answer to `messages.send` is lost (timeout, dropped connection,
    /// the app quitting) the message may or may not have gone out. So the
    /// draft is given its `Message-ID` once, stored *before* the request
    /// leaves; an attempt that finds the id already there first asks Gmail
    /// whether a message with that id exists and, if so, only finishes the
    /// bookkeeping.
    fn send_draft(&self, draft_id: &DraftId) -> Result<()> {
        let mut tries = 0;
        let (draft, raw, already_sent) = loop {
            let Some(mut draft) = self.store.get_draft(self.account_id, draft_id)? else {
                return Ok(()); // discarded
            };
            let (from, reply_to) = self.sender_for(&draft, true)?;
            let attempted_before = draft.send_message_id.is_some();
            if !attempted_before {
                draft.send_message_id = Some(new_message_id(&from));
            }
            // Refuse what cannot be sent before leaving any mark.
            let mut outgoing = draft.clone();
            outgoing.reply_to = reply_to;
            let raw = build_rfc822(&outgoing, &from)?;
            if attempted_before {
                let found = match draft.send_message_id.as_deref() {
                    Some(id) => self.find_sent(id)?,
                    None => None,
                };
                break (draft, raw, found);
            }
            // Store the id, unless the draft changed under us (then start
            // over with what is there now).
            match self.store.get_draft(self.account_id, &draft.id)? {
                Some(current) if current.updated_at == draft.updated_at => {
                    self.store.save_draft(&draft)?;
                    break (draft, raw, None);
                }
                Some(_) if tries < 3 => tries += 1,
                Some(_) => {
                    return Err(Error::Internal(
                        "the draft kept changing while it was being sent".into(),
                    ));
                }
                None => return Ok(()), // discarded
            }
        };
        let sent = match already_sent {
            Some(sent) => {
                tracing::info!(account = %self.account_id, "message was already sent by an earlier attempt");
                sent
            }
            None => match self.backend.send_message(&raw, draft.thread_id.as_ref()) {
                // The conversation was deleted meanwhile: send as a new one.
                Err(Error::NotFound(_)) if draft.thread_id.is_some() => {
                    self.backend.send_message(&raw, None)?
                }
                // The answer was lost after the whole message left. Where
                // the server files sent mail itself (Gmail, Exchange) the
                // copy settles it; otherwise the user decides (never an
                // automatic second send).
                Err(Error::MaybeSent(text)) => {
                    let found = match draft.send_message_id.as_deref() {
                        Some(id) => self.find_sent(id).unwrap_or(None),
                        None => None,
                    };
                    match found {
                        Some(sent) => sent,
                        None => return Err(Error::MaybeSent(text)),
                    }
                }
                other => other?,
            },
        };
        if !draft.id.is_local()
            && let Err(e) = self.backend.delete_draft(&draft.id)
        {
            tracing::debug!(error = %e, "could not delete the server copy of a sent draft");
        }
        self.store.delete_draft(self.account_id, &draft.id)?;
        self.events.publish(ServiceEvent::MessageSent {
            account_id: self.account_id,
            draft_id: draft.id.clone(),
            message_id: sent.id.clone(),
        });
        self.events.publish(ServiceEvent::DraftsChanged {
            account_id: self.account_id,
        });
        // Show it under Sent right away; the next incremental sync would
        // bring it anyway, so failures here are not errors.
        if let Ok(threads) = self
            .backend
            .get_threads(std::slice::from_ref(&sent.thread_id), MessageFormat::Full)
        {
            let batch = RemoteBatch {
                threads,
                ..Default::default()
            };
            if let Ok(changes) = self.store.apply_remote_batch(self.account_id, &batch) {
                self.publish_changes(changes);
            }
        }
        Ok(())
    }

    /// The refresh token is dead: flag the account and tell the UI.
    pub fn mark_unauthenticated(&self) {
        if let Ok(Some(mut account)) = self.store.get_account(self.account_id)
            && account.authenticated
        {
            account.authenticated = false;
            let _ = self.store.update_account(&account);
            self.events.publish(ServiceEvent::AccountsChanged);
        }
        self.set_phase(SyncPhase::AuthRequired);
    }

    /// The thread key helper for callers that hold only ids.
    pub fn key(&self, thread_id: &ThreadId) -> ThreadKey {
        ThreadKey::new(self.account_id, thread_id.clone())
    }
}

/// `Error` is not `Clone`; rebuild the variants status reporting cares about.
/// A send that has not been tried yet and whose time has not come.
fn held_back(entry: &PendingMutation, now: Timestamp) -> bool {
    entry.attempts == 0 && entry.mutation.sends_at().is_some_and(|at| at > now)
}

fn clone_error(error: &Error) -> Error {
    match error {
        Error::Cancelled => Error::Cancelled,
        Error::Network(m) => Error::Network(m.clone()),
        Error::AuthRequired {
            account_id,
            message,
        } => Error::AuthRequired {
            account_id: *account_id,
            message: message.clone(),
        },
        Error::RateLimited { retry_after } => Error::RateLimited {
            retry_after: *retry_after,
        },
        Error::Http { status, message } => Error::Http {
            status: *status,
            message: message.clone(),
        },
        other => Error::Internal(other.to_string()),
    }
}

/// A sentence for the "could not ..." toast.
/// How the Outbox presents a failure (which button is primary).
fn failure_kind(error: &Error) -> FailureKind {
    match error {
        Error::MaybeSent(_) => FailureKind::MaybeSent,
        Error::StaleTarget(_) => FailureKind::StaleTarget,
        e if e.is_transient() => FailureKind::Transient,
        _ => FailureKind::Permanent,
    }
}

fn user_message(mutation: &Mutation, error: &Error) -> String {
    // Already a whole sentence for the user.
    if let Error::MaybeSent(text) = error {
        return text.clone();
    }
    let what = match mutation {
        Mutation::ModifyThreads { .. } | Mutation::ModifyMessages { .. } => "update labels",
        Mutation::TrashThreads { .. } => "move to Trash",
        Mutation::UntrashThreads { .. } => "restore from Trash",
        Mutation::SaveDraft { .. } => "save the draft to Gmail",
        Mutation::DeleteDraft { .. } => "delete the draft on Gmail",
        Mutation::SendDraft { .. } => "send the message",
        Mutation::CreateLabel { .. } => "create the label",
        Mutation::UpdateLabel { .. } => "update the label",
        Mutation::DeleteLabel { .. } => "delete the label",
        Mutation::SnoozeThreads { .. } => "snooze the conversation",
        Mutation::UnsnoozeThreads { .. } => "return the conversation to the Inbox",
        Mutation::SendScheduled { .. } => "send the scheduled message",
        Mutation::CreateFilter { .. } => "create the filter",
        Mutation::DeleteFilter { .. } => "delete the filter",
        Mutation::UpdateVacation { .. } => "update the vacation responder",
    };
    let why = match error {
        Error::Invalid(m) | Error::Config(m) => m.clone(),
        Error::StaleTarget(mailbox) => format!(
            "the server renumbered {mailbox} and the message could not be found there again"
        ),
        Error::Http { status, message } => format!("server said {status}: {message}"),
        other => other.to_string(),
    };
    format!("Could not {what}: {why}")
}

// ---------------------------------------------------------------------------
// Worker thread
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Wake {
    sync: bool,
    outbox: bool,
    stop: bool,
    finished: bool,
}

struct Signal {
    wake: Mutex<Wake>,
    cond: Condvar,
}

/// Owns the sync thread of one account.
pub struct SyncWorker {
    engine: Arc<SyncEngine>,
    signal: Arc<Signal>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SyncWorker {
    /// Start the thread with a fixed poll interval; the first cycle runs
    /// immediately.
    pub fn spawn(engine: Arc<SyncEngine>, poll_interval: Duration) -> Result<SyncWorker> {
        Self::spawn_paced(engine, Pacing::Fixed(poll_interval))
    }

    /// Start the thread; the first cycle runs immediately. A backend with
    /// push also gets its listening thread.
    pub fn spawn_paced(engine: Arc<SyncEngine>, pacing: Pacing) -> Result<SyncWorker> {
        let signal = Arc::new(Signal {
            wake: Mutex::new(Wake::default()),
            cond: Condvar::new(),
        });
        let thread_engine = engine.clone();
        let thread_signal = signal.clone();
        let handle = std::thread::Builder::new()
            .name(format!("rumomail-sync-{}", engine.account_id()))
            .spawn(move || {
                run_worker(&thread_engine, &thread_signal, &pacing);
                // Connections are given back; the backend reconnects on
                // demand if it is used again.
                thread_engine.backend.close();
                thread_signal.wake.lock().finished = true;
                thread_signal.cond.notify_all();
            })
            .map_err(|e| Error::Internal(format!("cannot start sync thread: {e}")))?;
        if engine.backend.capabilities().push {
            let push_engine = engine.clone();
            let push_signal = signal.clone();
            // Detached: it ends with the engine's cancel token, and may sit
            // in a network read until then.
            std::thread::Builder::new()
                .name(format!("rumomail-push-{}", engine.account_id()))
                .spawn(move || run_push(&push_engine, &push_signal))
                .map_err(|e| Error::Internal(format!("cannot start push thread: {e}")))?;
        }
        Ok(SyncWorker {
            engine,
            signal,
            handle: Some(handle),
        })
    }

    /// Re-evaluate the sleep (activity changed the polling pace) without
    /// forcing a cycle.
    pub fn nudge(&self) {
        self.signal.cond.notify_all();
    }

    pub fn engine(&self) -> &Arc<SyncEngine> {
        &self.engine
    }

    /// Run a full cycle as soon as possible.
    pub fn wake_sync(&self) {
        self.signal.wake.lock().sync = true;
        self.signal.cond.notify_all();
    }

    /// Push local changes as soon as possible (no download).
    pub fn wake_outbox(&self) {
        self.signal.wake.lock().outbox = true;
        self.signal.cond.notify_all();
    }

    pub fn is_finished(&self) -> bool {
        self.signal.wake.lock().finished
    }

    /// Ask the thread to stop without waiting.
    pub fn request_stop(&self) {
        self.engine.cancel_token().cancel();
        self.signal.wake.lock().stop = true;
        self.signal.cond.notify_all();
    }

    /// Stop and wait up to `timeout` for the current step to finish. A
    /// thread still inside a network call after that is left to exit on its
    /// own (it holds only `Arc`s).
    pub fn stop(mut self, timeout: Duration) {
        self.request_stop();
        let deadline = Instant::now() + timeout;
        let finished = {
            let mut wake = self.signal.wake.lock();
            while !wake.finished {
                if self.signal.cond.wait_until(&mut wake, deadline).timed_out() {
                    break;
                }
            }
            wake.finished
        };
        if let Some(handle) = self.handle.take()
            && finished
        {
            let _ = handle.join();
        }
    }
}

impl Drop for SyncWorker {
    fn drop(&mut self) {
        self.request_stop();
    }
}

/// How a worker decides when to poll next.
#[derive(Clone)]
pub enum Pacing {
    /// Always this long after a successful cycle (tests, simple setups).
    Fixed(Duration),
    /// `PollingPolicy::interval` of what the app is doing: frequent while
    /// the user is in the app, backing off to rare polls when idle.
    Adaptive {
        policy: rumomail_core::syncpolicy::PollingPolicy,
        activity: Arc<ActivityTracker>,
    },
}

impl Pacing {
    fn interval(&self, quiet_polls: u32, push: bool) -> Duration {
        match self {
            Pacing::Fixed(interval) => (*interval).max(Duration::from_millis(50)),
            // The server tells us about new mail; polling only reconciles.
            Pacing::Adaptive { policy, .. } if push => policy.push_reconcile(),
            Pacing::Adaptive { policy, activity } => policy.interval(activity.state(quiet_polls)),
        }
    }

    fn generation(&self) -> u64 {
        match self {
            Pacing::Fixed(_) => 0,
            Pacing::Adaptive { activity, .. } => activity.generation(),
        }
    }
}

/// The thread that sits in `MailBackend::wait_for_push` (IMAP IDLE) and
/// asks for a sync when the server announces a change. Ends when the
/// worker stops (the engine's cancel token).
fn run_push(engine: &SyncEngine, signal: &Signal) {
    let cancel = engine.cancel_token();
    let mut failures: u32 = 0;
    loop {
        if cancel.is_cancelled() || signal.wake.lock().stop {
            break;
        }
        // Listening (or connecting for the first time); a connection that
        // failed counts as down until a wait has succeeded again.
        if failures == 0 {
            engine.update_status(|s| s.push_connected = true);
        }
        match engine
            .backend
            .wait_for_push(Duration::from_secs(25 * 60), cancel)
        {
            Ok(push) => {
                failures = 0;
                engine.update_status(|s| s.push_connected = true);
                if push == rumomail_core::backend::PushSignal::Changed {
                    signal.wake.lock().sync = true;
                    signal.cond.notify_all();
                }
            }
            Err(Error::Cancelled) => break,
            Err(e) => {
                engine.update_status(|s| s.push_connected = false);
                if matches!(e, Error::Unsupported(_)) || e.needs_reauth() {
                    break; // polling carries on alone
                }
                let delay = backoff_delay(
                    failures,
                    engine.tuning.backoff_base,
                    engine.tuning.backoff_max,
                );
                failures = failures.saturating_add(1);
                tracing::debug!(account = %engine.account_id(), error = %e, ?delay, "push connection lost");
                // Sleep on the worker's condvar so a stop ends the wait.
                let mut wake = signal.wake.lock();
                if !wake.stop {
                    signal.cond.wait_for(&mut wake, delay);
                }
            }
        }
    }
    engine.update_status(|s| s.push_connected = false);
}

fn run_worker(engine: &SyncEngine, signal: &Signal, pacing: &Pacing) {
    let push = engine.backend.capabilities().push;
    let mut failures: u32 = 0;
    // Polls in a row that found nothing (the idle backoff).
    let mut quiet_polls: u32 = 0;
    let mut generation = pacing.generation();
    let mut last_sync = Instant::now();
    let mut next_sync = Instant::now();
    // When the next few pages of older mail are fetched, if any remain.
    let mut next_backfill: Option<Instant> = None;
    let backfill_pause = Duration::from_millis(engine.config.backfill_pause_ms);
    let mut want_sync = true;
    // The last pass was started only to wake a due snooze.
    let mut snooze_fired = false;
    loop {
        if signal.wake.lock().stop {
            break;
        }
        let now = Instant::now();
        let result = if want_sync || now >= next_sync {
            let result = engine.sync_cycle();
            if let Ok(outcome) = &result {
                failures = 0;
                quiet_polls = if outcome.changed {
                    0
                } else {
                    quiet_polls.saturating_add(1)
                };
                generation = pacing.generation();
                last_sync = Instant::now();
                let interval = pacing.interval(quiet_polls, push);
                next_sync = last_sync + interval;
                engine.set_next_poll(Some(Timestamp::now().plus(interval)));
                next_backfill = outcome
                    .backfill_pending
                    .then(|| Instant::now() + backfill_pause);
            }
            result.map(|_| ())
        } else if failures == 0 && next_backfill.is_some_and(|at| now >= at) {
            // Older mail only: no poll of the server's changes.
            let result = engine.backfill_once();
            next_backfill = match &result {
                Ok(true) => Some(Instant::now() + backfill_pause),
                _ => None,
            };
            result.map(|_| ())
        } else {
            engine.outbox_once().map(|_| ())
        };
        match result {
            Ok(()) => {}
            Err(Error::Cancelled) => break,
            Err(e) if e.needs_reauth() => {
                tracing::warn!(account = %engine.account_id(), "sync stopped: sign-in required");
                engine.mark_unauthenticated();
                return; // phase stays AuthRequired
            }
            Err(e) => {
                failures += 1;
                let delay = match &e {
                    Error::RateLimited {
                        retry_after: Some(after),
                    } => *after,
                    _ => backoff_delay(
                        failures - 1,
                        engine.tuning.backoff_base,
                        engine.tuning.backoff_max,
                    ),
                };
                tracing::debug!(account = %engine.account_id(), error = %e, ?delay, "sync cycle failed; backing off");
                next_sync = Instant::now() + delay;
                engine.set_next_poll(Some(Timestamp::now().plus(delay)));
                // The backfill resumes with the next successful cycle.
                next_backfill = None;
            }
        }

        // Sleep until the next poll, the next backfill step, the next due
        // outbox entry or snooze, or a wake-up.
        let mut wake = signal.wake.lock();
        loop {
            if wake.stop {
                drop(wake);
                engine.set_phase(SyncPhase::Stopped);
                return;
            }
            if wake.sync {
                wake.sync = false;
                wake.outbox = false;
                want_sync = true;
                break;
            }
            if wake.outbox {
                wake.outbox = false;
                want_sync = false;
                break;
            }
            // The user came back (or went on typing): poll at the pace of
            // an app in use from now on, counted from the last poll.
            if failures == 0 && pacing.generation() != generation {
                generation = pacing.generation();
                quiet_polls = 0;
                let interval = pacing.interval(quiet_polls, push);
                let sooner = last_sync + interval;
                if sooner < next_sync {
                    next_sync = sooner;
                    let remaining = sooner.saturating_duration_since(Instant::now());
                    engine.set_next_poll(Some(Timestamp::now().plus(remaining)));
                }
            }
            let now = Instant::now();
            if now >= next_sync {
                want_sync = true;
                break;
            }
            let mut wait = next_sync - now;
            if failures == 0
                && let Some(at) = next_backfill
            {
                if now >= at {
                    want_sync = false;
                    break;
                }
                wait = wait.min(at - now);
            }
            let (outbox_due, snooze_due) = parking_lot::MutexGuard::unlocked(&mut wake, || {
                (engine.next_outbox_due(), engine.next_snooze_due())
            });
            if wake.stop || wake.sync || wake.outbox {
                continue;
            }
            if let Some(due) = outbox_due {
                let until_due = due.since(Timestamp::now());
                if until_due.is_zero() && failures == 0 {
                    want_sync = false;
                    break;
                }
                // While backing off, do not spin on an entry that is "due".
                let floor = if failures > 0 {
                    Duration::from_millis(250)
                } else {
                    Duration::from_millis(5)
                };
                wait = wait.min(until_due.max(floor));
            }
            // A snoozed thread wakes on time, not at the next poll. (Waking
            // is local; it works offline too.)
            if let Some(due) = snooze_due {
                let until_due = due.since(Timestamp::now());
                if until_due.is_zero() && !snooze_fired {
                    snooze_fired = true;
                    want_sync = false;
                    break;
                }
                // Still due after a pass that should have woken it (the
                // store refused): try again, but do not spin.
                let floor = if until_due.is_zero() {
                    Duration::from_secs(1)
                } else {
                    Duration::from_millis(5)
                };
                wait = wait.min(until_due.max(floor));
            }
            signal.cond.wait_for(&mut wake, wait);
            snooze_fired = false;
        }
    }
    engine.set_phase(SyncPhase::Stopped);
}
