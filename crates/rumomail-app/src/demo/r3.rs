//! Round-3 behaviour of the in-memory provider: what the mail views' window
//! tests need and nothing more. Added by the mail-views owner (the file is
//! a child module of `demo.rs`, so it reaches the provider's private data).
//!
//! * snooze, unsnooze and mute, with the reserved labels (`Romail/Snoozed`,
//!   `Romail/Muted`) created on first use, wake times and the "back from
//!   snooze" position kept per thread, and the `Reserved` views;
//! * an outbox that tests fill ([`DemoProvider::inject_outbox`]) and the
//!   views retry or discard;
//! * unsubscribe (answers by the method the message offers and records the
//!   call) and block sender (a local rule; the demo has no server filters);
//! * scheduled sends that tests add ([`DemoProvider::inject_scheduled`]);
//! * contacts derived from the sample mail, and the per-contact view;
//! * a settable [`SyncStatus`] ([`DemoProvider::set_sync_status`]) for
//!   backfill and push indicators.
//!
//! No sync worker runs here: a snooze does not wake by itself
//! ([`DemoProvider::wake_due_snoozes`] does what the worker would).

use super::{Data, DemoProvider, DemoThread, changes_for, summarize};
use rumomail_core::backend::RemoteLabel;
use rumomail_core::contacts::{Contact, ContactQuery};
use rumomail_core::filters::BlockedSender;
use rumomail_core::labels::ReservedLabel;
use rumomail_core::model::ThreadLocal;
use rumomail_core::mutation::{
    ActionReceipt, LabelDelta, MailAction, Mutation, MutationState, PendingMutation,
};
use rumomail_core::query::{AccountScope, MailboxView};
use rumomail_core::service::{BlockOutcome, ScheduledSend};
use rumomail_core::snooze::{SnoozedThread, validate_wake_time};
use rumomail_core::store::ChangeSet;
use rumomail_core::unsubscribe::{UnsubscribeInfo, UnsubscribeMethod, UnsubscribeOutcome};
use rumomail_core::{
    AccountId, Error, Label, LabelId, LabelKind, MessageId, MutationId, Result, ServiceEvent,
    SyncPhase, SyncStatus, ThreadKey, Timestamp, system_labels,
};
use std::collections::HashMap;

/// Round-3 state next to the provider's mail.
#[derive(Default)]
pub(super) struct Extra {
    /// When each snoozed thread was snoozed (the wake time is in the
    /// thread's `ThreadLocal`).
    snoozed_at: HashMap<ThreadKey, Timestamp>,
    pub(super) outbox: Vec<PendingMutation>,
    blocked: Vec<BlockedSender>,
    /// VIP addresses (A18), normalised.
    vips: Vec<String>,
    status: HashMap<AccountId, SyncStatus>,
    /// Calls of `MailService::unsubscribe`, oldest first.
    unsubscribed: Vec<(ThreadKey, MessageId)>,
    /// Calls of `MailService::retry_mutation`, oldest first.
    retried: Vec<MutationId>,
}

impl DemoThread {
    /// Recompute the summary from the messages, keeping what only this Mac
    /// knows about the thread (snooze, mute).
    pub(super) fn resummarize(&mut self) {
        let local = std::mem::take(&mut self.summary.local);
        self.summary = summarize(self.summary.key.clone(), &self.messages);
        self.summary.local = local;
    }
}

fn reserved_id(which: ReservedLabel) -> LabelId {
    LabelId::new(match which {
        ReservedLabel::Snoozed => "Label_rumomail_snoozed",
        ReservedLabel::Muted => "Label_rumomail_muted",
    })
}

impl Data {
    /// The account's reserved label, created (hidden from the sidebar's
    /// label tree) on first use.
    fn ensure_reserved(&mut self, account: AccountId, which: ReservedLabel) -> LabelId {
        let id = reserved_id(which);
        let labels = self.labels.entry(account).or_default();
        if !labels.iter().any(|label| label.id == id) {
            labels.push(RemoteLabel {
                id: id.clone(),
                name: which.name().to_owned(),
                kind: LabelKind::User,
                color: None,
                show_in_sidebar: false,
            });
        }
        id
    }

    fn has_reserved(&self, account: AccountId, which: ReservedLabel) -> bool {
        let id = reserved_id(which);
        self.labels
            .get(&account)
            .is_some_and(|labels| labels.iter().any(|label| label.id == id))
    }

    /// `MailboxView::Reserved` and `MailboxView::Contact` membership.
    pub(super) fn matches_r3(&self, thread: &DemoThread, view: &MailboxView) -> bool {
        match view {
            MailboxView::Reserved(which) => {
                let id = reserved_id(*which);
                thread.summary.label_ids.contains(&id)
                    && super::thread_in_label(thread, system_labels::ALL_MAIL)
            }
            MailboxView::Contact(email) => {
                super::thread_in_label(thread, system_labels::ALL_MAIL)
                    && thread.messages.iter().any(|(message, _)| {
                        message.from.same_mailbox(email)
                            || message.to.iter().any(|a| a.same_mailbox(email))
                            || message.cc.iter().any(|a| a.same_mailbox(email))
                    })
            }
            // (A16) Waiting for a reply: the newest message is the account's
            // own and older than the cut-off. The demo uses the wall clock.
            MailboxView::Waiting { older_than_days } => {
                let account = thread.summary.key.account_id;
                let Some(own) = self.accounts.iter().find(|a| a.id == account) else {
                    return false;
                };
                let cutoff = rumomail_core::Timestamp::now().0
                    - i64::from(*older_than_days) * 24 * 60 * 60 * 1000;
                super::thread_in_label(thread, system_labels::ALL_MAIL)
                    && thread.messages.last().is_some_and(|(message, _)| {
                        message.from.same_mailbox(&own.email) && message.date.0 < cutoff
                    })
            }
            _ => false,
        }
    }

    pub(super) fn contacts(&self, scope: AccountScope) -> Vec<Contact> {
        // Every address of the user: the accounts and their identities.
        let own: Vec<&str> = self
            .accounts
            .iter()
            .map(|a| a.email.as_str())
            .chain(self.identities.iter().map(|i| i.email.as_str()))
            .collect();
        let mut by_email: HashMap<String, Contact> = HashMap::new();
        for thread in &self.threads {
            let account = thread.summary.key.account_id;
            if !scope.includes(account) || !super::thread_in_label(thread, system_labels::ALL_MAIL)
            {
                continue;
            }
            for (message, _) in &thread.messages {
                let from_me = own.iter().any(|me| message.from.same_mailbox(me));
                let mut note = |address: &rumomail_core::Address, sent: bool| {
                    if own.iter().any(|me| address.same_mailbox(me)) {
                        return;
                    }
                    let entry = by_email
                        .entry(address.email.to_ascii_lowercase())
                        .or_insert_with(|| Contact {
                            email: address.email.to_ascii_lowercase(),
                            name: None,
                            sent_count: 0,
                            received_count: 0,
                            last_seen: message.date,
                            accounts: Vec::new(),
                            vip: self.r3.vips.contains(&address.email.to_ascii_lowercase()),
                        });
                    if entry.name.is_none() {
                        entry.name = address.name.clone().filter(|n| !n.trim().is_empty());
                    }
                    if sent {
                        entry.sent_count += 1;
                    } else {
                        entry.received_count += 1;
                    }
                    entry.last_seen = entry.last_seen.max(message.date);
                    if !entry.accounts.contains(&account) {
                        entry.accounts.push(account);
                    }
                };
                if from_me {
                    for address in message.to.iter().chain(&message.cc) {
                        note(address, true);
                    }
                } else {
                    note(&message.from, false);
                }
            }
        }
        by_email.into_values().collect()
    }
}

impl DemoProvider {
    // ---- reads the store trait delegates to ----

    pub(super) fn r3_reserved_label(
        &self,
        account: AccountId,
        which: ReservedLabel,
    ) -> Option<Label> {
        let data = self.inner.data.lock();
        let id = reserved_id(which);
        data.labels
            .get(&account)?
            .iter()
            .find(|label| label.id == id)
            .map(|label| data.label_with_counts(account, label))
    }

    pub(super) fn r3_list_snoozes(&self, scope: AccountScope) -> Vec<SnoozedThread> {
        let data = self.inner.data.lock();
        let mut out: Vec<SnoozedThread> = data
            .threads
            .iter()
            .filter(|thread| scope.includes(thread.summary.key.account_id))
            .filter_map(|thread| {
                let wake_at = thread.summary.local.snoozed_until?;
                Some(SnoozedThread {
                    key: thread.summary.key.clone(),
                    wake_at,
                    snoozed_at: data
                        .r3
                        .snoozed_at
                        .get(&thread.summary.key)
                        .copied()
                        .unwrap_or(wake_at),
                })
            })
            .collect();
        out.sort_by_key(|snooze| snooze.wake_at);
        out
    }

    pub(super) fn r3_blocked(&self, scope: AccountScope) -> Vec<BlockedSender> {
        self.inner
            .data
            .lock()
            .r3
            .blocked
            .iter()
            .filter(|sender| scope.includes(sender.account_id))
            .cloned()
            .collect()
    }

    pub(super) fn r3_list_contacts(&self, query: &ContactQuery) -> Vec<Contact> {
        let now = Timestamp::now();
        let needle = query.filter.trim().to_lowercase();
        let mut contacts: Vec<Contact> = self
            .inner
            .data
            .lock()
            .contacts(query.scope)
            .into_iter()
            .filter(|contact| query.include_automated || !contact.is_automated())
            .filter(|contact| {
                needle.is_empty()
                    || contact.email.contains(&needle)
                    || contact.display().to_lowercase().contains(&needle)
            })
            .collect();
        contacts.sort_by(|a, b| {
            b.score(now)
                .cmp(&a.score(now))
                .then_with(|| a.email.cmp(&b.email))
        });
        contacts
            .into_iter()
            .skip(query.offset as usize)
            .take(query.limit.max(1) as usize)
            .collect()
    }

    pub(super) fn r3_get_contact(&self, scope: AccountScope, email: &str) -> Option<Contact> {
        let email = email.trim().to_ascii_lowercase();
        self.inner
            .data
            .lock()
            .contacts(scope)
            .into_iter()
            .find(|contact| contact.email == email)
    }

    pub(super) fn r3_sync_status(&self, account: AccountId) -> SyncStatus {
        let data = self.inner.data.lock();
        let mut status = data.r3.status.get(&account).cloned().unwrap_or(SyncStatus {
            phase: SyncPhase::Idle,
            ..SyncStatus::default()
        });
        let mine = data.r3.outbox.iter().filter(|e| e.account_id == account);
        status.failed_mutations = mine.clone().filter(|e| e.is_failed()).count() as u32;
        status.pending_mutations = mine.filter(|e| !e.is_failed()).count() as u32;
        status
    }

    // ---- snooze and mute ----

    /// `MailService::apply` for `Snooze`, `Unsnooze` and `SetMuted`.
    pub(super) fn apply_r3(&self, action: &MailAction) -> Result<ActionReceipt> {
        let now = Timestamp::now();
        if let MailAction::Snooze { wake_at, .. } = action {
            validate_wake_time(*wake_at, now)?;
        }
        let mut undo: Vec<MailAction> = Vec::new();
        let mut changes: Vec<ChangeSet> = Vec::new();
        let mut affected = 0;
        {
            let mut data = self.inner.data.lock();
            for key in action.threads() {
                let Some(before) = data.thread(key).map(|t| t.summary.clone()) else {
                    continue;
                };
                let account = key.account_id;
                let delta = match action {
                    MailAction::Snooze { wake_at, .. } => {
                        let label = data.ensure_reserved(account, ReservedLabel::Snoozed);
                        let delta = LabelDelta {
                            add: vec![label],
                            remove: vec![LabelId::new(system_labels::INBOX)],
                        };
                        undo.push(match before.local.snoozed_until {
                            Some(previous) => MailAction::Snooze {
                                threads: vec![key.clone()],
                                wake_at: previous,
                            },
                            None => MailAction::Unsnooze {
                                threads: vec![key.clone()],
                            },
                        });
                        if !before.in_inbox() && before.local.snoozed_until.is_none() {
                            // It was archived before: undo archives it again.
                            undo.push(MailAction::Archive {
                                threads: vec![key.clone()],
                            });
                        }
                        data.r3.snoozed_at.insert(key.clone(), now);
                        if let Some(thread) = data.thread_mut(key) {
                            thread.summary.local.snoozed_until = Some(*wake_at);
                            thread.summary.local.resurfaced_at = None;
                        }
                        delta
                    }
                    MailAction::Unsnooze { .. } => {
                        let label = reserved_id(ReservedLabel::Snoozed);
                        if !before.label_ids.contains(&label) {
                            continue;
                        }
                        if let Some(previous) = before.local.snoozed_until {
                            undo.push(MailAction::Snooze {
                                threads: vec![key.clone()],
                                wake_at: previous,
                            });
                        }
                        data.r3.snoozed_at.remove(key);
                        if let Some(thread) = data.thread_mut(key) {
                            thread.summary.local.snoozed_until = None;
                        }
                        LabelDelta {
                            add: vec![LabelId::new(system_labels::INBOX)],
                            remove: vec![label],
                        }
                    }
                    MailAction::SetMuted { muted, .. } => {
                        if before.local.muted == *muted {
                            continue;
                        }
                        undo.push(MailAction::SetMuted {
                            threads: vec![key.clone()],
                            muted: !muted,
                        });
                        if *muted && before.in_inbox() {
                            undo.push(MailAction::Unarchive {
                                threads: vec![key.clone()],
                            });
                        }
                        if let Some(thread) = data.thread_mut(key) {
                            thread.summary.local.muted = *muted;
                        }
                        if *muted {
                            let label = data.ensure_reserved(account, ReservedLabel::Muted);
                            LabelDelta {
                                add: vec![label],
                                remove: vec![LabelId::new(system_labels::INBOX)],
                            }
                        } else {
                            LabelDelta {
                                add: Vec::new(),
                                remove: vec![reserved_id(ReservedLabel::Muted)],
                            }
                        }
                    }
                    _ => return Err(Error::Invalid("not a snooze or mute action".into())),
                };
                data.apply_delta(key, &delta, None);
                affected += 1;
                match changes.iter_mut().find(|c| c.account_id == account) {
                    Some(change) => {
                        change.threads_changed.push(key.thread_id.clone());
                        for label in delta.add.iter().chain(&delta.remove) {
                            if !change.labels_changed.contains(label) {
                                change.labels_changed.push(label.clone());
                            }
                        }
                    }
                    None => changes.push(changes_for(account, vec![key.thread_id.clone()], &delta)),
                }
            }
            data.sort();
        }
        self.publish_changes(changes);
        Ok(ActionReceipt {
            description: action.describe().to_owned(),
            affected,
            undo,
        })
    }

    /// What the sync worker does when a snooze is due: back to the Inbox,
    /// sorted to the top. Returns the threads woken.
    pub fn wake_due_snoozes(&self, now: Timestamp) -> Vec<ThreadKey> {
        let mut woken: Vec<ThreadKey> = Vec::new();
        let mut changes: Vec<ChangeSet> = Vec::new();
        {
            let mut data = self.inner.data.lock();
            let due: Vec<ThreadKey> = data
                .threads
                .iter()
                .filter(|t| t.summary.local.snoozed_until.is_some_and(|at| at <= now))
                .map(|t| t.summary.key.clone())
                .collect();
            let delta = LabelDelta {
                add: vec![LabelId::new(system_labels::INBOX)],
                remove: vec![reserved_id(ReservedLabel::Snoozed)],
            };
            for key in due {
                data.r3.snoozed_at.remove(&key);
                if let Some(thread) = data.thread_mut(&key) {
                    thread.summary.local.snoozed_until = None;
                    thread.summary.local.resurfaced_at = Some(now);
                }
                data.apply_delta(&key, &delta, None);
                changes.push(changes_for(
                    key.account_id,
                    vec![key.thread_id.clone()],
                    &delta,
                ));
                woken.push(key);
            }
            data.sort();
        }
        for key in &woken {
            self.inner.bus.publish(ServiceEvent::SnoozeEnded {
                account_id: key.account_id,
                thread_ids: vec![key.thread_id.clone()],
            });
        }
        self.publish_changes(changes);
        woken
    }

    /// Whether the account has its reserved label yet (tests).
    pub fn has_reserved_label(&self, account: AccountId, which: ReservedLabel) -> bool {
        self.inner.data.lock().has_reserved(account, which)
    }

    // ---- outbox ----

    /// Put an entry in the outbox as the sync worker would leave it (a
    /// failure, a change waiting for its retry) and announce it.
    pub fn inject_outbox(&self, entry: PendingMutation) {
        let account_id = entry.account_id;
        self.inner.data.lock().r3.outbox.push(entry);
        self.inner
            .bus
            .publish(ServiceEvent::OutboxChanged { account_id });
        self.inner.bus.publish(ServiceEvent::SyncStatusChanged {
            account_id,
            status: self.r3_sync_status(account_id),
        });
    }

    /// The ids `MailService::retry_mutation` was called with, oldest first.
    pub fn retried_mutations(&self) -> Vec<MutationId> {
        self.inner.data.lock().r3.retried.clone()
    }

    fn outbox_changed(&self, accounts: &[AccountId]) {
        for account_id in accounts {
            self.inner.bus.publish(ServiceEvent::OutboxChanged {
                account_id: *account_id,
            });
            self.inner.bus.publish(ServiceEvent::SyncStatusChanged {
                account_id: *account_id,
                status: self.r3_sync_status(*account_id),
            });
        }
    }

    /// `MailService::retry_mutation`: the demo's "server" accepts the retry
    /// at once, so the entry leaves the outbox.
    pub(super) fn r3_retry(&self, id: MutationId) -> bool {
        let account = {
            let mut data = self.inner.data.lock();
            let Some(ix) = data.r3.outbox.iter().position(|e| e.id == id) else {
                return false;
            };
            data.r3.retried.push(id);
            data.r3.outbox.remove(ix).account_id
        };
        self.outbox_changed(&[account]);
        true
    }

    pub(super) fn r3_retry_all(&self, scope: AccountScope) -> u32 {
        let (count, accounts) = {
            let mut data = self.inner.data.lock();
            let failed: Vec<(MutationId, AccountId)> = data
                .r3
                .outbox
                .iter()
                .filter(|e| e.state == MutationState::Failed && scope.includes(e.account_id))
                .map(|e| (e.id, e.account_id))
                .collect();
            data.r3
                .outbox
                .retain(|e| !failed.iter().any(|(id, _)| *id == e.id));
            data.r3.retried.extend(failed.iter().map(|(id, _)| *id));
            let mut accounts: Vec<AccountId> = failed.iter().map(|(_, a)| *a).collect();
            accounts.dedup();
            (failed.len() as u32, accounts)
        };
        self.outbox_changed(&accounts);
        count
    }

    /// The store's `cancel_mutation` for injected entries.
    pub(super) fn r3_cancel(&self, id: MutationId) -> bool {
        let account = {
            let mut data = self.inner.data.lock();
            let Some(ix) = data.r3.outbox.iter().position(|e| e.id == id) else {
                return false;
            };
            let entry = data.r3.outbox.remove(ix);
            entry.account_id
        };
        self.outbox_changed(&[account]);
        true
    }

    // ---- scheduled sends ----

    /// Hold `draft` for sending at `send_at` (what `schedule_send` leaves
    /// behind): the draft is stored and an outbox entry carries the time.
    pub fn inject_scheduled(
        &self,
        draft: &rumomail_core::Draft,
        send_at: Timestamp,
    ) -> ScheduledSend {
        use rumomail_core::store::MailStore as _;
        let _ = self.save_draft(draft);
        let scheduled = ScheduledSend {
            account_id: draft.account_id,
            draft_id: draft.id.clone(),
            mutation_id: MutationId(self.inner.next_id()),
            send_at,
        };
        self.inject_outbox(PendingMutation {
            id: scheduled.mutation_id,
            account_id: draft.account_id,
            mutation: Mutation::SendScheduled {
                draft_id: draft.id.clone(),
                send_at,
            },
            state: MutationState::Pending,
            created_at: Timestamp::now(),
            attempts: 0,
            next_attempt_at: send_at,
            last_error: None,
            failure: None,
        });
        scheduled
    }

    pub(super) fn r3_cancel_scheduled(
        &self,
        account: AccountId,
        draft: &rumomail_core::DraftId,
    ) -> bool {
        let found = {
            let mut data = self.inner.data.lock();
            let before = data.r3.outbox.len();
            data.r3.outbox.retain(|entry| {
                !(entry.account_id == account
                    && matches!(&entry.mutation,
                        Mutation::SendScheduled { draft_id, .. } if draft_id == draft))
            });
            data.r3.outbox.len() != before
        };
        if found {
            self.outbox_changed(&[account]);
        }
        found
    }

    // ---- unsubscribe, block ----

    /// Give the newest message of `key` a `List-Unsubscribe` offer.
    pub fn set_unsubscribe(&self, key: &ThreadKey, info: UnsubscribeInfo) {
        let mut data = self.inner.data.lock();
        if let Some(thread) = data.thread_mut(key)
            && let Some((message, _)) = thread.messages.last_mut()
        {
            message.unsubscribe = Some(info);
        }
    }

    /// Calls of `MailService::unsubscribe`, oldest first.
    pub fn unsubscribe_calls(&self) -> Vec<(ThreadKey, MessageId)> {
        self.inner.data.lock().r3.unsubscribed.clone()
    }

    pub(super) fn r3_unsubscribe(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
    ) -> Result<UnsubscribeOutcome> {
        let mut data = self.inner.data.lock();
        let method = data
            .thread(thread)
            .and_then(|t| t.messages.iter().find(|(m, _)| &m.id == message))
            .and_then(|(m, _)| m.unsubscribe.as_ref())
            .and_then(UnsubscribeInfo::method)
            .ok_or_else(|| Error::Invalid("This message offers no way to unsubscribe.".into()))?;
        data.r3.unsubscribed.push((thread.clone(), message.clone()));
        Ok(match method {
            UnsubscribeMethod::OneClick { .. } => UnsubscribeOutcome::Requested,
            UnsubscribeMethod::Mail { .. } => UnsubscribeOutcome::MailQueued,
            UnsubscribeMethod::OpenPage { url } => UnsubscribeOutcome::OpenPage { url },
        })
    }

    pub(super) fn r3_block(&self, account: AccountId, email: &str) -> Result<BlockOutcome> {
        let sender = BlockedSender::new(account, email, Timestamp::now())?;
        {
            let mut data = self.inner.data.lock();
            if !data
                .r3
                .blocked
                .iter()
                .any(|b| b.account_id == account && b.email == sender.email)
            {
                data.r3.blocked.push(sender.clone());
            }
        }
        self.inner.bus.publish(ServiceEvent::MailSettingsChanged {
            account_id: account,
        });
        Ok(BlockOutcome {
            sender,
            // The in-memory provider has no server-side filters.
            server_filter: false,
        })
    }

    pub(super) fn r3_is_blocked(&self, account: AccountId, email: &str) -> bool {
        let email = email.trim().to_ascii_lowercase();
        self.inner
            .data
            .lock()
            .r3
            .blocked
            .iter()
            .any(|b| b.account_id == account && b.email == email)
    }

    // ---- VIPs (A18) ----

    pub(super) fn r3_vips(&self) -> Vec<String> {
        let mut vips = self.inner.data.lock().r3.vips.clone();
        vips.sort();
        vips
    }

    pub(super) fn r3_set_vip(&self, email: &str, vip: bool) -> Result<bool> {
        let email = rumomail_core::contacts::normalize_email(email);
        if email.is_empty() {
            return Err(Error::Invalid("a VIP needs an address".into()));
        }
        let mut data = self.inner.data.lock();
        let vips = &mut data.r3.vips;
        let known = vips.contains(&email);
        Ok(match (known, vip) {
            (false, true) => {
                vips.push(email);
                true
            }
            (true, false) => {
                vips.retain(|v| *v != email);
                true
            }
            _ => false,
        })
    }

    pub(super) fn r3_unblock(&self, account: AccountId, email: &str) -> bool {
        let email = email.trim().to_ascii_lowercase();
        let removed = {
            let mut data = self.inner.data.lock();
            let before = data.r3.blocked.len();
            data.r3
                .blocked
                .retain(|b| !(b.account_id == account && b.email == email));
            data.r3.blocked.len() != before
        };
        if removed {
            self.inner.bus.publish(ServiceEvent::MailSettingsChanged {
                account_id: account,
            });
        }
        removed
    }

    // ---- sync status ----

    /// What `sync_status` answers for `account` from now on, announced like
    /// the worker would (backfill progress, push state, errors).
    pub fn set_sync_status(&self, account: AccountId, status: SyncStatus) {
        self.inner
            .data
            .lock()
            .r3
            .status
            .insert(account, status.clone());
        self.inner.bus.publish(ServiceEvent::SyncStatusChanged {
            account_id: account,
            status: SyncStatus {
                ..self.r3_sync_status(account)
            },
        });
        let _ = status;
    }
}

/// `ThreadLocal` of a thread (tests).
impl DemoProvider {
    pub fn thread_local(&self, key: &ThreadKey) -> Option<ThreadLocal> {
        self.inner
            .data
            .lock()
            .thread(key)
            .map(|thread| thread.summary.local.clone())
    }
}
