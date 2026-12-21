//! Round-3 service operations: snooze and mute, scheduled send, backfill
//! policy, adaptive polling inputs, filters and the vacation responder,
//! blocked senders, unsubscribe, re-authorisation, and the other connection
//! kinds (through their registered `BackendProvider`).

use super::{GmailService, Inner, new_local_draft_id};
use crate::oauth::SCOPE_GMAIL_SETTINGS;
use crate::unsubscribe::one_click_post;
use rumomail_core::account::{
    AccessTokenSource, BackendProvider, Capabilities, Connection, ConnectionKind, ConnectionReport,
    ConnectionRequest,
};
use rumomail_core::backend::MailBackend;
use rumomail_core::filters::{BlockedSender, Filter, FilterSpec, VacationSettings};
use rumomail_core::ids::FilterId;
use rumomail_core::labels::ReservedLabel;
use rumomail_core::mutation::{ActionReceipt, LabelDelta, MailAction, Mutation};
use rumomail_core::query::AccountScope;
use rumomail_core::service::{
    BlockOutcome, ConnectionOutcome, MailService, SendReceipt, validate_send_time,
};
use rumomail_core::snooze::validate_wake_time;
use rumomail_core::store::ChangeSet;
use rumomail_core::syncpolicy::{ActivityEvent, BackfillPolicy, backfill_policy_key};
use rumomail_core::system_labels;
use rumomail_core::unsubscribe::{UnsubscribeMethod, UnsubscribeOutcome};
use rumomail_core::{
    Account, AccountId, Address, CancelToken, Draft, DraftId, Error, LabelId, MessageId,
    NewAccount, Result, ServiceEvent, ThreadId, ThreadKey, ThreadSummary, Timestamp,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

fn new_local_filter_id() -> FilterId {
    FilterId::new(format!(
        "{}{}",
        rumomail_core::ids::LOCAL_ID_PREFIX,
        uuid::Uuid::new_v4()
    ))
}

fn group_by_account(keys: &[ThreadKey]) -> BTreeMap<AccountId, Vec<ThreadKey>> {
    let mut by_account: BTreeMap<AccountId, Vec<ThreadKey>> = BTreeMap::new();
    for key in keys {
        let keys = by_account.entry(key.account_id).or_default();
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    by_account
}

fn keys(rows: &[&ThreadSummary]) -> Vec<ThreadKey> {
    rows.iter().map(|s| s.key.clone()).collect()
}

fn ids(rows: &[&ThreadSummary]) -> Vec<ThreadId> {
    rows.iter().map(|s| s.key.thread_id.clone()).collect()
}

fn in_inbox(summary: &ThreadSummary) -> bool {
    summary
        .label_ids
        .iter()
        .any(|l| l.as_str() == system_labels::INBOX)
}

/// OAuth access tokens for `AUTHENTICATE XOAUTH2`, from the same token store
/// and OAuth client the Gmail API accounts use.
pub struct OAuthTokenSource {
    // Weak: the provider holding this source is itself owned by the service.
    inner: std::sync::Weak<Inner>,
}

impl AccessTokenSource for OAuthTokenSource {
    fn access_token(&self, email: &str) -> Result<String> {
        let email = email.trim().to_ascii_lowercase();
        let inner = self
            .inner
            .upgrade()
            .ok_or_else(|| Error::Internal("the mail service has shut down".into()))?;
        crate::client::TokenManager::new(email, inner.tokens.clone(), inner.oauth.read().clone())
            .access_token()
    }
}

impl GmailService {
    /// The token source to hand to the IMAP provider for accounts that
    /// authenticate with `XOAUTH2`.
    pub fn access_token_source(&self) -> Arc<dyn AccessTokenSource> {
        Arc::new(OAuthTokenSource {
            inner: Arc::downgrade(&self.inner),
        })
    }

    /// Test seam: let one-click unsubscribe requests go to `http://` on the
    /// loopback interface (the mock server has no TLS). Everything else
    /// about the request stays as in production. Never enabled by the app.
    #[doc(hidden)]
    pub fn allow_loopback_unsubscribe(&self, allow: bool) {
        self.inner
            .unsubscribe_loopback_http
            .store(allow, Ordering::SeqCst);
    }
}

impl Inner {
    // ----- backends of every connection kind ----------------------------------------

    pub(super) fn provider(&self, kind: ConnectionKind) -> Result<Arc<dyn BackendProvider>> {
        self.providers
            .lock()
            .iter()
            .find(|p| p.kind() == kind)
            .cloned()
            .ok_or_else(|| Error::unsupported(kind.title()))
    }

    /// The backend of an account: the Gmail API client, or whatever the
    /// account's provider opens (IMAP).
    pub(super) fn backend(&self, account: AccountId) -> Result<Arc<dyn MailBackend>> {
        let record = self.account(account)?;
        if record.connection.kind() == ConnectionKind::GmailApi {
            let client: Arc<dyn MailBackend> = self.client(account)?;
            return Ok(client);
        }
        if let Some(backend) = self.backends.lock().get(&account) {
            return Ok(backend.clone());
        }
        let backend = self.provider(record.connection.kind())?.open(&record)?;
        Ok(self
            .backends
            .lock()
            .entry(account)
            .or_insert(backend)
            .clone())
    }

    /// Forget the cached backend (credentials or settings changed).
    pub(super) fn drop_backend(&self, account: AccountId) {
        if let Some(backend) = self.backends.lock().remove(&account) {
            backend.close();
        }
    }

    pub(super) fn capabilities(&self, account: AccountId) -> Result<Capabilities> {
        let record = self.account(account)?;
        match record.connection.kind() {
            ConnectionKind::GmailApi => match self.client(account) {
                Ok(client) => Ok(client.scoped_capabilities()),
                Err(_) => Ok(Capabilities::of(&record.connection)),
            },
            kind => Ok(match self.provider(kind) {
                Ok(provider) => provider.capabilities(&record),
                Err(_) => Capabilities::of(&record.connection),
            }),
        }
    }

    /// `Ok` when the account has Gmail's settings API; otherwise the error
    /// the contract asks for.
    fn require_settings(&self, account: AccountId, vacation: bool) -> Result<()> {
        let capabilities = self.capabilities(account)?;
        if capabilities.needs_reauthorization {
            return Err(Error::MissingScope(SCOPE_GMAIL_SETTINGS.to_owned()));
        }
        let (has, what) = if vacation {
            (capabilities.vacation_responder, "vacation responder")
        } else {
            (capabilities.server_filters, "server-side filters")
        };
        if has {
            Ok(())
        } else {
            Err(Error::unsupported(what))
        }
    }

    fn settings_changed(&self, account: AccountId) {
        self.publish(ServiceEvent::MailSettingsChanged {
            account_id: account,
        });
    }

    fn outbox_changed(&self, account: AccountId) {
        self.publish(ServiceEvent::OutboxChanged {
            account_id: account,
        });
    }

    // ----- IMAP / SMTP accounts ---------------------------------------------------------

    pub(super) fn test_connection_op(
        &self,
        test_id: u64,
        request: &ConnectionRequest,
        cancel: &CancelToken,
    ) -> Result<ConnectionReport> {
        request.validate()?;
        let provider = self.provider(ConnectionKind::ImapSmtp)?;
        let events = self.events.clone();
        let report = provider.test_connection(request, cancel, &mut |stage| {
            events.publish(ServiceEvent::ConnectionTestProgress { test_id, stage });
        });
        self.publish(ServiceEvent::ConnectionTestFinished {
            test_id,
            report: report.clone(),
        });
        Ok(report)
    }

    /// Test, then store the credential and create or update the account.
    /// `only` restricts the operation to that existing account.
    pub(super) fn connect_account_op(
        &self,
        only: Option<AccountId>,
        test_id: u64,
        request: &ConnectionRequest,
        cancel: &CancelToken,
    ) -> Result<ConnectionOutcome> {
        request.validate()?;
        let email = request.email.trim().to_ascii_lowercase();
        let existing = match only {
            Some(id) => {
                let account = self.account(id)?;
                if !account.email.eq_ignore_ascii_case(&email) {
                    return Err(Error::Invalid(
                        "The address cannot be changed; add it as a new account instead.".into(),
                    ));
                }
                Some(account)
            }
            None => self.store.find_account_by_email(&email)?,
        };
        if let Some(account) = &existing
            && account.connection.kind() != ConnectionKind::ImapSmtp
        {
            return Err(Error::Invalid(format!(
                "{} is already connected through the Gmail API. Remove that account first.",
                account.email
            )));
        }
        let report = self.test_connection_op(test_id, request, cancel)?;
        if !report.ok() {
            return Ok(ConnectionOutcome {
                report,
                account: None,
            });
        }
        cancel.check()?;
        let provider = self.provider(ConnectionKind::ImapSmtp)?;
        provider.store_credentials(request)?;
        let connection = Connection::ImapSmtp {
            settings: request.settings.clone(),
        };
        let account = match existing {
            Some(mut account) => {
                self.stop_worker(account.id);
                self.drop_backend(account.id);
                account.connection = connection;
                account.authenticated = true;
                self.store.update_account(&account)?;
                account
            }
            None => {
                let display_name = match request.display_name.trim() {
                    "" => super::name_from_email(&email),
                    name => name.to_owned(),
                };
                self.store.insert_account(&NewAccount {
                    email,
                    display_name,
                    connection,
                })?
            }
        };
        if self.started.load(Ordering::SeqCst) {
            self.start_worker(account.id)?;
        }
        self.publish(ServiceEvent::AccountsChanged);
        self.publish(ServiceEvent::CapabilitiesChanged {
            account_id: account.id,
        });
        Ok(ConnectionOutcome {
            report,
            account: Some(account),
        })
    }

    /// Provider-side clean-up when an account is removed.
    pub(super) fn forget_account(&self, record: &Account) {
        self.drop_backend(record.id);
        if record.connection.kind() != ConnectionKind::GmailApi
            && let Ok(provider) = self.provider(record.connection.kind())
            && let Err(e) = provider.forget(record)
        {
            tracing::warn!(error = %e, "could not delete the account's stored credential");
        }
        let _ = self.store.delete_setting(&backfill_policy_key(record.id));
        let _ = self
            .store
            .delete_setting(&crate::sync::applied_policy_key(record.id));
    }

    // ----- activity (adaptive polling) -----------------------------------------------------

    pub(super) fn note_activity_op(&self, event: ActivityEvent) {
        let pace_changed = self.activity.note(event);
        let workers = self.workers.lock();
        for worker in workers.values() {
            if event.syncs_now() {
                worker.wake_sync();
            } else if pace_changed {
                worker.nudge();
            }
        }
    }

    // ----- backfill ---------------------------------------------------------------------------

    pub(super) fn set_backfill_policy_op(
        &self,
        account: AccountId,
        policy: BackfillPolicy,
    ) -> Result<()> {
        self.account(account)?;
        let policy = policy.normalized();
        let json = serde_json::to_string(&policy).map_err(Error::internal)?;
        self.store
            .set_setting(&backfill_policy_key(account), &json)?;
        // The worker applies it: resumes the walk, or prunes the cache when
        // the policy got narrower (never on the caller's thread).
        if let Some(worker) = self.workers.lock().get(&account) {
            worker.engine().refresh_backfill_status();
            worker.wake_sync();
        }
        Ok(())
    }

    pub(super) fn set_backfill_paused_op(&self, account: AccountId, paused: bool) -> Result<()> {
        self.account(account)?;
        let engine = self.engine(account)?;
        engine.set_backfill_paused(paused)?;
        if !paused && let Some(worker) = self.workers.lock().get(&account) {
            worker.wake_sync();
        }
        Ok(())
    }

    // ----- snooze and mute -----------------------------------------------------------------------

    pub(super) fn apply_reserved(&self, action: &MailAction) -> Result<ActionReceipt> {
        let now = Timestamp::now();
        if let MailAction::Snooze { wake_at, .. } = action {
            validate_wake_time(*wake_at, now)?;
        }
        let mut receipt = Inner::empty_receipt(action);
        for (account, thread_keys) in group_by_account(action.threads()) {
            let summaries = self.store.get_thread_summaries(&thread_keys)?;
            if summaries.is_empty() {
                continue;
            }
            let which = match action {
                MailAction::SetMuted { .. } => ReservedLabel::Muted,
                _ => ReservedLabel::Snoozed,
            };
            // Taking something off needs no label to exist.
            let removing = matches!(
                action,
                MailAction::Unsnooze { .. } | MailAction::SetMuted { muted: false, .. }
            );
            let label = if removing {
                match self.store.reserved_label(account, which)? {
                    Some(label) => label.id,
                    None => continue,
                }
            } else {
                self.reserved_label_id(account, which)?
            };
            let has = |s: &ThreadSummary| s.label_ids.contains(&label);
            let mut mutations: Vec<Mutation> = Vec::new();
            match action {
                MailAction::Snooze { wake_at, .. } => {
                    let all: Vec<&ThreadSummary> = summaries.iter().collect();
                    mutations.push(Mutation::SnoozeThreads {
                        thread_ids: ids(&all),
                        label_id: label.clone(),
                        wake_at: *wake_at,
                    });
                    receipt.affected += all.len();
                    // Undo: back to how each thread was.
                    let fresh: Vec<&ThreadSummary> = summaries.iter().filter(|s| !has(s)).collect();
                    if !fresh.is_empty() {
                        receipt.undo.push(MailAction::Unsnooze {
                            threads: keys(&fresh),
                        });
                        let archived: Vec<&ThreadSummary> =
                            fresh.iter().copied().filter(|s| !in_inbox(s)).collect();
                        if !archived.is_empty() {
                            receipt.undo.push(MailAction::Archive {
                                threads: keys(&archived),
                            });
                        }
                    }
                    let mut earlier: BTreeMap<Timestamp, Vec<ThreadKey>> = BTreeMap::new();
                    for summary in summaries.iter().filter(|s| has(s)) {
                        if let Some(until) = summary.local.snoozed_until {
                            earlier.entry(until).or_default().push(summary.key.clone());
                        }
                    }
                    for (until, threads) in earlier {
                        receipt.undo.push(MailAction::Snooze {
                            threads,
                            wake_at: until,
                        });
                    }
                }
                MailAction::Unsnooze { .. } => {
                    let snoozed: Vec<&ThreadSummary> =
                        summaries.iter().filter(|s| has(s)).collect();
                    if snoozed.is_empty() {
                        continue;
                    }
                    mutations.push(Mutation::UnsnoozeThreads {
                        thread_ids: ids(&snoozed),
                        label_id: label.clone(),
                        resurfaced_at: None,
                    });
                    receipt.affected += snoozed.len();
                    let mut earlier: BTreeMap<Timestamp, Vec<ThreadKey>> = BTreeMap::new();
                    for summary in &snoozed {
                        if let Some(until) = summary.local.snoozed_until.filter(|t| *t > now) {
                            earlier.entry(until).or_default().push(summary.key.clone());
                        }
                    }
                    for (until, threads) in earlier {
                        receipt.undo.push(MailAction::Snooze {
                            threads,
                            wake_at: until,
                        });
                    }
                }
                MailAction::SetMuted { muted: true, .. } => {
                    let targets: Vec<&ThreadSummary> =
                        summaries.iter().filter(|s| !has(s)).collect();
                    if targets.is_empty() {
                        continue;
                    }
                    mutations.push(Mutation::ModifyThreads {
                        thread_ids: ids(&targets),
                        delta: LabelDelta {
                            add: vec![label.clone()],
                            remove: vec![LabelId::new(system_labels::INBOX)],
                        },
                    });
                    receipt.affected += targets.len();
                    receipt.undo.push(MailAction::SetMuted {
                        threads: keys(&targets),
                        muted: false,
                    });
                    let were_in_inbox: Vec<&ThreadSummary> =
                        targets.iter().copied().filter(|s| in_inbox(s)).collect();
                    if !were_in_inbox.is_empty() {
                        receipt.undo.push(MailAction::ModifyLabels {
                            threads: keys(&were_in_inbox),
                            delta: LabelDelta {
                                add: vec![LabelId::new(system_labels::INBOX)],
                                remove: Vec::new(),
                            },
                        });
                    }
                }
                MailAction::SetMuted { muted: false, .. } => {
                    let targets: Vec<&ThreadSummary> =
                        summaries.iter().filter(|s| has(s)).collect();
                    if targets.is_empty() {
                        continue;
                    }
                    mutations.push(Mutation::ModifyThreads {
                        thread_ids: ids(&targets),
                        delta: LabelDelta {
                            add: Vec::new(),
                            remove: vec![label.clone()],
                        },
                    });
                    receipt.affected += targets.len();
                    receipt.undo.push(MailAction::SetMuted {
                        threads: keys(&targets),
                        muted: true,
                    });
                }
                _ => {}
            }
            let mut changes = ChangeSet::empty(account);
            for mutation in &mutations {
                let result = self.store.apply_local_mutation(account, mutation, now)?;
                changes.merge(result.changes);
            }
            if !mutations.is_empty() {
                self.publish_changes(changes);
                self.outbox_changed(account);
                self.wake_outbox(account);
            }
        }
        Ok(receipt)
    }

    // ----- scheduled send ------------------------------------------------------------------------

    /// Pending or failed scheduled sends of a draft.
    fn scheduled_entries(
        &self,
        account: AccountId,
        draft: &DraftId,
    ) -> Result<Vec<rumomail_core::mutation::PendingMutation>> {
        Ok(self
            .store
            .list_mutations(AccountScope::One(account))?
            .into_iter()
            .filter(|entry| {
                matches!(&entry.mutation, Mutation::SendScheduled { draft_id, .. } if draft_id == draft)
            })
            .collect())
    }

    fn queue_scheduled(
        &self,
        account: AccountId,
        draft: &DraftId,
        send_at: Timestamp,
    ) -> Result<SendReceipt> {
        let result = self.store.apply_local_mutation(
            account,
            &Mutation::SendScheduled {
                draft_id: draft.clone(),
                send_at,
            },
            send_at,
        )?;
        Ok(SendReceipt {
            account_id: account,
            draft_id: draft.clone(),
            mutation_id: result.mutation_id,
            sends_at: send_at,
        })
    }

    fn scheduling_changed(&self, account: AccountId) {
        self.publish(ServiceEvent::DraftsChanged {
            account_id: account,
        });
        self.outbox_changed(account);
        // The worker's sleep is bounded by the next due entry.
        self.wake_outbox(account);
    }

    pub(super) fn schedule_send_op(
        &self,
        draft: &Draft,
        send_at: Timestamp,
    ) -> Result<SendReceipt> {
        let account = draft.account_id;
        validate_send_time(send_at, Timestamp::now())?;
        self.check_sendable(draft)?;
        // Serialised with the worker's send step, like undo-send.
        let _gate = self.send_gate.lock();
        let mut draft = draft.clone();
        draft.id = self.resolve_draft_id(account, &draft.id);
        draft.updated_at = Timestamp::now();
        draft.send_message_id = self.send_marker_for(&draft)?;
        draft.upload_message_id = self.upload_marker_for(&draft)?;
        self.store.save_draft(&draft)?;
        let receipt = self.queue_scheduled(account, &draft.id, send_at)?;
        // The new time replaces any earlier send of this draft.
        for entry in self.store.list_mutations(AccountScope::One(account))? {
            if entry.id != receipt.mutation_id
                && entry.mutation.is_send()
                && entry.mutation.draft_id() == Some(&draft.id)
            {
                self.store.cancel_mutation(entry.id)?;
            }
        }
        self.scheduling_changed(account);
        Ok(receipt)
    }

    pub(super) fn cancel_scheduled_send_op(
        &self,
        account: AccountId,
        draft: &DraftId,
    ) -> Result<bool> {
        let _gate = self.send_gate.lock();
        let draft = self.resolve_draft_id(account, draft);
        let mut cancelled = false;
        for entry in self.scheduled_entries(account, &draft)? {
            cancelled |= self.store.cancel_mutation(entry.id)?;
        }
        if cancelled {
            self.scheduling_changed(account);
        }
        Ok(cancelled)
    }

    pub(super) fn reschedule_send_op(
        &self,
        account: AccountId,
        draft: &DraftId,
        send_at: Timestamp,
    ) -> Result<SendReceipt> {
        validate_send_time(send_at, Timestamp::now())?;
        // Under the send gate the worker cannot send between the two steps.
        let _gate = self.send_gate.lock();
        let draft = self.resolve_draft_id(account, draft);
        let existing = self.scheduled_entries(account, &draft)?;
        if existing.is_empty() || self.store.get_draft(account, &draft)?.is_none() {
            return Err(Error::not_found("a scheduled send for this draft"));
        }
        // New entry first: a crash in between leaves the message scheduled
        // (twice at worst, and the second finds its draft gone).
        let receipt = self.queue_scheduled(account, &draft, send_at)?;
        for entry in existing {
            self.store.cancel_mutation(entry.id)?;
        }
        self.scheduling_changed(account);
        Ok(receipt)
    }

    // ----- filters and the vacation responder ------------------------------------------------------

    pub(super) fn refresh_mail_settings_op(&self, account: AccountId) -> Result<()> {
        self.require_settings(account, false)?;
        let result = self.engine(account)?.refresh_settings();
        if matches!(result, Err(Error::MissingScope(_))) {
            // Learnt from the server's refusal: the grant is an old one.
            self.publish(ServiceEvent::CapabilitiesChanged {
                account_id: account,
            });
        }
        result.map(|_| ())
    }

    pub(super) fn create_filter_op(&self, account: AccountId, spec: &FilterSpec) -> Result<Filter> {
        self.require_settings(account, false)?;
        spec.validate()?;
        let id = new_local_filter_id();
        self.store.apply_local_mutation(
            account,
            &Mutation::CreateFilter {
                filter_id: id.clone(),
                spec: spec.clone(),
            },
            Timestamp::now(),
        )?;
        self.settings_changed(account);
        self.outbox_changed(account);
        self.wake_outbox(account);
        Ok(Filter {
            account_id: account,
            id,
            spec: spec.clone(),
        })
    }

    pub(super) fn delete_filter_op(&self, account: AccountId, id: &FilterId) -> Result<()> {
        self.require_settings(account, false)?;
        self.queue_filter_delete(account, id)
    }

    fn queue_filter_delete(&self, account: AccountId, id: &FilterId) -> Result<()> {
        let known = self
            .store
            .list_filters(account)?
            .iter()
            .any(|f| f.id == *id);
        if !known {
            return Ok(()); // deleted already
        }
        self.store.apply_local_mutation(
            account,
            &Mutation::DeleteFilter {
                filter_id: id.clone(),
            },
            Timestamp::now(),
        )?;
        self.settings_changed(account);
        self.outbox_changed(account);
        self.wake_outbox(account);
        Ok(())
    }

    pub(super) fn set_vacation_op(
        &self,
        account: AccountId,
        settings: &VacationSettings,
    ) -> Result<()> {
        self.require_settings(account, true)?;
        settings.validate()?;
        self.store.apply_local_mutation(
            account,
            &Mutation::UpdateVacation {
                settings: settings.clone(),
            },
            Timestamp::now(),
        )?;
        self.settings_changed(account);
        self.outbox_changed(account);
        self.wake_outbox(account);
        Ok(())
    }

    // ----- blocked senders ---------------------------------------------------------------------------

    pub(super) fn block_sender_op(&self, account: AccountId, email: &str) -> Result<BlockOutcome> {
        let record = self.account(account)?;
        let mut sender = BlockedSender::new(account, email, Timestamp::now())?;
        // Any address of the user (another account, an alias) counts.
        let own = self
            .store
            .me()
            .unwrap_or_else(|_| rumomail_core::identity::Me::single(&record.email));
        if Address::new("", sender.email.as_str()).same_mailbox(&record.email)
            || own.is_me(&sender.email)
        {
            return Err(Error::Invalid("You cannot block your own address.".into()));
        }
        if let Some(existing) = self
            .store
            .list_blocked_senders(AccountScope::One(account))?
            .into_iter()
            .find(|b| b.email.eq_ignore_ascii_case(&sender.email))
        {
            let server_filter = existing.filter_id.is_some();
            return Ok(BlockOutcome {
                sender: existing,
                server_filter,
            });
        }
        // The local rule always; Gmail's own filter where there is one, so
        // the block also holds while RumoMail is not running.
        let server_filter = self.require_settings(account, false).is_ok();
        if server_filter {
            let id = new_local_filter_id();
            self.store.apply_local_mutation(
                account,
                &Mutation::CreateFilter {
                    filter_id: id.clone(),
                    spec: FilterSpec::block_sender(&sender.email)?,
                },
                Timestamp::now(),
            )?;
            sender.filter_id = Some(id);
            self.outbox_changed(account);
            self.wake_outbox(account);
        }
        self.store.block_sender(&sender)?;
        self.settings_changed(account);
        Ok(BlockOutcome {
            sender,
            server_filter,
        })
    }

    pub(super) fn unblock_sender_op(&self, account: AccountId, email: &str) -> Result<bool> {
        self.account(account)?;
        let Some(removed) = self.store.unblock_sender(account, email.trim())? else {
            return Ok(false);
        };
        // The filter id may have been renamed since the block was recorded.
        let filter = removed.filter_id.clone().or_else(|| {
            self.store
                .list_filters(account)
                .ok()?
                .into_iter()
                .find(|f| {
                    f.spec
                        .blocked_sender()
                        .is_some_and(|s| s.eq_ignore_ascii_case(&removed.email))
                })
                .map(|f| f.id)
        });
        if let Some(id) = filter {
            self.queue_filter_delete(account, &id)?;
        }
        self.settings_changed(account);
        Ok(true)
    }
}

impl GmailService {
    // ----- unsubscribe -----------------------------------------------------------------------------------

    /// See `MailService::unsubscribe`: only ever reached from the user's
    /// own click.
    pub(super) fn unsubscribe_op(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
        cancel: &CancelToken,
    ) -> Result<UnsubscribeOutcome> {
        let nothing = || Error::Invalid("This message does not offer a way to unsubscribe.".into());
        let account = thread.account_id;
        let stored = self
            .inner
            .store
            .get_message(account, message)?
            .ok_or_else(|| Error::not_found(format!("message {message}")))?;
        let method = stored
            .unsubscribe
            .as_ref()
            .and_then(|info| info.method())
            .ok_or_else(nothing)?;
        match method {
            UnsubscribeMethod::OneClick { url } => {
                let loopback = self.inner.unsubscribe_loopback_http.load(Ordering::SeqCst);
                one_click_post(&url, loopback, cancel)?;
                Ok(UnsubscribeOutcome::Requested)
            }
            UnsubscribeMethod::Mail { target } => {
                // An ordinary message through the outbox: visible in Sent,
                // undoable within the send window.
                let mut draft = Draft::new(new_local_draft_id(), account);
                draft.to = vec![Address {
                    name: None,
                    email: target.to.clone(),
                }];
                draft.subject = target
                    .subject
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "unsubscribe".to_owned());
                draft.body = target.body.unwrap_or_default();
                self.send_draft(&draft)?;
                Ok(UnsubscribeOutcome::MailQueued)
            }
            UnsubscribeMethod::OpenPage { url } => Ok(UnsubscribeOutcome::OpenPage { url }),
        }
    }
}
