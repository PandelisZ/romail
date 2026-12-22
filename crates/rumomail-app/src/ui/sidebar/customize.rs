//! Customising the sidebar: the right-click menu of its rows, moving and
//! hiding entries (from the menu, by dragging, and from Settings ›
//! Sidebar), and the short spring that settles moved rows into place.
//!
//! What is stored and what may be hidden is [`super::layout`]'s business;
//! this module turns the user's gestures into changes of `[sidebar]`
//! (through [`prefs::update_config`]) or of the accounts' positions
//! (through the service, so `cmd-1`…`cmd-9` follow the sidebar).
//!
//! Every row of the top part and of the Mailboxes section has a menu:
//! Open (with its go-to shortcut), Mark All as Read (mailboxes with unread
//! mail), Move Up / Move Down (mailboxes and accounts), Hide "…" / Show
//! "…", Show Hidden (n), Customise Sidebar… and, on an account, Account
//! Settings…. Labels keep their own menu (Rename, Colour, …) with Hide and
//! Customise added.
//!
//! Dragging: a mailbox row can be dropped before or after another mailbox
//! row, an account row before or after another account row. While a row
//! is dragged a line shows where it would land; nothing animates
//! otherwise. After a drop or a Move Up / Down the rows that changed
//! places spring from where they were (instantly under Reduce Motion).

use super::layout;
use super::{ChannelNote, Sidebar, SidebarEvent, SidebarRow, mark_read_in};
use crate::keymap::CustomizeSidebar;
use crate::state::AppState;
use crate::theme::{Theme, space, text};
use crate::ui::channels::Purpose;
use crate::ui::components::motion::{self, Animated, SpringConfig};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{ContextMenu, IconName, MenuItem};
use crate::ui::settings::prefs;
use gpui::{
    AnyElement, App, AppContext as _, Context, DragMoveEvent, MouseButton, MouseDownEvent, Pixels,
    Point, Render, SharedString, Window, div, prelude::*, px,
};
use rumomail_core::backend::LabelSpec;
use rumomail_core::query::{AccountScope, MailboxView};
use rumomail_core::{AccountId, ChannelId, LabelId, system_labels};

/// The menu entry (and palette command) that opens Settings › Sidebar.
pub const CUSTOMISE: &str = "Customise Sidebar…";

/// A drag in progress: the entry dragged and where it would land.
#[derive(Clone, Debug, PartialEq)]
pub struct DragState {
    pub key: String,
    /// The row under the pointer and whether the entry goes after it.
    pub target: Option<(String, bool)>,
}

/// What a dragged sidebar row carries.
#[derive(Clone, Debug)]
pub struct DraggedEntry {
    pub key: String,
    title: SharedString,
}

/// The row as it follows the pointer.
struct DragGhost {
    title: SharedString,
}

impl Render for DragGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx);
        crate::ui::components::glass::panel(cx)
            .px(space::S3)
            .py(space::S1)
            .font_family(theme.font_ui.clone())
            .text_size(text::BASE)
            .text_color(theme.text)
            .child(self.title.clone())
    }
}

/// What a menu entry does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Open,
    MarkAllRead,
    MoveUp,
    MoveDown,
    Hide,
    Show,
    ShowHidden,
    Customise,
    /// Hide the whole sidebar column (`cmd-ctrl-s` shows it again).
    HideSidebar,
    AccountSettings(AccountId),
    NewChannel,
    EditChannel(ChannelId),
    DeleteChannel(ChannelId),
    /// Choose again which mail is sorted.
    SortMail,
    /// Stop sorting and take the section away (what is filed is kept).
    TurnOffChannels,
}

/// One entry of a row's menu (the model the menu is built from; the tests
/// read it too).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuEntry {
    pub label: String,
    pub command: Command,
    pub enabled: bool,
    pub keys: Option<String>,
    pub icon: Option<IconName>,
}

impl MenuEntry {
    fn new(label: impl Into<String>, command: Command) -> Self {
        Self {
            label: label.into(),
            command,
            enabled: true,
            keys: None,
            icon: None,
        }
    }
    fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
    fn keys(mut self, keys: Option<String>) -> Self {
        self.keys = keys;
        self
    }
}

// ---------------------------------------------------------------------------
// Changing the layout (also used by Settings › Sidebar)
// ---------------------------------------------------------------------------

/// The keys of the entries that exist now: the Canvas (when it is on), "All
/// accounts" (with more than one account), every account, every mailbox.
pub fn present_keys(cx: &App) -> Vec<String> {
    let mut keys = Vec::new();
    if crate::ui::canvas::sidebar_entry(cx).is_some() {
        keys.push(layout::CANVAS.to_owned());
    }
    keys.extend(scope_keys(cx));
    keys.extend(layout::mailbox_keys().map(str::to_owned));
    keys
}

/// The keys of the account rows that exist now ("All accounts" included).
pub fn scope_keys(cx: &App) -> Vec<String> {
    let accounts = AppState::mailbox(cx).read(cx).accounts();
    let mut keys = Vec::with_capacity(accounts.len() + 1);
    if accounts.len() > 1 {
        keys.push(layout::ALL_ACCOUNTS.to_owned());
    }
    keys.extend(accounts.iter().map(|a| layout::account_key(&a.email)));
    keys
}

/// How many entries that exist are hidden.
pub fn hidden_count(cx: &App) -> usize {
    let config = &AppState::get(cx).config.sidebar;
    present_keys(cx)
        .iter()
        .filter(|k| layout::is_hidden(config, k))
        .count()
}

/// Hide or show an entry. Hiding the last mailbox shown (or the last
/// account row) is refused, with a word why. Returns whether it changed.
pub fn set_hidden(key: &str, hidden: bool, cx: &mut App) -> bool {
    let config = AppState::get(cx).config.sidebar.clone();
    if hidden && !layout::can_hide(&config, key, &scope_keys(cx)) {
        if !layout::is_hidden(&config, key) {
            let what = if layout::is_mailbox_key(key) {
                "one mailbox"
            } else {
                "one account"
            };
            toast::show(Toast::new(format!("The sidebar keeps at least {what}")), cx);
        }
        return false;
    }
    let key = key.to_owned();
    prefs::update_config(cx, move |c| {
        // A hand-edited config that hid every mailbox: showing the Inbox
        // (shown anyway) only takes it off the list.
        c.sidebar.set_hidden(&key, hidden);
    })
}

/// Back to the default order with nothing hidden. Accounts keep their
/// order (it is theirs, not the sidebar's).
pub fn reset(cx: &mut App) -> bool {
    prefs::update_config(cx, |c| c.sidebar.reset())
}

/// The new order of the Mailboxes section after moving `key` one place
/// (`delta` < 0: up), skipping the entries `visible` says are not shown.
fn moved_mailboxes(
    key: &str,
    delta: isize,
    visible: impl Fn(&str) -> bool,
    cx: &App,
) -> Option<Vec<String>> {
    let order = layout::arranged_mailboxes(&AppState::get(cx).config.sidebar);
    rumomail_core::config::move_by(&order, key, delta, visible)
}

/// The accounts' keys in their order, and the new order after moving
/// `key` (see [`moved_mailboxes`]).
fn moved_accounts(
    key: &str,
    delta: isize,
    visible: impl Fn(&str) -> bool,
    cx: &App,
) -> Option<Vec<String>> {
    let order = account_order(cx);
    rumomail_core::config::move_by(&order, key, delta, visible)
}

fn account_order(cx: &App) -> Vec<String> {
    AppState::mailbox(cx)
        .read(cx)
        .accounts()
        .iter()
        .map(|a| layout::account_key(&a.email))
        .collect()
}

/// Store a new order: the Mailboxes section in `[sidebar] order`, accounts
/// as their positions (off the UI thread; the sidebar follows when the
/// service says the accounts changed).
fn store_order(order: Vec<String>, cx: &mut App) -> bool {
    if order.first().is_some_and(|k| layout::is_mailbox_key(k)) {
        return prefs::update_config(cx, move |c| c.sidebar.order = order);
    }
    let accounts = AppState::mailbox(cx).read(cx).accounts().to_vec();
    let changed: Vec<rumomail_core::Account> = order
        .iter()
        .enumerate()
        .filter_map(|(position, key)| {
            let account = accounts
                .iter()
                .find(|a| layout::account_key(&a.email) == *key)?;
            (account.position != position as u32).then(|| rumomail_core::Account {
                position: position as u32,
                ..account.clone()
            })
        })
        .collect();
    if changed.is_empty() {
        return false;
    }
    let service = AppState::service(cx);
    cx.spawn(async move |cx| {
        let result = cx
            .background_spawn(async move {
                changed
                    .iter()
                    .try_for_each(|account| service.update_account(account))
            })
            .await;
        if let Err(error) = result {
            cx.update(|cx| {
                toast::show(
                    Toast::error(format!("Could not reorder the accounts: {error}")),
                    cx,
                );
            });
        }
    })
    .detach();
    true
}

/// Move an entry one place among all entries (Settings, where every entry
/// is listed). Returns whether it moved.
pub fn move_entry(key: &str, delta: isize, cx: &mut App) -> bool {
    let order = if layout::is_mailbox_key(key) {
        moved_mailboxes(key, delta, |_| true, cx)
    } else {
        moved_accounts(key, delta, |_| true, cx)
    };
    order.is_some_and(|order| store_order(order, cx))
}

/// Hide a label from the sidebar (its menu): the label's own "Show in the
/// sidebar" setting, so Settings › Labels shows it back.
pub fn hide_label(account: AccountId, id: LabelId, cx: &mut App) {
    let Some(label) = AppState::mailbox(cx)
        .read(cx)
        .label(account, id.as_str())
        .cloned()
    else {
        return;
    };
    let spec = LabelSpec {
        name: label.name.clone(),
        color: label.color.clone(),
        show_in_sidebar: false,
    };
    let service = AppState::service(cx);
    cx.spawn(async move |cx| {
        let result = cx
            .background_spawn(async move { service.update_label(account, &id, &spec) })
            .await;
        if let Err(error) = result {
            cx.update(|cx| {
                toast::show(
                    Toast::error(format!("Could not hide the label: {error}")),
                    cx,
                )
            });
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// The sidebar's side
// ---------------------------------------------------------------------------

impl Sidebar {
    /// The layout key of a row of the top part or the Mailboxes section.
    pub fn row_key(&self, row: &SidebarRow, cx: &App) -> Option<String> {
        Some(match row {
            SidebarRow::Canvas { .. } => layout::CANVAS.to_owned(),
            SidebarRow::Scope {
                scope: AccountScope::All,
                ..
            } => layout::ALL_ACCOUNTS.to_owned(),
            SidebarRow::Scope {
                scope: AccountScope::One(id),
                ..
            } => layout::account_key(&self.mailbox.read(cx).account(*id)?.email),
            SidebarRow::Mailbox { id, .. } => layout::mailbox_key(id)?.to_owned(),
            SidebarRow::View { view, .. } => layout::view_key(*view).to_owned(),
            SidebarRow::ChannelNote(ChannelNote::SetUp) => layout::CHANNELS.to_owned(),
            _ => return None,
        })
    }

    /// Whether an entry is listed now (not hidden, or "Show hidden" is on).
    fn is_listed(&self, key: &str, cx: &App) -> bool {
        self.show_hidden || !layout::is_hidden(&AppState::get(cx).config.sidebar, key)
    }

    /// The order of the section `key` belongs to after moving it one listed
    /// place; `None` at the end of the section or for a fixed entry.
    fn moved(&self, key: &str, delta: isize, cx: &App) -> Option<Vec<String>> {
        let listed = |k: &str| self.is_listed(k, cx);
        if layout::is_mailbox_key(key) {
            moved_mailboxes(key, delta, listed, cx)
        } else if key.starts_with("account:") {
            moved_accounts(key, delta, listed, cx)
        } else {
            None
        }
    }

    /// The right-click menu of a row of the top part or the Mailboxes
    /// section; `None` separates groups. Empty for other rows.
    pub fn menu_entries(&self, row: &SidebarRow, cx: &App) -> Vec<Option<MenuEntry>> {
        if let SidebarRow::Channel {
            id,
            unread,
            fallback,
            ..
        } = row
        {
            return vec![
                Some(MenuEntry::new("Open", Command::Open)),
                Some(
                    MenuEntry::new("Mark All as Read", Command::MarkAllRead)
                        .icon(IconName::MailOpen)
                        .enabled(*unread > 0),
                ),
                None,
                Some(MenuEntry::new("Edit Channel…", Command::EditChannel(*id))),
                Some(
                    MenuEntry::new("Delete Channel…", Command::DeleteChannel(*id))
                        .icon(IconName::Trash)
                        .enabled(!fallback),
                ),
                None,
                Some(MenuEntry::new("Sort Mail Again…", Command::SortMail)),
                Some(MenuEntry::new(
                    "Turn Off Channels",
                    Command::TurnOffChannels,
                )),
            ];
        }
        if let SidebarRow::Header { title, .. } = row
            && title == "Channels"
            && AppState::get(cx).config.channels.enabled
        {
            return vec![
                Some(MenuEntry::new("New Channel…", Command::NewChannel).icon(IconName::Plus)),
                Some(MenuEntry::new("Sort Mail Again…", Command::SortMail)),
                None,
                Some(MenuEntry::new(
                    "Turn Off Channels",
                    Command::TurnOffChannels,
                )),
            ];
        }
        let Some(key) = self.row_key(row, cx) else {
            return Vec::new();
        };
        let config = &AppState::get(cx).config.sidebar;
        let title = match row {
            SidebarRow::Canvas { title, .. }
            | SidebarRow::Scope { title, .. }
            | SidebarRow::Mailbox { title, .. }
            | SidebarRow::View { title, .. } => title.to_string(),
            SidebarRow::ChannelNote(_) => "Channels".to_owned(),
            _ => String::new(),
        };
        let keys = layout::go_to_action(&key).and_then(crate::keymap::display_keys_for);
        let mut entries = vec![Some(MenuEntry::new("Open", Command::Open).keys(keys))];
        if let SidebarRow::Mailbox { id, .. } = row
            && *id != system_labels::DRAFT
        {
            // All Mail has no count of its own: always offered.
            let unread =
                (*id != system_labels::ALL_MAIL).then(|| self.mailbox.read(cx).label_counts(id).1);
            entries.push(Some(
                MenuEntry::new("Mark All as Read", Command::MarkAllRead)
                    .icon(IconName::MailOpen)
                    .enabled(unread != Some(0)),
            ));
        }
        if layout::is_mailbox_key(&key) || key.starts_with("account:") {
            entries.push(None);
            entries.push(Some(
                MenuEntry::new("Move Up", Command::MoveUp)
                    .enabled(self.moved(&key, -1, cx).is_some()),
            ));
            entries.push(Some(
                MenuEntry::new("Move Down", Command::MoveDown)
                    .enabled(self.moved(&key, 1, cx).is_some()),
            ));
        }
        entries.push(None);
        if layout::is_hidden(config, &key) {
            entries.push(Some(MenuEntry::new(
                format!("Show \"{title}\""),
                Command::Show,
            )));
        } else {
            entries.push(Some(
                MenuEntry::new(format!("Hide \"{title}\""), Command::Hide)
                    .enabled(layout::can_hide(config, &key, &scope_keys(cx))),
            ));
        }
        let hidden = hidden_count(cx);
        if hidden > 0 && !self.show_hidden {
            entries.push(Some(MenuEntry::new(
                format!("Show Hidden ({hidden})"),
                Command::ShowHidden,
            )));
        }
        entries.push(Some(
            MenuEntry::new(CUSTOMISE, Command::Customise).icon(IconName::Sidebar),
        ));
        entries.push(Some(
            MenuEntry::new("Hide Sidebar", Command::HideSidebar)
                .keys(Some(crate::keymap::display_keys("cmd-ctrl-s"))),
        ));
        if let SidebarRow::Scope {
            scope: AccountScope::One(id),
            ..
        } = row
        {
            entries.push(None);
            entries.push(Some(
                MenuEntry::new("Account Settings…", Command::AccountSettings(*id))
                    .icon(IconName::Settings),
            ));
        }
        entries
    }

    /// Open the right-click menu of `row` at `position` (labels get their
    /// own menu).
    pub fn open_row_menu(
        &mut self,
        row: &SidebarRow,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let SidebarRow::Label { .. } = row {
            self.open_label_menu(row, position, window, cx);
            return;
        }
        let entries = self.menu_entries(row, cx);
        if entries.is_empty() {
            return;
        }
        let sidebar = cx.entity().downgrade();
        let row = row.clone();
        let menu = ContextMenu::build(position, window, cx, move |mut menu| {
            for entry in entries {
                let Some(entry) = entry else {
                    menu = menu.separator();
                    continue;
                };
                let mut item = MenuItem::new(entry.label).disabled(!entry.enabled);
                if let Some(icon) = entry.icon {
                    item = item.icon(icon);
                }
                if let Some(keys) = entry.keys {
                    item = item.keys(keys);
                }
                item = match entry.command {
                    // Through the action, so the palette and the menu open
                    // Settings the same way.
                    Command::Customise => item.action(Box::new(CustomizeSidebar)),
                    Command::HideSidebar => item.action(Box::new(crate::keymap::ToggleSidebar)),
                    command => {
                        let sidebar = sidebar.clone();
                        let row = row.clone();
                        item.on_select(move |window, cx| {
                            sidebar
                                .update(cx, |sidebar, cx| {
                                    sidebar.run_command(&row, command.clone(), window, cx)
                                })
                                .ok();
                        })
                    }
                };
                menu = menu.item(item);
            }
            menu
        });
        self.set_menu(menu, cx);
    }

    /// Do what a menu entry says, for `row`.
    pub fn run_command(
        &mut self,
        row: &SidebarRow,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.row_key(row, cx);
        match command {
            Command::Open => {
                if let Some(ix) = self
                    .selectable(cx)
                    .iter()
                    .position(|r| r.identity() == row.identity())
                {
                    let rows = self.selectable(cx);
                    self.set_cursor(ix, &rows);
                }
                window.focus(&self.focus_handle, cx);
                self.activate(row, cx);
            }
            Command::MarkAllRead => {
                let view = match row {
                    SidebarRow::Mailbox { id, .. } => MailboxView::label(id),
                    SidebarRow::Channel { id, .. } => MailboxView::Channel(*id),
                    _ => return,
                };
                let scope = self.mailbox.read(cx).scope();
                mark_read_in(&self.mailbox, scope, view, cx);
            }
            Command::MoveUp | Command::MoveDown => {
                if let Some(key) = key {
                    let delta = if command == Command::MoveUp { -1 } else { 1 };
                    self.move_by(&key, delta, cx);
                }
            }
            Command::Hide | Command::Show => {
                if let Some(key) = key {
                    set_hidden(&key, command == Command::Hide, cx);
                    self.layout_changed(cx);
                }
            }
            Command::ShowHidden => self.set_show_hidden(true, cx),
            Command::NewChannel => cx.emit(SidebarEvent::Channel(Purpose::New)),
            Command::EditChannel(id) => cx.emit(SidebarEvent::Channel(Purpose::Edit(id))),
            Command::DeleteChannel(id) => cx.emit(SidebarEvent::Channel(Purpose::Delete(id))),
            Command::SortMail => cx.emit(SidebarEvent::Channel(Purpose::SetUp)),
            Command::TurnOffChannels => {
                prefs::update_config(cx, |c| c.channels.enabled = false);
                self.mailbox.update(cx, |mailbox, cx| {
                    if matches!(mailbox.query().view, MailboxView::Channel(_)) {
                        mailbox.go_to_label(system_labels::INBOX, cx);
                    }
                });
                toast::show(
                    Toast::new("Channels are off. Set them up again in the sidebar."),
                    cx,
                );
            }
            Command::Customise => window.dispatch_action(Box::new(CustomizeSidebar), cx),
            Command::HideSidebar => {
                window.dispatch_action(Box::new(crate::keymap::ToggleSidebar), cx)
            }
            Command::AccountSettings(id) => {
                use crate::ui::settings::{Page, StartAt, rows::RowId as SettingsRow};
                crate::ui::settings::chrome::open_settings_at(
                    StartAt {
                        page: Page::Accounts,
                        expand: Some(SettingsRow::Account(id)),
                        row: SettingsRow::Account(id),
                        activate: false,
                    },
                    cx,
                );
            }
        }
    }

    /// Move an entry one listed place (Move Up / Move Down). Returns
    /// whether it moved.
    pub fn move_by(&mut self, key: &str, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some(order) = self.moved(key, delta, cx) else {
            return false;
        };
        self.reorder(order, cx)
    }

    /// Drop `key` before or after `target` (same section). Returns whether
    /// anything moved.
    pub fn drop_entry(
        &mut self,
        key: &str,
        target: &str,
        after: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if !same_section(key, target) {
            return false;
        }
        let order = if layout::is_mailbox_key(key) {
            layout::arranged_mailboxes(&AppState::get(cx).config.sidebar)
        } else {
            account_order(cx)
        };
        match rumomail_core::config::move_to(&order, key, target, after) {
            Some(order) => self.reorder(order, cx),
            None => false,
        }
    }

    /// Store `order` and let the rows that changed places settle.
    fn reorder(&mut self, order: Vec<String>, cx: &mut Context<Self>) -> bool {
        let before = self.listed_order(&order, cx);
        let mailboxes = order.first().is_some_and(|k| layout::is_mailbox_key(k));
        if !store_order(order.clone(), cx) {
            return false;
        }
        // Accounts move when the service has stored their positions; the
        // Mailboxes section moves now and settles.
        if mailboxes {
            let after = self.listed(&order, cx);
            self.settle_from(&before, &after, cx);
        }
        self.layout_changed(cx);
        true
    }

    /// The listed entries of `order`'s section, in their current order.
    fn listed_order(&self, order: &[String], cx: &App) -> Vec<String> {
        let current = if order.first().is_some_and(|k| layout::is_mailbox_key(k)) {
            layout::arranged_mailboxes(&AppState::get(cx).config.sidebar)
        } else {
            account_order(cx)
        };
        self.listed(&current, cx)
    }

    fn listed(&self, order: &[String], cx: &App) -> Vec<String> {
        order
            .iter()
            .filter(|k| self.is_listed(k, cx))
            .cloned()
            .collect()
    }

    /// Start the rows that changed places from where they were drawn.
    fn settle_from(&mut self, before: &[String], after: &[String], cx: &App) {
        let prefs = motion::prefs(cx);
        if prefs.reduce_motion {
            self.settle.clear();
            return;
        }
        let now = motion::now(cx);
        let row = f32::from(Theme::get(cx).compact_row_height);
        for (new, key) in after.iter().enumerate() {
            let Some(old) = before.iter().position(|k| k == key) else {
                continue;
            };
            if old == new {
                continue;
            }
            let offset = (old as f32 - new as f32) * row;
            let mut spring = Animated::new(0., SpringConfig::SNAPPY);
            spring.start_from(offset, now);
            self.settle.retain(|(k, _)| k != key);
            self.settle.push((key.clone(), spring));
        }
    }

    /// How far a row is drawn from its place while it settles.
    fn settle_offset(&self, key: &str) -> f32 {
        self.settle
            .iter()
            .find(|(k, _)| k == key)
            .map_or(0., |(_, spring)| spring.value())
    }

    /// Advance the settling rows (from `render`); asks for another frame
    /// only while one is still moving.
    pub(super) fn advance_motion(&mut self, window: &mut Window, cx: &App) {
        if self.drag.is_some() && !cx.has_active_drag() {
            // Dropped outside a row, or cancelled.
            self.drag = None;
        }
        if self.settle.is_empty() {
            return;
        }
        let now = motion::now(cx);
        let reduce = motion::prefs(cx).reduce_motion;
        self.settle
            .retain_mut(|(_, spring)| spring.advance(now, reduce));
        if !self.settle.is_empty() {
            window.request_animation_frame();
        }
    }

    /// List hidden entries at their places (dimmed), or leave them out.
    pub fn set_show_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.show_hidden != show {
            self.show_hidden = show;
            self.layout_changed(cx);
        }
    }

    pub fn shows_hidden(&self) -> bool {
        self.show_hidden
    }

    /// Rows came or went (an entry hidden, shown or moved): the cursor
    /// stays on its row, or the nearest one if that row went away.
    pub(super) fn layout_changed(&mut self, cx: &mut Context<Self>) {
        // Nothing hidden any more: the next entry hidden leaves at once.
        if self.show_hidden && hidden_count(cx) == 0 {
            self.show_hidden = false;
        }
        let rows = self.selectable(cx);
        if rows.is_empty() {
            return;
        }
        let kept = self.cursor_row.as_ref().and_then(|id| {
            rows.iter()
                .position(|row| row.identity().as_ref() == Some(id))
        });
        match kept {
            Some(ix) => self.cursor = ix,
            None => {
                let ix = self.cursor.min(rows.len() - 1);
                self.set_cursor(ix, &rows);
            }
        }
        cx.notify();
    }

    /// The drag in progress (tests).
    pub fn drag_state(&self) -> Option<&DragState> {
        self.drag.as_ref()
    }

    /// Whether any row is still settling into its place (tests).
    pub fn is_settling(&self) -> bool {
        !self.settle.is_empty()
    }

    fn drag_moved(
        &mut self,
        over: &str,
        event: &DragMoveEvent<DraggedEntry>,
        cx: &mut Context<Self>,
    ) {
        let dragged = event.drag(cx).key.clone();
        if self.drag.as_ref().map(|d| d.key.as_str()) != Some(dragged.as_str()) {
            self.drag = Some(DragState {
                key: dragged.clone(),
                target: None,
            });
            cx.notify();
        }
        if !event.bounds.contains(&event.event.position) {
            return;
        }
        let target = (dragged != over && same_section(&dragged, over)).then(|| {
            (
                over.to_owned(),
                event.event.position.y > event.bounds.center().y,
            )
        });
        if let Some(drag) = &mut self.drag
            && drag.target != target
        {
            drag.target = target;
            cx.notify();
        }
    }

    fn dropped(&mut self, entry: &DraggedEntry, cx: &mut Context<Self>) {
        let target = self.drag.take().and_then(|drag| drag.target);
        if let Some((target, after)) = target {
            self.drop_entry(&entry.key, &target, after, cx);
        }
        cx.notify();
    }

    /// The row as the list draws it: with its right-click menu, dragging
    /// (mailboxes and accounts), the drop line, dimmed while hidden and
    /// shown, and offset while it settles.
    pub(super) fn decorate(
        &self,
        row: &SidebarRow,
        element: AnyElement,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_menu = matches!(
            row,
            SidebarRow::Canvas { .. }
                | SidebarRow::Scope { .. }
                | SidebarRow::Mailbox { .. }
                | SidebarRow::View { .. }
                | SidebarRow::Label { .. }
                | SidebarRow::Channel { .. }
                | SidebarRow::ChannelNote(ChannelNote::SetUp)
        );
        if !has_menu {
            return element;
        }
        let key = self.row_key(row, cx);
        let config = &AppState::get(cx).config.sidebar;
        let hidden = key.as_deref().is_some_and(|k| layout::is_hidden(config, k));
        let draggable = key
            .clone()
            .filter(|k| layout::is_mailbox_key(k) || k.starts_with("account:"));
        let offset = key.as_deref().map_or(0., |k| self.settle_offset(k));
        let dragging = self
            .drag
            .as_ref()
            .is_some_and(|d| Some(&d.key) == key.as_ref());
        let line = self.drag.as_ref().and_then(|d| match (&d.target, &key) {
            (Some((target, after)), Some(key)) if target == key => Some(*after),
            _ => None,
        });
        let accent = Theme::get(cx).accent;
        let menu_row = row.clone();
        let title: SharedString = match row {
            SidebarRow::Scope { title, .. }
            | SidebarRow::Mailbox { title, .. }
            | SidebarRow::View { title, .. } => title.clone(),
            _ => SharedString::default(),
        };
        let mut el = div()
            .id(("sidebar-entry", ix))
            .debug_selector(move || format!("sidebar-entry-{ix}"))
            .relative()
            .when(offset != 0., |el| el.top(px(offset)))
            .when(hidden, |el| el.opacity(0.5))
            .when(dragging, |el| el.opacity(0.35))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_row_menu(&menu_row, event.position, window, cx);
                }),
            )
            .child(element);
        if let Some(key) = draggable {
            let over = key.clone();
            el = el
                .on_drag(
                    DraggedEntry {
                        key: key.clone(),
                        title,
                    },
                    |entry, _offset, _window, cx| {
                        let title = entry.title.clone();
                        cx.new(|_| DragGhost { title })
                    },
                )
                .on_drag_move(cx.listener(
                    move |this, event: &DragMoveEvent<DraggedEntry>, _window, cx| {
                        this.drag_moved(&over, event, cx);
                    },
                ))
                .on_drop(cx.listener(|this, entry: &DraggedEntry, _window, cx| {
                    this.dropped(entry, cx);
                }));
        }
        if let Some(after) = line {
            el = el.child(
                div()
                    .absolute()
                    .left(space::S2)
                    .right(space::S2)
                    .h(px(2.))
                    .rounded_full()
                    .bg(accent)
                    .when(after, |el| el.bottom(px(-1.)))
                    .when(!after, |el| el.top(px(-1.))),
            );
        }
        el.into_any_element()
    }
}

/// Whether two entries can trade places: both mailboxes or both accounts.
fn same_section(a: &str, b: &str) -> bool {
    (layout::is_mailbox_key(a) && layout::is_mailbox_key(b))
        || (a.starts_with("account:") && b.starts_with("account:"))
}

/// The title of an entry for Settings › Sidebar: its name and icon.
pub fn entry_label(key: &str, cx: &App) -> Option<(String, Option<IconName>)> {
    if key == layout::CANVAS {
        return Some(("Canvas".to_owned(), Some(IconName::Canvas)));
    }
    if key == layout::ALL_ACCOUNTS {
        return Some(("All accounts".to_owned(), Some(IconName::Mail)));
    }
    if let Some(entry) = layout::entry(key) {
        let (title, icon) = layout::entry_title(entry);
        return Some((title.to_owned(), Some(icon)));
    }
    AppState::mailbox(cx)
        .read(cx)
        .accounts()
        .iter()
        .find(|a| layout::account_key(&a.email) == key)
        .map(|a| (a.label().to_owned(), None))
}
