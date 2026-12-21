//! What the list pane shows besides conversations, and what the outbox
//! says about each conversation.
//!
//! [`MailViews`] is one shared model (a global entity, [`MailViews::global`]):
//!
//! * **The auxiliary views** of the list pane ([`AuxKind`]): the Outbox
//!   (failed changes, changes waiting for a retry, sends in their undo
//!   window), Scheduled (messages held for a later time) and Contacts
//!   (the people list, `MailStore::list_crm`: correspondents by how often
//!   you write to them, merged addresses folded in, with the company and
//!   tags you noted; right-click or `cmd-shift-i` opens a person's sheet). The sidebar switches
//!   to one with [`MailViews::show`] (the entry point for anything else that
//!   wants to, such as a key or a palette command); any other navigation
//!   leaves it ([`MailViews::leave`]). The thread list draws the
//!   rows ([`render_rows`]) and routes its cursor keys here.
//! * **Per-conversation outbox state**: [`MailViews::failure`] and
//!   [`MailViews::is_waiting`] are what the thread rows and the reader mark
//!   (O1), with [`MailViews::retry`] behind the inline retry button.
//!
//! * **The person on screen (A18)**: while the list shows one person's
//!   mail (`MailboxView::Contact`), [`MailViews::person`] is what their
//!   card shows (counts, accounts, whether they are blocked), and
//!   [`MailViews::block_person`] / [`MailViews::unblock_person`] act on
//!   it. **VIPs** ([`MailViews::is_vip`], [`MailViews::set_vip`]) are kept
//!   here for every pane that marks them (the card, the reader header).
//!   The person also carries what the user noted about them and the
//!   statistics of the correspondence (`ContactMeta`, `ContactStats`),
//!   read off the UI thread.
//!
//! `ServiceEvent::ContactsChanged` (a CRM edit, a merge, VIP, block or
//! hidden suggestion) reloads the VIPs, the Contacts list and the person.
//!
//! Everything is read from the store on the background executor and
//! refreshed when the service reports an outbox change, a failed mutation
//! or changed counts in an account's sync status.

use super::snooze::format_when;
use crate::format;
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, space, text};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Avatar, Icon, IconName};
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FontWeight, Global,
    InteractiveElement, SharedString, Subscription, Window, div, prelude::*, px,
};
use rumomail_core::contacts::{
    Contact, ContactFilter, ContactMeta, ContactQuery, ContactStats, CrmEntry,
};
use rumomail_core::mutation::{Mutation, PendingMutation};
use rumomail_core::query::{AccountScope, MailboxView, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{AccountId, DraftId, MutationId, ServiceEvent, ThreadKey, Timestamp};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// Contacts listed at most (ranked; the filter of the search field narrows
/// further).
pub const CONTACT_LIMIT: u32 = 300;

/// A view of the list pane that is not a list of conversations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuxKind {
    Outbox,
    Scheduled,
    Contacts,
}

impl AuxKind {
    pub fn title(self) -> &'static str {
        match self {
            AuxKind::Outbox => "Outbox",
            AuxKind::Scheduled => "Scheduled",
            AuxKind::Contacts => "Contacts",
        }
    }
}

/// One outbox entry, ready to draw.
#[derive(Clone, Debug, PartialEq)]
pub struct OutboxRow {
    pub entry: PendingMutation,
    /// What the entry does (`Mutation::title`).
    pub title: SharedString,
    /// Subject of the conversation or draft it concerns, when known.
    pub subject: SharedString,
    /// The second line: for a message (scheduled or being sent), who it
    /// goes to and how it starts; otherwise what the entry does.
    pub detail: SharedString,
    /// "Failed", "Sends at 14:05", "Next try at 14:07".
    pub state: SharedString,
    /// The account's tag, when there is more than one account.
    pub account: SharedString,
}

impl OutboxRow {
    pub fn is_failed(&self) -> bool {
        self.entry.is_failed()
    }
    pub fn is_scheduled(&self) -> bool {
        matches!(self.entry.mutation, Mutation::SendScheduled { .. })
    }
    /// `enter` (and the primary button) opens the message for editing
    /// instead of trying again: a send that failed for a reason trying
    /// again will not fix (the server refused it) or that may already have
    /// gone (the answer was lost), with a draft to edit. "Try again" / "Send
    /// again" stays a button of its own.
    pub fn enter_edits(&self) -> bool {
        self.entry
            .failure_kind()
            .is_some_and(|kind| !kind.retry_is_default())
            && self.entry.mutation.draft_id().is_some()
    }
}

/// A18: the person whose mail the list shows, as their card needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    /// Normalised address (the `MailboxView::Contact` value).
    pub email: String,
    /// Counts, name and accounts across every account; `None` when the
    /// address is not in the cache.
    pub contact: Option<Contact>,
    /// Accounts in which the address is blocked.
    pub blocked_in: Vec<AccountId>,
    /// What the user noted about them (`None`: nothing).
    pub meta: Option<ContactMeta>,
    /// The correspondence, folded over merged addresses.
    pub stats: Option<ContactStats>,
}

impl Person {
    pub fn is_blocked(&self) -> bool {
        !self.blocked_in.is_empty()
    }

    /// The user's name for them, else the name seen in mail, else the
    /// address.
    pub fn display(&self) -> &str {
        if let Some(name) = self
            .meta
            .as_ref()
            .and_then(|m| m.display_name.as_deref())
            .filter(|n| !n.trim().is_empty())
        {
            return name;
        }
        self.contact
            .as_ref()
            .map_or(self.email.as_str(), Contact::display)
    }

    /// Every address of the person: the primary first, then the merged
    /// ones (just the listed address until the statistics have loaded).
    pub fn addresses(&self) -> Vec<String> {
        match &self.stats {
            Some(stats) if !stats.emails.is_empty() => stats.emails.clone(),
            _ => vec![self.email.clone()],
        }
    }
}

/// Emitted for what the list pane cannot do itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewsEvent {
    /// `enter` on a scheduled message, or on a send that failed for good
    /// ([`OutboxRow::enter_edits`]): open its draft in the composer (which
    /// cancels the schedule first).
    EditScheduled { account: AccountId, draft: DraftId },
}

struct Loaded {
    rows: Vec<OutboxRow>,
    failed: HashMap<ThreadKey, (MutationId, SharedString)>,
    waiting: HashSet<ThreadKey>,
}

pub struct MailViews {
    mailbox: Entity<Mailbox>,
    store: Arc<dyn MailStore>,
    service: Arc<dyn MailService>,
    kind: Option<AuxKind>,
    /// Every entry the Outbox lists, scheduled sends included, oldest first.
    rows: Vec<OutboxRow>,
    failed: HashMap<ThreadKey, (MutationId, SharedString)>,
    waiting: HashSet<ThreadKey>,
    contacts: Vec<CrmEntry>,
    contacts_scope: Option<AccountScope>,
    cursor: usize,
    generation: u64,
    contacts_generation: u64,
    loaded_once: bool,
    /// `(failed, pending)` per account as last seen in the sync status.
    counts: HashMap<AccountId, (u32, u32)>,
    /// The scope the mailbox last showed (a scope change keeps the view).
    scope: AccountScope,
    /// A18: VIP addresses (normalised).
    vips: HashSet<String>,
    /// A18: the person whose mail is listed (`MailboxView::Contact`).
    person: Option<Person>,
    person_generation: u64,
    /// A block or unblock of the person is in flight.
    person_busy: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ViewsEvent> for MailViews {}

struct GlobalViews(Entity<MailViews>);
impl Global for GlobalViews {}

impl MailViews {
    /// The app's instance, created on first use.
    pub fn global(cx: &mut App) -> Entity<MailViews> {
        if let Some(global) = cx.try_global::<GlobalViews>() {
            return global.0.clone();
        }
        let entity = cx.new(MailViews::new);
        cx.set_global(GlobalViews(entity.clone()));
        entity
    }

    /// The instance if one exists (for `render`, which has no `&mut App`).
    pub fn try_global(cx: &App) -> Option<Entity<MailViews>> {
        cx.try_global::<GlobalViews>()
            .map(|global| global.0.clone())
    }

    /// Show an auxiliary view in the list pane. This is the entry point for
    /// app-level commands (a key, the palette).
    pub fn show(kind: AuxKind, cx: &mut App) {
        Self::global(cx).update(cx, |views, cx| views.set_kind(Some(kind), cx));
    }

    /// Back to conversations (any other navigation calls this).
    pub fn leave(cx: &mut App) {
        if let Some(views) = Self::try_global(cx) {
            views.update(cx, |views, cx| views.set_kind(None, cx));
        }
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let mailbox = AppState::mailbox(cx);
        let subscription = cx.subscribe(&mailbox, Self::on_mailbox_event);
        let scope = mailbox.read(cx).scope();
        let mut this = Self {
            store: AppState::store(cx),
            service: AppState::service(cx),
            mailbox,
            kind: None,
            rows: Vec::new(),
            failed: HashMap::new(),
            waiting: HashSet::new(),
            contacts: Vec::new(),
            contacts_scope: None,
            cursor: 0,
            generation: 0,
            contacts_generation: 0,
            loaded_once: false,
            counts: HashMap::new(),
            scope,
            vips: HashSet::new(),
            person: None,
            person_generation: 0,
            person_busy: false,
            _subscriptions: vec![subscription],
        };
        this.reload_outbox(cx);
        this.reload_vips(cx);
        this.reload_person(cx);
        this
    }

    // ---- model ----

    /// The auxiliary view on screen, if any.
    pub fn kind(&self) -> Option<AuxKind> {
        self.kind
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// The rows of the Outbox view: everything except scheduled sends that
    /// are simply waiting for their time.
    pub fn outbox(&self) -> Vec<&OutboxRow> {
        self.rows
            .iter()
            .filter(|row| !row.is_scheduled() || row.is_failed())
            .collect()
    }

    /// Messages held for a later time, soonest first.
    pub fn scheduled(&self) -> Vec<&OutboxRow> {
        let mut rows: Vec<&OutboxRow> = self
            .rows
            .iter()
            .filter(|row| row.is_scheduled() && !row.is_failed())
            .collect();
        rows.sort_by_key(|row| (row.entry.mutation.sends_at(), row.entry.id));
        rows
    }

    /// The people the Contacts view lists.
    pub fn contacts(&self) -> &[CrmEntry] {
        &self.contacts
    }

    /// The person under the cursor in the Contacts view.
    pub fn selected_contact(&self) -> Option<&CrmEntry> {
        if self.kind != Some(AuxKind::Contacts) {
            return None;
        }
        self.contacts.get(self.cursor)
    }

    /// Failed entries in the mailbox's scope (the sidebar's badge).
    pub fn failed_count(&self) -> usize {
        self.rows.iter().filter(|row| row.is_failed()).count()
    }

    /// Rows of the view on screen.
    pub fn len(&self) -> usize {
        match self.kind {
            Some(AuxKind::Outbox) => self.outbox().len(),
            Some(AuxKind::Scheduled) => self.scheduled().len(),
            Some(AuxKind::Contacts) => self.contacts.len(),
            None => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The failed change of a conversation: the entry and why it failed.
    pub fn failure(&self, key: &ThreadKey) -> Option<(MutationId, &SharedString)> {
        self.failed.get(key).map(|(id, error)| (*id, error))
    }

    /// A change to the conversation was tried and is waiting for its retry.
    pub fn is_waiting(&self, key: &ThreadKey) -> bool {
        self.waiting.contains(key)
    }

    pub fn has_failures(&self) -> bool {
        !self.failed.is_empty()
    }

    // ---- switching ----

    pub fn set_kind(&mut self, kind: Option<AuxKind>, cx: &mut Context<Self>) {
        if self.kind == kind {
            return;
        }
        self.kind = kind;
        self.cursor = 0;
        match kind {
            Some(AuxKind::Contacts) => self.reload_contacts(cx),
            Some(_) => self.reload_outbox(cx),
            None => {}
        }
        if kind.is_some() {
            // Thread actions must not reach a conversation that is no
            // longer on screen.
            self.mailbox.update(cx, |mailbox, cx| {
                mailbox.set_selection(Vec::new(), cx);
                mailbox.set_cursor(None, cx);
                mailbox.set_open_thread(None, cx);
            });
        }
        cx.notify();
    }

    fn on_mailbox_event(
        &mut self,
        mailbox: Entity<Mailbox>,
        event: &MailboxEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            MailboxEvent::QueryChanged => {
                self.reload_person(cx);
                let scope = mailbox.read(cx).scope();
                if scope != self.scope {
                    // Another account: the same view, for that account.
                    self.scope = scope;
                    self.reload_outbox(cx);
                    if self.kind == Some(AuxKind::Contacts) {
                        self.reload_contacts(cx);
                    }
                    if self.kind.is_some() {
                        self.set_kind_quietly(cx);
                    }
                } else {
                    self.set_kind(None, cx);
                }
            }
            MailboxEvent::Service(
                ServiceEvent::OutboxChanged { .. }
                | ServiceEvent::MutationFailed { .. }
                | ServiceEvent::DraftsChanged { .. },
            ) => self.reload_outbox(cx),
            MailboxEvent::SyncChanged(account) => {
                let counts = mailbox
                    .read(cx)
                    .sync_status(*account)
                    .map(|status| (status.failed_mutations, status.pending_mutations))
                    .unwrap_or_default();
                if self.counts.insert(*account, counts) != Some(counts) {
                    self.reload_outbox(cx);
                }
            }
            MailboxEvent::AccountsChanged => self.reload_outbox(cx),
            MailboxEvent::Service(ServiceEvent::MailSettingsChanged { .. }) => {
                self.reload_person(cx);
            }
            MailboxEvent::Service(ServiceEvent::ContactsChanged { .. }) => {
                self.reload_vips(cx);
                if self.kind == Some(AuxKind::Contacts) {
                    self.reload_contacts(cx);
                }
                if self.person.is_some() {
                    self.reload_person(cx);
                }
            }
            MailboxEvent::ThreadsChanged(_) => {
                if self.kind == Some(AuxKind::Contacts) {
                    self.reload_contacts(cx);
                }
                if self.person.is_some() {
                    self.reload_person(cx);
                }
            }
            _ => {}
        }
    }

    /// A scope change cleared the mailbox's cursor; keep it cleared while
    /// an auxiliary view is up.
    fn set_kind_quietly(&mut self, cx: &mut Context<Self>) {
        self.cursor = 0;
        cx.notify();
    }

    // ---- loading ----

    fn reload_outbox(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let store = self.store.clone();
        let mailbox = self.mailbox.read(cx);
        let scope = mailbox.scope();
        let tags: HashMap<AccountId, SharedString> = if mailbox.accounts().len() > 1 {
            mailbox
                .accounts()
                .iter()
                .map(|account| (account.id, account.tag().to_owned().into()))
                .collect()
        } else {
            HashMap::new()
        };
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move { load_outbox(store.as_ref(), scope, &tags) })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match loaded {
                    Ok(loaded) => {
                        this.rows = loaded.rows;
                        this.failed = loaded.failed;
                        this.waiting = loaded.waiting;
                        this.loaded_once = true;
                        this.cursor = this.cursor.min(this.len().saturating_sub(1));
                    }
                    Err(error) => tracing::warn!(%error, "reading the outbox failed"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn reload_contacts(&mut self, cx: &mut Context<Self>) {
        self.contacts_generation += 1;
        let generation = self.contacts_generation;
        let store = self.store.clone();
        let scope = self.mailbox.read(cx).scope();
        cx.spawn(async move |this, cx| {
            let query = contacts_query(scope);
            let loaded = cx
                .background_spawn(async move { store.list_crm(&query) })
                .await;
            this.update(cx, |this, cx| {
                if this.contacts_generation != generation {
                    return;
                }
                match loaded {
                    Ok(contacts) => {
                        this.contacts = contacts;
                        this.contacts_scope = Some(scope);
                        this.cursor = this.cursor.min(this.len().saturating_sub(1));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "reading contacts failed");
                        this.contacts.clear();
                        toast::show(
                            Toast::error(format!("Could not load contacts: {error}")),
                            cx,
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- the person on screen and VIPs (A18) ----

    /// The person whose mail the list shows, once loaded.
    pub fn person(&self) -> Option<&Person> {
        self.person.as_ref()
    }

    /// Whether `email` is a VIP.
    pub fn is_vip(&self, email: &str) -> bool {
        !self.vips.is_empty()
            && self
                .vips
                .contains(&rumomail_core::contacts::normalize_email(email))
    }

    fn reload_vips(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        cx.spawn(async move |this, cx| {
            let vips = cx.background_spawn(async move { store.list_vips() }).await;
            this.update(cx, |this, cx| match vips {
                Ok(vips) => {
                    this.vips = vips.into_iter().collect();
                    cx.notify();
                }
                Err(error) => tracing::debug!(%error, "no VIPs to read"),
            })
            .ok();
        })
        .detach();
    }

    fn reload_person(&mut self, cx: &mut Context<Self>) {
        self.person_generation += 1;
        let generation = self.person_generation;
        let MailboxView::Contact(email) = &self.mailbox.read(cx).query().view else {
            if self.person.take().is_some() {
                cx.notify();
            }
            return;
        };
        let email = rumomail_core::contacts::normalize_email(email);
        if self.person.as_ref().is_some_and(|p| p.email != email) {
            self.person = None;
            cx.notify();
        }
        let store = self.store.clone();
        cx.spawn(async move |this, cx| {
            let address = email.clone();
            let (contact, blocked_in, meta, stats) = cx
                .background_spawn(async move {
                    let contact = store
                        .get_contact(AccountScope::All, &address)
                        .ok()
                        .flatten();
                    let blocked_in: Vec<AccountId> = store
                        .list_blocked_senders(AccountScope::All)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|sender| sender.email.eq_ignore_ascii_case(&address))
                        .map(|sender| sender.account_id)
                        .collect();
                    // A store without the CRM has neither: the card simply
                    // shows less.
                    let meta = store.get_contact_meta(&address).ok().flatten();
                    let stats = store.contact_stats(AccountScope::All, &address).ok();
                    (contact, blocked_in, meta, stats)
                })
                .await;
            this.update(cx, |this, cx| {
                if this.person_generation != generation {
                    return;
                }
                this.person = Some(Person {
                    email,
                    contact,
                    blocked_in,
                    meta,
                    stats,
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Mark (or unmark) `email` as a VIP: new mail from them always
    /// notifies. Shown at once; put back with an error toast if the store
    /// refuses. `name` is for the toast.
    pub fn set_vip(&mut self, email: &str, name: &str, vip: bool, cx: &mut Context<Self>) {
        let email = rumomail_core::contacts::normalize_email(email);
        if email.is_empty() {
            return;
        }
        let name = if name.trim().is_empty() {
            email.clone()
        } else {
            name.trim().to_owned()
        };
        self.apply_vip(&email, vip);
        cx.notify();
        let service = self.service.clone();
        cx.spawn(async move |this, cx| {
            let address = email.clone();
            let result = cx
                .background_spawn(async move { service.set_vip(&address, vip) })
                .await;
            this.update(cx, |this, cx| {
                let message = match result {
                    Ok(_) if vip => Toast::new(format!(
                        "{name} is a VIP: new mail from them always notifies"
                    ))
                    .icon(IconName::StarFilled),
                    Ok(_) => Toast::new(format!("{name} is no longer a VIP")).icon(IconName::Star),
                    Err(error) => {
                        this.apply_vip(&email, !vip);
                        Toast::error(format!("Could not change VIP for {name}: {error}"))
                    }
                };
                toast::show(message, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// [`MailViews::set_vip`] to the opposite of what `email` is now.
    pub fn toggle_vip(&mut self, email: &str, name: &str, cx: &mut Context<Self>) {
        let vip = !self.is_vip(email);
        self.set_vip(email, name, vip, cx);
    }

    fn apply_vip(&mut self, email: &str, vip: bool) {
        if vip {
            self.vips.insert(email.to_owned());
        } else {
            self.vips.remove(email);
        }
        if let Some(contact) = self
            .person
            .as_mut()
            .filter(|person| person.email == email)
            .and_then(|person| person.contact.as_mut())
        {
            contact.vip = vip;
        }
        for entry in self
            .contacts
            .iter_mut()
            .filter(|e| e.contact.email == email || e.aliases.iter().any(|a| a == email))
        {
            entry.contact.vip = vip;
        }
    }

    /// "Block" on the card: no question asked. Blocks the address in every
    /// account it appears in (all accounts when it is not in the cache),
    /// moves its Inbox conversations to Trash, and offers Undo (`z`), which
    /// reverses both (`MailService::block_contact`).
    pub fn block_person(&mut self, cx: &mut Context<Self>) {
        let Some(person) = self.person.clone() else {
            return;
        };
        if self.person_busy {
            return;
        }
        let mut accounts: Vec<AccountId> = person
            .contact
            .as_ref()
            .map(|contact| contact.accounts.clone())
            .unwrap_or_default();
        if accounts.is_empty() {
            accounts = self
                .mailbox
                .read(cx)
                .accounts()
                .iter()
                .map(|account| account.id)
                .collect();
        }
        self.person_busy = true;
        let service = self.service.clone();
        let mailbox = self.mailbox.clone();
        let who = person.display().to_owned();
        cx.spawn(async move |this, cx| {
            let email = person.email.clone();
            let result = cx
                .background_spawn(async move { service.block_contact(&email, &accounts) })
                .await;
            this.update(cx, |this, cx| {
                this.person_busy = false;
                match result {
                    Ok(block) => {
                        let message = block_toast_text(&who, &block);
                        let undoable = !block.blocked.is_empty() || block.trashed.is_some();
                        if undoable {
                            mailbox.update(cx, |mailbox, _| mailbox.push_block_undo(block));
                        }
                        let toast = Toast::new(message).icon(IconName::Spam);
                        toast::show(
                            if undoable {
                                toast.action("Undo", "z", Box::new(crate::keymap::Undo))
                            } else {
                                toast
                            },
                            cx,
                        );
                    }
                    Err(error) => {
                        toast::show(Toast::error(format!("Could not block {who}: {error}")), cx);
                    }
                }
                this.reload_person(cx);
            })
            .ok();
        })
        .detach();
    }

    /// "Unblock" on the card: remove the block in every account that has
    /// it. Mail already in Trash stays there.
    pub fn unblock_person(&mut self, cx: &mut Context<Self>) {
        let Some(person) = self.person.clone() else {
            return;
        };
        if self.person_busy || !person.is_blocked() {
            return;
        }
        self.person_busy = true;
        let service = self.service.clone();
        let who = person.display().to_owned();
        cx.spawn(async move |this, cx| {
            let email = person.email.clone();
            let accounts = person.blocked_in.clone();
            let result = cx
                .background_spawn(async move { service.unblock_contact(&email, &accounts) })
                .await;
            this.update(cx, |this, cx| {
                this.person_busy = false;
                toast::show(
                    match result {
                        Ok(_) => Toast::new(format!("Unblocked {who}")),
                        Err(error) => Toast::error(format!("Could not unblock {who}: {error}")),
                    },
                    cx,
                );
                this.reload_person(cx);
            })
            .ok();
        })
        .detach();
    }

    // ---- cursor and actions ----

    pub fn move_cursor(&mut self, to: usize, cx: &mut Context<Self>) {
        let last = self.len().saturating_sub(1);
        let to = to.min(last);
        if to != self.cursor {
            self.cursor = to;
            cx.notify();
        }
    }

    /// The Outbox or Scheduled entry under the cursor.
    pub fn selected_entry(&self) -> Option<OutboxRow> {
        match self.kind? {
            AuxKind::Outbox => self.outbox().get(self.cursor).map(|row| (*row).clone()),
            AuxKind::Scheduled => self.scheduled().get(self.cursor).map(|row| (*row).clone()),
            AuxKind::Contacts => None,
        }
    }

    /// `enter` on the cursor row.
    pub fn activate(&mut self, cx: &mut Context<Self>) {
        match self.kind {
            Some(AuxKind::Contacts) => {
                let Some(entry) = self.contacts.get(self.cursor).cloned() else {
                    return;
                };
                open_contact(
                    &self.mailbox,
                    &entry.contact.email,
                    Some(entry.display()),
                    cx,
                );
            }
            Some(AuxKind::Scheduled) => {
                if let Some(row) = self.selected_entry()
                    && let Some(draft) = row.entry.mutation.draft_id()
                {
                    cx.emit(ViewsEvent::EditScheduled {
                        account: row.entry.account_id,
                        draft: draft.clone(),
                    });
                }
            }
            Some(AuxKind::Outbox) => {
                let Some(row) = self.selected_entry() else {
                    return;
                };
                if row.enter_edits()
                    && let Some(draft) = row.entry.mutation.draft_id()
                {
                    cx.emit(ViewsEvent::EditScheduled {
                        account: row.entry.account_id,
                        draft: draft.clone(),
                    });
                } else if row.is_failed() {
                    self.retry(row.entry.id, cx);
                } else {
                    toast::show(
                        Toast::new(format!("{}: {}", row.title, row.state.to_lowercase())),
                        cx,
                    );
                }
            }
            None => {}
        }
    }

    /// Queue a failed change again.
    pub fn retry(&mut self, id: MutationId, cx: &mut Context<Self>) {
        let service = self.service.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.retry_mutation(id) })
                .await;
            this.update(cx, |this, cx| {
                let toast = match result {
                    Ok(true) => Toast::new("Trying again"),
                    Ok(false) => Toast::new("That change is no longer waiting"),
                    Err(error) => Toast::error(format!("Could not retry: {error}")),
                };
                toast::show(toast, cx);
                this.reload_outbox(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Queue every failed change of the scope again.
    pub fn retry_all(&mut self, cx: &mut Context<Self>) {
        let service = self.service.clone();
        let scope = self.mailbox.read(cx).scope();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.retry_all_failed(scope) })
                .await;
            this.update(cx, |this, cx| {
                let toast = match result {
                    Ok(0) => Toast::new("Nothing has failed"),
                    Ok(count) => Toast::new(format!(
                        "Trying {} again",
                        format::count_noun(u64::from(count), "change", "changes")
                    )),
                    Err(error) => Toast::error(format!("Could not retry: {error}")),
                };
                toast::show(toast, cx);
                this.reload_outbox(cx);
            })
            .ok();
        })
        .detach();
    }

    /// `#` on the cursor row: give up on an outbox entry (the change is
    /// dropped; what it did locally is taken back by the service), or
    /// cancel a scheduled send (the draft stays).
    pub fn discard_selected(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.selected_entry() else {
            return;
        };
        self.discard(row, cx);
    }

    fn discard(&mut self, row: OutboxRow, cx: &mut Context<Self>) {
        let service = self.service.clone();
        let scheduled = row.is_scheduled();
        let draft = row.entry.mutation.draft_id().cloned();
        let (id, account) = (row.entry.id, row.entry.account_id);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    match (scheduled, draft) {
                        (true, Some(draft)) => service.cancel_scheduled_send(account, &draft),
                        _ => service.cancel_mutation(id),
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                let toast = match result {
                    Ok(true) if scheduled => {
                        Toast::new("Send cancelled. The message is in Drafts.")
                    }
                    Ok(true) => Toast::new("Change discarded"),
                    Ok(false) => Toast::new("It was already sent or done"),
                    Err(error) => Toast::error(format!("Could not discard: {error}")),
                };
                toast::show(toast, cx);
                this.reload_outbox(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Retry the failed change of each conversation that has one. Returns
    /// how many there were.
    pub fn retry_threads(&mut self, keys: &[ThreadKey], cx: &mut Context<Self>) -> usize {
        let mut ids: Vec<MutationId> = keys
            .iter()
            .filter_map(|key| self.failed.get(key).map(|(id, _)| *id))
            .collect();
        ids.sort();
        ids.dedup();
        for id in &ids {
            self.retry(*id, cx);
        }
        ids.len()
    }
}

/// The navigation every mail pane answers the same way: `g z` and
/// "Scheduled" show their view, and going to a mailbox leaves the Outbox /
/// Scheduled / Contacts view before the shell navigates (the mailbox's
/// query may already be that mailbox, which changes nothing).
///
/// `g o` and `g c` are deliberately not handled here: the settings owner's
/// app-level handlers open their Outbox and Contacts overlays for those
/// keys. The in-pane lists are reached from the sidebar and through
/// [`MailViews::show`].
pub fn navigation<E: InteractiveElement>(element: E, mailbox: &Entity<Mailbox>) -> E {
    use crate::keymap::{
        GoToAllMail, GoToDrafts, GoToInbox, GoToSent, GoToSnoozed, GoToStarred, GoToTrash,
    };
    fn leave(cx: &mut App) {
        MailViews::leave(cx);
        cx.propagate();
    }
    let mailbox = mailbox.clone();
    element
        .on_action(|_: &super::GoToScheduled, _, cx| MailViews::show(AuxKind::Scheduled, cx))
        .on_action(move |_: &GoToSnoozed, _, cx| {
            super::go_to_view(
                &mailbox,
                MailboxView::Reserved(rumomail_core::labels::ReservedLabel::Snoozed),
                cx,
            );
        })
        .on_action(|_: &GoToInbox, _, cx| leave(cx))
        .on_action(|_: &GoToStarred, _, cx| leave(cx))
        .on_action(|_: &GoToSent, _, cx| leave(cx))
        .on_action(|_: &GoToDrafts, _, cx| leave(cx))
        .on_action(|_: &GoToAllMail, _, cx| leave(cx))
        .on_action(|_: &GoToTrash, _, cx| leave(cx))
}

/// The toast after a block from the card, e.g. "Blocked Ada: 2
/// conversations moved to Trash".
pub fn block_toast_text(who: &str, block: &rumomail_core::service::ContactBlock) -> String {
    let mut text = format!("Blocked {who}");
    if block.accounts.len() > 1 {
        text.push_str(&format!(" in {} accounts", block.accounts.len()));
    }
    match block.trashed_count() {
        0 => {}
        1 => text.push_str(": 1 conversation moved to Trash"),
        n => text.push_str(&format!(": {n} conversations moved to Trash")),
    }
    text
}

/// What the Contacts view asks the store for: the top people of the scope
/// (machine senders left out, as before the CRM).
pub fn contacts_query(scope: AccountScope) -> ContactQuery {
    ContactQuery {
        filter_by: ContactFilter::default(),
        ..ContactQuery::top(scope, CONTACT_LIMIT)
    }
}

/// Show every conversation with `email` (the per-contact list), titled
/// with `name` when it is known (A18).
pub fn open_contact(mailbox: &Entity<Mailbox>, email: &str, name: Option<&str>, cx: &mut App) {
    let email = email.trim().to_ascii_lowercase();
    let name = name.map(str::to_owned);
    mailbox.update(cx, |mailbox, cx| {
        if let Some(name) = &name {
            mailbox.set_contact_name(&email, name);
        }
        let scope = mailbox.scope();
        mailbox.set_query(ThreadQuery::new(scope, MailboxView::Contact(email)), cx);
    });
}

fn load_outbox(
    store: &dyn MailStore,
    scope: AccountScope,
    tags: &HashMap<AccountId, SharedString>,
) -> rumomail_core::Result<Loaded> {
    let now = Timestamp::now();
    let all = store.list_mutations(scope)?;
    let mut failed: HashMap<ThreadKey, (MutationId, SharedString)> = HashMap::new();
    let mut waiting: HashSet<ThreadKey> = HashSet::new();
    let mut rows: Vec<OutboxRow> = Vec::new();
    for entry in all {
        if !entry.shows_in_outbox() {
            continue;
        }
        let error: SharedString = entry
            .last_error
            .clone()
            .unwrap_or_else(|| "The server refused the change.".to_owned())
            .into();
        for key in entry.thread_keys() {
            if entry.is_failed() {
                failed.entry(key).or_insert((entry.id, error.clone()));
            } else if !entry.mutation.is_send() {
                waiting.insert(key);
            }
        }
        let subject = subject_of(store, &entry);
        let detail = message_line(store, &entry).unwrap_or_else(|| entry.mutation.title());
        let state = if entry.is_failed() {
            "Failed".to_owned()
        } else if let Some(at) = entry.mutation.sends_at() {
            if at <= now {
                "Sending…".to_owned()
            } else {
                format!("Sends {}", format_when(at, now))
            }
        } else if entry.next_attempt_at > now {
            format!("Next try {}", format_when(entry.next_attempt_at, now))
        } else {
            "Trying again…".to_owned()
        };
        rows.push(OutboxRow {
            title: entry.mutation.title().into(),
            subject: subject.into(),
            detail: detail.into(),
            state: state.into(),
            account: tags.get(&entry.account_id).cloned().unwrap_or_default(),
            entry,
        });
    }
    // A conversation whose change failed is not also "waiting".
    waiting.retain(|key| !failed.contains_key(key));
    Ok(Loaded {
        rows,
        failed,
        waiting,
    })
}

/// "To Priya Raman, Kenji — Morning! Here is the…": who a queued message
/// goes to and how it starts. `None` for entries that are not a message.
fn message_line(store: &dyn MailStore, entry: &PendingMutation) -> Option<String> {
    let draft_id = entry.mutation.draft_id()?;
    let draft = store.get_draft(entry.account_id, draft_id).ok().flatten()?;
    let names: Vec<String> = draft
        .to
        .iter()
        .chain(&draft.cc)
        .chain(&draft.bcc)
        .map(|address| address.display().to_owned())
        .collect();
    let to = if names.is_empty() {
        "No recipients".to_owned()
    } else {
        format!("To {}", names.join(", "))
    };
    let start: String = draft
        .body
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(140)
        .collect();
    Some(if start.is_empty() {
        to
    } else {
        format!("{to} — {start}")
    })
}

/// The subject of the conversation or draft an entry concerns ("" when it
/// concerns neither, or several).
fn subject_of(store: &dyn MailStore, entry: &PendingMutation) -> String {
    if let Some(draft_id) = entry.mutation.draft_id() {
        return store
            .get_draft(entry.account_id, draft_id)
            .ok()
            .flatten()
            .map(|draft| draft.subject.trim().to_owned())
            .filter(|subject| !subject.is_empty())
            .unwrap_or_else(|| "(no subject)".to_owned());
    }
    let keys: Vec<ThreadKey> = entry.thread_keys().take(1).collect();
    if keys.is_empty() {
        return String::new();
    }
    store
        .get_thread_summaries(&keys)
        .ok()
        .and_then(|mut summaries| summaries.pop())
        .map(|summary| summary.subject.trim().to_owned())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Rendering (called by the thread list, which owns focus and the keys)
// ---------------------------------------------------------------------------

/// A click on row `index`: `(index, click count, window, cx)`.
pub type RowClick = Rc<dyn Fn(usize, usize, &mut Window, &mut App)>;

/// A right click on row `index` at a window position.
pub type RowMenu = Rc<dyn Fn(usize, gpui::Point<gpui::Pixels>, &mut Window, &mut App)>;

/// What a row is told about the pointer.
pub struct RowHandlers<'a> {
    pub click: &'a RowClick,
    pub menu: &'a RowMenu,
}

fn row_frame(
    ix: usize,
    spoken: String,
    selected: bool,
    focused: bool,
    handlers: &RowHandlers<'_>,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let hover = theme.surface_hover;
    let on_click = handlers.click.clone();
    let on_menu = handlers.menu.clone();
    div()
        .id(("aux-row", ix))
        .role(gpui::Role::ListBoxOption)
        .aria_label(spoken)
        .aria_selected(selected)
        .aria_position_in_set(ix + 1)
        .when(selected, |el| el.aria_active_descendant())
        .h(theme.row_height)
        .w_full()
        .flex_none()
        .flex()
        .items_center()
        .gap(space::S3)
        .pl(space::S4)
        .pr(space::S3)
        .border_b_1()
        .border_color(theme.border)
        .map(|el| {
            if selected {
                el.bg(if focused {
                    theme.selection
                } else {
                    theme.selection_inactive
                })
            } else {
                el.hover(move |style| style.bg(hover))
            }
        })
        .cursor_pointer()
        .on_click(move |event, window, cx| on_click(ix, event.click_count(), window, cx))
        .on_mouse_down(
            gpui::MouseButton::Right,
            move |event: &gpui::MouseDownEvent, window, cx| {
                cx.stop_propagation();
                on_menu(ix, event.position, window, cx);
            },
        )
}

fn outbox_row(
    ix: usize,
    row: &OutboxRow,
    selected: bool,
    focused: bool,
    handlers: &RowHandlers<'_>,
    theme: &Theme,
) -> AnyElement {
    let failed = row.is_failed();
    let (icon, color) = if failed {
        (IconName::Warning, theme.danger)
    } else if row.entry.mutation.is_send() {
        (IconName::Clock, theme.text_muted)
    } else {
        (IconName::Refresh, theme.text_muted)
    };
    let error = row
        .entry
        .last_error
        .clone()
        .filter(|_| failed)
        .map(SharedString::from);
    let second: SharedString = error.clone().unwrap_or_else(|| row.detail.clone());
    let first = if row.subject.is_empty() {
        row.title.clone()
    } else {
        row.subject.clone()
    };
    let mut spoken = format!("{first}, {}, {second}", row.state);
    if !row.account.is_empty() {
        spoken.push_str(&format!(", Account {}", row.account));
    }
    row_frame(ix, spoken, selected, focused, handlers, theme)
        // The server's whole answer, which the row cuts off.
        .when_some(error, |el, error| {
            el.tooltip(crate::ui::components::tooltip::note(error))
        })
        .child(Icon::new(icon).size(px(15.)).color(color))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(text::BASE)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(first),
                        )
                        .when(!row.account.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(text::XS)
                                    .text_color(theme.text_faint)
                                    .child(row.account.clone()),
                            )
                        })
                        .child(
                            div()
                                .flex_none()
                                .text_size(text::XS)
                                .text_color(if failed {
                                    theme.danger
                                } else {
                                    theme.text_faint
                                })
                                .child(row.state.clone()),
                        ),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(text::SM)
                        .text_color(if failed {
                            theme.danger
                        } else {
                            theme.text_faint
                        })
                        .child(second),
                ),
        )
        .into_any_element()
}

/// "Title, Company · tag · tag": what the user noted, for the second
/// line of a Contacts row (empty when nothing).
pub fn crm_line(entry: &CrmEntry) -> String {
    let role: Vec<&str> = [entry.title.as_deref(), entry.company.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    let mut parts: Vec<String> = Vec::new();
    if !role.is_empty() {
        parts.push(role.join(", "));
    }
    parts.extend(entry.tags.iter().take(4).cloned());
    parts.join(" · ")
}

fn contact_row(
    ix: usize,
    entry: &CrmEntry,
    selected: bool,
    focused: bool,
    handlers: &RowHandlers<'_>,
    now: Timestamp,
    theme: &Theme,
) -> AnyElement {
    let contact = &entry.contact;
    let name: SharedString = entry.display().to_owned().into();
    let mut counts: Vec<String> = Vec::new();
    if contact.sent_count > 0 {
        counts.push(format!("{} sent", contact.sent_count));
    }
    if contact.received_count > 0 {
        counts.push(format!("{} received", contact.received_count));
    }
    let crm = crm_line(entry);
    // The second line: what the user noted, else the address.
    let second: SharedString = if crm.is_empty() {
        contact.email.clone().into()
    } else {
        crm.clone().into()
    };
    let mut spoken = format!("{name}, {}", contact.email);
    if !crm.is_empty() {
        spoken.push_str(&format!(", {crm}"));
    }
    if entry.has_notes {
        spoken.push_str(", has notes");
    }
    if !counts.is_empty() {
        spoken.push_str(&format!(", {}", counts.join(", ")));
    }
    if contact.last_seen > Timestamp::ZERO {
        spoken.push_str(&format!(
            ", last mail {}",
            format::list_date(contact.last_seen, now)
        ));
    }
    let date =
        (contact.last_seen > Timestamp::ZERO).then(|| format::list_date(contact.last_seen, now));
    row_frame(ix, spoken, selected, focused, handlers, theme)
        .child(
            Avatar::new(name.clone())
                .email(contact.email.clone())
                .slot(rumomail_avatars::AvatarSlot::ListRow)
                .size(px(26.)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .child(
                            div()
                                .flex_initial()
                                .min_w_0()
                                .truncate()
                                .text_size(text::BASE)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(name),
                        )
                        .when(contact.vip, |el| {
                            el.child(
                                Icon::new(IconName::StarFilled)
                                    .size(px(10.))
                                    .color(theme.star),
                            )
                        })
                        .when(entry.has_notes, |el| {
                            el.child(
                                Icon::new(IconName::File)
                                    .size(px(10.))
                                    .color(theme.text_faint),
                            )
                        })
                        .child(div().flex_1())
                        .children(date.map(|date| {
                            div()
                                .flex_none()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(date)
                        })),
                )
                .child(
                    div()
                        .flex()
                        .gap(space::S2)
                        .text_size(text::SM)
                        .text_color(theme.text_faint)
                        .child(div().flex_1().min_w_0().truncate().child(second))
                        .child(div().flex_none().child(counts.join(" · "))),
                ),
        )
        .into_any_element()
}

/// The rows `range` of the view on screen, for the list pane's
/// `uniform_list`.
pub fn render_rows(
    views: &MailViews,
    range: std::ops::Range<usize>,
    focused: bool,
    handlers: &RowHandlers<'_>,
    cx: &App,
) -> Vec<AnyElement> {
    let theme = Theme::get(cx);
    let now = Timestamp::now();
    match views.kind {
        Some(AuxKind::Outbox) => {
            let rows = views.outbox();
            range
                .filter_map(|ix| {
                    rows.get(ix).map(|row| {
                        outbox_row(ix, row, ix == views.cursor, focused, handlers, theme)
                    })
                })
                .collect()
        }
        Some(AuxKind::Scheduled) => {
            let rows = views.scheduled();
            range
                .filter_map(|ix| {
                    rows.get(ix).map(|row| {
                        outbox_row(ix, row, ix == views.cursor, focused, handlers, theme)
                    })
                })
                .collect()
        }
        Some(AuxKind::Contacts) => range
            .filter_map(|ix| {
                views.contacts.get(ix).map(|entry| {
                    contact_row(ix, entry, ix == views.cursor, focused, handlers, now, theme)
                })
            })
            .collect(),
        None => Vec::new(),
    }
}

/// What an empty auxiliary view says: `(title, hint)`.
pub fn empty_text(kind: AuxKind) -> (&'static str, &'static str) {
    match kind {
        AuxKind::Outbox => (
            "Nothing is waiting",
            "Changes that could not be saved and messages on their way out are listed here.",
        ),
        AuxKind::Scheduled => (
            "No scheduled messages",
            "Send later from the composer; messages wait here until their time.",
        ),
        AuxKind::Contacts => (
            "No contacts yet",
            "People you exchange mail with appear here, most frequent first. Right-click \
             one to add notes, a company or tags.",
        ),
    }
}
