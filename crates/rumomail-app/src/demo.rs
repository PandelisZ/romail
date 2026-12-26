//! In-memory demo data provider. Owner: shell.
//!
//! Implements the three contracts the UI consumes ([`MailStore`],
//! [`MailService`], [`AiEngine`]) entirely in memory with generated,
//! realistic mail for three accounts, so the UI runs and is testable without
//! SQLite, the network or Roder.
//!
//! This is **not** the `rumomail --demo` of `ARCHITECTURE.md` §10 (mock Gmail
//! server + real OAuth/sync/SQLite); that one lives in
//! `crate::integration::backend`. This provider is the fake for
//! `#[gpui::test]` view tests and is never used by the running app.
//!
//! What is real: thread/label membership rules (trash/spam, All Mail),
//! newest-first ordering and all three paging modes, label counts, optimistic
//! actions with exact undo receipts, drafts, reply/forward drafts, send and
//! undo-send, label create/rename/delete, contacts, service events.
//!
//! What is simplified: search is a case-insensitive substring match over
//! subject, snippet, participants and body (no operators); bodies are plain
//! text; there is no outbox (actions "succeed" immediately) and no sync;
//! `apply_remote_batch`, attachments and OAuth report that they are
//! unavailable. The AI engine streams canned text built from the request.

use parking_lot::Mutex;
use rumomail_core::ai::{
    AiEngine, AiEvent, AiOutput, AiRequest, AiStatus, AiStream, AiTask, AiThread, TriageAction,
    TriagePriority, TriageSuggestion,
};
use rumomail_core::backend::{LabelSpec, RemoteLabel};
use rumomail_core::channels::{Channel, ChannelSpec, FiledBy};
use rumomail_core::identity::Identity;
use rumomail_core::ids::ChannelId;
use rumomail_core::labels::{label_names_match, rename_plan, validate_label_name};
use rumomail_core::mcp::McpAuditEntry;
use rumomail_core::model::{LabelColor, LabelPrefs};
use rumomail_core::mutation::{
    ActionReceipt, LabelDelta, MailAction, Mutation, MutationState, PendingMutation,
};
use rumomail_core::query::{
    AccountScope, MailboxView, PageRequest, PageStart, ThreadCursor, ThreadPage, ThreadQuery,
};
use rumomail_core::service::{AuthFlow, ColorTarget, MailService, SendReceipt};
use rumomail_core::shared::{
    SharedLabel, SharedLabelLink, SharedLabelSpec, SharedLabelSuggestion, resolve_shared_delta,
};
use rumomail_core::store::{ChangeSet, LocalMutationResult, MailStore, RemoteBatch, StoreStats};
use rumomail_core::{
    Account, AccountId, Address, Attachment, AttachmentId, BodyBlock, CancelToken, ComposeMode,
    Draft, DraftId, Error, EventBus, Label, LabelId, LabelKind, Message, MessageBody, MessageId,
    MessageWithBody, MutationId, NewAccount, RenderedBody, Result, ServiceEvent, SharedLabelId,
    SyncState, SyncStatus, TextSpan, ThreadDetail, ThreadId, ThreadKey, ThreadSummary, Timestamp,
    forward_subject, reply_recipients, reply_subject, system_labels,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

/// How many generated threads each demo account gets by default. Enough that
/// a non-virtualised list would be visibly slow.
pub const DEFAULT_THREADS_PER_ACCOUNT: usize = 2_000;

/// "Sun, Dec 20, 2026 at 5:36 PM" in local time, as the Gmail service
/// writes it in a reply's attribution.
fn attribution_date(ts: Timestamp) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ts.as_millis())
        .single()
        .map(|date| date.format("%a, %b %-d, %Y at %-I:%M %p").to_string())
        .unwrap_or_default()
}

const UNSUPPORTED: &str = "not available with the in-memory demo provider";

// ---------------------------------------------------------------------------
// Data
// ---------------------------------------------------------------------------

mod channels;
mod crm;
mod r3;

struct DemoThread {
    summary: ThreadSummary,
    /// Oldest first.
    messages: Vec<(Message, MessageBody)>,
}

#[derive(Default)]
struct Data {
    accounts: Vec<Account>,
    /// Label definitions; counts are computed on read.
    labels: HashMap<AccountId, Vec<RemoteLabel>>,
    /// Local label preferences (colour override, notification rule).
    label_prefs: HashMap<(AccountId, LabelId), LabelPrefs>,
    /// Shared labels in sidebar order; counts are computed on read.
    shared: Vec<SharedLabel>,
    /// MCP audit trail, oldest first.
    audit: Vec<McpAuditEntry>,
    /// Sorted newest first: `(last_date, account_id, thread_id)` descending.
    threads: Vec<DemoThread>,
    drafts: Vec<Draft>,
    settings: HashMap<String, String>,
    sync: HashMap<AccountId, SyncState>,
    /// Sends inside the undo window: mutation id -> (draft, sent message).
    sent: HashMap<i64, (Draft, ThreadKey, MessageId)>,
    /// Snooze, outbox, blocked senders and the rest of round 3 (`r3.rs`).
    r3: r3::Extra,
    /// The contacts CRM (`crm.rs`).
    crm: crm::Crm,
    channels: channels::Channels,
    /// Sender identities besides the accounts' own addresses.
    identities: Vec<Identity>,
}

struct Inner {
    data: Mutex<Data>,
    bus: EventBus<ServiceEvent>,
    next_id: AtomicI64,
}

impl Inner {
    fn next_id(&self) -> i64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

/// The in-memory provider. Cheap to clone; all clones share the same data.
#[derive(Clone)]
pub struct DemoProvider {
    inner: Arc<Inner>,
}

impl DemoProvider {
    /// Three accounts with [`DEFAULT_THREADS_PER_ACCOUNT`] threads each.
    pub fn new() -> Self {
        Self::with_size(DEFAULT_THREADS_PER_ACCOUNT)
    }

    /// Three accounts with about `threads_per_account` threads each (the
    /// third, smaller account gets a quarter). Deterministic apart from
    /// timestamps, which are relative to now.
    pub fn with_size(threads_per_account: usize) -> Self {
        Self::with_size_at(threads_per_account, Timestamp::now())
    }

    /// [`Self::with_size`], with timestamps relative to `now`.
    pub fn with_size_at(threads_per_account: usize, now: Timestamp) -> Self {
        let provider = Self::empty();
        seed(&mut provider.inner.data.lock(), threads_per_account, now);
        provider
    }

    /// No accounts at all (first-run / onboarding state).
    pub fn empty() -> Self {
        Self {
            inner: Arc::new(Inner {
                data: Mutex::new(Data::default()),
                bus: EventBus::new(),
                // Above every seeded account and label id.
                next_id: AtomicI64::new(1_000),
            }),
        }
    }

    pub fn store(&self) -> Arc<dyn MailStore> {
        Arc::new(self.clone())
    }

    pub fn service(&self) -> Arc<dyn MailService> {
        Arc::new(self.clone())
    }

    /// Publish an event as the service would (tests use this to simulate
    /// sync activity).
    /// A new draft of `account` sent as `identity` (its signature, or the
    /// account's).
    fn new_draft_as(&self, account: AccountId, identity: Option<&Identity>) -> Result<Draft> {
        let record = self.inner.data.lock().account(account)?.clone();
        let mut draft = Draft::new(
            DraftId::new(format!("local:demo-{}", self.inner.next_id())),
            account,
        );
        let signature = identity.map_or(record.signature.as_str(), |i| {
            i.signature_or(&record.signature)
        });
        if !signature.is_empty() {
            draft.body = format!("\n\n{signature}");
        }
        if let Some(identity) = identity {
            draft.set_identity(
                Some(identity.from_address(Some(&record))),
                identity.reply_to_address(),
            );
        }
        MailStore::save_draft(self, &draft)?;
        Ok(draft)
    }

    pub fn publish(&self, event: ServiceEvent) {
        self.inner.bus.publish(event);
    }
}

impl Default for DemoProvider {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Membership and summaries (same rules as the SQLite store)
// ---------------------------------------------------------------------------

fn contributes(message: &Message, label: &str) -> bool {
    use system_labels::*;
    if message.has_label(TRASH) {
        return label == TRASH;
    }
    if message.has_label(SPAM) {
        return label == SPAM;
    }
    label == ALL_MAIL || message.has_label(label)
}

fn thread_in_label(thread: &DemoThread, label: &str) -> bool {
    thread.messages.iter().any(|(m, _)| contributes(m, label))
}

fn thread_unread_in_label(thread: &DemoThread, label: &str) -> bool {
    thread
        .messages
        .iter()
        .any(|(m, _)| contributes(m, label) && m.is_unread())
}

fn summarize(key: ThreadKey, messages: &[(Message, MessageBody)]) -> ThreadSummary {
    use system_labels::*;
    let live: Vec<&Message> = messages
        .iter()
        .map(|(m, _)| m)
        .filter(|m| !m.has_label(TRASH) && !m.has_label(SPAM))
        .collect();
    let view: Vec<&Message> = if live.is_empty() {
        messages.iter().map(|(m, _)| m).collect()
    } else {
        live
    };
    let mut participants: Vec<Address> = Vec::new();
    let mut label_ids: Vec<LabelId> = Vec::new();
    for message in &view {
        if !participants
            .iter()
            .any(|p| p.same_mailbox(&message.from.email))
        {
            participants.push(message.from.clone());
        }
        for label in &message.label_ids {
            if !label_ids.contains(label) {
                label_ids.push(label.clone());
            }
        }
    }
    let newest = view.iter().max_by_key(|m| m.date);
    ThreadSummary {
        local: Default::default(),
        key,
        subject: view.first().map(|m| m.subject.clone()).unwrap_or_default(),
        snippet: newest.map(|m| m.snippet.clone()).unwrap_or_default(),
        participants,
        last_date: newest.map(|m| m.date).unwrap_or_default(),
        message_count: view.len() as u32,
        unread: view.iter().any(|m| m.is_unread()),
        starred: view.iter().any(|m| m.is_starred()),
        important: view.iter().any(|m| m.has_label(IMPORTANT)),
        has_attachments: view.iter().any(|m| m.attachments.iter().any(|a| !a.inline)),
        has_draft: view.iter().any(|m| m.is_draft()),
        label_ids,
    }
}

/// A search with operators (`from:`, `in:`, `newer_than:`…), roughly as
/// the store answers it: every term must match.
fn search_operators(thread: &DemoThread, query: &str) -> bool {
    use rumomail_core::search::{Filter, Flag, Mailbox, SearchQuery};
    let parsed = SearchQuery::parse(query);
    let now = Timestamp::now().0;
    let day = 24 * 3600 * 1000;
    let has = |text: &str, needle: &str| text.to_lowercase().contains(&needle.to_lowercase());
    let anywhere = parsed.terms.iter().any(|t| {
        matches!(
            t.filter,
            Filter::In(Mailbox::Anywhere | Mailbox::Trash | Mailbox::Spam)
        )
    });
    if !anywhere
        && (thread_in_label(thread, system_labels::TRASH)
            || thread_in_label(thread, system_labels::SPAM))
    {
        return false;
    }
    parsed.terms.iter().all(|term| {
        let messages = || thread.messages.iter().map(|(m, _)| m);
        let hit = match &term.filter {
            Filter::From(who) => messages().any(|m| has(&m.from.email, who)),
            Filter::To(who) => {
                messages().any(|m| m.to.iter().chain(&m.cc).any(|a| has(&a.email, who)))
            }
            Filter::Subject(words) => words
                .split_whitespace()
                .all(|w| has(&thread.summary.subject, w)),
            Filter::Text(text) | Filter::Phrase(text) => {
                has(&thread.summary.subject, text) || has(&thread.summary.snippet, text)
            }
            Filter::In(mailbox) => mailbox
                .label_id()
                .is_none_or(|id| thread_in_label(thread, id)),
            Filter::Label(label) => thread_in_label(thread, label),
            Filter::Is(Flag::Unread) => thread.summary.unread,
            Filter::Is(Flag::Read) => !thread.summary.unread,
            Filter::Is(Flag::Starred) => thread.summary.starred,
            Filter::Is(Flag::Important) => thread.summary.important,
            Filter::NewerThanDays(days) => {
                messages().any(|m| m.date.0 >= now - i64::from(*days) * day)
            }
            Filter::OlderThanDays(days) => {
                messages().any(|m| m.date.0 < now - i64::from(*days) * day)
            }
            Filter::After(t) => messages().any(|m| m.date >= *t),
            Filter::Before(t) => messages().any(|m| m.date < *t),
            Filter::HasAttachment => thread.summary.has_attachments,
            Filter::Cc(_) | Filter::Bcc(_) | Filter::Filename(_) => false,
        };
        hit != term.negated
    })
}

fn sort_key(summary: &ThreadSummary) -> (Timestamp, AccountId, &ThreadId) {
    (
        // A thread back from a snooze sorts by when it came back.
        summary.sort_date(),
        summary.key.account_id,
        &summary.key.thread_id,
    )
}

impl Data {
    fn sort(&mut self) {
        self.threads
            .sort_by(|a, b| sort_key(&b.summary).cmp(&sort_key(&a.summary)));
    }

    fn thread_mut(&mut self, key: &ThreadKey) -> Option<&mut DemoThread> {
        self.threads.iter_mut().find(|t| &t.summary.key == key)
    }

    fn thread(&self, key: &ThreadKey) -> Option<&DemoThread> {
        self.threads.iter().find(|t| &t.summary.key == key)
    }

    fn matches(&self, thread: &DemoThread, query: &ThreadQuery, needle: Option<&str>) -> bool {
        if !query.scope.includes(thread.summary.key.account_id) {
            return false;
        }
        match &query.view {
            MailboxView::Reserved(_) | MailboxView::Contact(_) | MailboxView::Waiting { .. } => {
                self.matches_r3(thread, &query.view)
            }
            MailboxView::Label(label) => thread_in_label(thread, label.as_str()),
            MailboxView::Channel(id) => {
                let filed = self.channels.filed.get(&thread.summary.key);
                filed.is_some_and(|(channel, _)| channel == id)
                    && thread_in_label(thread, system_labels::INBOX)
            }
            MailboxView::SharedLabel(id) => self
                .shared
                .iter()
                .find(|s| s.id == *id)
                .and_then(|s| s.label_in(thread.summary.key.account_id))
                .is_some_and(|label| thread_in_label(thread, label.as_str())),
            MailboxView::Search(_) => {
                let Some(needle) = needle else { return false };
                if needle.contains(':') {
                    return search_operators(thread, needle);
                }
                if !thread_in_label(thread, system_labels::ALL_MAIL) {
                    return false;
                }
                let hit = |text: &str| text.to_lowercase().contains(needle);
                hit(&thread.summary.subject)
                    || hit(&thread.summary.snippet)
                    || thread
                        .summary
                        .participants
                        .iter()
                        .any(|p| hit(p.display()) || hit(&p.email))
                    || thread
                        .messages
                        .iter()
                        .any(|(_, body)| body.plain.as_deref().is_some_and(hit))
            }
        }
    }

    fn filtered<'a>(&'a self, query: &'a ThreadQuery) -> impl Iterator<Item = &'a DemoThread> {
        let needle = match &query.view {
            MailboxView::Search(text) => {
                let needle = text.trim().to_lowercase();
                (!needle.is_empty()).then_some(needle)
            }
            MailboxView::Label(_)
            | MailboxView::SharedLabel(_)
            | MailboxView::Reserved(_)
            | MailboxView::Contact(_)
            | MailboxView::Channel(_)
            | MailboxView::Waiting { .. } => None,
        };
        self.threads
            .iter()
            .filter(move |thread| self.matches(thread, query, needle.as_deref()))
    }

    /// Apply `delta` to every message of the thread (or only to `only`).
    /// Returns the labels whose membership may have changed.
    fn apply_delta(
        &mut self,
        key: &ThreadKey,
        delta: &LabelDelta,
        only: Option<&MessageId>,
    ) -> bool {
        let Some(thread) = self.thread_mut(key) else {
            return false;
        };
        let mut changed = false;
        for (message, _) in &mut thread.messages {
            if only.is_none_or(|id| id == &message.id) {
                changed |= delta.apply_to(&mut message.label_ids);
            }
        }
        if changed {
            thread.resummarize();
        }
        changed
    }

    fn label_counts(&self, account: AccountId, label: &str) -> (u32, u32) {
        let mut total = 0;
        let mut unread = 0;
        for thread in &self.threads {
            if thread.summary.key.account_id == account && thread_in_label(thread, label) {
                total += 1;
                if thread_unread_in_label(thread, label) {
                    unread += 1;
                }
            }
        }
        (total, unread)
    }

    fn label_with_counts(&self, account: AccountId, label: &RemoteLabel) -> Label {
        let (threads_total, threads_unread) = self.label_counts(account, label.id.as_str());
        Label {
            account_id: account,
            id: label.id.clone(),
            name: label.name.clone(),
            kind: label.kind,
            color: label.color.clone(),
            show_in_sidebar: label.show_in_sidebar,
            threads_total,
            threads_unread,
            local: self
                .label_prefs
                .get(&(account, label.id.clone()))
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// A shared label with its counts summed over the linked labels.
    fn shared_with_counts(&self, shared: &SharedLabel) -> SharedLabel {
        let mut out = shared.clone();
        out.threads_total = 0;
        out.threads_unread = 0;
        for link in &shared.links {
            let (total, unread) = self.label_counts(link.account_id, link.label_id.as_str());
            out.threads_total += total;
            out.threads_unread += unread;
        }
        out
    }

    fn shared_mut(&mut self, id: SharedLabelId) -> Result<&mut SharedLabel> {
        self.shared
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| Error::not_found(format!("shared label {id}")))
    }

    fn user_labels(&self, account: AccountId) -> impl Iterator<Item = &RemoteLabel> {
        self.labels
            .get(&account)
            .into_iter()
            .flatten()
            .filter(|l| l.kind == LabelKind::User)
    }

    fn renumber_shared(&mut self) {
        for (position, shared) in self.shared.iter_mut().enumerate() {
            shared.position = position as u32;
        }
    }

    fn account(&self, id: AccountId) -> Result<&Account> {
        self.accounts
            .iter()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::not_found(format!("account {id}")))
    }
}

fn changes_for(account: AccountId, threads: Vec<ThreadId>, labels: &LabelDelta) -> ChangeSet {
    let mut changes = ChangeSet::empty(account);
    changes.threads_changed = threads;
    changes.labels_changed = labels.add.iter().chain(&labels.remove).cloned().collect();
    changes
}

// ---------------------------------------------------------------------------
// MailStore
// ---------------------------------------------------------------------------

impl MailStore for DemoProvider {
    fn list_accounts(&self) -> Result<Vec<Account>> {
        let mut accounts = self.inner.data.lock().accounts.clone();
        accounts.sort_by_key(|a| a.position);
        Ok(accounts)
    }

    fn get_account(&self, id: AccountId) -> Result<Option<Account>> {
        Ok(self
            .inner
            .data
            .lock()
            .accounts
            .iter()
            .find(|a| a.id == id)
            .cloned())
    }

    fn find_account_by_email(&self, email: &str) -> Result<Option<Account>> {
        Ok(self
            .inner
            .data
            .lock()
            .accounts
            .iter()
            .find(|a| a.email.eq_ignore_ascii_case(email.trim()))
            .cloned())
    }

    fn insert_account(&self, new: &NewAccount) -> Result<Account> {
        let mut data = self.inner.data.lock();
        let email = new.email.trim().to_lowercase();
        if data.accounts.iter().any(|a| a.email == email) {
            return Err(Error::Invalid(format!("account {email} already exists")));
        }
        let color_index = (0..=u8::MAX)
            .find(|ix| !data.accounts.iter().any(|a| a.color_index == *ix))
            .unwrap_or(0);
        let account = Account {
            connection: Default::default(),
            id: AccountId(self.inner.next_id()),
            email,
            display_name: new.display_name.clone(),
            position: data.accounts.len() as u32,
            color_index,
            alias: None,
            color: None,
            notify: rumomail_core::notify::NotifyRule::default(),
            signature: String::new(),
            authenticated: true,
            created_at: Timestamp::now(),
        };
        data.labels.insert(account.id, system_label_set());
        data.accounts.push(account.clone());
        Ok(account)
    }

    fn update_account(&self, account: &Account) -> Result<()> {
        let mut data = self.inner.data.lock();
        let slot = data
            .accounts
            .iter_mut()
            .find(|a| a.id == account.id)
            .ok_or_else(|| Error::not_found(format!("account {}", account.id)))?;
        slot.display_name = account.display_name.clone();
        slot.position = account.position;
        slot.color_index = account.color_index;
        slot.alias = account.alias.as_deref().and_then(Account::normalize_alias);
        slot.color = account
            .color
            .as_deref()
            .and_then(rumomail_core::color::normalize_hex);
        slot.notify = account.notify;
        slot.signature = account.signature.clone();
        slot.authenticated = account.authenticated;
        Ok(())
    }

    fn delete_account(&self, id: AccountId) -> Result<()> {
        let mut data = self.inner.data.lock();
        data.accounts.retain(|a| a.id != id);
        data.accounts.sort_by_key(|a| a.position);
        for (position, account) in data.accounts.iter_mut().enumerate() {
            account.position = position as u32;
        }
        data.labels.remove(&id);
        data.label_prefs.retain(|(account, _), _| *account != id);
        for shared in &mut data.shared {
            shared.links.retain(|l| l.account_id != id);
        }
        data.sync.remove(&id);
        data.threads.retain(|t| t.summary.key.account_id != id);
        data.drafts.retain(|d| d.account_id != id);
        Ok(())
    }

    fn sync_state(&self, account: AccountId) -> Result<SyncState> {
        Ok(self
            .inner
            .data
            .lock()
            .sync
            .get(&account)
            .cloned()
            .unwrap_or_default())
    }

    fn set_sync_state(&self, account: AccountId, state: &SyncState) -> Result<()> {
        self.inner.data.lock().sync.insert(account, state.clone());
        Ok(())
    }

    fn list_labels(&self, account: AccountId) -> Result<Vec<Label>> {
        let data = self.inner.data.lock();
        let mut labels: Vec<Label> = data
            .labels
            .get(&account)
            .map(|labels| {
                labels
                    .iter()
                    .map(|label| data.label_with_counts(account, label))
                    .collect()
            })
            .unwrap_or_default();
        labels.sort_by_key(|label| {
            (
                system_label_rank(label.id.as_str()),
                label.name.to_lowercase(),
            )
        });
        Ok(labels)
    }

    fn get_label(&self, account: AccountId, id: &LabelId) -> Result<Option<Label>> {
        let data = self.inner.data.lock();
        Ok(data
            .labels
            .get(&account)
            .and_then(|labels| labels.iter().find(|l| &l.id == id))
            .map(|label| data.label_with_counts(account, label)))
    }

    fn replace_labels(&self, account: AccountId, labels: &[RemoteLabel]) -> Result<bool> {
        let mut data = self.inner.data.lock();
        let changed = data.labels.get(&account).map(Vec::as_slice) != Some(labels);
        data.labels.insert(account, labels.to_vec());
        Ok(changed)
    }

    fn upsert_label(&self, account: AccountId, label: &RemoteLabel) -> Result<()> {
        let mut data = self.inner.data.lock();
        let labels = data.labels.entry(account).or_default();
        match labels.iter_mut().find(|l| l.id == label.id) {
            Some(slot) => *slot = label.clone(),
            None => labels.push(label.clone()),
        }
        Ok(())
    }

    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<ChangeSet> {
        let mut data = self.inner.data.lock();
        if let Some(labels) = data.labels.get_mut(&account) {
            labels.retain(|l| &l.id != id);
        }
        data.label_prefs.remove(&(account, id.clone()));
        for shared in &mut data.shared {
            shared
                .links
                .retain(|l| !(l.account_id == account && &l.label_id == id));
        }
        let delta = LabelDelta {
            add: Vec::new(),
            remove: vec![id.clone()],
        };
        let keys: Vec<ThreadKey> = data
            .threads
            .iter()
            .filter(|t| t.summary.key.account_id == account && t.summary.has_label(id.as_str()))
            .map(|t| t.summary.key.clone())
            .collect();
        let mut touched = Vec::new();
        for key in keys {
            if data.apply_delta(&key, &delta, None) {
                touched.push(key.thread_id);
            }
        }
        Ok(changes_for(account, touched, &delta))
    }

    fn set_label_prefs(&self, account: AccountId, id: &LabelId, prefs: &LabelPrefs) -> Result<()> {
        let mut data = self.inner.data.lock();
        let exists = data
            .labels
            .get(&account)
            .is_some_and(|labels| labels.iter().any(|l| &l.id == id));
        if !exists {
            return Err(Error::not_found(format!("label {id}")));
        }
        if *prefs == LabelPrefs::default() {
            data.label_prefs.remove(&(account, id.clone()));
        } else {
            data.label_prefs
                .insert((account, id.clone()), prefs.clone());
        }
        Ok(())
    }

    fn rebind_label(
        &self,
        account: AccountId,
        local_id: &LabelId,
        remote_id: &LabelId,
    ) -> Result<ChangeSet> {
        let mut data = self.inner.data.lock();
        let label = data
            .labels
            .get_mut(&account)
            .and_then(|labels| labels.iter_mut().find(|l| &l.id == local_id))
            .ok_or_else(|| Error::not_found(format!("label {local_id}")))?;
        label.id = remote_id.clone();
        if let Some(prefs) = data.label_prefs.remove(&(account, local_id.clone())) {
            data.label_prefs.insert((account, remote_id.clone()), prefs);
        }
        for shared in &mut data.shared {
            for link in &mut shared.links {
                if link.account_id == account && &link.label_id == local_id {
                    link.label_id = remote_id.clone();
                }
            }
        }
        let mut changes = ChangeSet::empty(account);
        for thread in &mut data.threads {
            if thread.summary.key.account_id != account {
                continue;
            }
            let mut touched = false;
            for (message, _) in &mut thread.messages {
                for label in &mut message.label_ids {
                    if label == local_id {
                        *label = remote_id.clone();
                        touched = true;
                    }
                }
            }
            if touched {
                thread.resummarize();
                changes
                    .threads_changed
                    .push(thread.summary.key.thread_id.clone());
            }
        }
        changes.labels_changed = vec![local_id.clone(), remote_id.clone()];
        Ok(changes)
    }

    fn list_channels(&self, scope: AccountScope) -> Result<Vec<Channel>> {
        Ok(self.channels_in(scope))
    }

    fn ensure_starter_channels(&self) -> Result<bool> {
        Ok(self.start_channels())
    }

    fn create_channel(&self, spec: &ChannelSpec) -> Result<Channel> {
        self.new_channel(spec)
    }

    fn update_channel(&self, id: ChannelId, spec: &ChannelSpec) -> Result<Channel> {
        self.edit_channel(id, spec)
    }

    fn delete_channel(&self, id: ChannelId) -> Result<Vec<ChangeSet>> {
        Ok(self.remove_channel(id))
    }

    fn file_threads(
        &self,
        threads: &[(ThreadKey, ChannelId)],
        by: FiledBy,
    ) -> Result<Vec<ChangeSet>> {
        Ok(self.file(threads, by))
    }

    fn unfile_sorted(&self) -> Result<Vec<ChangeSet>> {
        Ok(self.unfile(|filed| filed.1 == FiledBy::Sorter))
    }

    fn channels_of(&self, threads: &[ThreadKey]) -> Result<Vec<(ThreadKey, ChannelId)>> {
        let data = self.inner.data.lock();
        Ok(threads
            .iter()
            .filter_map(|key| Some((key.clone(), data.channels.filed.get(key)?.0)))
            .collect())
    }

    fn list_shared_labels(&self) -> Result<Vec<SharedLabel>> {
        let data = self.inner.data.lock();
        Ok(data
            .shared
            .iter()
            .map(|s| data.shared_with_counts(s))
            .collect())
    }

    fn create_shared_label(&self, spec: &SharedLabelSpec) -> Result<SharedLabel> {
        let name = validate_label_name(&spec.name)?;
        let mut data = self.inner.data.lock();
        if data
            .shared
            .iter()
            .any(|s| label_names_match(&s.name, &name))
        {
            return Err(Error::Invalid(format!(
                "A shared label named \"{name}\" already exists."
            )));
        }
        let shared = SharedLabel {
            id: SharedLabelId(self.inner.next_id()),
            name,
            color: spec.color.clone(),
            position: data.shared.len() as u32,
            show_in_sidebar: true,
            links: Vec::new(),
            threads_total: 0,
            threads_unread: 0,
        };
        data.shared.push(shared.clone());
        Ok(shared)
    }

    fn update_shared_label(&self, label: &SharedLabel) -> Result<()> {
        let name = validate_label_name(&label.name)?;
        let mut data = self.inner.data.lock();
        if data
            .shared
            .iter()
            .any(|s| s.id != label.id && label_names_match(&s.name, &name))
        {
            return Err(Error::Invalid(format!(
                "A shared label named \"{name}\" already exists."
            )));
        }
        let slot = data.shared_mut(label.id)?;
        slot.name = name;
        slot.color = label.color.clone();
        slot.position = label.position;
        slot.show_in_sidebar = label.show_in_sidebar;
        data.shared.sort_by_key(|s| s.position);
        data.renumber_shared();
        Ok(())
    }

    fn delete_shared_label(&self, id: SharedLabelId) -> Result<bool> {
        let mut data = self.inner.data.lock();
        let before = data.shared.len();
        data.shared.retain(|s| s.id != id);
        data.renumber_shared();
        Ok(data.shared.len() != before)
    }

    fn link_shared_label(
        &self,
        id: SharedLabelId,
        account: AccountId,
        label: &LabelId,
    ) -> Result<()> {
        let mut data = self.inner.data.lock();
        data.account(account)?;
        if !data.user_labels(account).any(|l| &l.id == label) {
            return Err(Error::Invalid(
                "Only a user label of that account can be linked.".into(),
            ));
        }
        if data
            .shared
            .iter()
            .any(|s| s.id != id && s.links_label(account, label))
        {
            return Err(Error::Invalid(
                "That label already belongs to another shared label.".into(),
            ));
        }
        let shared = data.shared_mut(id)?;
        shared.links.retain(|l| l.account_id != account);
        shared.links.push(SharedLabelLink {
            account_id: account,
            label_id: label.clone(),
        });
        shared.links.sort_by_key(|l| l.account_id);
        Ok(())
    }

    fn unlink_shared_label(&self, id: SharedLabelId, account: AccountId) -> Result<bool> {
        let mut data = self.inner.data.lock();
        let shared = data.shared_mut(id)?;
        let before = shared.links.len();
        shared.links.retain(|l| l.account_id != account);
        Ok(shared.links.len() != before)
    }

    fn append_mcp_audit(&self, entry: &McpAuditEntry) -> Result<i64> {
        let id = self.inner.next_id();
        let mut entry = entry.clone();
        entry.id = id;
        self.inner.data.lock().audit.push(entry);
        Ok(id)
    }

    fn list_mcp_audit(&self, before: Option<i64>, limit: u32) -> Result<Vec<McpAuditEntry>> {
        let data = self.inner.data.lock();
        Ok(data
            .audit
            .iter()
            .rev()
            .filter(|e| before.is_none_or(|before| e.id < before))
            .take(limit as usize)
            .cloned()
            .collect())
    }

    fn prune_mcp_audit(&self, keep: u32) -> Result<u64> {
        let mut data = self.inner.data.lock();
        let excess = data.audit.len().saturating_sub(keep as usize);
        data.audit.drain(..excess);
        Ok(excess as u64)
    }

    fn list_threads(&self, query: &ThreadQuery, page: &PageRequest) -> Result<ThreadPage> {
        let data = self.inner.data.lock();
        let limit = page.clamped_limit() as usize;
        let rows = data.filtered(query);
        let mut threads: Vec<ThreadSummary> = match &page.start {
            PageStart::Top => rows.take(limit + 1).map(|t| t.summary.clone()).collect(),
            PageStart::Offset(offset) => rows
                .skip(*offset as usize)
                .take(limit + 1)
                .map(|t| t.summary.clone())
                .collect(),
            PageStart::After(cursor) => {
                let after = (cursor.last_date, cursor.account_id, &cursor.thread_id);
                rows.filter(|t| sort_key(&t.summary) < after)
                    .take(limit + 1)
                    .map(|t| t.summary.clone())
                    .collect()
            }
        };
        let has_more = threads.len() > limit;
        threads.truncate(limit);
        let next = has_more
            .then(|| threads.last().map(ThreadCursor::after))
            .flatten();
        Ok(ThreadPage { threads, next })
    }

    fn count_threads(&self, query: &ThreadQuery) -> Result<u64> {
        Ok(self.inner.data.lock().filtered(query).count() as u64)
    }

    fn get_thread_summaries(&self, keys: &[ThreadKey]) -> Result<Vec<ThreadSummary>> {
        let data = self.inner.data.lock();
        Ok(keys
            .iter()
            .filter_map(|key| data.thread(key).map(|t| t.summary.clone()))
            .collect())
    }

    fn thread_recipients(&self, keys: &[ThreadKey]) -> Result<Vec<(ThreadKey, Address)>> {
        let data = self.inner.data.lock();
        Ok(keys
            .iter()
            .filter_map(|key| {
                let newest = data
                    .thread(key)?
                    .messages
                    .iter()
                    .map(|(message, _)| message)
                    .max_by_key(|message| message.date)?;
                let to =
                    newest.to.iter().chain(&newest.cc).find(|a| {
                        !a.email.trim().is_empty() && !a.same_mailbox(&newest.from.email)
                    })?;
                Some((key.clone(), to.clone()))
            })
            .collect())
    }

    fn get_thread(&self, key: &ThreadKey) -> Result<Option<ThreadDetail>> {
        let data = self.inner.data.lock();
        Ok(data.thread(key).map(|thread| ThreadDetail {
            summary: thread.summary.clone(),
            messages: thread
                .messages
                .iter()
                .map(|(message, body)| MessageWithBody {
                    message: message.clone(),
                    body: Some(body.clone()),
                })
                .collect(),
        }))
    }

    fn get_message(&self, account: AccountId, id: &MessageId) -> Result<Option<Message>> {
        let data = self.inner.data.lock();
        Ok(data
            .threads
            .iter()
            .filter(|t| t.summary.key.account_id == account)
            .flat_map(|t| t.messages.iter())
            .find(|(m, _)| &m.id == id)
            .map(|(m, _)| m.clone()))
    }

    fn get_body(&self, account: AccountId, id: &MessageId) -> Result<Option<MessageBody>> {
        let data = self.inner.data.lock();
        Ok(data
            .threads
            .iter()
            .filter(|t| t.summary.key.account_id == account)
            .flat_map(|t| t.messages.iter())
            .find(|(m, _)| &m.id == id)
            .map(|(_, body)| body.clone()))
    }

    fn messages_missing_body(&self, _key: &ThreadKey) -> Result<Vec<MessageId>> {
        Ok(Vec::new())
    }

    fn apply_remote_batch(&self, _account: AccountId, _batch: &RemoteBatch) -> Result<ChangeSet> {
        Err(Error::Internal(format!(
            "apply_remote_batch is {UNSUPPORTED}"
        )))
    }

    fn put_body(&self, account: AccountId, id: &MessageId, body: &MessageBody) -> Result<()> {
        let mut data = self.inner.data.lock();
        if let Some((_, slot)) = data
            .threads
            .iter_mut()
            .filter(|t| t.summary.key.account_id == account)
            .flat_map(|t| t.messages.iter_mut())
            .find(|(m, _)| &m.id == id)
        {
            *slot = body.clone();
        }
        Ok(())
    }

    fn clear_mailbox(&self, account: AccountId) -> Result<()> {
        let mut data = self.inner.data.lock();
        data.threads.retain(|t| t.summary.key.account_id != account);
        data.sync.remove(&account);
        Ok(())
    }

    fn apply_local_mutation(
        &self,
        account: AccountId,
        mutation: &Mutation,
        _next_attempt_at: Timestamp,
    ) -> Result<LocalMutationResult> {
        let mut data = self.inner.data.lock();
        let mut changes = ChangeSet::empty(account);
        if let Some(delta) = mutation.label_delta() {
            let mut touched = Vec::new();
            for thread_id in mutation.thread_ids() {
                let key = ThreadKey::new(account, thread_id.clone());
                if data.apply_delta(&key, &delta, None) {
                    touched.push(thread_id.clone());
                }
            }
            for message_id in mutation.message_ids() {
                let key = data
                    .threads
                    .iter()
                    .find(|t| {
                        t.summary.key.account_id == account
                            && t.messages.iter().any(|(m, _)| &m.id == message_id)
                    })
                    .map(|t| t.summary.key.clone());
                if let Some(key) = key
                    && data.apply_delta(&key, &delta, Some(message_id))
                    && !touched.contains(&key.thread_id)
                {
                    touched.push(key.thread_id);
                }
            }
            changes = changes_for(account, touched, &delta);
        }
        Ok(LocalMutationResult {
            mutation_id: MutationId(self.inner.next_id()),
            changes,
        })
    }

    fn due_mutations(
        &self,
        _account: AccountId,
        _now: Timestamp,
        _limit: u32,
    ) -> Result<Vec<PendingMutation>> {
        Ok(Vec::new())
    }

    fn list_mutations(&self, scope: AccountScope) -> Result<Vec<PendingMutation>> {
        // Only sends inside their undo window are pending in the demo.
        let data = self.inner.data.lock();
        let mut pending: Vec<PendingMutation> = data
            .sent
            .iter()
            .filter(|(_, (draft, _, _))| scope.includes(draft.account_id))
            .map(|(id, (draft, _, _))| PendingMutation {
                id: MutationId(*id),
                account_id: draft.account_id,
                mutation: Mutation::SendDraft {
                    draft_id: draft.id.clone(),
                    not_before: draft.updated_at,
                },
                state: MutationState::Pending,
                created_at: draft.updated_at,
                attempts: 0,
                next_attempt_at: draft.updated_at,
                last_error: None,
                failure: None,
            })
            .collect();
        pending.extend(
            data.r3
                .outbox
                .iter()
                .filter(|entry| scope.includes(entry.account_id))
                .cloned(),
        );
        pending.sort_by_key(|p| p.id);
        Ok(pending)
    }

    fn complete_mutation(&self, id: MutationId) -> Result<()> {
        self.inner.data.lock().sent.remove(&id.0);
        Ok(())
    }

    fn retry_mutation(&self, _id: MutationId, _error: &str, _next: Timestamp) -> Result<()> {
        Ok(())
    }

    fn fail_mutation(&self, _id: MutationId, _error: &str) -> Result<()> {
        Ok(())
    }

    fn cancel_mutation(&self, id: MutationId) -> Result<bool> {
        if self.inner.data.lock().sent.remove(&id.0).is_some() {
            return Ok(true);
        }
        Ok(self.r3_cancel(id))
    }

    fn reserved_label(
        &self,
        account: AccountId,
        which: rumomail_core::labels::ReservedLabel,
    ) -> Result<Option<Label>> {
        Ok(self.r3_reserved_label(account, which))
    }

    fn list_snoozes(
        &self,
        scope: AccountScope,
    ) -> Result<Vec<rumomail_core::snooze::SnoozedThread>> {
        Ok(self.r3_list_snoozes(scope))
    }

    fn list_blocked_senders(
        &self,
        scope: AccountScope,
    ) -> Result<Vec<rumomail_core::filters::BlockedSender>> {
        Ok(self.r3_blocked(scope))
    }

    fn is_sender_blocked(&self, account: AccountId, email: &str) -> Result<bool> {
        Ok(self.r3_is_blocked(account, email))
    }

    fn list_vips(&self) -> Result<Vec<String>> {
        // The aliases of a VIP are VIPs too (as in the SQLite store).
        let mut vips = self.r3_vips();
        let aliases: Vec<String> = vips
            .iter()
            .flat_map(|vip| self.crm_emails(vip).into_iter().skip(1))
            .collect();
        vips.extend(aliases);
        vips.sort();
        vips.dedup();
        Ok(vips)
    }

    fn set_vip(&self, email: &str, vip: bool) -> Result<bool> {
        // A merged address is the person it belongs to.
        self.r3_set_vip(&self.crm_primary(email), vip)
    }

    fn is_vip(&self, email: &str) -> Result<bool> {
        let vips = self.r3_vips();
        let email = rumomail_core::contacts::normalize_email(email);
        Ok(vips.contains(&email) || vips.contains(&self.crm_primary(&email)))
    }

    fn list_contacts(
        &self,
        query: &rumomail_core::contacts::ContactQuery,
    ) -> Result<Vec<rumomail_core::contacts::Contact>> {
        Ok(self.r3_list_contacts(query))
    }

    fn get_contact(
        &self,
        scope: AccountScope,
        email: &str,
    ) -> Result<Option<rumomail_core::contacts::Contact>> {
        Ok(self.r3_get_contact(scope, email))
    }

    fn get_contact_meta(
        &self,
        email: &str,
    ) -> Result<Option<rumomail_core::contacts::ContactMeta>> {
        Ok(self.crm_get_meta(email))
    }

    fn put_contact_meta(
        &self,
        meta: &rumomail_core::contacts::ContactMeta,
    ) -> Result<rumomail_core::contacts::ContactMeta> {
        self.crm_put_meta(meta)
    }

    fn delete_contact_meta(&self, email: &str) -> Result<bool> {
        Ok(self.crm_delete_meta(email))
    }

    fn list_contact_tags(&self) -> Result<Vec<(String, u32)>> {
        Ok(self.crm_tags())
    }

    fn set_suggestions_hidden(&self, email: &str, hidden: bool) -> Result<bool> {
        self.crm_set_hidden(email, hidden)
    }

    fn merge_contacts(&self, primary: &str, alias: &str) -> Result<()> {
        self.crm_merge(primary, alias)
    }

    fn unmerge_contact(&self, alias: &str) -> Result<bool> {
        Ok(self.crm_unmerge(alias))
    }

    fn contact_emails(&self, email: &str) -> Result<Vec<String>> {
        Ok(self.crm_emails(email))
    }

    fn list_crm(
        &self,
        query: &rumomail_core::contacts::ContactQuery,
    ) -> Result<Vec<rumomail_core::contacts::CrmEntry>> {
        Ok(self.crm_list(query))
    }

    fn contact_stats(
        &self,
        scope: AccountScope,
        email: &str,
    ) -> Result<rumomail_core::contacts::ContactStats> {
        Ok(self.crm_stats(scope, email))
    }

    fn contact_attachments(
        &self,
        scope: AccountScope,
        email: &str,
        limit: u32,
    ) -> Result<Vec<rumomail_core::contacts::ContactAttachment>> {
        Ok(self.crm_attachments(scope, email, limit))
    }

    fn people_context(
        &self,
        emails: &[String],
        budget: usize,
    ) -> Result<Vec<rumomail_core::contacts::PersonContext>> {
        Ok(self.crm_people_context(emails, budget))
    }

    fn save_draft(&self, draft: &Draft) -> Result<()> {
        let mut data = self.inner.data.lock();
        match data
            .drafts
            .iter_mut()
            .find(|d| d.account_id == draft.account_id && d.id == draft.id)
        {
            Some(slot) => *slot = draft.clone(),
            None => data.drafts.push(draft.clone()),
        }
        Ok(())
    }

    fn get_draft(&self, account: AccountId, id: &DraftId) -> Result<Option<Draft>> {
        Ok(self
            .inner
            .data
            .lock()
            .drafts
            .iter()
            .find(|d| d.account_id == account && &d.id == id)
            .cloned())
    }

    fn list_drafts(&self, scope: AccountScope) -> Result<Vec<Draft>> {
        let mut drafts: Vec<Draft> = self
            .inner
            .data
            .lock()
            .drafts
            .iter()
            .filter(|d| scope.includes(d.account_id))
            .cloned()
            .collect();
        drafts.sort_by_key(|d| std::cmp::Reverse(d.updated_at));
        Ok(drafts)
    }

    fn delete_draft(&self, account: AccountId, id: &DraftId) -> Result<bool> {
        let mut data = self.inner.data.lock();
        let before = data.drafts.len();
        data.drafts
            .retain(|d| !(d.account_id == account && &d.id == id));
        Ok(data.drafts.len() != before)
    }

    fn rebind_draft(
        &self,
        account: AccountId,
        local_id: &DraftId,
        remote_id: &DraftId,
    ) -> Result<()> {
        let mut data = self.inner.data.lock();
        for draft in &mut data.drafts {
            if draft.account_id == account && &draft.id == local_id {
                draft.id = remote_id.clone();
            }
        }
        Ok(())
    }

    fn suggest_contacts(
        &self,
        scope: AccountScope,
        prefix: &str,
        limit: u32,
    ) -> Result<Vec<Address>> {
        let data = self.inner.data.lock();
        let prefix = prefix.trim().to_lowercase();
        let mut counts: Vec<(Address, u32)> = Vec::new();
        for thread in &data.threads {
            if !scope.includes(thread.summary.key.account_id) {
                continue;
            }
            for person in &thread.summary.participants {
                let matches = prefix.is_empty()
                    || person.email.to_lowercase().starts_with(&prefix)
                    || person
                        .display()
                        .to_lowercase()
                        .split_whitespace()
                        .any(|word| word.starts_with(&prefix))
                    // The user's own name for the person finds them too.
                    || data.crm.display_name(&person.email).is_some_and(|name| {
                        name.to_lowercase()
                            .split_whitespace()
                            .any(|word| word.starts_with(&prefix))
                    });
                if !matches {
                    continue;
                }
                match counts
                    .iter_mut()
                    .find(|(a, _)| a.same_mailbox(&person.email))
                {
                    Some((_, n)) => *n += 1,
                    None => counts.push((person.clone(), 1)),
                }
            }
        }
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.email.cmp(&b.0.email)));
        drop(data);
        // CRM: hidden addresses are left out. The name stays the one seen
        // in mail: a suggestion becomes a recipient in the headers.
        Ok(counts
            .into_iter()
            .map(|(address, _)| address)
            .filter(|address| !self.crm_hidden(&address.email))
            .take(limit as usize)
            .collect())
    }

    fn get_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self.inner.data.lock().settings.get(key).cloned())
    }

    fn list_identities(&self, scope: AccountScope) -> Result<Vec<Identity>> {
        let data = self.inner.data.lock();
        let mut accounts = data.accounts.clone();
        accounts.sort_by_key(|a| (a.position, a.id));
        Ok(accounts
            .iter()
            .filter(|a| scope.includes(a.id))
            .flat_map(|a| {
                let local = data
                    .settings
                    .get(&rumomail_core::identity::default_identity_key(a.id))
                    .cloned();
                rumomail_core::identity::resolve_identities(a, &data.identities, local.as_deref())
            })
            .collect())
    }

    fn save_identity(&self, identity: &Identity) -> Result<()> {
        let mut data = self.inner.data.lock();
        data.account(identity.account_id)?;
        rumomail_core::identity::memory::save(&mut data.identities, identity)
    }

    fn delete_identity(&self, account: AccountId, email: &str) -> Result<bool> {
        let mut data = self.inner.data.lock();
        let removed = rumomail_core::identity::memory::delete(&mut data.identities, account, email);
        let key = rumomail_core::identity::default_identity_key(account);
        if removed
            && data.settings.get(&key) == Some(&rumomail_core::contacts::normalize_email(email))
        {
            data.settings.remove(&key);
        }
        Ok(removed)
    }

    fn replace_remote_identities(
        &self,
        account: AccountId,
        remote: &[rumomail_core::identity::RemoteIdentity],
    ) -> Result<bool> {
        let mut data = self.inner.data.lock();
        Ok(rumomail_core::identity::memory::replace_remote(
            &mut data.identities,
            account,
            remote,
        ))
    }

    fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.inner
            .data
            .lock()
            .settings
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn delete_setting(&self, key: &str) -> Result<()> {
        self.inner.data.lock().settings.remove(key);
        Ok(())
    }

    fn stats(&self) -> Result<StoreStats> {
        let data = self.inner.data.lock();
        let messages: u64 = data.threads.iter().map(|t| t.messages.len() as u64).sum();
        Ok(StoreStats {
            accounts: data.accounts.len() as u64,
            threads: data.threads.len() as u64,
            messages,
            bodies: messages,
            pending_mutations: data.sent.len() as u64,
            db_bytes: 0,
            schema_version: 0,
        })
    }

    fn optimize(&self) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// MailService
// ---------------------------------------------------------------------------

impl DemoProvider {
    /// Apply one action to the data. Returns the inverse actions and the
    /// per-account change sets. Does not publish events.
    fn apply_action(&self, action: &MailAction) -> (Vec<MailAction>, Vec<ChangeSet>, usize) {
        use system_labels::*;
        let mut data = self.inner.data.lock();
        let existing: Vec<ThreadKey> = action
            .threads()
            .iter()
            .filter(|key| data.thread(key).is_some())
            .cloned()
            .collect();
        let before: HashMap<ThreadKey, ThreadSummary> = existing
            .iter()
            .filter_map(|key| data.thread(key).map(|t| (key.clone(), t.summary.clone())))
            .collect();

        // The label change, and for starring the single message it targets.
        let trash = LabelDelta::new(&[TRASH], &[INBOX]);
        let untrash = LabelDelta::new(&[INBOX], &[TRASH]);
        let star = LabelDelta::new(&[STARRED], &[]);
        let delta = match action {
            MailAction::Trash { .. } => trash,
            MailAction::Untrash { .. } => untrash,
            MailAction::SetStarred { starred: true, .. } => star,
            other => other.thread_delta().unwrap_or_default(),
        };
        // Starring and marking unread touch only the newest message, as Gmail does.
        let star_newest = matches!(
            action,
            MailAction::SetStarred { starred: true, .. } | MailAction::SetRead { read: false, .. }
        );

        let mut changed: Vec<ThreadKey> = Vec::new();
        for key in &existing {
            let only = if star_newest {
                data.thread(key)
                    .and_then(|t| t.messages.last().map(|(m, _)| m.id.clone()))
            } else {
                None
            };
            if data.apply_delta(key, &delta, only.as_ref()) {
                changed.push(key.clone());
            }
        }

        // Inverse actions, computed from the state before the change.
        let was = |key: &ThreadKey, f: fn(&ThreadSummary) -> bool| before.get(key).is_some_and(f);
        let split = |f: fn(&ThreadSummary) -> bool| -> (Vec<ThreadKey>, Vec<ThreadKey>) {
            changed.iter().cloned().partition(|key| was(key, f))
        };
        let mut undo = Vec::new();
        let mut push = |action: MailAction| {
            if !action.threads().is_empty() {
                undo.push(action);
            }
        };
        match action {
            MailAction::Archive { .. } => push(MailAction::Unarchive {
                threads: changed.clone(),
            }),
            MailAction::Unarchive { .. } => push(MailAction::Archive {
                threads: changed.clone(),
            }),
            MailAction::Trash { .. } => {
                let (from_inbox, elsewhere) = split(ThreadSummary::in_inbox);
                push(MailAction::Untrash {
                    threads: from_inbox,
                });
                push(MailAction::ModifyLabels {
                    threads: elsewhere,
                    delta: LabelDelta::new(&[], &[TRASH]),
                });
            }
            MailAction::Untrash { .. } => push(MailAction::Trash {
                threads: changed.clone(),
            }),
            MailAction::MarkSpam { .. } => {
                let (from_inbox, elsewhere) = split(ThreadSummary::in_inbox);
                push(MailAction::UnmarkSpam {
                    threads: from_inbox,
                });
                push(MailAction::ModifyLabels {
                    threads: elsewhere,
                    delta: LabelDelta::new(&[], &[SPAM]),
                });
            }
            MailAction::UnmarkSpam { .. } => push(MailAction::MarkSpam {
                threads: changed.clone(),
            }),
            MailAction::SetRead { read, .. } => push(MailAction::SetRead {
                threads: changed.clone(),
                read: !read,
            }),
            MailAction::SetStarred { starred, .. } => push(MailAction::SetStarred {
                threads: changed.clone(),
                starred: !starred,
            }),
            MailAction::SetImportant { important, .. } => push(MailAction::SetImportant {
                threads: changed.clone(),
                important: !important,
            }),
            MailAction::ModifyLabels { delta, .. } => push(MailAction::ModifyLabels {
                threads: changed.clone(),
                delta: delta.inverse(),
            }),
            MailAction::Move { from, to, .. } => push(MailAction::ModifyLabels {
                threads: changed.clone(),
                delta: LabelDelta {
                    add: from.iter().cloned().collect(),
                    remove: vec![to.clone()],
                },
            }),
            // Translated into per-account `ModifyLabels` by `apply` before
            // it gets here.
            MailAction::ModifySharedLabels { .. } => {}
            // Handled by `apply_r3` (`demo/r3.rs`) before it gets here.
            MailAction::Snooze { .. }
            | MailAction::Unsnooze { .. }
            | MailAction::SetMuted { .. } => {}
        }

        let mut per_account: Vec<ChangeSet> = Vec::new();
        for key in &changed {
            let slot = match per_account
                .iter_mut()
                .position(|c| c.account_id == key.account_id)
            {
                Some(ix) => &mut per_account[ix],
                None => {
                    per_account.push(changes_for(key.account_id, Vec::new(), &delta));
                    per_account.last_mut().expect("just pushed")
                }
            };
            slot.threads_changed.push(key.thread_id.clone());
        }
        let affected = changed.len();
        (undo, per_account, affected)
    }

    fn publish_changes(&self, changes: Vec<ChangeSet>) {
        for change in changes {
            let account_id = change.account_id;
            self.inner
                .bus
                .publish(ServiceEvent::ThreadsChanged { changes: change });
            self.inner
                .bus
                .publish(ServiceEvent::LabelsChanged { account_id });
        }
    }

    fn user_label(&self, account: AccountId, id: &LabelId) -> Result<RemoteLabel> {
        self.inner
            .data
            .lock()
            .labels
            .get(&account)
            .and_then(|labels| labels.iter().find(|l| &l.id == id))
            .filter(|label| label.kind == LabelKind::User)
            .cloned()
            .ok_or_else(|| Error::not_found(format!("user label {id}")))
    }

    /// The user label called `name` in `account`, created if missing.
    /// Returns its id and whether it was created.
    fn find_or_create_label(
        &self,
        account: AccountId,
        name: &str,
        color: Option<&LabelColor>,
    ) -> Result<(LabelId, bool)> {
        let mut data = self.inner.data.lock();
        data.account(account)?;
        if let Some(label) = data
            .user_labels(account)
            .find(|l| label_names_match(&l.name, name))
        {
            return Ok((label.id.clone(), false));
        }
        let id = LabelId::new(format!("Label_{}", self.inner.next_id()));
        data.labels.entry(account).or_default().push(RemoteLabel {
            id: id.clone(),
            name: name.to_owned(),
            kind: LabelKind::User,
            color: color.cloned(),
            show_in_sidebar: true,
        });
        Ok((id, true))
    }

    /// Link `account` to shared label `id` through its label of the same
    /// name, creating that label on first use.
    fn link_shared_by_name(&self, id: SharedLabelId, account: AccountId) -> Result<()> {
        let shared = self.shared_label(id)?;
        let (label, created) =
            self.find_or_create_label(account, &shared.name, shared.color.as_ref())?;
        MailStore::link_shared_label(self, id, account, &label)?;
        if created {
            self.inner.bus.publish(ServiceEvent::LabelsChanged {
                account_id: account,
            });
        }
        Ok(())
    }

    fn shared_label(&self, id: SharedLabelId) -> Result<SharedLabel> {
        self.get_shared_label(id)?
            .ok_or_else(|| Error::not_found(format!("shared label {id}")))
    }

    /// Publish `SharedLabelsChanged` and return the label's current state.
    fn shared_changed(&self, id: SharedLabelId) -> Result<SharedLabel> {
        self.inner
            .bus
            .publish(ServiceEvent::SharedLabelsChanged { id: Some(id) });
        self.shared_label(id)
    }

    fn label_edited(&self, account: AccountId, id: &LabelId) -> Result<Label> {
        self.inner.bus.publish(ServiceEvent::LabelEdited {
            account_id: account,
            label_id: id.clone(),
        });
        self.inner.bus.publish(ServiceEvent::LabelsChanged {
            account_id: account,
        });
        self.get_label(account, id)?
            .ok_or_else(|| Error::not_found(format!("label {id}")))
    }

    /// `MailAction::ModifySharedLabels`: per account, translate the shared
    /// labels into that account's linked labels (linking the account on
    /// first use) and apply an ordinary label change.
    fn apply_shared(
        &self,
        action: &MailAction,
        threads: &[ThreadKey],
        add: &[SharedLabelId],
        remove: &[SharedLabelId],
    ) -> Result<ActionReceipt> {
        let mut accounts: Vec<AccountId> = Vec::new();
        for key in threads {
            if !accounts.contains(&key.account_id) {
                accounts.push(key.account_id);
            }
        }
        let mut receipt = ActionReceipt {
            description: action.describe().to_owned(),
            affected: 0,
            undo: Vec::new(),
        };
        let mut linked = false;
        for account in accounts {
            let mut shared = self.list_shared_labels()?;
            let unlinked = resolve_shared_delta(&shared, account, add, remove).unlinked;
            if !unlinked.is_empty() {
                for id in unlinked {
                    self.link_shared_by_name(id, account)?;
                }
                linked = true;
                shared = self.list_shared_labels()?;
            }
            let delta = resolve_shared_delta(&shared, account, add, remove).delta;
            if delta.add.is_empty() && delta.remove.is_empty() {
                continue;
            }
            let (undo, changes, affected) = self.apply_action(&MailAction::ModifyLabels {
                threads: threads
                    .iter()
                    .filter(|key| key.account_id == account)
                    .cloned()
                    .collect(),
                delta,
            });
            self.publish_changes(changes);
            receipt.affected += affected;
            receipt.undo.extend(undo);
        }
        if linked || receipt.affected > 0 {
            self.inner
                .bus
                .publish(ServiceEvent::SharedLabelsChanged { id: None });
        }
        Ok(receipt)
    }
}

impl MailService for DemoProvider {
    fn subscribe(&self) -> rumomail_core::async_channel::Receiver<ServiceEvent> {
        self.inner.bus.subscribe()
    }

    fn channels_changed(&self, changes: Vec<ChangeSet>) {
        self.publish_changes(changes);
        self.inner.bus.publish(ServiceEvent::ChannelsChanged);
    }

    fn contacts_changed(&self, emails: Vec<String>) {
        self.inner
            .bus
            .publish(ServiceEvent::ContactsChanged { emails });
    }

    fn store(&self) -> Arc<dyn MailStore> {
        Arc::new(self.clone())
    }

    fn start(&self) -> Result<()> {
        Ok(())
    }

    fn shutdown(&self) {}

    fn begin_add_account(&self) -> Result<AuthFlow> {
        Err(Error::Config(
            "Signing in with Google is not available on the in-memory demo data.".into(),
        ))
    }

    fn cancel_add_account(&self, _flow_id: u64) {}

    fn remove_account(&self, account: AccountId) -> Result<()> {
        MailStore::delete_account(self, account)?;
        self.inner.bus.publish(ServiceEvent::AccountsChanged);
        Ok(())
    }

    fn update_account(&self, account: &Account) -> Result<()> {
        MailStore::update_account(self, account)?;
        self.inner.bus.publish(ServiceEvent::AccountsChanged);
        Ok(())
    }

    fn save_identity(&self, identity: &Identity) -> Result<()> {
        MailStore::save_identity(self, identity)?;
        self.inner.bus.publish(ServiceEvent::AccountsChanged);
        Ok(())
    }

    fn delete_identity(&self, account: AccountId, email: &str) -> Result<bool> {
        let removed = MailStore::delete_identity(self, account, email)?;
        self.inner.bus.publish(ServiceEvent::AccountsChanged);
        Ok(removed)
    }

    fn set_default_identity(&self, account: AccountId, email: Option<&str>) -> Result<()> {
        MailStore::set_default_identity(self, account, email)?;
        self.inner.bus.publish(ServiceEvent::AccountsChanged);
        Ok(())
    }

    fn sync_now(&self, account: Option<AccountId>) {
        let accounts: Vec<AccountId> = self
            .inner
            .data
            .lock()
            .accounts
            .iter()
            .map(|a| a.id)
            .filter(|id| account.is_none_or(|only| only == *id))
            .collect();
        for account_id in accounts {
            self.inner.bus.publish(ServiceEvent::SyncStatusChanged {
                account_id,
                status: SyncStatus::default(),
            });
        }
    }

    fn sync_status(&self, account: AccountId) -> SyncStatus {
        self.r3_sync_status(account)
    }

    fn retry_mutation(&self, id: MutationId) -> Result<bool> {
        Ok(self.r3_retry(id))
    }

    fn retry_all_failed(&self, scope: AccountScope) -> Result<u32> {
        Ok(self.r3_retry_all(scope))
    }

    fn unsubscribe(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
        _cancel: &CancelToken,
    ) -> Result<rumomail_core::unsubscribe::UnsubscribeOutcome> {
        self.r3_unsubscribe(thread, message)
    }

    fn block_sender(
        &self,
        account: AccountId,
        email: &str,
    ) -> Result<rumomail_core::service::BlockOutcome> {
        self.r3_block(account, email)
    }

    fn unblock_sender(&self, account: AccountId, email: &str) -> Result<bool> {
        Ok(self.r3_unblock(account, email))
    }

    fn cancel_scheduled_send(&self, account: AccountId, draft: &DraftId) -> Result<bool> {
        Ok(self.r3_cancel_scheduled(account, draft))
    }

    fn load_thread(&self, key: &ThreadKey) -> Result<ThreadDetail> {
        self.get_thread(key)?
            .ok_or_else(|| Error::not_found(format!("thread {key}")))
    }

    fn render_body(&self, body: &MessageBody) -> RenderedBody {
        render_plain(body.plain.as_deref().unwrap_or_default())
    }

    fn fetch_attachment(
        &self,
        _account: AccountId,
        _message: &MessageId,
        _part_id: &str,
        _cancel: &CancelToken,
    ) -> Result<PathBuf> {
        Err(Error::Config(format!("attachments are {UNSUPPORTED}")))
    }

    fn search_remote(
        &self,
        account: AccountId,
        query: &str,
        page: &PageRequest,
        _page_token: Option<&str>,
    ) -> Result<(ThreadPage, Option<String>)> {
        let query = ThreadQuery::new(
            AccountScope::One(account),
            MailboxView::Search(query.to_owned()),
        );
        Ok((self.list_threads(&query, page)?, None))
    }

    fn apply(&self, action: &MailAction) -> Result<ActionReceipt> {
        if let MailAction::ModifySharedLabels {
            threads,
            add,
            remove,
        } = action
        {
            return self.apply_shared(action, threads, add, remove);
        }
        if matches!(
            action,
            MailAction::Snooze { .. } | MailAction::Unsnooze { .. } | MailAction::SetMuted { .. }
        ) {
            return self.apply_r3(action);
        }
        let (undo, changes, affected) = self.apply_action(action);
        self.publish_changes(changes);
        Ok(ActionReceipt {
            description: action.describe().to_owned(),
            affected,
            undo,
        })
    }

    fn undo(&self, receipt: &ActionReceipt) -> Result<()> {
        for action in &receipt.undo {
            let (_, changes, _) = self.apply_action(action);
            self.publish_changes(changes);
        }
        Ok(())
    }

    fn cancel_mutation(&self, id: MutationId) -> Result<bool> {
        MailStore::cancel_mutation(self, id)
    }

    fn create_label(&self, account: AccountId, spec: &LabelSpec) -> Result<Label> {
        let name = spec.name.trim();
        if name.is_empty() {
            return Err(Error::Invalid("label name is empty".into()));
        }
        let label = RemoteLabel {
            id: LabelId::new(format!("Label_{}", self.inner.next_id())),
            name: name.to_owned(),
            kind: LabelKind::User,
            color: spec.color.clone(),
            show_in_sidebar: spec.show_in_sidebar,
        };
        {
            let mut data = self.inner.data.lock();
            data.account(account)?;
            let labels = data.labels.entry(account).or_default();
            if labels.iter().any(|l| l.name.eq_ignore_ascii_case(name)) {
                return Err(Error::Invalid(format!(
                    "a label named {name} already exists"
                )));
            }
            labels.push(label.clone());
        }
        self.inner.bus.publish(ServiceEvent::LabelEdited {
            account_id: account,
            label_id: label.id.clone(),
        });
        self.inner.bus.publish(ServiceEvent::LabelsChanged {
            account_id: account,
        });
        self.get_label(account, &label.id)?
            .ok_or_else(|| Error::internal("label vanished after creation"))
    }

    fn update_label(&self, account: AccountId, id: &LabelId, spec: &LabelSpec) -> Result<Label> {
        let mut label = self.user_label(account, id)?;
        label.name = spec.name.trim().to_owned();
        label.color = spec.color.clone();
        label.show_in_sidebar = spec.show_in_sidebar;
        self.upsert_label(account, &label)?;
        self.inner.bus.publish(ServiceEvent::LabelEdited {
            account_id: account,
            label_id: id.clone(),
        });
        self.inner.bus.publish(ServiceEvent::LabelsChanged {
            account_id: account,
        });
        self.get_label(account, id)?
            .ok_or_else(|| Error::internal("label vanished after update"))
    }

    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<()> {
        self.user_label(account, id)?;
        let changes = MailStore::delete_label(self, account, id)?;
        self.inner.bus.publish(ServiceEvent::LabelEdited {
            account_id: account,
            label_id: id.clone(),
        });
        self.publish_changes(vec![changes]);
        Ok(())
    }

    fn rename_label(&self, account: AccountId, id: &LabelId, new_name: &str) -> Result<Label> {
        let labels = self.list_labels(account)?;
        let plan = rename_plan(&labels, id, new_name)?;
        {
            let mut data = self.inner.data.lock();
            let labels = data.labels.entry(account).or_default();
            for (label_id, name) in &plan {
                if let Some(label) = labels.iter_mut().find(|l| &l.id == label_id) {
                    label.name = name.clone();
                }
            }
        }
        self.label_edited(account, id)
    }

    /// The demo provider has no Gmail palette: `ColorTarget::Gmail` accepts
    /// any valid colour (the real service rejects colours outside it).
    fn set_label_color(
        &self,
        account: AccountId,
        id: &LabelId,
        color: Option<&LabelColor>,
        target: ColorTarget,
    ) -> Result<Label> {
        let color = match color {
            Some(color) => Some(
                LabelColor::from_background(&color.background)
                    .ok_or_else(|| Error::Invalid("That is not a colour.".into()))?,
            ),
            None => None,
        };
        let label = self
            .get_label(account, id)?
            .ok_or_else(|| Error::not_found(format!("label {id}")))?;
        let mut prefs = label.local.clone();
        match target {
            ColorTarget::Local => prefs.color_override = color,
            ColorTarget::Gmail => {
                let mut remote = self.user_label(account, id).map_err(|_| {
                    Error::Invalid("System labels cannot be coloured in Gmail.".into())
                })?;
                remote.color = color;
                self.upsert_label(account, &remote)?;
                prefs.color_override = None;
            }
        }
        MailStore::set_label_prefs(self, account, id, &prefs)?;
        self.label_edited(account, id)
    }

    fn set_label_prefs(
        &self,
        account: AccountId,
        id: &LabelId,
        prefs: &LabelPrefs,
    ) -> Result<Label> {
        MailStore::set_label_prefs(self, account, id, prefs)?;
        self.label_edited(account, id)
    }

    fn create_shared_label(
        &self,
        spec: &SharedLabelSpec,
        accounts: &[AccountId],
    ) -> Result<SharedLabel> {
        let shared = MailStore::create_shared_label(self, spec)?;
        for account in accounts {
            self.link_shared_by_name(shared.id, *account)?;
        }
        self.shared_changed(shared.id)
    }

    fn promote_label_to_shared(
        &self,
        account: AccountId,
        label: &LabelId,
        also_link: &[AccountId],
    ) -> Result<SharedLabel> {
        self.user_label(account, label)
            .map_err(|_| Error::Invalid("Only user labels can be shared.".into()))?;
        let label = self
            .get_label(account, label)?
            .ok_or_else(|| Error::not_found(format!("label {label}")))?;
        let existing = self
            .list_shared_labels()?
            .into_iter()
            .find(|s| label_names_match(&s.name, &label.name));
        let id = match existing {
            Some(shared) => shared.id,
            None => {
                MailStore::create_shared_label(
                    self,
                    &SharedLabelSpec {
                        name: label.name.clone(),
                        color: label.effective_color().cloned(),
                    },
                )?
                .id
            }
        };
        MailStore::link_shared_label(self, id, account, &label.id)?;
        for other in also_link {
            if *other != account {
                self.link_shared_by_name(id, *other)?;
            }
        }
        self.shared_changed(id)
    }

    fn link_shared_label(
        &self,
        id: SharedLabelId,
        account: AccountId,
        label: Option<&LabelId>,
    ) -> Result<SharedLabel> {
        match label {
            Some(label) => MailStore::link_shared_label(self, id, account, label)?,
            None => self.link_shared_by_name(id, account)?,
        }
        self.shared_changed(id)
    }

    fn unlink_shared_label(&self, id: SharedLabelId, account: AccountId) -> Result<SharedLabel> {
        MailStore::unlink_shared_label(self, id, account)?;
        self.shared_changed(id)
    }

    fn update_shared_label(
        &self,
        id: SharedLabelId,
        spec: &SharedLabelSpec,
        push_color_to_gmail: bool,
    ) -> Result<SharedLabel> {
        let mut shared = self.shared_label(id)?;
        let renamed = shared.name != spec.name.trim();
        shared.name = spec.name.clone();
        shared.color = spec.color.clone();
        MailStore::update_shared_label(self, &shared)?;
        let shared = self.shared_label(id)?;
        for link in &shared.links {
            // A linked label whose new name would clash in its account is
            // left alone and stays linked.
            if renamed {
                self.rename_label(link.account_id, &link.label_id, &shared.name)
                    .ok();
            }
            if push_color_to_gmail && let Some(color) = &shared.color {
                self.set_label_color(
                    link.account_id,
                    &link.label_id,
                    Some(color),
                    ColorTarget::Gmail,
                )
                .ok();
            }
        }
        self.shared_changed(id)
    }

    fn reorder_shared_labels(&self, order: &[SharedLabelId]) -> Result<()> {
        {
            let mut data = self.inner.data.lock();
            data.shared.sort_by_key(|s| {
                order
                    .iter()
                    .position(|id| *id == s.id)
                    .unwrap_or(order.len() + s.position as usize)
            });
            data.renumber_shared();
        }
        self.inner
            .bus
            .publish(ServiceEvent::SharedLabelsChanged { id: None });
        Ok(())
    }

    fn delete_shared_label(&self, id: SharedLabelId, delete_gmail_labels: bool) -> Result<()> {
        let shared = self.shared_label(id)?;
        MailStore::delete_shared_label(self, id)?;
        if delete_gmail_labels {
            for link in &shared.links {
                MailService::delete_label(self, link.account_id, &link.label_id)?;
            }
        }
        self.inner
            .bus
            .publish(ServiceEvent::SharedLabelsChanged { id: Some(id) });
        Ok(())
    }

    fn accept_shared_label_suggestion(
        &self,
        suggestion: &SharedLabelSuggestion,
    ) -> Result<SharedLabel> {
        let id = match suggestion.existing {
            Some(id) => id,
            None => {
                let mut color = None;
                for member in &suggestion.members {
                    if let Some(label) = self.get_label(member.account_id, &member.label_id)? {
                        color = label.effective_color().cloned();
                    }
                    if color.is_some() {
                        break;
                    }
                }
                MailStore::create_shared_label(
                    self,
                    &SharedLabelSpec {
                        name: suggestion.name.clone(),
                        color,
                    },
                )?
                .id
            }
        };
        for member in &suggestion.members {
            MailStore::link_shared_label(self, id, member.account_id, &member.label_id)?;
        }
        self.shared_changed(id)
    }

    fn new_draft(&self, account: AccountId) -> Result<Draft> {
        let identity = MailStore::list_identities(self, AccountScope::One(account))?
            .into_iter()
            .find(|i| i.is_default);
        self.new_draft_as(account, identity.as_ref())
    }

    fn new_reply(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
        mode: ComposeMode,
    ) -> Result<Draft> {
        let (accounts, original, body) = {
            let data = self.inner.data.lock();
            data.account(thread.account_id)?;
            let (original, body) = data
                .thread(thread)
                .and_then(|t| t.messages.iter().find(|(m, _)| &m.id == message))
                .cloned()
                .ok_or_else(|| Error::not_found(format!("message {message}")))?;
            (data.accounts.clone(), original, body)
        };
        // The same rules as the real service: the reply is from the
        // identity the original was addressed to (a forward stays with the
        // account), and reply-all leaves out every address of the user.
        let identities = MailStore::list_identities(self, AccountScope::All)?;
        let me = rumomail_core::identity::Me::new(&accounts, &identities);
        let candidates: Vec<Identity> = identities
            .iter()
            .filter(|i| mode != ComposeMode::Forward || i.account_id == thread.account_id)
            .cloned()
            .collect();
        let identity =
            rumomail_core::identity::reply_identity(&candidates, thread.account_id, &original)
                .cloned();
        let account = identity
            .as_ref()
            .map_or(thread.account_id, |i| i.account_id);
        let mut draft = self.new_draft_as(account, identity.as_ref())?;
        draft.mode = mode;
        if account == thread.account_id {
            draft.thread_id = Some(thread.thread_id.clone());
            draft.in_reply_to_message = Some(message.clone());
        }
        draft.in_reply_to = original.rfc822_message_id.clone();
        draft.references = original.references.clone();
        draft.references.extend(original.rfc822_message_id.clone());
        // The same rules as the real service: the plain part as written,
        // or the readable text of an HTML-only message.
        let text = rumomail_gmail::mime::quotable_text(&body);
        match mode {
            ComposeMode::Forward => {
                draft.subject = forward_subject(&original.subject);
                draft.quoted = Some(format!(
                    "---------- Forwarded message ---------\nFrom: {}\nSubject: {}\n\n{}",
                    original.from, original.subject, text
                ));
            }
            _ => {
                let (to, cc) = reply_recipients(&original, &me, mode == ComposeMode::ReplyAll);
                draft.to = to;
                draft.cc = cc;
                draft.subject = reply_subject(&original.subject);
                draft.quoted = Some(format!(
                    "On {}, {} wrote:\n{}",
                    attribution_date(original.date),
                    original.from.to_header(),
                    rumomail_core::quote::cite(&text)
                ));
            }
        }
        MailStore::save_draft(self, &draft)?;
        Ok(draft)
    }

    fn save_draft(&self, draft: &Draft) -> Result<()> {
        let mut draft = draft.clone();
        draft.updated_at = Timestamp::now();
        MailStore::save_draft(self, &draft)?;
        self.inner.bus.publish(ServiceEvent::DraftsChanged {
            account_id: draft.account_id,
        });
        Ok(())
    }

    fn discard_draft(&self, account: AccountId, id: &DraftId) -> Result<()> {
        MailStore::delete_draft(self, account, id)?;
        self.inner.bus.publish(ServiceEvent::DraftsChanged {
            account_id: account,
        });
        Ok(())
    }

    fn send_draft(&self, draft: &Draft) -> Result<SendReceipt> {
        if !draft.has_recipients() {
            return Err(Error::Invalid("Add at least one recipient.".into()));
        }
        let now = Timestamp::now();
        let mutation_id = self.inner.next_id();
        let message_id = MessageId::new(format!("demo-sent-{mutation_id}"));
        let key = {
            let mut data = self.inner.data.lock();
            let me = data.account(draft.account_id)?.clone();
            let from = draft
                .from
                .clone()
                .unwrap_or_else(|| Address::new(me.display_name.clone(), me.email.clone()));
            let thread_id = draft
                .thread_id
                .clone()
                .unwrap_or_else(|| ThreadId::new(format!("demo-thread-{mutation_id}")));
            let key = ThreadKey::new(draft.account_id, thread_id.clone());
            let text = draft.full_text();
            let message = Message {
                unsubscribe: None,
                delivered_to: Vec::new(),
                account_id: draft.account_id,
                id: message_id.clone(),
                thread_id,
                from,
                to: draft.to.clone(),
                cc: draft.cc.clone(),
                bcc: draft.bcc.clone(),
                reply_to: draft.reply_to.clone().into_iter().collect(),
                subject: draft.subject.clone(),
                snippet: snippet_of(&text),
                date: now,
                label_ids: vec![LabelId::new(system_labels::SENT)],
                size_estimate: text.len() as u64,
                rfc822_message_id: Some(format!("<{message_id}@demo.rumomail.invalid>")),
                in_reply_to: draft.in_reply_to.clone(),
                references: draft.references.clone(),
                attachments: Vec::new(),
                history_id: None,
            };
            let body = MessageBody {
                plain: Some(text),
                html: None,
            };
            match data.thread_mut(&key) {
                Some(thread) => {
                    thread.messages.push((message, body));
                    thread.resummarize();
                }
                None => {
                    let messages = vec![(message, body)];
                    data.threads.push(DemoThread {
                        summary: summarize(key.clone(), &messages),
                        messages,
                    });
                }
            }
            data.sort();
            data.drafts
                .retain(|d| !(d.account_id == draft.account_id && d.id == draft.id));
            data.sent.insert(
                mutation_id,
                (draft.clone(), key.clone(), message_id.clone()),
            );
            key
        };
        let delta = LabelDelta::new(&[system_labels::SENT], &[]);
        self.publish_changes(vec![changes_for(
            key.account_id,
            vec![key.thread_id],
            &delta,
        )]);
        self.inner.bus.publish(ServiceEvent::DraftsChanged {
            account_id: draft.account_id,
        });
        Ok(SendReceipt {
            account_id: draft.account_id,
            draft_id: draft.id.clone(),
            mutation_id: MutationId(mutation_id),
            sends_at: now.plus(Duration::from_secs(5)),
        })
    }

    fn undo_send(&self, receipt: &SendReceipt) -> Result<bool> {
        let key = {
            let mut data = self.inner.data.lock();
            let Some((draft, key, message_id)) = data.sent.remove(&receipt.mutation_id.0) else {
                return Ok(false);
            };
            if let Some(thread) = data.thread_mut(&key) {
                thread.messages.retain(|(m, _)| m.id != message_id);
                thread.resummarize();
            }
            data.threads.retain(|t| !t.messages.is_empty());
            data.sort();
            data.drafts.push(draft);
            key
        };
        let delta = LabelDelta::new(&[], &[system_labels::SENT]);
        self.publish_changes(vec![changes_for(
            key.account_id,
            vec![key.thread_id],
            &delta,
        )]);
        self.inner.bus.publish(ServiceEvent::DraftsChanged {
            account_id: receipt.account_id,
        });
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Body rendering (plain text only)
// ---------------------------------------------------------------------------

fn snippet_of(text: &str) -> String {
    let flat: String = text
        .lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .collect::<Vec<_>>()
        .join(" ");
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(140).collect()
}

/// Split text into spans, turning bare `http(s)://` URLs into links.
fn linkify(text: &str) -> Vec<TextSpan> {
    let mut spans: Vec<TextSpan> = Vec::new();
    let mut plain = String::new();
    for (ix, word) in text.split(' ').enumerate() {
        if ix > 0 {
            plain.push(' ');
        }
        let trimmed = word.trim_end_matches(['.', ',', ')', ';', '!', '?']);
        let is_link = (trimmed.starts_with("https://") && trimmed.len() > 8)
            || (trimmed.starts_with("http://") && trimmed.len() > 7);
        if is_link {
            if !plain.is_empty() {
                spans.push(TextSpan::plain(std::mem::take(&mut plain)));
            }
            spans.push(TextSpan {
                text: trimmed.to_owned(),
                link: Some(trimmed.to_owned()),
                ..TextSpan::default()
            });
            plain.push_str(&word[trimmed.len()..]);
        } else {
            plain.push_str(word);
        }
    }
    if !plain.is_empty() {
        spans.push(TextSpan::plain(plain));
    }
    spans
}

/// Plain text to display blocks: paragraphs, `>` quotes, `-` list items.
/// The real HTML pipeline lives in `rumomail-gmail`.
pub fn render_plain(text: &str) -> RenderedBody {
    let mut blocks = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let flush = |paragraph: &mut Vec<&str>, blocks: &mut Vec<BodyBlock>| {
        if !paragraph.is_empty() {
            blocks.push(BodyBlock::Paragraph {
                spans: linkify(&paragraph.join("\n")),
            });
            paragraph.clear();
        }
    };
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            flush(&mut paragraph, &mut blocks);
        } else if trimmed.starts_with('>') {
            flush(&mut paragraph, &mut blocks);
            let depth = trimmed
                .chars()
                .take_while(|c| *c == '>' || *c == ' ')
                .filter(|c| *c == '>')
                .count();
            let content = trimmed.trim_start_matches(['>', ' ']);
            blocks.push(BodyBlock::Quote {
                depth: depth.clamp(1, 8) as u8,
                spans: linkify(content),
            });
        } else if let Some(item) = trimmed.strip_prefix("- ") {
            flush(&mut paragraph, &mut blocks);
            blocks.push(BodyBlock::ListItem {
                depth: 1,
                ordinal: None,
                spans: linkify(item),
            });
        } else if trimmed == "---" {
            flush(&mut paragraph, &mut blocks);
            blocks.push(BodyBlock::Rule);
        } else {
            paragraph.push(trimmed);
        }
    }
    flush(&mut paragraph, &mut blocks);
    RenderedBody {
        blocks,
        blocked_remote_images: 0,
    }
}

// ---------------------------------------------------------------------------
// Seed data
// ---------------------------------------------------------------------------

fn system_label_rank(id: &str) -> usize {
    use system_labels::*;
    const ORDER: [&str; 13] = [
        INBOX,
        STARRED,
        SENT,
        DRAFT,
        IMPORTANT,
        SPAM,
        TRASH,
        CATEGORY_PERSONAL,
        CATEGORY_SOCIAL,
        CATEGORY_PROMOTIONS,
        CATEGORY_UPDATES,
        CATEGORY_FORUMS,
        UNREAD,
    ];
    ORDER.iter().position(|l| *l == id).unwrap_or(ORDER.len())
}

fn system_label_set() -> Vec<RemoteLabel> {
    use system_labels::*;
    [
        (INBOX, true),
        (STARRED, true),
        (SENT, true),
        (DRAFT, true),
        (IMPORTANT, false),
        (SPAM, true),
        (TRASH, true),
        (UNREAD, false),
        (CATEGORY_UPDATES, false),
        (CATEGORY_PROMOTIONS, false),
    ]
    .into_iter()
    .map(|(id, show)| RemoteLabel {
        id: LabelId::new(id),
        name: id.to_owned(),
        kind: LabelKind::System,
        color: None,
        show_in_sidebar: show,
    })
    .collect()
}

fn user_label(id: &str, name: &str, background: &str) -> RemoteLabel {
    RemoteLabel {
        id: LabelId::new(id),
        name: name.to_owned(),
        kind: LabelKind::User,
        color: Some(rumomail_core::LabelColor {
            background: background.to_owned(),
            text: "#ffffff".to_owned(),
        }),
        show_in_sidebar: true,
    }
}

/// A tiny deterministic generator (splitmix64) so the demo data is the same
/// on every launch.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

struct Conversation {
    subject: &'static str,
    /// `(sender name, sender email, body)`, oldest first. A sender e-mail of
    /// `"me"` means the account owner.
    messages: &'static [(&'static str, &'static str, &'static str)],
    labels: &'static [&'static str],
    unread: bool,
    starred: bool,
    attachment: Option<(&'static str, &'static str, u64)>,
}

const WORK: &[Conversation] = &[
    Conversation {
        subject: "Q3 planning: draft agenda for Thursday",
        messages: &[
            (
                "Maya Okafor",
                "maya@northwind.example",
                "Hi all,\n\nHere is the draft agenda for Thursday's planning session:\n\n- Review of Q2 commitments (15 min)\n- Sync engine rollout: risks and staffing\n- Hiring plan for the platform team\n- Open questions\n\nPlease add anything I missed by Wednesday noon.\n\nMaya",
            ),
            (
                "Jonas Weber",
                "jonas@northwind.example",
                "Thanks Maya. Could we move the hiring plan earlier? I have to leave at 3.\n\n> - Hiring plan for the platform team\n\nAlso happy to present the rollout risks if nobody else wants to.",
            ),
            (
                "Maya Okafor",
                "maya@northwind.example",
                "Done, hiring is now second. Jonas, the rollout slot is yours.\n\nUpdated doc: https://docs.northwind.example/q3-planning",
            ),
        ],
        labels: &["INBOX", "IMPORTANT", "Label_1"],
        unread: true,
        starred: true,
        attachment: Some(("Q3-agenda.pdf", "application/pdf", 184_320)),
    },
    Conversation {
        subject: "Re: Sync engine design review",
        messages: &[
            (
                "Priya Raman",
                "priya@northwind.example",
                "I read through the design doc last night. Two things stood out:\n\n- The history cursor is advanced in the same transaction as the data. Good.\n- I am less sure about replaying the outbox before every incremental sync. What happens when a mutation fails permanently?\n\nCan we talk through the failure path tomorrow?",
            ),
            (
                "Ada Lovelace",
                "me",
                "Good questions. A permanent failure marks the entry failed and stops overlaying it, so the next sync makes the cache match the server again. I will add a diagram.\n\nTomorrow at 10 works for me.",
            ),
            (
                "Priya Raman",
                "priya@northwind.example",
                "Perfect, 10 it is. I will bring the list of error codes we saw in the last incident.",
            ),
        ],
        labels: &["INBOX", "Label_1"],
        unread: true,
        starred: false,
        attachment: None,
    },
    Conversation {
        subject: "Invoice 2026-118 from Hadley & Co.",
        messages: &[(
            "Hadley Billing",
            "billing@hadley.example",
            "Dear customer,\n\nPlease find attached invoice 2026-118 for consulting services in November. The amount due is EUR 4,250.00, payable within 30 days.\n\nYou can also view it online: https://billing.hadley.example/invoices/2026-118\n\nKind regards,\nHadley & Co. Accounts",
        )],
        labels: &["INBOX", "Label_2"],
        unread: false,
        starred: false,
        attachment: Some(("invoice-2026-118.pdf", "application/pdf", 96_211)),
    },
    Conversation {
        subject: "Build is green again",
        messages: &[(
            "CI",
            "ci@northwind.example",
            "Pipeline #48211 on main passed.\n\n- 1,482 tests passed\n- 0 failed\n- Duration 6m 12s\n\nhttps://ci.northwind.example/pipelines/48211",
        )],
        labels: &["INBOX", "CATEGORY_UPDATES"],
        unread: false,
        starred: false,
        attachment: None,
    },
    Conversation {
        subject: "Offsite: travel and hotel",
        messages: &[
            (
                "Tomás Ibarra",
                "tomas@northwind.example",
                "Hi Ada,\n\nFor the offsite in Lisbon I have you on the Tuesday morning flight and three nights at the hotel next to the venue. Let me know by Friday if you would rather take the train.\n\nTomás",
            ),
            (
                "Ada Lovelace",
                "me",
                "Flight is fine, thank you! One request: an aisle seat if there is still one.",
            ),
        ],
        labels: &["INBOX", "Label_8"],
        unread: false,
        starred: true,
        attachment: None,
    },
    Conversation {
        subject: "Candidate feedback: senior platform engineer",
        messages: &[(
            "Lena Fischer",
            "lena@northwind.example",
            "Ada,\n\nCould you send your interview feedback for Tuesday's candidate by end of day? The debrief is tomorrow at 9 and I would like everyone's notes in before we talk.\n\nThanks,\nLena",
        )],
        labels: &["INBOX", "IMPORTANT"],
        unread: true,
        starred: false,
        attachment: None,
    },
];

const PERSONAL: &[Conversation] = &[
    Conversation {
        subject: "Dinner on Saturday?",
        messages: &[
            (
                "Charles Babbage",
                "charles@difference.example",
                "Ada! We are cooking on Saturday, around seven. Bring nothing but yourself (and maybe that card game).\n\nC.",
            ),
            (
                "Ada Lovelace",
                "me",
                "Count me in. I will bring the game and dessert, no arguments.",
            ),
            (
                "Charles Babbage",
                "charles@difference.example",
                "Dessert accepted. See you Saturday.",
            ),
        ],
        labels: &["INBOX", "Label_3"],
        unread: true,
        starred: false,
        attachment: None,
    },
    Conversation {
        subject: "Your order has shipped",
        messages: &[(
            "Fernwood Books",
            "orders@fernwood.example",
            "Good news: your order #77120 is on its way.\n\n- The Analytical Engine: A History (hardcover)\n- Notes on Translation (paperback)\n\nTrack it here: https://fernwood.example/track/77120\n\nEstimated delivery: Thursday.",
        )],
        labels: &["INBOX", "CATEGORY_UPDATES"],
        unread: false,
        starred: false,
        attachment: None,
    },
    Conversation {
        subject: "Photos from the hike",
        messages: &[(
            "Mary Somerville",
            "mary@somerville.example",
            "Finally sorted the photos from the weekend. The one from the ridge is my favourite. Full album is in the shared folder; I attached the best three.\n\nSame time next month?",
        )],
        labels: &["INBOX", "Label_3"],
        unread: true,
        starred: true,
        attachment: Some(("ridge.jpg", "image/jpeg", 2_480_113)),
    },
    Conversation {
        subject: "Lease renewal documents",
        messages: &[(
            "Harbour Lettings",
            "office@harbourlettings.example",
            "Dear Ms Lovelace,\n\nYour lease is due for renewal on 1 February. The new agreement is attached; the terms are unchanged apart from the rent review described in section 4.\n\nPlease sign and return it by 15 January.\n\nKind regards,\nHarbour Lettings",
        )],
        labels: &["INBOX", "IMPORTANT"],
        unread: false,
        starred: false,
        attachment: Some(("lease-2027.pdf", "application/pdf", 412_887)),
    },
];

const SIDE: &[Conversation] = &[
    Conversation {
        subject: "[engine] Proposal: batch label modifications",
        messages: &[
            (
                "Grace Hopper",
                "grace@engine-project.example",
                "I would like to propose batching label modifications per account before they go out. In my measurements this cuts request volume by about 8x for bulk archive.\n\nPatch: https://code.engine-project.example/changes/1930",
            ),
            (
                "Ada Lovelace",
                "me",
                "Nice. Does the batch preserve ordering against a later trash of the same thread? If yes, I am in favour.",
            ),
        ],
        labels: &["INBOX", "Label_4"],
        unread: true,
        starred: false,
        attachment: None,
    },
    Conversation {
        subject: "Release 0.9.0 checklist",
        messages: &[(
            "Linus Torvalds",
            "linus@engine-project.example",
            "Remaining before we tag 0.9.0:\n\n- Changelog review\n- Fix the flaky paging test\n- Update the install docs\n\nI would like to tag on Friday if the list is empty by then.",
        )],
        labels: &["INBOX"],
        unread: false,
        starred: false,
        attachment: None,
    },
];

const BULK_SENDERS: &[(&str, &str)] = &[
    ("Northwind Status", "status@northwind.example"),
    ("Calendar", "calendar@northwind.example"),
    ("The Weekly Compiler", "newsletter@weeklycompiler.example"),
    ("Hadley Billing", "billing@hadley.example"),
    ("Fernwood Books", "orders@fernwood.example"),
    ("Maya Okafor", "maya@northwind.example"),
    ("Jonas Weber", "jonas@northwind.example"),
    ("Priya Raman", "priya@northwind.example"),
    ("Tomás Ibarra", "tomas@northwind.example"),
    ("Lena Fischer", "lena@northwind.example"),
    ("Mary Somerville", "mary@somerville.example"),
    ("Charles Babbage", "charles@difference.example"),
    ("Grace Hopper", "grace@engine-project.example"),
    ("Rail Europe", "tickets@raileurope.example"),
    ("City Library", "notices@citylibrary.example"),
    ("Code Review", "review@northwind.example"),
];

const BULK_SUBJECTS: &[(&str, &str)] = &[
    (
        "Weekly digest",
        "The most read stories this week, plus a long read on incremental computation and why caches are harder than they look.",
    ),
    (
        "Your receipt",
        "Thank you for your purchase. This e-mail confirms your payment; no further action is needed.",
    ),
    (
        "Review requested",
        "A change is waiting for your review. It touches the paging code and adds two tests for the keyset cursor.",
    ),
    (
        "Meeting notes",
        "Notes and action items from today's meeting are below. Please correct anything I got wrong.",
    ),
    (
        "Incident report",
        "Summary of yesterday's incident: elevated error rates for 14 minutes after a configuration change. Full timeline inside.",
    ),
    (
        "Reminder: timesheet due",
        "This is a reminder that timesheets for the current period are due on Friday.",
    ),
    (
        "Booking confirmation",
        "Your booking is confirmed. Tickets are attached and can also be shown on your phone.",
    ),
    (
        "Question about the API",
        "Quick question: is the page size limit enforced by the store or by the caller? I could not tell from the docs.",
    ),
    (
        "Lunch next week?",
        "It has been too long. Are you free on Tuesday or Wednesday next week?",
    ),
    (
        "Deployment finished",
        "Version 2026.12.3 was deployed to production. No errors were reported during the rollout.",
    ),
    (
        "Security notice",
        "A new sign-in to your account was detected. If this was you, you can ignore this message.",
    ),
    (
        "Follow-up",
        "Following up on my earlier message, in case it got buried. No rush.",
    ),
];

fn seed(data: &mut Data, threads_per_account: usize, now: Timestamp) {
    let accounts = [
        (
            "ada@northwind.example",
            "Ada Lovelace",
            WORK,
            threads_per_account,
        ),
        (
            "ada.lovelace@postbox.example",
            "Ada Lovelace",
            PERSONAL,
            threads_per_account,
        ),
        (
            "ada@engine-project.example",
            "Ada (Engine)",
            SIDE,
            threads_per_account / 4,
        ),
    ];
    for (index, (email, name, conversations, bulk)) in accounts.into_iter().enumerate() {
        let id = AccountId(index as i64 + 1);
        data.accounts.push(Account {
            connection: Default::default(),
            id,
            email: email.to_owned(),
            display_name: name.to_owned(),
            position: index as u32,
            color_index: index as u8,
            alias: Some(["Work", "Personal", "Engine"][index].to_owned()),
            // The third account shows a user-chosen colour; the others use
            // the palette slot.
            color: (index == 2).then(|| "#ffad47".to_owned()),
            notify: rumomail_core::notify::NotifyRule::default(),
            signature: String::new(),
            authenticated: true,
            created_at: now,
        });
        let mut labels = system_label_set();
        labels.extend(match index {
            0 => vec![
                user_label("Label_1", "Projects/Sync engine", "#4a86e8"),
                user_label("Label_2", "Finance", "#16a766"),
                user_label("Label_5", "Hiring", "#a479e2"),
                user_label("Label_8", "Travel", "#ffad47"),
            ],
            // "Finance" exists in two accounts and is not shared yet: the
            // app offers to merge them (`shared_label_suggestions`).
            1 => vec![
                user_label("Label_3", "Friends", "#f691b3"),
                user_label("Label_6", "Travel", "#ffad47"),
                user_label("Label_7", "Finance", "#16a766"),
            ],
            _ => vec![user_label("Label_4", "Proposals", "#43d692")],
        });
        data.labels.insert(id, labels);
        seed_account(data, id, email, name, conversations, bulk, now);
    }
    // One shared label, linked in the work and personal accounts.
    data.shared.push(SharedLabel {
        id: SharedLabelId(1),
        name: "Travel".to_owned(),
        color: LabelColor::from_background("#ffad47"),
        position: 0,
        show_in_sidebar: true,
        links: vec![
            SharedLabelLink {
                account_id: AccountId(1),
                label_id: LabelId::new("Label_8"),
            },
            SharedLabelLink {
                account_id: AccountId(2),
                label_id: LabelId::new("Label_6"),
            },
        ],
        threads_total: 0,
        threads_unread: 0,
    });
    data.sort();
}

#[allow(clippy::too_many_arguments)]
fn seed_account(
    data: &mut Data,
    account: AccountId,
    email: &str,
    name: &str,
    conversations: &[Conversation],
    bulk: usize,
    now: Timestamp,
) {
    let me = Address::new(name, email);
    let mut rng = Rng(0x5eed_0000 + account.0 as u64);
    let minute = Duration::from_secs(60);
    let mut serial = 0u64;
    let mut make_message = |thread: &ThreadId,
                            from: Address,
                            to: Vec<Address>,
                            subject: &str,
                            body: &str,
                            date: Timestamp,
                            labels: Vec<LabelId>,
                            attachments: Vec<Attachment>| {
        serial += 1;
        let id = MessageId::new(format!("m{:x}{:06x}", account.0, serial));
        let message = Message {
            unsubscribe: None,
            delivered_to: Vec::new(),
            account_id: account,
            id: id.clone(),
            thread_id: thread.clone(),
            from,
            to,
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: subject.to_owned(),
            snippet: snippet_of(body),
            date,
            label_ids: labels,
            size_estimate: body.len() as u64 + 2_048,
            rfc822_message_id: Some(format!("<{id}@demo.rumomail.invalid>")),
            in_reply_to: None,
            references: Vec::new(),
            attachments,
            history_id: None,
        };
        let body = MessageBody {
            plain: Some(body.to_owned()),
            html: None,
        };
        (message, body)
    };

    // Hand-written conversations at the top of the mailbox.
    for (ix, conversation) in conversations.iter().enumerate() {
        let thread_id = ThreadId::new(format!("t{:x}c{:04x}", account.0, ix));
        let newest = now.minus(minute * (7 + ix as u32 * 41 + account.0 as u32 * 3));
        let count = conversation.messages.len();
        let mut messages = Vec::with_capacity(count);
        for (mix, (sender, sender_email, body)) in conversation.messages.iter().enumerate() {
            let from_me = *sender_email == "me";
            let from = if from_me {
                me.clone()
            } else {
                Address::new(*sender, *sender_email)
            };
            let to = if from_me {
                conversation
                    .messages
                    .iter()
                    .find(|(_, e, _)| *e != "me")
                    .map(|(n, e, _)| vec![Address::new(*n, *e)])
                    .unwrap_or_default()
            } else {
                vec![me.clone()]
            };
            let is_last = mix + 1 == count;
            let mut labels: Vec<LabelId> = if from_me {
                vec![LabelId::new(system_labels::SENT)]
            } else {
                conversation
                    .labels
                    .iter()
                    .map(|l| LabelId::new(*l))
                    .collect()
            };
            if is_last && conversation.unread && !from_me {
                labels.push(LabelId::new(system_labels::UNREAD));
            }
            if is_last && conversation.starred {
                labels.push(LabelId::new(system_labels::STARRED));
            }
            let attachments = match (is_last, conversation.attachment) {
                (true, Some((filename, mime, size))) => vec![Attachment {
                    id: AttachmentId::new(format!("att-{}-{ix}", account.0)),
                    part_id: "2".to_owned(),
                    filename: filename.to_owned(),
                    mime_type: mime.to_owned(),
                    size,
                    content_id: None,
                    inline: false,
                }],
                _ => Vec::new(),
            };
            let date = newest.minus(minute * ((count - 1 - mix) as u32 * 95));
            messages.push(make_message(
                &thread_id,
                from,
                to,
                conversation.subject,
                body,
                date,
                labels,
                attachments,
            ));
        }
        let key = ThreadKey::new(account, thread_id);
        data.threads.push(DemoThread {
            summary: summarize(key, &messages),
            messages,
        });
    }

    // Generated bulk mail going back in time.
    let user_labels: Vec<LabelId> = data
        .labels
        .get(&account)
        .map(|labels| {
            labels
                .iter()
                .filter(|l| l.kind == LabelKind::User)
                .map(|l| l.id.clone())
                .collect()
        })
        .unwrap_or_default();
    let mut age = minute * 300;
    for ix in 0..bulk {
        age += minute * (11 + rng.below(160) as u32);
        let (sender, sender_email) = *rng.pick(BULK_SENDERS);
        let (subject, body) = *rng.pick(BULK_SUBJECTS);
        let subject = format!("{subject} #{}", bulk - ix);
        let thread_id = ThreadId::new(format!("t{:x}b{:06x}", account.0, ix));
        let mut labels = Vec::new();
        // Recent mail mostly sits in the inbox; older mail is archived.
        let roll = rng.below(100);
        let inbox_share = if ix < bulk / 4 { 85 } else { 30 };
        if roll < 2 {
            labels.push(LabelId::new(system_labels::TRASH));
        } else if roll < 4 {
            labels.push(LabelId::new(system_labels::SPAM));
        } else if roll < inbox_share {
            labels.push(LabelId::new(system_labels::INBOX));
        }
        if ix < bulk / 10 && rng.chance(35) {
            labels.push(LabelId::new(system_labels::UNREAD));
        }
        if rng.chance(4) {
            labels.push(LabelId::new(system_labels::STARRED));
        }
        if rng.chance(12) && !user_labels.is_empty() {
            labels.push(rng.pick(&user_labels).clone());
        }
        if sender_email.starts_with("newsletter") || sender_email.starts_with("status") {
            labels.push(LabelId::new(system_labels::CATEGORY_UPDATES));
        }
        let attachments = if rng.chance(9) {
            vec![Attachment {
                id: AttachmentId::new(format!("att-{}-b{ix}", account.0)),
                part_id: "2".to_owned(),
                filename: "document.pdf".to_owned(),
                mime_type: "application/pdf".to_owned(),
                size: 40_000 + rng.below(900_000) as u64,
                content_id: None,
                inline: false,
            }]
        } else {
            Vec::new()
        };
        let date = now.minus(age);
        let mut messages = vec![make_message(
            &thread_id,
            Address::new(sender, sender_email),
            vec![me.clone()],
            &subject,
            body,
            date,
            labels,
            attachments,
        )];
        // Some threads have a reply from the account owner.
        if rng.chance(14) {
            messages.push(make_message(
                &thread_id,
                me.clone(),
                vec![Address::new(sender, sender_email)],
                &subject,
                "Thanks, got it. I will take a look and come back to you.",
                date.plus(minute * 25),
                vec![LabelId::new(system_labels::SENT)],
                Vec::new(),
            ));
        }
        let key = ThreadKey::new(account, thread_id);
        data.threads.push(DemoThread {
            summary: summarize(key, &messages),
            messages,
        });
    }
}

// ---------------------------------------------------------------------------
// AiEngine
// ---------------------------------------------------------------------------

/// A canned AI engine: streams deterministic text derived from the request.
/// It never runs a process and never looks at anything but the request.
pub struct DemoAi {
    /// Delay between streamed chunks. Zero delivers every event before
    /// `start` returns (no thread), which is what view tests want.
    chunk_delay: Duration,
    requests: AtomicU64,
}

impl DemoAi {
    /// Streams with a small delay per chunk, like a real model.
    pub fn new() -> Self {
        Self {
            chunk_delay: Duration::from_millis(28),
            requests: AtomicU64::new(0),
        }
    }

    /// Delivers everything synchronously; for tests.
    pub fn instant() -> Self {
        Self {
            chunk_delay: Duration::ZERO,
            requests: AtomicU64::new(0),
        }
    }

    /// How many requests have been started.
    pub fn request_count(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }
}

impl Default for DemoAi {
    fn default() -> Self {
        Self::new()
    }
}

fn thread_gist(thread: &AiThread) -> (String, String) {
    let people: Vec<&str> = {
        let mut seen: Vec<&str> = Vec::new();
        for message in &thread.messages {
            let name = message.from.display();
            if !seen.contains(&name) {
                seen.push(name);
            }
        }
        seen
    };
    let last = thread
        .messages
        .last()
        .map(|m| snippet_of(&m.text))
        .unwrap_or_default();
    (people.join(", "), last)
}

fn canned_output(task: &AiTask) -> AiOutput {
    match task {
        AiTask::Summarize { thread, .. } => {
            let (people, last) = thread_gist(thread);
            AiOutput::Text {
                text: format!(
                    "{} wrote about \"{}\": {} (A demo summary: the real one comes from your AI.)",
                    if people.is_empty() { "Nobody" } else { &people },
                    thread.subject,
                    if last.is_empty() { "(empty)" } else { &last },
                ),
            }
        }
        AiTask::DraftReply {
            thread,
            me,
            instructions,
        } => {
            let to = thread
                .messages
                .last()
                .map(|m| m.from.short().to_owned())
                .unwrap_or_else(|| "there".to_owned());
            let note = instructions
                .as_deref()
                .map(|i| format!(" ({i})"))
                .unwrap_or_default();
            AiOutput::Draft {
                subject: None,
                body: format!(
                    "Hi {to},\n\nThanks for your message about \"{}\". This is a demo reply{note}.\n\nBest,\n{}",
                    thread.subject,
                    me.short()
                ),
            }
        }
        AiTask::Compose { prompt, me } => AiOutput::Draft {
            subject: Some(prompt.chars().take(60).collect()),
            body: format!("Hello,\n\n{prompt}\n\nBest,\n{}", me.short()),
        },
        AiTask::Rewrite { text, .. } => AiOutput::Text {
            text: text.split_whitespace().collect::<Vec<_>>().join(" "),
        },
        AiTask::SearchQuery { request, .. } => AiOutput::SearchQuery {
            query: request
                .split_whitespace()
                .filter(|w| w.chars().all(char::is_alphanumeric))
                .take(4)
                .collect::<Vec<_>>()
                .join(" "),
        },
        AiTask::Triage { thread, .. } => AiOutput::Triage {
            suggestion: TriageSuggestion {
                priority: if thread.messages.len() > 1 {
                    TriagePriority::High
                } else {
                    TriagePriority::Normal
                },
                action: TriageAction::Reply,
                labels: Vec::new(),
                reason: "Demo triage: threads with replies are treated as active.".to_owned(),
            },
        },
        AiTask::Ask {
            thread, question, ..
        } => {
            let (people, _) = thread_gist(thread);
            AiOutput::Text {
                text: format!(
                    "Demo answer to \"{question}\": this thread (\"{}\") involves {}.",
                    thread.subject,
                    if people.is_empty() { "nobody" } else { &people }
                ),
            }
        }
        // The demo heartbeat has nothing to add to the deterministic pass.
        AiTask::FileInChannels { .. } | AiTask::LearnChannels { .. } => {
            AiOutput::Text { text: "{}".into() }
        }
        AiTask::Heartbeat { .. } => AiOutput::Text {
            text: "NO_REPLY".to_owned(),
        },
        // The demo leaves typed feedback to the deterministic parser.
        AiTask::SuggestionFeedback { .. } => AiOutput::Text {
            text: "{\"outcome\": \"cannot\", \"why\": \"The demo has no Roder.\"}".to_owned(),
        },
    }
}

fn streamed_text(output: &AiOutput) -> Option<&str> {
    match output {
        AiOutput::Text { text } => Some(text),
        AiOutput::Draft { body, .. } => Some(body),
        AiOutput::SearchQuery { .. } | AiOutput::Triage { .. } => None,
    }
}

impl AiEngine for DemoAi {
    fn status(&self) -> AiStatus {
        AiStatus::Available {
            version: "demo".to_owned(),
        }
    }

    fn start(&self, request: AiRequest) -> Result<AiStream> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = rumomail_core::async_channel::unbounded();
        let cancel = CancelToken::new();
        let output = canned_output(&request.task);
        let delay = self.chunk_delay;
        let token = cancel.clone();
        let run = move || {
            let send = |event: AiEvent| tx.try_send(event).is_ok();
            if !send(AiEvent::Started) {
                return;
            }
            if let Some(text) = streamed_text(&output) {
                for word in text.split_inclusive(' ') {
                    if token.is_cancelled() {
                        send(AiEvent::Cancelled);
                        return;
                    }
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    if !send(AiEvent::Delta {
                        text: word.to_owned(),
                    }) {
                        return;
                    }
                }
            }
            if token.is_cancelled() {
                send(AiEvent::Cancelled);
            } else {
                send(AiEvent::Done { output });
            }
        };
        if delay.is_zero() {
            run();
        } else {
            std::thread::Builder::new()
                .name("rumomail-demo-ai".into())
                .spawn(run)
                .map_err(|e| Error::Ai(format!("could not start the demo AI thread: {e}")))?;
        }
        Ok(AiStream::new(rx, cancel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- contacts CRM through the service defaults ----

    fn contacts_events(
        rx: &rumomail_core::async_channel::Receiver<ServiceEvent>,
    ) -> Vec<Vec<String>> {
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let ServiceEvent::ContactsChanged { emails } = event {
                out.push(emails);
            }
        }
        out
    }

    /// The busiest correspondent of the demo mail.
    fn someone(p: &DemoProvider) -> String {
        p.list_crm(&rumomail_core::contacts::ContactQuery::top(
            AccountScope::All,
            1,
        ))
        .unwrap()
        .remove(0)
        .contact
        .email
    }

    #[test]
    fn update_contact_meta_emits_contacts_changed() {
        let p = DemoProvider::with_size(40);
        let rx = p.subscribe();
        let email = someone(&p);
        let mut meta =
            rumomail_core::contacts::ContactMeta::new(&email.to_uppercase(), Timestamp::ZERO);
        meta.company = Some("  Analytical Engines ".into());
        let stored = p.update_contact_meta(&meta).unwrap();
        assert_eq!(stored.email, email);
        assert_eq!(stored.company.as_deref(), Some("Analytical Engines"));
        assert_eq!(contacts_events(&rx), vec![vec![email.clone()]]);
        let entry = p
            .list_crm(&rumomail_core::contacts::ContactQuery {
                filter: "analytical".into(),
                ..rumomail_core::contacts::ContactQuery::top(AccountScope::All, 10)
            })
            .unwrap();
        assert_eq!(entry.len(), 1);
        assert!(entry[0].contact.received_count + entry[0].contact.sent_count > 0);
        assert!(p.update_contact_meta(&Default::default()).is_err());
    }

    #[test]
    fn add_contact_note_creates_and_appends() {
        let p = DemoProvider::with_size(10);
        let rx = p.subscribe();
        assert!(p.get_contact_meta("new@person.example").unwrap().is_none());
        let first = p
            .add_contact_note("New <New@Person.example>", "Met at the fair")
            .unwrap();
        assert_eq!(first.email, "new@person.example");
        assert!(
            first.notes.ends_with(" — Met at the fair"),
            "{}",
            first.notes
        );
        let second = p
            .add_contact_note("new@person.example", "Call on Friday")
            .unwrap();
        let paragraphs: Vec<&str> = second.notes.split("\n\n").collect();
        assert_eq!(paragraphs.len(), 2);
        assert!(paragraphs[1].ends_with(" — Call on Friday"));
        assert_eq!(second.created_at, first.created_at);
        assert!(p.add_contact_note("new@person.example", "   ").is_err());
        assert!(p.add_contact_note("not an address", "x").is_err());
        assert_eq!(contacts_events(&rx).len(), 2);
    }

    #[test]
    fn set_vip_emits_contacts_changed() {
        let p = DemoProvider::with_size(10);
        let rx = p.subscribe();
        assert!(MailService::set_vip(&p, "Ada <ADA@person.example>", true).unwrap());
        assert_eq!(
            contacts_events(&rx),
            vec![vec!["ada@person.example".to_string()]]
        );
        // Nothing changed, nothing announced.
        assert!(!MailService::set_vip(&p, "ada@person.example", true).unwrap());
        assert!(contacts_events(&rx).is_empty());
    }

    #[test]
    fn merge_emits_for_both_addresses() {
        let p = DemoProvider::with_size(40);
        let rx = p.subscribe();
        let people = p
            .list_crm(&rumomail_core::contacts::ContactQuery::top(
                AccountScope::All,
                2,
            ))
            .unwrap();
        let (a, b) = (people[0].contact.clone(), people[1].contact.clone());
        MailService::merge_contacts(&p, &a.email, &b.email.to_uppercase()).unwrap();
        assert_eq!(
            contacts_events(&rx),
            vec![vec![a.email.clone(), b.email.clone()]]
        );
        let merged = p
            .list_crm(&rumomail_core::contacts::ContactQuery::top(
                AccountScope::All,
                500,
            ))
            .unwrap();
        let person = merged.iter().find(|e| e.contact.email == a.email).unwrap();
        assert_eq!(person.aliases, std::slice::from_ref(&b.email));
        assert_eq!(
            person.contact.received_count,
            a.received_count + b.received_count
        );
        assert!(!merged.iter().any(|e| e.contact.email == b.email));
        assert!(MailService::merge_contacts(&p, &b.email, &a.email).is_err());
        assert!(MailService::unmerge_contact(&p, &b.email).unwrap());
        assert_eq!(
            contacts_events(&rx),
            vec![vec![b.email.clone(), a.email.clone()]]
        );
        let stats = p.contact_stats(AccountScope::All, &a.email).unwrap();
        assert_eq!(stats.emails, std::slice::from_ref(&a.email));
        assert!(stats.received_messages + stats.sent_messages > 0);
        assert!(stats.threads > 0);
    }

    #[test]
    fn demo_hides_suggestions_and_finds_crm_names_without_sending_them() {
        let p = DemoProvider::with_size(40);
        let top = p.suggest_contacts(AccountScope::All, "", 50).unwrap();
        let first = top[0].email.clone();
        assert!(MailService::set_suggestions_hidden(&p, &first, true).unwrap());
        let after = p.suggest_contacts(AccountScope::All, "", 50).unwrap();
        assert!(!after.iter().any(|a| a.email.eq_ignore_ascii_case(&first)));
        assert!(MailService::set_suggestions_hidden(&p, &first, false).unwrap());
        let second = after[0].clone();
        let mut meta = rumomail_core::contacts::ContactMeta::new(&second.email, Timestamp::ZERO);
        meta.display_name = Some("Someone Special".into());
        p.update_contact_meta(&meta).unwrap();
        // The private name finds them, but the suggestion (a future
        // recipient header) keeps the name seen in mail.
        let named = p
            .suggest_contacts(AccountScope::All, "special", 50)
            .unwrap();
        let found = named.iter().find(|a| a.email == second.email).unwrap();
        assert_eq!(found.name, second.name);
    }

    #[test]
    fn demo_merging_a_vip_alias_keeps_vip_state_consistent() {
        let p = DemoProvider::with_size(10);
        MailService::set_vip(&p, "b@x.example", true).unwrap();
        MailService::merge_contacts(&p, "a@x.example", "b@x.example").unwrap();
        assert_eq!(
            MailStore::list_vips(&p).unwrap(),
            ["a@x.example", "b@x.example"]
        );
        MailService::set_vip(&p, "a@x.example", false).unwrap();
        assert!(!MailStore::is_vip(&p, "b@x.example").unwrap());
        assert!(MailStore::list_vips(&p).unwrap().is_empty());
        // Hiding the alias leaves the person's record alone.
        MailService::set_suggestions_hidden(&p, "b@x.example", true).unwrap();
        assert_eq!(p.get_contact_meta("a@x.example").unwrap(), None);
    }

    fn inbox(scope: AccountScope) -> ThreadQuery {
        ThreadQuery::inbox(scope)
    }

    fn first_inbox_thread(p: &DemoProvider) -> ThreadSummary {
        p.list_threads(&inbox(AccountScope::All), &PageRequest::top(1))
            .unwrap()
            .threads
            .remove(0)
    }

    #[test]
    fn seeds_three_accounts_with_labels_and_mail() {
        let p = DemoProvider::with_size(200);
        let accounts = p.list_accounts().unwrap();
        assert_eq!(accounts.len(), 3);
        assert_eq!(accounts[0].email, "ada@northwind.example");
        assert_eq!(
            accounts.iter().map(|a| a.position).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        let stats = p.stats().unwrap();
        assert_eq!(stats.accounts, 3);
        assert!(stats.threads >= 450, "{} threads", stats.threads);
        assert!(stats.messages > stats.threads);

        let labels = p.list_labels(accounts[0].id).unwrap();
        assert_eq!(labels[0].id.as_str(), "INBOX", "system labels first");
        assert!(labels[0].threads_total > 0);
        assert!(labels[0].threads_unread > 0);
        assert!(labels[0].threads_unread <= labels[0].threads_total);
        let user: Vec<&str> = labels
            .iter()
            .filter(|l| !l.is_system())
            .map(|l| l.name.as_str())
            .collect();
        assert_eq!(
            user,
            vec!["Finance", "Hiring", "Projects/Sync engine", "Travel"]
        );
        assert_eq!(accounts[0].tag(), "Work");
        assert_eq!(accounts[2].tag_color(), "#ffad47");
        assert_eq!(p.list_shared_labels().unwrap().len(), 1);
    }

    #[test]
    fn data_is_deterministic_apart_from_time() {
        let a = DemoProvider::with_size(50);
        let b = DemoProvider::with_size(50);
        let subjects = |p: &DemoProvider| -> Vec<String> {
            p.list_threads(&inbox(AccountScope::All), &PageRequest::top(40))
                .unwrap()
                .threads
                .into_iter()
                .map(|t| t.subject)
                .collect()
        };
        assert_eq!(subjects(&a), subjects(&b));
    }

    #[test]
    fn paging_modes_agree_and_are_newest_first() {
        let p = DemoProvider::with_size(120);
        let query = ThreadQuery::new(
            AccountScope::All,
            MailboxView::label(system_labels::ALL_MAIL),
        );
        let total = p.count_threads(&query).unwrap() as usize;
        assert!(total > 200);

        // Walk with keyset cursors.
        let mut walked = Vec::new();
        let mut page = p.list_threads(&query, &PageRequest::top(37)).unwrap();
        loop {
            walked.extend(page.threads.iter().map(|t| t.key.clone()));
            match page.next.take() {
                Some(cursor) => {
                    page = p
                        .list_threads(&query, &PageRequest::after(cursor, 37))
                        .unwrap();
                }
                None => break,
            }
        }
        assert_eq!(walked.len(), total);
        let unique: std::collections::HashSet<_> = walked.iter().collect();
        assert_eq!(unique.len(), total, "no duplicates across pages");

        // Offsets land on the same rows.
        let by_offset = p
            .list_threads(&query, &PageRequest::offset(100, 5))
            .unwrap();
        let keys: Vec<_> = by_offset.threads.iter().map(|t| t.key.clone()).collect();
        assert_eq!(keys, walked[100..105]);

        // Newest first.
        let all = p.list_threads(&query, &PageRequest::top(500)).unwrap();
        assert!(
            all.threads
                .windows(2)
                .all(|w| w[0].last_date >= w[1].last_date)
        );
        // Past the end is empty, not an error.
        let empty = p
            .list_threads(&query, &PageRequest::offset(total as u64 + 10, 5))
            .unwrap();
        assert!(empty.threads.is_empty() && empty.next.is_none());
    }

    #[test]
    fn scope_and_label_membership() {
        let p = DemoProvider::with_size(80);
        let accounts = p.list_accounts().unwrap();
        let all = p.count_threads(&inbox(AccountScope::All)).unwrap();
        let per_account: u64 = accounts
            .iter()
            .map(|a| p.count_threads(&inbox(AccountScope::One(a.id))).unwrap())
            .sum();
        assert_eq!(all, per_account);

        // Label counts agree with list counts.
        for account in &accounts {
            for label in p.list_labels(account.id).unwrap() {
                let query = ThreadQuery::new(
                    AccountScope::One(account.id),
                    MailboxView::Label(label.id.clone()),
                );
                assert_eq!(
                    p.count_threads(&query).unwrap(),
                    u64::from(label.threads_total),
                    "{}",
                    label.id
                );
            }
        }

        // Trashed threads are only in Trash, never in All Mail or Inbox.
        let trash = ThreadQuery::new(AccountScope::All, MailboxView::label(system_labels::TRASH));
        let trashed = p.list_threads(&trash, &PageRequest::top(500)).unwrap();
        assert!(!trashed.threads.is_empty());
        let all_mail = ThreadQuery::new(
            AccountScope::All,
            MailboxView::label(system_labels::ALL_MAIL),
        );
        let everything = p.list_threads(&all_mail, &PageRequest::top(500)).unwrap();
        for thread in &trashed.threads {
            assert!(!everything.threads.iter().any(|t| t.key == thread.key));
        }
    }

    #[test]
    fn archive_and_undo_round_trip_with_events() {
        let p = DemoProvider::with_size(40);
        let events = p.subscribe();
        let thread = first_inbox_thread(&p);
        let before = p.count_threads(&inbox(AccountScope::All)).unwrap();

        let receipt = p
            .apply(&MailAction::Archive {
                threads: vec![thread.key.clone()],
            })
            .unwrap();
        assert_eq!(receipt.description, "Archived");
        assert_eq!(receipt.affected, 1);
        assert_eq!(
            p.count_threads(&inbox(AccountScope::All)).unwrap(),
            before - 1
        );
        let summary = &p
            .get_thread_summaries(std::slice::from_ref(&thread.key))
            .unwrap()[0];
        assert!(!summary.in_inbox());

        // One ThreadsChanged naming the thread, then LabelsChanged.
        match events.try_recv().unwrap() {
            ServiceEvent::ThreadsChanged { changes } => {
                assert_eq!(changes.account_id, thread.key.account_id);
                assert_eq!(changes.threads_changed, vec![thread.key.thread_id.clone()]);
                assert!(changes.labels_changed.contains(&LabelId::new("INBOX")));
            }
            other => panic!("unexpected event {other:?}"),
        }
        assert!(matches!(
            events.try_recv().unwrap(),
            ServiceEvent::LabelsChanged { .. }
        ));

        p.undo(&receipt).unwrap();
        assert_eq!(p.count_threads(&inbox(AccountScope::All)).unwrap(), before);

        // Archiving something already archived changes nothing and has no undo.
        p.apply(&MailAction::Archive {
            threads: vec![thread.key.clone()],
        })
        .unwrap();
        let again = p
            .apply(&MailAction::Archive {
                threads: vec![thread.key.clone()],
            })
            .unwrap();
        assert_eq!(again.affected, 0);
        assert!(again.undo.is_empty());
    }

    #[test]
    fn trash_read_and_star_undo_restore_exact_state() {
        let p = DemoProvider::with_size(40);
        let thread = first_inbox_thread(&p);
        let key = thread.key.clone();
        let state = |p: &DemoProvider| {
            p.get_thread_summaries(std::slice::from_ref(&key))
                .unwrap()
                .remove(0)
        };

        for action in [
            MailAction::Trash {
                threads: vec![key.clone()],
            },
            MailAction::SetRead {
                threads: vec![key.clone()],
                read: thread.unread,
            },
            MailAction::SetStarred {
                threads: vec![key.clone()],
                starred: !thread.starred,
            },
            MailAction::MarkSpam {
                threads: vec![key.clone()],
            },
            MailAction::SetImportant {
                threads: vec![key.clone()],
                important: !thread.important,
            },
        ] {
            let original = state(&p);
            let receipt = p.apply(&action).unwrap();
            assert_eq!(receipt.affected, 1, "{action:?}");
            assert_ne!(state(&p), original, "{action:?} changed the thread");
            p.undo(&receipt).unwrap();
            let restored = state(&p);
            assert_eq!(restored.unread, original.unread, "{action:?}");
            assert_eq!(restored.starred, original.starred, "{action:?}");
            assert_eq!(restored.important, original.important, "{action:?}");
            let mut a = restored.label_ids.clone();
            let mut b = original.label_ids.clone();
            a.sort();
            b.sort();
            assert_eq!(a, b, "{action:?}");
        }

        // A trashed thread leaves the inbox and appears in Trash only.
        p.apply(&MailAction::Trash {
            threads: vec![key.clone()],
        })
        .unwrap();
        let trashed = state(&p);
        assert!(trashed.has_label("TRASH") && !trashed.in_inbox());
    }

    #[test]
    fn search_matches_subject_participants_and_body() {
        let p = DemoProvider::with_size(30);
        let search = |text: &str| {
            p.list_threads(
                &ThreadQuery::new(AccountScope::All, MailboxView::Search(text.to_owned())),
                &PageRequest::top(50),
            )
            .unwrap()
            .threads
        };
        assert!(search("  ").is_empty(), "empty search is an empty page");
        let by_subject = search("sync engine design");
        assert_eq!(by_subject.len(), 1);
        assert_eq!(by_subject[0].subject, "Re: Sync engine design review");
        assert!(
            !search("PRIYA").is_empty(),
            "participants, case-insensitive"
        );
        assert!(!search("history cursor").is_empty(), "body text");
        assert!(search("zzz-no-such-thing").is_empty());
    }

    #[test]
    fn drafts_reply_send_and_undo_send() {
        let p = DemoProvider::with_size(20);
        let account = p.list_accounts().unwrap()[0].id;
        let thread = p
            .list_threads(
                &ThreadQuery::new(
                    AccountScope::One(account),
                    MailboxView::Search("planning".into()),
                ),
                &PageRequest::top(1),
            )
            .unwrap()
            .threads
            .remove(0);
        let detail = p.load_thread(&thread.key).unwrap();
        assert_eq!(detail.messages.len(), 3);
        assert!(detail.messages.iter().all(|m| m.body.is_some()));
        let last = &detail.messages.last().unwrap().message;

        let reply = p
            .new_reply(&thread.key, &last.id, ComposeMode::Reply)
            .unwrap();
        assert!(reply.id.is_local());
        assert_eq!(reply.subject, "Re: Q3 planning: draft agenda for Thursday");
        assert_eq!(reply.to.len(), 1);
        assert_eq!(reply.to[0].email, "maya@northwind.example");
        assert!(reply.quoted.as_deref().unwrap().contains("> Done, hiring"));
        assert_eq!(p.list_drafts(AccountScope::All).unwrap().len(), 1);

        let forward = p
            .new_reply(&thread.key, &last.id, ComposeMode::Forward)
            .unwrap();
        assert!(forward.subject.starts_with("Fwd: "));
        assert!(forward.to.is_empty());
        assert!(matches!(p.send_draft(&forward), Err(Error::Invalid(_))));

        let sent_query = ThreadQuery::new(
            AccountScope::One(account),
            MailboxView::label(system_labels::SENT),
        );
        let sent_before = p.count_threads(&sent_query).unwrap();
        let mut blank = p.new_draft(account).unwrap();
        blank.to = vec![Address::bare("someone@example.com")];
        blank.subject = "Hello".into();
        blank.body = "Just saying hi.".into();
        let receipt = p.send_draft(&blank).unwrap();
        assert_eq!(p.count_threads(&sent_query).unwrap(), sent_before + 1);
        assert!(p.get_draft(account, &blank.id).unwrap().is_none());
        assert_eq!(p.list_mutations(AccountScope::All).unwrap().len(), 1);

        assert!(p.undo_send(&receipt).unwrap());
        assert_eq!(p.count_threads(&sent_query).unwrap(), sent_before);
        assert!(p.get_draft(account, &blank.id).unwrap().is_some());
        assert!(!p.undo_send(&receipt).unwrap(), "only once");
    }

    #[test]
    fn labels_can_be_created_renamed_and_deleted() {
        let p = DemoProvider::with_size(20);
        let account = p.list_accounts().unwrap()[0].id;
        let spec = |name: &str| LabelSpec {
            name: name.to_owned(),
            color: None,
            show_in_sidebar: true,
        };
        let label = p.create_label(account, &spec("Receipts")).unwrap();
        assert_eq!(label.kind, LabelKind::User);
        assert!(matches!(
            p.create_label(account, &spec("receipts")),
            Err(Error::Invalid(_))
        ));
        let thread = first_inbox_thread(&p);
        p.apply(&MailAction::ModifyLabels {
            threads: vec![thread.key.clone()],
            delta: LabelDelta {
                add: vec![label.id.clone()],
                remove: vec![],
            },
        })
        .unwrap();
        // Only threads of the label's own account carry it.
        let expected = u32::from(thread.key.account_id == account);
        assert_eq!(
            p.get_label(account, &label.id)
                .unwrap()
                .unwrap()
                .threads_total,
            expected
        );
        let renamed = p.update_label(account, &label.id, &spec("Bills")).unwrap();
        assert_eq!(renamed.name, "Bills");
        MailService::delete_label(&p, account, &label.id).unwrap();
        assert!(p.get_label(account, &label.id).unwrap().is_none());
        // System labels cannot be edited.
        assert!(
            MailService::delete_label(&p, account, &LabelId::new("INBOX")).is_err(),
            "system labels are protected"
        );
    }

    #[test]
    fn account_alias_colour_and_notify_rule_are_stored() {
        let p = DemoProvider::with_size(10);
        let mut account = p.list_accounts().unwrap()[0].clone();
        assert_eq!(account.tag(), "Work");
        account.alias = Some("  Day job  ".into());
        account.color = Some("#FB4C2F".into());
        account.notify = rumomail_core::notify::NotifyRule::None;
        let events = p.subscribe();
        MailService::update_account(&p, &account).unwrap();
        assert_eq!(events.try_recv().unwrap(), ServiceEvent::AccountsChanged);
        let stored = p.get_account(account.id).unwrap().unwrap();
        assert_eq!(stored.tag(), "Day job");
        assert_eq!(stored.tag_color(), "#fb4c2f");
        assert_eq!(stored.notify, rumomail_core::notify::NotifyRule::None);
        // Clearing the alias falls back to the address.
        account.alias = Some("   ".into());
        account.color = Some("not a colour".into());
        MailService::update_account(&p, &account).unwrap();
        let stored = p.get_account(account.id).unwrap().unwrap();
        assert_eq!(stored.alias, None);
        assert_eq!(stored.color, None);
        assert_eq!(stored.label(), "ada@northwind.example");
    }

    #[test]
    fn label_colours_override_locally_or_change_gmail() {
        let p = DemoProvider::with_size(10);
        let account = AccountId(1);
        let finance = LabelId::new("Label_2");
        let red = LabelColor::from_background("#cc3a21").unwrap();
        let label = p
            .set_label_color(account, &finance, Some(&red), ColorTarget::Local)
            .unwrap();
        assert_eq!(label.color.as_ref().unwrap().background, "#16a766");
        assert_eq!(label.effective_color(), Some(&red));
        // Pushing to Gmail replaces the label's colour and drops the override.
        let blue = LabelColor::from_background("#4a86e8").unwrap();
        let label = p
            .set_label_color(account, &finance, Some(&blue), ColorTarget::Gmail)
            .unwrap();
        assert_eq!(label.color, Some(blue.clone()));
        assert_eq!(label.local.color_override, None);
        // System labels: local colour only.
        let inbox = LabelId::new("INBOX");
        assert!(matches!(
            p.set_label_color(account, &inbox, Some(&red), ColorTarget::Gmail),
            Err(Error::Invalid(_))
        ));
        let label = p
            .set_label_color(account, &inbox, Some(&red), ColorTarget::Local)
            .unwrap();
        assert_eq!(label.effective_color(), Some(&red));
        let label = p
            .set_label_color(account, &inbox, None, ColorTarget::Local)
            .unwrap();
        assert_eq!(label.effective_color(), None);
        let junk = LabelColor {
            background: "purple".into(),
            text: "#fff".into(),
        };
        assert!(
            p.set_label_color(account, &finance, Some(&junk), ColorTarget::Local)
                .is_err()
        );
    }

    #[test]
    fn renaming_a_label_takes_its_subtree_along() {
        let p = DemoProvider::with_size(10);
        let account = AccountId(1);
        let spec = |name: &str| LabelSpec {
            name: name.to_owned(),
            color: None,
            show_in_sidebar: true,
        };
        let parent = p.create_label(account, &spec("Projects")).unwrap();
        let renamed = p
            .rename_label(account, &parent.id, "Work/Projects")
            .unwrap();
        assert_eq!(renamed.name, "Work/Projects");
        let child = p.get_label(account, &LabelId::new("Label_1")).unwrap();
        assert_eq!(child.unwrap().name, "Work/Projects/Sync engine");
        assert!(matches!(
            p.rename_label(account, &parent.id, "Finance"),
            Err(Error::Invalid(_))
        ));
        assert!(
            p.rename_label(account, &LabelId::new("INBOX"), "X")
                .is_err()
        );
    }

    #[test]
    fn shared_label_merges_accounts_and_applies_per_account() {
        let p = DemoProvider::with_size(400);
        let travel = SharedLabelId(1);
        let shared = p.get_shared_label(travel).unwrap().unwrap();
        assert_eq!(shared.links.len(), 2);
        let query = ThreadQuery::new(AccountScope::All, MailboxView::SharedLabel(travel));
        let page = p.list_threads(&query, &PageRequest::top(50)).unwrap();
        let accounts: Vec<AccountId> = page.threads.iter().map(|t| t.key.account_id).collect();
        assert!(accounts.contains(&AccountId(1)) && accounts.contains(&AccountId(2)));
        assert_eq!(shared.threads_total as usize, page.threads.len());
        // Scoped to one account, only that account's part shows.
        let scoped = ThreadQuery::new(
            AccountScope::One(AccountId(2)),
            MailboxView::SharedLabel(travel),
        );
        let scoped = p.list_threads(&scoped, &PageRequest::top(50)).unwrap();
        assert!(!scoped.threads.is_empty());
        assert!(
            scoped
                .threads
                .iter()
                .all(|t| t.key.account_id == AccountId(2))
        );

        // Applying it to a thread of the third account links that account
        // first (creating the label there), then adds the linked label.
        let engine = AccountId(3);
        let thread = p
            .list_threads(&inbox(AccountScope::One(engine)), &PageRequest::top(1))
            .unwrap()
            .threads
            .remove(0);
        let receipt = p
            .apply(&MailAction::ModifySharedLabels {
                threads: vec![thread.key.clone()],
                add: vec![travel],
                remove: vec![],
            })
            .unwrap();
        assert_eq!(receipt.affected, 1);
        let shared = p.get_shared_label(travel).unwrap().unwrap();
        let linked = shared
            .label_in(engine)
            .expect("linked on first use")
            .clone();
        let created = p.get_label(engine, &linked).unwrap().unwrap();
        assert_eq!(created.name, "Travel");
        assert_eq!(created.threads_total, 1);
        let page = p.list_threads(&query, &PageRequest::top(50)).unwrap();
        assert!(page.threads.iter().any(|t| t.key == thread.key));
        // Undo removes the label from the thread; the link stays.
        p.undo(&receipt).unwrap();
        let page = p.list_threads(&query, &PageRequest::top(50)).unwrap();
        assert!(!page.threads.iter().any(|t| t.key == thread.key));
        // Removing through the shared label works per account too.
        let work_thread = page
            .threads
            .iter()
            .find(|t| t.key.account_id == AccountId(1))
            .unwrap()
            .key
            .clone();
        p.apply(&MailAction::ModifySharedLabels {
            threads: vec![work_thread.clone()],
            add: vec![],
            remove: vec![travel],
        })
        .unwrap();
        let page = p.list_threads(&query, &PageRequest::top(50)).unwrap();
        assert!(!page.threads.iter().any(|t| t.key == work_thread));
    }

    #[test]
    fn shared_labels_are_suggested_created_linked_renamed_and_deleted() {
        let p = DemoProvider::with_size(10);
        // "Finance" exists in two accounts and is offered for merging.
        let suggestions = p.shared_label_suggestions().unwrap();
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].name, "Finance");
        let events = p.subscribe();
        let finance = p.accept_shared_label_suggestion(&suggestions[0]).unwrap();
        assert_eq!(finance.links.len(), 2);
        assert_eq!(finance.color.as_ref().unwrap().background, "#16a766");
        assert_eq!(
            events.try_recv().unwrap(),
            ServiceEvent::SharedLabelsChanged {
                id: Some(finance.id)
            }
        );
        assert!(p.shared_label_suggestions().unwrap().is_empty());

        // Promote a label; link another account by name (label is created).
        let hiring = p
            .promote_label_to_shared(AccountId(1), &LabelId::new("Label_5"), &[AccountId(3)])
            .unwrap();
        assert_eq!(hiring.name, "Hiring");
        assert_eq!(hiring.links.len(), 2);
        let created = hiring.label_in(AccountId(3)).unwrap();
        assert_eq!(
            p.get_label(AccountId(3), created).unwrap().unwrap().name,
            "Hiring"
        );
        // A label belongs to at most one shared label; system labels never.
        assert!(
            MailService::link_shared_label(
                &p,
                finance.id,
                AccountId(1),
                Some(&LabelId::new("Label_5"))
            )
            .is_err()
        );
        assert!(
            p.promote_label_to_shared(AccountId(1), &LabelId::new("INBOX"), &[])
                .is_err()
        );
        // Duplicate names are refused.
        let spec = |name: &str| SharedLabelSpec {
            name: name.to_owned(),
            color: None,
        };
        assert!(MailService::create_shared_label(&p, &spec("hiring"), &[]).is_err());

        // Rename renames the linked Gmail labels.
        let renamed =
            MailService::update_shared_label(&p, hiring.id, &spec("Recruiting"), false).unwrap();
        assert_eq!(renamed.name, "Recruiting");
        assert_eq!(
            p.get_label(AccountId(1), &LabelId::new("Label_5"))
                .unwrap()
                .unwrap()
                .name,
            "Recruiting"
        );
        // Unlink keeps the Gmail label.
        let after = MailService::unlink_shared_label(&p, hiring.id, AccountId(3)).unwrap();
        assert_eq!(after.links.len(), 1);
        assert!(p.get_label(AccountId(3), created).unwrap().is_some());
        // Reorder, then delete (labels stay as ordinary labels).
        p.reorder_shared_labels(&[hiring.id, finance.id]).unwrap();
        let order: Vec<SharedLabelId> = p
            .list_shared_labels()
            .unwrap()
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(order, vec![hiring.id, finance.id, SharedLabelId(1)]);
        MailService::delete_shared_label(&p, hiring.id, false).unwrap();
        assert!(p.get_shared_label(hiring.id).unwrap().is_none());
        assert!(
            p.get_label(AccountId(1), &LabelId::new("Label_5"))
                .unwrap()
                .is_some()
        );
        // Deleting a Gmail label drops its link.
        MailService::delete_label(&p, AccountId(2), &LabelId::new("Label_7")).unwrap();
        assert_eq!(
            p.get_shared_label(finance.id).unwrap().unwrap().links.len(),
            1
        );
    }

    #[test]
    fn rebinding_a_label_id_follows_everywhere() {
        let p = DemoProvider::with_size(10);
        let (old, new) = (LabelId::new("Label_6"), LabelId::new("Label_remote"));
        let before = p.get_label(AccountId(2), &old).unwrap().unwrap();
        let prefs = LabelPrefs {
            color_override: LabelColor::from_background("#653e9b"),
            notify: None,
        };
        MailStore::set_label_prefs(&p, AccountId(2), &old, &prefs).unwrap();
        let changes = p.rebind_label(AccountId(2), &old, &new).unwrap();
        assert_eq!(changes.threads_changed.len(), before.threads_total as usize);
        assert!(p.get_label(AccountId(2), &old).unwrap().is_none());
        let after = p.get_label(AccountId(2), &new).unwrap().unwrap();
        assert_eq!(after.threads_total, before.threads_total);
        assert_eq!(after.local, prefs);
        let shared = p.get_shared_label(SharedLabelId(1)).unwrap().unwrap();
        assert_eq!(shared.label_in(AccountId(2)), Some(&new));
    }

    #[test]
    fn mcp_audit_trail_is_paged_newest_first_and_pruned() {
        use rumomail_core::mcp::AuditOutcome;
        let p = DemoProvider::empty();
        let ids: Vec<i64> = (0..5)
            .map(|n| {
                let entry =
                    McpAuditEntry::new("list_threads", AuditOutcome::Ok, &format!("call {n}"));
                p.append_mcp_audit(&entry).unwrap()
            })
            .collect();
        let page = p.list_mcp_audit(None, 2).unwrap();
        assert_eq!(
            page.iter().map(|e| e.id).collect::<Vec<_>>(),
            [ids[4], ids[3]]
        );
        let next = p.list_mcp_audit(Some(ids[3]), 10).unwrap();
        assert_eq!(next.len(), 3);
        assert_eq!(next[0].summary, "call 2");
        assert_eq!(p.prune_mcp_audit(2).unwrap(), 3);
        assert_eq!(p.list_mcp_audit(None, 10).unwrap().len(), 2);
    }

    #[test]
    fn plain_bodies_render_to_blocks_with_links_and_quotes() {
        let body = render_plain(
            "Hello Ada,\nsee https://example.com/doc.\n\n> quoted line\n>> deeper\n\n- one\n- two\n---\nBye",
        );
        assert_eq!(body.blocks.len(), 7);
        match &body.blocks[0] {
            BodyBlock::Paragraph { spans } => {
                let link = spans.iter().find(|s| s.link.is_some()).expect("a link");
                assert_eq!(link.text, "https://example.com/doc");
                assert_eq!(link.link.as_deref(), Some("https://example.com/doc"));
                let text: String = spans.iter().map(|s| s.text.as_str()).collect();
                assert_eq!(text, "Hello Ada,\nsee https://example.com/doc.");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(&body.blocks[1], BodyBlock::Quote { depth: 1, .. }));
        assert!(matches!(&body.blocks[2], BodyBlock::Quote { depth: 2, .. }));
        assert!(matches!(&body.blocks[3], BodyBlock::ListItem { .. }));
        assert!(matches!(&body.blocks[5], BodyBlock::Rule));
        // Dangerous schemes never become links.
        let body = render_plain("click javascript:alert(1) or file:///etc/passwd");
        match &body.blocks[0] {
            BodyBlock::Paragraph { spans } => assert!(spans.iter().all(|s| s.link.is_none())),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn contacts_are_suggested_by_name_or_address_prefix() {
        let p = DemoProvider::with_size(60);
        let hits = p.suggest_contacts(AccountScope::All, "pri", 5).unwrap();
        assert!(hits.iter().any(|a| a.email == "priya@northwind.example"));
        let hits = p.suggest_contacts(AccountScope::All, "raman", 5).unwrap();
        assert_eq!(hits[0].email, "priya@northwind.example");
        assert!(p.suggest_contacts(AccountScope::All, "", 3).unwrap().len() == 3);
        assert!(
            p.suggest_contacts(AccountScope::All, "zzzz", 3)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn accounts_can_be_added_and_removed() {
        let p = DemoProvider::empty();
        assert!(p.list_accounts().unwrap().is_empty());
        let a = p
            .insert_account(&NewAccount {
                connection: Default::default(),
                email: "New@Example.com".into(),
                display_name: "New".into(),
            })
            .unwrap();
        assert_eq!(a.email, "new@example.com");
        assert!(
            p.insert_account(&NewAccount {
                connection: Default::default(),
                email: "new@example.com".into(),
                display_name: "Dup".into(),
            })
            .is_err()
        );
        assert!(
            p.find_account_by_email("NEW@example.com")
                .unwrap()
                .is_some()
        );
        assert!(!p.list_labels(a.id).unwrap().is_empty());
        let events = p.subscribe();
        p.remove_account(a.id).unwrap();
        assert!(p.list_accounts().unwrap().is_empty());
        assert_eq!(events.try_recv().unwrap(), ServiceEvent::AccountsChanged);
        assert!(matches!(p.begin_add_account(), Err(Error::Config(_))));
    }

    #[test]
    fn demo_ai_streams_then_finishes_and_can_be_cancelled() {
        let thread = AiThread {
            subject: "Lunch".into(),
            messages: vec![rumomail_core::ai::AiMessage {
                from: Address::new("Mary Somerville", "mary@example.com"),
                text: "Tuesday at noon?".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let ai = DemoAi::instant();
        assert!(matches!(ai.status(), AiStatus::Available { .. }));
        let stream = ai
            .start(AiRequest::new(AiTask::Summarize {
                thread: thread.clone(),
                me: Address::default(),
            }))
            .unwrap();
        let mut events = Vec::new();
        while let Ok(event) = stream.events.try_recv() {
            events.push(event);
        }
        assert_eq!(events.first(), Some(&AiEvent::Started));
        let streamed: String = events
            .iter()
            .filter_map(|e| match e {
                AiEvent::Delta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        match events.last() {
            Some(AiEvent::Done {
                output: AiOutput::Text { text },
            }) => {
                assert_eq!(&streamed, text, "deltas concatenate to the output");
                assert!(text.contains("Lunch") && text.contains("Mary Somerville"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(ai.request_count(), 1);

        // Structured tasks do not stream raw text.
        let stream = ai
            .start(AiRequest::new(AiTask::Triage {
                thread,
                labels: vec![],
            }))
            .unwrap();
        assert!(matches!(stream.wait(), Ok(AiOutput::Triage { .. })));

        // The threaded variant honours cancellation.
        let slow = DemoAi::new();
        let stream = slow
            .start(AiRequest::new(AiTask::Rewrite {
                text: "one two three four five six seven eight nine ten".into(),
                style: rumomail_core::ai::RewriteStyle::Shorter,
            }))
            .unwrap();
        stream.cancel();
        assert!(matches!(stream.wait(), Err(Error::Cancelled)));
    }
}
