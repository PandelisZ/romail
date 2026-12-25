//! [`GmailService`]: the [`MailService`] the app talks to.
//!
//! It wires the pieces of this crate together: one [`GmailClient`] and one
//! [`SyncWorker`] per account, the OAuth sign-in flow, optimistic actions
//! through the outbox, drafts, attachments and remote search. Everything is
//! synchronous and blocking by contract; the app calls it from background
//! tasks. Events go out through an [`EventBus`].

use crate::client::{
    ClientOptions, GMAIL_QUOTA_UNITS_PER_SECOND, GmailClient, RetryPolicy, TokenManager,
};
use crate::http::Http;
use crate::mime::{
    self, MAX_MESSAGE_BYTES, estimated_encoded_size, is_valid_email, sanitize_filename,
};
use crate::oauth::{DEFAULT_AUTH_TIMEOUT, OAuthClient, PendingAuth};
use crate::sync::{
    ActivityTracker, DraftAliases, EngineTuning, LabelAliases, Pacing, SendGate, SyncEngine,
    SyncWorker,
};
use crate::tokens::MemoryTokenStore;
use parking_lot::Mutex;
use rumomail_core::backend::{
    LabelSpec, ListThreadsRequest, MailBackend, MessageFormat, TokenStore,
};
use rumomail_core::config::{AppConfig, DEFAULT_GMAIL_API_BASE};
use rumomail_core::identity::{Identity, Me, reply_identity};
use rumomail_core::model::{LabelColor, LabelPrefs};
use rumomail_core::mutation::{ActionReceipt, LabelDelta, MailAction, Mutation, MutationState};
use rumomail_core::query::{AccountScope, PageRequest, ThreadPage};
use rumomail_core::service::{AuthFlow, ColorTarget, MailService, SendReceipt};
use rumomail_core::shared::{SharedLabel, SharedLabelSpec, SharedLabelSuggestion};
use rumomail_core::store::{ChangeSet, MailStore, RemoteBatch};
use rumomail_core::system_labels;
use rumomail_core::{
    Account, AccountId, Address, CancelToken, ComposeMode, Draft, DraftId, Error, EventBus, Label,
    LabelId, Message, MessageBody, MessageId, MutationId, NewAccount, RenderedBody, Result,
    ServiceEvent, SharedLabelId, SyncPhase, SyncStatus, ThreadDetail, ThreadId, ThreadKey,
    ThreadSummary, Timestamp, forward_subject, reply_recipients, reply_subject,
};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Typing pauses shorter than this do not trigger a draft upload.
const DRAFT_UPLOAD_DELAY: Duration = Duration::from_millis(1500);
/// How long `shutdown` waits for each worker.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

#[path = "service_labels.rs"]
mod labels;
#[path = "service_r3.rs"]
mod r3;
pub use r3::OAuthTokenSource;

struct Inner {
    store: Arc<dyn MailStore>,
    config: parking_lot::RwLock<AppConfig>,
    tokens: Arc<dyn TokenStore>,
    events: Arc<EventBus<ServiceEvent>>,
    http: Http,
    oauth: parking_lot::RwLock<OAuthClient>,
    clients: Mutex<HashMap<AccountId, Arc<GmailClient>>>,
    workers: Mutex<HashMap<AccountId, SyncWorker>>,
    flows: Mutex<HashMap<u64, CancelToken>>,
    next_flow: AtomicU64,
    aliases: DraftAliases,
    send_gate: SendGate,
    label_aliases: LabelAliases,
    started: AtomicBool,
    tuning: Mutex<EngineTuning>,
    auth_timeout: Mutex<Duration>,
    draft_delay: Mutex<Duration>,
    /// Backend providers of the other connection kinds (IMAP), registered by
    /// the app.
    providers: Mutex<Vec<Arc<dyn rumomail_core::account::BackendProvider>>>,
    /// Backends opened through a provider, one per account.
    backends: Mutex<HashMap<AccountId, Arc<dyn MailBackend>>>,
    /// What the app is doing (`note_activity`); paces every worker's polls.
    activity: Arc<ActivityTracker>,
    /// Test seam, see `GmailService::allow_loopback_unsubscribe`.
    unsubscribe_loopback_http: AtomicBool,
}

/// The Gmail-backed mail service. Cheap to clone.
#[derive(Clone)]
pub struct GmailService {
    inner: Arc<Inner>,
}

impl GmailService {
    pub fn new(
        store: Arc<dyn MailStore>,
        config: AppConfig,
        token_store: Arc<dyn TokenStore>,
    ) -> Self {
        let http = Http::new();
        let oauth = OAuthClient::new(config.google.clone(), http.clone());
        GmailService {
            inner: Arc::new(Inner {
                store,
                config: parking_lot::RwLock::new(config),
                tokens: token_store,
                events: Arc::new(EventBus::new()),
                http,
                oauth: parking_lot::RwLock::new(oauth),
                clients: Mutex::new(HashMap::new()),
                workers: Mutex::new(HashMap::new()),
                flows: Mutex::new(HashMap::new()),
                next_flow: AtomicU64::new(1),
                aliases: DraftAliases::default(),
                send_gate: SendGate::default(),
                label_aliases: LabelAliases::default(),
                started: AtomicBool::new(false),
                tuning: Mutex::new(EngineTuning::default()),
                auth_timeout: Mutex::new(DEFAULT_AUTH_TIMEOUT),
                draft_delay: Mutex::new(DRAFT_UPLOAD_DELAY),
                providers: Mutex::new(Vec::new()),
                backends: Mutex::new(HashMap::new()),
                activity: Arc::new(ActivityTracker::new()),
                unsubscribe_loopback_http: AtomicBool::new(false),
            }),
        }
    }

    /// Register the provider of a connection kind (the app registers
    /// `rumomail_imap::ImapProvider`). A later registration for the same kind
    /// replaces the earlier one. Call before [`MailService::start`].
    ///
    /// The Gmail API kind is built in and needs no registration.
    pub fn with_provider(self, provider: Arc<dyn rumomail_core::account::BackendProvider>) -> Self {
        {
            let mut providers = self.inner.providers.lock();
            providers.retain(|p| p.kind() != provider.kind());
            providers.push(provider);
        }
        self
    }

    /// The registered provider for `kind`, if any.
    pub fn provider(
        &self,
        kind: rumomail_core::account::ConnectionKind,
    ) -> Option<Arc<dyn rumomail_core::account::BackendProvider>> {
        self.inner
            .providers
            .lock()
            .iter()
            .find(|p| p.kind() == kind)
            .cloned()
    }

    /// Replace the engine tuning for workers started after this call
    /// (tests shorten the backoff).
    pub fn set_tuning(&self, tuning: EngineTuning) {
        *self.inner.tuning.lock() = tuning;
    }

    /// How long a sign-in may stay pending (default five minutes).
    pub fn set_auth_timeout(&self, timeout: Duration) {
        *self.inner.auth_timeout.lock() = timeout;
    }

    /// How long a saved draft waits before it is uploaded (default 1.5 s;
    /// edits within the window collapse into one upload).
    pub fn set_draft_upload_delay(&self, delay: Duration) {
        *self.inner.draft_delay.lock() = delay;
    }

    pub fn config(&self) -> AppConfig {
        self.inner.config.read().clone()
    }

    /// Apply a changed configuration (Settings, onboarding) without
    /// rebuilding the service, so event subscribers stay attached.
    ///
    /// * A new Google client or endpoint replaces the OAuth client and drops
    ///   the cached REST clients (they are rebuilt on next use).
    /// * New sync tuning restarts the running workers.
    ///
    /// Paths and the demo flag never change at runtime.
    pub fn reconfigure(&self, config: &AppConfig) {
        let (google_changed, sync_changed) = {
            let mut current = self.inner.config.write();
            let google_changed = current.google != config.google;
            let sync_changed = current.sync != config.sync;
            let paths = current.paths.clone();
            let demo = current.demo;
            *current = config.clone();
            current.paths = paths;
            current.demo = demo;
            (google_changed, sync_changed)
        };
        if google_changed {
            *self.inner.oauth.write() =
                OAuthClient::new(config.google.clone(), self.inner.http.clone());
            self.inner.clients.lock().clear();
        }
        if (google_changed || sync_changed) && self.inner.started.load(Ordering::SeqCst) {
            let accounts: Vec<AccountId> = self.inner.workers.lock().keys().copied().collect();
            for account in accounts {
                self.inner.stop_worker(account);
                if let Err(error) = self.inner.start_worker(account) {
                    tracing::warn!(%error, %account, "could not restart the sync worker");
                }
            }
        }
    }

    /// The REST client of an account (shared with its sync worker).
    pub fn client(&self, account: AccountId) -> Result<Arc<GmailClient>> {
        self.inner.client(account)
    }

    /// Run one full sync cycle for `account` on the calling thread and
    /// return its result. Works whether or not workers are started.
    pub fn sync_blocking(&self, account: AccountId) -> Result<()> {
        let engine = self.inner.engine(account)?;
        let result = engine.sync_once();
        if let Err(e) = &result
            && e.needs_reauth()
        {
            engine.mark_unauthenticated();
        }
        result
    }

    /// Push due outbox entries for `account` on the calling thread.
    pub fn flush_outbox_blocking(&self, account: AccountId) -> Result<()> {
        self.inner.engine(account)?.outbox_once().map(|_| ())
    }
}

impl Inner {
    fn client_options(&self) -> ClientOptions {
        let real_google =
            self.config.read().google.api_base_url.trim_end_matches('/') == DEFAULT_GMAIL_API_BASE;
        ClientOptions {
            retry: RetryPolicy::standard(),
            max_concurrency: self.config.read().sync.max_concurrency.clamp(1, 32) as usize,
            quota_units_per_second: real_google.then_some(GMAIL_QUOTA_UNITS_PER_SECOND),
        }
    }

    fn account(&self, id: AccountId) -> Result<Account> {
        self.store
            .get_account(id)?
            .ok_or_else(|| Error::not_found(format!("account {id}")))
    }

    fn client(&self, account: AccountId) -> Result<Arc<GmailClient>> {
        if let Some(client) = self.clients.lock().get(&account) {
            return Ok(client.clone());
        }
        let record = self.account(account)?;
        if record.connection.kind() != rumomail_core::account::ConnectionKind::GmailApi {
            return Err(Error::unsupported("the Gmail API"));
        }
        let client = Arc::new(GmailClient::new(
            account,
            &record.email,
            &self.config.read().google.clone(),
            self.tokens.clone(),
            self.http.clone(),
            self.client_options(),
        ));
        Ok(self.clients.lock().entry(account).or_insert(client).clone())
    }

    fn new_engine(&self, account: AccountId) -> Result<Arc<SyncEngine>> {
        let backend = self.backend(account)?;
        Ok(Arc::new(
            SyncEngine::new(
                account,
                backend,
                self.store.clone(),
                self.events.clone(),
                self.config.read().sync.clone(),
            )
            .with_tuning(self.tuning.lock().clone())
            .with_aliases(self.aliases.clone())
            .with_send_gate(self.send_gate.clone())
            .with_label_aliases(self.label_aliases.clone()),
        ))
    }

    /// The running worker's engine, or a fresh one when no worker runs.
    fn engine(&self, account: AccountId) -> Result<Arc<SyncEngine>> {
        if let Some(worker) = self.workers.lock().get(&account)
            && !worker.is_finished()
        {
            return Ok(worker.engine().clone());
        }
        self.new_engine(account)
    }

    fn start_worker(&self, account: AccountId) -> Result<()> {
        let mut workers = self.workers.lock();
        if let Some(existing) = workers.get(&account)
            && !existing.is_finished()
        {
            return Ok(());
        }
        let engine = self.new_engine(account)?;
        // Polls are paced by what the app is doing (`note_activity`), not
        // by a fixed interval.
        let pacing = Pacing::Adaptive {
            policy: self.config.read().sync.polling.clone(),
            activity: self.activity.clone(),
        };
        let worker = SyncWorker::spawn_paced(engine, pacing)?;
        if let Some(old) = workers.insert(account, worker) {
            old.request_stop();
        }
        Ok(())
    }

    fn stop_worker(&self, account: AccountId) {
        let worker = self.workers.lock().remove(&account);
        if let Some(worker) = worker {
            worker.stop(SHUTDOWN_WAIT);
        }
    }

    fn wake_outbox(&self, account: AccountId) {
        if let Some(worker) = self.workers.lock().get(&account) {
            worker.wake_outbox();
        }
    }

    fn publish(&self, event: ServiceEvent) {
        self.events.publish(event);
    }

    fn publish_changes(&self, changes: ChangeSet) {
        if changes.is_empty() {
            return;
        }
        let account_id = changes.account_id;
        let labels = !changes.labels_changed.is_empty();
        self.publish(ServiceEvent::ThreadsChanged { changes });
        if labels {
            self.publish(ServiceEvent::LabelsChanged { account_id });
        }
    }

    fn resolve_draft_id(&self, account: AccountId, id: &DraftId) -> DraftId {
        let aliases = self.aliases.lock();
        let mut current = id.clone();
        // Follow at most a few hops (local -> remote; never cyclic).
        for _ in 0..4 {
            match aliases.get(&(account, current.clone())) {
                Some(next) => current = next.clone(),
                None => break,
            }
        }
        current
    }

    /// Take the server's copy of a discarded draft out of its conversation
    /// now, not when the next sync finds it deleted.
    fn forget_uploaded_copy(&self, draft: &Draft) -> Result<()> {
        let (Some(thread), Some(marker)) = (&draft.thread_id, &draft.upload_message_id) else {
            return Ok(());
        };
        let key = ThreadKey::new(draft.account_id, thread.clone());
        let Some(detail) = self.store.get_thread(&key)? else {
            return Ok(());
        };
        let copies = detail.messages.iter().filter(|message| {
            let id = message.message.rfc822_message_id.as_deref();
            let id = id.unwrap_or_default();
            id.trim_matches(['<', '>']) == marker
        });
        let batch = RemoteBatch {
            deleted_messages: copies.map(|copy| copy.message.id.clone()).collect(),
            ..Default::default()
        };
        if !batch.deleted_messages.is_empty() {
            let changes = self.store.apply_remote_batch(draft.account_id, &batch)?;
            self.publish_changes(changes);
        }
        Ok(())
    }

    /// Cancel pending outbox entries of a draft that match `pick`.
    fn cancel_draft_mutations(
        &self,
        account: AccountId,
        draft: &DraftId,
        pick: impl Fn(&Mutation) -> bool,
    ) -> Result<()> {
        for entry in self.store.list_mutations(AccountScope::One(account))? {
            if entry.mutation.draft_id() == Some(draft) && pick(&entry.mutation) {
                self.store.cancel_mutation(entry.id)?;
            }
        }
        Ok(())
    }

    /// The `Message-ID` an earlier send attempt gave this draft, as long as
    /// the draft still reads the same (then a retry must be recognisable as
    /// the same message). Edited content is a different message and starts
    /// without one. What the caller passed in is not trusted either way:
    /// composers round-trip drafts and may or may not carry the field.
    fn send_marker_for(&self, draft: &Draft) -> Result<Option<String>> {
        Ok(self
            .store
            .get_draft(draft.account_id, &draft.id)?
            .filter(|stored| stored.same_content(draft))
            .and_then(|stored| stored.send_message_id))
    }

    /// The `Message-ID` the uploads of this draft carry
    /// (`Draft::upload_message_id`): what is stored wins, since composers
    /// round-trip drafts and may or may not carry the field; a draft that
    /// has none yet gets a fresh one here, before anything is queued. A
    /// value the caller supplied is never taken: backends delete other
    /// drafts that carry the id (`MailBackend::create_draft`), so it must
    /// be one RumoMail made for this draft.
    pub(crate) fn upload_marker_for(&self, draft: &Draft) -> Result<Option<String>> {
        if let Some(stored) = self
            .store
            .get_draft(draft.account_id, &draft.id)?
            .and_then(|stored| stored.upload_message_id)
        {
            return Ok(Some(stored));
        }
        let from = match self.store.get_account(draft.account_id)? {
            Some(account) => Address::new(account.display_name, account.email),
            None => Address::bare(""),
        };
        Ok(Some(mime::new_upload_message_id(&from)))
    }

    fn has_pending_upload(&self, account: AccountId, draft: &DraftId) -> Result<bool> {
        Ok(self
            .store
            .list_mutations(AccountScope::One(account))?
            .iter()
            .any(|entry| {
                entry.state == MutationState::Pending
                    && entry.mutation.draft_id() == Some(draft)
                    && matches!(
                        entry.mutation,
                        Mutation::SaveDraft { .. }
                            | Mutation::SendDraft { .. }
                            | Mutation::SendScheduled { .. }
                    )
            }))
    }

    /// Complete a sign-in: wait for the redirect, exchange the code, learn
    /// who signed in, store tokens, create or re-authenticate the account.
    fn finish_auth(
        &self,
        pending: PendingAuth,
        cancel: &CancelToken,
        expected: Option<&str>,
    ) -> Result<Account> {
        let timeout = *self.auth_timeout.lock();
        let oauth = self.oauth.read().clone();
        let tokens = pending.complete(&oauth, timeout, cancel)?;

        // A throw-away client that only knows the fresh tokens.
        let scratch: Arc<dyn TokenStore> = Arc::new(MemoryTokenStore::new());
        scratch.save("pending", &tokens)?;
        let manager = Arc::new(TokenManager::new("pending", scratch, oauth.clone()));
        let probe = GmailClient::with_token_manager(
            AccountId(0),
            &self.config.read().google.clone(),
            manager,
            self.http.clone(),
            ClientOptions {
                retry: RetryPolicy::standard(),
                ..ClientOptions::default()
            },
        );
        let profile = probe.profile().map_err(|e| match e {
            Error::AuthRequired { message, .. } => Error::Auth(message),
            other => other,
        })?;
        let email = profile.email.trim().to_ascii_lowercase();
        if !is_valid_email(&email) {
            return Err(Error::Auth(
                "the server did not say which account signed in".into(),
            ));
        }
        if let Some(expected) = expected
            && !expected.eq_ignore_ascii_case(&email)
        {
            return Err(Error::Auth(format!(
                "You signed in as {email}. Sign in as {expected} to re-authorise that account."
            )));
        }
        // The display name is a nicety; lacking the userinfo scope is fine.
        let name = oauth
            .userinfo(&tokens.access_token)
            .ok()
            .and_then(|info| info.name);

        self.tokens.save(&email, &tokens)?;
        let account = match self.store.find_account_by_email(&email)? {
            Some(mut existing) => {
                existing.authenticated = true;
                if let Some(name) = name.filter(|_| existing.display_name.trim().is_empty()) {
                    existing.display_name = name;
                }
                self.store.update_account(&existing)?;
                // Drop the client holding the old tokens in memory.
                if let Some(client) = self.clients.lock().remove(&existing.id) {
                    client.token_manager().invalidate();
                }
                self.stop_worker(existing.id);
                existing
            }
            None => self.store.insert_account(&NewAccount {
                connection: Default::default(),
                display_name: name.unwrap_or_else(|| name_from_email(&email)),
                email,
            })?,
        };
        if self.started.load(Ordering::SeqCst) {
            self.start_worker(account.id)?;
        }
        // The new grant may carry scopes the old one lacked (filters,
        // vacation responder).
        self.publish(ServiceEvent::CapabilitiesChanged {
            account_id: account.id,
        });
        Ok(account)
    }

    /// Everything `send_draft` and `schedule_send` refuse up front, with a
    /// message for the user.
    fn check_sendable(&self, draft: &Draft) -> Result<()> {
        if !draft.has_recipients() {
            return Err(Error::Invalid("Add at least one recipient.".into()));
        }
        for address in draft.to.iter().chain(&draft.cc).chain(&draft.bcc) {
            if !is_valid_email(&address.email) {
                return Err(Error::Invalid(format!(
                    "\"{}\" is not a valid e-mail address.",
                    address.email.trim()
                )));
            }
        }
        for attachment in &draft.attachments {
            let readable = std::fs::metadata(&attachment.path).is_ok_and(|m| m.is_file())
                && std::fs::File::open(&attachment.path).is_ok();
            if !readable {
                return Err(Error::Invalid(format!(
                    "The attachment \"{}\" can no longer be read.",
                    attachment.filename
                )));
            }
        }
        if estimated_encoded_size(draft) > MAX_MESSAGE_BYTES {
            return Err(Error::Invalid(
                "The message is larger than Gmail's 25 MB limit. Remove an attachment.".into(),
            ));
        }
        self.account(draft.account_id)?;
        Ok(())
    }

    /// Run the OAuth flow on its own thread and report the outcome as
    /// events. `expected` pins the flow to one existing account.
    fn spawn_auth_flow(
        self: &Arc<Self>,
        login_hint: Option<&str>,
        expected: Option<String>,
    ) -> Result<AuthFlow> {
        let pending = PendingAuth::begin(&self.oauth.read().clone(), login_hint)?;
        let flow_id = self.next_flow.fetch_add(1, Ordering::SeqCst);
        let authorize_url = pending.authorize_url.clone();
        let cancel = CancelToken::new();
        self.flows.lock().insert(flow_id, cancel.clone());
        let inner = self.clone();
        std::thread::Builder::new()
            .name(format!("rumomail-oauth-{flow_id}"))
            .spawn(move || {
                let result = inner.finish_auth(pending, &cancel, expected.as_deref());
                inner.flows.lock().remove(&flow_id);
                match result {
                    Ok(account) => {
                        inner.publish(ServiceEvent::AccountsChanged);
                        inner.publish(ServiceEvent::AccountAdded { flow_id, account });
                    }
                    Err(error) => {
                        let message = match error {
                            Error::Cancelled => "Sign-in was cancelled.".to_owned(),
                            Error::Auth(message) => message,
                            other => other.to_string(),
                        };
                        inner.publish(ServiceEvent::AuthFailed { flow_id, message });
                    }
                }
            })
            .map_err(|e| Error::Internal(format!("cannot start the sign-in thread: {e}")))?;
        Ok(AuthFlow {
            flow_id,
            authorize_url,
        })
    }
}

/// `ada.lovelace@x.org` -> `Ada Lovelace`.
fn name_from_email(email: &str) -> String {
    let local = email.split('@').next().unwrap_or(email);
    local
        .split(['.', '_', '-', '+'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Action planning (pure)
// ---------------------------------------------------------------------------

/// What an action turns into for one account.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionPlan {
    /// Outbox entries to apply locally and replay on the server.
    pub mutations: Vec<Mutation>,
    /// Inverse actions, in the order they must be applied.
    pub undo: Vec<MailAction>,
    /// Threads the action actually changes.
    pub affected: usize,
}

fn keys_of(rows: &[&ThreadSummary]) -> Vec<ThreadKey> {
    rows.iter().map(|s| s.key.clone()).collect()
}

fn ids_of(rows: &[&ThreadSummary]) -> Vec<ThreadId> {
    rows.iter().map(|s| s.key.thread_id.clone()).collect()
}

/// Turn `action` into mutations and inverse actions for the threads of one
/// account, given their state *before* the action. Threads the action would
/// not change are skipped (archiving an archived thread does nothing and
/// leaves nothing to undo). `newest_message` supplies the message to star.
pub fn plan_action(
    action: &MailAction,
    summaries: &[ThreadSummary],
    newest_message: &HashMap<ThreadId, MessageId>,
) -> ActionPlan {
    use system_labels::*;
    let mut plan = ActionPlan::default();
    let select = |pred: &dyn Fn(&ThreadSummary) -> bool| -> Vec<&ThreadSummary> {
        summaries.iter().filter(|s| pred(s)).collect()
    };
    let modify = |plan: &mut ActionPlan, rows: &[&ThreadSummary], delta: LabelDelta| {
        if !rows.is_empty() && !delta.is_empty() {
            plan.mutations.push(Mutation::ModifyThreads {
                thread_ids: ids_of(rows),
                delta,
            });
            plan.affected += rows.len();
        }
    };
    match action {
        MailAction::Archive { .. } => {
            let rows = select(&|s| s.has_label(INBOX));
            if !rows.is_empty() {
                plan.undo.push(MailAction::Unarchive {
                    threads: keys_of(&rows),
                });
            }
            modify(&mut plan, &rows, LabelDelta::new(&[], &[INBOX]));
        }
        MailAction::Unarchive { .. } => {
            let rows = select(&|s| !s.has_label(INBOX));
            if !rows.is_empty() {
                plan.undo.push(MailAction::Archive {
                    threads: keys_of(&rows),
                });
            }
            modify(&mut plan, &rows, LabelDelta::new(&[INBOX], &[]));
        }
        MailAction::Trash { .. } => {
            let rows = select(&|s| !s.has_label(TRASH));
            if !rows.is_empty() {
                plan.mutations.push(Mutation::TrashThreads {
                    thread_ids: ids_of(&rows),
                });
                plan.affected += rows.len();
                plan.undo.push(MailAction::Untrash {
                    threads: keys_of(&rows),
                });
                // Untrash puts threads in the Inbox; ones that were archived
                // go back to being archived.
                let archived: Vec<&ThreadSummary> = rows
                    .iter()
                    .copied()
                    .filter(|s| !s.has_label(INBOX))
                    .collect();
                if !archived.is_empty() {
                    plan.undo.push(MailAction::Archive {
                        threads: keys_of(&archived),
                    });
                }
            }
        }
        MailAction::Untrash { .. } => {
            let rows = select(&|s| s.has_label(TRASH));
            if !rows.is_empty() {
                plan.mutations.push(Mutation::UntrashThreads {
                    thread_ids: ids_of(&rows),
                });
                plan.affected += rows.len();
                plan.undo.push(MailAction::Trash {
                    threads: keys_of(&rows),
                });
            }
        }
        MailAction::MarkSpam { .. } => {
            let rows = select(&|s| !s.has_label(SPAM));
            if !rows.is_empty() {
                plan.undo.push(MailAction::UnmarkSpam {
                    threads: keys_of(&rows),
                });
                let archived: Vec<&ThreadSummary> = rows
                    .iter()
                    .copied()
                    .filter(|s| !s.has_label(INBOX))
                    .collect();
                if !archived.is_empty() {
                    plan.undo.push(MailAction::Archive {
                        threads: keys_of(&archived),
                    });
                }
            }
            modify(&mut plan, &rows, LabelDelta::new(&[SPAM], &[INBOX]));
        }
        MailAction::UnmarkSpam { .. } => {
            let rows = select(&|s| s.has_label(SPAM));
            if !rows.is_empty() {
                plan.undo.push(MailAction::MarkSpam {
                    threads: keys_of(&rows),
                });
            }
            modify(&mut plan, &rows, LabelDelta::new(&[INBOX], &[SPAM]));
        }
        MailAction::SetRead { read, .. } => {
            let rows = select(&|s| s.unread == *read);
            if !rows.is_empty() {
                plan.undo.push(MailAction::SetRead {
                    threads: keys_of(&rows),
                    read: !*read,
                });
            }
            let delta = if *read {
                LabelDelta::new(&[], &[UNREAD])
            } else {
                LabelDelta::new(&[UNREAD], &[])
            };
            modify(&mut plan, &rows, delta);
        }
        MailAction::SetStarred { starred: true, .. } => {
            let rows = select(&|s| !s.starred);
            let message_ids: Vec<MessageId> = rows
                .iter()
                .filter_map(|s| newest_message.get(&s.key.thread_id).cloned())
                .collect();
            let starred_rows: Vec<&ThreadSummary> = rows
                .iter()
                .copied()
                .filter(|s| newest_message.contains_key(&s.key.thread_id))
                .collect();
            if !message_ids.is_empty() {
                plan.mutations.push(Mutation::ModifyMessages {
                    message_ids,
                    delta: LabelDelta::new(&[STARRED], &[]),
                });
                plan.affected += starred_rows.len();
                plan.undo.push(MailAction::SetStarred {
                    threads: keys_of(&starred_rows),
                    starred: false,
                });
            }
        }
        MailAction::SetStarred { starred: false, .. } => {
            let rows = select(&|s| s.starred);
            if !rows.is_empty() {
                plan.undo.push(MailAction::SetStarred {
                    threads: keys_of(&rows),
                    starred: true,
                });
            }
            modify(&mut plan, &rows, LabelDelta::new(&[], &[STARRED]));
        }
        MailAction::SetImportant { important, .. } => {
            let rows = select(&|s| s.important != *important);
            if !rows.is_empty() {
                plan.undo.push(MailAction::SetImportant {
                    threads: keys_of(&rows),
                    important: !*important,
                });
            }
            let delta = if *important {
                LabelDelta::new(&[IMPORTANT], &[])
            } else {
                LabelDelta::new(&[], &[IMPORTANT])
            };
            modify(&mut plan, &rows, delta);
        }
        // Shared labels differ per account, so `GmailService::apply` must
        // translate this action into per-account `ModifyLabels` before
        // planning (`rumomail_core::shared::resolve_shared_delta`); nothing to
        // plan here.
        MailAction::ModifySharedLabels { .. } => {}
        // The reserved label's id differs per account as well: the service
        // resolves it (`ReservedLabel`, `MailStore::reserved_label`) and
        // builds `SnoozeThreads` / `UnsnoozeThreads` / `ModifyThreads`
        // itself (`Inner::apply_reserved`) before planning is reached.
        MailAction::Snooze { .. } | MailAction::Unsnooze { .. } | MailAction::SetMuted { .. } => {}
        MailAction::ModifyLabels { .. } | MailAction::Move { .. } => {
            let delta = action.thread_delta().unwrap_or_default();
            // Group threads by what actually changes for them, so undo
            // restores exactly the previous labels.
            let mut groups: Vec<(LabelDelta, Vec<&ThreadSummary>)> = Vec::new();
            for summary in summaries {
                let effective = LabelDelta {
                    add: delta
                        .add
                        .iter()
                        .filter(|l| !summary.label_ids.contains(l))
                        .cloned()
                        .collect(),
                    remove: delta
                        .remove
                        .iter()
                        .filter(|l| summary.label_ids.contains(l) && !delta.add.contains(l))
                        .cloned()
                        .collect(),
                };
                if effective.is_empty() {
                    continue;
                }
                match groups.iter_mut().find(|(d, _)| d == &effective) {
                    Some((_, rows)) => rows.push(summary),
                    None => groups.push((effective, vec![summary])),
                }
            }
            for (effective, rows) in groups {
                plan.undo.push(MailAction::ModifyLabels {
                    threads: keys_of(&rows),
                    delta: effective.inverse(),
                });
                modify(&mut plan, &rows, effective);
            }
        }
    }
    plan
}

// ---------------------------------------------------------------------------
// Quoting helpers for replies and forwards
// ---------------------------------------------------------------------------

fn format_date(ts: Timestamp) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(ts.as_millis()).single() {
        Some(date) => date.format("%a, %b %-d, %Y at %-I:%M %p").to_string(),
        None => String::new(),
    }
}

/// The text of the original to quote: its plain part as written, or the
/// readable text of an HTML-only message (paragraphs and line breaks kept).
fn body_text(body: Option<&MessageBody>) -> String {
    body.map(mime::quotable_text).unwrap_or_default()
}

/// The attribution line, then the original with `> ` on every line.
fn quote_for_reply(message: &Message, body: Option<&MessageBody>) -> String {
    let mut out = format!(
        "On {}, {} wrote:\n",
        format_date(message.date),
        message.from.to_header()
    );
    out.push_str(&rumomail_core::quote::cite(&body_text(body)));
    out.trim_end().to_owned()
}

fn quote_for_forward(message: &Message, body: Option<&MessageBody>) -> String {
    let list = |addresses: &[Address]| {
        addresses
            .iter()
            .map(Address::to_header)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = String::from("---------- Forwarded message ---------\n");
    out.push_str(&format!("From: {}\n", message.from.to_header()));
    out.push_str(&format!("Date: {}\n", format_date(message.date)));
    out.push_str(&format!("Subject: {}\n", message.subject));
    out.push_str(&format!("To: {}\n", list(&message.to)));
    if !message.cc.is_empty() {
        out.push_str(&format!("Cc: {}\n", list(&message.cc)));
    }
    out.push('\n');
    out.push_str(&body_text(body));
    out.trim_end().to_owned()
}

fn signature_block(signature: &str) -> String {
    let signature = signature.trim_end();
    if signature.trim().is_empty() {
        String::new()
    } else {
        format!("\n\n-- \n{signature}")
    }
}

fn new_local_draft_id() -> DraftId {
    DraftId::new(format!(
        "{}{}",
        rumomail_core::ids::LOCAL_ID_PREFIX,
        uuid::Uuid::new_v4()
    ))
}

// ---------------------------------------------------------------------------
// MailService
// ---------------------------------------------------------------------------

impl MailService for GmailService {
    fn subscribe(&self) -> async_channel::Receiver<ServiceEvent> {
        self.inner.events.subscribe()
    }

    /// CRM, VIP, block and alias changes (the `MailService` defaults call
    /// this): local only, so nothing goes to a worker.
    fn contacts_changed(&self, emails: Vec<String>) {
        self.inner.publish(ServiceEvent::ContactsChanged { emails });
    }

    fn store(&self) -> Arc<dyn MailStore> {
        self.inner.store.clone()
    }

    fn start(&self) -> Result<()> {
        self.inner.started.store(true, Ordering::SeqCst);
        for account in self.inner.store.list_accounts()? {
            if !account.authenticated {
                continue;
            }
            // One account that cannot start (its provider is not
            // registered, its credential is gone) must not keep the others
            // from syncing.
            if let Err(e) = self.inner.start_worker(account.id) {
                tracing::warn!(account = %account.id, error = %e, "sync worker not started");
            }
        }
        Ok(())
    }

    fn flush_before_quit(&self, budget: Duration) -> Result<usize> {
        let deadline = std::time::Instant::now() + budget;
        // One pass per account on its own thread: an engine busy with a long
        // sync holds its cycle lock, and quitting must not wait on it past
        // the budget. A pass that is still running when the budget is spent
        // is stopped by `shutdown`; its entries stay queued.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let mut running = 0usize;
        for account in self.inner.store.list_accounts()? {
            let Ok(engine) = self.inner.engine(account.id) else {
                continue;
            };
            let done = done_tx.clone();
            let spawned = std::thread::Builder::new()
                .name("rumomail-quit-flush".into())
                .spawn(move || {
                    if let Err(e) = engine.outbox_once() {
                        tracing::debug!(error = %e, "outbox flush before quit stopped");
                    }
                    let _ = done.send(());
                });
            if spawned.is_ok() {
                running += 1;
            }
        }
        drop(done_tx);
        while running > 0 {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() || done_rx.recv_timeout(left).is_err() {
                break;
            }
            running -= 1;
        }
        Ok(self
            .inner
            .store
            .list_mutations(AccountScope::All)?
            .iter()
            .filter(|m| m.state == MutationState::Pending)
            .count())
    }

    fn shutdown(&self) {
        self.inner.started.store(false, Ordering::SeqCst);
        for cancel in self.inner.flows.lock().values() {
            cancel.cancel();
        }
        let workers: Vec<SyncWorker> = {
            let mut map = self.inner.workers.lock();
            map.drain().map(|(_, worker)| worker).collect()
        };
        // Signal all first so they wind down in parallel.
        for worker in &workers {
            worker.request_stop();
        }
        for worker in workers {
            worker.stop(SHUTDOWN_WAIT);
        }
    }

    // ----- accounts ---------------------------------------------------------

    fn begin_add_account(&self) -> Result<AuthFlow> {
        self.inner.spawn_auth_flow(None, None)
    }

    fn begin_reauthorize(&self, account: AccountId) -> Result<AuthFlow> {
        let record = self.inner.account(account)?;
        if record.connection.kind() != rumomail_core::account::ConnectionKind::GmailApi {
            return Err(Error::Invalid(
                "This account signs in with a password; change it in the account's settings."
                    .into(),
            ));
        }
        self.inner
            .spawn_auth_flow(Some(&record.email), Some(record.email.clone()))
    }

    fn test_connection(
        &self,
        test_id: u64,
        request: &rumomail_core::account::ConnectionRequest,
        cancel: &CancelToken,
    ) -> Result<rumomail_core::account::ConnectionReport> {
        self.inner.test_connection_op(test_id, request, cancel)
    }

    fn connect_account(
        &self,
        test_id: u64,
        request: &rumomail_core::account::ConnectionRequest,
        cancel: &CancelToken,
    ) -> Result<rumomail_core::service::ConnectionOutcome> {
        self.inner
            .connect_account_op(None, test_id, request, cancel)
    }

    fn update_connection(
        &self,
        account: AccountId,
        test_id: u64,
        request: &rumomail_core::account::ConnectionRequest,
        cancel: &CancelToken,
    ) -> Result<rumomail_core::service::ConnectionOutcome> {
        self.inner
            .connect_account_op(Some(account), test_id, request, cancel)
    }

    fn account_capabilities(
        &self,
        account: AccountId,
    ) -> Result<rumomail_core::account::Capabilities> {
        self.inner.capabilities(account)
    }

    fn cancel_add_account(&self, flow_id: u64) {
        if let Some(cancel) = self.inner.flows.lock().get(&flow_id) {
            cancel.cancel();
        }
    }

    fn remove_account(&self, account: AccountId) -> Result<()> {
        let Some(record) = self.inner.store.get_account(account)? else {
            return Ok(());
        };
        self.inner.stop_worker(account);
        if let Some(client) = self.inner.clients.lock().remove(&account) {
            client.token_manager().invalidate();
        }
        self.inner.forget_account(&record);
        // Revocation is best-effort: being offline must not block sign-out.
        let oauth = self.inner.oauth.read().clone();
        let endpoints_ok = !self.inner.tokens.holds_user_secrets()
            || crate::oauth::non_google_endpoint(oauth.config()).is_none();
        if endpoints_ok && let Ok(Some(tokens)) = self.inner.tokens.load(&record.email) {
            let token = tokens.refresh_token.unwrap_or(tokens.access_token);
            if let Err(e) = oauth.revoke(&token) {
                tracing::warn!(error = %e, "token revocation failed; tokens are deleted locally");
            }
        }
        self.inner.tokens.delete(&record.email)?;
        self.inner.store.delete_account(account)?;
        let _ = self
            .inner
            .store
            .delete_setting(&crate::sync::system_visibility_key(account));
        let dir = self
            .inner
            .config
            .read()
            .paths
            .attachments_dir()
            .join(account.to_string());
        if dir.exists() {
            let _ = std::fs::remove_dir_all(dir);
        }
        self.inner
            .aliases
            .lock()
            .retain(|(id, _), _| *id != account);
        self.inner
            .label_aliases
            .lock()
            .retain(|(id, _), _| *id != account);
        self.inner.publish(ServiceEvent::AccountsChanged);
        // Its shared-label links went with it.
        self.inner
            .publish(ServiceEvent::SharedLabelsChanged { id: None });
        Ok(())
    }

    fn update_account(&self, account: &Account) -> Result<()> {
        let mut account = account.clone();
        account.alias = account.alias.as_deref().and_then(Account::normalize_alias);
        account.color = match account.color.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(color) => Some(rumomail_core::color::normalize_hex(color).ok_or_else(|| {
                Error::Invalid(format!("\"{color}\" is not a colour (use #rrggbb)."))
            })?),
        };
        self.inner.store.update_account(&account)?;
        self.inner.publish(ServiceEvent::AccountsChanged);
        Ok(())
    }

    // ----- sync --------------------------------------------------------------

    fn sync_now(&self, account: Option<AccountId>) {
        let workers = self.inner.workers.lock();
        for (id, worker) in workers.iter() {
            if account.is_none_or(|a| a == *id) {
                worker.wake_sync();
            }
        }
    }

    fn note_activity(&self, event: rumomail_core::syncpolicy::ActivityEvent) {
        self.inner.note_activity_op(event);
    }

    fn set_backfill_policy(
        &self,
        account: AccountId,
        policy: rumomail_core::syncpolicy::BackfillPolicy,
    ) -> Result<()> {
        self.inner.set_backfill_policy_op(account, policy)
    }

    fn set_backfill_paused(&self, account: AccountId, paused: bool) -> Result<()> {
        self.inner.set_backfill_paused_op(account, paused)
    }

    fn unsubscribe(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
        cancel: &CancelToken,
    ) -> Result<rumomail_core::unsubscribe::UnsubscribeOutcome> {
        self.unsubscribe_op(thread, message, cancel)
    }

    fn block_sender(
        &self,
        account: AccountId,
        email: &str,
    ) -> Result<rumomail_core::service::BlockOutcome> {
        self.inner.block_sender_op(account, email)
    }

    fn unblock_sender(&self, account: AccountId, email: &str) -> Result<bool> {
        self.inner.unblock_sender_op(account, email)
    }

    fn refresh_mail_settings(&self, account: AccountId) -> Result<()> {
        self.inner.refresh_mail_settings_op(account)
    }

    fn save_identity(&self, identity: &Identity) -> Result<()> {
        identity.validate()?;
        self.inner.account(identity.account_id)?;
        self.inner.store.save_identity(identity)?;
        self.inner.publish(ServiceEvent::AccountsChanged);
        Ok(())
    }

    fn delete_identity(&self, account: AccountId, email: &str) -> Result<bool> {
        let removed = self.inner.store.delete_identity(account, email)?;
        if removed {
            self.inner.publish(ServiceEvent::AccountsChanged);
        }
        Ok(removed)
    }

    fn set_default_identity(&self, account: AccountId, email: Option<&str>) -> Result<()> {
        self.inner.store.set_default_identity(account, email)?;
        self.inner.publish(ServiceEvent::AccountsChanged);
        Ok(())
    }

    fn refresh_identities(&self, account: AccountId) -> Result<()> {
        let record = self.inner.account(account)?;
        if record.connection.kind() != rumomail_core::account::ConnectionKind::GmailApi {
            return Ok(());
        }
        self.inner.engine(account)?.refresh_identities().map(|_| ())
    }

    fn create_filter(
        &self,
        account: AccountId,
        spec: &rumomail_core::filters::FilterSpec,
    ) -> Result<rumomail_core::filters::Filter> {
        self.inner.create_filter_op(account, spec)
    }

    fn delete_filter(&self, account: AccountId, id: &rumomail_core::ids::FilterId) -> Result<()> {
        self.inner.delete_filter_op(account, id)
    }

    fn set_vacation(
        &self,
        account: AccountId,
        settings: &rumomail_core::filters::VacationSettings,
    ) -> Result<()> {
        self.inner.set_vacation_op(account, settings)
    }

    fn schedule_send(&self, draft: &Draft, send_at: Timestamp) -> Result<SendReceipt> {
        self.inner.schedule_send_op(draft, send_at)
    }

    fn cancel_scheduled_send(&self, account: AccountId, draft: &DraftId) -> Result<bool> {
        self.inner.cancel_scheduled_send_op(account, draft)
    }

    fn reschedule_send(
        &self,
        account: AccountId,
        draft: &DraftId,
        send_at: Timestamp,
    ) -> Result<SendReceipt> {
        self.inner.reschedule_send_op(account, draft, send_at)
    }

    fn sync_status(&self, account: AccountId) -> SyncStatus {
        match self.inner.workers.lock().get(&account) {
            Some(worker) => worker.engine().status(),
            None => SyncStatus {
                phase: SyncPhase::Stopped,
                ..SyncStatus::default()
            },
        }
    }

    // ----- reading -------------------------------------------------------------

    fn load_thread(&self, key: &ThreadKey) -> Result<ThreadDetail> {
        let store = &self.inner.store;
        let account = key.account_id;
        let cached = store.get_thread(key)?;
        let Some(detail) = cached else {
            // Not in the cache (e.g. opened from a notification): fetch it.
            let client = self.inner.backend(account)?;
            let threads =
                client.get_threads(std::slice::from_ref(&key.thread_id), MessageFormat::Full)?;
            if threads.is_empty() {
                return Err(Error::not_found(format!("thread {key}")));
            }
            let changes = store.apply_remote_batch(
                account,
                &RemoteBatch {
                    threads,
                    ..Default::default()
                },
            )?;
            self.inner.publish_changes(changes);
            return store
                .get_thread(key)?
                .ok_or_else(|| Error::not_found(format!("thread {key}")));
        };
        let missing: Vec<MessageId> = store
            .messages_missing_body(key)?
            .into_iter()
            .filter(|id| !id.is_local())
            .collect();
        if missing.is_empty() {
            return Ok(detail);
        }
        let fetched = self
            .inner
            .backend(account)
            .and_then(|client| client.get_messages(&missing, MessageFormat::Full));
        let messages = match fetched {
            Ok(messages) => messages,
            // Offline / throttled: show what we have.
            Err(e) if e.is_transient() => return Ok(detail),
            Err(e) => return Err(e),
        };
        let loaded: Vec<MessageId> = messages.iter().map(|m| m.message.id.clone()).collect();
        let changes = store.apply_remote_batch(
            account,
            &RemoteBatch {
                messages,
                ..Default::default()
            },
        )?;
        self.inner.publish_changes(changes);
        for message_id in loaded {
            self.inner.publish(ServiceEvent::BodyLoaded {
                account_id: account,
                thread_id: key.thread_id.clone(),
                message_id,
            });
        }
        Ok(store.get_thread(key)?.unwrap_or(detail))
    }

    fn load_thread_cached(&self, key: &ThreadKey) -> Result<Option<ThreadDetail>> {
        self.inner.store.get_thread(key)
    }

    fn render_body(&self, body: &MessageBody) -> RenderedBody {
        mime::render_body(body)
    }

    fn render_body_with(
        &self,
        body: &MessageBody,
        options: &rumomail_core::model::RenderOptions,
    ) -> RenderedBody {
        mime::render_body_with(body, options)
    }

    fn fetch_attachment(
        &self,
        account: AccountId,
        message: &MessageId,
        part_id: &str,
        cancel: &CancelToken,
    ) -> Result<PathBuf> {
        cancel.check()?;
        let store = &self.inner.store;
        let find = |m: &Message| m.attachments.iter().find(|a| a.part_id == part_id).cloned();
        let cached = store
            .get_message(account, message)?
            .ok_or_else(|| Error::not_found(format!("message {message}")))?;
        // Any connection kind: the Gmail API client or the IMAP backend.
        let backend = self.inner.backend(account)?;
        let gmail_client = match self.inner.account(account)?.connection.kind() {
            rumomail_core::account::ConnectionKind::GmailApi => Some(self.inner.client(account)?),
            _ => None,
        };
        // Metadata-only messages do not know their attachments yet.
        let refresh = || -> Result<Option<rumomail_core::Attachment>> {
            let fetched =
                backend.get_messages(std::slice::from_ref(message), MessageFormat::Full)?;
            let found = fetched.first().and_then(|m| find(&m.message));
            let changes = store.apply_remote_batch(
                account,
                &RemoteBatch {
                    messages: fetched,
                    ..Default::default()
                },
            )?;
            self.inner.publish_changes(changes);
            Ok(found)
        };
        let mut attachment = match find(&cached) {
            Some(attachment) => attachment,
            None => refresh()?
                .ok_or_else(|| Error::not_found(format!("attachment {part_id} of {message}")))?,
        };

        let dir = self
            .inner
            .config
            .read()
            .paths
            .attachments_dir()
            .join(account.to_string())
            .join(sanitize_filename(message.as_str()))
            .join(sanitize_filename(part_id));
        let path = dir.join(sanitize_filename(&attachment.filename));
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
            && (attachment.size == 0 || meta.len() == attachment.size)
        {
            return Ok(path);
        }

        cancel.check()?;
        let download = |attachment: &rumomail_core::Attachment| -> Result<Vec<u8>> {
            match &gmail_client {
                // Gmail inlines small parts in the payload, without an id.
                Some(client) if attachment.id.as_str().is_empty() => {
                    client.get_part_data(message, part_id)
                }
                _ => backend.get_attachment(message, &attachment.id),
            }
        };
        let bytes = match download(&attachment) {
            Ok(bytes) => bytes,
            // Attachment ids are short-lived tokens: get a fresh one once.
            Err(Error::NotFound(_) | Error::Http { status: 400, .. }) => {
                attachment = refresh()?.ok_or_else(|| {
                    Error::not_found(format!("attachment {part_id} of {message}"))
                })?;
                download(&attachment)?
            }
            Err(e) => return Err(e),
        };
        cancel.check()?;
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!(".download-{}", uuid::Uuid::new_v4().simple()));
        let written = std::fs::write(&tmp, &bytes).and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(path)
    }

    fn search_remote(
        &self,
        account: AccountId,
        query: &str,
        page: &PageRequest,
        page_token: Option<&str>,
    ) -> Result<(ThreadPage, Option<String>)> {
        if query.trim().is_empty() {
            return Ok((ThreadPage::default(), None));
        }
        let client = self.inner.backend(account)?;
        let listing = client.list_thread_ids(&ListThreadsRequest {
            label_ids: Vec::new(),
            query: Some(query.to_owned()),
            page_token: page_token.map(str::to_owned),
            max_results: page.clamped_limit(),
            include_spam_trash: rumomail_core::search::SearchQuery::parse(query)
                .includes_spam_trash(),
        })?;
        let threads = client.get_threads(&listing.thread_ids, MessageFormat::Metadata)?;
        let changes = self.inner.store.apply_remote_batch(
            account,
            &RemoteBatch {
                threads,
                ..Default::default()
            },
        )?;
        self.inner.publish_changes(changes);
        let keys: Vec<ThreadKey> = listing
            .thread_ids
            .iter()
            .map(|id| ThreadKey::new(account, id.clone()))
            .collect();
        let mut summaries = self.inner.store.get_thread_summaries(&keys)?;
        summaries.sort_by(|a, b| {
            b.last_date
                .cmp(&a.last_date)
                .then_with(|| b.key.thread_id.cmp(&a.key.thread_id))
        });
        Ok((
            ThreadPage {
                threads: summaries,
                next: None,
            },
            listing.next_page_token,
        ))
    }

    // ----- actions ---------------------------------------------------------------

    fn apply(&self, action: &MailAction) -> Result<ActionReceipt> {
        // Snooze and mute use the account's `Romail/*` label, whose id
        // differs per account (and is created on first use).
        if matches!(
            action,
            MailAction::Snooze { .. } | MailAction::Unsnooze { .. } | MailAction::SetMuted { .. }
        ) {
            return self.inner.apply_reserved(action);
        }
        if let MailAction::ModifySharedLabels {
            threads,
            add,
            remove,
        } = action
        {
            let mut receipt = Inner::empty_receipt(action);
            for step in self.inner.shared_label_actions(threads, add, remove)? {
                let part = self.apply(&step)?;
                receipt.affected += part.affected;
                receipt.undo.extend(part.undo);
            }
            return Ok(receipt);
        }
        let store = &self.inner.store;
        let mut by_account: BTreeMap<AccountId, Vec<ThreadKey>> = BTreeMap::new();
        for key in action.threads() {
            let keys = by_account.entry(key.account_id).or_default();
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        let mut receipt = ActionReceipt {
            description: action.describe().to_owned(),
            affected: 0,
            undo: Vec::new(),
        };
        let now = Timestamp::now();
        for (account, keys) in by_account {
            let summaries = store.get_thread_summaries(&keys)?;
            let mut newest: HashMap<ThreadId, MessageId> = HashMap::new();
            if matches!(action, MailAction::SetStarred { starred: true, .. }) {
                for summary in summaries.iter().filter(|s| !s.starred) {
                    if let Some(detail) = store.get_thread(&summary.key)? {
                        let pick = detail
                            .messages
                            .iter()
                            .rev()
                            .map(|m| &m.message)
                            .find(|m| !m.is_draft() && !m.has_label(system_labels::TRASH))
                            .or_else(|| detail.messages.last().map(|m| &m.message));
                        if let Some(message) = pick {
                            newest.insert(summary.key.thread_id.clone(), message.id.clone());
                        }
                    }
                }
            }
            // An undo receipt (or a view that has not caught up) may still
            // name a label by the local id it had before Gmail assigned one.
            let resolved = self.inner.resolve_label_ids(account, action);
            let plan = plan_action(&resolved, &summaries, &newest);
            let mut changes = ChangeSet::empty(account);
            for mutation in &plan.mutations {
                let result = store.apply_local_mutation(account, mutation, now)?;
                changes.merge(result.changes);
            }
            receipt.affected += plan.affected;
            receipt.undo.extend(plan.undo);
            if !plan.mutations.is_empty() {
                self.inner.publish_changes(changes);
                self.inner.wake_outbox(account);
            }
        }
        Ok(receipt)
    }

    fn undo(&self, receipt: &ActionReceipt) -> Result<()> {
        for action in &receipt.undo {
            self.apply(action)?;
        }
        Ok(())
    }

    fn retry_mutation(&self, id: MutationId) -> Result<bool> {
        // Serialised with the outbox's send step, like undo-send.
        let _gate = self.inner.send_gate.lock();
        let Some(entry) = self
            .inner
            .store
            .list_mutations(AccountScope::All)?
            .into_iter()
            .find(|m| m.id == id && m.state == MutationState::Failed)
        else {
            return Ok(false);
        };
        let account = entry.account_id;
        let mutation = match entry.mutation {
            Mutation::SendDraft { draft_id, .. } => {
                let draft_id = self.inner.resolve_draft_id(account, &draft_id);
                if self.inner.store.get_draft(account, &draft_id)?.is_none() {
                    // Discarded meanwhile: nothing left to send.
                    self.inner.store.cancel_mutation(id)?;
                    return Ok(false);
                }
                Mutation::SendDraft {
                    draft_id,
                    not_before: Timestamp::now(),
                }
            }
            // Its time has passed: it leaves now.
            Mutation::SendScheduled { draft_id, .. } => {
                let draft_id = self.inner.resolve_draft_id(account, &draft_id);
                if self.inner.store.get_draft(account, &draft_id)?.is_none() {
                    self.inner.store.cancel_mutation(id)?;
                    return Ok(false);
                }
                Mutation::SendScheduled {
                    draft_id,
                    send_at: Timestamp::now(),
                }
            }
            other => other,
        };
        // Queue first, dismiss second: a crash in between leaves the failure
        // visible next to its retry instead of losing the change.
        let result = self
            .inner
            .store
            .apply_local_mutation(account, &mutation, Timestamp::now())?;
        self.inner.store.cancel_mutation(id)?;
        self.inner.publish_changes(result.changes);
        if mutation.draft_id().is_some() {
            self.inner.publish(ServiceEvent::DraftsChanged {
                account_id: account,
            });
        }
        if mutation.is_label_edit() {
            self.inner.publish(ServiceEvent::LabelsChanged {
                account_id: account,
            });
            self.inner
                .publish(ServiceEvent::SharedLabelsChanged { id: None });
        }
        if matches!(
            mutation,
            Mutation::CreateFilter { .. }
                | Mutation::DeleteFilter { .. }
                | Mutation::UpdateVacation { .. }
        ) {
            self.inner.publish(ServiceEvent::MailSettingsChanged {
                account_id: account,
            });
        }
        self.inner.publish(ServiceEvent::OutboxChanged {
            account_id: account,
        });
        self.inner.wake_outbox(account);
        Ok(true)
    }

    fn cancel_mutation(&self, id: MutationId) -> Result<bool> {
        let entry = self
            .inner
            .store
            .list_mutations(AccountScope::All)?
            .into_iter()
            .find(|m| m.id == id);
        let existed = self.inner.store.cancel_mutation(id)?;
        if let Some(entry) = entry.filter(|_| existed) {
            self.inner.publish(ServiceEvent::OutboxChanged {
                account_id: entry.account_id,
            });
            if matches!(
                entry.mutation,
                Mutation::CreateFilter { .. }
                    | Mutation::DeleteFilter { .. }
                    | Mutation::UpdateVacation { .. }
            ) {
                // The cache still shows the change: reload what the server
                // has (on the worker).
                if let Some(worker) = self.inner.workers.lock().get(&entry.account_id) {
                    worker.engine().reload_settings_soon();
                    worker.wake_sync();
                }
                self.inner.publish(ServiceEvent::MailSettingsChanged {
                    account_id: entry.account_id,
                });
            } else if entry.mutation.is_label_edit() {
                // A label that never reached Gmail disappears; for the rest
                // the next label sync restores what the server has.
                let account_id = entry.account_id;
                if let Mutation::CreateLabel { label_id, .. } = &entry.mutation
                    && label_id.is_local()
                {
                    let changes = self.inner.store.delete_label(account_id, label_id)?;
                    self.inner.publish_changes(changes);
                    self.inner
                        .publish(ServiceEvent::SharedLabelsChanged { id: None });
                }
                self.inner
                    .publish(ServiceEvent::LabelsChanged { account_id });
                if let Some(worker) = self.inner.workers.lock().get(&account_id) {
                    worker.wake_sync();
                }
            } else if entry.mutation.label_delta().is_some() {
                // The cache still shows the change; make it match the server.
                if let Ok(engine) = self.inner.engine(entry.account_id) {
                    let threads = engine.threads_of(&entry.mutation);
                    if let Some(worker) = self.inner.workers.lock().get(&entry.account_id) {
                        worker.engine().queue_refetch(threads);
                        worker.wake_outbox();
                    }
                }
            } else {
                self.inner.publish(ServiceEvent::DraftsChanged {
                    account_id: entry.account_id,
                });
            }
        }
        Ok(existed)
    }

    // ----- labels -------------------------------------------------------------------

    fn create_label(&self, account: AccountId, spec: &LabelSpec) -> Result<Label> {
        self.inner.create_label_op(account, spec)
    }

    fn update_label(&self, account: AccountId, id: &LabelId, spec: &LabelSpec) -> Result<Label> {
        self.inner.update_label_op(account, id, spec)
    }

    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<()> {
        self.inner.delete_label_op(account, id)
    }

    fn rename_label(&self, account: AccountId, id: &LabelId, new_name: &str) -> Result<Label> {
        self.inner.rename_label_op(account, id, new_name)
    }

    fn set_label_color(
        &self,
        account: AccountId,
        id: &LabelId,
        color: Option<&LabelColor>,
        target: ColorTarget,
    ) -> Result<Label> {
        self.inner.set_label_color_op(account, id, color, target)
    }

    fn set_label_prefs(
        &self,
        account: AccountId,
        id: &LabelId,
        prefs: &LabelPrefs,
    ) -> Result<Label> {
        self.inner.set_label_prefs_op(account, id, prefs)
    }

    // ----- channels --------------------------------------------------------------------

    fn channels_changed(&self, changes: Vec<ChangeSet>) {
        for change in changes {
            self.inner.publish_changes(change);
        }
        self.inner.publish(ServiceEvent::ChannelsChanged);
    }

    // ----- shared labels ---------------------------------------------------------------

    fn create_shared_label(
        &self,
        spec: &SharedLabelSpec,
        accounts: &[AccountId],
    ) -> Result<SharedLabel> {
        self.inner.create_shared_label_op(spec, accounts)
    }

    fn promote_label_to_shared(
        &self,
        account: AccountId,
        label: &LabelId,
        also_link: &[AccountId],
    ) -> Result<SharedLabel> {
        self.inner
            .promote_label_to_shared_op(account, label, also_link)
    }

    fn link_shared_label(
        &self,
        id: SharedLabelId,
        account: AccountId,
        label: Option<&LabelId>,
    ) -> Result<SharedLabel> {
        self.inner.link_shared_label_op(id, account, label)
    }

    fn unlink_shared_label(&self, id: SharedLabelId, account: AccountId) -> Result<SharedLabel> {
        self.inner.unlink_shared_label_op(id, account)
    }

    fn update_shared_label(
        &self,
        id: SharedLabelId,
        spec: &SharedLabelSpec,
        push_color_to_gmail: bool,
    ) -> Result<SharedLabel> {
        self.inner
            .update_shared_label_op(id, spec, push_color_to_gmail)
    }

    fn reorder_shared_labels(&self, order: &[SharedLabelId]) -> Result<()> {
        self.inner.reorder_shared_labels_op(order)
    }

    fn delete_shared_label(&self, id: SharedLabelId, delete_gmail_labels: bool) -> Result<()> {
        self.inner.delete_shared_label_op(id, delete_gmail_labels)
    }

    fn accept_shared_label_suggestion(
        &self,
        suggestion: &SharedLabelSuggestion,
    ) -> Result<SharedLabel> {
        self.inner.accept_shared_label_suggestion_op(suggestion)
    }

    // ----- composing ------------------------------------------------------------------

    fn new_draft(&self, account: AccountId) -> Result<Draft> {
        let record = self.inner.account(account)?;
        let mut draft = Draft::new(new_local_draft_id(), account);
        let identities = self
            .inner
            .store
            .list_identities(AccountScope::One(account))
            .unwrap_or_default();
        match identities.iter().find(|i| i.is_default) {
            Some(identity) => {
                draft.body = signature_block(identity.signature_or(&record.signature));
                draft.set_identity(
                    Some(identity.from_address(Some(&record))),
                    identity.reply_to_address(),
                );
            }
            None => draft.body = signature_block(&record.signature),
        }
        self.inner.store.save_draft(&draft)?;
        self.inner.publish(ServiceEvent::DraftsChanged {
            account_id: account,
        });
        Ok(draft)
    }

    fn new_reply(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
        mode: ComposeMode,
    ) -> Result<Draft> {
        let held_by = thread.account_id;
        let original = self
            .inner
            .store
            .get_message(held_by, message)?
            .ok_or_else(|| Error::not_found(format!("message {message}")))?;
        let body = self.inner.store.get_body(held_by, message)?;
        // Who the reply is from: the identity the original was addressed
        // to (`identity::reply_identity`). A reply may move to another
        // account that owns that identity; a forward stays with the account
        // holding the message (its attachments are fetched from there).
        let identities = self
            .inner
            .store
            .list_identities(AccountScope::All)
            .unwrap_or_default();
        let accounts = self.inner.store.list_accounts()?;
        let me = Me::new(&accounts, &identities);
        let candidates: Vec<Identity> = if mode == ComposeMode::Forward {
            identities
                .iter()
                .filter(|i| i.account_id == held_by)
                .cloned()
                .collect()
        } else {
            identities.clone()
        };
        let identity = reply_identity(&candidates, held_by, &original).cloned();
        let account = identity.as_ref().map_or(held_by, |i| i.account_id);
        let record = self.inner.account(account)?;
        let same_account = account == held_by;
        let mut draft = Draft::new(new_local_draft_id(), account);
        draft.mode = mode;
        if same_account {
            draft.in_reply_to_message = Some(message.clone());
        }
        match &identity {
            Some(identity) => {
                draft.body = signature_block(identity.signature_or(&record.signature));
                draft.set_identity(
                    Some(identity.from_address(Some(&record))),
                    identity.reply_to_address(),
                );
            }
            None => draft.body = signature_block(&record.signature),
        }
        match mode {
            ComposeMode::Forward => {
                draft.subject = forward_subject(&original.subject);
                draft.quoted = Some(quote_for_forward(&original, body.as_ref()));
            }
            ComposeMode::Reply | ComposeMode::ReplyAll | ComposeMode::New => {
                let (to, cc) = reply_recipients(&original, &me, mode == ComposeMode::ReplyAll);
                draft.to = to;
                draft.cc = cc;
                draft.subject = reply_subject(&original.subject);
                // Thread ids belong to an account: a reply sent from another
                // one is threaded by its headers alone.
                draft.thread_id = same_account.then(|| thread.thread_id.clone());
                draft.in_reply_to = original.rfc822_message_id.clone();
                let mut references = original.references.clone();
                if let Some(id) = &original.rfc822_message_id
                    && !references.contains(id)
                {
                    references.push(id.clone());
                }
                draft.references = references;
                draft.quoted = Some(quote_for_reply(&original, body.as_ref()));
            }
        }
        self.inner.store.save_draft(&draft)?;
        self.inner.publish(ServiceEvent::DraftsChanged {
            account_id: account,
        });
        Ok(draft)
    }

    fn save_draft(&self, draft: &Draft) -> Result<()> {
        let account = draft.account_id;
        let mut draft = draft.clone();
        draft.id = self.inner.resolve_draft_id(account, &draft.id);
        draft.updated_at = Timestamp::now();
        draft.send_message_id = self.inner.send_marker_for(&draft)?;
        draft.upload_message_id = self.inner.upload_marker_for(&draft)?;
        self.inner.store.save_draft(&draft)?;
        // A compose window holding nothing but the signature is not worth
        // a server draft.
        let untouched = draft.is_blank() || {
            let signature = self
                .inner
                .store
                .get_account(account)?
                .map(|a| {
                    let identity = draft.from.as_ref().and_then(|from| {
                        self.inner
                            .store
                            .list_identities(AccountScope::One(account))
                            .ok()?
                            .into_iter()
                            .find(|i| i.email.eq_ignore_ascii_case(from.email.trim()))
                    });
                    signature_block(
                        identity
                            .as_ref()
                            .map_or(a.signature.as_str(), |i| i.signature_or(&a.signature)),
                    )
                })
                .unwrap_or_default();
            !draft.has_recipients()
                && draft.subject.trim().is_empty()
                && draft.attachments.is_empty()
                && draft.body.trim() == signature.trim()
        };
        if !untouched && !self.inner.has_pending_upload(account, &draft.id)? {
            self.inner.store.apply_local_mutation(
                account,
                &Mutation::SaveDraft {
                    draft_id: draft.id.clone(),
                },
                Timestamp::now().plus(*self.inner.draft_delay.lock()),
            )?;
            self.inner.wake_outbox(account);
        }
        self.inner.publish(ServiceEvent::DraftsChanged {
            account_id: account,
        });
        Ok(())
    }

    fn discard_draft(&self, account: AccountId, id: &DraftId) -> Result<()> {
        let id = self.inner.resolve_draft_id(account, id);
        let discarded = self.inner.store.get_draft(account, &id)?;
        self.inner.store.delete_draft(account, &id)?;
        self.inner.cancel_draft_mutations(account, &id, |m| {
            matches!(m, Mutation::SaveDraft { .. }) || m.is_send()
        })?;
        if !id.is_local() {
            self.inner.store.apply_local_mutation(
                account,
                &Mutation::DeleteDraft {
                    draft_id: id.clone(),
                },
                Timestamp::now(),
            )?;
            self.inner.wake_outbox(account);
            if let Some(draft) = discarded {
                self.inner.forget_uploaded_copy(&draft)?;
            }
        }
        self.inner.publish(ServiceEvent::DraftsChanged {
            account_id: account,
        });
        Ok(())
    }

    fn send_draft(&self, draft: &Draft) -> Result<SendReceipt> {
        let account = draft.account_id;
        self.inner.check_sendable(draft)?;

        let mut draft = draft.clone();
        draft.id = self.inner.resolve_draft_id(account, &draft.id);
        draft.updated_at = Timestamp::now();
        draft.send_message_id = self.inner.send_marker_for(&draft)?;
        draft.upload_message_id = self.inner.upload_marker_for(&draft)?;
        self.inner.store.save_draft(&draft)?;
        // The send supersedes pending uploads and any earlier queued or
        // scheduled send.
        self.inner.cancel_draft_mutations(account, &draft.id, |m| {
            matches!(m, Mutation::SaveDraft { .. }) || m.is_send()
        })?;
        let sends_at = Timestamp::now().plus(Duration::from_secs(
            self.inner.config.read().sync.undo_send_secs,
        ));
        let result = self.inner.store.apply_local_mutation(
            account,
            &Mutation::SendDraft {
                draft_id: draft.id.clone(),
                not_before: sends_at,
            },
            sends_at,
        )?;
        self.inner.wake_outbox(account);
        self.inner.publish(ServiceEvent::DraftsChanged {
            account_id: account,
        });
        Ok(SendReceipt {
            account_id: account,
            draft_id: draft.id,
            mutation_id: result.mutation_id,
            sends_at,
        })
    }

    fn undo_send(&self, receipt: &SendReceipt) -> Result<bool> {
        // Waits out a send that is in flight; then the entry is gone and
        // the answer is "too late".
        let _gate = self.inner.send_gate.lock();
        let cancelled = self.inner.store.cancel_mutation(receipt.mutation_id)?;
        if cancelled {
            self.inner.publish(ServiceEvent::DraftsChanged {
                account_id: receipt.account_id,
            });
        }
        Ok(cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: &str, labels: &[&str]) -> ThreadSummary {
        ThreadSummary {
            local: Default::default(),
            key: ThreadKey::new(AccountId(1), id),
            subject: String::new(),
            snippet: String::new(),
            participants: vec![],
            last_date: Timestamp(1),
            message_count: 1,
            unread: labels.contains(&"UNREAD"),
            starred: labels.contains(&"STARRED"),
            important: labels.contains(&"IMPORTANT"),
            has_attachments: false,
            has_draft: false,
            label_ids: labels.iter().map(|l| LabelId::new(*l)).collect(),
        }
    }

    fn keys(ids: &[&str]) -> Vec<ThreadKey> {
        ids.iter()
            .map(|id| ThreadKey::new(AccountId(1), *id))
            .collect()
    }

    fn tids(ids: &[&str]) -> Vec<ThreadId> {
        ids.iter().map(|id| ThreadId::new(*id)).collect()
    }

    #[test]
    fn archive_skips_threads_already_archived() {
        let rows = vec![
            summary("a", &["INBOX"]),
            summary("b", &["Label_1"]),
            summary("c", &["INBOX", "UNREAD"]),
        ];
        let plan = plan_action(
            &MailAction::Archive {
                threads: keys(&["a", "b", "c"]),
            },
            &rows,
            &HashMap::new(),
        );
        assert_eq!(
            plan.mutations,
            vec![Mutation::ModifyThreads {
                thread_ids: tids(&["a", "c"]),
                delta: LabelDelta::new(&[], &["INBOX"])
            }]
        );
        assert_eq!(plan.affected, 2);
        assert_eq!(
            plan.undo,
            vec![MailAction::Unarchive {
                threads: keys(&["a", "c"])
            }]
        );

        let nothing = plan_action(
            &MailAction::Archive {
                threads: keys(&["b"]),
            },
            &rows[1..2],
            &HashMap::new(),
        );
        assert_eq!(nothing, ActionPlan::default());
    }

    #[test]
    fn undoing_trash_restores_archived_state() {
        let rows = vec![
            summary("in", &["INBOX"]),
            summary("arch", &["Label_1"]),
            summary("gone", &["TRASH"]),
        ];
        let plan = plan_action(
            &MailAction::Trash {
                threads: keys(&["in", "arch", "gone"]),
            },
            &rows,
            &HashMap::new(),
        );
        assert_eq!(
            plan.mutations,
            vec![Mutation::TrashThreads {
                thread_ids: tids(&["in", "arch"])
            }]
        );
        assert_eq!(plan.affected, 2);
        assert_eq!(
            plan.undo,
            vec![
                MailAction::Untrash {
                    threads: keys(&["in", "arch"])
                },
                MailAction::Archive {
                    threads: keys(&["arch"])
                },
            ]
        );
        let untrash = plan_action(
            &MailAction::Untrash {
                threads: keys(&["in", "gone"]),
            },
            &rows,
            &HashMap::new(),
        );
        assert_eq!(
            untrash.mutations,
            vec![Mutation::UntrashThreads {
                thread_ids: tids(&["gone"])
            }]
        );
        assert_eq!(
            untrash.undo,
            vec![MailAction::Trash {
                threads: keys(&["gone"])
            }]
        );
    }

    #[test]
    fn read_state_only_touches_threads_that_change() {
        let rows = vec![summary("u", &["INBOX", "UNREAD"]), summary("r", &["INBOX"])];
        let read = plan_action(
            &MailAction::SetRead {
                threads: keys(&["u", "r"]),
                read: true,
            },
            &rows,
            &HashMap::new(),
        );
        assert_eq!(
            read.mutations,
            vec![Mutation::ModifyThreads {
                thread_ids: tids(&["u"]),
                delta: LabelDelta::new(&[], &["UNREAD"])
            }]
        );
        assert_eq!(
            read.undo,
            vec![MailAction::SetRead {
                threads: keys(&["u"]),
                read: false
            }]
        );
        let unread = plan_action(
            &MailAction::SetRead {
                threads: keys(&["u", "r"]),
                read: false,
            },
            &rows,
            &HashMap::new(),
        );
        assert_eq!(
            unread.mutations,
            vec![Mutation::ModifyThreads {
                thread_ids: tids(&["r"]),
                delta: LabelDelta::new(&["UNREAD"], &[])
            }]
        );
    }

    #[test]
    fn starring_targets_the_newest_message() {
        let rows = vec![
            summary("a", &["INBOX"]),
            summary("b", &["INBOX", "STARRED"]),
            summary("nomsg", &["INBOX"]),
        ];
        let mut newest = HashMap::new();
        newest.insert(ThreadId::new("a"), MessageId::new("a-3"));
        let plan = plan_action(
            &MailAction::SetStarred {
                threads: keys(&["a", "b", "nomsg"]),
                starred: true,
            },
            &rows,
            &newest,
        );
        assert_eq!(
            plan.mutations,
            vec![Mutation::ModifyMessages {
                message_ids: vec![MessageId::new("a-3")],
                delta: LabelDelta::new(&["STARRED"], &[])
            }]
        );
        assert_eq!(plan.affected, 1);
        assert_eq!(
            plan.undo,
            vec![MailAction::SetStarred {
                threads: keys(&["a"]),
                starred: false
            }]
        );

        let unstar = plan_action(
            &MailAction::SetStarred {
                threads: keys(&["a", "b"]),
                starred: false,
            },
            &rows,
            &newest,
        );
        assert_eq!(
            unstar.mutations,
            vec![Mutation::ModifyThreads {
                thread_ids: tids(&["b"]),
                delta: LabelDelta::new(&[], &["STARRED"])
            }]
        );
    }

    #[test]
    fn label_changes_undo_exactly_what_changed() {
        let rows = vec![
            summary("plain", &["INBOX"]),
            summary("has", &["INBOX", "Label_1"]),
            summary("noinbox", &["Label_1"]),
        ];
        let action = MailAction::Move {
            threads: keys(&["plain", "has", "noinbox"]),
            from: Some(LabelId::new("INBOX")),
            to: LabelId::new("Label_1"),
        };
        let plan = plan_action(&action, &rows, &HashMap::new());
        assert_eq!(
            plan.mutations,
            vec![
                Mutation::ModifyThreads {
                    thread_ids: tids(&["plain"]),
                    delta: LabelDelta::new(&["Label_1"], &["INBOX"])
                },
                Mutation::ModifyThreads {
                    thread_ids: tids(&["has"]),
                    delta: LabelDelta::new(&[], &["INBOX"])
                },
            ]
        );
        assert_eq!(plan.affected, 2);
        assert_eq!(
            plan.undo,
            vec![
                MailAction::ModifyLabels {
                    threads: keys(&["plain"]),
                    delta: LabelDelta::new(&["INBOX"], &["Label_1"])
                },
                MailAction::ModifyLabels {
                    threads: keys(&["has"]),
                    delta: LabelDelta::new(&["INBOX"], &[])
                },
            ]
        );
    }

    #[test]
    fn spam_round_trip() {
        let rows = vec![summary("in", &["INBOX"]), summary("arch", &[])];
        let plan = plan_action(
            &MailAction::MarkSpam {
                threads: keys(&["in", "arch"]),
            },
            &rows,
            &HashMap::new(),
        );
        assert_eq!(
            plan.mutations,
            vec![Mutation::ModifyThreads {
                thread_ids: tids(&["in", "arch"]),
                delta: LabelDelta::new(&["SPAM"], &["INBOX"])
            }]
        );
        assert_eq!(
            plan.undo,
            vec![
                MailAction::UnmarkSpam {
                    threads: keys(&["in", "arch"])
                },
                MailAction::Archive {
                    threads: keys(&["arch"])
                },
            ]
        );
    }

    #[test]
    fn quoting_and_names() {
        assert_eq!(name_from_email("ada.lovelace@example.org"), "Ada Lovelace");
        assert_eq!(name_from_email("bob@example.org"), "Bob");
        assert_eq!(signature_block("  "), "");
        assert_eq!(
            signature_block("Ada\nAnalytical Engines\n"),
            "\n\n-- \nAda\nAnalytical Engines"
        );
        let message = Message {
            unsubscribe: None,
            delivered_to: Vec::new(),
            account_id: AccountId(1),
            id: MessageId::new("m"),
            thread_id: ThreadId::new("t"),
            from: Address::new("Ada", "ada@example.org"),
            to: vec![Address::bare("me@example.org")],
            cc: vec![],
            bcc: vec![],
            reply_to: vec![],
            subject: "Plans".into(),
            snippet: String::new(),
            date: Timestamp::from_secs(1_700_000_000),
            label_ids: vec![],
            size_estimate: 0,
            rfc822_message_id: None,
            in_reply_to: None,
            references: vec![],
            attachments: vec![],
            history_id: None,
        };
        let body = MessageBody {
            plain: Some("Hello\n\n> older".into()),
            html: None,
        };
        let quote = quote_for_reply(&message, Some(&body));
        let mut lines = quote.lines();
        let header = lines.next().unwrap();
        assert!(
            header.starts_with("On ") && header.ends_with("\"Ada\" <ada@example.org> wrote:"),
            "{header}"
        );
        assert_eq!(lines.collect::<Vec<_>>(), vec!["> Hello", ">", ">> older"]);
        let forward = quote_for_forward(&message, Some(&body));
        assert!(forward.starts_with(
            "---------- Forwarded message ---------\nFrom: \"Ada\" <ada@example.org>\nDate: "
        ));
        assert!(forward.contains("\nSubject: Plans\nTo: me@example.org\n\nHello\n\n> older"));
        // No body cached: header only, no panic.
        assert!(quote_for_reply(&message, None).ends_with("wrote:"));
    }
}
