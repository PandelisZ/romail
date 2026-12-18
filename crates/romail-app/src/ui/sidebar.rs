//! Sidebar: account switcher, mailboxes and labels. Owner: accounts agent.
//!
//! Fully keyboard-navigable and wired to [`Mailbox`]: `j`/`k` move, `enter`
//! activates, clicking works, counts come from the label cache. Nested
//! labels (`Projects/Sync engine`) are drawn as a tree per account; `right`
//! / `left` (or a click on the chevron) expand and collapse a parent, and a
//! collapsed parent shows the unread count of its whole subtree. Renaming,
//! colours and deleting live in Settings → Labels.
//!
//! Entry points: [`Sidebar::new`] (mounted by the shell), [`Sidebar::rows`]
//! (the model the view renders, also what the tests assert on).

use crate::keymap::{
    CollapseItem, ExpandItem, OpenSelected, SelectFirst, SelectLast, SelectNext, SelectPrev, context,
};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, space, text};
use crate::ui::components::{Avatar, Badge, BadgeTone, Icon, IconName, ListRow, ScrollArea};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, FontWeight, Hsla, ScrollHandle, SharedString,
    Subscription, Window, div, prelude::*, px,
};
use romail_core::labels::{LabelTreeNode, build_label_tree};
use romail_core::query::{AccountScope, MailboxView};
use std::collections::HashSet;
use romail_core::{AccountId, LabelId, SharedLabelId, system_label_display_name, system_labels};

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
    },
}

impl SidebarRow {
    pub fn is_selectable(&self) -> bool {
        !matches!(self, SidebarRow::Header(_))
    }
}

pub use crate::theme::hex_color as parse_hex_color;

pub struct Sidebar {
    focus_handle: FocusHandle,
    mailbox: Entity<Mailbox>,
    scroll: ScrollHandle,
    /// Index into the selectable rows.
    cursor: usize,
    /// Collapsed parents: (account, lower-cased full label name).
    collapsed: HashSet<(AccountId, String)>,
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
            this.follow_current_view(cx);
            cx.notify();
        });
        Self {
            focus_handle: cx.focus_handle(),
            mailbox,
            scroll: ScrollHandle::new(),
            cursor: 0,
            collapsed: HashSet::new(),
            _subscriptions: vec![subscription],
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
                } = row
                {
                    let key = path.to_lowercase();
                    if paths.iter().filter(|p| **p == key).count() > 1 {
                        *account_tag =
                            mailbox.account(*account).map(|a| a.tag().to_owned().into());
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
        match row {
            SidebarRow::Header(_) => false,
            SidebarRow::Scope { scope, .. } => *scope == mailbox.scope(),
            SidebarRow::Mailbox { id, .. } => mailbox.current_label_id() == Some(id),
            SidebarRow::Label { id, .. } => mailbox.current_label_id() == Some(id.as_str()),
            SidebarRow::Folder { .. } => false,
            SidebarRow::Shared { id, .. } => mailbox.query().view == MailboxView::SharedLabel(*id),
        }
    }

    /// While the sidebar is not being navigated, keep its cursor on the view
    /// the list shows (so `tab` into the sidebar starts in a sensible place).
    fn follow_current_view(&mut self, cx: &mut Context<Self>) {
        let rows = self.selectable(cx);
        let current = rows
            .iter()
            .position(|row| !matches!(row, SidebarRow::Scope { .. }) && self.is_current(row, cx));
        match current {
            Some(ix) => self.cursor = ix,
            None => self.cursor = self.cursor.min(rows.len().saturating_sub(1)),
        }
    }

    fn move_cursor(&mut self, to: usize, cx: &mut Context<Self>) {
        let count = self.selectable(cx).len();
        if count == 0 {
            return;
        }
        self.cursor = to.min(count - 1);
        cx.notify();
    }

    /// Show what the row stands for.
    pub fn activate(&mut self, row: &SidebarRow, cx: &mut Context<Self>) {
        if let SidebarRow::Folder { expanded, .. } = row {
            self.set_expanded(row, !expanded, cx);
            return;
        }
        self.mailbox.update(cx, |mailbox, cx| match row {
            SidebarRow::Header(_) | SidebarRow::Folder { .. } => {}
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
    pub fn set_expanded(
        &mut self,
        row: &SidebarRow,
        expand: bool,
        cx: &mut Context<Self>,
    ) -> bool {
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
            .on_click(cx.listener({
                let row = row.clone();
                move |this, _, window, cx| {
                    this.cursor = selectable_ix;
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
            .w(px(12.))
            .flex_none()
            .text_size(text::XS)
            .text_color(theme.text_faint);
        match expanded {
            None => slot.into_any_element(),
            Some(expanded) => {
                let row = row.clone();
                slot.cursor_pointer()
                    .child(if expanded { "\u{25be}" } else { "\u{25b8}" })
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
        for row in self.rows(cx) {
            if let SidebarRow::Header(title) = &row {
                children.push(
                    div()
                        .px(space::S3)
                        .pt(space::S4)
                        .pb(space::S1)
                        .text_size(text::XS)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .child(title.to_uppercase())
                        .into_any_element(),
                );
            } else {
                children.push(self.render_row(row, selectable_ix, focused, cx));
                selectable_ix += 1;
            }
        }
        div()
            .id("sidebar")
            .key_context(format!("{} {}", context::MAIL_NAV, context::SIDEBAR).as_str())
            .track_focus(&self.focus_handle)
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
            .child(
                ScrollArea::new("sidebar-scroll", &self.scroll).child(
                    div()
                        .flex()
                        .flex_col()
                        .px(space::S2)
                        .py(space::S2)
                        .children(children),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_colours_parse() {
        assert!(parse_hex_color("#4a86e8").is_some());
        assert!(parse_hex_color("#FFF").is_some());
        assert!(parse_hex_color("#4a86").is_none());
        assert!(parse_hex_color("#zzzzzz").is_none());
    }
}
