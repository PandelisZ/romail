//! [`MemoryStore`]: an in-memory [`MailStore`] that follows the contract in
//! `rumomail_core::store` (membership rule, pending-mutation overlay, outbox,
//! drafts). Used by this crate's tests so the sync engine and service can be
//! exercised without the SQLite crate; also handy for throw-away sessions.

use super::search::{SearchDoc, thread_matches};
use parking_lot::Mutex;
use rumomail_core::ThreadLocal;
use rumomail_core::backend::{RemoteLabel, RemoteMessage};
use rumomail_core::color::normalize_hex;
use rumomail_core::filters::{BlockedSender, Filter, RemoteFilter, VacationSettings};
use rumomail_core::identity::{
    Identity, RemoteIdentity, default_identity_key, memory as identity_memory, resolve_identities,
};
use rumomail_core::ids::FilterId;
use rumomail_core::labels::ReservedLabel;
use rumomail_core::labels::label_names_match;
use rumomail_core::mcp::McpAuditEntry;
use rumomail_core::model::{LabelColor, LabelPrefs};
use rumomail_core::mutation::{LabelDelta, Mutation, MutationState, PendingMutation};
use rumomail_core::query::{
    AccountScope, MailboxView, PageRequest, PageStart, ThreadCursor, ThreadPage, ThreadQuery,
};
use rumomail_core::search::SearchQuery;
use rumomail_core::shared::{SharedLabel, SharedLabelLink, SharedLabelSpec};
use rumomail_core::snooze::SnoozedThread;
use rumomail_core::store::{ChangeSet, LocalMutationResult, MailStore, RemoteBatch, StoreStats};
use rumomail_core::syncpolicy::BackfillPolicy;
use rumomail_core::system_labels::{self, ALL_MAIL, SPAM, TRASH, UNREAD};
use rumomail_core::{
    Account, AccountId, Address, Draft, DraftId, Error, Label, LabelId, LabelKind, Message,
    MessageBody, MessageId, MessageWithBody, MutationId, NewAccount, Result, SharedLabelId,
    SyncState, ThreadDetail, ThreadId, ThreadKey, ThreadSummary, Timestamp,
};
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Clone)]
struct Stored {
    message: Message,
    body: Option<MessageBody>,
}

#[derive(Default)]
struct Box_ {
    labels: Vec<RemoteLabel>,
    /// Local preferences of labels that have any.
    prefs: HashMap<LabelId, LabelPrefs>,
    messages: HashMap<MessageId, Stored>,
    /// Thread id -> message ids (unordered).
    threads: HashMap<ThreadId, Vec<MessageId>>,
    sync: SyncState,
    /// Per-thread state only this Mac knows (snooze wake times, resurfacing).
    /// Kept across `clear_mailbox`: the threads come back with the resync.
    local: HashMap<ThreadId, LocalRow>,
    filters: Vec<Filter>,
    vacation: Option<VacationSettings>,
    blocked: Vec<BlockedSender>,
}

#[derive(Clone, Default)]
struct LocalRow {
    snoozed_until: Option<Timestamp>,
    snoozed_at: Timestamp,
    resurfaced_at: Option<Timestamp>,
}

/// A shared label as stored (counts are computed on read).
#[derive(Clone)]
struct SharedRow {
    id: SharedLabelId,
    name: String,
    color: Option<LabelColor>,
    position: u32,
    show_in_sidebar: bool,
    links: Vec<SharedLabelLink>,
}

#[derive(Default)]
struct Inner {
    identities: Vec<Identity>,
    shared: Vec<SharedRow>,
    next_shared: i64,
    audit: Vec<McpAuditEntry>,
    next_audit: i64,
    accounts: Vec<Account>,
    next_account: i64,
    boxes: HashMap<AccountId, Box_>,
    outbox: Vec<PendingMutation>,
    next_mutation: i64,
    drafts: Vec<Draft>,
    settings: HashMap<String, String>,
    /// VIP addresses (A18), normalised, sorted.
    vips: Vec<String>,
}

/// See the module docs.
#[derive(Default)]
pub struct MemoryStore {
    inner: Mutex<Inner>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Labels a message contributes to thread membership.
fn contributes(message: &Message) -> Vec<&str> {
    if message.has_label(TRASH) {
        vec![TRASH]
    } else if message.has_label(SPAM) {
        vec![SPAM]
    } else {
        message.label_ids.iter().map(LabelId::as_str).collect()
    }
}

fn hidden(message: &Message) -> bool {
    message.has_label(TRASH) || message.has_label(SPAM)
}

impl Box_ {
    /// Messages of a thread, oldest first.
    fn thread_messages(&self, thread: &ThreadId) -> Vec<&Stored> {
        let mut messages: Vec<&Stored> = self
            .threads
            .get(thread)
            .into_iter()
            .flatten()
            .filter_map(|id| self.messages.get(id))
            .collect();
        messages.sort_by(|a, b| {
            a.message
                .date
                .cmp(&b.message.date)
                .then_with(|| a.message.id.cmp(&b.message.id))
        });
        messages
    }

    fn summary(&self, account: AccountId, thread: &ThreadId) -> Option<ThreadSummary> {
        let all = self.thread_messages(thread);
        let first = all.first()?;
        let visible: Vec<&Stored> = all
            .iter()
            .copied()
            .filter(|s| !hidden(&s.message))
            .collect();
        let set = if visible.is_empty() {
            all.clone()
        } else {
            visible
        };
        let newest = set.last()?;
        let mut participants: Vec<Address> = Vec::new();
        let mut label_ids: Vec<LabelId> = Vec::new();
        for stored in &set {
            let from = &stored.message.from;
            if !from.email.is_empty() && !participants.iter().any(|p| p.same_mailbox(&from.email)) {
                participants.push(from.clone());
            }
            for label in &stored.message.label_ids {
                if !label_ids.contains(label) {
                    label_ids.push(label.clone());
                }
            }
        }
        let any = |label: &str| set.iter().any(|s| s.message.has_label(label));
        let reserved = |which: ReservedLabel| {
            self.reserved_id(which)
                .is_some_and(|id| label_ids.contains(&id))
        };
        let row = self.local.get(thread);
        let local = ThreadLocal {
            // A wake time only means something while the thread is snoozed.
            snoozed_until: row
                .and_then(|r| r.snoozed_until)
                .filter(|_| reserved(ReservedLabel::Snoozed)),
            resurfaced_at: row.and_then(|r| r.resurfaced_at),
            muted: reserved(ReservedLabel::Muted),
        };
        Some(ThreadSummary {
            local,
            key: ThreadKey::new(account, thread.clone()),
            subject: first.message.subject.clone(),
            snippet: newest.message.snippet.clone(),
            participants,
            last_date: newest.message.date,
            message_count: set.len() as u32,
            unread: any(UNREAD),
            starred: any(system_labels::STARRED),
            important: any(system_labels::IMPORTANT),
            has_attachments: set
                .iter()
                .any(|s| s.message.attachments.iter().any(|a| !a.inline)),
            has_draft: any(system_labels::DRAFT),
            label_ids,
        })
    }

    /// The id of one of RumoMail's own labels in this mailbox, if it exists.
    fn reserved_id(&self, which: ReservedLabel) -> Option<LabelId> {
        self.labels
            .iter()
            .find(|l| l.kind == LabelKind::User && label_names_match(&l.name, which.name()))
            .map(|l| l.id.clone())
    }

    /// Forget wake times of cached threads that no longer carry the Snoozed
    /// label (un-snoozed in another client).
    fn drop_ended_snoozes(&mut self, threads: &HashSet<ThreadId>) {
        let snoozed = self.reserved_id(ReservedLabel::Snoozed);
        for thread in threads {
            let Some(ids) = self.threads.get(thread) else {
                continue; // not cached: keep the wake time
            };
            let carries = snoozed.as_ref().is_some_and(|label| {
                ids.iter().any(|id| {
                    self.messages
                        .get(id)
                        .is_some_and(|s| s.message.label_ids.contains(label))
                })
            });
            if !carries && let Some(row) = self.local.get_mut(thread) {
                row.snoozed_until = None;
            }
        }
    }

    /// Whether some visible message of the thread is from, to or cc `email`.
    fn involves(&self, thread: &ThreadId, email: &str) -> bool {
        self.thread_messages(thread).iter().any(|s| {
            let m = &s.message;
            !hidden(m)
                && std::iter::once(&m.from)
                    .chain(&m.to)
                    .chain(&m.cc)
                    .any(|a| a.same_mailbox(email))
        })
    }

    /// Labels the thread is listed under (plus `ROMAIL_ALL`).
    fn membership(&self, thread: &ThreadId) -> BTreeSet<String> {
        let mut labels = BTreeSet::new();
        for stored in self.thread_messages(thread) {
            if !hidden(&stored.message) {
                labels.insert(ALL_MAIL.to_owned());
            }
            labels.extend(contributes(&stored.message).into_iter().map(str::to_owned));
        }
        labels
    }

    /// **(A16)** The newest visible message that is not a draft is the
    /// user's own (`SENT`, or from `own_email`), as the SQLite store's
    /// `WAITING` membership.
    fn waiting(&self, thread: &ThreadId, own_email: &str) -> bool {
        self.thread_messages(thread)
            .into_iter()
            .filter(|s| !hidden(&s.message) && !s.message.has_label(system_labels::DRAFT))
            .max_by_key(|s| s.message.date)
            .is_some_and(|s| {
                s.message.has_label(system_labels::SENT)
                    || (!own_email.is_empty() && s.message.from.same_mailbox(own_email))
            })
    }

    fn listed_under(&self, thread: &ThreadId, label: &str) -> bool {
        self.thread_messages(thread).iter().any(|s| {
            if label == ALL_MAIL {
                !hidden(&s.message)
            } else {
                contributes(&s.message).contains(&label)
            }
        })
    }

    fn unread_under(&self, thread: &ThreadId, label: &str) -> bool {
        self.thread_messages(thread).iter().any(|s| {
            s.message.has_label(UNREAD)
                && if label == ALL_MAIL {
                    !hidden(&s.message)
                } else {
                    contributes(&s.message).contains(&label)
                }
        })
    }

    fn label_name(&self, id: &str) -> String {
        self.labels
            .iter()
            .find(|l| l.id.as_str() == id)
            .map(|l| l.name.clone())
            .unwrap_or_else(|| id.to_owned())
    }

    /// `shared_names`: for labels of this account linked to a shared label,
    /// the shared label's name (so `label:<shared name>` finds them even if
    /// the Gmail label is called something else).
    fn matches_search(
        &self,
        thread: &ThreadId,
        query: &SearchQuery,
        now: Timestamp,
        shared_names: &HashMap<LabelId, String>,
    ) -> bool {
        let messages = self.thread_messages(thread);
        let texts: Vec<String> = messages
            .iter()
            .map(|s| {
                let body = s
                    .body
                    .as_ref()
                    .map(|b| match (&b.plain, &b.html) {
                        (Some(plain), _) => plain.clone(),
                        (None, Some(html)) => crate::mime::html_to_blocks(html).to_plain_text(),
                        _ => String::new(),
                    })
                    .unwrap_or_default();
                format!("{} {}", s.message.snippet, body)
            })
            .collect();
        let docs: Vec<SearchDoc<'_>> = messages
            .iter()
            .zip(&texts)
            .map(|(s, text)| SearchDoc {
                from: &s.message.from,
                to: &s.message.to,
                cc: &s.message.cc,
                bcc: &s.message.bcc,
                subject: &s.message.subject,
                text,
                label_ids: s.message.label_ids.iter().map(LabelId::as_str).collect(),
                label_names: s
                    .message
                    .label_ids
                    .iter()
                    .flat_map(|l| {
                        std::iter::once(self.label_name(l.as_str()))
                            .chain(shared_names.get(l).cloned())
                    })
                    .collect(),
                filenames: s
                    .message
                    .attachments
                    .iter()
                    .map(|a| a.filename.as_str())
                    .collect(),
                date: s.message.date,
            })
            .collect();
        thread_matches(query, &docs, now)
    }

    fn remove_message(&mut self, id: &MessageId) -> Option<ThreadId> {
        let stored = self.messages.remove(id)?;
        let thread = stored.message.thread_id;
        if let Some(ids) = self.threads.get_mut(&thread) {
            ids.retain(|m| m != id);
            if ids.is_empty() {
                self.threads.remove(&thread);
            }
        }
        Some(thread)
    }

    fn upsert(&mut self, remote: &RemoteMessage) {
        let id = remote.message.id.clone();
        let mut message = remote.message.clone();
        message.snippet = rumomail_core::model::clean_snippet(&message.snippet).to_owned();
        let mut body = remote.body.clone();
        if let Some(existing) = self.messages.get(&id) {
            if body.is_none() {
                body = existing.body.clone();
            }
            if !remote.attachments_known {
                message.attachments = existing.message.attachments.clone();
            }
            if existing.message.thread_id != message.thread_id {
                self.remove_message(&id);
            }
        }
        let ids = self.threads.entry(message.thread_id.clone()).or_default();
        if !ids.contains(&id) {
            ids.push(id.clone());
        }
        self.messages.insert(id, Stored { message, body });
    }
}

/// `(best name, times written to, times seen, last seen)` per address.
type ContactStats = (Option<String>, u32, u32, Timestamp);

/// State of a set of threads, for computing a [`ChangeSet`] by comparison.
type Snapshot = HashMap<
    ThreadId,
    (
        Option<ThreadSummary>,
        BTreeSet<String>,
        Vec<(MessageId, Vec<LabelId>)>,
    ),
>;

fn snapshot(mailbox: &Box_, account: AccountId, threads: &HashSet<ThreadId>) -> Snapshot {
    // Label order is not meaningful: compare as sorted lists.
    let sorted = |labels: &[LabelId]| {
        let mut labels = labels.to_vec();
        labels.sort();
        labels
    };
    threads
        .iter()
        .map(|thread| {
            let messages = mailbox
                .thread_messages(thread)
                .iter()
                .map(|s| (s.message.id.clone(), sorted(&s.message.label_ids)))
                .collect();
            let summary = mailbox.summary(account, thread).map(|mut summary| {
                summary.label_ids = sorted(&summary.label_ids);
                summary
            });
            (
                thread.clone(),
                (summary, mailbox.membership(thread), messages),
            )
        })
        .collect()
}

fn diff(account: AccountId, before: &Snapshot, after: &Snapshot, order: &[ThreadId]) -> ChangeSet {
    let mut changes = ChangeSet::empty(account);
    let mut labels: BTreeSet<String> = BTreeSet::new();
    for thread in order {
        let (Some(old), Some(new)) = (before.get(thread), after.get(thread)) else {
            continue;
        };
        if old == new {
            continue;
        }
        match (&old.0, &new.0) {
            (Some(_), None) => changes.threads_removed.push(thread.clone()),
            (_, Some(_)) => changes.threads_changed.push(thread.clone()),
            (None, None) => continue,
        }
        labels.extend(old.1.iter().cloned());
        labels.extend(new.1.iter().cloned());
        // Read state changes move unread counts of every listed label.
        for (id, _) in &new.2 {
            if !old.2.iter().any(|(old_id, _)| old_id == id) {
                changes.messages_added.push(id.clone());
            }
        }
    }
    changes.labels_changed = labels.into_iter().map(LabelId::new).collect();
    changes
}

impl Inner {
    fn mailbox(&mut self, account: AccountId) -> Result<&mut Box_> {
        if !self.accounts.iter().any(|a| a.id == account) {
            return Err(Error::not_found(format!("account {account}")));
        }
        Ok(self.boxes.entry(account).or_default())
    }

    /// Re-apply pending label deltas to the given threads, in outbox order.
    fn overlay(&mut self, account: AccountId, threads: &HashSet<ThreadId>) {
        let pending: Vec<Mutation> = self
            .outbox
            .iter()
            .filter(|m| m.account_id == account && m.state == MutationState::Pending)
            .map(|m| m.mutation.clone())
            .collect();
        let Some(mailbox) = self.boxes.get_mut(&account) else {
            return;
        };
        for mutation in pending {
            let Some(delta) = mutation.label_delta() else {
                continue;
            };
            for thread in mutation.thread_ids() {
                if threads.contains(thread) {
                    apply_to_thread(mailbox, thread, &delta);
                }
            }
            for id in mutation.message_ids() {
                if let Some(stored) = mailbox.messages.get_mut(id)
                    && threads.contains(&stored.message.thread_id)
                {
                    delta.apply_to(&mut stored.message.label_ids);
                }
            }
        }
    }
}

fn apply_to_thread(mailbox: &mut Box_, thread: &ThreadId, delta: &LabelDelta) {
    let ids = mailbox.threads.get(thread).cloned().unwrap_or_default();
    for id in ids {
        if let Some(stored) = mailbox.messages.get_mut(&id) {
            delta.apply_to(&mut stored.message.label_ids);
        }
    }
}

const SYSTEM_ORDER: [&str; 14] = [
    "INBOX",
    "STARRED",
    "SENT",
    "DRAFT",
    "IMPORTANT",
    "SPAM",
    "TRASH",
    "CATEGORY_PERSONAL",
    "CATEGORY_SOCIAL",
    "CATEGORY_PROMOTIONS",
    "CATEGORY_UPDATES",
    "CATEGORY_FORUMS",
    "UNREAD",
    "CHAT",
];

fn to_label(mailbox: &Box_, account: AccountId, remote: &RemoteLabel) -> Label {
    let id = remote.id.as_str();
    let mut total = 0;
    let mut unread = 0;
    for thread in mailbox.threads.keys() {
        if mailbox.listed_under(thread, id) {
            total += 1;
            if mailbox.unread_under(thread, id) {
                unread += 1;
            }
        }
    }
    Label {
        account_id: account,
        id: remote.id.clone(),
        name: remote.name.clone(),
        kind: remote.kind,
        color: remote.color.clone(),
        show_in_sidebar: remote.show_in_sidebar,
        threads_total: total,
        threads_unread: unread,
        local: mailbox.prefs.get(&remote.id).cloned().unwrap_or_default(),
    }
}

fn sort_key(summary: &ThreadSummary) -> (Timestamp, AccountId, ThreadId) {
    (
        summary.sort_date(),
        summary.key.account_id,
        summary.key.thread_id.clone(),
    )
}

impl Inner {
    /// Every row matching `query`, newest first.
    fn rows(&self, query: &ThreadQuery) -> Vec<ThreadSummary> {
        let search = match &query.view {
            MailboxView::Search(text) => {
                let parsed = SearchQuery::parse(text);
                if parsed.is_empty() {
                    return Vec::new();
                }
                Some(parsed)
            }
            MailboxView::Label(_)
            | MailboxView::SharedLabel(_)
            | MailboxView::Reserved(_)
            | MailboxView::Contact(_)
            | MailboxView::Waiting { .. }
            | MailboxView::Channel(_) => None,
        };
        let shared_view = match &query.view {
            MailboxView::SharedLabel(id) => match self.shared.iter().find(|s| s.id == *id) {
                Some(row) => Some(row),
                None => return Vec::new(),
            },
            _ => None,
        };
        let now = Timestamp::now();
        let mut rows = Vec::new();
        for (account, mailbox) in &self.boxes {
            if !query.scope.includes(*account) {
                continue;
            }
            let linked = shared_view.and_then(|row| {
                row.links
                    .iter()
                    .find(|l| l.account_id == *account)
                    .map(|l| l.label_id.clone())
            });
            if shared_view.is_some() && linked.is_none() {
                continue;
            }
            let shared_names: HashMap<LabelId, String> = self
                .shared
                .iter()
                .flat_map(|row| {
                    row.links
                        .iter()
                        .filter(|l| l.account_id == *account)
                        .map(|l| (l.label_id.clone(), row.name.clone()))
                })
                .collect();
            let own_email = self
                .accounts
                .iter()
                .find(|a| a.id == *account)
                .map(|a| a.email.clone())
                .unwrap_or_default();
            for thread in mailbox.threads.keys() {
                let included = match (&query.view, &search) {
                    (MailboxView::Waiting { older_than_days }, _) => {
                        let cutoff = now
                            .0
                            .saturating_sub(i64::from(*older_than_days).saturating_mul(86_400_000));
                        mailbox.waiting(thread, &own_email)
                            && mailbox
                                .summary(*account, thread)
                                .is_some_and(|s| s.sort_date().0 <= cutoff)
                    }
                    (MailboxView::Label(label), _) => mailbox.listed_under(thread, label.as_str()),
                    (MailboxView::Reserved(which), _) => mailbox
                        .reserved_id(*which)
                        .is_some_and(|label| mailbox.listed_under(thread, label.as_str())),
                    (MailboxView::Contact(email), _) => mailbox.involves(thread, email),
                    (MailboxView::SharedLabel(_), _) => linked
                        .as_ref()
                        .is_some_and(|label| mailbox.listed_under(thread, label.as_str())),
                    (_, Some(parsed)) => mailbox.matches_search(thread, parsed, now, &shared_names),
                    _ => false,
                };
                if included {
                    rows.extend(mailbox.summary(*account, thread));
                }
            }
        }
        rows.sort_by_key(|row| std::cmp::Reverse(sort_key(row)));
        rows
    }
}

/// Remove label `id` from the mailbox: the row, its prefs and every message.
/// Returns the threads whose messages carried it.
fn strip_label(mailbox: &mut Box_, id: &LabelId) -> (bool, Vec<ThreadId>) {
    let existed = mailbox.labels.iter().any(|l| l.id == *id);
    mailbox.labels.retain(|l| l.id != *id);
    mailbox.prefs.remove(id);
    let mut threads: Vec<ThreadId> = Vec::new();
    for stored in mailbox.messages.values_mut() {
        let before = stored.message.label_ids.len();
        stored.message.label_ids.retain(|l| l != id);
        if stored.message.label_ids.len() != before && !threads.contains(&stored.message.thread_id)
        {
            threads.push(stored.message.thread_id.clone());
        }
    }
    threads.sort();
    (existed, threads)
}

/// The local effect of a label-definition mutation on the label rows
/// (message label sets are handled by the callers for deletes).
fn apply_label_edit(mailbox: &mut Box_, mutation: &Mutation) {
    match mutation {
        Mutation::CreateLabel { label_id, spec } => {
            if !mailbox.labels.iter().any(|l| l.id == *label_id) {
                mailbox.labels.push(RemoteLabel {
                    id: label_id.clone(),
                    name: spec.name.clone(),
                    kind: LabelKind::User,
                    color: spec.color.clone(),
                    show_in_sidebar: spec.show_in_sidebar,
                });
            }
        }
        Mutation::UpdateLabel { label_id, spec } => {
            if let Some(label) = mailbox.labels.iter_mut().find(|l| l.id == *label_id) {
                if label.kind == LabelKind::User {
                    label.name = spec.name.clone();
                    label.color = spec.color.clone();
                }
                label.show_in_sidebar = spec.show_in_sidebar;
            }
        }
        _ => {}
    }
}

impl Inner {
    fn drop_links_to(&mut self, account: AccountId, label: &LabelId) {
        for row in &mut self.shared {
            row.links
                .retain(|l| !(l.account_id == account && l.label_id == *label));
        }
    }

    fn shared_label(&self, row: &SharedRow) -> SharedLabel {
        let position_of = |account: AccountId| {
            self.accounts
                .iter()
                .find(|a| a.id == account)
                .map_or(u32::MAX, |a| a.position)
        };
        let mut links = row.links.clone();
        links.sort_by_key(|l| (position_of(l.account_id), l.account_id));
        let mut total = 0;
        let mut unread = 0;
        for link in &links {
            if let Some(mailbox) = self.boxes.get(&link.account_id) {
                for thread in mailbox.threads.keys() {
                    if mailbox.listed_under(thread, link.label_id.as_str()) {
                        total += 1;
                        if mailbox.unread_under(thread, link.label_id.as_str()) {
                            unread += 1;
                        }
                    }
                }
            }
        }
        SharedLabel {
            id: row.id,
            name: row.name.clone(),
            color: row.color.clone(),
            position: row.position,
            show_in_sidebar: row.show_in_sidebar,
            links,
            threads_total: total,
            threads_unread: unread,
        }
    }

    fn check_shared_name(&self, name: &str, except: Option<SharedLabelId>) -> Result<String> {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err(Error::Invalid("A shared label needs a name.".into()));
        }
        if self
            .shared
            .iter()
            .any(|s| Some(s.id) != except && label_names_match(&s.name, &name))
        {
            return Err(Error::Invalid(format!(
                "A shared label named \"{name}\" already exists."
            )));
        }
        Ok(name)
    }

    fn densify_shared(&mut self) {
        self.shared.sort_by_key(|s| (s.position, s.id));
        for (position, row) in self.shared.iter_mut().enumerate() {
            row.position = position as u32;
        }
    }
}

impl MailStore for MemoryStore {
    // ----- accounts ---------------------------------------------------------

    fn list_accounts(&self) -> Result<Vec<Account>> {
        let mut accounts = self.inner.lock().accounts.clone();
        accounts.sort_by_key(|a| a.position);
        Ok(accounts)
    }

    fn get_account(&self, id: AccountId) -> Result<Option<Account>> {
        Ok(self
            .inner
            .lock()
            .accounts
            .iter()
            .find(|a| a.id == id)
            .cloned())
    }

    fn find_account_by_email(&self, email: &str) -> Result<Option<Account>> {
        let email = email.trim();
        Ok(self
            .inner
            .lock()
            .accounts
            .iter()
            .find(|a| a.email.eq_ignore_ascii_case(email))
            .cloned())
    }

    fn insert_account(&self, new: &NewAccount) -> Result<Account> {
        let email = new.email.trim().to_ascii_lowercase();
        let mut inner = self.inner.lock();
        if inner.accounts.iter().any(|a| a.email == email) {
            return Err(Error::Invalid(format!(
                "the account {email} already exists"
            )));
        }
        inner.next_account += 1;
        let color_index = (0..=u8::MAX)
            .find(|i| !inner.accounts.iter().any(|a| a.color_index == *i))
            .unwrap_or(0);
        let account = Account {
            connection: new.connection.clone(),
            id: AccountId(inner.next_account),
            email,
            display_name: new.display_name.clone(),
            position: inner.accounts.len() as u32,
            color_index,
            alias: None,
            color: None,
            notify: rumomail_core::notify::NotifyRule::default(),
            signature: String::new(),
            authenticated: true,
            created_at: Timestamp::now(),
        };
        inner.accounts.push(account.clone());
        inner.boxes.insert(account.id, Box_::default());
        Ok(account)
    }

    fn update_account(&self, account: &Account) -> Result<()> {
        let color = match &account.color {
            None => None,
            Some(color) => Some(normalize_hex(color).ok_or_else(|| {
                Error::Invalid(format!("\"{color}\" is not a colour (use #rrggbb)."))
            })?),
        };
        let mut inner = self.inner.lock();
        let existing = inner
            .accounts
            .iter_mut()
            .find(|a| a.id == account.id)
            .ok_or_else(|| Error::not_found(format!("account {}", account.id)))?;
        existing.display_name = account.display_name.clone();
        existing.position = account.position;
        existing.color_index = account.color_index;
        existing.alias = account.alias.clone();
        existing.color = color;
        existing.notify = account.notify;
        existing.signature = account.signature.clone();
        existing.authenticated = account.authenticated;
        Ok(())
    }

    fn delete_account(&self, id: AccountId) -> Result<()> {
        let mut inner = self.inner.lock();
        inner.accounts.retain(|a| a.id != id);
        inner.accounts.sort_by_key(|a| a.position);
        for (position, account) in inner.accounts.iter_mut().enumerate() {
            account.position = position as u32;
        }
        inner.boxes.remove(&id);
        inner.outbox.retain(|m| m.account_id != id);
        inner.drafts.retain(|d| d.account_id != id);
        for row in &mut inner.shared {
            row.links.retain(|l| l.account_id != id);
        }
        Ok(())
    }

    // ----- sync state ------------------------------------------------------

    fn sync_state(&self, account: AccountId) -> Result<SyncState> {
        Ok(self
            .inner
            .lock()
            .boxes
            .get(&account)
            .map(|b| b.sync.clone())
            .unwrap_or_default())
    }

    fn set_sync_state(&self, account: AccountId, state: &SyncState) -> Result<()> {
        self.inner.lock().mailbox(account)?.sync = state.clone();
        Ok(())
    }

    // ----- labels ----------------------------------------------------------

    fn list_labels(&self, account: AccountId) -> Result<Vec<Label>> {
        let inner = self.inner.lock();
        let Some(mailbox) = inner.boxes.get(&account) else {
            return Ok(Vec::new());
        };
        let mut labels: Vec<Label> = mailbox
            .labels
            .iter()
            .map(|l| to_label(mailbox, account, l))
            .collect();
        let rank = |label: &Label| match label.kind {
            LabelKind::System => (
                0,
                SYSTEM_ORDER
                    .iter()
                    .position(|id| *id == label.id.as_str())
                    .unwrap_or(SYSTEM_ORDER.len()),
                label.name.to_lowercase(),
            ),
            LabelKind::User => (1, 0, label.name.to_lowercase()),
        };
        labels.sort_by_key(rank);
        Ok(labels)
    }

    fn get_label(&self, account: AccountId, id: &LabelId) -> Result<Option<Label>> {
        let inner = self.inner.lock();
        Ok(inner.boxes.get(&account).and_then(|mailbox| {
            mailbox
                .labels
                .iter()
                .find(|l| l.id == *id)
                .map(|l| to_label(mailbox, account, l))
        }))
    }

    fn replace_labels(&self, account: AccountId, labels: &[RemoteLabel]) -> Result<bool> {
        let mut inner = self.inner.lock();
        let pending: Vec<Mutation> = inner
            .outbox
            .iter()
            .filter(|m| {
                m.account_id == account
                    && m.state == MutationState::Pending
                    && m.mutation.is_label_edit()
            })
            .map(|m| m.mutation.clone())
            .collect();
        let mailbox = inner.mailbox(account)?;
        let mut old = mailbox.labels.clone();
        // The server's set, plus labels whose creation is still queued.
        let mut new = labels.to_vec();
        for label in &mailbox.labels {
            if label.id.is_local() && !new.iter().any(|l| l.id == label.id) {
                new.push(label.clone());
            }
        }
        mailbox.labels = new;
        // Pending edits win over the server's (stale) view.
        for mutation in &pending {
            match mutation {
                Mutation::UpdateLabel { .. } => apply_label_edit(mailbox, mutation),
                Mutation::DeleteLabel { label_id } => {
                    mailbox.labels.retain(|l| l.id != *label_id);
                }
                _ => {}
            }
        }
        let kept: HashSet<LabelId> = mailbox.labels.iter().map(|l| l.id.clone()).collect();
        mailbox.prefs.retain(|id, _| kept.contains(id));
        let mut now = mailbox.labels.clone();
        old.sort_by(|a, b| a.id.cmp(&b.id));
        now.sort_by(|a, b| a.id.cmp(&b.id));
        let changed = old != now;
        let mut links_changed = false;
        for row in &mut inner.shared {
            let before = row.links.len();
            row.links
                .retain(|l| l.account_id != account || kept.contains(&l.label_id));
            links_changed |= row.links.len() != before;
        }
        Ok(changed || links_changed)
    }

    fn upsert_label(&self, account: AccountId, label: &RemoteLabel) -> Result<()> {
        let mut inner = self.inner.lock();
        let mailbox = inner.mailbox(account)?;
        match mailbox.labels.iter_mut().find(|l| l.id == label.id) {
            Some(existing) => *existing = label.clone(),
            None => mailbox.labels.push(label.clone()),
        }
        Ok(())
    }

    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<ChangeSet> {
        let mut inner = self.inner.lock();
        let mailbox = inner.mailbox(account)?;
        let (existed, threads) = strip_label(mailbox, id);
        inner.drop_links_to(account, id);
        let mut changes = ChangeSet::empty(account);
        changes.threads_changed = threads;
        if existed || !changes.threads_changed.is_empty() {
            changes.labels_changed.push(id.clone());
        }
        Ok(changes)
    }

    fn set_label_prefs(&self, account: AccountId, id: &LabelId, prefs: &LabelPrefs) -> Result<()> {
        let mut inner = self.inner.lock();
        let mailbox = inner.mailbox(account)?;
        if !mailbox.labels.iter().any(|l| l.id == *id) {
            return Err(Error::not_found(format!("label {id}")));
        }
        if *prefs == LabelPrefs::default() {
            mailbox.prefs.remove(id);
        } else {
            mailbox.prefs.insert(id.clone(), prefs.clone());
        }
        Ok(())
    }

    fn rebind_label(
        &self,
        account: AccountId,
        local_id: &LabelId,
        remote_id: &LabelId,
    ) -> Result<ChangeSet> {
        let mut inner = self.inner.lock();
        let mut changes = ChangeSet::empty(account);
        let mailbox = inner.mailbox(account)?;
        if local_id == remote_id || !mailbox.labels.iter().any(|l| l.id == *local_id) {
            return Ok(changes);
        }
        // Label row: merge into an existing remote row, local prefs winning.
        let remote_exists = mailbox.labels.iter().any(|l| l.id == *remote_id);
        if remote_exists {
            mailbox.labels.retain(|l| l.id != *local_id);
        } else if let Some(label) = mailbox.labels.iter_mut().find(|l| l.id == *local_id) {
            label.id = remote_id.clone();
        }
        match mailbox.prefs.remove(local_id) {
            Some(prefs) => {
                mailbox.prefs.insert(remote_id.clone(), prefs);
            }
            None if !remote_exists => {
                mailbox.prefs.remove(remote_id);
            }
            None => {}
        }
        // Messages.
        for stored in mailbox.messages.values_mut() {
            let labels = &mut stored.message.label_ids;
            if labels.contains(local_id) {
                labels.retain(|l| l != local_id);
                if !labels.contains(remote_id) {
                    labels.push(remote_id.clone());
                }
                if !changes.threads_changed.contains(&stored.message.thread_id) {
                    changes
                        .threads_changed
                        .push(stored.message.thread_id.clone());
                }
            }
        }
        changes.threads_changed.sort();
        changes.labels_changed = vec![local_id.clone(), remote_id.clone()];
        // Shared links and the outbox.
        for row in &mut inner.shared {
            for link in &mut row.links {
                if link.account_id == account && link.label_id == *local_id {
                    link.label_id = remote_id.clone();
                }
            }
        }
        for entry in inner.outbox.iter_mut().filter(|m| m.account_id == account) {
            entry.mutation.rebind_label(local_id, remote_id);
        }
        Ok(changes)
    }

    // ----- shared labels -------------------------------------------------------

    fn list_shared_labels(&self) -> Result<Vec<SharedLabel>> {
        let inner = self.inner.lock();
        let mut out: Vec<SharedLabel> =
            inner.shared.iter().map(|r| inner.shared_label(r)).collect();
        out.sort_by_key(|s| (s.position, s.id));
        Ok(out)
    }

    fn create_shared_label(&self, spec: &SharedLabelSpec) -> Result<SharedLabel> {
        let mut inner = self.inner.lock();
        let name = inner.check_shared_name(&spec.name, None)?;
        inner.next_shared += 1;
        let row = SharedRow {
            id: SharedLabelId(inner.next_shared),
            name,
            color: spec.color.clone(),
            position: inner.shared.len() as u32,
            show_in_sidebar: true,
            links: Vec::new(),
        };
        inner.shared.push(row.clone());
        Ok(inner.shared_label(&row))
    }

    fn update_shared_label(&self, label: &SharedLabel) -> Result<()> {
        let mut inner = self.inner.lock();
        if !inner.shared.iter().any(|s| s.id == label.id) {
            return Err(Error::not_found(format!("shared label {}", label.id.0)));
        }
        let name = inner.check_shared_name(&label.name, Some(label.id))?;
        // Moving one label shifts the others so positions stay dense.
        let target = label.position;
        for row in &mut inner.shared {
            if row.id == label.id {
                row.name = name.clone();
                row.color = label.color.clone();
                row.show_in_sidebar = label.show_in_sidebar;
            }
        }
        let current = inner
            .shared
            .iter()
            .find(|s| s.id == label.id)
            .map_or(target, |s| s.position);
        if current != target {
            inner.shared.sort_by_key(|s| (s.position, s.id));
            if let Some(from) = inner.shared.iter().position(|s| s.id == label.id) {
                let row = inner.shared.remove(from);
                let to = (target as usize).min(inner.shared.len());
                inner.shared.insert(to, row);
            }
            for (position, row) in inner.shared.iter_mut().enumerate() {
                row.position = position as u32;
            }
        }
        Ok(())
    }

    fn delete_shared_label(&self, id: SharedLabelId) -> Result<bool> {
        let mut inner = self.inner.lock();
        let before = inner.shared.len();
        inner.shared.retain(|s| s.id != id);
        inner.densify_shared();
        Ok(inner.shared.len() != before)
    }

    fn link_shared_label(
        &self,
        id: SharedLabelId,
        account: AccountId,
        label: &LabelId,
    ) -> Result<()> {
        let mut inner = self.inner.lock();
        if !inner.shared.iter().any(|s| s.id == id) {
            return Err(Error::not_found(format!("shared label {}", id.0)));
        }
        let kind = inner
            .boxes
            .get(&account)
            .and_then(|b| b.labels.iter().find(|l| l.id == *label))
            .map(|l| l.kind)
            .ok_or_else(|| Error::not_found(format!("label {label}")))?;
        if kind == LabelKind::System {
            return Err(Error::Invalid(
                "System labels cannot be part of a shared label.".into(),
            ));
        }
        if inner.shared.iter().any(|s| {
            s.id != id
                && s.links
                    .iter()
                    .any(|l| l.account_id == account && l.label_id == *label)
        }) {
            return Err(Error::Invalid(
                "That label already belongs to another shared label.".into(),
            ));
        }
        if let Some(row) = inner.shared.iter_mut().find(|s| s.id == id) {
            row.links.retain(|l| l.account_id != account);
            row.links.push(SharedLabelLink {
                account_id: account,
                label_id: label.clone(),
            });
        }
        Ok(())
    }

    fn unlink_shared_label(&self, id: SharedLabelId, account: AccountId) -> Result<bool> {
        let mut inner = self.inner.lock();
        let Some(row) = inner.shared.iter_mut().find(|s| s.id == id) else {
            return Ok(false);
        };
        let before = row.links.len();
        row.links.retain(|l| l.account_id != account);
        Ok(row.links.len() != before)
    }

    // ----- MCP audit trail -------------------------------------------------------

    fn append_mcp_audit(&self, entry: &McpAuditEntry) -> Result<i64> {
        let mut inner = self.inner.lock();
        inner.next_audit += 1;
        let mut entry = entry.clone();
        entry.id = inner.next_audit;
        inner.audit.push(entry);
        Ok(inner.next_audit)
    }

    fn list_mcp_audit(&self, before: Option<i64>, limit: u32) -> Result<Vec<McpAuditEntry>> {
        let inner = self.inner.lock();
        Ok(inner
            .audit
            .iter()
            .rev()
            .filter(|e| before.is_none_or(|b| e.id < b))
            .take(limit.clamp(1, 500) as usize)
            .cloned()
            .collect())
    }

    fn prune_mcp_audit(&self, keep: u32) -> Result<u64> {
        let mut inner = self.inner.lock();
        let excess = inner.audit.len().saturating_sub(keep as usize);
        inner.audit.drain(..excess);
        Ok(excess as u64)
    }

    // ----- threads: reads --------------------------------------------------

    fn list_threads(&self, query: &ThreadQuery, page: &PageRequest) -> Result<ThreadPage> {
        let rows = self.inner.lock().rows(query);
        let limit = page.clamped_limit() as usize;
        let start = match &page.start {
            PageStart::Top => 0,
            PageStart::Offset(offset) => (*offset).min(rows.len() as u64) as usize,
            PageStart::After(cursor) => {
                let key = (
                    cursor.last_date,
                    cursor.account_id,
                    cursor.thread_id.clone(),
                );
                rows.iter()
                    .position(|row| sort_key(row) < key)
                    .unwrap_or(rows.len())
            }
        };
        let threads: Vec<ThreadSummary> = rows.iter().skip(start).take(limit).cloned().collect();
        let more = start + threads.len() < rows.len();
        let next = if more {
            threads.last().map(ThreadCursor::after)
        } else {
            None
        };
        Ok(ThreadPage { threads, next })
    }

    fn count_threads(&self, query: &ThreadQuery) -> Result<u64> {
        Ok(self.inner.lock().rows(query).len() as u64)
    }

    fn get_thread_summaries(&self, keys: &[ThreadKey]) -> Result<Vec<ThreadSummary>> {
        let inner = self.inner.lock();
        Ok(keys
            .iter()
            .filter_map(|key| {
                inner
                    .boxes
                    .get(&key.account_id)?
                    .summary(key.account_id, &key.thread_id)
            })
            .collect())
    }

    fn get_thread(&self, key: &ThreadKey) -> Result<Option<ThreadDetail>> {
        let inner = self.inner.lock();
        let Some(mailbox) = inner.boxes.get(&key.account_id) else {
            return Ok(None);
        };
        let Some(summary) = mailbox.summary(key.account_id, &key.thread_id) else {
            return Ok(None);
        };
        let messages = mailbox
            .thread_messages(&key.thread_id)
            .into_iter()
            .map(|s| MessageWithBody {
                message: s.message.clone(),
                body: s.body.clone(),
            })
            .collect();
        Ok(Some(ThreadDetail { summary, messages }))
    }

    fn get_message(&self, account: AccountId, id: &MessageId) -> Result<Option<Message>> {
        let inner = self.inner.lock();
        Ok(inner
            .boxes
            .get(&account)
            .and_then(|b| b.messages.get(id))
            .map(|s| s.message.clone()))
    }

    fn get_body(&self, account: AccountId, id: &MessageId) -> Result<Option<MessageBody>> {
        let inner = self.inner.lock();
        Ok(inner
            .boxes
            .get(&account)
            .and_then(|b| b.messages.get(id))
            .and_then(|s| s.body.clone()))
    }

    fn messages_missing_body(&self, key: &ThreadKey) -> Result<Vec<MessageId>> {
        let inner = self.inner.lock();
        Ok(inner
            .boxes
            .get(&key.account_id)
            .map(|mailbox| {
                mailbox
                    .thread_messages(&key.thread_id)
                    .into_iter()
                    .filter(|s| s.body.is_none())
                    .map(|s| s.message.id.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    // ----- threads: writes from sync ----------------------------------------

    fn apply_remote_batch(&self, account: AccountId, batch: &RemoteBatch) -> Result<ChangeSet> {
        let mut inner = self.inner.lock();
        let mailbox = inner.mailbox(account)?;

        // Which threads can this batch touch?
        let mut order: Vec<ThreadId> = Vec::new();
        let touch = |order: &mut Vec<ThreadId>, id: &ThreadId| {
            if !order.contains(id) {
                order.push(id.clone());
            }
        };
        for thread in &batch.threads {
            touch(&mut order, &thread.id);
            for message in &thread.messages {
                touch(&mut order, &message.message.thread_id);
                if let Some(existing) = mailbox.messages.get(&message.message.id) {
                    touch(&mut order, &existing.message.thread_id);
                }
            }
        }
        for message in &batch.messages {
            touch(&mut order, &message.message.thread_id);
            if let Some(existing) = mailbox.messages.get(&message.message.id) {
                touch(&mut order, &existing.message.thread_id);
            }
        }
        for id in batch
            .label_changes
            .iter()
            .map(|(id, _)| id)
            .chain(batch.label_sets.iter().map(|(id, _)| id))
            .chain(&batch.deleted_messages)
        {
            if let Some(existing) = mailbox.messages.get(id) {
                touch(&mut order, &existing.message.thread_id);
            }
        }
        for thread in &batch.deleted_threads {
            touch(&mut order, thread);
        }
        let touched: HashSet<ThreadId> = order.iter().cloned().collect();
        let before = snapshot(mailbox, account, &touched);

        for thread in &batch.threads {
            let keep: HashSet<&MessageId> = thread.messages.iter().map(|m| &m.message.id).collect();
            let stale: Vec<MessageId> = mailbox
                .threads
                .get(&thread.id)
                .into_iter()
                .flatten()
                .filter(|id| !keep.contains(id) && !id.is_local())
                .cloned()
                .collect();
            for id in stale {
                mailbox.remove_message(&id);
            }
            for message in &thread.messages {
                mailbox.upsert(message);
            }
        }
        for message in &batch.messages {
            mailbox.upsert(message);
        }
        for (id, delta) in &batch.label_changes {
            if let Some(stored) = mailbox.messages.get_mut(id) {
                delta.apply_to(&mut stored.message.label_ids);
            }
        }
        for (id, labels) in &batch.label_sets {
            if let Some(stored) = mailbox.messages.get_mut(id) {
                let mut set: Vec<LabelId> = Vec::new();
                for label in labels {
                    if !set.contains(label) {
                        set.push(label.clone());
                    }
                }
                stored.message.label_ids = set;
            }
        }
        for id in &batch.deleted_messages {
            mailbox.remove_message(id);
        }
        for thread in &batch.deleted_threads {
            for id in mailbox.threads.get(thread).cloned().unwrap_or_default() {
                mailbox.remove_message(&id);
            }
        }
        if let Some(history_id) = batch.history_id
            && mailbox
                .sync
                .history_id
                .is_none_or(|current| current < history_id)
        {
            mailbox.sync.history_id = Some(history_id);
        }
        if let Some(cursor) = &batch.cursor {
            mailbox.sync.cursor = Some(cursor.clone());
        }
        if let Some(backfill) = &batch.backfill {
            mailbox.sync.backfill = backfill.clone();
        }

        inner.overlay(account, &touched);
        let mailbox = inner.mailbox(account)?;
        mailbox.drop_ended_snoozes(&touched);
        let after = snapshot(mailbox, account, &touched);
        Ok(diff(account, &before, &after, &order))
    }

    fn put_body(&self, account: AccountId, id: &MessageId, body: &MessageBody) -> Result<()> {
        let mut inner = self.inner.lock();
        if let Some(stored) = inner
            .boxes
            .get_mut(&account)
            .and_then(|b| b.messages.get_mut(id))
        {
            stored.body = Some(body.clone());
        }
        Ok(())
    }

    fn clear_mailbox(&self, account: AccountId) -> Result<()> {
        let mut inner = self.inner.lock();
        let mailbox = inner.mailbox(account)?;
        mailbox.messages.clear();
        mailbox.threads.clear();
        mailbox.sync = SyncState::default();
        Ok(())
    }

    fn prune_mailbox(
        &self,
        account: AccountId,
        policy: BackfillPolicy,
        now: Timestamp,
    ) -> Result<ChangeSet> {
        let mut inner = self.inner.lock();
        let protected: HashSet<ThreadId> = inner
            .outbox
            .iter()
            .filter(|m| m.account_id == account && m.state == MutationState::Pending)
            .flat_map(|m| m.mutation.thread_ids().to_vec())
            .collect();
        let mailbox = inner.mailbox(account)?;
        let mut rows: Vec<ThreadSummary> = mailbox
            .threads
            .keys()
            .filter_map(|thread| mailbox.summary(account, thread))
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(sort_key(row)));
        let cutoff = policy.cutoff(now);
        let cap = policy.max_conversations();
        let doomed: Vec<ThreadId> = rows
            .iter()
            .enumerate()
            .filter(|(index, row)| {
                let outside = cutoff.is_some_and(|c| row.last_date < c)
                    || cap.is_some_and(|n| *index as u64 >= n);
                outside
                    && !row.starred
                    && !row.has_draft
                    && !row.is_snoozed()
                    && !protected.contains(&row.key.thread_id)
            })
            .map(|(_, row)| row.key.thread_id.clone())
            .collect();
        let touched: HashSet<ThreadId> = doomed.iter().cloned().collect();
        let before = snapshot(mailbox, account, &touched);
        for thread in &doomed {
            for id in mailbox.threads.get(thread).cloned().unwrap_or_default() {
                mailbox.remove_message(&id);
            }
        }
        // The walk starts over against what is left; the user's pause stays.
        mailbox.sync.backfill = rumomail_core::syncpolicy::BackfillState {
            paused: mailbox.sync.backfill.paused,
            estimated_total: mailbox.sync.backfill.estimated_total,
            ..Default::default()
        };
        let after = snapshot(mailbox, account, &touched);
        Ok(diff(account, &before, &after, &doomed))
    }

    // ----- snooze ----------------------------------------------------------------

    fn due_snoozes(
        &self,
        account: AccountId,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<SnoozedThread>> {
        let mut due: Vec<SnoozedThread> = self
            .list_snoozes(AccountScope::One(account))?
            .into_iter()
            .filter(|s| s.wake_at <= now)
            .collect();
        due.truncate(limit as usize);
        Ok(due)
    }

    fn list_snoozes(&self, scope: AccountScope) -> Result<Vec<SnoozedThread>> {
        let inner = self.inner.lock();
        let mut out: Vec<SnoozedThread> = inner
            .boxes
            .iter()
            .filter(|(account, _)| scope.includes(**account))
            .flat_map(|(account, mailbox)| {
                mailbox.local.iter().filter_map(|(thread, row)| {
                    row.snoozed_until.map(|wake_at| SnoozedThread {
                        key: ThreadKey::new(*account, thread.clone()),
                        wake_at,
                        snoozed_at: row.snoozed_at,
                    })
                })
            })
            .collect();
        out.sort_by(|a, b| {
            a.wake_at
                .cmp(&b.wake_at)
                .then_with(|| a.key.thread_id.cmp(&b.key.thread_id))
        });
        Ok(out)
    }

    // ----- filters, vacation, blocked senders -----------------------------------

    fn list_filters(&self, account: AccountId) -> Result<Vec<Filter>> {
        Ok(self
            .inner
            .lock()
            .boxes
            .get(&account)
            .map(|b| b.filters.clone())
            .unwrap_or_default())
    }

    fn replace_filters(&self, account: AccountId, filters: &[RemoteFilter]) -> Result<bool> {
        let mut inner = self.inner.lock();
        // Queued edits stay visible on top of the server's list.
        let mut creating: Vec<FilterId> = Vec::new();
        let mut deleting: Vec<FilterId> = Vec::new();
        for entry in inner
            .outbox
            .iter()
            .filter(|m| m.account_id == account && m.state == MutationState::Pending)
        {
            match &entry.mutation {
                Mutation::CreateFilter { filter_id, .. } => creating.push(filter_id.clone()),
                Mutation::DeleteFilter { filter_id } => deleting.push(filter_id.clone()),
                _ => {}
            }
        }
        let mailbox = inner.mailbox(account)?;
        let mut next: Vec<Filter> = filters
            .iter()
            .filter(|f| !deleting.contains(&f.id))
            .map(|f| Filter {
                account_id: account,
                id: f.id.clone(),
                spec: f.spec.clone(),
            })
            .collect();
        for local in mailbox.filters.iter().filter(|f| creating.contains(&f.id)) {
            if !next.iter().any(|f| f.id == local.id) {
                next.push(local.clone());
            }
        }
        let changed = next != mailbox.filters;
        mailbox.filters = next;
        // Keep block rules pointing at the filter that enforces them.
        let filters = mailbox.filters.clone();
        let mut blocked_changed = false;
        for sender in &mut mailbox.blocked {
            let enforced = filters
                .iter()
                .find(|f| {
                    f.spec
                        .blocked_sender()
                        .is_some_and(|email| email.eq_ignore_ascii_case(&sender.email))
                })
                .map(|f| f.id.clone());
            if sender.filter_id != enforced {
                sender.filter_id = enforced;
                blocked_changed = true;
            }
        }
        Ok(changed || blocked_changed)
    }

    fn rebind_filter(
        &self,
        account: AccountId,
        local_id: &FilterId,
        remote_id: &FilterId,
    ) -> Result<()> {
        let mut inner = self.inner.lock();
        let mailbox = inner.mailbox(account)?;
        if mailbox.filters.iter().any(|f| f.id == *remote_id) {
            mailbox.filters.retain(|f| f.id != *local_id);
        } else if let Some(filter) = mailbox.filters.iter_mut().find(|f| f.id == *local_id) {
            filter.id = remote_id.clone();
        }
        for sender in &mut mailbox.blocked {
            if sender.filter_id.as_ref() == Some(local_id) {
                sender.filter_id = Some(remote_id.clone());
            }
        }
        for entry in inner.outbox.iter_mut().filter(|m| m.account_id == account) {
            entry.mutation.rebind_filter(local_id, remote_id);
        }
        Ok(())
    }

    fn vacation(&self, account: AccountId) -> Result<Option<VacationSettings>> {
        Ok(self
            .inner
            .lock()
            .boxes
            .get(&account)
            .and_then(|b| b.vacation.clone()))
    }

    fn put_vacation(&self, account: AccountId, settings: &VacationSettings) -> Result<()> {
        self.inner.lock().mailbox(account)?.vacation = Some(settings.clone());
        Ok(())
    }

    fn list_blocked_senders(&self, scope: AccountScope) -> Result<Vec<BlockedSender>> {
        let inner = self.inner.lock();
        let mut out: Vec<BlockedSender> = inner
            .boxes
            .iter()
            .filter(|(account, _)| scope.includes(**account))
            .flat_map(|(_, mailbox)| mailbox.blocked.clone())
            .collect();
        out.sort_by(|a, b| (a.account_id, &a.email).cmp(&(b.account_id, &b.email)));
        Ok(out)
    }

    fn block_sender(&self, sender: &BlockedSender) -> Result<bool> {
        let mut inner = self.inner.lock();
        let mailbox = inner.mailbox(sender.account_id)?;
        let email = sender.email.trim().to_ascii_lowercase();
        match mailbox.blocked.iter_mut().find(|b| b.email == email) {
            Some(existing) => {
                if sender.filter_id.is_some() {
                    existing.filter_id = sender.filter_id.clone();
                }
                Ok(false)
            }
            None => {
                mailbox.blocked.push(BlockedSender {
                    email,
                    ..sender.clone()
                });
                Ok(true)
            }
        }
    }

    fn unblock_sender(&self, account: AccountId, email: &str) -> Result<Option<BlockedSender>> {
        let mut inner = self.inner.lock();
        let mailbox = inner.mailbox(account)?;
        let email = email.trim().to_ascii_lowercase();
        let found = mailbox.blocked.iter().position(|b| b.email == email);
        Ok(found.map(|index| mailbox.blocked.remove(index)))
    }

    fn is_sender_blocked(&self, account: AccountId, email: &str) -> Result<bool> {
        let email = email.trim().to_ascii_lowercase();
        Ok(self
            .inner
            .lock()
            .boxes
            .get(&account)
            .is_some_and(|b| b.blocked.iter().any(|s| s.email == email)))
    }

    // ----- VIPs -------------------------------------------------------------

    fn list_vips(&self) -> Result<Vec<String>> {
        Ok(self.inner.lock().vips.clone())
    }

    fn set_vip(&self, email: &str, vip: bool) -> Result<bool> {
        let email = rumomail_core::contacts::normalize_email(email);
        if email.is_empty() {
            return Err(Error::Invalid("a VIP needs an address".into()));
        }
        let mut inner = self.inner.lock();
        let found = inner.vips.binary_search(&email);
        Ok(match (found, vip) {
            (Err(at), true) => {
                inner.vips.insert(at, email);
                true
            }
            (Ok(at), false) => {
                inner.vips.remove(at);
                true
            }
            _ => false,
        })
    }

    // ----- optimistic local mutations + outbox ------------------------------

    fn apply_local_mutation(
        &self,
        account: AccountId,
        mutation: &Mutation,
        next_attempt_at: Timestamp,
    ) -> Result<LocalMutationResult> {
        let mut inner = self.inner.lock();
        let mailbox = inner.mailbox(account)?;
        let mut order: Vec<ThreadId> = mutation.thread_ids().to_vec();
        for id in mutation.message_ids() {
            if let Some(stored) = mailbox.messages.get(id)
                && !order.contains(&stored.message.thread_id)
            {
                order.push(stored.message.thread_id.clone());
            }
        }
        if let Mutation::DeleteLabel { label_id } = mutation {
            for stored in mailbox.messages.values() {
                if stored.message.label_ids.contains(label_id)
                    && !order.contains(&stored.message.thread_id)
                {
                    order.push(stored.message.thread_id.clone());
                }
            }
            order.sort();
        }
        let touched: HashSet<ThreadId> = order.iter().cloned().collect();
        let before = snapshot(mailbox, account, &touched);
        if let Some(delta) = mutation.label_delta() {
            for thread in mutation.thread_ids() {
                apply_to_thread(mailbox, thread, &delta);
            }
            for id in mutation.message_ids() {
                if let Some(stored) = mailbox.messages.get_mut(id) {
                    delta.apply_to(&mut stored.message.label_ids);
                }
            }
        }
        apply_label_edit(mailbox, mutation);
        if let Mutation::DeleteLabel { label_id } = mutation {
            strip_label(mailbox, label_id);
        }
        match mutation {
            Mutation::SnoozeThreads {
                thread_ids,
                wake_at,
                ..
            } => {
                let now = Timestamp::now();
                for thread in thread_ids {
                    let row = mailbox.local.entry(thread.clone()).or_default();
                    row.snoozed_until = Some(*wake_at);
                    row.snoozed_at = now;
                    row.resurfaced_at = None;
                }
            }
            Mutation::UnsnoozeThreads {
                thread_ids,
                resurfaced_at,
                ..
            } => {
                for thread in thread_ids {
                    let row = mailbox.local.entry(thread.clone()).or_default();
                    row.snoozed_until = None;
                    row.resurfaced_at = *resurfaced_at;
                }
            }
            Mutation::CreateFilter { filter_id, spec } => {
                mailbox.filters.retain(|f| f.id != *filter_id);
                mailbox.filters.push(Filter {
                    account_id: account,
                    id: filter_id.clone(),
                    spec: spec.clone(),
                });
            }
            Mutation::DeleteFilter { filter_id } => {
                mailbox.filters.retain(|f| f.id != *filter_id);
                for sender in &mut mailbox.blocked {
                    if sender.filter_id.as_ref() == Some(filter_id) {
                        sender.filter_id = None;
                    }
                }
            }
            Mutation::UpdateVacation { settings } => {
                mailbox.vacation = Some(settings.clone());
            }
            _ => {}
        }
        let after = snapshot(mailbox, account, &touched);
        let mut changes = diff(account, &before, &after, &order);
        if let Some(label_id) = mutation.label_id() {
            if !changes.labels_changed.contains(label_id) {
                changes.labels_changed.push(label_id.clone());
            }
            if matches!(mutation, Mutation::DeleteLabel { .. }) {
                inner.drop_links_to(account, label_id);
            }
        }
        inner.next_mutation += 1;
        let id = MutationId(inner.next_mutation);
        inner.outbox.push(PendingMutation {
            id,
            account_id: account,
            mutation: mutation.clone(),
            state: MutationState::Pending,
            created_at: Timestamp::now(),
            attempts: 0,
            next_attempt_at,
            last_error: None,
            failure: None,
        });
        Ok(LocalMutationResult {
            mutation_id: id,
            changes,
        })
    }

    fn due_mutations(
        &self,
        account: AccountId,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<PendingMutation>> {
        Ok(self
            .inner
            .lock()
            .outbox
            .iter()
            .filter(|m| {
                m.account_id == account
                    && m.state == MutationState::Pending
                    && m.next_attempt_at <= now
            })
            .take(limit as usize)
            .cloned()
            .collect())
    }

    fn list_mutations(&self, scope: AccountScope) -> Result<Vec<PendingMutation>> {
        Ok(self
            .inner
            .lock()
            .outbox
            .iter()
            .filter(|m| scope.includes(m.account_id))
            .cloned()
            .collect())
    }

    fn complete_mutation(&self, id: MutationId) -> Result<()> {
        self.inner.lock().outbox.retain(|m| m.id != id);
        Ok(())
    }

    fn retry_mutation(
        &self,
        id: MutationId,
        error: &str,
        next_attempt_at: Timestamp,
    ) -> Result<()> {
        if let Some(entry) = self.inner.lock().outbox.iter_mut().find(|m| m.id == id) {
            entry.attempts += 1;
            entry.last_error = Some(error.to_owned());
            entry.next_attempt_at = next_attempt_at;
        }
        Ok(())
    }

    fn fail_mutation(&self, id: MutationId, error: &str) -> Result<()> {
        if let Some(entry) = self.inner.lock().outbox.iter_mut().find(|m| m.id == id) {
            entry.attempts += 1;
            entry.state = MutationState::Failed;
            entry.last_error = Some(error.to_owned());
        }
        Ok(())
    }

    fn fail_mutation_as(
        &self,
        id: MutationId,
        error: &str,
        kind: rumomail_core::mutation::FailureKind,
    ) -> Result<()> {
        if let Some(entry) = self.inner.lock().outbox.iter_mut().find(|m| m.id == id) {
            entry.attempts += 1;
            entry.state = MutationState::Failed;
            entry.last_error = Some(error.to_owned());
            entry.failure = Some(kind);
        }
        Ok(())
    }

    fn cancel_mutation(&self, id: MutationId) -> Result<bool> {
        let mut inner = self.inner.lock();
        let before = inner.outbox.len();
        inner.outbox.retain(|m| m.id != id);
        Ok(inner.outbox.len() != before)
    }

    // ----- drafts ----------------------------------------------------------

    fn save_draft(&self, draft: &Draft) -> Result<()> {
        let mut inner = self.inner.lock();
        match inner
            .drafts
            .iter_mut()
            .find(|d| d.account_id == draft.account_id && d.id == draft.id)
        {
            Some(existing) => *existing = draft.clone(),
            None => inner.drafts.push(draft.clone()),
        }
        Ok(())
    }

    fn get_draft(&self, account: AccountId, id: &DraftId) -> Result<Option<Draft>> {
        Ok(self
            .inner
            .lock()
            .drafts
            .iter()
            .find(|d| d.account_id == account && d.id == *id)
            .cloned())
    }

    fn list_drafts(&self, scope: AccountScope) -> Result<Vec<Draft>> {
        let mut drafts: Vec<Draft> = self
            .inner
            .lock()
            .drafts
            .iter()
            .filter(|d| scope.includes(d.account_id))
            .cloned()
            .collect();
        drafts.sort_by_key(|draft| std::cmp::Reverse(draft.updated_at));
        Ok(drafts)
    }

    fn delete_draft(&self, account: AccountId, id: &DraftId) -> Result<bool> {
        let mut inner = self.inner.lock();
        let before = inner.drafts.len();
        inner
            .drafts
            .retain(|d| !(d.account_id == account && d.id == *id));
        Ok(inner.drafts.len() != before)
    }

    fn rebind_draft(
        &self,
        account: AccountId,
        local_id: &DraftId,
        remote_id: &DraftId,
    ) -> Result<()> {
        let mut inner = self.inner.lock();
        inner
            .drafts
            .retain(|d| !(d.account_id == account && d.id == *remote_id));
        for draft in inner.drafts.iter_mut() {
            if draft.account_id == account && draft.id == *local_id {
                draft.id = remote_id.clone();
            }
        }
        for entry in inner.outbox.iter_mut().filter(|m| m.account_id == account) {
            match &mut entry.mutation {
                Mutation::SaveDraft { draft_id }
                | Mutation::DeleteDraft { draft_id }
                | Mutation::SendDraft { draft_id, .. }
                    if draft_id == local_id =>
                {
                    *draft_id = remote_id.clone();
                }
                _ => {}
            }
        }
        Ok(())
    }

    // ----- contacts --------------------------------------------------------

    fn suggest_contacts(
        &self,
        scope: AccountScope,
        prefix: &str,
        limit: u32,
    ) -> Result<Vec<Address>> {
        let inner = self.inner.lock();
        let prefix = prefix.trim().to_lowercase();
        // address -> (best name, times written to, times seen, last seen)
        let mut seen: HashMap<String, ContactStats> = HashMap::new();
        let own: HashSet<String> = inner.accounts.iter().map(|a| a.email.clone()).collect();
        for (account, mailbox) in &inner.boxes {
            if !scope.includes(*account) {
                continue;
            }
            for stored in mailbox.messages.values() {
                let message = &stored.message;
                let mut note = |address: &Address, written_to: bool| {
                    let email = address.email.trim().to_lowercase();
                    if email.is_empty() || own.contains(&email) {
                        return;
                    }
                    let entry = seen.entry(email).or_insert((None, 0, 0, Timestamp::ZERO));
                    if entry.0.is_none() {
                        entry.0 = address.name.clone();
                    }
                    entry.1 += u32::from(written_to);
                    entry.2 += 1;
                    entry.3 = entry.3.max(message.date);
                };
                if message.is_sent() {
                    for address in message.to.iter().chain(&message.cc).chain(&message.bcc) {
                        note(address, true);
                    }
                } else {
                    note(&message.from, false);
                }
            }
        }
        let mut matches: Vec<(String, ContactStats)> = seen
            .into_iter()
            .filter(|(email, (name, ..))| {
                if prefix.is_empty() {
                    return true;
                }
                let haystack =
                    format!("{} {}", name.as_deref().unwrap_or(""), email).to_lowercase();
                haystack
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|word| word.starts_with(&prefix))
                    || email.starts_with(&prefix)
            })
            .collect();
        matches.sort_by(|a, b| {
            (b.1.1 > 0)
                .cmp(&(a.1.1 > 0))
                .then_with(|| (b.1.1 + b.1.2).cmp(&(a.1.1 + a.1.2)))
                .then_with(|| b.1.3.cmp(&a.1.3))
                .then_with(|| a.0.cmp(&b.0))
        });
        Ok(matches
            .into_iter()
            .take(limit as usize)
            .map(|(email, (name, ..))| Address { name, email })
            .collect())
    }

    // ----- settings --------------------------------------------------------

    fn get_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self.inner.lock().settings.get(key).cloned())
    }

    // ----- sender identities ------------------------------------------------

    fn list_identities(&self, scope: AccountScope) -> Result<Vec<Identity>> {
        let inner = self.inner.lock();
        let mut accounts = inner.accounts.clone();
        accounts.sort_by_key(|a| a.position);
        Ok(accounts
            .iter()
            .filter(|a| scope.includes(a.id))
            .flat_map(|a| {
                let local = inner.settings.get(&default_identity_key(a.id)).cloned();
                resolve_identities(a, &inner.identities, local.as_deref())
            })
            .collect())
    }

    fn save_identity(&self, identity: &Identity) -> Result<()> {
        let mut inner = self.inner.lock();
        if !inner.accounts.iter().any(|a| a.id == identity.account_id) {
            return Err(Error::not_found(format!("account {}", identity.account_id)));
        }
        identity_memory::save(&mut inner.identities, identity)
    }

    fn delete_identity(&self, account: AccountId, email: &str) -> Result<bool> {
        let mut inner = self.inner.lock();
        let removed = identity_memory::delete(&mut inner.identities, account, email);
        let key = default_identity_key(account);
        if removed
            && inner.settings.get(&key).map(String::as_str)
                == Some(rumomail_core::contacts::normalize_email(email).as_str())
        {
            inner.settings.remove(&key);
        }
        Ok(removed)
    }

    fn replace_remote_identities(
        &self,
        account: AccountId,
        remote: &[RemoteIdentity],
    ) -> Result<bool> {
        Ok(identity_memory::replace_remote(
            &mut self.inner.lock().identities,
            account,
            remote,
        ))
    }

    fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.inner
            .lock()
            .settings
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn delete_setting(&self, key: &str) -> Result<()> {
        self.inner.lock().settings.remove(key);
        Ok(())
    }

    // ----- maintenance -----------------------------------------------------

    fn stats(&self) -> Result<StoreStats> {
        let inner = self.inner.lock();
        Ok(StoreStats {
            accounts: inner.accounts.len() as u64,
            threads: inner.boxes.values().map(|b| b.threads.len() as u64).sum(),
            messages: inner.boxes.values().map(|b| b.messages.len() as u64).sum(),
            bodies: inner
                .boxes
                .values()
                .map(|b| b.messages.values().filter(|s| s.body.is_some()).count() as u64)
                .sum(),
            pending_mutations: inner
                .outbox
                .iter()
                .filter(|m| m.state == MutationState::Pending)
                .count() as u64,
            db_bytes: 0,
            schema_version: 0,
        })
    }

    fn optimize(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::backend::RemoteThread;
    use rumomail_core::query::MailboxView;

    fn message(id: &str, thread: &str, labels: &[&str], secs: i64) -> RemoteMessage {
        RemoteMessage {
            message: Message {
                unsubscribe: None,
                delivered_to: Vec::new(),
                account_id: AccountId(1),
                id: MessageId::new(id),
                thread_id: ThreadId::new(thread),
                from: Address::new("Ada", "ada@example.org"),
                to: vec![Address::bare("me@example.org")],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                subject: format!("Subject {thread}"),
                snippet: format!("snippet {id}"),
                date: Timestamp::from_secs(secs),
                label_ids: labels.iter().map(|l| LabelId::new(*l)).collect(),
                size_estimate: 10,
                rfc822_message_id: None,
                in_reply_to: None,
                references: vec![],
                attachments: vec![],
                history_id: None,
            },
            body: None,
            attachments_known: false,
        }
    }

    fn store() -> (MemoryStore, AccountId) {
        let store = MemoryStore::new();
        let account = store
            .insert_account(&NewAccount {
                connection: Default::default(),
                email: "Me@Example.org".into(),
                display_name: "Me".into(),
            })
            .unwrap();
        assert_eq!(account.email, "me@example.org");
        (store, account.id)
    }

    fn ids(page: &ThreadPage) -> Vec<&str> {
        page.threads
            .iter()
            .map(|t| t.key.thread_id.as_str())
            .collect()
    }

    #[test]
    fn membership_and_ordering_follow_the_contract() {
        let (store, account) = store();
        let batch = RemoteBatch {
            threads: vec![
                RemoteThread {
                    id: ThreadId::new("t1"),
                    history_id: None,
                    messages: vec![
                        message("m1", "t1", &["INBOX", "UNREAD"], 100),
                        message("m2", "t1", &["TRASH"], 200),
                    ],
                },
                RemoteThread {
                    id: ThreadId::new("t2"),
                    history_id: None,
                    messages: vec![message("m3", "t2", &["TRASH", "INBOX"], 300)],
                },
                RemoteThread {
                    id: ThreadId::new("t3"),
                    history_id: None,
                    messages: vec![message("m4", "t3", &["INBOX"], 50)],
                },
            ],
            ..Default::default()
        };
        let changes = store.apply_remote_batch(account, &batch).unwrap();
        assert_eq!(changes.threads_changed.len(), 3);
        assert_eq!(changes.messages_added.len(), 4);

        let scope = AccountScope::One(account);
        let list = |label: &str| {
            store
                .list_threads(
                    &ThreadQuery::new(scope, MailboxView::label(label)),
                    &PageRequest::top(10),
                )
                .unwrap()
        };
        assert_eq!(ids(&list("INBOX")), vec!["t1", "t3"]);
        assert_eq!(ids(&list("TRASH")), vec!["t2", "t1"]);
        assert_eq!(ids(&list(ALL_MAIL)), vec!["t1", "t3"]);
        // t1's summary ignores the trashed message.
        let t1 = &list("INBOX").threads[0];
        assert_eq!(t1.message_count, 1);
        assert_eq!(t1.last_date, Timestamp::from_secs(100));
        assert!(t1.unread && !t1.has_label("TRASH"));
        // t2 only exists in Trash; its summary covers all messages.
        assert!(list("TRASH").threads[0].has_label("TRASH"));

        // Paging: cursor and offset agree.
        let query = ThreadQuery::new(scope, MailboxView::label(ALL_MAIL));
        let first = store.list_threads(&query, &PageRequest::top(1)).unwrap();
        assert_eq!(ids(&first), vec!["t1"]);
        let second = store
            .list_threads(&query, &PageRequest::after(first.next.clone().unwrap(), 1))
            .unwrap();
        assert_eq!(ids(&second), vec!["t3"]);
        assert!(second.next.is_none());
        assert_eq!(
            ids(&store
                .list_threads(&query, &PageRequest::offset(1, 5))
                .unwrap()),
            vec!["t3"]
        );
        assert_eq!(store.count_threads(&query).unwrap(), 2);
    }

    #[test]
    fn pending_mutations_survive_stale_server_data() {
        let (store, account) = store();
        let thread = |labels: &[&str]| RemoteBatch {
            threads: vec![RemoteThread {
                id: ThreadId::new("t1"),
                history_id: None,
                messages: vec![message("m1", "t1", labels, 100)],
            }],
            ..Default::default()
        };
        store
            .apply_remote_batch(account, &thread(&["INBOX", "UNREAD"]))
            .unwrap();
        let archive = Mutation::ModifyThreads {
            thread_ids: vec![ThreadId::new("t1")],
            delta: LabelDelta::new(&[], &["INBOX"]),
        };
        let result = store
            .apply_local_mutation(account, &archive, Timestamp::now())
            .unwrap();
        assert_eq!(result.changes.threads_changed, vec![ThreadId::new("t1")]);
        assert!(
            result
                .changes
                .labels_changed
                .contains(&LabelId::new("INBOX"))
        );
        let labels = |store: &MemoryStore| {
            store
                .get_message(account, &MessageId::new("m1"))
                .unwrap()
                .unwrap()
                .label_ids
        };
        assert_eq!(labels(&store), vec![LabelId::new("UNREAD")]);

        // The server still says INBOX: the overlay keeps it archived and
        // reports no change.
        let changes = store
            .apply_remote_batch(account, &thread(&["INBOX", "UNREAD"]))
            .unwrap();
        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(labels(&store), vec![LabelId::new("UNREAD")]);

        // Failed entries stop being overlaid.
        store.fail_mutation(result.mutation_id, "nope").unwrap();
        store
            .apply_remote_batch(account, &thread(&["INBOX", "UNREAD"]))
            .unwrap();
        assert_eq!(
            labels(&store),
            vec![LabelId::new("INBOX"), LabelId::new("UNREAD")]
        );
        assert!(
            store
                .due_mutations(account, Timestamp::now(), 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.list_mutations(AccountScope::All).unwrap().len(), 1);
        assert!(store.cancel_mutation(result.mutation_id).unwrap());
        assert!(!store.cancel_mutation(result.mutation_id).unwrap());
    }

    #[test]
    fn bodies_and_attachments_are_kept_by_metadata_updates() {
        let (store, account) = store();
        let mut full = message("m1", "t1", &["INBOX"], 100);
        full.body = Some(MessageBody {
            plain: Some("the quarterly forecast".into()),
            html: None,
        });
        full.attachments_known = true;
        full.message.attachments = vec![rumomail_core::Attachment {
            id: rumomail_core::AttachmentId::new("a"),
            part_id: "1".into(),
            filename: "f.pdf".into(),
            mime_type: "application/pdf".into(),
            size: 3,
            content_id: None,
            inline: false,
        }];
        store
            .apply_remote_batch(
                account,
                &RemoteBatch {
                    messages: vec![full],
                    ..Default::default()
                },
            )
            .unwrap();
        let key = ThreadKey::new(account, "t1");
        assert!(store.messages_missing_body(&key).unwrap().is_empty());
        store
            .apply_remote_batch(
                account,
                &RemoteBatch {
                    messages: vec![message("m1", "t1", &["INBOX", "STARRED"], 100)],
                    history_id: Some(rumomail_core::HistoryId(9)),
                    ..Default::default()
                },
            )
            .unwrap();
        let detail = store.get_thread(&key).unwrap().unwrap();
        assert!(detail.summary.starred && detail.summary.has_attachments);
        assert!(detail.messages[0].body.is_some());
        assert_eq!(
            store.sync_state(account).unwrap().history_id,
            Some(rumomail_core::HistoryId(9))
        );
        // Search sees body text.
        let found = store
            .list_threads(
                &ThreadQuery::new(
                    AccountScope::All,
                    MailboxView::Search("forecast has:attachment".into()),
                ),
                &PageRequest::default(),
            )
            .unwrap();
        assert_eq!(ids(&found), vec!["t1"]);
        // Deleting the message removes the thread.
        let changes = store
            .apply_remote_batch(
                account,
                &RemoteBatch {
                    deleted_messages: vec![MessageId::new("m1")],
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(changes.threads_removed, vec![ThreadId::new("t1")]);
        assert!(store.get_thread(&key).unwrap().is_none());
    }

    #[test]
    fn drafts_rebind_inside_the_outbox() {
        let (store, account) = store();
        let draft = Draft::new(DraftId::new("local:1"), account);
        store.save_draft(&draft).unwrap();
        let queued = store
            .apply_local_mutation(
                account,
                &Mutation::SaveDraft {
                    draft_id: draft.id.clone(),
                },
                Timestamp::now(),
            )
            .unwrap();
        assert!(queued.changes.is_empty());
        store
            .rebind_draft(account, &draft.id, &DraftId::new("r77"))
            .unwrap();
        assert!(store.get_draft(account, &draft.id).unwrap().is_none());
        assert!(
            store
                .get_draft(account, &DraftId::new("r77"))
                .unwrap()
                .is_some()
        );
        let outbox = store.list_mutations(AccountScope::One(account)).unwrap();
        assert_eq!(
            outbox[0].mutation,
            Mutation::SaveDraft {
                draft_id: DraftId::new("r77")
            }
        );
        assert!(store.delete_draft(account, &DraftId::new("r77")).unwrap());
        store.delete_account(account).unwrap();
        assert!(store.list_mutations(AccountScope::All).unwrap().is_empty());
        assert!(store.list_accounts().unwrap().is_empty());
    }
    #[test]
    fn label_edits_rebind_and_survive_label_sync() {
        use rumomail_core::backend::LabelSpec;
        let (store, account) = store();
        store
            .apply_remote_batch(
                account,
                &RemoteBatch {
                    messages: vec![message("m1", "t1", &["INBOX"], 10)],
                    ..Default::default()
                },
            )
            .unwrap();
        let local = LabelId::new("local:1");
        let spec = LabelSpec {
            name: "Clients".into(),
            color: None,
            show_in_sidebar: true,
        };
        let created = store
            .apply_local_mutation(
                account,
                &Mutation::CreateLabel {
                    label_id: local.clone(),
                    spec: spec.clone(),
                },
                Timestamp::now(),
            )
            .unwrap();
        assert_eq!(created.changes.labels_changed, vec![local.clone()]);
        store
            .apply_local_mutation(
                account,
                &Mutation::ModifyThreads {
                    thread_ids: vec![ThreadId::new("t1")],
                    delta: LabelDelta::new(&["local:1"], &[]),
                },
                Timestamp::now(),
            )
            .unwrap();
        let prefs = LabelPrefs {
            color_override: LabelColor::from_background("#123456"),
            notify: None,
        };
        store.set_label_prefs(account, &local, &prefs).unwrap();
        assert!(matches!(
            store.set_label_prefs(account, &LabelId::new("nope"), &prefs),
            Err(Error::NotFound(_))
        ));

        // The server's list does not know the label yet: it stays.
        store.replace_labels(account, &[]).unwrap();
        let label = store.get_label(account, &local).unwrap().unwrap();
        assert_eq!((label.threads_total, &label.local), (1, &prefs));

        // Gmail assigns an id: row, messages, prefs and the outbox follow.
        let remote = LabelId::new("Label_9");
        let changes = store.rebind_label(account, &local, &remote).unwrap();
        assert_eq!(changes.threads_changed, vec![ThreadId::new("t1")]);
        assert!(store.get_label(account, &local).unwrap().is_none());
        let label = store.get_label(account, &remote).unwrap().unwrap();
        assert_eq!((label.threads_total, &label.local), (1, &prefs));
        let outbox = store.list_mutations(AccountScope::One(account)).unwrap();
        assert_eq!(
            outbox[0].mutation.label_id(),
            Some(&remote),
            "the create entry names the new id"
        );
        assert_eq!(
            outbox[1].mutation.label_delta().unwrap().add,
            vec![remote.clone()]
        );
        // Rebinding again is a no-op.
        assert!(
            store
                .rebind_label(account, &local, &remote)
                .unwrap()
                .is_empty()
        );

        // A pending rename wins over the server's stale name; a pending
        // delete keeps the label away.
        store
            .apply_local_mutation(
                account,
                &Mutation::UpdateLabel {
                    label_id: remote.clone(),
                    spec: LabelSpec {
                        name: "Customers".into(),
                        ..spec.clone()
                    },
                },
                Timestamp::now(),
            )
            .unwrap();
        let server = RemoteLabel {
            id: remote.clone(),
            name: "Clients".into(),
            kind: LabelKind::User,
            color: None,
            show_in_sidebar: true,
        };
        store
            .replace_labels(account, std::slice::from_ref(&server))
            .unwrap();
        let label = store.get_label(account, &remote).unwrap().unwrap();
        assert_eq!((label.name.as_str(), &label.local), ("Customers", &prefs));
        let deleted = store
            .apply_local_mutation(
                account,
                &Mutation::DeleteLabel {
                    label_id: remote.clone(),
                },
                Timestamp::now(),
            )
            .unwrap();
        assert_eq!(deleted.changes.threads_changed, vec![ThreadId::new("t1")]);
        store.replace_labels(account, &[server]).unwrap();
        assert!(store.get_label(account, &remote).unwrap().is_none());
    }

    #[test]
    fn audit_trail_pages_newest_first_and_prunes() {
        use rumomail_core::mcp::AuditOutcome;
        let (store, _) = store();
        let ids: Vec<i64> = (0..5)
            .map(|i| {
                store
                    .append_mcp_audit(&McpAuditEntry::new(
                        "list_threads",
                        AuditOutcome::Ok,
                        &format!("call {i}"),
                    ))
                    .unwrap()
            })
            .collect();
        let first = store.list_mcp_audit(None, 2).unwrap();
        assert_eq!(
            first.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![ids[4], ids[3]]
        );
        let next = store.list_mcp_audit(Some(ids[3]), 10).unwrap();
        assert_eq!(next.len(), 3);
        assert_eq!(next[0].id, ids[2]);
        assert_eq!(store.prune_mcp_audit(2).unwrap(), 3);
        assert_eq!(store.list_mcp_audit(None, 0).unwrap().len(), 1);
        assert_eq!(store.prune_mcp_audit(0).unwrap(), 2);
    }

    #[test]
    fn the_waiting_view_matches_the_sqlite_rule() {
        let (store, account) = store();
        let now = Timestamp::now().as_secs();
        let day = 86_400;
        let mine = |id: &str, thread: &str, secs: i64| {
            let mut m = message(id, thread, &["SENT"], secs);
            m.message.from = Address::bare("me@example.org");
            m
        };
        let batch = RemoteBatch {
            messages: vec![
                message("q1", "t-wait", &["INBOX"], now - 6 * day),
                mine("a1", "t-wait", now - 5 * day),
                mine("a2", "t-answered", now - 9 * day),
                message("r2", "t-answered", &["INBOX"], now - 8 * day),
                mine("a3", "t-fresh", now - day),
                message("q4", "t-draft", &["INBOX"], now - 7 * day),
                {
                    let mut d = mine("d4", "t-draft", now - 6 * day);
                    d.message.label_ids = vec![LabelId::new("DRAFT")];
                    d
                },
                {
                    let mut t = mine("a5", "t-trash", now - 9 * day);
                    t.message.label_ids.push(LabelId::new("TRASH"));
                    t
                },
            ],
            ..Default::default()
        };
        store.apply_remote_batch(account, &batch).unwrap();
        let list = |days: u32| {
            let page = store
                .list_threads(
                    &ThreadQuery::new(
                        AccountScope::All,
                        MailboxView::Waiting {
                            older_than_days: days,
                        },
                    ),
                    &PageRequest::top(50),
                )
                .unwrap();
            ids(&page)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(list(3), ["t-wait"]);
        assert_eq!(list(0), ["t-fresh", "t-wait"]);
    }

    #[test]
    fn failures_keep_their_class() {
        use rumomail_core::mutation::FailureKind;
        let (store, account) = store();
        let id = store
            .apply_local_mutation(
                account,
                &Mutation::SaveDraft {
                    draft_id: DraftId::new("local:d"),
                },
                Timestamp::now(),
            )
            .unwrap()
            .mutation_id;
        store
            .fail_mutation_as(id, "lost", FailureKind::MaybeSent)
            .unwrap();
        let entry = store.get_mutation(id).unwrap().unwrap();
        assert_eq!(entry.failure_kind(), Some(FailureKind::MaybeSent));
    }
}
