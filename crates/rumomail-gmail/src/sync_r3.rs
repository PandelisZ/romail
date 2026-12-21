//! Round-3 engine work: the progressive backfill, snooze wake-ups, quiet
//! handling of muted threads and blocked senders, replay of filter and
//! vacation mutations, and the activity tracker behind adaptive polling.

use super::SyncEngine;
use parking_lot::Mutex;
use rumomail_core::backend::{ListThreadsRequest, MessageFormat};
use rumomail_core::filters::{FilterSpec, VacationSettings};
use rumomail_core::ids::FilterId;
use rumomail_core::labels::ReservedLabel;
use rumomail_core::mutation::{LabelDelta, Mutation, MutationState};
use rumomail_core::query::AccountScope;
use rumomail_core::store::{ChangeSet, RemoteBatch};
use rumomail_core::syncpolicy::{
    ActivityEvent, ActivityState, BackfillPhase, BackfillPolicy, BackfillProgress, BackfillState,
    backfill_policy_key,
};
use rumomail_core::system_labels;
use rumomail_core::{
    Error, LabelId, MessageId, Result, ServiceEvent, SyncPhase, ThreadId, ThreadKey, Timestamp,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// What one sync cycle found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CycleOutcome {
    /// The server had changes (or the mailbox was downloaded): the polling
    /// backoff starts over.
    pub changed: bool,
    /// The backfill has more pages to fetch; the worker comes back after
    /// `SyncConfig::backfill_pause_ms` instead of the polling interval.
    pub backfill_pending: bool,
}

/// What the app is doing, as told through `MailService::note_activity`.
/// Shared by the service and every worker; the inputs of
/// `PollingPolicy::interval`.
#[derive(Default)]
pub struct ActivityTracker {
    state: Mutex<(bool, Option<Instant>)>,
    /// Bumped by every event that should restart the idle backoff.
    generation: AtomicU64,
}

impl ActivityTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an event. Cheap; called from the UI's event path. Returns
    /// whether the polling pace may have changed (a worker asleep on the
    /// old pace should look again); steady typing answers `false`.
    pub fn note(&self, event: ActivityEvent) -> bool {
        let mut state = self.state.lock();
        let stale = state
            .1
            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(5));
        let pace_changed = match event {
            ActivityEvent::Focused => {
                state.0 = true;
                state.1 = Some(Instant::now());
                true
            }
            ActivityEvent::Unfocused => {
                state.0 = false;
                false
            }
            ActivityEvent::UserInput => {
                state.1 = Some(Instant::now());
                stale
            }
            ActivityEvent::Woke | ActivityEvent::NetworkChanged => true,
        };
        drop(state);
        if pace_changed {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        pace_changed
    }

    /// Changes whenever activity was noted that restarts the idle backoff.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// The policy's inputs as of now.
    pub fn state(&self, quiet_polls: u32) -> ActivityState {
        let state = self.state.lock();
        ActivityState {
            focused: state.0,
            since_input: state.1.map(|at| at.elapsed()),
            quiet_polls,
        }
    }
}

/// Settings key remembering the policy the cache was last shaped to, so a
/// narrower policy is noticed (and the cache pruned) even if it was chosen
/// while the worker was not running.
pub fn applied_policy_key(account: rumomail_core::AccountId) -> String {
    format!("sync.backfill.applied.{}", account.0)
}

/// Whether going from `old` to `new` can leave cached mail outside the
/// policy.
fn is_narrower(old: BackfillPolicy, new: BackfillPolicy) -> bool {
    match (old.normalized(), new.normalized()) {
        (_, BackfillPolicy::Everything) => false,
        (BackfillPolicy::Months(a), BackfillPolicy::Months(b)) => b < a,
        (BackfillPolicy::Conversations(a), BackfillPolicy::Conversations(b)) => b < a,
        _ => true,
    }
}

impl SyncEngine {
    // ----- policy ----------------------------------------------------------------

    /// Notice a changed policy; prune the cache when it got narrower. Runs
    /// on the worker.
    fn apply_policy_change(&self) -> Result<()> {
        let policy = self.backfill_policy();
        let key = applied_policy_key(self.account_id);
        let applied = self
            .store
            .get_setting(&key)?
            .and_then(|json| serde_json::from_str::<BackfillPolicy>(&json).ok());
        if applied == Some(policy) {
            return Ok(());
        }
        if let Some(old) = applied
            && is_narrower(old, policy)
        {
            let paused = self.store.sync_state(self.account_id)?.backfill.paused;
            let changes = self
                .store
                .prune_mailbox(self.account_id, policy, Timestamp::now())?;
            // The walk's bookkeeping starts over; the user's pause does not.
            let mut state = self.store.sync_state(self.account_id)?;
            if state.backfill.paused != paused {
                state.backfill.paused = paused;
                self.store.set_sync_state(self.account_id, &state)?;
            }
            tracing::info!(account = %self.account_id, "cache pruned to the narrower backfill policy");
            self.publish_changes(changes);
        }
        let json = serde_json::to_string(&policy).map_err(Error::internal)?;
        self.store.set_setting(&key, &json)
    }

    /// Pause or resume the backfill (persisted in `SyncState::backfill`).
    pub fn set_backfill_paused(&self, paused: bool) -> Result<()> {
        *self.pause_wish.lock() = Some(paused);
        let mut state = self.store.sync_state(self.account_id)?;
        if state.backfill.paused != paused {
            state.backfill.paused = paused;
            self.store.set_sync_state(self.account_id, &state)?;
        }
        self.refresh_backfill_status();
        Ok(())
    }

    /// Download filters and vacation settings again in the next cycle.
    pub fn reload_settings_soon(&self) {
        self.settings_loaded.store(false, Ordering::SeqCst);
    }

    /// The account's "how much mail to keep": its own setting, else the
    /// configured default.
    pub fn backfill_policy(&self) -> BackfillPolicy {
        self.own_policy()
            .unwrap_or(self.config.backfill)
            .normalized()
    }

    fn own_policy(&self) -> Option<BackfillPolicy> {
        self.store
            .get_setting(&backfill_policy_key(self.account_id))
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str::<BackfillPolicy>(&json).ok())
    }

    /// Conversations the initial sync downloads before the account counts
    /// as usable.
    pub(super) fn initial_limit(&self) -> u64 {
        let mut limit = match self.config.initial_sync_threads {
            0 => u64::MAX,
            n => u64::from(n),
        };
        if let Some(cap) = self.backfill_policy().max_conversations() {
            limit = limit.min(cap);
        }
        limit
    }

    fn policy_satisfied(&self, state: &BackfillState, now: Timestamp) -> bool {
        self.backfill_policy().satisfied_by(state, now)
    }

    /// Date of the oldest of these conversations, as cached.
    pub(super) fn oldest_of(&self, ids: &[ThreadId]) -> Option<Timestamp> {
        let keys: Vec<ThreadKey> = ids.iter().map(|id| self.key(id)).collect();
        self.store
            .get_thread_summaries(&keys)
            .ok()?
            .iter()
            .map(|s| s.last_date)
            .min()
    }

    // ----- backfill ---------------------------------------------------------------

    /// Progress as the status bar shows it.
    fn backfill_progress(&self, state: &BackfillState, initial_done: bool) -> BackfillProgress {
        if !initial_done {
            return BackfillProgress::default();
        }
        let now = Timestamp::now();
        let mut progress = BackfillProgress::from_state(state, self.backfill_policy(), now);
        if !state.complete && self.policy_satisfied(state, now) {
            progress.phase = BackfillPhase::Done;
        }
        progress
    }

    /// Publish the backfill part of the status from what is stored.
    pub fn refresh_backfill_status(&self) {
        if let Ok(mut state) = self.store.sync_state(self.account_id) {
            // A cycle that read the state before the user paused may have
            // written the old flag back.
            if let Some(paused) = *self.pause_wish.lock()
                && state.backfill.paused != paused
            {
                state.backfill.paused = paused;
                let _ = self.store.set_sync_state(self.account_id, &state);
            }
            let progress = self.backfill_progress(&state.backfill, state.initial_sync_done);
            self.update_status(|s| s.backfill = progress);
        }
    }

    /// Download up to `backfill_pages_per_cycle` pages of older mail.
    /// Returns whether more remains (the worker then comes back after
    /// `backfill_pause_ms`).
    ///
    /// * Newest first: the walk continues the initial sync's `threads.list`
    ///   paging towards older mail.
    /// * Resumable: each page's conversations and the new resume point are
    ///   one store transaction (`RemoteBatch::backfill`), so a crash or quit
    ///   between pages loses nothing and repeats nothing.
    /// * Bounded by the policy: a "newest N" policy never lists more than
    ///   N; a "last N months" policy stops at the first page that reaches
    ///   the cut-off and does not keep the conversations beyond it.
    /// * Quiet: nothing here is announced as new mail.
    ///
    /// New mail arriving meanwhile comes through the incremental sync as
    /// always. It shifts the server's pages, so a conversation may be listed
    /// twice (skipped: it is cached) but none is missed; a conversation that
    /// gets a new message jumps to the top and is completed by the
    /// incremental sync.
    pub fn backfill_step(&self) -> Result<bool> {
        let state = self.store.sync_state(self.account_id)?;
        if !state.initial_sync_done {
            return Ok(false);
        }
        self.apply_policy_change()?;
        let state = self.store.sync_state(self.account_id)?;
        let mut backfill = state.backfill.clone();
        if let Some(paused) = *self.pause_wish.lock() {
            backfill.paused = paused;
        }
        let policy = self.backfill_policy();
        let mut pending = !backfill.complete
            && !backfill.paused
            && !self.policy_satisfied(&backfill, Timestamp::now());
        if !pending {
            let progress = self.backfill_progress(&backfill, true);
            self.update_status(|s| s.backfill = progress);
            return Ok(false);
        }
        self.set_phase(SyncPhase::Backfill);
        let page_size = u64::from(self.config.page_size.clamp(1, 500));
        let pages = self.config.backfill_pages_per_cycle.max(1);
        for _ in 0..pages {
            self.cancel.check()?;
            let now = Timestamp::now();
            // A walk without a position starts from the newest mail (after
            // the cache was pruned, or when the server forgot the token).
            if backfill.page_token.is_none() {
                backfill.threads_synced = 0;
                backfill.oldest_synced = None;
            }
            let mut want = page_size;
            if let Some(cap) = policy.max_conversations() {
                want = want.min(cap.saturating_sub(backfill.threads_synced));
            }
            if want == 0 {
                break;
            }
            let listing = self.backend.list_thread_ids(&ListThreadsRequest {
                label_ids: Vec::new(),
                query: None,
                page_token: backfill.page_token.clone(),
                max_results: want as u32,
                include_spam_trash: true,
            });
            let page = match listing {
                Ok(page) => page,
                // The server no longer accepts the saved page token: walk
                // again from the top (cached conversations are skipped).
                Err(Error::Http { status: 400, .. }) if backfill.page_token.is_some() => {
                    tracing::info!(account = %self.account_id, "backfill page token rejected; restarting the walk");
                    backfill.page_token = None;
                    let batch = RemoteBatch {
                        backfill: Some(backfill.clone()),
                        ..Default::default()
                    };
                    self.store.apply_remote_batch(self.account_id, &batch)?;
                    return Ok(true);
                }
                Err(e) => return Err(e),
            };
            if page.result_size_estimate > 0 && backfill.estimated_total == 0 {
                backfill.estimated_total = page.result_size_estimate;
            }
            // Only what the cache does not hold is downloaded.
            let keys: Vec<ThreadKey> = page.thread_ids.iter().map(|id| self.key(id)).collect();
            let cached = self.store.get_thread_summaries(&keys)?;
            let have: HashSet<&ThreadId> = cached.iter().map(|s| &s.key.thread_id).collect();
            let wanted: Vec<ThreadId> = page
                .thread_ids
                .iter()
                .filter(|id| !have.contains(id))
                .cloned()
                .collect();
            let mut oldest: Option<Timestamp> = cached.iter().map(|s| s.last_date).min();
            let mut threads = if wanted.is_empty() {
                Vec::new()
            } else {
                self.backend.get_threads(&wanted, MessageFormat::Metadata)?
            };
            for thread in &threads {
                if let Some(date) = thread.messages.iter().map(|m| m.message.date).max() {
                    oldest = Some(oldest.map_or(date, |o| o.min(date)));
                }
            }
            // Conversations beyond a date cut-off are outside the policy.
            if let Some(cutoff) = policy.cutoff(now) {
                threads.retain(|thread| {
                    thread
                        .messages
                        .iter()
                        .map(|m| m.message.date)
                        .max()
                        .is_none_or(|date| date >= cutoff)
                });
            }
            backfill.threads_synced += page.thread_ids.len() as u64;
            if let Some(date) = oldest {
                backfill.oldest_synced = Some(backfill.oldest_synced.map_or(date, |o| o.min(date)));
            }
            backfill.page_token = page.next_page_token;
            backfill.complete = backfill.page_token.is_none() || page.thread_ids.is_empty();
            // Never clobber a pause the user set while this page was fetched.
            backfill.paused = (*self.pause_wish.lock()).unwrap_or(
                self.store
                    .sync_state(self.account_id)
                    .map(|s| s.backfill.paused)
                    .unwrap_or(backfill.paused),
            );
            let batch = RemoteBatch {
                threads,
                backfill: Some(backfill.clone()),
                ..Default::default()
            };
            let mut changes = self.store.apply_remote_batch(self.account_id, &batch)?;
            // Old mail is not new mail.
            changes.messages_added.clear();
            self.publish_changes(changes);
            let progress = self.backfill_progress(&backfill, true);
            self.update_status(|s| s.backfill = progress);
            pending = !backfill.complete
                && !backfill.paused
                && !self.policy_satisfied(&backfill, Timestamp::now());
            if !pending {
                break;
            }
        }
        Ok(pending)
    }

    // ----- snooze -------------------------------------------------------------------

    /// When the next snoozed thread of this account wakes.
    pub fn next_snooze_due(&self) -> Option<Timestamp> {
        self.store
            .list_snoozes(AccountScope::One(self.account_id))
            .ok()?
            .iter()
            .map(|s| s.wake_at)
            .min()
    }

    /// Bring back threads whose wake time has passed: `−Romail/Snoozed
    /// +INBOX` through the outbox, sorted to the top, and `SnoozeEnded`.
    /// Overdue snoozes (the app was not running) wake at the next start.
    /// Best effort: a store without snooze support simply has none.
    pub(super) fn wake_due_snoozes(&self) {
        let now = Timestamp::now();
        let due = match self.store.due_snoozes(self.account_id, now, 200) {
            Ok(due) if !due.is_empty() => due,
            _ => return,
        };
        let label_id = self
            .store
            .reserved_label(self.account_id, ReservedLabel::Snoozed)
            .ok()
            .flatten()
            .map(|label| label.id)
            // No label (deleted elsewhere): nothing to remove on the server;
            // a local id is left out of the remote delta.
            .unwrap_or_else(|| LabelId::new("local:rumomail-snoozed"));
        let thread_ids: Vec<ThreadId> = due.into_iter().map(|s| s.key.thread_id).collect();
        let mutation = Mutation::UnsnoozeThreads {
            thread_ids: thread_ids.clone(),
            label_id,
            resurfaced_at: Some(now),
        };
        match self
            .store
            .apply_local_mutation(self.account_id, &mutation, now)
        {
            Ok(result) => {
                self.publish_changes(result.changes);
                self.events.publish(ServiceEvent::SnoozeEnded {
                    account_id: self.account_id,
                    thread_ids,
                });
            }
            Err(e) => tracing::warn!(error = %e, "could not wake snoozed threads"),
        }
    }

    // ----- muted threads and blocked senders -------------------------------------------

    /// Deal quietly with new mail the user asked not to see: mail from a
    /// blocked sender goes to Trash, mail in a muted thread skips the Inbox.
    /// Both go through the outbox like any other change. Returns the
    /// messages that are still to be announced.
    pub(super) fn screen_new_mail(&self, new_mail: Vec<MessageId>) -> Vec<MessageId> {
        if new_mail.is_empty() {
            return new_mail;
        }
        let muted_label = self
            .store
            .reserved_label(self.account_id, ReservedLabel::Muted)
            .ok()
            .flatten()
            .map(|label| label.id);
        let mut announce = Vec::new();
        let mut changes = ChangeSet::empty(self.account_id);
        let now = Timestamp::now();
        for id in new_mail {
            let Ok(Some(message)) = self.store.get_message(self.account_id, &id) else {
                continue;
            };
            let blocked = self
                .store
                .is_sender_blocked(self.account_id, &message.from.email)
                .unwrap_or(false);
            let summary = self
                .store
                .get_thread_summaries(&[self.key(&message.thread_id)])
                .ok()
                .and_then(|mut rows| rows.pop());
            let mutation = if blocked {
                // Alone in its conversation: the whole conversation goes
                // (`threads.trash`); otherwise only this message.
                Some(match &summary {
                    Some(s) if s.message_count <= 1 => Mutation::TrashThreads {
                        thread_ids: vec![message.thread_id.clone()],
                    },
                    _ => Mutation::ModifyMessages {
                        message_ids: vec![id.clone()],
                        delta: LabelDelta::new(&[system_labels::TRASH], &[system_labels::INBOX]),
                    },
                })
            } else {
                match (&muted_label, &summary) {
                    (Some(label), Some(s)) if s.label_ids.contains(label) => {
                        Some(Mutation::ModifyThreads {
                            thread_ids: vec![message.thread_id.clone()],
                            delta: LabelDelta {
                                add: vec![label.clone()],
                                remove: vec![LabelId::new(system_labels::INBOX)],
                            },
                        })
                    }
                    _ => None,
                }
            };
            match mutation {
                None => announce.push(id),
                Some(mutation) => {
                    match self
                        .store
                        .apply_local_mutation(self.account_id, &mutation, now)
                    {
                        Ok(result) => changes.merge(result.changes),
                        Err(e) => {
                            tracing::warn!(error = %e, "could not file unwanted mail");
                            announce.push(id);
                        }
                    }
                }
            }
        }
        self.publish_changes(changes);
        announce
    }

    // ----- filters and the vacation responder --------------------------------------------

    fn current_filter_id(&self, id: &FilterId) -> FilterId {
        self.filter_aliases
            .lock()
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.clone())
    }

    fn settings_changed(&self) {
        self.events.publish(ServiceEvent::MailSettingsChanged {
            account_id: self.account_id,
        });
    }

    /// `settings.filters.create` for a locally created filter, then rename
    /// the local id to Gmail's everywhere.
    pub(super) fn push_new_filter(&self, local_id: &FilterId, spec: &FilterSpec) -> Result<()> {
        if !local_id.is_local() {
            return Ok(()); // created and rebound already (replayed after a crash)
        }
        let exists = self
            .store
            .list_filters(self.account_id)?
            .iter()
            .any(|f| f.id == *local_id);
        if !exists {
            return Ok(()); // deleted again before it was uploaded
        }
        // Labels the filter applies may have been created in the same
        // offline session: use the ids Gmail gave them.
        let mut spec = spec.clone();
        for id in spec
            .action
            .add_label_ids
            .iter_mut()
            .chain(spec.action.remove_label_ids.iter_mut())
        {
            *id = self.current_label_id(id);
        }
        if spec
            .action
            .add_label_ids
            .iter()
            .chain(&spec.action.remove_label_ids)
            .any(LabelId::is_local)
        {
            return Err(Error::Invalid(
                "the filter uses a label that could not be created".into(),
            ));
        }
        let remote = self.backend.create_filter(&spec)?;
        self.store
            .rebind_filter(self.account_id, local_id, &remote.id)?;
        self.filter_aliases
            .lock()
            .insert(local_id.clone(), remote.id);
        self.settings_changed();
        Ok(())
    }

    pub(super) fn push_filter_delete(&self, id: &FilterId) -> Result<()> {
        let id = self.current_filter_id(id);
        if id.is_local() {
            return Ok(()); // never reached the server
        }
        self.backend.delete_filter(&id)
    }

    /// `settings.updateVacation`. Of several queued updates only the newest
    /// is sent; the earlier ones complete without a request.
    pub(super) fn push_vacation(&self, settings: &VacationSettings) -> Result<()> {
        let newest = self
            .store
            .list_mutations(AccountScope::One(self.account_id))?
            .into_iter()
            .filter(|m| m.state == MutationState::Pending)
            .filter_map(|m| match m.mutation {
                Mutation::UpdateVacation { settings } => Some(settings),
                _ => None,
            })
            .next_back();
        if newest.as_ref().is_some_and(|latest| latest != settings) {
            return Ok(());
        }
        let stored = self.backend.set_vacation(settings)?;
        if stored != *settings {
            // The server normalised something: show what it keeps.
            self.store.put_vacation(self.account_id, &stored)?;
            self.settings_changed();
        }
        Ok(())
    }

    /// Download filters and the vacation responder into the store. Returns
    /// whether anything changed. `Error::Unsupported` / `MissingScope` when
    /// the account has no such settings.
    pub fn refresh_settings(&self) -> Result<bool> {
        let filters = self.backend.list_filters()?;
        let vacation = self.backend.get_vacation()?;
        let mut changed = self.store.replace_filters(self.account_id, &filters)?;
        // A queued update is newer than what the server has.
        let pending_update = self
            .store
            .list_mutations(AccountScope::One(self.account_id))?
            .iter()
            .any(|m| {
                m.state == MutationState::Pending
                    && matches!(m.mutation, Mutation::UpdateVacation { .. })
            });
        if !pending_update && self.store.vacation(self.account_id)?.as_ref() != Some(&vacation) {
            self.store.put_vacation(self.account_id, &vacation)?;
            changed = true;
        }
        if changed {
            self.settings_changed();
        }
        Ok(changed)
    }

    /// Once per run, after a successful sync: bring filters and vacation
    /// settings into the cache so Settings opens with them. Accounts without
    /// such settings (IMAP, missing scope) are skipped silently.
    pub(super) fn load_settings_once(&self) {
        if self.settings_loaded.swap(true, Ordering::SeqCst) {
            return;
        }
        let capabilities = self.backend.capabilities();
        if !capabilities.server_filters && !capabilities.vacation_responder {
            return;
        }
        match self.refresh_settings() {
            Ok(_) => {}
            Err(e) if e.is_unavailable() => {
                self.events.publish(ServiceEvent::CapabilitiesChanged {
                    account_id: self.account_id,
                });
            }
            Err(e) => {
                // Try again in the next cycle of a later run; not worth
                // failing a sync over.
                tracing::debug!(error = %e, "mail settings not loaded");
                self.settings_loaded.store(false, Ordering::SeqCst);
            }
        }
    }

    /// The server refused a settings change for good: make the cache show
    /// the server's truth again (the failed entry is no longer overlaid).
    pub(super) fn after_failed(&self, mutation: &Mutation) {
        if matches!(
            mutation,
            Mutation::CreateFilter { .. }
                | Mutation::DeleteFilter { .. }
                | Mutation::UpdateVacation { .. }
        ) {
            if let Err(e) = self.refresh_settings() {
                tracing::debug!(error = %e, "mail settings not refreshed after a failed change");
            }
            self.settings_changed();
        }
    }
}
