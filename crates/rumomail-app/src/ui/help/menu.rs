//! The macOS menu bar (audit A4): RumoMail, File, Edit, View, Message,
//! Mailbox, Window and Help.
//!
//! The menus are a description ([`menu_bar`]) turned into GPUI menus
//! ([`menus`]); `app::install_menus` sets them. Key equivalents are never
//! written here: GPUI reads each item's key from the bound keymap (the
//! last binding of the item's action that applies with no key context), so
//! they are generated from `keymap::default_shortcuts()` plus the user's
//! rebinding. Keys that only work in a pane (`e` to archive in the list)
//! are not menu key equivalents: a bare letter in a menu would be taken
//! away from text fields. After the user rebinds a key the menus are set
//! again ([`refresh`]) so the menu shows the new key.
//!
//! Edit > Undo is the text field's undo; when no text field has focus, a
//! global handler (`settings::chrome`) turns it into the mail Undo.

use crate::keymap::{self};
use crate::ui::text_input as ti;
use gpui::{Action, App, Global, Menu, MenuItem, SystemMenuType};

/// One item of the description.
pub enum MenuEntry {
    Action {
        title: &'static str,
        action: fn() -> Box<dyn Action>,
    },
    Separator,
    /// The system Services submenu.
    Services,
}

/// One menu of the bar.
pub struct MenuSpec {
    pub name: &'static str,
    pub entries: Vec<MenuEntry>,
}

impl MenuSpec {
    /// The actions of this menu, in order.
    pub fn actions(&self) -> impl Iterator<Item = (&'static str, Box<dyn Action>)> + '_ {
        self.entries.iter().filter_map(|entry| match entry {
            MenuEntry::Action { title, action } => Some((*title, action())),
            _ => None,
        })
    }
}

macro_rules! item {
    ($title:literal, $action:expr) => {
        MenuEntry::Action {
            title: $title,
            action: || Box::new($action),
        }
    };
}

/// The menu bar, in order.
pub fn menu_bar() -> Vec<MenuSpec> {
    use MenuEntry::{Separator, Services};
    use keymap::*;
    vec![
        MenuSpec {
            name: "RumoMail",
            entries: vec![
                item!("About RumoMail", ShowAbout),
                item!("Check for Updates…", CheckForUpdates),
                Separator,
                item!("Settings…", OpenSettings),
                item!("Make RumoMail the Default Mail App", MakeDefaultMailApp),
                Separator,
                Services,
                Separator,
                item!("Hide RumoMail", HideApp),
                item!("Hide Others", HideOthers),
                item!("Show All", ShowAll),
                Separator,
                item!("Quit RumoMail", Quit),
            ],
        },
        MenuSpec {
            name: "File",
            entries: vec![
                item!("New Message", Compose),
                item!("Add Account…", AddAccount),
                Separator,
                item!("Print…", Print),
            ],
        },
        MenuSpec {
            name: "Edit",
            entries: vec![
                item!("Undo", ti::Undo),
                item!("Redo", ti::Redo),
                Separator,
                item!("Cut", ti::Cut),
                item!("Copy", ti::Copy),
                item!("Paste", ti::Paste),
                item!("Select All", ti::SelectAll),
                Separator,
                item!("Find…", Search),
            ],
        },
        MenuSpec {
            name: "View",
            entries: vec![
                item!("Command Palette…", ToggleCommandPalette),
                item!("Quick Prompt…", ToggleQuickPrompt),
                item!("Show / Hide Sidebar", ToggleSidebar),
                item!("Assistant", ToggleAiPanel),
                Separator,
                item!("Switch Theme", ToggleTheme),
                item!("Next Colour Theme", CycleColorTheme),
                item!("Performance Overlay", TogglePerfOverlay),
            ],
        },
        MenuSpec {
            name: "Message",
            entries: vec![
                item!("Reply", Reply),
                item!("Reply All", ReplyAll),
                item!("Forward", Forward),
                Separator,
                item!("Archive", Archive),
                item!("Move to Trash", Trash),
                item!("Mark as Read", MarkRead),
                item!("Mark as Unread", MarkUnread),
                item!("Star", ToggleStar),
                Separator,
                item!("Snooze…", Snooze),
                item!("Label…", ApplyLabel),
                item!("Move to…", MoveTo),
                item!("Move to Channel…", MoveToChannel),
                Separator,
                item!("Mute", ToggleMute),
                item!("Block Sender", BlockSender),
                item!("Unsubscribe…", Unsubscribe),
                Separator,
                item!("Copy Link to Conversation", CopyThreadLink),
                item!("Print…", Print),
            ],
        },
        MenuSpec {
            name: "Mailbox",
            entries: vec![
                item!("Check for New Mail", SyncNow),
                Separator,
                item!("Canvas", GoToCanvas),
                item!("Inbox", GoToInbox),
                item!("Starred", GoToStarred),
                item!("Snoozed", GoToSnoozed),
                item!("Waiting for Reply", GoToWaiting),
                item!("Drafts", GoToDrafts),
                item!("Sent", GoToSent),
                item!("All Mail", GoToAllMail),
                item!("Trash", GoToTrash),
                item!("Outbox", GoToOutbox),
                item!("Contacts", GoToContacts),
                Separator,
                item!("All Accounts", SwitchToAllAccounts),
                Separator,
                item!("New Channel…", NewChannel),
                item!("New Label…", NewLabel),
            ],
        },
        MenuSpec {
            name: "Window",
            entries: vec![
                item!("Minimize", Minimize),
                item!("Zoom", Zoom),
                Separator,
                item!("Bring All to Front", BringAllToFront),
            ],
        },
        MenuSpec {
            name: "Help",
            entries: vec![item!("Keyboard Shortcuts", ShowHelp)],
        },
    ]
}

/// [`menu_bar`] as GPUI menus.
pub fn menus() -> Vec<Menu> {
    menu_bar()
        .into_iter()
        .map(|spec| {
            let items: Vec<MenuItem> = spec
                .entries
                .into_iter()
                .map(|entry| match entry {
                    MenuEntry::Action { title, action } => MenuItem::Action {
                        name: title.into(),
                        action: action(),
                        os_action: None,
                        checked: false,
                        disabled: false,
                    },
                    MenuEntry::Separator => MenuItem::separator(),
                    MenuEntry::Services => {
                        MenuItem::os_submenu("Services", SystemMenuType::Services)
                    }
                })
                .collect();
            Menu::new(spec.name).items(items)
        })
        .collect()
}

/// The key GPUI shows next to a menu item for `action` (display form), as
/// `create_menu_item` computes it at the pinned GPUI rev: the last binding
/// of the action whose context matches an empty context stack.
pub fn key_equivalent(action: &dyn Action, cx: &App) -> Option<String> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let binding = keymap
        .bindings_for_action_in_context(action, &[])
        .next_back()?;
    let keys: Vec<String> = binding
        .keystrokes()
        .iter()
        .map(|k| k.inner().unparse(gpui::OperatingSystem::Mac))
        .collect();
    Some(keymap::display_keys(&keys.join(" ")))
}

/// Marks that the menus were set (so [`refresh`] does not create a menu bar
/// where there was none, e.g. in tests that never installed one).
pub struct MenusInstalled;
impl Global for MenusInstalled {}

/// Set the menus again after the keymap changed, so key equivalents follow
/// the user's rebinding.
pub fn refresh(cx: &mut App) {
    if cx.has_global::<MenusInstalled>() {
        cx.set_menus(menus());
    }
}

/// Set the menu bar (called by `app::install_menus`).
pub fn install(cx: &mut App) {
    cx.set_global(MenusInstalled);
    cx.set_menus(menus());
}
