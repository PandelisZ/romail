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
//! something failed) and Contacts ([`SideView`]). At the foot, one quiet
//! line: how far the download of older mail is and whether new mail is
//! pushed or polled ([`sync_footer`]).
//!
//! Entry points: [`Sidebar::new`] (mounted by the shell), [`Sidebar::rows`]
//! (the model the view renders, also what the tests assert on).

use crate::keymap::{
    CollapseItem, ExpandItem, OpenSelected, SelectFirst, SelectLast, SelectNext, SelectPrev,
    context,
};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, space, text};
use crate::ui::a11y::Accessible as _;
use crate::ui::components::{Avatar, Badge, BadgeTone, Icon, IconName, ListRow, ScrollArea};
use crate::ui::thread_list::views::{self, AuxKind, MailViews};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, FontWeight, Hsla, Role, ScrollHandle,
    SharedString, Subscription, Window, div, prelude::*, px,
};
use romail_core::labels::{LabelTreeNode, ReservedLabel, build_label_tree};
use romail_core::query::{AccountScope, MailboxView};
use romail_core::syncpolicy::BackfillPhase;
use romail_core::{
    AccountId, LabelId, SharedLabelId, SyncStatus, system_label_display_name, system_labels,
};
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
    Header(SharedString),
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
    /// A shared label: one name and colour across accounts, one merged
    /// list. Baseline entry; the label-management owner adds the tree,
    /// context menus and the per-account breakdown.
    Shared {
        id: SharedLabelId,
        title: SharedString,
        color: Option<SharedString>,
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
    },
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
            SidebarRow::Header(title) => title.to_string(),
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
            SidebarRow::Shared { title, unread, .. } => {
                counted(format!("{title}, shared label"), *unread, "unread")
            }
            SidebarRow::Label {
                path,
                unread,
                account_tag,
                expanded,
                ..
            } => {
                let mut text = format!("{path}, label");
                if let Some(tag) = account_tag {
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
                ..
            } => {
                let mut text = format!("{path}, label group");
                if let Some(tag) = account_tag {
                    text.push_str(&format!(", {tag}"));
                }
                text.push_str(if *expanded {
                    ", expanded"
                } else {
                    ", collapsed"
                });
                counted(text, *unread, "unread")
            }
        };
        if current {
            format!("{text}, current view").into()
        } else {
            text.into()
        }
    }
}

/// The sidebar's entries that are not labels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SideView {
    /// Conversations hidden until later (`g z`).
    Snoozed,
    /// Messages held for a later time.
    Scheduled,
    /// Changes that failed or are waiting, and sends in flight.
    Outbox,
    /// Correspondents.
    Contacts,
}

impl SideView {
    pub const ALL: [SideView; 4] = [
        SideView::Snoozed,
        SideView::Scheduled,
        SideView::Outbox,
        SideView::Contacts,
    ];

    fn aux(self) -> Option<AuxKind> {
        match self {
            SideView::Snoozed => None,
            SideView::Scheduled => Some(AuxKind::Scheduled),
            SideView::Outbox => Some(AuxKind::Outbox),
            SideView::Contacts => Some(AuxKind::Contacts),
        }
    }
}

/// The quiet status line at the foot of the sidebar: how far the download
/// of older mail is (S1) and whether new mail is pushed or polled.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncFooter {
    /// "Older mail: 1240 of about 8000", empty when no download is running
    /// or paused.
    pub backfill: SharedString,
    /// 0..=1 when the total is known.
    pub fraction: Option<f32>,
    pub paused: bool,
    /// Every account in view has a live push connection.
    pub push: bool,
    /// "Live" / "Checks every few minutes".
    pub push_text: SharedString,
}

impl SyncFooter {
    /// The footer as one sentence for a screen reader.
    pub fn spoken(&self) -> SharedString {
        if self.backfill.is_empty() {
            self.push_text.clone()
        } else {
            format!("{}. {}", self.backfill, self.push_text).into()
        }
    }
}

/// What the footer says for the accounts in view; `None` when there is
/// nothing to say (no account has reported a status yet).
pub fn sync_footer<'a>(statuses: impl Iterator<Item = &'a SyncStatus>) -> Option<SyncFooter> {
    let (mut accounts, mut pushed) = (0usize, 0usize);
    let (mut running, mut paused) = (false, false);
    let (mut done, mut total, mut total_known) = (0u64, 0u64, true);
    for status in statuses {
        accounts += 1;
        pushed += usize::from(status.push_connected);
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
    let push = pushed == accounts;
    Some(SyncFooter {
        backfill: backfill.into(),
        fraction: ((running || paused) && known)
            .then(|| (done as f32 / total as f32).clamp(0., 1.)),
        paused: paused && !running,
        push,
        push_text: if push {
            "Live".into()
        } else if pushed > 0 {
            format!("Live for {pushed} of {accounts} accounts").into()
        } else {
            "Checks every few minutes".into()
        },
    })
}

impl SidebarRow {
    pub fn is_selectable(&self) -> bool {
        !matches!(self, SidebarRow::Header(_))
    }

    /// What the row stands for, whatever its counts and position are.
    fn identity(&self) -> Option<RowId> {
        Some(match self {
            SidebarRow::Header(_) => return None,
            SidebarRow::Scope { scope, .. } => RowId::Scope(*scope),
            SidebarRow::Mailbox { id, .. } => RowId::Mailbox(id),
            SidebarRow::View { view, .. } => RowId::View(*view),
            SidebarRow::Shared { id, .. } => RowId::Shared(*id),
            SidebarRow::Label { account, id, .. } => RowId::Label(*account, id.clone()),
            SidebarRow::Folder { account, path, .. } => {
                RowId::Folder(*account, path.to_lowercase())
            }
        })
    }
}

/// Identity of a selectable row: the keyboard cursor follows it when rows
/// are added, removed or recounted around it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowId {
    Scope(AccountScope),
    Mailbox(&'static str),
    View(SideView),
    Shared(romail_core::SharedLabelId),
    Label(AccountId, romail_core::LabelId),
    Folder(AccountId, String),
}

pub use crate::theme::hex_color as parse_hex_color;

pub struct Sidebar {
    focus_handle: FocusHandle,
    mailbox: Entity<Mailbox>,
    scroll: ScrollHandle,
    /// Index into the selectable rows.
    cursor: usize,
    /// The row the cursor is on, so it stays there when rows shift.
    cursor_row: Option<RowId>,
    /// The view the cursor last followed: it follows again only when the
    /// list shows something else, not on every mailbox notification.
    followed: Option<romail_core::query::ThreadQuery>,
    /// Collapsed parents: (account, lower-cased full label name).
    collapsed: HashSet<(AccountId, String)>,
    /// Outbox counts and the Outbox / Scheduled / Contacts view on screen.
    views: Entity<MailViews>,
    /// The auxiliary view the cursor last followed.
    followed_aux: Option<AuxKind>,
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
        Self {
            focus_handle: cx.focus_handle(),
            mailbox,
            scroll: ScrollHandle::new(),
            cursor: 0,
            cursor_row: None,
            followed: None,
            collapsed: HashSet::new(),
            views,
            followed_aux: None,
            _subscriptions: vec![subscription, views_subscription],
        }
    }

    /// Everything the sidebar shows, top to bottom.
    pub fn rows(&self, cx: &App) -> Vec<SidebarRow> {
        let mailbox = self.mailbox.read(cx);
        let accounts = mailbox.accounts();
        let mut rows = Vec::new();
        if accounts.len() > 1 {
            rows.push(SidebarRow::Scope {
                scope: AccountScope::All,
                title: "All accounts".into(),
                subtitle: format!("{} accounts", accounts.len()).into(),
                color: None,
                unread: accounts.iter().map(|a| mailbox.inbox_unread(a.id)).sum(),
            });
        }
        for account in accounts {
            rows.push(SidebarRow::Scope {
                scope: AccountScope::One(account.id),
                // The alias when the user set one, else the address.
                title: account.label().to_owned().into(),
                subtitle: account.email.clone().into(),
                color: Some(Theme::get(cx).account_tag(account)),
                unread: mailbox.inbox_unread(account.id),
            });
        }
        rows.push(SidebarRow::Header("Mailboxes".into()));
        for (id, icon) in MAILBOXES {
            let (total, unread) = mailbox.label_counts(id);
            let count = match id {
                system_labels::INBOX => unread,
                system_labels::DRAFT => total,
                _ => 0,
            };
            rows.push(SidebarRow::Mailbox {
                id,
                icon,
                title: system_label_display_name(id).unwrap_or(id).into(),
                count,
            });
        }
        // Not labels: hidden until later, held for later, not saved yet,
        // and who you write to.
        let views = self.views.read(cx);
        for view in SideView::ALL {
            let (icon, title, count, alert) = match view {
                SideView::Snoozed => (IconName::Clock, "Snoozed", 0, false),
                SideView::Scheduled => (
                    IconName::Send,
                    "Scheduled",
                    views.scheduled().len() as u32,
                    false,
                ),
                SideView::Outbox => (
                    IconName::Refresh,
                    "Outbox",
                    views.outbox().len() as u32,
                    views.failed_count() > 0,
                ),
                SideView::Contacts => (IconName::User, "Contacts", 0, false),
            };
            rows.push(SidebarRow::View {
                view,
                icon,
                title: title.into(),
                count,
                alert,
            });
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
            rows.push(SidebarRow::Header("Shared labels".into()));
            rows.append(&mut shared);
        }
        let mut labels: Vec<SidebarRow> = Vec::new();
        for account in mailbox.accounts_in_scope() {
            let visible: Vec<romail_core::Label> = mailbox
                .labels(account.id)
                .iter()
                .filter(|label| !label.is_system() && label.show_in_sidebar)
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
                    },
                    None => SidebarRow::Folder {
                        account: account.id,
                        path: node.name.clone().into(),
                        title: node.leaf.clone().into(),
                        depth: node.depth,
                        expanded,
                        unread: if expanded { 0 } else { node.subtree_unread },
                        account_tag: None,
                    },
                });
            }
        }
        if unified {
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
            rows.push(SidebarRow::Header("Labels".into()));
            rows.append(&mut labels);
        }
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

    fn is_current(&self, row: &SidebarRow, cx: &App) -> bool {
        let mailbox = self.mailbox.read(cx);
        // While the list pane shows the Outbox, Scheduled or Contacts, no
        // mailbox is "where you are".
        let aux = self.views.read(cx).kind();
        match row {
            SidebarRow::Header(_) => false,
            SidebarRow::Scope { scope, .. } => *scope == mailbox.scope(),
            SidebarRow::View { view, .. } => match view.aux() {
                Some(kind) => aux == Some(kind),
                None => {
                    aux.is_none()
                        && mailbox.query().view == MailboxView::Reserved(ReservedLabel::Snoozed)
                }
            },
            _ if aux.is_some() => false,
            SidebarRow::Mailbox { id, .. } => mailbox.current_label_id() == Some(id),
            SidebarRow::Label { id, .. } => mailbox.current_label_id() == Some(id.as_str()),
            SidebarRow::Folder { .. } => false,
            SidebarRow::Shared { id, .. } => mailbox.query().view == MailboxView::SharedLabel(*id),
        }
    }

    /// The mailbox notified (sync progress, counts, labels, a new view...).
    /// The cursor jumps to the view the list shows only when that view
    /// changed (so `tab` into the sidebar starts in a sensible place);
    /// otherwise it stays on the row the user put it on, also when rows
    /// were added or removed around it.
    fn mailbox_changed(&mut self, cx: &mut Context<Self>) {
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
    fn reveal_cursor(&self, cx: &App) {
        if self.cursor == 0 {
            // All the way up, padding included.
            self.scroll.set_offset(gpui::point(px(0.), px(0.)));
            return;
        }
        let Some(id) = &self.cursor_row else {
            return;
        };
        let child = self
            .rows(cx)
            .iter()
            .position(|row| row.identity().as_ref() == Some(id));
        if let Some(child) = child {
            // Child 0 of the scroll area is the top padding.
            self.scroll.scroll_to_item(child + 1);
        }
    }

    /// The scroll child (see [`Self::reveal_cursor`]) the cursor was last
    /// revealed at, in pixels from the top of the content.
    pub fn scroll_top(&self) -> f32 {
        -f32::from(self.scroll.offset().y)
    }

    /// Show what the row stands for.
    pub fn activate(&mut self, row: &SidebarRow, cx: &mut Context<Self>) {
        if let SidebarRow::Folder { expanded, .. } = row {
            self.set_expanded(row, !expanded, cx);
            return;
        }
        match row {
            SidebarRow::View { view, .. } => {
                match view.aux() {
                    Some(kind) => MailViews::show(kind, cx),
                    None => crate::ui::thread_list::go_to_view(
                        &self.mailbox,
                        MailboxView::Reserved(ReservedLabel::Snoozed),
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
            SidebarRow::Header(_) | SidebarRow::Folder { .. } | SidebarRow::View { .. } => {}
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
                    romail_core::query::ThreadQuery::new(scope, MailboxView::Label(id.clone())),
                    cx,
                );
            }
        });
    }

    /// Expand or collapse a parent row; returns whether anything changed.
    pub fn set_expanded(&mut self, row: &SidebarRow, expand: bool, cx: &mut Context<Self>) -> bool {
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
            _ => return,
        };
        if depth == 0 {
            return;
        }
        let rows = self.selectable(cx);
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
    fn open_selected(&mut self, _: &OpenSelected, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(row) = self.selected_row(cx) {
            self.activate(&row, cx);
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
                    this.activate(&row, cx);
                }
            }));
        match row {
            SidebarRow::Header(_) => div().into_any_element(),
            SidebarRow::Scope {
                title,
                color,
                unread,
                scope,
                ..
            } => base
                .leading(match color {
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
                .when(unread > 0 && scope != AccountScope::All, |row| {
                    row.trailing(Badge::count(unread))
                })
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
                base.leading(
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
                .into_any_element()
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
        let theme = Theme::get(cx).clone();
        let focused = self.focus_handle.contains_focused(window, cx);
        let mut selectable_ix = 0;
        let mut children = Vec::new();
        for (position, row) in self.rows(cx).into_iter().enumerate() {
            if let SidebarRow::Header(title) = &row {
                children.push(
                    div()
                        .a11y_heading(("sidebar-header", position), 2, title.clone())
                        .flex_none()
                        .px(space::S5)
                        .pt(space::S4)
                        .pb(space::S1)
                        .text_size(text::XS)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .child(title.to_uppercase())
                        .into_any_element(),
                );
            } else {
                children.push(
                    div()
                        .flex_none()
                        .px(space::S2)
                        .child(self.render_row(row, selectable_ix, focused, cx))
                        .into_any_element(),
                );
                selectable_ix += 1;
            }
        }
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
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.sidebar)
            .text_size(text::BASE)
            // The rows are direct children of the scroll area, so the cursor
            // row can be scrolled into view by its index (plus the padding).
            .child(
                div().flex_1().min_h_0().child(
                    ScrollArea::new("sidebar-scroll", &self.scroll)
                        .child(div().flex_none().h(space::S2))
                        .children(children)
                        .child(div().flex_none().h(space::S2)),
                ),
            )
            .children(self.footer(cx).map(|footer| {
                let dot = if footer.push {
                    theme.success
                } else {
                    theme.text_faint
                };
                div()
                    .a11y("sidebar-status", Role::Status, footer.spoken())
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(space::S1)
                    .px(space::S5)
                    .py(space::S2)
                    .border_t_1()
                    .border_color(theme.border)
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .when(!footer.backfill.is_empty(), |el| {
                        el.child(div().truncate().child(footer.backfill.clone()))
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
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S1_5)
                            .child(div().flex_none().size(px(6.)).rounded_full().bg(dot))
                            .child(div().min_w_0().truncate().child(footer.push_text.clone())),
                    )
            }))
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
            backfill: romail_core::syncpolicy::BackfillProgress {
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
    fn the_footer_reports_older_mail_and_push_without_shouting() {
        assert_eq!(sync_footer([].iter()), None);

        // Nothing downloading, mail is pushed: one quiet word.
        let idle = [status(BackfillPhase::Done, 900, 900, true)];
        let footer = sync_footer(idle.iter()).unwrap();
        assert_eq!(footer.backfill, "");
        assert_eq!(footer.fraction, None);
        assert!(footer.push);
        assert_eq!(footer.push_text, "Live");

        // Two accounts, one still downloading, one polled.
        let mixed = [
            status(BackfillPhase::Running, 1240, 8000, true),
            status(BackfillPhase::Complete, 300, 300, false),
        ];
        let footer = sync_footer(mixed.iter()).unwrap();
        assert_eq!(footer.backfill, "Older mail: 1240 of about 8000");
        assert_eq!(footer.fraction, Some(1240. / 8000.));
        assert!(!footer.push && !footer.paused);
        assert_eq!(footer.push_text, "Live for 1 of 2 accounts");

        // The total is not known for every account: no bar, no "of".
        let unknown = [
            status(BackfillPhase::Running, 40, 0, false),
            status(BackfillPhase::Running, 10, 500, false),
        ];
        let footer = sync_footer(unknown.iter()).unwrap();
        assert_eq!(footer.backfill, "Older mail: 50 conversations so far");
        assert_eq!(footer.fraction, None);
        assert_eq!(footer.push_text, "Checks every few minutes");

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
