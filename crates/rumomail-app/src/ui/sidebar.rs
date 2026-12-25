//! Sidebar: account switcher, mailboxes and labels. Owner: accounts agent.
//!
//! Fully keyboard-navigable and wired to [`Mailbox`]: `j`/`k` move, `enter`
//! activates, clicking works, counts come from the label cache. Nested
//! labels (`Projects/Sync engine`) are drawn as a tree per account; `right`
//! / `left` (or a click on the chevron) expand and collapse a parent, and a
//! collapsed parent shows the unread count of its whole subtree. Renaming,
//! colours and deleting live in Settings → Labels.
//!
//! Below the mailboxes: Snoozed, Scheduled, Outbox (with a count, red when
//! something failed) and Contacts ([`SideView`]). At the foot, the download
//! of older mail ([`sync_footer`]) and the one status line (A9,
//! [`status`]): failed sends first, then sign-in, offline, syncing, "up to
//! date"; a click opens the per-account popover with Sync now. In "All
//! accounts" the labels are grouped under collapsible account sub-headers
//! (A19). `cmd-ctrl-s` hides the sidebar ([`toggle_sidebar`], A8).
//!
//! Customising ([`customize`], [`layout`]): every row of the top part and
//! of the Mailboxes section has a right-click menu (also `shift-f10`);
//! mailboxes and accounts can be reordered (Move Up / Down, `alt-up` /
//! `alt-down`, or by dragging) and any entry hidden (`[sidebar]` in
//! `config.toml`; "Show hidden (n)" ends the Mailboxes section while
//! something is). Settings › Sidebar lists them all.
//!
//! Entry points: [`Sidebar::new`] (mounted by the shell), [`Sidebar::rows`]
//! (the model the view renders, also what the tests assert on).

pub mod customize;
pub mod layout;
pub mod status;

use crate::keymap::{
    CollapseItem, ExpandItem, MoveItemDown, MoveItemUp, OpenSelected, SelectFirst, SelectLast,
    SelectNext, SelectPrev, ShowContextMenu, context,
};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::Accessible as _;
use crate::ui::channels::Purpose;
use crate::ui::components::shortcut_hints::{Placement, ShortcutBadge};
use crate::ui::components::{
    Avatar, Badge, BadgeTone, ContextMenu, Icon, IconButton, IconName, ListRow, MenuItem, scroll,
};
use crate::ui::thread_list::views::{self, AuxKind, MailViews};
use gpui::{
    App, Context, DismissEvent, Entity, FocusHandle, Focusable, FontWeight, Global, Hsla,
    ListAlignment, ListOffset, ListState, Role, SharedString, Subscription, Window, div, list,
    prelude::*, px,
};
use rumomail_core::Timestamp;
use rumomail_core::labels::{LabelTreeNode, ReservedLabel, build_label_tree};
use rumomail_core::query::{AccountScope, MailboxView};
use rumomail_core::syncpolicy::BackfillPhase;
use rumomail_core::{
    AccountId, ChannelId, LabelId, SharedLabelId, SyncStatus, system_label_display_name,
    system_labels,
};
use std::collections::HashMap;
use std::collections::HashSet;

/// The mailboxes shown for every scope, in order.
pub const MAILBOXES: [(&str, IconName); 7] = [
    (system_labels::INBOX, IconName::Inbox),
    (system_labels::STARRED, IconName::Star),
    (system_labels::DRAFT, IconName::File),
    (system_labels::SENT, IconName::Send),
    (system_labels::ALL_MAIL, IconName::Layers),
    (system_labels::SPAM, IconName::Spam),
    (system_labels::TRASH, IconName::Trash),
];

/// One line of the sidebar.
#[derive(Clone, Debug, PartialEq)]
pub enum SidebarRow {
    /// Section title; not selectable.
    /// A section. While it is folded only the row on screen is listed under
    /// it, and the header takes the keyboard cursor.
    Header { title: SharedString, folded: bool },
    /// **(Round 4)** The Canvas, pinned above the accounts, with its badge
    /// ("3 need you").
    Canvas {
        title: SharedString,
        badge: Option<SharedString>,
        /// The agent is writing.
        running: bool,
    },
    /// "All accounts" or one account.
    Scope {
        scope: AccountScope,
        title: SharedString,
        subtitle: SharedString,
        /// The account's tag colour; `None` for "All accounts".
        color: Option<Hsla>,
        unread: u32,
    },
    /// A system mailbox in the current scope.
    Mailbox {
        id: &'static str,
        icon: IconName,
        title: SharedString,
        count: u32,
    },
    /// A view that is not a label: Snoozed, Scheduled, Outbox, Contacts.
    View {
        view: SideView,
        icon: IconName,
        title: SharedString,
        count: u32,
        /// Something in it failed (the Outbox): the count is drawn in the
        /// danger tone.
        alert: bool,
    },
    /// A channel (`crate::ui::channels`).
    Channel {
        id: ChannelId,
        title: SharedString,
        unread: u32,
        /// `#general`: cannot be deleted.
        fallback: bool,
    },
    /// The other rows of the Channels section.
    ChannelNote(ChannelNote),
    /// A shared label: one name and colour across accounts, one merged
    /// list. Baseline entry; the label-management owner adds the tree,
    /// context menus and the per-account breakdown.
    Shared {
        id: SharedLabelId,
        title: SharedString,
        color: Option<SharedString>,
        unread: u32,
    },
    /// In "All accounts": the sub-header the labels of one account are
    /// grouped under (A19). Activating it collapses or expands the group.
    AccountGroup {
        account: AccountId,
        title: SharedString,
        color: Hsla,
        expanded: bool,
        /// Unread conversations under the group's labels, shown while it is
        /// collapsed.
        unread: u32,
    },
    /// A user label.
    Label {
        account: AccountId,
        id: LabelId,
        title: SharedString,
        color: Option<SharedString>,
        unread: u32,
        /// The owning account's tag, set in the unified view when another
        /// account has a label of the same name.
        account_tag: Option<SharedString>,
        /// Full name (`Projects/Atlas`); `title` is the last segment.
        path: SharedString,
        /// Nesting level, 0 for top-level labels.
        depth: usize,
        /// `Some(expanded)` when the label has nested labels.
        expanded: Option<bool>,
        /// The owning account's name in "All accounts", so the accessible
        /// name says whose label it is (A19); empty otherwise.
        account_name: SharedString,
    },
    /// A parent that exists only as a prefix of other labels' names
    /// (`Projects` when only `Projects/Atlas` is a label). Activating it
    /// expands or collapses it.
    Folder {
        account: AccountId,
        path: SharedString,
        title: SharedString,
        depth: usize,
        expanded: bool,
        unread: u32,
        /// Like [`SidebarRow::Label::account_tag`]: set in the unified view
        /// when another account has a top-level row of the same name.
        account_tag: Option<SharedString>,
        /// Like [`SidebarRow::Label::account_name`].
        account_name: SharedString,
    },
    /// At the end of the Mailboxes section while entries are hidden:
    /// "Show hidden (n)" brings them back into the list (dimmed), "Show
    /// fewer" leaves them out again.
    ShowHidden { count: usize, expanded: bool },
}

impl ChannelNote {
    fn text(&self) -> String {
        match self {
            ChannelNote::SetUp => "Set up channels…".into(),
            ChannelNote::ReadText => "Improve sorting…".into(),
            ChannelNote::New => "New channel…".into(),
            ChannelNote::Paused(reason) => format!("Sorting paused, try again: {reason}"),
        }
    }
}

impl SidebarRow {
    /// What a screen reader says for the row: its name, what kind of entry
    /// it is where the name alone does not tell, and its count.
    pub fn spoken(&self, current: bool) -> SharedString {
        fn counted(mut text: String, count: u32, noun: &str) -> String {
            if count > 0 {
                text.push_str(&format!(", {count} {noun}"));
                text.truncate(text.trim_end().len());
            }
            text
        }
        let text = match self {
            SidebarRow::Header { title, folded } => {
                let state = if *folded { "collapsed" } else { "expanded" };
                format!("{title}, {state}")
            }
            SidebarRow::Canvas {
                title,
                badge,
                running,
            } => {
                let mut text = title.to_string();
                if let Some(badge) = badge {
                    text.push_str(&format!(", {badge}"));
                }
                if *running {
                    text.push_str(", the agent is writing");
                }
                text
            }
            SidebarRow::Scope {
                title,
                subtitle,
                unread,
                ..
            } => {
                let mut text = title.to_string();
                if !subtitle.is_empty() && subtitle != title {
                    text.push_str(&format!(", {subtitle}"));
                }
                counted(text, *unread, "unread")
            }
            SidebarRow::Mailbox { title, count, .. } | SidebarRow::View { title, count, .. } => {
                let mut text = counted(title.to_string(), *count, "");
                if let SidebarRow::View { alert: true, .. } = self {
                    text.push_str(", needs attention");
                }
                text.trim_end().to_owned()
            }
            SidebarRow::Channel { title, unread, .. } => {
                counted(format!("{title}, channel"), *unread, "unread")
            }
            SidebarRow::ChannelNote(note) => note.text(),
            SidebarRow::Shared { title, unread, .. } => {
                counted(format!("{title}, shared label"), *unread, "unread")
            }
            SidebarRow::AccountGroup {
                title,
                expanded,
                unread,
                ..
            } => {
                let text = format!(
                    "{title} labels, {}",
                    if *expanded { "expanded" } else { "collapsed" }
                );
                counted(text, if *expanded { 0 } else { *unread }, "unread")
            }
            SidebarRow::Label {
                path,
                unread,
                account_tag,
                expanded,
                account_name,
                ..
            } => {
                let mut text = format!("{path}, label");
                if !account_name.is_empty() {
                    text.push_str(&format!(", {account_name}"));
                } else if let Some(tag) = account_tag {
                    text.push_str(&format!(", {tag}"));
                }
                match expanded {
                    Some(true) => text.push_str(", expanded"),
                    Some(false) => text.push_str(", collapsed"),
                    None => {}
                }
                counted(text, *unread, "unread")
            }
            SidebarRow::Folder {
                path,
                expanded,
                unread,
                account_tag,
                account_name,
                ..
            } => {
                let mut text = format!("{path}, label group");
                if !account_name.is_empty() {
                    text.push_str(&format!(", {account_name}"));
                } else if let Some(tag) = account_tag {
                    text.push_str(&format!(", {tag}"));
                }
                text.push_str(if *expanded {
                    ", expanded"
                } else {
                    ", collapsed"
                });
                counted(text, *unread, "unread")
            }
            SidebarRow::ShowHidden { count, expanded } => format!(
                "{count} hidden {}, {}",
                if *count == 1 { "item" } else { "items" },
                if *expanded { "shown" } else { "not shown" }
            ),
        };
        if current {
            format!("{text}, current view").into()
        } else {
            text.into()
        }
    }
}

/// A row of the Channels section that is not a channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelNote {
    /// Channels are not set up yet.
    SetUp,
    /// The user agreed only to what RumoMail 0.4.0 sent (first lines).
    ReadText,
    New,
    /// New mail is not being sorted, and why. Activating it tries again.
    Paused(SharedString),
}

/// Rows built beyond the visible ones, above and below.
const LIST_OVERDRAW: f32 = 160.;
/// What an unmeasured row is assumed to measure (the scrollbar's estimate
/// until it has been drawn).
const ROW_HEIGHT_HINT: f32 = 28.;

/// The sidebar's entries that are not labels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SideView {
    /// Conversations hidden until later (`g z`).
    Snoozed,
    /// Conversations waiting for someone else's reply (`g w`, A16).
    Waiting,
    /// Messages held for a later time.
    Scheduled,
    /// Changes that failed or are waiting, and sends in flight.
    Outbox,
    /// Correspondents.
    Contacts,
}

impl SideView {
    pub const ALL: [SideView; 5] = [
        SideView::Snoozed,
        SideView::Waiting,
        SideView::Scheduled,
        SideView::Outbox,
        SideView::Contacts,
    ];

    fn aux(self) -> Option<AuxKind> {
        match self {
            SideView::Snoozed | SideView::Waiting => None,
            SideView::Scheduled => Some(AuxKind::Scheduled),
            SideView::Outbox => Some(AuxKind::Outbox),
            SideView::Contacts => Some(AuxKind::Contacts),
        }
    }

    /// Whether the list query `view` belongs to this entry: Snoozed and
    /// Waiting (any age) are list queries; one person's mail is reached
    /// from Contacts, which stays the current entry while it is shown.
    fn mailbox_view_matches(self, view: &MailboxView) -> bool {
        match self {
            SideView::Snoozed => *view == MailboxView::Reserved(ReservedLabel::Snoozed),
            SideView::Waiting => matches!(view, MailboxView::Waiting { .. }),
            SideView::Contacts => matches!(view, MailboxView::Contact(_)),
            SideView::Scheduled | SideView::Outbox => false,
        }
    }
}

/// How far the download of older mail is (S1), drawn as a thin bar above
/// the status line ([`status`] says everything else).
#[derive(Clone, Debug, PartialEq)]
pub struct SyncFooter {
    /// "Older mail: 1240 of about 8000", empty when no download is running
    /// or paused.
    pub backfill: SharedString,
    /// 0..=1 when the total is known.
    pub fraction: Option<f32>,
    pub paused: bool,
}

/// The backfill progress for the accounts in view; `None` when there is
/// nothing to say (no account has reported a status yet).
pub fn sync_footer<'a>(statuses: impl Iterator<Item = &'a SyncStatus>) -> Option<SyncFooter> {
    let mut accounts = 0usize;
    let (mut running, mut paused) = (false, false);
    let (mut done, mut total, mut total_known) = (0u64, 0u64, true);
    for status in statuses {
        accounts += 1;
        let backfill = &status.backfill;
        match backfill.phase {
            BackfillPhase::Running => running = true,
            BackfillPhase::Paused => paused = true,
            _ => continue,
        }
        done += backfill.threads_synced;
        total += backfill.estimated_total;
        total_known &= backfill.estimated_total > 0;
    }
    if accounts == 0 {
        return None;
    }
    let known = total_known && total > 0;
    let backfill = if running {
        if known {
            format!("Older mail: {} of about {}", done.min(total), total)
        } else {
            format!("Older mail: {done} conversations so far")
        }
    } else if paused {
        format!("Older mail paused at {done}")
    } else {
        String::new()
    };
    Some(SyncFooter {
        backfill: backfill.into(),
        fraction: ((running || paused) && known)
            .then(|| (done as f32 / total as f32).clamp(0., 1.)),
        paused: paused && !running,
    })
}

/// What the sidebar asks the shell for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarEvent {
    /// The Canvas row was chosen.
    OpenCanvas,
    /// A mailbox, view, label or account was chosen: the mail panes.
    ShowMail,
    /// Open the channel dialog.
    Channel(Purpose),
}

impl gpui::EventEmitter<SidebarEvent> for Sidebar {}

/// Whether the canvas stands in place of the list (the shell keeps it).
#[derive(Clone, Copy, Debug, Default)]
pub struct CanvasShown(pub bool);
impl Global for CanvasShown {}

pub fn canvas_shown(cx: &App) -> bool {
    cx.try_global::<CanvasShown>().is_some_and(|shown| shown.0)
}

/// Whether the user hid the sidebar (`cmd-ctrl-s`, A8). The shell leaves the
/// sidebar pane out while this is set (integrator: `visible_panes`) and
/// persists it with the other pane state.
#[derive(Clone, Copy, Debug, Default)]
pub struct SidebarPreference {
    pub hidden: bool,
}
impl Global for SidebarPreference {}

/// Whether the sidebar is hidden by the user's choice.
pub fn sidebar_hidden(cx: &App) -> bool {
    cx.try_global::<SidebarPreference>()
        .is_some_and(|pref| pref.hidden)
}

/// Set the preference (restoring it at start-up).
pub fn set_sidebar_hidden(hidden: bool, cx: &mut App) {
    cx.set_global(SidebarPreference { hidden });
    cx.refresh_windows();
}

/// `cmd-ctrl-s`: show or hide the sidebar (remembered across launches).
pub fn toggle_sidebar(cx: &mut App) {
    let hidden = !sidebar_hidden(cx);
    set_sidebar_hidden(hidden, cx);
    crate::persist::update(cx, |state| state.sidebar_hidden = hidden);
}

impl SidebarRow {
    pub fn is_selectable(&self) -> bool {
        !matches!(self, SidebarRow::Header { folded: false, .. })
    }

    /// Whether choosing it puts a list of mail (or contacts) on screen.
    fn shows_mail(&self) -> bool {
        !matches!(
            self,
            SidebarRow::Header { .. }
                | SidebarRow::Canvas { .. }
                | SidebarRow::ShowHidden { .. }
                | SidebarRow::ChannelNote(_)
                | SidebarRow::AccountGroup { .. }
                | SidebarRow::Folder { .. }
        )
    }

    /// What the row stands for, whatever its counts and position are.
    fn identity(&self) -> Option<RowId> {
        Some(match self {
            SidebarRow::Header { folded: false, .. } => return None,
            SidebarRow::Header { title, .. } => RowId::Section(title.clone()),
            SidebarRow::Canvas { .. } => RowId::Canvas,
            SidebarRow::Scope { scope, .. } => RowId::Scope(*scope),
            SidebarRow::Mailbox { id, .. } => RowId::Mailbox(id),
            SidebarRow::View { view, .. } => RowId::View(*view),
            SidebarRow::Channel { id, .. } => RowId::Channel(*id),
            SidebarRow::ChannelNote(note) => RowId::ChannelNote(match note {
                ChannelNote::SetUp => 0,
                ChannelNote::New => 1,
                ChannelNote::Paused(_) => 2,
                ChannelNote::ReadText => 3,
            }),
            SidebarRow::Shared { id, .. } => RowId::Shared(*id),
            SidebarRow::AccountGroup { account, .. } => RowId::Group(*account),
            SidebarRow::Label { account, id, .. } => RowId::Label(*account, id.clone()),
            SidebarRow::Folder { account, path, .. } => {
                RowId::Folder(*account, path.to_lowercase())
            }
            SidebarRow::ShowHidden { .. } => RowId::ShowHidden,
        })
    }
}

/// Identity of a selectable row: the keyboard cursor follows it when rows
/// are added, removed or recounted around it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowId {
    Section(SharedString),
    Canvas,
    Scope(AccountScope),
    Mailbox(&'static str),
    View(SideView),
    Channel(ChannelId),
    ChannelNote(u8),
    Shared(rumomail_core::SharedLabelId),
    Group(AccountId),
    Label(AccountId, rumomail_core::LabelId),
    Folder(AccountId, String),
    ShowHidden,
}

pub use crate::theme::hex_color as parse_hex_color;

pub struct Sidebar {
    focus_handle: FocusHandle,
    mailbox: Entity<Mailbox>,
    /// The rows, virtualised: only those on screen (and a little
    /// overdraw) are built and laid out, so a mailbox with hundreds of
    /// labels costs what a short one does.
    list: ListState,
    /// The rows the list shows (as of the last render) and, for each, its
    /// index among the selectable rows (headers: unused).
    shown: Vec<SidebarRow>,
    shown_selectable: Vec<usize>,
    /// Whether the sidebar had the keyboard at the last render.
    focused: bool,
    /// Index into the selectable rows.
    cursor: usize,
    /// The row the cursor is on, so it stays there when rows shift.
    cursor_row: Option<RowId>,
    /// The view the cursor last followed: it follows again only when the
    /// list shows something else, not on every mailbox notification.
    followed: Option<rumomail_core::query::ThreadQuery>,
    /// Collapsed parents: (account, lower-cased full label name).
    collapsed: HashSet<(AccountId, String)>,
    /// Outbox counts and the Outbox / Scheduled / Contacts view on screen.
    views: Entity<MailViews>,
    /// The auxiliary view the cursor last followed.
    followed_aux: Option<AuxKind>,
    /// In "All accounts": the accounts whose label groups the user
    /// collapsed (A19). The group of the label on screen stays open.
    collapsed_groups: HashSet<AccountId>,
    /// When each account was last seen up to date (A9).
    last_synced: HashMap<AccountId, Timestamp>,
    /// The per-account status popover is open (A9).
    status_open: bool,
    /// A row's right-click menu, while it is open (A6).
    menu: Option<(Entity<ContextMenu>, Subscription)>,
    /// Hidden entries are listed (dimmed) at their places ("Show hidden").
    show_hidden: bool,
    /// While a row is dragged: its key, and where it would land (the key
    /// of the row under the pointer, after it or before it).
    drag: Option<customize::DragState>,
    /// Rows settling into their new places after a move: their offset
    /// from where they now are, springing to zero. Empty when nothing
    /// moves (no frame is asked for then).
    settle: Vec<(String, crate::ui::components::motion::Animated)>,
    /// How many times [`Render::render`] ran: the shell embeds the sidebar
    /// as a cached view, and the tests check that frames drawn for other
    /// panes do not rebuild it.
    renders: u64,
    /// How many rows the list has built (tests: only those on screen are).
    items_built: u64,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for Sidebar {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Sidebar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mailbox = AppState::mailbox(cx);
        let subscription = cx.observe(&mailbox, |this, _, cx| {
            this.mailbox_changed(cx);
            cx.notify();
        });
        let views = MailViews::global(cx);
        let views_subscription = cx.observe(&views, |this, _, cx| {
            this.mailbox_changed(cx);
            cx.notify();
        });
        // `[sidebar]` changed (here, in Settings or another window): rows
        // came, went or moved.
        let config_subscription = cx.observe_global::<AppState>(|this, cx| this.layout_changed(cx));
        Self {
            focus_handle: cx.focus_handle(),
            mailbox,
            list: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW))
                .with_uniform_item_height(px(ROW_HEIGHT_HINT)),
            shown: Vec::new(),
            shown_selectable: Vec::new(),
            focused: false,
            cursor: 0,
            cursor_row: None,
            followed: None,
            collapsed: HashSet::new(),
            views,
            followed_aux: None,
            collapsed_groups: HashSet::new(),
            last_synced: HashMap::new(),
            status_open: false,
            menu: None,
            show_hidden: false,
            drag: None,
            settle: Vec::new(),
            renders: 0,
            items_built: 0,
            _subscriptions: vec![subscription, views_subscription, config_subscription],
        }
    }

    /// Everything the sidebar shows, top to bottom.
    pub fn rows(&self, cx: &App) -> Vec<SidebarRow> {
        let mailbox = self.mailbox.read(cx);
        let accounts = mailbox.accounts();
        let config = &AppState::get(cx).config.sidebar;
        let mut rows = Vec::new();
        // Hidden entries are counted for "Show hidden" and listed only
        // while it is open.
        let mut hidden = 0usize;
        let mut shown = |key: &str| {
            if layout::is_hidden(config, key) {
                hidden += 1;
                self.show_hidden
            } else {
                true
            }
        };
        if let Some(entry) = crate::ui::canvas::sidebar_entry(cx)
            && shown(layout::CANVAS)
        {
            rows.push(SidebarRow::Canvas {
                title: entry.title,
                badge: entry.badge,
                running: entry.running,
            });
        }
        if accounts.len() > 1 && shown(layout::ALL_ACCOUNTS) {
            rows.push(SidebarRow::Scope {
                scope: AccountScope::All,
                title: "All accounts".into(),
                subtitle: format!("{} accounts", accounts.len()).into(),
                color: None,
                unread: accounts.iter().map(|a| mailbox.inbox_unread(a.id)).sum(),
            });
        }
        for account in accounts {
            if !shown(&layout::account_key(&account.email)) {
                continue;
            }
            rows.push(SidebarRow::Scope {
                scope: AccountScope::One(account.id),
                // The alias when the user set one, else the address.
                title: account.label().to_owned().into(),
                subtitle: account.email.clone().into(),
                color: Some(Theme::get(cx).account_tag(account)),
                unread: mailbox.inbox_unread(account.id),
            });
        }
        let section = |title: &'static str| SidebarRow::Header {
            title: title.into(),
            folded: config.is_folded(title),
        };
        rows.push(section("Mailboxes"));
        // The system mailboxes and the views that are not labels (hidden
        // until later, waiting, held for later, not saved yet, who you
        // write to), in the user's order.
        let views = self.views.read(cx);
        for key in layout::arranged_mailboxes(config) {
            if !shown(&key) {
                continue;
            }
            rows.push(match layout::entry(&key) {
                Some(layout::Entry::Mailbox(id)) => {
                    let (total, unread) = mailbox.label_counts(id);
                    let count = match id {
                        system_labels::INBOX => unread,
                        system_labels::DRAFT => total,
                        _ => 0,
                    };
                    let icon = MAILBOXES
                        .iter()
                        .find(|(m, _)| *m == id)
                        .map_or(IconName::Inbox, |(_, icon)| *icon);
                    SidebarRow::Mailbox {
                        id,
                        icon,
                        title: system_label_display_name(id).unwrap_or(id).into(),
                        count,
                    }
                }
                Some(layout::Entry::View(view)) => {
                    let (title, icon) = layout::view_title(view);
                    let (count, alert) = match view {
                        SideView::Scheduled => (views.scheduled().len() as u32, false),
                        SideView::Outbox => (views.outbox().len() as u32, views.failed_count() > 0),
                        SideView::Snoozed | SideView::Waiting | SideView::Contacts => (0, false),
                    };
                    SidebarRow::View {
                        view,
                        icon,
                        title: title.into(),
                        count,
                        alert,
                    }
                }
                None => continue,
            });
        }
        if hidden > 0 {
            rows.push(SidebarRow::ShowHidden {
                count: hidden,
                expanded: self.show_hidden,
            });
        }
        if AppState::get(cx).config.channels.enabled {
            rows.push(section("Channels"));
            rows.extend(mailbox.channels().iter().map(|c| SidebarRow::Channel {
                id: c.id,
                title: c.name.clone().into(),
                unread: c.threads_unread,
                fallback: c.fallback,
            }));
            let backend = crate::integration::ui::backend(cx);
            if let Some(problem) = backend.and_then(|b| b.channels.problem()) {
                rows.push(SidebarRow::ChannelNote(ChannelNote::Paused(problem.into())));
            }
            if !AppState::get(cx).config.channels.read_text {
                rows.push(SidebarRow::ChannelNote(ChannelNote::ReadText));
            }
            rows.push(SidebarRow::ChannelNote(ChannelNote::New));
        } else if !accounts.is_empty() && !layout::is_hidden(config, layout::CHANNELS) {
            rows.push(section("Channels"));
            rows.push(SidebarRow::ChannelNote(ChannelNote::SetUp));
        }
        let unified = mailbox.scope() == AccountScope::All;
        let mut shared: Vec<SidebarRow> = mailbox
            .shared_labels()
            .iter()
            .filter(|s| s.show_in_sidebar && !s.links.is_empty())
            .map(|s| SidebarRow::Shared {
                id: s.id,
                title: s.name.clone().into(),
                color: s.color.as_ref().map(|c| c.background.clone().into()),
                unread: s.threads_unread,
            })
            .collect();
        if !shared.is_empty() {
            rows.push(section("Shared labels"));
            rows.append(&mut shared);
        }
        let mut labels: Vec<SidebarRow> = Vec::new();
        // A19: in "All accounts" the labels are grouped under one
        // collapsible sub-header per account.
        let grouped = unified && mailbox.accounts_in_scope().count() > 1;
        let current_label_account = match &mailbox.query().view {
            MailboxView::Label(id) => mailbox
                .accounts_in_scope()
                .find(|a| {
                    mailbox
                        .label(a.id, id.as_str())
                        .is_some_and(rumomail_core::labels::is_user_label)
                })
                .map(|a| a.id),
            _ => None,
        };
        for account in mailbox.accounts_in_scope() {
            let visible: Vec<rumomail_core::Label> = mailbox
                .labels(account.id)
                .iter()
                // A12: Snoozed and Muted have their own entries; their
                // reserved labels are never listed as labels.
                .filter(|label| {
                    rumomail_core::labels::is_user_label(label) && label.show_in_sidebar
                })
                // In the unified view a linked label is represented by its
                // shared label above, not once per account.
                .filter(|label| {
                    !(unified
                        && mailbox
                            .shared_label_of(label.account_id, &label.id)
                            .is_some_and(|s| s.show_in_sidebar))
                })
                .cloned()
                .collect();
            let account_name: SharedString = if grouped {
                account.label().to_owned().into()
            } else {
                SharedString::default()
            };
            if grouped {
                if visible.is_empty() {
                    continue;
                }
                let expanded = !self.collapsed_groups.contains(&account.id)
                    || current_label_account == Some(account.id);
                labels.push(SidebarRow::AccountGroup {
                    account: account.id,
                    title: account.label().to_owned().into(),
                    color: Theme::get(cx).account_tag(account),
                    expanded,
                    unread: visible.iter().map(|l| l.threads_unread).sum(),
                });
                if !expanded {
                    continue;
                }
            }
            let tree = build_label_tree(&visible);
            let mut nodes: Vec<&LabelTreeNode> = Vec::new();
            let is_expanded = |node: &LabelTreeNode| {
                !self
                    .collapsed
                    .contains(&(account.id, node.name.to_lowercase()))
            };
            LabelTreeNode::flatten(&tree, &is_expanded, &mut nodes);
            for node in nodes {
                let expanded = is_expanded(node);
                let has_children = !node.children.is_empty();
                labels.push(match &node.label {
                    Some(label) => SidebarRow::Label {
                        account: label.account_id,
                        id: label.id.clone(),
                        title: node.leaf.clone().into(),
                        color: label.effective_color().map(|c| c.background.clone().into()),
                        unread: if has_children && !expanded {
                            node.subtree_unread
                        } else {
                            label.threads_unread
                        },
                        account_tag: None,
                        path: node.name.clone().into(),
                        depth: node.depth,
                        expanded: has_children.then_some(expanded),
                        account_name: account_name.clone(),
                    },
                    None => SidebarRow::Folder {
                        account: account.id,
                        path: node.name.clone().into(),
                        title: node.leaf.clone().into(),
                        depth: node.depth,
                        expanded,
                        unread: if expanded { 0 } else { node.subtree_unread },
                        account_tag: None,
                        account_name: account_name.clone(),
                    },
                });
            }
        }
        if unified && !grouped {
            // Same-named labels of different accounts are told apart by the
            // account's tag.
            let paths: Vec<String> = labels
                .iter()
                .filter_map(|row| match row {
                    SidebarRow::Label { path, depth: 0, .. }
                    | SidebarRow::Folder { path, depth: 0, .. } => Some(path.to_lowercase()),
                    _ => None,
                })
                .collect();
            for row in &mut labels {
                if let SidebarRow::Label {
                    account,
                    path,
                    account_tag,
                    depth: 0,
                    ..
                }
                | SidebarRow::Folder {
                    account,
                    path,
                    account_tag,
                    depth: 0,
                    ..
                } = row
                {
                    let key = path.to_lowercase();
                    if paths.iter().filter(|p| **p == key).count() > 1 {
                        *account_tag = mailbox.account(*account).map(|a| a.tag().to_owned().into());
                    }
                }
            }
        }
        if !labels.is_empty() {
            rows.push(section("Labels"));
            rows.append(&mut labels);
        }
        let mut in_folded = false;
        rows.retain(|row| match row {
            SidebarRow::Header { folded, .. } => {
                in_folded = *folded;
                true
            }
            SidebarRow::ChannelNote(ChannelNote::Paused(_)) => true,
            row => !in_folded || self.is_current(row, cx),
        });
        rows
    }

    fn selectable(&self, cx: &App) -> Vec<SidebarRow> {
        self.rows(cx)
            .into_iter()
            .filter(SidebarRow::is_selectable)
            .collect()
    }

    /// The row under the keyboard cursor.
    pub fn selected_row(&self, cx: &App) -> Option<SidebarRow> {
        self.selectable(cx).into_iter().nth(self.cursor)
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// How many frames rebuilt the sidebar (it is a cached view in the shell).
    pub fn render_count(&self) -> u64 {
        self.renders
    }

    /// How many rows have been built for drawing so far (headers included).
    pub fn items_built(&self) -> u64 {
        self.items_built
    }

    pub fn is_current(&self, row: &SidebarRow, cx: &App) -> bool {
        let mailbox = self.mailbox.read(cx);
        // While the list pane shows the Outbox, Scheduled or Contacts, no
        // mailbox is "where you are".
        let aux = self.views.read(cx).kind();
        let canvas = canvas_shown(cx);
        match row {
            SidebarRow::Header { .. }
            | SidebarRow::ShowHidden { .. }
            | SidebarRow::ChannelNote(_) => false,
            SidebarRow::Canvas { .. } => canvas,
            // While the canvas is open, no mailbox or account is "where you
            // are".
            _ if canvas => false,
            SidebarRow::Scope { scope, .. } => *scope == mailbox.scope(),
            SidebarRow::View { view, .. } => match view.aux() {
                Some(kind) if aux.is_some() => aux == Some(kind),
                _ => aux.is_none() && view.mailbox_view_matches(&mailbox.query().view),
            },
            _ if aux.is_some() => false,
            SidebarRow::Mailbox { id, .. } => mailbox.current_label_id() == Some(id),
            SidebarRow::Label { id, .. } => mailbox.current_label_id() == Some(id.as_str()),
            SidebarRow::Folder { .. } | SidebarRow::AccountGroup { .. } => false,
            SidebarRow::Channel { id, .. } => mailbox.query().view == MailboxView::Channel(*id),
            SidebarRow::Shared { id, .. } => mailbox.query().view == MailboxView::SharedLabel(*id),
        }
    }

    /// The mailbox notified (sync progress, counts, labels, a new view...).
    /// The cursor jumps to the view the list shows only when that view
    /// changed (so `tab` into the sidebar starts in a sensible place);
    /// otherwise it stays on the row the user put it on, also when rows
    /// were added or removed around it.
    fn mailbox_changed(&mut self, cx: &mut Context<Self>) {
        // A9: remember when each account was last seen up to date.
        let now = Timestamp::now();
        {
            let mailbox = self.mailbox.read(cx);
            for account in mailbox.accounts() {
                if mailbox
                    .sync_status(account.id)
                    .is_some_and(|s| s.phase == rumomail_core::SyncPhase::Idle && s.error.is_none())
                {
                    self.last_synced.insert(account.id, now);
                }
            }
        }
        let query = self.mailbox.read(cx).query().clone();
        let rows = self.selectable(cx);
        let aux = self.views.read(cx).kind();
        let aux_changed = aux != self.followed_aux;
        self.followed_aux = aux;
        if self.followed.as_ref() != Some(&query) || self.cursor_row.is_none() || aux_changed {
            let current = rows.iter().position(|row| {
                !matches!(row, SidebarRow::Scope { .. }) && self.is_current(row, cx)
            });
            if let Some(ix) = current {
                // The row may not exist yet (labels still loading): try
                // again at the next notification.
                self.followed = Some(query);
                self.set_cursor(ix, &rows);
                return;
            }
        }
        let kept = self.cursor_row.as_ref().and_then(|id| {
            rows.iter()
                .position(|row| row.identity().as_ref() == Some(id))
        });
        match kept {
            Some(ix) => self.cursor = ix,
            // The row went away (label deleted, parent collapsed).
            None => self.set_cursor(self.cursor.min(rows.len().saturating_sub(1)), &rows),
        }
    }

    fn set_cursor(&mut self, to: usize, rows: &[SidebarRow]) {
        self.cursor = to;
        self.cursor_row = rows.get(to).and_then(SidebarRow::identity);
    }

    /// Bring the list in line with `rows`: the run of rows whose identity
    /// changed (a label added or deleted, a parent opened or closed) is
    /// spliced, so the list keeps its scroll position and the measured
    /// heights of the rest. Counts and highlights need nothing: the rows on
    /// screen are rebuilt from `shown` every time the sidebar renders.
    fn sync_list(&mut self, rows: Vec<SidebarRow>) {
        #[derive(PartialEq)]
        enum Key<'a> {
            Header(&'a SharedString),
            Row(Option<RowId>),
        }
        fn key(row: &SidebarRow) -> Key<'_> {
            match row {
                SidebarRow::Header { title, .. } => Key::Header(title),
                other => Key::Row(other.identity()),
            }
        }
        let old = &self.shown;
        let prefix = old
            .iter()
            .zip(&rows)
            .take_while(|(a, b)| key(a) == key(b))
            .count();
        let room = old.len().min(rows.len()) - prefix;
        let suffix = old
            .iter()
            .rev()
            .zip(rows.iter().rev())
            .take(room)
            .take_while(|(a, b)| key(a) == key(b))
            .count();
        if prefix + suffix != old.len() || prefix + suffix != rows.len() {
            // A row that appears above the top while the list is scrolled
            // all the way up (the Canvas row, installed once the engine is
            // ready) is shown, not slipped in above the fold: the splice
            // alone would keep the old first row at the top.
            let top = self.list.logical_scroll_top();
            let at_top = top.item_ix == 0 && top.offset_in_item <= px(0.);
            self.list
                .splice(prefix..old.len() - suffix, rows.len() - prefix - suffix);
            if at_top {
                self.list.scroll_to(ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                });
            }
        }
        let mut selectable = 0;
        self.shown_selectable = rows
            .iter()
            .map(|row| {
                let ix = selectable;
                if row.is_selectable() {
                    selectable += 1;
                }
                ix
            })
            .collect();
        self.shown = rows;
    }

    fn move_cursor(&mut self, to: usize, cx: &mut Context<Self>) {
        let rows = self.selectable(cx);
        if rows.is_empty() {
            return;
        }
        self.set_cursor(to.min(rows.len() - 1), &rows);
        self.reveal_cursor(cx);
        cx.notify();
    }

    /// Scroll just enough for the cursor row to be on screen.
    fn reveal_cursor(&mut self, cx: &App) {
        if self.cursor == 0 {
            // All the way up, padding included.
            self.list.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
            return;
        }
        let Some(id) = self.cursor_row.clone() else {
            return;
        };
        // The list's items are the rows as they are now.
        self.sync_list(self.rows(cx));
        let item = self
            .shown
            .iter()
            .position(|row| row.identity().as_ref() == Some(&id));
        if let Some(item) = item {
            self.list.scroll_to_reveal_item(item);
        }
    }

    /// How far the rows are scrolled, in pixels from the top.
    pub fn scroll_top(&self) -> f32 {
        -f32::from(self.list.scroll_px_offset_for_scrollbar().y)
    }

    /// Show what the row stands for.
    pub fn activate(&mut self, row: &SidebarRow, cx: &mut Context<Self>) {
        match row {
            SidebarRow::Canvas { .. } => {
                cx.emit(SidebarEvent::OpenCanvas);
                return;
            }
            SidebarRow::Header { folded, .. } => {
                self.set_expanded(row, *folded, cx);
                return;
            }
            SidebarRow::ShowHidden { .. } => {
                self.set_show_hidden(!self.show_hidden, cx);
                return;
            }
            SidebarRow::ChannelNote(note) => {
                match note {
                    ChannelNote::SetUp | ChannelNote::ReadText => {
                        cx.emit(SidebarEvent::Channel(Purpose::SetUp))
                    }
                    ChannelNote::New => cx.emit(SidebarEvent::Channel(Purpose::New)),
                    ChannelNote::Paused(_) => {
                        if let Some(backend) = crate::integration::ui::backend(cx) {
                            backend.channels.retry();
                        }
                    }
                }
                return;
            }
            SidebarRow::Folder { .. } | SidebarRow::AccountGroup { .. } => {}
            _ => cx.emit(SidebarEvent::ShowMail),
        }
        if let SidebarRow::Folder { expanded, .. }
        | SidebarRow::AccountGroup { expanded, .. }
        | SidebarRow::Header {
            folded: expanded, ..
        } = row
        {
            self.set_expanded(row, !expanded, cx);
            return;
        }
        match row {
            SidebarRow::View { view, .. } => {
                match view.aux() {
                    Some(kind) => MailViews::show(kind, cx),
                    None => crate::ui::thread_list::go_to_view(
                        &self.mailbox,
                        match view {
                            SideView::Waiting => MailboxView::waiting(),
                            _ => MailboxView::Reserved(ReservedLabel::Snoozed),
                        },
                        cx,
                    ),
                }
                return;
            }
            // Another account keeps the view; anything else is a mailbox,
            // also when it is the one the query already names.
            SidebarRow::Scope { .. } => {}
            _ => MailViews::leave(cx),
        }
        self.mailbox.update(cx, |mailbox, cx| match row {
            SidebarRow::Header { .. }
            | SidebarRow::Canvas { .. }
            | SidebarRow::ShowHidden { .. }
            | SidebarRow::Folder { .. }
            | SidebarRow::AccountGroup { .. }
            | SidebarRow::ChannelNote(_)
            | SidebarRow::View { .. } => {}
            SidebarRow::Channel { id, .. } => mailbox.go_to_channel(*id, cx),
            SidebarRow::Scope { scope, .. } => mailbox.set_scope(*scope, cx),
            SidebarRow::Mailbox { id, .. } => mailbox.go_to_label(id, cx),
            SidebarRow::Shared { id, .. } => mailbox.go_to_shared_label(*id, cx),
            SidebarRow::Label { account, id, .. } => {
                // A user label belongs to one account; keep the unified scope
                // only if that is where we are.
                let scope = match mailbox.scope() {
                    AccountScope::All => AccountScope::All,
                    AccountScope::One(_) => AccountScope::One(*account),
                };
                mailbox.set_query(
                    rumomail_core::query::ThreadQuery::new(scope, MailboxView::Label(id.clone())),
                    cx,
                );
            }
        });
    }

    /// Expand or collapse a parent row; returns whether anything changed.
    pub fn set_expanded(&mut self, row: &SidebarRow, expand: bool, cx: &mut Context<Self>) -> bool {
        if let SidebarRow::Header { title, folded } = row {
            if *folded != expand {
                return false;
            }
            let title = title.clone();
            crate::ui::settings::prefs::update_config(cx, |c| {
                c.sidebar.set_folded(&title, !expand);
            });
            cx.notify();
            return true;
        }
        if let SidebarRow::AccountGroup {
            account, expanded, ..
        } = row
        {
            if *expanded == expand {
                return false;
            }
            if expand {
                self.collapsed_groups.remove(account);
            } else {
                self.collapsed_groups.insert(*account);
            }
            cx.notify();
            return true;
        }
        let (account, path, expanded) = match row {
            SidebarRow::Label {
                account,
                path,
                expanded: Some(expanded),
                ..
            } => (*account, path, *expanded),
            SidebarRow::Folder {
                account,
                path,
                expanded,
                ..
            } => (*account, path, *expanded),
            _ => return false,
        };
        if expanded == expand {
            return false;
        }
        let key = (account, path.to_lowercase());
        if expand {
            self.collapsed.remove(&key);
        } else {
            self.collapsed.insert(key);
        }
        cx.notify();
        true
    }

    fn expand_item(&mut self, _: &ExpandItem, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(row) = self.selected_row(cx) {
            self.set_expanded(&row, true, cx);
        }
    }

    /// Collapse the parent under the cursor; on a child (or an already
    /// collapsed parent) move the cursor to its parent instead.
    fn collapse_item(&mut self, _: &CollapseItem, _: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.selected_row(cx) else {
            return;
        };
        if self.set_expanded(&row, false, cx) {
            return;
        }
        let (account, depth) = match &row {
            SidebarRow::Label { account, depth, .. }
            | SidebarRow::Folder { account, depth, .. } => (*account, *depth),
            _ => return self.fold_section_of(&row, cx),
        };
        let rows = self.selectable(cx);
        if depth == 0 {
            // In a group (A19): `left` on a top-level label goes to the
            // account's sub-header.
            let group = rows[..self.cursor.min(rows.len())].iter().rposition(
                |r| matches!(r, SidebarRow::AccountGroup { account: a, .. } if *a == account),
            );
            match group {
                Some(group) => self.move_cursor(group, cx),
                None => self.fold_section_of(&row, cx),
            }
            return;
        }
        let parent = rows[..self.cursor.min(rows.len())].iter().rposition(|r| {
            matches!(r,
                SidebarRow::Label { account: a, depth: d, .. }
                | SidebarRow::Folder { account: a, depth: d, .. }
                if *a == account && *d + 1 == depth)
        });
        if let Some(parent) = parent {
            self.move_cursor(parent, cx);
        }
    }

    /// `left` where there is nothing else to collapse: fold the section
    /// `row` is in, and go to its header.
    fn fold_section_of(&mut self, row: &SidebarRow, cx: &mut Context<Self>) {
        let id = row.identity();
        let mut rows = self.rows(cx);
        let at = rows.iter().position(|r| r.identity() == id);
        rows.truncate(at.unwrap_or(0));
        let header = rows
            .into_iter()
            .rfind(|r| matches!(r, SidebarRow::Header { .. }));
        let Some(header) = header else {
            return;
        };
        self.set_expanded(&header, false, cx);
        let SidebarRow::Header { title, .. } = header else {
            return;
        };
        let target = Some(RowId::Section(title));
        if let Some(ix) = self
            .selectable(cx)
            .iter()
            .position(|r| r.identity() == target)
        {
            self.move_cursor(ix, cx);
        }
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.move_cursor(self.cursor.saturating_add(1), cx);
    }
    fn select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.move_cursor(self.cursor.saturating_sub(1), cx);
    }
    fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.move_cursor(0, cx);
    }
    fn select_last(&mut self, _: &SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        self.move_cursor(usize::MAX, cx);
    }
    /// `alt-up` / `alt-down`: move the entry under the cursor (it stays
    /// under the cursor).
    fn move_item(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(row) = self.selected_row(cx)
            && let Some(key) = self.row_key(&row, cx)
            && self.move_by(&key, delta, cx)
        {
            self.reveal_cursor(cx);
        }
    }
    fn move_item_up(&mut self, _: &MoveItemUp, _: &mut Window, cx: &mut Context<Self>) {
        self.move_item(-1, cx);
    }
    fn move_item_down(&mut self, _: &MoveItemDown, _: &mut Window, cx: &mut Context<Self>) {
        self.move_item(1, cx);
    }
    /// `shift-f10`: the cursor row's menu, under the row.
    fn show_context_menu(
        &mut self,
        _: &ShowContextMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.selected_row(cx) else {
            return;
        };
        let id = row.identity();
        let item = self.shown.iter().position(|r| r.identity() == id);
        let position = item
            .and_then(|item| self.list.bounds_for_item(item))
            .map(|bounds| gpui::point(bounds.left() + px(24.), bounds.bottom()))
            .unwrap_or_else(|| self.list.viewport_bounds().origin);
        self.open_row_menu(&row, position, window, cx);
    }
    fn open_selected(&mut self, _: &OpenSelected, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(row) = self.selected_row(cx) {
            self.activate(&row, cx);
        }
    }

    /// Row `ix` of the list: a section header or a selectable row.
    fn render_item(&mut self, ix: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        self.items_built += 1;
        let Some(row) = self.shown.get(ix).cloned() else {
            return div().into_any_element();
        };
        if let SidebarRow::Header { title, folded } = &row {
            return self.render_header(ix, &row, title.clone(), *folded, cx);
        }
        let selectable_ix = self.shown_selectable.get(ix).copied().unwrap_or(0);
        let focused = self.focused;
        let element = self.render_row(row.clone(), selectable_ix, focused, cx);
        div()
            .px(space::S2)
            .child(self.decorate(&row, element, selectable_ix, cx))
            .into_any_element()
    }

    fn render_header(
        &self,
        ix: usize,
        row: &SidebarRow,
        title: SharedString,
        folded: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::get(cx).clone();
        let selectable_ix = self.shown_selectable.get(ix).copied().unwrap_or(0);
        let on_cursor = folded && self.focused && selectable_ix == self.cursor;
        let has_menu = !self.menu_entries(row, cx).is_empty();
        let (toggled, for_menu, for_cog) = (row.clone(), row.clone(), row.clone());
        div()
            .w_full()
            .px(space::S2)
            .pt(space::S3)
            .flex()
            .items_center()
            .child(
                div()
                    .a11y_heading(("sidebar-header", ix), 2, title.clone())
                    .aria_expanded(!folded)
                    .debug_selector({
                        let title = title.to_lowercase();
                        move || format!("sidebar-section-{title}")
                    })
                    .flex()
                    .items_center()
                    .gap(space::S1)
                    .flex_1()
                    .min_w_0()
                    .h(px(24.))
                    .pl(space::S3)
                    .rounded(radius::MD)
                    .when(on_cursor, |el| el.bg(theme.selection))
                    .cursor_pointer()
                    .text_size(text::XS)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_faint)
                    .hover(|el| el.text_color(theme.text_muted))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_expanded(&toggled, folded, cx);
                    }))
                    .when(has_menu, |el| {
                        el.on_mouse_down(
                            gpui::MouseButton::Right,
                            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                this.open_row_menu(&for_menu, event.position, window, cx);
                            }),
                        )
                    })
                    .child(title.to_uppercase())
                    .child(
                        Icon::new(if folded {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size(px(12.))
                        .color(theme.text_faint),
                    ),
            )
            // Beside the heading, not in it: assistive technology presses the
            // outermost control.
            .when(has_menu, |el| {
                el.child(
                    div().pr(space::S1).child(
                        IconButton::new(("sidebar-section-settings", ix), IconName::Gear)
                            .small()
                            .label("Channel settings")
                            .tooltip("Channel settings", None)
                            .on_click(cx.listener(
                                move |this, event: &gpui::ClickEvent, window, cx| {
                                    this.open_row_menu(&for_cog, event.position(), window, cx);
                                },
                            )),
                    ),
                )
            })
            .into_any_element()
    }

    /// The badge name and key of an "All accounts" or account row:
    /// `cmd-1`, then `cmd-2`… in the accounts' order (`SwitchAccount`).
    fn scope_keys(&self, scope: AccountScope, cx: &App) -> Option<(SharedString, String)> {
        match scope {
            AccountScope::All => crate::keymap::display_keys_for(gpui::Action::name(
                &crate::keymap::SwitchToAllAccounts,
            ))
            .map(|keys| ("sidebar-all-accounts".into(), keys)),
            AccountScope::One(id) => {
                let index = self
                    .mailbox
                    .read(cx)
                    .accounts()
                    .iter()
                    .position(|a| a.id == id)?;
                crate::keymap::switch_account_keys(index)
                    .map(|keys| (format!("sidebar-account-{}", index + 1).into(), keys))
            }
        }
    }

    fn render_row(
        &self,
        row: SidebarRow,
        selectable_ix: usize,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::get(cx).clone();
        let current = self.is_current(&row, cx);
        let row_for_toggle = row.clone();
        let on_cursor = focused && selectable_ix == self.cursor;
        let label_color = if current {
            theme.text
        } else {
            theme.text_muted
        };
        let weight = if current {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        };
        let base = ListRow::new(("sidebar-row", selectable_ix))
            .selected(current || on_cursor)
            .pane_focused(on_cursor)
            .label(row.spoken(current))
            .active(on_cursor)
            .on_click(cx.listener({
                let row = row.clone();
                move |this, _, window, cx| {
                    this.cursor = selectable_ix;
                    this.cursor_row = row.identity();
                    window.focus(&this.focus_handle, cx);
                    // A second click on the channel on screen lifts it.
                    if matches!(row, SidebarRow::Channel { .. }) && this.is_current(&row, cx) {
                        this.mailbox.update(cx, |mailbox, cx| {
                            mailbox.go_to_label(system_labels::ALL_MAIL, cx)
                        });
                    } else {
                        this.activate(&row, cx);
                    }
                    // Next come the keys for the mail this shows: `j`, `e`,
                    // `r`. (Opened from the keyboard, the sidebar keeps it.)
                    if row.shows_mail() {
                        window.dispatch_action(Box::new(crate::keymap::BackToList), cx);
                    }
                }
            }));
        match row {
            SidebarRow::Header { .. } => div().into_any_element(),
            SidebarRow::Canvas { title, badge, .. } => base
                .leading(crate::ui::canvas::sidebar_icon(current, cx))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(weight)
                        .text_color(label_color)
                        .child(title),
                )
                .when_some(badge, |row, badge| {
                    row.trailing(Badge::new(badge).tone(if current {
                        BadgeTone::Accent
                    } else {
                        BadgeTone::Neutral
                    }))
                })
                .into_any_element(),
            SidebarRow::Scope {
                title,
                color,
                unread,
                scope,
                ..
            } => base
                .leading(match color {
                    // The account's colour is its identity everywhere
                    // (row stripes, tags): no picture here.
                    Some(color) => Avatar::new(title.clone())
                        .size(px(18.))
                        .color(color)
                        .into_any_element(),
                    None => Icon::new(IconName::Mail)
                        .color(theme.text_muted)
                        .into_any_element(),
                })
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(weight)
                        .text_color(label_color)
                        .child(title),
                )
                // Holding ⌘: `⌘1` by "All accounts", `⌘2`… by the accounts,
                // in one column over the unread counts.
                .trailing(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .justify_end()
                        .min_w(px(28.))
                        .h(px(20.))
                        .when(unread > 0 && scope != AccountScope::All, |el| {
                            el.child(Badge::count(unread))
                        })
                        .children(
                            self.scope_keys(scope, cx).map(|(id, keys)| {
                                ShortcutBadge::new(id, keys, Placement::Trailing)
                            }),
                        ),
                )
                .into_any_element(),
            SidebarRow::Mailbox {
                icon, title, count, ..
            } => base
                .leading(Icon::new(icon).color(if current {
                    theme.accent
                } else {
                    theme.text_muted
                }))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(weight)
                        .text_color(label_color)
                        .child(title),
                )
                .when(count > 0, |row| {
                    row.trailing(Badge::count(count).tone(if current {
                        BadgeTone::Accent
                    } else {
                        BadgeTone::Neutral
                    }))
                })
                .into_any_element(),
            SidebarRow::View {
                icon,
                title,
                count,
                alert,
                ..
            } => base
                .leading(Icon::new(icon).color(if alert {
                    theme.danger
                } else if current {
                    theme.accent
                } else {
                    theme.text_muted
                }))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(weight)
                        .text_color(label_color)
                        .child(title),
                )
                .when(count > 0, |row| {
                    row.trailing(Badge::count(count).tone(if alert {
                        BadgeTone::Danger
                    } else if current {
                        BadgeTone::Accent
                    } else {
                        BadgeTone::Neutral
                    }))
                })
                .into_any_element(),
            SidebarRow::Channel { title, unread, .. } => base
                .leading(Icon::new(IconName::Hash).color(if current {
                    theme.accent
                } else {
                    theme.text_muted
                }))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(weight)
                        .text_color(label_color)
                        .child(title),
                )
                .when(unread > 0, |row| row.trailing(Badge::count(unread)))
                .into_any_element(),
            SidebarRow::ChannelNote(note) => {
                let paused = matches!(note, ChannelNote::Paused(_));
                let icon = match note {
                    ChannelNote::SetUp => IconName::Hash,
                    ChannelNote::ReadText => IconName::Sparkles,
                    ChannelNote::New => IconName::Plus,
                    ChannelNote::Paused(_) => IconName::Warning,
                };
                let reason: Option<SharedString> = match &note {
                    ChannelNote::Paused(reason) => Some(reason.clone()),
                    _ => None,
                };
                let text = match note {
                    ChannelNote::Paused(_) => "Sorting paused. Try again".to_owned(),
                    other => other.text(),
                };
                let row = base
                    .leading(Icon::new(icon).color(if paused {
                        theme.danger
                    } else {
                        theme.text_faint
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(text::SM)
                            .text_color(theme.text_muted)
                            .child(text),
                    );
                match reason {
                    Some(reason) => div()
                        .id(("channel-note", selectable_ix))
                        .tooltip(crate::ui::components::tooltip::text(reason, None))
                        .child(row)
                        .into_any_element(),
                    None => row.into_any_element(),
                }
            }
            SidebarRow::Shared {
                title,
                color,
                unread,
                ..
            } => base
                .leading(
                    Icon::new(IconName::Layers).color(
                        color
                            .as_deref()
                            .and_then(parse_hex_color)
                            .unwrap_or(theme.text_muted),
                    ),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(weight)
                        .text_color(label_color)
                        .child(title),
                )
                .when(unread > 0, |row| row.trailing(Badge::count(unread)))
                .into_any_element(),
            SidebarRow::AccountGroup {
                title,
                color,
                expanded,
                unread,
                ..
            } => base
                .leading(
                    div()
                        .flex()
                        .items_center()
                        .child(self.chevron(&row_for_toggle, Some(expanded), selectable_ix, cx))
                        .child(
                            div()
                                .size(px(16.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(div().size(px(8.)).rounded(px(2.)).bg(color)),
                        ),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(text::SM)
                        .font_weight(FontWeight::MEDIUM)
                        // A17: the account's colour as readable text.
                        .text_color(crate::ui::a11y::account_text_color(color, &theme))
                        .child(title),
                )
                .when(!expanded && unread > 0, |row| {
                    row.trailing(Badge::count(unread))
                })
                .into_any_element(),
            SidebarRow::Label {
                title,
                color,
                unread,
                account_tag,
                depth,
                expanded,
                ..
            } => {
                let dot = color
                    .as_deref()
                    .and_then(parse_hex_color)
                    .unwrap_or(theme.text_faint);
                let row = base
                    .leading(
                        div()
                            .flex()
                            .items_center()
                            .pl(px(12. * depth as f32))
                            .child(self.chevron(&row_for_toggle, expanded, selectable_ix, cx))
                            .child(
                                div()
                                    .size(px(16.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(div().size(px(8.)).rounded_full().bg(dot)),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(weight)
                            .text_color(label_color)
                            .child(title),
                    )
                    .when_some(account_tag, |row, tag| {
                        row.child(
                            div()
                                .flex_none()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(tag),
                        )
                    })
                    .when(unread > 0, |row| row.trailing(Badge::count(unread)))
                    .into_any_element();
                // A6: a right click opens the label's menu (see
                // `customize::decorate`).
                row
            }
            SidebarRow::Folder {
                title,
                depth,
                expanded,
                unread,
                account_tag,
                ..
            } => base
                .leading(
                    div()
                        .flex()
                        .items_center()
                        .pl(px(12. * depth as f32))
                        .child(self.chevron(&row_for_toggle, Some(expanded), selectable_ix, cx))
                        .child(div().size(px(16.))),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.text_muted)
                        .child(title),
                )
                .when_some(account_tag, |row, tag| {
                    row.child(
                        div()
                            .flex_none()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(tag),
                    )
                })
                .when(unread > 0, |row| row.trailing(Badge::count(unread)))
                .into_any_element(),
            SidebarRow::ShowHidden { count, expanded } => base
                .leading(
                    div()
                        .size(px(16.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(px(11.))
                            .color(theme.text_faint),
                        ),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(text::SM)
                        .text_color(theme.text_faint)
                        .child(if expanded {
                            "Show fewer".to_owned()
                        } else {
                            format!("Show hidden ({count})")
                        }),
                )
                .into_any_element(),
        }
    }

    /// The disclosure triangle of a parent row (an empty slot of the same
    /// width for leaves, so labels line up).
    fn chevron(
        &self,
        row: &SidebarRow,
        expanded: Option<bool>,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::get(cx).clone();
        let slot = div()
            .id(("sidebar-chevron", ix))
            .w(px(14.))
            .h(px(16.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(crate::theme::radius::SM);
        match expanded {
            None => slot.into_any_element(),
            Some(expanded) => {
                let row = row.clone();
                let hover = theme.surface_active;
                slot.cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(px(11.))
                        .color(theme.text_muted),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.set_expanded(&row, !expanded, cx);
                    }))
                    .into_any_element()
            }
        }
    }
}

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        self.advance_motion(window, cx);
        let theme = Theme::get(cx).clone();
        self.focused = self.focus_handle.contains_focused(window, cx);
        self.sync_list(self.rows(cx));
        let frame = div()
            .id("sidebar")
            .role(Role::ListBox)
            .aria_label("Mailboxes")
            .key_context(format!("{} {}", context::MAIL_NAV, context::SIDEBAR).as_str())
            .track_focus(&self.focus_handle);
        views::navigation(frame, &self.mailbox)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::open_selected))
            .on_action(cx.listener(Self::expand_item))
            .on_action(cx.listener(Self::collapse_item))
            .on_action(cx.listener(Self::move_item_up))
            .on_action(cx.listener(Self::move_item_down))
            .on_action(cx.listener(Self::show_context_menu))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.sidebar)
            .text_size(text::BASE)
            // Only the rows on screen are built (see `Sidebar::list`).
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        list(
                            self.list.clone(),
                            cx.processor(|this, ix: usize, _window, cx| this.render_item(ix, cx)),
                        )
                        .py(space::S2)
                        .size_full(),
                    )
                    .child(scroll::list_scrollbar(&self.list, cx)),
            )
            .children(
                self.footer(cx)
                    .filter(|f| !f.backfill.is_empty())
                    .map(|footer| {
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .gap(space::S1)
                            .px(space::S5)
                            .pt(space::S2)
                            .border_t_1()
                            .border_color(theme.border)
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(div().truncate().child(footer.backfill.clone()))
                            .when_some(footer.fraction, |el, fraction| {
                                el.child(
                                    div()
                                        .h(px(2.))
                                        .w_full()
                                        .rounded_full()
                                        .bg(theme.border)
                                        .child(
                                            div()
                                                .h_full()
                                                .w(gpui::relative(fraction))
                                                .rounded_full()
                                                .bg(if footer.paused {
                                                    theme.text_faint
                                                } else {
                                                    theme.accent
                                                }),
                                        ),
                                )
                            })
                    }),
            )
            .child(self.render_status(&theme, window, cx))
            .children(self.menu.as_ref().map(|(menu, _)| menu.clone()))
    }
}

/// Mark every unread conversation under a label read (the label's menu).
/// The conversations are read off the UI thread.
pub fn mark_label_read(
    mailbox: &Entity<Mailbox>,
    account: AccountId,
    label: rumomail_core::LabelId,
    cx: &mut App,
) {
    mark_read_in(
        mailbox,
        AccountScope::One(account),
        MailboxView::Label(label),
        cx,
    );
}

/// Mark every unread conversation under a label read in `scope` (a
/// mailbox's menu marks the Inbox of every account in view).
pub fn mark_read_in(
    mailbox: &Entity<Mailbox>,
    scope: AccountScope,
    view: MailboxView,
    cx: &mut App,
) {
    let store = AppState::store(cx);
    let mailbox = mailbox.downgrade();
    cx.spawn(async move |cx| {
        let threads = cx
            .background_spawn(async move {
                let query = rumomail_core::query::ThreadQuery::new(scope, view);
                store
                    .list_threads(&query, &rumomail_core::query::PageRequest::top(5_000))
                    .map(|page| {
                        page.threads
                            .into_iter()
                            .filter(|t| t.unread)
                            .map(|t| t.key)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
            .await;
        if threads.is_empty() {
            return;
        }
        mailbox
            .update(cx, |mailbox, cx| {
                mailbox.dispatch(
                    rumomail_core::mutation::MailAction::SetRead {
                        threads,
                        read: true,
                    },
                    cx,
                );
            })
            .ok();
    })
    .detach();
}

impl Sidebar {
    /// A6: Rename…, Colour…, Mark All as Read and Delete… for a label.
    pub fn open_label_menu(
        &mut self,
        row: &SidebarRow,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SidebarRow::Label {
            account,
            id,
            unread,
            ..
        } = row
        else {
            return;
        };
        let (account, id, unread) = (*account, id.clone(), *unread);
        let settings = |row: fn(rumomail_core::LabelId) -> crate::ui::settings::rows::RowId,
                        activate: bool| {
            let id = id.clone();
            move |_: &mut Window, cx: &mut App| {
                crate::ui::settings::open_label_settings(
                    account,
                    row(id.clone()),
                    id.clone(),
                    activate,
                    cx,
                );
            }
        };
        let mailbox = self.mailbox.clone();
        let read_id = id.clone();
        let hide_id = id.clone();
        let title = match row {
            SidebarRow::Label { title, .. } => title.clone(),
            _ => SharedString::default(),
        };
        let menu = ContextMenu::build(position, window, cx, move |menu| {
            menu.item(
                MenuItem::new("Rename…")
                    .icon(IconName::Tag)
                    .on_select(settings(crate::ui::settings::rows::RowId::LabelName, true)),
            )
            .item(
                MenuItem::new("Colour…")
                    .icon(IconName::Dot)
                    .on_select(settings(
                        crate::ui::settings::rows::RowId::LabelColor,
                        false,
                    )),
            )
            .separator()
            .item(
                MenuItem::new("Mark All as Read")
                    .icon(IconName::MailOpen)
                    .disabled(unread == 0)
                    .on_select(move |_, cx| {
                        mark_label_read(&mailbox, account, read_id.clone(), cx)
                    }),
            )
            .separator()
            .item(
                MenuItem::new(format!("Hide \"{title}\""))
                    .on_select(move |_, cx| customize::hide_label(account, hide_id.clone(), cx)),
            )
            .item(
                MenuItem::new(customize::CUSTOMISE)
                    .icon(IconName::Sidebar)
                    .action(Box::new(crate::keymap::CustomizeSidebar)),
            )
            .separator()
            .item(
                MenuItem::new("Delete Label…")
                    .icon(IconName::Trash)
                    .danger()
                    .on_select(settings(
                        crate::ui::settings::rows::RowId::LabelDelete,
                        true,
                    )),
            )
        });
        self.set_menu(menu, cx);
    }

    /// Keep `menu` while it is open.
    fn set_menu(&mut self, menu: Entity<ContextMenu>, cx: &mut Context<Self>) {
        let subscription = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.menu = None;
            cx.notify();
        });
        self.menu = Some((menu, subscription));
        cx.notify();
    }

    /// The open right-click menu, whichever row it was opened on (tests).
    pub fn label_menu(&self) -> Option<&Entity<ContextMenu>> {
        self.menu.as_ref().map(|(menu, _)| menu)
    }

    /// The open right-click menu (tests).
    pub fn context_menu(&self) -> Option<&Entity<ContextMenu>> {
        self.label_menu()
    }

    /// A9: the one status line and, when it is open, the per-account
    /// popover.
    fn render_status(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        // Holding ⌘: the ⌘R badge takes the place of the key at the end.
        let hints = crate::ui::components::shortcut_hints::visible(window, cx);
        let line = self.status_line(cx);
        let dot = match line.tone {
            status::Tone::Failure => theme.danger,
            status::Tone::Attention => theme.warning,
            status::Tone::Busy => theme.accent,
            status::Tone::Calm => theme.success,
            status::Tone::Quiet => theme.text_faint,
        };
        let text_color = match line.tone {
            status::Tone::Failure => theme.danger,
            _ => theme.text_muted,
        };
        let open = self.status_open;
        let details = if open {
            self.status_details(cx)
        } else {
            Vec::new()
        };
        let popover = open.then(|| {
            let mailbox = self.mailbox.clone();
            crate::ui::components::modal::popover(
                gpui::Anchor::BottomLeft,
                crate::ui::components::modal::popover_panel(cx)
                    .id("sidebar-status-popover")
                    .w(px(280.))
                    .p(space::S2)
                    .gap(space::S2)
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.status_open = false;
                        cx.notify();
                    }))
                    .children(details.into_iter().map(move |(id, detail)| {
                        let mailbox = mailbox.clone();
                        div()
                            .flex()
                            .flex_col()
                            .gap(space::S0_5)
                            .px(space::S2)
                            .py(space::S1)
                            .text_size(text::XS)
                            .text_color(theme.text_muted)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(space::S2)
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(text::SM)
                                            .text_color(theme.text)
                                            .child(detail.name.clone()),
                                    )
                                    .child(
                                        crate::ui::components::Button::new(
                                            ("sidebar-sync-now", id.0 as usize),
                                            "Sync now",
                                        )
                                        .small()
                                        .ghost()
                                        .on_click(
                                            move |_, _, cx| {
                                                let _ = &mailbox;
                                                AppState::service(cx).sync_now(Some(id));
                                            },
                                        ),
                                    ),
                            )
                            .child(detail.delivery.clone())
                            .child(detail.last_sync.clone())
                            .when_some(detail.state.clone(), |el, state| {
                                el.child(div().text_color(theme.text).child(state))
                            })
                    })),
            )
        });
        let sync_keys = crate::keymap::display_keys("cmd-r");
        let status = div()
            .id("sidebar-status")
            .role(Role::Button)
            .aria_label(format!("Status: {}. Sync now", line.text))
            .aria_keyshortcuts(sync_keys.clone())
            .aria_expanded(open)
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(space::S1_5)
            .h(px(28.))
            .pl(space::S3)
            .pr(space::S1)
            .rounded(crate::theme::radius::MD)
            .text_size(text::XS)
            .text_color(text_color)
            .cursor_pointer()
            .hover(|style| style.bg(theme.surface_hover))
            // A click checks for new mail now (the title bar's old refresh
            // button); a right-click lists each account's state.
            .tooltip(crate::ui::components::tooltip::text(
                "Sync now · right-click for details",
                Some(&sync_keys),
            ))
            .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::keymap::SyncNow), cx))
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.status_open = !this.status_open;
                    cx.notify();
                }),
            )
            .child(ShortcutBadge::new(
                "sidebar-status",
                sync_keys,
                Placement::Trailing,
            ))
            .child(
                div()
                    .flex_none()
                    .size(px(6.))
                    .rounded_full()
                    .bg(dot)
                    .debug_selector(|| "sidebar-status-dot".to_owned()),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .debug_selector(|| "sidebar-status-text".to_owned())
                    .child(line.text.clone()),
            )
            // The key that leads to the fix, as the user has it bound (it
            // is the Outbox's), drawn like every other shortcut (A23).
            .when_some(
                line.key.filter(|_| !hints).map(|default| {
                    crate::keymap::display_keys_for(gpui::Action::name(&crate::keymap::GoToOutbox))
                        .unwrap_or_else(|| crate::keymap::display_keys(default))
                }),
                |el, key| {
                    el.child(crate::ui::help::shortcut_keys::ShortcutKeys::display(&[key]).subtle())
                },
            )
            .children(popover);
        // Settings sits beside the status, at the foot of the sidebar.
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(space::S0_5)
            .mx(space::S2)
            .mb(space::S1)
            .child(status)
            .child(
                crate::ui::components::IconButton::new(
                    "sidebar-settings",
                    crate::ui::components::IconName::Settings,
                )
                .small()
                .tooltip("Settings", Some(&crate::keymap::display_keys("cmd-,")))
                .action(Box::new(crate::keymap::OpenSettings)),
            )
            .into_any_element()
    }

    /// The A9 status line for the accounts in view.
    pub fn status_line(&self, cx: &App) -> status::StatusLine {
        let mailbox = self.mailbox.read(cx);
        let accounts: Vec<status::AccountState<'_>> = mailbox
            .accounts_in_scope()
            .map(|account| status::AccountState {
                name: account.label(),
                authenticated: account.authenticated,
                connection: account.connection.kind(),
                status: mailbox.sync_status(account.id),
                last_synced: self.last_synced.get(&account.id).copied(),
            })
            .collect();
        let views = self.views.read(cx);
        let mut failed = status::Failures::default();
        for row in views.outbox().into_iter().filter(|row| row.is_failed()) {
            if row.entry.mutation.is_send() {
                failed.sends += 1;
            } else {
                failed.changes += 1;
            }
        }
        status::status_line(
            &accounts,
            failed,
            mailbox.loading().accounts,
            Timestamp::now(),
        )
    }

    /// The popover's blocks, one per account in view.
    pub fn status_details(&self, cx: &App) -> Vec<(AccountId, status::AccountDetail)> {
        let mailbox = self.mailbox.read(cx);
        let poll = AppState::get(cx).config.sync.polling.active_secs;
        let now = Timestamp::now();
        mailbox
            .accounts_in_scope()
            .map(|account| {
                let state = status::AccountState {
                    name: account.label(),
                    authenticated: account.authenticated,
                    connection: account.connection.kind(),
                    status: mailbox.sync_status(account.id),
                    last_synced: self.last_synced.get(&account.id).copied(),
                };
                (account.id, status::account_detail(&state, poll, now))
            })
            .collect()
    }

    pub fn is_status_open(&self) -> bool {
        self.status_open
    }

    /// Open or close the status popover (tests, and a click on the line).
    pub fn set_status_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.status_open = open;
        cx.notify();
    }
}

impl Sidebar {
    /// The status line for the accounts in view.
    pub fn footer(&self, cx: &App) -> Option<SyncFooter> {
        let mailbox = self.mailbox.read(cx);
        sync_footer(
            mailbox
                .accounts_in_scope()
                .filter_map(|account| mailbox.sync_status(account.id)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(phase: BackfillPhase, synced: u64, total: u64, push: bool) -> SyncStatus {
        SyncStatus {
            backfill: rumomail_core::syncpolicy::BackfillProgress {
                phase,
                threads_synced: synced,
                estimated_total: total,
                oldest_synced: None,
            },
            push_connected: push,
            ..Default::default()
        }
    }

    #[test]
    fn the_footer_reports_older_mail_only() {
        assert_eq!(sync_footer([].iter()), None);

        // Nothing downloading, mail is pushed: one quiet word.
        let idle = [status(BackfillPhase::Done, 900, 900, true)];
        let footer = sync_footer(idle.iter()).unwrap();
        assert_eq!(footer.backfill, "");
        assert_eq!(footer.fraction, None);

        // Two accounts, one still downloading, one polled.
        let mixed = [
            status(BackfillPhase::Running, 1240, 8000, true),
            status(BackfillPhase::Complete, 300, 300, false),
        ];
        let footer = sync_footer(mixed.iter()).unwrap();
        assert_eq!(footer.backfill, "Older mail: 1240 of about 8000");
        assert_eq!(footer.fraction, Some(1240. / 8000.));
        // A9: push or poll is the status popover's business, and the
        // "Live for N of M" wording is gone.
        assert!(!footer.paused);

        // The total is not known for every account: no bar, no "of".
        let unknown = [
            status(BackfillPhase::Running, 40, 0, false),
            status(BackfillPhase::Running, 10, 500, false),
        ];
        let footer = sync_footer(unknown.iter()).unwrap();
        assert_eq!(footer.backfill, "Older mail: 50 conversations so far");
        assert_eq!(footer.fraction, None);

        let paused = [status(BackfillPhase::Paused, 70, 700, true)];
        let footer = sync_footer(paused.iter()).unwrap();
        assert_eq!(footer.backfill, "Older mail paused at 70");
        assert!(footer.paused);
        assert_eq!(footer.fraction, Some(0.1));
    }

    #[test]
    fn hex_colours_parse() {
        assert!(parse_hex_color("#4a86e8").is_some());
        assert!(parse_hex_color("#FFF").is_some());
        assert!(parse_hex_color("#4a86").is_none());
        assert!(parse_hex_color("#zzzzzz").is_none());
    }
}
