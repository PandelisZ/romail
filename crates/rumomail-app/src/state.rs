//! Shared application state. Owner: shell.
//!
//! Two pieces:
//!
//! * [`AppState`], a GPUI global holding the service handles
//!   (`Arc<dyn MailStore>`, `Arc<dyn MailService>`, `Arc<dyn AiEngine>`), the
//!   configuration and the [`Mailbox`] entity.
//! * [`Mailbox`], an entity every pane observes. It holds what more than one
//!   pane needs: accounts, labels with counts, the current [`ThreadQuery`],
//!   the open thread, the cursor/selection, sync status, AI availability and
//!   the undo stack. It also pumps `ServiceEvent`s onto the UI thread.
//!
//! ```text
//! let mailbox = AppState::mailbox(cx);                    // Entity<Mailbox>
//! cx.observe(&mailbox, |_, _, cx| cx.notify()).detach();  // re-render on change
//! cx.subscribe(&mailbox, |this, _, event: &MailboxEvent, cx| ..).detach();
//! mailbox.update(cx, |m, cx| m.go_to_label(system_labels::INBOX, cx));
//! mailbox.update(cx, |m, cx| m.dispatch(MailAction::Archive { threads }, cx));
//! ```
//!
//! Threading: `Mailbox` methods are called on the UI thread and never block.
//! Anything that touches the store or service is sent to the background
//! executor and its result applied afterwards (`ARCHITECTURE.md` §2).

use crate::demo::{DemoAi, DemoProvider};
use crate::keymap::Undo;
use crate::ui::components::motion::Flourish;
use crate::ui::components::toast::{self, Toast};
use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Global, Task};
use rumomail_core::ai::{AiEngine, AiStatus};
use rumomail_core::backend::LabelSpec;
use rumomail_core::channels::{Channel, ChannelSpec, FiledBy};
use rumomail_core::config::AppConfig;
use rumomail_core::identity::{Identity, Me};
use rumomail_core::mutation::{ActionReceipt, MailAction};
use rumomail_core::query::{AccountScope, MailboxView, ThreadQuery};
use rumomail_core::service::{ContactBlock, MailService, SendReceipt};
use rumomail_core::shared::SharedLabel;
use rumomail_core::store::{ChangeSet, MailStore};
use rumomail_core::{
    Account, AccountId, ChannelId, Label, LabelId, ServiceEvent, SharedLabelId, SyncPhase,
    SyncStatus, ThreadKey, system_label_display_name, system_labels,
};
use std::collections::HashMap;
use std::sync::Arc;

/// The service handles the app is composed from.
#[derive(Clone)]
pub struct Services {
    pub store: Arc<dyn MailStore>,
    pub service: Arc<dyn MailService>,
    pub ai: Arc<dyn AiEngine>,
    pub config: AppConfig,
}

impl Services {
    /// The in-memory sample provider (`crate::demo`), for tests and view
    /// development. The app itself always runs on the real stack, see
    /// `integration::backend::Backend::services`.
    pub fn sample() -> Self {
        Self::demo()
    }

    /// The in-memory demo provider with its default data set.
    pub fn demo() -> Self {
        Self::from_demo(&DemoProvider::new(), DemoAi::new())
    }

    /// A specific demo provider (tests build small or empty ones).
    pub fn from_demo(provider: &DemoProvider, ai: DemoAi) -> Self {
        Self {
            store: provider.store(),
            service: provider.service(),
            ai: Arc::new(ai),
            config: AppConfig {
                demo: true,
                ..AppConfig::default()
            },
        }
    }
}

/// Global handle to everything a view needs. Install once at startup with
/// [`AppState::install`].
pub struct AppState {
    pub store: Arc<dyn MailStore>,
    pub service: Arc<dyn MailService>,
    pub ai: Arc<dyn AiEngine>,
    pub config: AppConfig,
    pub mailbox: Entity<Mailbox>,
}

impl Global for AppState {}

impl AppState {
    /// Create the [`Mailbox`], install the global and start loading accounts
    /// (in the background). Returns the mailbox.
    pub fn install(services: Services, cx: &mut App) -> Entity<Mailbox> {
        let mailbox = cx.new(|cx| Mailbox::new(&services, cx));
        cx.set_global(AppState {
            store: services.store,
            service: services.service,
            ai: services.ai,
            config: services.config,
            mailbox: mailbox.clone(),
        });
        mailbox
    }

    /// Panics if [`AppState::install`] has not run (a startup-order bug).
    pub fn get(cx: &App) -> &AppState {
        cx.global::<AppState>()
    }

    pub fn mailbox(cx: &App) -> Entity<Mailbox> {
        Self::get(cx).mailbox.clone()
    }

    pub fn store(cx: &App) -> Arc<dyn MailStore> {
        Self::get(cx).store.clone()
    }

    pub fn service(cx: &App) -> Arc<dyn MailService> {
        Self::get(cx).service.clone()
    }

    pub fn ai(cx: &App) -> Arc<dyn AiEngine> {
        Self::get(cx).ai.clone()
    }
}

/// What changed in the [`Mailbox`]. `cx.observe` is enough for views that
/// just re-render; subscribe to these to react (reload a list, refetch a
/// thread).
#[derive(Clone, Debug, PartialEq)]
pub enum MailboxEvent {
    /// Accounts and their labels were (re)loaded.
    AccountsChanged,
    /// Labels or label counts of an account were reloaded.
    LabelsChanged(AccountId),
    /// Shared labels (names, colours, links, counts) were reloaded.
    SharedLabelsChanged,
    /// Channels (names, counts, whether sorting works) were reloaded.
    ChannelsChanged,
    /// The list now shows a different query (label, search or scope).
    QueryChanged,
    /// A different thread (or none) is shown in the reader.
    OpenThreadChanged,
    /// The list cursor or the multi-selection changed.
    SelectionChanged,
    /// The conversations around the list cursor changed
    /// ([`Mailbox::upcoming`]): the reader warms them.
    UpcomingChanged,
    /// Threads changed in the cache: lists showing an affected label reload,
    /// a reader showing an affected thread refetches.
    ThreadsChanged(ChangeSet),
    /// A sync worker changed phase or progress.
    SyncChanged(AccountId),
    /// AI availability was probed.
    AiStatusChanged,
    /// Every other service event, forwarded as is (drafts, sent mail, OAuth
    /// results, failed mutations, new mail, loaded bodies).
    Service(ServiceEvent),
    /// An undo brought conversations back into the list (an archive, a
    /// move to Trash, …, reversed): the shell puts the user back on them.
    /// Not sent when the user went elsewhere while the undo was applied.
    Restored(Restored),
}

/// Conversations an undo brought back into the list ([`MailboxEvent::Restored`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Restored {
    /// What the action took out of the view, in its order.
    pub threads: Vec<ThreadKey>,
    /// The one to reopen: the one under the cursor when the action was
    /// taken, else the first.
    pub first: ThreadKey,
    /// The multi-selection the action applied to (empty: there was none).
    pub selection: Vec<ThreadKey>,
}

/// How long after `z` the restored conversation may still be selected:
/// past it (a slow server), the user has moved on and the cursor stays.
pub const REOPEN_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);

/// Whether `action` takes its conversations out of a list showing `view`
/// (so undoing it brings them back): archive, Trash, spam, snooze, move,
/// mute, or removing the label the view shows. Stars, read state and
/// other labels leave them where they are.
fn leaves_view(action: &MailAction, view: &MailboxView) -> bool {
    match action {
        MailAction::Archive { .. }
        | MailAction::Trash { .. }
        | MailAction::MarkSpam { .. }
        | MailAction::Snooze { .. }
        | MailAction::Move { .. }
        | MailAction::SetMuted { muted: true, .. } => true,
        MailAction::ModifyLabels { delta, .. } => {
            matches!(view, MailboxView::Label(label) if delta.remove.contains(label))
        }
        MailAction::ModifySharedLabels { remove, .. } => {
            matches!(view, MailboxView::SharedLabel(label) if remove.contains(label))
        }
        _ => false,
    }
}

/// Thread operations bound to single keys; see [`Mailbox::perform`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThreadOp {
    Archive,
    Trash,
    MarkSpam,
    MarkRead,
    MarkUnread,
    ToggleStar,
    ToggleImportant,
}

/// Which background loads are in flight.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Loading {
    /// The first load of accounts and labels has not finished yet.
    pub accounts: bool,
    /// At least one user action is being applied.
    pub actions: u32,
}

/// The user's identities (the accounts' own addresses when the store has
/// none: a store without identity support still knows the accounts) and
/// every address of theirs.
pub(crate) fn me_of(
    accounts: &[rumomail_core::Account],
    identities: Vec<Identity>,
) -> (Vec<Identity>, Me) {
    let mut identities = identities;
    if identities.is_empty() {
        identities = accounts
            .iter()
            .flat_map(|a| rumomail_core::identity::resolve_identities(a, &[], None))
            .collect();
    }
    let me = Me::new(accounts, &identities);
    (identities, me)
}

pub struct Mailbox {
    /// A18: the display names of people whose mail was opened from
    /// Contacts (the title of `MailboxView::Contact`).
    contact_names: HashMap<String, String>,
    store: Arc<dyn MailStore>,
    service: Arc<dyn MailService>,
    ai: Arc<dyn AiEngine>,

    accounts: Vec<Account>,
    /// Every account's sender identities (`MailStore::list_identities`),
    /// sidebar order, each account's primary address first.
    identities: Vec<Identity>,
    /// Every address of the user, from `accounts` and `identities`.
    me: Me,
    labels: HashMap<AccountId, Vec<Label>>,
    shared_labels: Vec<SharedLabel>,
    /// Sidebar order, with counts for the current scope.
    channels: Vec<Channel>,
    query: ThreadQuery,
    open_thread: Option<ThreadKey>,
    cursor: Option<ThreadKey>,
    /// See [`Mailbox::upcoming`].
    upcoming: Vec<ThreadKey>,
    selection: Vec<ThreadKey>,
    sync: HashMap<AccountId, SyncStatus>,
    ai_status: Option<AiStatus>,
    loading: Loading,
    undo_stack: Vec<UndoEntry>,

    _accounts_task: Task<()>,
    label_tasks: HashMap<AccountId, Task<()>>,
    _shared_task: Task<()>,
    _channels_task: Task<()>,
    _event_pump: Task<()>,
    _ai_probe: Task<()>,
}

impl EventEmitter<MailboxEvent> for Mailbox {}

/// Undo history depth.
const UNDO_LIMIT: usize = 50;

/// One step `z` / `cmd-z` / a toast's Undo reverses.
enum UndoEntry {
    /// A thread action (`Mailbox::dispatch`), and what undoing it brings
    /// back into the list.
    Action(ActionReceipt, Option<Restored>),
    /// A18: "Block" on the contact card: the blocks it created and the
    /// conversations it moved to Trash.
    Block(ContactBlock),
    /// Filed in the channel `title`; where the conversations were before.
    Filed {
        title: String,
        before: Vec<(ThreadKey, ChannelId)>,
    },
    /// "Block sender" (`B`) on several conversations at once: one step.
    Blocks(Vec<ContactBlock>),
    /// A message was sent; it can be taken back for a few seconds.
    Sent(SendReceipt),
}

impl UndoEntry {
    fn description(&self) -> String {
        match self {
            UndoEntry::Action(receipt, _) => receipt.description.clone(),
            UndoEntry::Block(block) => format!("Blocked {}", block.email),
            UndoEntry::Filed { title, .. } => format!("Moved to {title}"),
            UndoEntry::Blocks(blocks) => format!("Blocked {} senders", blocks.len()),
            UndoEntry::Sent(_) => "Message sent".to_owned(),
        }
    }
}

impl Mailbox {
    pub fn new(services: &Services, cx: &mut Context<Self>) -> Self {
        let events = services.service.subscribe();
        let event_pump = cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                if this
                    .update(cx, |this, cx| this.on_service_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let ai = services.ai.clone();
        let ai_probe = cx.spawn(async move |this, cx| {
            // Looking for Roder starts a process; at launch that waits for
            // the first page of mail (bounded, for an empty mailbox).
            let mut waited = 0;
            while crate::startup::launching() && waited < 40 {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(25))
                    .await;
                waited += 1;
            }
            let status = cx.background_spawn(async move { ai.status() }).await;
            this.update(cx, |this, cx| {
                this.ai_status = Some(status);
                cx.emit(MailboxEvent::AiStatusChanged);
                cx.notify();
            })
            .ok();
        });
        let mut this = Self {
            store: services.store.clone(),
            service: services.service.clone(),
            ai: services.ai.clone(),
            accounts: Vec::new(),
            identities: Vec::new(),
            me: Me::default(),
            labels: HashMap::new(),
            shared_labels: Vec::new(),
            channels: Vec::new(),
            query: ThreadQuery::inbox(AccountScope::All),
            open_thread: None,
            contact_names: HashMap::new(),
            cursor: None,
            upcoming: Vec::new(),
            selection: Vec::new(),
            sync: HashMap::new(),
            ai_status: None,
            loading: Loading {
                accounts: true,
                actions: 0,
            },
            undo_stack: Vec::new(),
            _accounts_task: Task::ready(()),
            label_tasks: HashMap::new(),
            _shared_task: Task::ready(()),
            _channels_task: Task::ready(()),
            _event_pump: event_pump,
            _ai_probe: ai_probe,
        };
        // Start-up: the accounts were read while the window was being
        // created (`startup::prefetch`), so the first frame has them.
        match crate::startup::take_accounts(services.config.demo) {
            Some(first) => {
                this.accounts = first.accounts;
                this.labels = first.labels;
                this.sync = first.sync;
                this.shared_labels = first.shared;
                this.channels = first.channels;
                this.set_identities(first.identities);
                this.loading.accounts = false;
                crate::startup::mark("accounts_loaded");
            }
            None => {
                this.reload_accounts(cx);
                this.reload_channels(cx);
            }
        }
        this
    }

    // ---- handles ----

    pub fn store(&self) -> Arc<dyn MailStore> {
        self.store.clone()
    }
    pub fn service(&self) -> Arc<dyn MailService> {
        self.service.clone()
    }
    pub fn ai(&self) -> Arc<dyn AiEngine> {
        self.ai.clone()
    }

    // ---- accounts and labels ----

    /// Accounts in sidebar order (`cmd-1` is index 0).
    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    pub fn account(&self, id: AccountId) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    /// Every account's sender identities, grouped by account in sidebar
    /// order, each account's own address first.
    pub fn identities(&self) -> &[Identity] {
        &self.identities
    }

    /// The identities of one account.
    pub fn identities_of(&self, account: AccountId) -> impl Iterator<Item = &Identity> {
        self.identities
            .iter()
            .filter(move |i| i.account_id == account)
    }

    /// The identity new mail of `account` starts from.
    pub fn default_identity(&self, account: AccountId) -> Option<&Identity> {
        self.identities_of(account)
            .find(|i| i.is_default)
            .or_else(|| self.identities_of(account).next())
    }

    /// Every address of the user (accounts and identities): the one answer
    /// to "is this me?" in the UI.
    pub fn me(&self) -> &Me {
        &self.me
    }

    /// Whether `email` is one of the user's addresses.
    pub fn is_me(&self, email: &str) -> bool {
        self.me.is_me(email)
    }

    fn set_identities(&mut self, identities: Vec<Identity>) {
        let (identities, me) = me_of(&self.accounts, identities);
        self.me = me;
        self.identities = identities;
    }

    /// Labels of one account with local counts, system labels first.
    pub fn labels(&self, account: AccountId) -> &[Label] {
        self.labels.get(&account).map_or(&[], Vec::as_slice)
    }

    pub fn label(&self, account: AccountId, id: &str) -> Option<&Label> {
        self.labels(account).iter().find(|l| l.id.as_str() == id)
    }

    /// `(total, unread)` threads carrying a label in the current scope
    /// (summed over accounts for the unified view).
    pub fn label_counts(&self, id: &str) -> (u32, u32) {
        self.accounts_in_scope()
            .filter_map(|account| self.label(account.id, id))
            .fold((0, 0), |(total, unread), label| {
                (total + label.threads_total, unread + label.threads_unread)
            })
    }

    /// Unread inbox threads of one account (sidebar badge).
    pub fn inbox_unread(&self, account: AccountId) -> u32 {
        self.label(account, system_labels::INBOX)
            .map_or(0, |label| label.threads_unread)
    }

    pub fn accounts_in_scope(&self) -> impl Iterator<Item = &Account> {
        let scope = self.query.scope;
        self.accounts.iter().filter(move |a| scope.includes(a.id))
    }

    /// The single account of the current scope, if it is not the unified view.
    pub fn current_account(&self) -> Option<&Account> {
        match self.query.scope {
            AccountScope::One(id) => self.account(id),
            AccountScope::All => None,
        }
    }

    /// The account new mail is composed from: the scoped account, else the
    /// account of the open thread, else the first account.
    pub fn default_account(&self) -> Option<&Account> {
        self.current_account()
            .or_else(|| {
                self.open_thread
                    .as_ref()
                    .and_then(|key| self.account(key.account_id))
            })
            .or_else(|| self.accounts.first())
    }

    /// Reload accounts and all their labels from the store.
    pub fn reload_accounts(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let service = self.service.clone();
        self._accounts_task = cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let accounts = store.list_accounts()?;
                    let mut labels = HashMap::new();
                    let mut sync = HashMap::new();
                    for account in &accounts {
                        labels.insert(account.id, store.list_labels(account.id)?);
                        sync.insert(account.id, service.sync_status(account.id));
                    }
                    // A store without shared-label support yet is not a
                    // reason to show no accounts.
                    let shared = store.list_shared_labels().unwrap_or_default();
                    let identities = store.list_identities(AccountScope::All).unwrap_or_default();
                    Ok::<_, rumomail_core::Error>((accounts, labels, sync, shared, identities))
                })
                .await;
            this.update(cx, |this, cx| {
                crate::startup::mark("accounts_loaded");
                this.loading.accounts = false;
                match loaded {
                    Ok((accounts, labels, sync, shared, identities)) => {
                        this.accounts = accounts;
                        this.labels = labels;
                        this.shared_labels = shared;
                        this.sync = sync;
                        this.set_identities(identities);
                        this.repair_scope(cx);
                        cx.emit(MailboxEvent::AccountsChanged);
                    }
                    Err(error) => {
                        tracing::error!(%error, "loading accounts failed");
                        toast::show(
                            Toast::error(format!("Could not load accounts: {error}")),
                            cx,
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        });
    }

    /// Reload one account's labels (counts change with every action).
    /// Coalesced: a newer request replaces one still in flight.
    pub fn reload_labels(&mut self, account: AccountId, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let task = cx.spawn(async move |this, cx| {
            let labels = cx
                .background_spawn(async move { store.list_labels(account) })
                .await;
            this.update(cx, |this, cx| match labels {
                Ok(labels) => {
                    this.labels.insert(account, labels);
                    cx.emit(MailboxEvent::LabelsChanged(account));
                    cx.notify();
                }
                Err(error) => tracing::warn!(%error, %account, "loading labels failed"),
            })
            .ok();
        });
        self.label_tasks.insert(account, task);
    }

    /// Reload shared labels (their counts change with every action on a
    /// linked label). Coalesced like [`Self::reload_labels`].
    pub fn reload_shared_labels(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        self._shared_task = cx.spawn(async move |this, cx| {
            let shared = cx
                .background_spawn(async move { store.list_shared_labels() })
                .await;
            this.update(cx, |this, cx| match shared {
                Ok(shared) => {
                    if let MailboxView::SharedLabel(id) = &this.query.view
                        && !shared.iter().any(|s| s.id == *id)
                    {
                        this.set_query(ThreadQuery::inbox(this.query.scope), cx);
                    }
                    if this.shared_labels != shared {
                        this.shared_labels = shared;
                        cx.emit(MailboxEvent::SharedLabelsChanged);
                        cx.notify();
                    }
                }
                Err(error) => tracing::warn!(%error, "loading shared labels failed"),
            })
            .ok();
        });
    }

    /// Reload channels and their counts. Coalesced like
    /// [`Self::reload_labels`].
    pub fn reload_channels(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let scope = self.query.scope;
        self._channels_task = cx.spawn(async move |this, cx| {
            let channels = cx
                .background_spawn(async move { store.list_channels(scope) })
                .await;
            this.update(cx, |this, cx| match channels {
                Ok(channels) => {
                    if let MailboxView::Channel(id) = this.query.view
                        && !channels.iter().any(|c| c.id == id)
                    {
                        this.set_query(ThreadQuery::inbox(this.query.scope), cx);
                    }
                    if this.channels != channels {
                        this.channels = channels;
                        cx.emit(MailboxEvent::ChannelsChanged);
                        cx.notify();
                    }
                }
                Err(error) => tracing::warn!(%error, "loading channels failed"),
            })
            .ok();
        });
    }

    /// Channels in sidebar order, with their counts in the current scope.
    pub fn channels(&self) -> &[Channel] {
        &self.channels
    }

    pub fn channel(&self, id: ChannelId) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    /// Put conversations in a channel (`shift-c`): an existing one, or a new
    /// one of that name. The sorter then sends similar mail the same way.
    pub fn file_in_channel(
        &mut self,
        threads: Vec<ThreadKey>,
        channel: Result<ChannelId, String>,
        cx: &mut Context<Self>,
    ) {
        if threads.is_empty() {
            return;
        }
        let (store, service) = (self.store.clone(), self.service.clone());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let id = match channel {
                        Ok(id) => id,
                        Err(name) => {
                            let spec = ChannelSpec {
                                name,
                                ..ChannelSpec::default()
                            };
                            service.create_channel(&spec)?.id
                        }
                    };
                    let title = store
                        .list_channels(AccountScope::All)?
                        .iter()
                        .find(|c| c.id == id)
                        .map(Channel::title)
                        .unwrap_or_default();
                    let before = store.channels_of(&threads)?;
                    let moves: Vec<_> = threads.into_iter().map(|key| (key, id)).collect();
                    service.file_threads(&moves, FiledBy::User)?;
                    Ok::<_, rumomail_core::Error>((title, before))
                })
                .await;
            this.update(cx, |this, cx| match result {
                Ok((title, before)) => {
                    let toast = Toast::new(format!("In {title}. Similar mail will follow."));
                    let undoable = !before.is_empty();
                    if undoable {
                        this.push_undo(UndoEntry::Filed { title, before });
                    }
                    this.set_selection(Vec::new(), cx);
                    toast::show(
                        if undoable {
                            toast.action("Undo", "z", Box::new(Undo))
                        } else {
                            toast
                        },
                        cx,
                    );
                }
                Err(error) => {
                    toast::show(Toast::error(error.to_string()), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Shared labels in sidebar order, with counts summed over their links.
    pub fn shared_labels(&self) -> &[SharedLabel] {
        &self.shared_labels
    }

    pub fn shared_label(&self, id: SharedLabelId) -> Option<&SharedLabel> {
        self.shared_labels.iter().find(|s| s.id == id)
    }

    /// The shared label a Gmail label is linked to, if any.
    pub fn shared_label_of(&self, account: AccountId, label: &LabelId) -> Option<&SharedLabel> {
        rumomail_core::shared::shared_label_of(&self.shared_labels, account, label)
    }

    /// The shared label shown, if the view is one.
    pub fn current_shared_label(&self) -> Option<&SharedLabel> {
        match &self.query.view {
            MailboxView::SharedLabel(id) => self.shared_label(*id),
            _ => None,
        }
    }

    /// If the scoped account disappeared, fall back to the unified inbox.
    fn repair_scope(&mut self, cx: &mut Context<Self>) {
        if let AccountScope::One(id) = self.query.scope
            && self.account(id).is_none()
        {
            self.set_query(ThreadQuery::inbox(AccountScope::All), cx);
        }
    }

    // ---- what the list shows ----

    pub fn query(&self) -> &ThreadQuery {
        &self.query
    }

    pub fn scope(&self) -> AccountScope {
        self.query.scope
    }

    /// The label id shown, if the view is a label (not a search).
    pub fn current_label_id(&self) -> Option<&str> {
        match &self.query.view {
            MailboxView::Label(id) => Some(id.as_str()),
            MailboxView::Search(_)
            | MailboxView::SharedLabel(_)
            | MailboxView::Reserved(_)
            | MailboxView::Contact(_)
            | MailboxView::Channel(_)
            | MailboxView::Waiting { .. } => None,
        }
    }

    /// Display title of the current view: "Inbox", a label name, or the
    /// search text.
    pub fn title(&self) -> String {
        match &self.query.view {
            MailboxView::Search(text) => format!("Search: {text}"),
            MailboxView::Label(id) => self.label_title(id.as_str()),
            MailboxView::SharedLabel(id) => self
                .shared_label(*id)
                .map_or_else(|| "Shared label".to_owned(), |s| s.name.clone()),
            MailboxView::Reserved(which) => which.title().to_owned(),
            MailboxView::Contact(email) => self
                .contact_names
                .get(email)
                .cloned()
                .unwrap_or_else(|| email.clone()),
            MailboxView::Waiting { .. } => "Waiting".to_owned(),
            MailboxView::Channel(id) => self
                .channel(*id)
                .map_or_else(|| "Channel".to_owned(), Channel::title),
        }
    }

    /// Remember `email`'s display name for the per-person title.
    pub fn set_contact_name(&mut self, email: &str, name: &str) {
        if !name.trim().is_empty() {
            self.contact_names
                .insert(email.to_ascii_lowercase(), name.trim().to_owned());
        }
    }

    /// Display name of a label id in the current scope.
    pub fn label_title(&self, id: &str) -> String {
        if let Some(name) = system_label_display_name(id) {
            return name.to_owned();
        }
        self.accounts_in_scope()
            .find_map(|account| self.label(account.id, id))
            .map_or_else(|| id.to_owned(), |label| label.display_name().to_owned())
    }

    /// Show a different query. Clears the selection and closes the reader.
    pub fn set_query(&mut self, query: ThreadQuery, cx: &mut Context<Self>) {
        if query == self.query {
            return;
        }
        let rescoped = query.scope != self.query.scope;
        self.query = query;
        if rescoped && !self.channels.is_empty() {
            self.reload_channels(cx);
        }
        self.cursor = None;
        self.open_thread = None;
        if !self.selection.is_empty() {
            self.selection.clear();
        }
        cx.emit(MailboxEvent::QueryChanged);
        cx.emit(MailboxEvent::OpenThreadChanged);
        cx.emit(MailboxEvent::SelectionChanged);
        cx.notify();
    }

    /// Show a different query around the open conversation: like
    /// [`Self::set_query`], but the reader keeps showing what it shows (no
    /// `OpenThreadChanged`, so it is not reloaded). The list moves its
    /// cursor onto that conversation ([`crate::ui::thread_list::ThreadList::reveal_conversation`]).
    pub fn set_query_keeping_open(&mut self, query: ThreadQuery, cx: &mut Context<Self>) {
        if query == self.query {
            return;
        }
        let rescoped = query.scope != self.query.scope;
        self.query = query;
        if rescoped && !self.channels.is_empty() {
            self.reload_channels(cx);
        }
        self.cursor = None;
        self.selection.clear();
        cx.emit(MailboxEvent::QueryChanged);
        cx.emit(MailboxEvent::SelectionChanged);
        cx.notify();
    }

    /// Show a label in the current scope (`g i`, sidebar clicks).
    pub fn go_to_label(&mut self, id: &str, cx: &mut Context<Self>) {
        self.set_query(
            ThreadQuery::new(self.query.scope, MailboxView::label(id)),
            cx,
        );
    }

    /// Show a shared label: one merged list across its linked accounts.
    /// Always in the unified scope, since a shared label spans accounts.
    pub fn go_to_shared_label(&mut self, id: SharedLabelId, cx: &mut Context<Self>) {
        self.set_query(
            ThreadQuery::new(AccountScope::All, MailboxView::SharedLabel(id)),
            cx,
        );
    }

    /// Show a channel in the current scope.
    pub fn go_to_channel(&mut self, id: ChannelId, cx: &mut Context<Self>) {
        self.set_query(
            ThreadQuery::new(self.query.scope, MailboxView::Channel(id)),
            cx,
        );
    }

    /// Show local search results in the current scope. An empty string goes
    /// back to the inbox.
    pub fn search(&mut self, text: &str, cx: &mut Context<Self>) {
        let text = text.trim();
        let view = if text.is_empty() {
            MailboxView::inbox()
        } else {
            MailboxView::Search(text.to_owned())
        };
        self.set_query(ThreadQuery::new(self.query.scope, view), cx);
    }

    /// Switch account scope. A user label does not exist in other accounts,
    /// so the view falls back to the inbox unless it is a system label.
    pub fn set_scope(&mut self, scope: AccountScope, cx: &mut Context<Self>) {
        let view = match &self.query.view {
            MailboxView::Label(id) if system_label_display_name(id.as_str()).is_some() => {
                self.query.view.clone()
            }
            MailboxView::Search(text) => MailboxView::Search(text.clone()),
            // A shared label spans accounts, so it survives a scope change.
            MailboxView::SharedLabel(id) => MailboxView::SharedLabel(*id),
            // Snoozed/Muted and a correspondent's conversations exist in
            // every account, so they survive a scope change too.
            MailboxView::Reserved(which) => MailboxView::Reserved(*which),
            MailboxView::Contact(email) => MailboxView::Contact(email.clone()),
            MailboxView::Waiting { older_than_days } => MailboxView::Waiting {
                older_than_days: *older_than_days,
            },
            // A channel holds mail of every account.
            MailboxView::Channel(id) => MailboxView::Channel(*id),
            MailboxView::Label(_) => MailboxView::inbox(),
        };
        self.set_query(ThreadQuery::new(scope, view), cx);
    }

    /// `cmd-2`..`cmd-9` (account `index + 1`). Returns false when there is no such account.
    pub fn switch_account(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        match self.accounts.get(index).map(|a| a.id) {
            Some(id) => {
                self.set_scope(AccountScope::One(id), cx);
                true
            }
            None => false,
        }
    }

    /// Cycle All → account 1 → … → All (`delta` = ±1).
    pub fn cycle_account(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.accounts.len() as isize + 1;
        let current = match self.query.scope {
            AccountScope::All => 0,
            AccountScope::One(id) => self
                .accounts
                .iter()
                .position(|a| a.id == id)
                .map_or(0, |ix| ix as isize + 1),
        };
        let next = (current + delta).rem_euclid(count);
        let scope = if next == 0 {
            AccountScope::All
        } else {
            AccountScope::One(self.accounts[next as usize - 1].id)
        };
        self.set_scope(scope, cx);
    }

    // ---- reader ----

    pub fn open_thread(&self) -> Option<&ThreadKey> {
        self.open_thread.as_ref()
    }

    /// Show a thread in the reader (`None` closes it).
    pub fn set_open_thread(&mut self, key: Option<ThreadKey>, cx: &mut Context<Self>) {
        if self.open_thread != key {
            self.open_thread = key;
            cx.emit(MailboxEvent::OpenThreadChanged);
            cx.notify();
        }
    }

    // ---- selection ----

    /// The thread under the list cursor.
    pub fn cursor(&self) -> Option<&ThreadKey> {
        self.cursor.as_ref()
    }

    /// Threads checked with `x` (empty = none).
    pub fn selection(&self) -> &[ThreadKey] {
        &self.selection
    }

    pub fn is_selected(&self, key: &ThreadKey) -> bool {
        self.selection.contains(key)
    }

    /// The conversations next to the cursor row, nearest first, most of
    /// them in the direction the cursor last moved (the list publishes
    /// them; the reader warms them so that moving there is instant).
    pub fn upcoming(&self) -> &[ThreadKey] {
        &self.upcoming
    }

    pub fn set_upcoming(&mut self, keys: Vec<ThreadKey>, cx: &mut Context<Self>) {
        if self.upcoming != keys {
            self.upcoming = keys;
            cx.emit(MailboxEvent::UpcomingChanged);
        }
    }

    pub fn set_cursor(&mut self, key: Option<ThreadKey>, cx: &mut Context<Self>) {
        if self.cursor != key {
            self.cursor = key;
            cx.emit(MailboxEvent::SelectionChanged);
            cx.notify();
        }
    }

    pub fn set_selection(&mut self, selection: Vec<ThreadKey>, cx: &mut Context<Self>) {
        if self.selection != selection {
            self.selection = selection;
            cx.emit(MailboxEvent::SelectionChanged);
            cx.notify();
        }
    }

    /// Check or uncheck one thread (`x`).
    pub fn toggle_selected(&mut self, key: ThreadKey, cx: &mut Context<Self>) {
        match self.selection.iter().position(|k| k == &key) {
            Some(ix) => {
                self.selection.remove(ix);
            }
            None => self.selection.push(key),
        }
        cx.emit(MailboxEvent::SelectionChanged);
        cx.notify();
    }

    /// What a thread action applies to: the checked threads if any, else the
    /// cursor row, else the open thread.
    pub fn action_targets(&self) -> Vec<ThreadKey> {
        if !self.selection.is_empty() {
            return self.selection.clone();
        }
        self.cursor
            .iter()
            .chain(self.open_thread.iter())
            .take(1)
            .cloned()
            .collect()
    }

    // ---- actions ----

    /// Apply a user action optimistically: the service updates the cache and
    /// emits `ThreadsChanged`; a toast offers Undo. Never blocks.
    pub fn dispatch(&mut self, action: MailAction, cx: &mut Context<Self>) {
        if action.threads().is_empty() {
            return;
        }
        let service = self.service.clone();
        self.loading.actions += 1;
        cx.notify();
        let shown = action.clone();
        // What undoing it would bring back, as things are now: the cursor
        // and the checked conversations (cleared once it is applied).
        let restores = leaves_view(&action, &self.query.view).then(|| {
            let threads = action.threads().to_vec();
            let first = self
                .cursor
                .clone()
                .filter(|cursor| threads.contains(cursor))
                .unwrap_or_else(|| threads[0].clone());
            Restored {
                threads,
                first,
                selection: self.selection.clone(),
            }
        });
        // Keyboard or mouse, decided now (the result arrives later).
        let source = crate::ui::learn::source(cx);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.apply(&action) })
                .await;
            this.update(cx, |this, cx| {
                this.loading.actions = this.loading.actions.saturating_sub(1);
                match result {
                    Ok(receipt) if receipt.affected > 0 => {
                        crate::ui::learn::note_action(&shown, source, cx);
                        let message = if receipt.affected == 1 {
                            receipt.description.clone()
                        } else {
                            format!(
                                "{} ({} conversations)",
                                receipt.description, receipt.affected
                            )
                        };
                        let undoable = !receipt.undo.is_empty();
                        if undoable {
                            this.push_undo(UndoEntry::Action(receipt, restores));
                        }
                        // The checked threads have been dealt with.
                        this.set_selection(Vec::new(), cx);
                        // A14: the action's own glyph and flourish.
                        let toast = Toast::for_action(&shown, message);
                        toast::show(
                            if undoable {
                                toast.action("Undo", "z", Box::new(Undo))
                            } else {
                                toast
                            },
                            cx,
                        );
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, "action failed");
                        toast::show(Toast::error(format!("That did not work: {error}")), cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Like [`Mailbox::dispatch`] but without a toast or undo entry: for
    /// changes that are a side effect of reading (marking a thread read when
    /// it is opened).
    pub fn dispatch_quiet(&mut self, action: MailAction, cx: &mut Context<Self>) {
        if action.threads().is_empty() {
            return;
        }
        let service = self.service.clone();
        cx.spawn(async move |_this, cx| {
            let result = cx
                .background_spawn(async move { service.apply(&action) })
                .await;
            if let Err(error) = result {
                tracing::warn!(%error, "background action failed");
            }
        })
        .detach();
    }

    /// Run a thread operation on [`Mailbox::action_targets`]. This is what
    /// the `e`, `#`, `s`, … keys, the reader toolbar and the palette call.
    pub fn perform(&mut self, op: ThreadOp, cx: &mut Context<Self>) {
        let threads = self.action_targets();
        if threads.is_empty() {
            return;
        }
        let action = match op {
            ThreadOp::Archive => MailAction::Archive { threads },
            ThreadOp::Trash => MailAction::Trash { threads },
            ThreadOp::MarkSpam => MailAction::MarkSpam { threads },
            ThreadOp::MarkRead => MailAction::SetRead {
                threads,
                read: true,
            },
            ThreadOp::MarkUnread => MailAction::SetRead {
                threads,
                read: false,
            },
            ThreadOp::ToggleStar | ThreadOp::ToggleImportant => {
                // A toggle needs the current state: read it off the UI thread.
                let store = self.store.clone();
                cx.spawn(async move |this, cx| {
                    let keys = threads.clone();
                    let summaries = cx
                        .background_spawn(async move { store.get_thread_summaries(&keys) })
                        .await
                        .unwrap_or_default();
                    let action = if op == ThreadOp::ToggleStar {
                        MailAction::SetStarred {
                            threads,
                            starred: !summaries.iter().all(|s| s.starred),
                        }
                    } else {
                        MailAction::SetImportant {
                            threads,
                            important: !summaries.iter().all(|s| s.important),
                        }
                    };
                    this.update(cx, |this, cx| this.dispatch(action, cx)).ok();
                })
                .detach();
                return;
            }
        };
        self.dispatch(action, cx);
    }

    /// Create a label, then do `then` with it.
    pub fn create_label(
        &mut self,
        account: AccountId,
        name: String,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, LabelId, &mut Context<Self>) + 'static,
    ) {
        let service = self.service.clone();
        let spec = LabelSpec {
            name,
            color: None,
            show_in_sidebar: true,
        };
        cx.spawn(async move |this, cx| {
            let created = cx
                .background_spawn(async move { service.create_label(account, &spec) })
                .await;
            this.update(cx, |this, cx| match created {
                Ok(label) => then(this, label.id, cx),
                Err(error) => {
                    toast::show(
                        Toast::error(format!("Could not create the label: {error}")),
                        cx,
                    );
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    fn push_undo(&mut self, entry: UndoEntry) {
        self.undo_stack.push(entry);
        if self.undo_stack.len() > UNDO_LIMIT {
            self.undo_stack.remove(0);
        }
    }

    /// A18: remember a contact-card block so `z`, `cmd-z` and the toast's
    /// Undo reverse it (`MailService::undo_block_contact`).
    pub fn push_block_undo(&mut self, block: ContactBlock) {
        self.push_undo(UndoEntry::Block(block));
    }

    /// A sent message: `z` takes it back while that is possible.
    pub fn push_send_undo(&mut self, receipt: SendReceipt) {
        self.push_undo(UndoEntry::Sent(receipt));
    }

    /// The message was taken back another way (the toast, its own key).
    pub fn forget_send_undo(&mut self, receipt: &SendReceipt) {
        self.undo_stack
            .retain(|entry| !matches!(entry, UndoEntry::Sent(sent) if sent == receipt));
    }

    /// "Block sender" (`B`): one Undo step for every sender it blocked.
    pub fn push_blocks_undo(&mut self, mut blocks: Vec<ContactBlock>) {
        match blocks.len() {
            0 => {}
            1 => self.push_block_undo(blocks.remove(0)),
            _ => self.push_undo(UndoEntry::Blocks(blocks)),
        }
    }

    /// Undo the most recent action (`z`, `cmd-z`, the toast button).
    pub fn undo(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.undo_stack.pop() else {
            toast::show(Toast::new("Nothing to undo"), cx);
            return;
        };
        if let UndoEntry::Sent(receipt) = entry {
            crate::ui::composer::send::undo_send(receipt, cx);
            return;
        }
        let service = self.service.clone();
        // Where the user is now: if they go elsewhere before the undo is
        // applied, the cursor is not pulled back to what it restores.
        let open_before = self.open_thread.clone();
        let query_before = self.query.clone();
        let started = cx.background_executor().now();
        cx.spawn(async move |this, cx| {
            let description = entry.description();
            let restored = match &entry {
                UndoEntry::Action(_, restored) => restored.clone(),
                _ => None,
            };
            let result = cx
                .background_spawn(async move {
                    match &entry {
                        UndoEntry::Action(receipt, _) => service.undo(receipt),
                        UndoEntry::Block(block) => service.undo_block_contact(block),
                        UndoEntry::Filed { before, .. } => {
                            service.file_threads(before, FiledBy::User)
                        }
                        // Taken back above.
                        UndoEntry::Sent(_) => Ok(()),
                        UndoEntry::Blocks(blocks) => {
                            // Every one, even after a failure; the first
                            // failure is reported.
                            let results: Vec<_> = blocks
                                .iter()
                                .rev()
                                .map(|block| service.undo_block_contact(block))
                                .collect();
                            results
                                .into_iter()
                                .collect::<Result<Vec<()>, _>>()
                                .map(drop)
                        }
                    }
                })
                .await;
            this.update(cx, |this, cx| match result {
                Ok(()) => {
                    toast::show(
                        Toast::new(format!("Undone: {description}"))
                            .icon(Flourish::Undo.icon())
                            .flourish(Flourish::Undo),
                        cx,
                    );
                    let Some(restored) = restored else {
                        return;
                    };
                    // The reader may already have followed the list onto a
                    // restored row; anything else means the user moved on.
                    let stayed = this.open_thread == open_before
                        || this
                            .open_thread
                            .as_ref()
                            .is_some_and(|open| restored.threads.contains(open));
                    let prompt = cx.background_executor().now() - started <= REOPEN_WINDOW;
                    if stayed && prompt && this.query == query_before {
                        cx.emit(MailboxEvent::Restored(restored));
                    }
                }
                Err(error) => {
                    toast::show(Toast::error(format!("Could not undo: {error}")), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    // ---- sync and AI ----

    pub fn sync_status(&self, account: AccountId) -> Option<&SyncStatus> {
        self.sync.get(&account)
    }

    /// One line for the status bar, summarising all accounts in scope.
    pub fn sync_summary(&self) -> String {
        let statuses: Vec<&SyncStatus> = self
            .accounts_in_scope()
            .filter_map(|a| self.sync.get(&a.id))
            .collect();
        if self.loading.accounts {
            return "Loading…".to_owned();
        }
        if self.accounts.is_empty() {
            return "No accounts".to_owned();
        }
        let any = |phase: SyncPhase| statuses.iter().any(|s| s.phase == phase);
        if any(SyncPhase::AuthRequired) {
            "Sign-in required".to_owned()
        } else if any(SyncPhase::Offline) {
            "Offline".to_owned()
        } else if any(SyncPhase::Initial) {
            let done: u64 = statuses.iter().map(|s| s.threads_done).sum();
            format!("Downloading mail… {done}")
        } else if any(SyncPhase::Incremental) || any(SyncPhase::Outbox) {
            "Syncing…".to_owned()
        } else if any(SyncPhase::Backoff) {
            "Retrying…".to_owned()
        } else {
            "Up to date".to_owned()
        }
    }

    /// Ask the sync workers to run now (`cmd-r`). Non-blocking by contract.
    pub fn sync_now(&self) {
        let account = match self.query.scope {
            AccountScope::All => None,
            AccountScope::One(id) => Some(id),
        };
        self.service.sync_now(account);
    }

    /// `None` until the probe has finished.
    pub fn ai_status(&self) -> Option<&AiStatus> {
        self.ai_status.as_ref()
    }

    pub fn loading(&self) -> Loading {
        self.loading
    }

    // ---- service events ----

    fn on_service_event(&mut self, event: ServiceEvent, cx: &mut Context<Self>) {
        match &event {
            ServiceEvent::AccountsChanged | ServiceEvent::AccountAdded { .. } => {
                self.reload_accounts(cx);
            }
            ServiceEvent::LabelsChanged { account_id }
            | ServiceEvent::LabelEdited { account_id, .. } => {
                self.reload_labels(*account_id, cx);
                if !self.shared_labels.is_empty() {
                    self.reload_shared_labels(cx);
                }
            }
            ServiceEvent::ChannelsChanged => {
                self.reload_channels(cx);
                // Also when no channel changed: the sidebar shows whether
                // sorting works.
                cx.notify();
            }
            ServiceEvent::SharedLabelsChanged { .. } => {
                self.reload_shared_labels(cx);
            }
            ServiceEvent::LabelIdAssigned {
                account_id,
                local_id,
                label_id,
            } => {
                // The view keeps showing the label under its real id.
                if self.query.scope == AccountScope::One(*account_id)
                    && self.query.view == MailboxView::Label(local_id.clone())
                {
                    self.query.view = MailboxView::Label(label_id.clone());
                    cx.emit(MailboxEvent::QueryChanged);
                    cx.notify();
                }
            }
            ServiceEvent::ThreadsChanged { changes } => {
                if let Some(open) = &self.open_thread
                    && open.account_id == changes.account_id
                    && changes.threads_removed.contains(&open.thread_id)
                {
                    self.set_open_thread(None, cx);
                }
                if !self.channels.is_empty() {
                    self.reload_channels(cx);
                }
                cx.emit(MailboxEvent::ThreadsChanged(changes.clone()));
                return;
            }
            ServiceEvent::SyncStatusChanged { account_id, status } => {
                self.sync.insert(*account_id, status.clone());
                cx.emit(MailboxEvent::SyncChanged(*account_id));
                cx.notify();
                return;
            }
            ServiceEvent::MutationFailed { message, .. } => {
                toast::show(
                    Toast::error(format!("A change could not be saved: {message}")),
                    cx,
                );
            }
            ServiceEvent::AuthFailed { message, .. } => {
                toast::show(Toast::error(format!("Sign-in failed: {message}")), cx);
            }
            ServiceEvent::NewMail {
                account_id,
                message_ids,
            } => {
                // Spoken, not shown: the list and the notification show it.
                // Only the count and the account, never content.
                crate::ui::a11y::announce(
                    new_mail_announcement(
                        message_ids.len(),
                        self.account(*account_id)
                            .filter(|_| self.accounts.len() > 1)
                            .map(Account::tag),
                    ),
                    cx,
                );
            }
            _ => {}
        }
        cx.emit(MailboxEvent::Service(event));
    }
}

/// What a screen reader says when mail arrives: the count and, with more
/// than one account, whose it is. Nothing from the messages themselves.
pub fn new_mail_announcement(count: usize, account: Option<&str>) -> String {
    let what = if count == 1 {
        "1 new message".to_owned()
    } else {
        format!("{count} new messages")
    };
    match account {
        Some(tag) => format!("{what} in {tag}"),
        None => what,
    }
}

/// Convenience for building a label query in the current scope.
pub fn label_query(scope: AccountScope, id: &str) -> ThreadQuery {
    ThreadQuery::new(scope, MailboxView::Label(LabelId::new(id)))
}
