//! The app-facing facade: the only API the GPUI layer needs for mail.
//!
//! `rumomail-gmail` provides the implementation (`GmailService`), built from an
//! `Arc<dyn MailStore>`, an [`crate::config::AppConfig`] and a
//! [`crate::backend::TokenStore`]. It owns one sync worker thread per account
//! plus a small pool for on-demand fetches.
//!
//! The service is **backend-neutral**: every account is driven by the same
//! engine and outbox through [`crate::backend::MailBackend`], obtained from
//! the [`crate::account::BackendProvider`] registered for the account's
//! [`crate::account::ConnectionKind`] (`GmailService::with_provider`; the
//! Gmail API provider is built in, `rumomail-app` registers
//! `rumomail_imap::ImapProvider`). What an account cannot do is described by
//! [`MailService::account_capabilities`]; methods for such features answer
//! `Error::Unsupported` / `Error::MissingScope` (see `Error::is_unavailable`).
//!
//! ## How the UI uses it
//!
//! * **Reads** go straight to [`MailService::store`] (list pages, threads,
//!   labels, drafts): fastest path, no indirection.
//! * **Writes and anything that may need the network** go through the
//!   service methods below.
//! * **Changes** come back as [`ServiceEvent`]s from [`MailService::subscribe`].
//!
//! Every method may block (disk; some also network, marked **[network]**).
//! Call them from `cx.background_spawn`, never from the UI thread.

use crate::account::{Capabilities, ConnectionReport, ConnectionRequest};
use crate::backend::LabelSpec;
use crate::cancel::CancelToken;
use crate::contacts::ContactMeta;
use crate::error::{Error, Result};
use crate::event::{ServiceEvent, SyncStatus};
use crate::filters::{BlockedSender, Filter, FilterSpec, VacationSettings};
use crate::identity::Identity;
use crate::ids::{
    AccountId, DraftId, FilterId, LabelId, MessageId, MutationId, SharedLabelId, ThreadKey,
};
use crate::model::{Account, Draft, Label, LabelColor, LabelPrefs, RenderedBody, ThreadDetail};
use crate::model::{Address, MessageBody};
use crate::mutation::Mutation;
use crate::mutation::{ActionReceipt, MailAction};
use crate::query::AccountScope;
use crate::query::{PageRequest, ThreadPage};
use crate::shared::{SharedLabel, SharedLabelSpec, SharedLabelSuggestion};
use crate::store::MailStore;
use crate::syncpolicy::{ActivityEvent, BackfillPolicy};
use crate::time::Timestamp;
use crate::unsubscribe::UnsubscribeOutcome;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// An OAuth sign-in in progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthFlow {
    /// Correlates with `ServiceEvent::AccountAdded` / `AuthFailed`.
    pub flow_id: u64,
    /// Google's consent page for this flow. The **app** opens it in the
    /// system browser (and offers it for copying); the service only listens
    /// on the loopback redirect.
    pub authorize_url: String,
}

/// Handle to a queued send, for "Undo send".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendReceipt {
    pub account_id: AccountId,
    pub draft_id: DraftId,
    /// The outbox entry; cancel it to undo.
    pub mutation_id: MutationId,
    /// The message leaves at this time (end of the undo window).
    pub sends_at: Timestamp,
}

/// Result of [`MailService::connect_account`] / `update_connection`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionOutcome {
    /// What the live test found. `report.ok()` iff `account` is `Some`.
    pub report: ConnectionReport,
    /// The account that was added (or updated), already syncing.
    pub account: Option<Account>,
}

/// A message waiting for its scheduled time ("Send later").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledSend {
    pub account_id: AccountId,
    pub draft_id: DraftId,
    /// The outbox entry (`Mutation::SendScheduled`).
    pub mutation_id: MutationId,
    pub send_at: Timestamp,
}

/// Earliest and latest accepted distance of a scheduled send from now.
pub const MIN_SCHEDULE_AHEAD: std::time::Duration = std::time::Duration::from_secs(60);
pub const MAX_SCHEDULE_AHEAD: std::time::Duration =
    std::time::Duration::from_secs(366 * 24 * 3600 * 2);

/// `Error::Invalid` (user-presentable) unless `send_at` is between one
/// minute and two years from `now`.
pub fn validate_send_time(send_at: Timestamp, now: Timestamp) -> Result<()> {
    if send_at < now.plus(MIN_SCHEDULE_AHEAD) {
        return Err(Error::Invalid(
            "Choose a time at least a minute from now.".into(),
        ));
    }
    if send_at > now.plus(MAX_SCHEDULE_AHEAD) {
        return Err(Error::Invalid(
            "Choose a time within the next two years.".into(),
        ));
    }
    Ok(())
}

/// What [`MailService::block_sender`] did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockOutcome {
    pub sender: BlockedSender,
    /// A Gmail filter was queued as well (Gmail API accounts). `false`
    /// means the block is a rule kept on this Mac only; the UI says so
    /// (`Capabilities::availability(Feature::ServerFilters)`).
    pub server_filter: bool,
}

/// What [`MailService::block_contact`] did: the receipt its Undo needs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactBlock {
    /// The blocked address, normalised (`contacts::normalize_email`).
    pub email: String,
    /// Accounts in which this call created the block. An account where the
    /// address was blocked already is not listed: undoing leaves it blocked.
    pub blocked: Vec<AccountId>,
    /// Accounts where the address is blocked after the call (new or not).
    pub accounts: Vec<AccountId>,
    /// At least one new block is also a Gmail filter.
    pub server_filter: bool,
    /// Moving the sender's Inbox conversations to Trash; `None` when there
    /// were none. Undone with [`MailService::undo`].
    pub trashed: Option<ActionReceipt>,
}

impl ContactBlock {
    /// Conversations moved to Trash.
    pub fn trashed_count(&self) -> usize {
        self.trashed.as_ref().map_or(0, |receipt| receipt.affected)
    }
}

/// Where a label colour change goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorTarget {
    /// Only in RumoMail (`LabelPrefs::color_override`); Gmail keeps its colour.
    /// Any `#rrggbb` works. Available for system labels too.
    Local,
    /// Change the label's colour in Gmail (queued `Mutation::UpdateLabel`)
    /// and drop the local override. Gmail accepts only colours from its
    /// label palette; `Error::Invalid` (user-presentable) for any other
    /// colour, and for system labels.
    Gmail,
}

/// The Inbox conversations of `accounts` in which `email` wrote a message
/// (`ThreadSummary::participants`), found through the contact's list view.
pub fn inbox_threads_from(
    store: &dyn MailStore,
    email: &str,
    accounts: &[AccountId],
) -> Result<Vec<ThreadKey>> {
    use crate::query::{MailboxView, PageStart, ThreadQuery};
    let mut threads = Vec::new();
    for &account in accounts {
        let query = ThreadQuery::new(
            AccountScope::One(account),
            MailboxView::Contact(email.to_owned()),
        );
        let mut page = PageRequest::top(PageRequest::MAX_PAGE_SIZE);
        loop {
            let ThreadPage {
                threads: rows,
                next,
            } = store.list_threads(&query, &page)?;
            for summary in rows {
                let in_inbox = summary
                    .label_ids
                    .iter()
                    .any(|label| label.as_str() == crate::model::system_labels::INBOX);
                let from_them = summary
                    .participants
                    .iter()
                    .any(|sender| sender.same_mailbox(email));
                if in_inbox && from_them && !threads.contains(&summary.key) {
                    threads.push(summary.key);
                }
            }
            match next {
                Some(cursor) => {
                    page = PageRequest {
                        start: PageStart::After(cursor),
                        limit: PageRequest::MAX_PAGE_SIZE,
                    }
                }
                None => break,
            }
        }
    }
    Ok(threads)
}

/// The app-facing facade. The UI, the MCP server and the notification/
/// deep-link handlers all go through one shared instance.
///
/// Methods with a default body that returns `Error::unimplemented` were added
/// after the first implementations existed (requirements A-I); **every real
/// service must override all of them**.
pub trait MailService: Send + Sync + 'static {
    // ----- plumbing --------------------------------------------------------

    /// A new subscription to service events (see [`crate::event::EventBus`]).
    fn subscribe(&self) -> async_channel::Receiver<ServiceEvent>;

    /// The local cache, for direct reads.
    fn store(&self) -> Arc<dyn MailStore>;

    /// Start a sync worker for every authenticated account. Idempotent.
    /// Returns immediately; progress arrives as `SyncStatusChanged`.
    fn start(&self) -> Result<()>;

    /// Stop all workers and wait (bounded) for them to finish their current
    /// step. The service can be started again.
    fn shutdown(&self);

    // ----- accounts --------------------------------------------------------

    /// Begin adding an account: starts the loopback listener and returns the
    /// URL to open. Completion is reported by `ServiceEvent::AccountAdded` or
    /// `AuthFailed` with the same `flow_id`. If the Google account is already
    /// present its tokens are refreshed instead (re-authentication).
    /// `Error::Config` if no OAuth client id is configured.
    fn begin_add_account(&self) -> Result<AuthFlow>;

    /// Abort a pending flow (closes the listener). Emits `AuthFailed`.
    fn cancel_add_account(&self, flow_id: u64);

    /// Try a connection without storing anything: the live test behind the
    /// add-account screen's checklist. **[network]**, bounded by a timeout
    /// per stage and by `cancel`. Each passed stage is also published as
    /// `ConnectionTestProgress { test_id, .. }`, the end as
    /// `ConnectionTestFinished`. `test_id` is chosen by the caller (any
    /// number unique among its running tests).
    ///
    /// `Err` only for a request that cannot be tried at all
    /// (`ConnectionRequest::validate`, or no provider for the kind);
    /// everything the servers say is in the report. The password in
    /// `request` is never logged or included in any error or event.
    fn test_connection(
        &self,
        test_id: u64,
        request: &ConnectionRequest,
        cancel: &CancelToken,
    ) -> Result<ConnectionReport> {
        let _ = (test_id, request, cancel);
        Err(Error::unimplemented("MailService::test_connection"))
    }

    /// Add an IMAP/SMTP account: run the same test as
    /// [`MailService::test_connection`] and, only if it passes, store the
    /// credential in the secret store, insert the account
    /// (`Connection::ImapSmtp`) and start its worker. This is the **default
    /// way to add an account** (e-mail + app password). **[network]**
    ///
    /// If the address is already an account of the same kind, its
    /// credential and server settings are replaced instead and the account
    /// is marked authenticated again ("sign in again" for IMAP). An address
    /// that exists with the *other* connection kind is `Error::Invalid`
    /// (remove it first).
    ///
    /// Emits the test events, then `AccountsChanged`.
    fn connect_account(
        &self,
        test_id: u64,
        request: &ConnectionRequest,
        cancel: &CancelToken,
    ) -> Result<ConnectionOutcome> {
        let _ = (test_id, request, cancel);
        Err(Error::unimplemented("MailService::connect_account"))
    }

    /// Change an IMAP account's server settings and/or password ("Advanced"
    /// in the account's settings): tested first, applied only when the test
    /// passes; the worker is restarted on the new connection. **[network]**
    /// `Error::Invalid` for a Gmail API account or a different address.
    fn update_connection(
        &self,
        account: AccountId,
        test_id: u64,
        request: &ConnectionRequest,
        cancel: &CancelToken,
    ) -> Result<ConnectionOutcome> {
        let _ = (account, test_id, request, cancel);
        Err(Error::unimplemented("MailService::update_connection"))
    }

    /// What the account's backend can do (kind, push, filters, …). No
    /// network. `Error::NotFound` for an unknown account. The default
    /// derives it from the stored connection alone.
    fn account_capabilities(&self, account: AccountId) -> Result<Capabilities> {
        let found = self
            .store()
            .list_accounts()?
            .into_iter()
            .find(|a| a.id == account)
            .ok_or_else(|| Error::NotFound(format!("account {}", account.0)))?;
        Ok(Capabilities::of(&found.connection))
    }

    /// Start an OAuth flow that re-authorises an existing **Gmail API**
    /// account with the scopes this build needs (an account authorised
    /// before `gmail.settings.basic` was requested). Same flow and events
    /// as [`MailService::begin_add_account`]; on success the account's
    /// capabilities gain filters and the vacation responder
    /// (`CapabilitiesChanged`). `Error::Invalid` for an IMAP account.
    fn begin_reauthorize(&self, account: AccountId) -> Result<AuthFlow> {
        let _ = account;
        Err(Error::unimplemented("MailService::begin_reauthorize"))
    }

    /// Sign out: stop its worker, revoke/delete tokens, delete cached data.
    /// **[network]** (token revocation is best-effort).
    fn remove_account(&self, account: AccountId) -> Result<()>;

    /// Update display name / signature / position / tag (alias + colour) /
    /// notification rule. The alias is cleaned with
    /// `Account::normalize_alias` and the colour with `color::normalize_hex`
    /// (`Error::Invalid` if it is not a colour). Emits `AccountsChanged`.
    /// The add-account screen offers alias and colour too and applies them
    /// through this method once `AccountAdded` has arrived.
    fn update_account(&self, account: &Account) -> Result<()>;

    // ----- sync ------------------------------------------------------------

    /// Wake the worker(s) to sync now (`None` = all accounts). Non-blocking.
    fn sync_now(&self, account: Option<AccountId>);

    /// Current status of an account's worker.
    fn sync_status(&self, account: AccountId) -> SyncStatus;

    /// Tell the service what the app is doing (focus, input, wake, network
    /// change) so polled accounts are checked at a sensible rate
    /// (`syncpolicy::PollingPolicy`) and push connections are re-established
    /// after sleep. Non-blocking and cheap; safe to call often. The default
    /// ignores it.
    fn note_activity(&self, event: ActivityEvent) {
        let _ = event;
    }

    /// **(Round 4, A2)** Before quitting (⌘Q, after the composer saved its
    /// drafts): push every outbox entry that is due now, waiting at most
    /// `budget`, and return how many entries are still queued. Scheduled
    /// sends, sends inside their undo window and failed entries stay for the
    /// next start: quitting never sends anything early. Blocking: call off
    /// the UI thread, then [`MailService::shutdown`]. The default has
    /// nothing to flush.
    fn flush_before_quit(&self, budget: std::time::Duration) -> Result<usize> {
        let _ = budget;
        Ok(0)
    }

    /// The account's "how much mail to keep" policy: its own
    /// (`syncpolicy::backfill_policy_key` in the store's settings), else
    /// `SyncConfig::backfill`. The default reads the setting and falls back
    /// to [`BackfillPolicy::default`].
    fn backfill_policy(&self, account: AccountId) -> Result<BackfillPolicy> {
        let key = crate::syncpolicy::backfill_policy_key(account);
        Ok(self
            .store()
            .get_setting(&key)?
            .and_then(|json| serde_json::from_str::<BackfillPolicy>(&json).ok())
            .map(BackfillPolicy::normalized)
            .unwrap_or_default())
    }

    /// Set the account's policy. Widening it makes the worker resume the
    /// backfill; narrowing it prunes the cache (`MailStore::prune_mailbox`,
    /// on the worker, never on the caller's thread) — nothing on the server
    /// is touched. Emits `SyncStatusChanged` (and `ThreadsChanged` when
    /// mail was pruned).
    fn set_backfill_policy(&self, account: AccountId, policy: BackfillPolicy) -> Result<()> {
        let _ = (account, policy);
        Err(Error::unimplemented("MailService::set_backfill_policy"))
    }

    /// Pause or resume the account's backfill (survives restarts).
    /// New mail keeps arriving while paused.
    fn set_backfill_paused(&self, account: AccountId, paused: bool) -> Result<()> {
        let _ = (account, paused);
        Err(Error::unimplemented("MailService::set_backfill_paused"))
    }

    // ----- reading ---------------------------------------------------------

    /// The thread with **all bodies present**: returns from cache when
    /// complete, otherwise fetches the missing bodies first. **[network]**
    /// when bodies are missing. Offline with missing bodies returns the
    /// cached detail (bodies `None`) rather than an error if the thread
    /// itself is cached.
    fn load_thread(&self, key: &ThreadKey) -> Result<ThreadDetail>;

    /// The thread as cached, without touching the network: bodies that
    /// have not been downloaded are `None`. `None` when the thread is not
    /// cached. Lets the reader draw headers at once while
    /// [`MailService::load_thread`] fetches the bodies.
    fn load_thread_cached(&self, key: &ThreadKey) -> Result<Option<ThreadDetail>> {
        let _ = key;
        Ok(None)
    }

    /// Convert an untrusted body into display-safe blocks (pure CPU: plain
    /// text is linkified and quote-folded; HTML is parsed and reduced to an
    /// allow-list of text styles). Never fetches anything.
    fn render_body(&self, body: &MessageBody) -> RenderedBody;

    /// **(Round 4, R1)** [`MailService::render_body`] with options ("Prefer
    /// plain text"). The default ignores the options; `GmailService` and the
    /// demo provider forward to `rumomail_gmail::mime::render_body_with`,
    /// which the reader owns.
    fn render_body_with(
        &self,
        body: &MessageBody,
        options: &crate::model::RenderOptions,
    ) -> RenderedBody {
        let _ = options;
        self.render_body(body)
    }

    /// Make sure an attachment is on disk and return its path (inside the
    /// app's attachments directory, filename sanitised). **[network]** on
    /// first use. Honour `cancel` between chunks.
    fn fetch_attachment(
        &self,
        account: AccountId,
        message: &MessageId,
        part_id: &str,
        cancel: &CancelToken,
    ) -> Result<PathBuf>;

    /// Server-side search for when the local cache is incomplete: runs the
    /// Gmail query, merges the matching threads into the cache and returns
    /// them as a page (newest first). `page_token` continues a previous
    /// call. **[network]**
    fn search_remote(
        &self,
        account: AccountId,
        query: &str,
        page: &PageRequest,
        page_token: Option<&str>,
    ) -> Result<(ThreadPage, Option<String>)>;

    // ----- actions ---------------------------------------------------------

    /// Apply a user action optimistically (local cache + outbox) and return
    /// immediately with an undo receipt. Never touches the network; the
    /// worker pushes it later. Emits `ThreadsChanged` (+ `LabelsChanged`).
    fn apply(&self, action: &MailAction) -> Result<ActionReceipt>;

    /// Undo a previous action by applying the receipt's inverse actions.
    fn undo(&self, receipt: &ActionReceipt) -> Result<()>;

    /// Dismiss a failed outbox entry or cancel a pending one.
    fn cancel_mutation(&self, id: MutationId) -> Result<bool>;

    /// Queue a failed outbox entry again ("Retry" next to a failure): its
    /// change is re-applied to the cache and replayed like a new one (a
    /// failed send goes out again without an undo window). Returns `false`
    /// if `id` is not a failed entry (already retried or dismissed). The new
    /// entry has a new id; `MutationFailed` is published again if it fails
    /// again.
    ///
    /// Entries only fail when the server *refuses* them; being offline never
    /// fails an entry, so there is nothing to retry after an outage.
    fn retry_mutation(&self, id: MutationId) -> Result<bool> {
        let _ = id;
        Err(Error::Invalid(
            "retrying a failed change is not supported here".into(),
        ))
    }

    /// Retry every failed entry of the scope ("Retry all" in the Outbox),
    /// oldest first; returns how many were queued again. The default calls
    /// [`MailService::retry_mutation`] for each.
    fn retry_all_failed(&self, scope: AccountScope) -> Result<u32> {
        let mut retried = 0;
        for entry in self.store().list_mutations(scope)? {
            if entry.is_failed() && self.retry_mutation(entry.id)? {
                retried += 1;
            }
        }
        Ok(retried)
    }

    // ----- unsubscribe, block (see `crate::unsubscribe`, `crate::filters`) ----

    /// Unsubscribe using what `message` offers (`Message::unsubscribe`),
    /// best method first: RFC 8058 one-click `POST` (**[network]**, no
    /// cookies or credentials, redirects not followed), else a queued
    /// `mailto:` message, else the page is returned for the app to open.
    /// **Only ever called from an explicit user action** (the reader's
    /// Unsubscribe button after its confirmation, or the MCP `unsubscribe`
    /// tool, which always asks the user in the app first and cannot be set
    /// to "allow"); never by sync, the assistant or an agent on its own.
    /// `Error::Invalid` when the message offers nothing.
    fn unsubscribe(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
        cancel: &CancelToken,
    ) -> Result<UnsubscribeOutcome> {
        let _ = (thread, message, cancel);
        Err(Error::unimplemented("MailService::unsubscribe"))
    }

    /// Block `email` in `account`: records the local rule
    /// (`MailStore::block_sender`; the worker trashes new mail from the
    /// address) and, where the backend has server-side filters, also queues
    /// the Gmail filter. Works on every account; never fails for lack of
    /// filters. Existing mail is not touched. Emits `MailSettingsChanged`.
    fn block_sender(&self, account: AccountId, email: &str) -> Result<BlockOutcome> {
        let _ = (account, email);
        Err(Error::unimplemented("MailService::block_sender"))
    }

    /// Remove a block (and queue deletion of its Gmail filter, if any).
    /// Returns whether the sender was blocked.
    fn unblock_sender(&self, account: AccountId, email: &str) -> Result<bool> {
        let _ = (account, email);
        Err(Error::unimplemented("MailService::unblock_sender"))
    }

    // ----- contact card: VIP and block (A18) ---------------------------------
    //
    // Defaults composed from the primitives above, so every service has
    // them; a service may override to add events.

    /// Mark (or unmark) `email` as a VIP: new mail from it is always
    /// announced (`notify::should_notify_sender`). Local, every account.
    /// Returns whether anything changed.
    fn set_vip(&self, email: &str, vip: bool) -> Result<bool> {
        let address = Address::parse(email)
            .ok_or_else(|| Error::Invalid(format!("\"{email}\" is not an e-mail address.")))?;
        let email = crate::contacts::normalize_email(&address.email);
        let changed = self.store().set_vip(&email, vip)?;
        if changed {
            self.contacts_changed(vec![email]);
        }
        Ok(changed)
    }

    /// "Block" on the contact card: block `email` in each of `accounts`
    /// ([`MailService::block_sender`]: the local rule that sends new mail
    /// from the address to Trash, plus the Gmail filter where there is one)
    /// **and** move the address's existing Inbox conversations in those
    /// accounts to Trash, in one step whose [`ContactBlock`] undoes both
    /// ([`MailService::undo_block_contact`]). Accounts where blocking is
    /// refused (the address is the account's own) are skipped; the call
    /// fails only when no account could block. Never asks anything.
    fn block_contact(&self, email: &str, accounts: &[AccountId]) -> Result<ContactBlock> {
        let address = Address::parse(email)
            .ok_or_else(|| Error::Invalid(format!("\"{email}\" is not an e-mail address.")))?;
        let email = crate::contacts::normalize_email(&address.email);
        let store = self.store();
        let mut block = ContactBlock {
            email: email.clone(),
            blocked: Vec::new(),
            accounts: Vec::new(),
            server_filter: false,
            trashed: None,
        };
        let mut refused = None;
        let mut seen = Vec::new();
        for &account in accounts {
            if seen.contains(&account) {
                continue;
            }
            seen.push(account);
            let already = store.is_sender_blocked(account, &email).unwrap_or(false);
            match self.block_sender(account, &email) {
                Ok(outcome) => {
                    block.accounts.push(account);
                    if !already {
                        block.blocked.push(account);
                        block.server_filter |= outcome.server_filter;
                    }
                }
                Err(error) => refused = Some(error),
            }
        }
        if block.accounts.is_empty() {
            return Err(refused.unwrap_or_else(|| {
                Error::Invalid("There is no account to block this sender in.".into())
            }));
        }
        let threads = match inbox_threads_from(store.as_ref(), &email, &block.accounts) {
            Ok(threads) => threads,
            Err(error) => {
                self.undo_block_contact(&block).ok();
                return Err(error);
            }
        };
        if !threads.is_empty() {
            match self.apply(&MailAction::Trash { threads }) {
                Ok(receipt) => block.trashed = Some(receipt),
                Err(error) => {
                    self.undo_block_contact(&block).ok();
                    return Err(error);
                }
            }
        }
        self.contacts_changed(vec![block.email.clone()]);
        Ok(block)
    }

    /// Undo [`MailService::block_contact`]: remove the blocks it created
    /// (and their Gmail filters) and bring the conversations it trashed
    /// back.
    fn undo_block_contact(&self, block: &ContactBlock) -> Result<()> {
        let mut failed = None;
        for &account in &block.blocked {
            if let Err(error) = self.unblock_sender(account, &block.email) {
                failed = Some(error);
            }
        }
        if let Some(receipt) = &block.trashed {
            self.undo(receipt)?;
        }
        failed.map_or(Ok(()), Err)
    }

    /// "Unblock" on the contact card: remove the block of `email` in each
    /// of `accounts`. Mail already in Trash stays there. Returns in how many
    /// accounts it was blocked.
    fn unblock_contact(&self, email: &str, accounts: &[AccountId]) -> Result<usize> {
        let email = crate::contacts::normalize_email(email);
        let mut removed = 0;
        for &account in accounts {
            if self.unblock_sender(account, &email)? {
                removed += 1;
            }
        }
        if removed > 0 {
            self.contacts_changed(vec![email]);
        }
        Ok(removed)
    }

    // ----- contacts CRM (see `crate::contacts`) -------------------------------
    //
    // Local data about people: stored with `MailStore`, never queued for a
    // mail server. Each change ends in `contacts_changed`.

    /// Called after any change to people (CRM record, VIP, block, alias,
    /// suggestion visibility) with the normalised addresses concerned. A
    /// service with an event bus overrides it to publish
    /// `ServiceEvent::ContactsChanged`; the default does nothing.
    fn contacts_changed(&self, emails: Vec<String>) {
        let _ = emails;
    }

    /// Save the CRM record of a person (`MailStore::put_contact_meta`).
    /// Returns what was stored. Emits `ContactsChanged`.
    fn update_contact_meta(&self, meta: &ContactMeta) -> Result<ContactMeta> {
        if crate::contacts::normalize_email(&meta.email).is_empty() {
            return Err(Error::Invalid("A contact needs an e-mail address.".into()));
        }
        let stored = self.store().put_contact_meta(meta)?;
        self.contacts_changed(vec![stored.email.clone()]);
        Ok(stored)
    }

    /// "Add Note…": append a dated paragraph to the person's notes,
    /// creating the record if needed. Emits `ContactsChanged`.
    fn add_contact_note(&self, email: &str, text: &str) -> Result<ContactMeta> {
        if text.trim().is_empty() {
            return Err(Error::Invalid("The note is empty.".into()));
        }
        let address = Address::parse(email)
            .ok_or_else(|| Error::Invalid(format!("\"{email}\" is not an e-mail address.")))?;
        let store = self.store();
        let now = Timestamp::now();
        let mut meta = store
            .get_contact_meta(&address.email)?
            .unwrap_or_else(|| ContactMeta::new(&address.email, now));
        meta.append_note(text, now);
        self.update_contact_meta(&meta)
    }

    /// Hide `email` from composer suggestions, or show it again. Returns
    /// whether anything changed; emits `ContactsChanged` when it did.
    fn set_suggestions_hidden(&self, email: &str, hidden: bool) -> Result<bool> {
        let email = crate::contacts::normalize_email(email);
        let changed = self.store().set_suggestions_hidden(&email, hidden)?;
        if changed {
            self.contacts_changed(vec![email]);
        }
        Ok(changed)
    }

    /// Merge `alias` into `primary` (`MailStore::merge_contacts`). Emits
    /// `ContactsChanged` for both addresses.
    fn merge_contacts(&self, primary: &str, alias: &str) -> Result<()> {
        self.store().merge_contacts(primary, alias)?;
        self.contacts_changed(vec![
            crate::contacts::normalize_email(primary),
            crate::contacts::normalize_email(alias),
        ]);
        Ok(())
    }

    /// Split `alias` off its person again. Returns whether it was an alias;
    /// emits `ContactsChanged` when it was.
    fn unmerge_contact(&self, alias: &str) -> Result<bool> {
        let alias = crate::contacts::normalize_email(alias);
        let store = self.store();
        let primary = store.contact_emails(&alias)?.into_iter().next();
        let removed = store.unmerge_contact(&alias)?;
        if removed {
            let mut emails = vec![alias];
            emails.extend(primary.filter(|p| *p != emails[0]));
            self.contacts_changed(emails);
        }
        Ok(removed)
    }

    // ----- Gmail filters and vacation responder (Gmail API accounts) ---------
    //
    // Reads go to the store (`list_filters`, `vacation`). All of these
    // answer `Error::Unsupported` on IMAP accounts and `Error::MissingScope`
    // on API accounts authorised without `gmail.settings.basic`; check
    // `account_capabilities` first and show its explanation instead.

    // ----- sender identities (`crate::identity`) ----------------------------

    /// Every account's identities (see `MailStore::list_identities`).
    fn list_identities(&self, scope: AccountScope) -> Result<Vec<Identity>> {
        self.store().list_identities(scope)
    }

    /// Add or edit a manual identity (validated). Emits `AccountsChanged`.
    fn save_identity(&self, identity: &Identity) -> Result<()> {
        identity.validate()?;
        self.store().save_identity(identity)
    }

    /// Remove a manual identity. Emits `AccountsChanged`.
    fn delete_identity(&self, account: AccountId, email: &str) -> Result<bool> {
        self.store().delete_identity(account, email)
    }

    /// Make `email` the identity new mail of `account` starts from (`None`
    /// = back to the server's default). Emits `AccountsChanged`.
    fn set_default_identity(&self, account: AccountId, email: Option<&str>) -> Result<()> {
        self.store().set_default_identity(account, email)
    }

    /// **[network]** Import the account's send-as addresses from the server
    /// (Gmail API accounts; a no-op elsewhere). Emits `AccountsChanged`
    /// when something changed. Also done by the sync worker, at most every
    /// few hours.
    fn refresh_identities(&self, account: AccountId) -> Result<()> {
        let _ = account;
        Ok(())
    }

    /// Download filters and vacation settings into the store.
    /// **[network]** Emits `MailSettingsChanged` when something changed.
    fn refresh_mail_settings(&self, account: AccountId) -> Result<()> {
        let _ = account;
        Err(Error::unimplemented("MailService::refresh_mail_settings"))
    }

    /// Create a filter (validated with `FilterSpec::validate`; optimistic,
    /// queued). The returned filter has a `local:` id until Gmail assigns
    /// one. Editing a filter is `delete_filter` + `create_filter`.
    fn create_filter(&self, account: AccountId, spec: &FilterSpec) -> Result<Filter> {
        let _ = (account, spec);
        Err(Error::unimplemented("MailService::create_filter"))
    }

    /// Delete a filter (optimistic, queued). A blocked sender enforced by
    /// it keeps its local rule.
    fn delete_filter(&self, account: AccountId, id: &FilterId) -> Result<()> {
        let _ = (account, id);
        Err(Error::unimplemented("MailService::delete_filter"))
    }

    /// Replace the vacation responder settings (validated; optimistic,
    /// queued as `Mutation::UpdateVacation`).
    fn set_vacation(&self, account: AccountId, settings: &VacationSettings) -> Result<()> {
        let _ = (account, settings);
        Err(Error::unimplemented("MailService::set_vacation"))
    }

    // ----- labels ----------------------------------------------------------

    //
    // Label edits are **optimistic and queued**, like thread actions: the
    // cache changes at once, a `Mutation::{Create,Update,Delete}Label` goes
    // to the outbox, and the worker pushes it to Gmail (so they work
    // offline and replay in order with the thread changes that depend on
    // them). None of these touch the network. Each emits `LabelEdited` and
    // `LabelsChanged`; a failed push surfaces as `MutationFailed` and the
    // next label sync restores the server's truth.

    /// Create a user label. The name is validated with
    /// `labels::validate_label_name` and must not clash with an existing
    /// label of the account (`Error::Invalid`). The returned label has a
    /// `local:` id until Gmail assigns one (`LabelIdAssigned`). A nested name
    /// (`a/b`) does not require the parent to exist.
    fn create_label(&self, account: AccountId, spec: &LabelSpec) -> Result<Label>;

    /// Change one user label's name, Gmail colour and/or sidebar visibility
    /// (the spec replaces all three). Does **not** rename descendants; use
    /// [`MailService::rename_label`] for renames. `Error::Invalid` for system
    /// labels, except that their `show_in_sidebar` may be changed (stored
    /// locally only; Gmail does not allow editing system labels).
    fn update_label(&self, account: AccountId, id: &LabelId, spec: &LabelSpec) -> Result<Label>;

    /// Delete a user label (not its descendants, which keep their full
    /// names). Also removes shared-label links to it.
    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<()>;

    /// Rename, nest (`b` -> `a/b`) or un-nest a user label **together with
    /// its subtree**: computes `labels::rename_plan` and queues one update
    /// per affected label. Returns the renamed label. If the label is linked
    /// to a shared label, the shared label keeps its own name.
    fn rename_label(&self, account: AccountId, id: &LabelId, new_name: &str) -> Result<Label> {
        let _ = (account, id, new_name);
        Err(Error::unimplemented("MailService::rename_label"))
    }

    /// Set (`Some`) or clear (`None`) a label's colour, locally or in Gmail;
    /// see [`ColorTarget`]. Clearing with `ColorTarget::Local` removes the
    /// override (Gmail's colour shows again); clearing with
    /// `ColorTarget::Gmail` removes the colour in Gmail.
    fn set_label_color(
        &self,
        account: AccountId,
        id: &LabelId,
        color: Option<&LabelColor>,
        target: ColorTarget,
    ) -> Result<Label> {
        let _ = (account, id, color, target);
        Err(Error::unimplemented("MailService::set_label_color"))
    }

    /// Replace a label's local preferences (colour override, notification
    /// rule). Emits `LabelEdited`.
    fn set_label_prefs(
        &self,
        account: AccountId,
        id: &LabelId,
        prefs: &LabelPrefs,
    ) -> Result<Label> {
        let _ = (account, id, prefs);
        Err(Error::unimplemented("MailService::set_label_prefs"))
    }

    // ----- shared labels (see `crate::shared`) -------------------------------
    //
    // Reads go to the store (`list_shared_labels`). Every method here emits
    // `SharedLabelsChanged` (plus `LabelsChanged` for accounts whose labels
    // were created/renamed) and never touches the network.

    /// Create a shared label and link it in each of `accounts`: in every
    /// account the user label of that name is used if it exists, otherwise
    /// one is created (queued). `accounts` may be empty. `Error::Invalid`
    /// for a bad or duplicate name.
    fn create_shared_label(
        &self,
        spec: &SharedLabelSpec,
        accounts: &[AccountId],
    ) -> Result<SharedLabel> {
        let _ = (spec, accounts);
        Err(Error::unimplemented("MailService::create_shared_label"))
    }

    /// Promote an existing user label to a shared label of the same name
    /// (and effective colour), linked to that label, and additionally link
    /// `also_link` accounts by name (find or create). If a shared label of
    /// that name already exists, the label is linked to it instead.
    fn promote_label_to_shared(
        &self,
        account: AccountId,
        label: &LabelId,
        also_link: &[AccountId],
    ) -> Result<SharedLabel> {
        let _ = (account, label, also_link);
        Err(Error::unimplemented("MailService::promote_label_to_shared"))
    }

    /// Make `account` participate. With `label = Some(id)` that label is
    /// linked (merging a differently named label is allowed); with `None`
    /// the account's label named like the shared label is used, or created.
    fn link_shared_label(
        &self,
        id: SharedLabelId,
        account: AccountId,
        label: Option<&LabelId>,
    ) -> Result<SharedLabel> {
        let _ = (id, account, label);
        Err(Error::unimplemented("MailService::link_shared_label"))
    }

    /// Stop `account` participating. Its Gmail label and the threads
    /// carrying it are untouched.
    fn unlink_shared_label(&self, id: SharedLabelId, account: AccountId) -> Result<SharedLabel> {
        let _ = (id, account);
        Err(Error::unimplemented("MailService::unlink_shared_label"))
    }

    /// Rename and/or recolour a shared label. A rename also renames every
    /// linked Gmail label (queued; a linked label whose new name would clash
    /// in its account is left alone and stays linked). With
    /// `push_color_to_gmail` the colour is also set on the linked labels in
    /// Gmail where it is in Gmail's palette (others keep theirs).
    fn update_shared_label(
        &self,
        id: SharedLabelId,
        spec: &SharedLabelSpec,
        push_color_to_gmail: bool,
    ) -> Result<SharedLabel> {
        let _ = (id, spec, push_color_to_gmail);
        Err(Error::unimplemented("MailService::update_shared_label"))
    }

    /// Change sidebar order/visibility of shared labels: `order` lists ids
    /// in the new order (ids not listed keep their relative order after).
    fn reorder_shared_labels(&self, order: &[SharedLabelId]) -> Result<()> {
        let _ = order;
        Err(Error::unimplemented("MailService::reorder_shared_labels"))
    }

    /// Delete a shared label. With `delete_gmail_labels` the linked labels
    /// are deleted in their accounts too (queued); otherwise they stay as
    /// ordinary labels.
    fn delete_shared_label(&self, id: SharedLabelId, delete_gmail_labels: bool) -> Result<()> {
        let _ = (id, delete_gmail_labels);
        Err(Error::unimplemented("MailService::delete_shared_label"))
    }

    /// Same-named labels across accounts that could be merged, and existing
    /// shared labels that could absorb another account's label. Pure read;
    /// the default implementation is complete.
    fn shared_label_suggestions(&self) -> Result<Vec<SharedLabelSuggestion>> {
        let store = self.store();
        let mut labels = Vec::new();
        for account in store.list_accounts()? {
            labels.extend(store.list_labels(account.id)?);
        }
        let shared = store.list_shared_labels()?;
        Ok(crate::shared::suggest_shared_labels(&labels, &shared))
    }

    /// Accept a suggestion: create the shared label (or extend the existing
    /// one) and link exactly the suggested members.
    fn accept_shared_label_suggestion(
        &self,
        suggestion: &SharedLabelSuggestion,
    ) -> Result<SharedLabel> {
        let _ = suggestion;
        Err(Error::unimplemented(
            "MailService::accept_shared_label_suggestion",
        ))
    }

    // ----- channels (see `crate::channels`) ----------------------------------
    //
    // Reads go to the store. Channels are local to this Mac: nothing here
    // writes to the mail server. Every method publishes `ChannelsChanged`
    // (and `ThreadsChanged` for mail that moved).

    /// Create the starter channels if there is no channel yet.
    fn ensure_starter_channels(&self) -> Result<()> {
        if self.store().ensure_starter_channels()? {
            self.channels_changed(Vec::new());
        }
        Ok(())
    }

    fn create_channel(
        &self,
        spec: &crate::channels::ChannelSpec,
    ) -> Result<crate::channels::Channel> {
        let channel = self.store().create_channel(spec)?;
        self.channels_changed(Vec::new());
        Ok(channel)
    }

    fn update_channel(
        &self,
        id: crate::ids::ChannelId,
        spec: &crate::channels::ChannelSpec,
    ) -> Result<crate::channels::Channel> {
        let channel = self.store().update_channel(id, spec)?;
        self.channels_changed(Vec::new());
        Ok(channel)
    }

    fn delete_channel(&self, id: crate::ids::ChannelId) -> Result<()> {
        let changes = self.store().delete_channel(id)?;
        self.channels_changed(changes);
        Ok(())
    }

    fn file_threads(
        &self,
        threads: &[(ThreadKey, crate::ids::ChannelId)],
        by: crate::channels::FiledBy,
    ) -> Result<()> {
        let changes = self.store().file_threads(threads, by)?;
        self.channels_changed(changes);
        Ok(())
    }

    /// Have everything the user did not file themselves sorted again.
    fn unfile_sorted(&self) -> Result<()> {
        let changes = self.store().unfile_sorted()?;
        self.channels_changed(changes);
        Ok(())
    }

    /// Save what the sorter learned about the channels
    /// (`MailStore::save_channel_notes`).
    fn save_channel_notes(
        &self,
        notes: &[(crate::ids::ChannelId, String)],
        upto: crate::time::Timestamp,
    ) -> Result<()> {
        self.store().save_channel_notes(notes, upto)?;
        self.channels_changed(Vec::new());
        Ok(())
    }

    /// Tell subscribers that channels changed. Services with an event bus
    /// publish `ThreadsChanged` per change set, then `ChannelsChanged`.
    fn channels_changed(&self, changes: Vec<crate::store::ChangeSet>) {
        let _ = changes;
    }

    // ----- composing -------------------------------------------------------

    /// A fresh blank draft (`local:` id, signature applied) stored locally.
    fn new_draft(&self, account: AccountId) -> Result<Draft>;

    /// A draft replying to (`ComposeMode::Reply`/`ReplyAll`) or forwarding
    /// (`Forward`) `message`: recipients, subject, threading headers and
    /// the quoted original are filled in. The message's body must be cached
    /// (call `load_thread` first); otherwise the quote is empty.
    fn new_reply(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
        mode: crate::model::ComposeMode,
    ) -> Result<Draft>;

    /// Persist draft edits locally and queue an upload to Gmail Drafts
    /// (coalesced). Cheap enough to call on a debounce while typing.
    /// Sets `updated_at`.
    fn save_draft(&self, draft: &Draft) -> Result<()>;

    /// Delete a draft locally and (queued) on the server.
    fn discard_draft(&self, account: AccountId, id: &DraftId) -> Result<()>;

    /// Validate (at least one valid recipient, attachments readable, size
    /// under Gmail's 25 MB limit), save, and queue the send after the
    /// configured undo window. Returns immediately. `Error::Invalid` with a
    /// user-presentable message when validation fails.
    fn send_draft(&self, draft: &Draft) -> Result<SendReceipt>;

    /// Cancel a queued send within the undo window; the draft stays.
    /// Returns false if it has already been sent.
    fn undo_send(&self, receipt: &SendReceipt) -> Result<bool>;

    /// "Send later": validate like [`MailService::send_draft`] plus
    /// [`validate_send_time`], save, and queue `Mutation::SendScheduled`
    /// due at `send_at`. The draft stays in Drafts (and is listed under
    /// "Scheduled") until it leaves. The entry lives in the local outbox:
    /// it survives restarts and is sent when RumoMail is running at or after
    /// `send_at`. Scheduling an already scheduled draft reschedules it.
    /// Emits `OutboxChanged` and `DraftsChanged`.
    fn schedule_send(&self, draft: &Draft, send_at: Timestamp) -> Result<SendReceipt> {
        let _ = (draft, send_at);
        Err(Error::unimplemented("MailService::schedule_send"))
    }

    /// Cancel a scheduled send; the draft stays and can be edited (opening
    /// a scheduled draft in the composer calls this first). Returns false
    /// if it was not scheduled or has already been sent.
    fn cancel_scheduled_send(&self, account: AccountId, draft: &DraftId) -> Result<bool> {
        let _ = (account, draft);
        Err(Error::unimplemented("MailService::cancel_scheduled_send"))
    }

    /// Move a scheduled send to another time (atomic: never both, never
    /// neither). `Error::NotFound` if the draft is not scheduled.
    fn reschedule_send(
        &self,
        account: AccountId,
        draft: &DraftId,
        send_at: Timestamp,
    ) -> Result<SendReceipt> {
        let _ = (account, draft, send_at);
        Err(Error::unimplemented("MailService::reschedule_send"))
    }

    /// Scheduled sends of the scope, soonest first. Pure store read; the
    /// default implementation is complete.
    fn list_scheduled(&self, scope: AccountScope) -> Result<Vec<ScheduledSend>> {
        let mut out: Vec<ScheduledSend> = self
            .store()
            .list_mutations(scope)?
            .into_iter()
            .filter(|entry| !entry.is_failed())
            .filter_map(|entry| match &entry.mutation {
                Mutation::SendScheduled { draft_id, send_at } => Some(ScheduledSend {
                    account_id: entry.account_id,
                    draft_id: draft_id.clone(),
                    mutation_id: entry.id,
                    send_at: *send_at,
                }),
                _ => None,
            })
            .collect();
        out.sort_by_key(|s| (s.send_at, s.mutation_id));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app holds `Arc<dyn MailService>`; keep the trait object-safe.
    #[test]
    fn mail_service_is_object_safe() {
        fn _takes(_: &dyn MailService) {}
    }

    #[test]
    fn scheduled_send_times_are_bounded() {
        let now = Timestamp(1_000_000);
        assert!(validate_send_time(now, now).is_err());
        assert!(validate_send_time(Timestamp(now.0 + 59_000), now).is_err());
        assert!(validate_send_time(Timestamp(now.0 + 60_000), now).is_ok());
        assert!(validate_send_time(now.plus(MAX_SCHEDULE_AHEAD), now).is_ok());
        let too_far = now
            .plus(MAX_SCHEDULE_AHEAD)
            .plus(std::time::Duration::from_secs(1));
        assert!(matches!(
            validate_send_time(too_far, now),
            Err(Error::Invalid(_))
        ));
    }
}
