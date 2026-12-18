//! Actions and the default keymap. Owner: keymap agent.
//!
//! This file is the **contract between panes**: a pane handles the actions
//! that make sense for it with `.on_action(cx.listener(..))` on an element
//! that tracks its focus handle, and never needs to know which key (or
//! palette entry, or menu item) triggered it.
//!
//! ## Key contexts
//!
//! Set with `.key_context("..")` on the pane's root element (several
//! identifiers may be given, separated by spaces):
//!
//! | Context        | Set by                         | Meaning                                   |
//! |----------------|--------------------------------|-------------------------------------------|
//! | `Romail`       | shell root                     | always on the focus path                  |
//! | `MailNav`      | sidebar, thread list, reader   | single-letter shortcuts are live          |
//! | `Sidebar`      | sidebar                        |                                           |
//! | `ThreadList`   | thread list                    |                                           |
//! | `Reader`       | reader                         |                                           |
//! | `Composer`     | composer                       |                                           |
//! | `TextInput`    | every text field               | letters type text; no `MailNav` shortcuts |
//! | `Modal`        | palette, search, pickers, help | `escape` closes, `enter` confirms         |
//! | `AiPanel`      | AI panel                       |                                           |
//!
//! Single-letter bindings are scoped to `MailNav` so they can never fire
//! while a text field has focus (a text field must not be inside a `MailNav`
//! element; overlays are siblings of the panes, not children).

use gpui::{Action, App, KeyBinding, actions};

/// Context names (see the table above).
pub mod context {
    pub const ROOT: &str = "Romail";
    pub const MAIL_NAV: &str = "MailNav";
    pub const SIDEBAR: &str = "Sidebar";
    pub const THREAD_LIST: &str = "ThreadList";
    pub const READER: &str = "Reader";
    pub const COMPOSER: &str = "Composer";
    pub const TEXT_INPUT: &str = "TextInput";
    pub const MODAL: &str = "Modal";
    pub const AI_PANEL: &str = "AiPanel";
    /// The MCP confirmation dialog. `cmd-enter` approves; plain `enter`
    /// deliberately does not (the dialog must not also set `Modal`'s
    /// `Confirm` to approve).
    pub const MCP_CONFIRM: &str = "McpConfirm";
}

actions!(
    romail,
    [
        // ---- application ----
        Quit,
        OpenSettings,
        ShowHelp,
        ToggleCommandPalette,
        ToggleAiPanel,
        SyncNow,
        AddAccount,
        SwitchToAllAccounts,
        NextAccount,
        PrevAccount,
        /// `cmd-alt-p`: debug overlay with frame build time and fps.
        TogglePerfOverlay,
        /// `cmd-alt-t`: cycle System → Light → Dark.
        ToggleTheme,
        // ---- generic ----
        /// `escape`: close the topmost overlay / leave the reader / clear selection.
        Cancel,
        /// `enter` in modals and pickers.
        Confirm,
        Undo,
        FocusNextPane,
        FocusPrevPane,
        // ---- navigation (lists, reader, sidebar) ----
        SelectNext,
        SelectPrev,
        SelectFirst,
        SelectLast,
        PageDown,
        PageUp,
        /// `enter` / `o`: open the selected thread (or activate the selected sidebar row).
        OpenSelected,
        /// `u`: back to the thread list.
        BackToList,
        NextMessage,
        PrevMessage,
        GoToInbox,
        GoToStarred,
        GoToDrafts,
        GoToSent,
        GoToAllMail,
        GoToTrash,
        /// `g l`: label picker (account label tree + shared labels).
        GoToLabel,
        /// `right` / `left` in the sidebar: expand / collapse a nested label
        /// (on a leaf, `left` jumps to the parent).
        ExpandItem,
        CollapseItem,
        // ---- labels, accounts ----
        ManageLabels,
        NewLabel,
        ManageSharedLabels,
        NewSharedLabel,
        EditAccountTag,
        // ---- MCP server, notifications, one-time codes ----
        OpenMcpSettings,
        CopyMcpToken,
        CopyMcpConfig,
        /// `cmd-enter` in the MCP confirmation dialog.
        ApproveConfirmation,
        OpenNotificationSettings,
        ToggleQuietHours,
        /// `cmd-shift-v`: copy the most recent one-time code again (only
        /// while it is still fresh).
        CopyLastCode,
        // ---- search ----
        Search,
        // ---- thread actions (apply to the selection, else the cursor row / open thread) ----
        Archive,
        Trash,
        MarkSpam,
        ToggleStar,
        MarkUnread,
        MarkRead,
        ToggleImportant,
        ApplyLabel,
        MoveTo,
        ToggleSelect,
        SelectAll,
        ClearSelection,
        // ---- composing ----
        Compose,
        Reply,
        ReplyAll,
        Forward,
        Send,
        DiscardDraft,
        /// Continue the draft of the open (or selected) conversation.
        EditDraft,
        AttachFile,
        ToggleCcBcc,
        // ---- AI ----
        AiSummarize,
        AiDraftReply,
        AiAsk,
        AiTriage,
        AiRewrite,
        AiSearch,
        AiCancel,
    ]
);

/// `cmd-1` .. `cmd-9`: switch to the account at `index` (0-based).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = romail, no_json)]
pub struct SwitchAccount {
    pub index: usize,
}

/// Grouping for the `?` help overlay and the command palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Section {
    Application,
    Navigation,
    Actions,
    Compose,
    Ai,
    Labels,
    Integrations,
}

impl Section {
    pub fn title(self) -> &'static str {
        match self {
            Section::Application => "Application",
            Section::Navigation => "Navigation",
            Section::Actions => "Threads",
            Section::Compose => "Compose",
            Section::Ai => "AI",
            Section::Labels => "Labels & accounts",
            Section::Integrations => "Agents & notifications",
        }
    }
}

/// One default shortcut: source of truth for `bind_keys`, the help overlay
/// and the command palette's shortcut hints.
pub struct Shortcut {
    /// GPUI keystroke syntax; space-separated for sequences (`"g i"`).
    /// Empty for a palette-only command (see [`palette_commands`]).
    pub keys: &'static str,
    /// Key-context predicate; `None` = anywhere.
    pub context: Option<&'static str>,
    pub title: &'static str,
    pub section: Section,
    /// Hidden from help/palette (aliases such as arrow keys).
    pub alias: bool,
    make_binding: fn(&'static str, Option<&str>) -> KeyBinding,
    make_action: fn() -> Box<dyn Action>,
}

impl Shortcut {
    pub fn binding(&self) -> KeyBinding {
        (self.make_binding)(self.keys, self.context)
    }
    /// A fresh instance of the action (for palette dispatch).
    pub fn action(&self) -> Box<dyn Action> {
        (self.make_action)()
    }
    /// Human form of the keys for display: `cmd-enter` -> `⌘↵`, `g i` -> `g i`.
    pub fn display_keys(&self) -> String {
        display_keys(self.keys)
    }
}

/// Human form of GPUI keystroke syntax: `"cmd-enter"` -> `⌘↵`,
/// `"g i"` -> `g i` (keystrokes of a sequence stay space-separated).
pub fn display_keys(keys: &str) -> String {
    keys.split(' ')
        .filter(|k| !k.is_empty())
        .map(display_keystroke)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The display form of the first non-alias default shortcut bound to an
/// action with this name (`"romail::Archive"`), for tooltips and menus.
pub fn display_keys_for(action_name: &str) -> Option<String> {
    default_shortcuts()
        .iter()
        .find(|s| !s.alias && s.action().name() == action_name)
        .map(Shortcut::display_keys)
}

fn display_keystroke(keystroke: &str) -> String {
    let mut out = String::new();
    let parts: Vec<&str> = keystroke.split('-').collect();
    // A trailing empty part means the key itself is `-`.
    let (modifiers, key) = match parts.split_last() {
        Some((last, rest)) if !last.is_empty() => (rest, *last),
        _ => (&parts[..parts.len().saturating_sub(2)], "-"),
    };
    for m in modifiers {
        out.push_str(match *m {
            "cmd" => "⌘",
            "shift" => "⇧",
            "alt" => "⌥",
            "ctrl" => "⌃",
            other => other,
        });
    }
    out.push_str(match key {
        "enter" => "↵",
        "escape" => "esc",
        "backspace" => "⌫",
        "up" => "↑",
        "down" => "↓",
        "left" => "←",
        "right" => "→",
        "space" => "space",
        "tab" => "⇥",
        other => other,
    });
    out
}

macro_rules! shortcut {
    ($keys:literal, $ctx:expr, $action:expr, $title:literal, $section:ident) => {
        shortcut!(@build $keys, $ctx, $action, $title, $section, false)
    };
    (alias $keys:literal, $ctx:expr, $action:expr, $title:literal, $section:ident) => {
        shortcut!(@build $keys, $ctx, $action, $title, $section, true)
    };
    (@build $keys:literal, $ctx:expr, $action:expr, $title:literal, $section:ident, $alias:expr) => {
        Shortcut {
            keys: $keys,
            context: $ctx,
            title: $title,
            section: Section::$section,
            alias: $alias,
            make_binding: |keys, ctx| KeyBinding::new(keys, $action, ctx),
            make_action: || Box::new($action),
        }
    };
}

/// The default keymap (Gmail / Superhuman style).
pub fn default_shortcuts() -> Vec<Shortcut> {
    const NAV: Option<&str> = Some(context::MAIL_NAV);
    const LIST_OR_READER: Option<&str> = Some("ThreadList || Reader");
    const READER: Option<&str> = Some(context::READER);
    const COMPOSER: Option<&str> = Some(context::COMPOSER);
    const MODAL: Option<&str> = Some(context::MODAL);
    const ROOT: Option<&str> = Some(context::ROOT);
    vec![
        // ---- application (work everywhere, including inside text fields) ----
        shortcut!("cmd-q", None, Quit, "Quit Romail", Application),
        shortcut!("cmd-,", None, OpenSettings, "Settings", Application),
        shortcut!(
            "cmd-k",
            None,
            ToggleCommandPalette,
            "Command palette",
            Application
        ),
        shortcut!("cmd-j", None, ToggleAiPanel, "AI panel", Ai),
        shortcut!("cmd-r", None, SyncNow, "Sync now", Application),
        shortcut!(
            "cmd-1",
            None,
            SwitchAccount { index: 0 },
            "Switch to account 1–9",
            Application
        ),
        shortcut!(alias "cmd-2", None, SwitchAccount { index: 1 }, "Switch to account 2", Application),
        shortcut!(alias "cmd-3", None, SwitchAccount { index: 2 }, "Switch to account 3", Application),
        shortcut!(alias "cmd-4", None, SwitchAccount { index: 3 }, "Switch to account 4", Application),
        shortcut!(alias "cmd-5", None, SwitchAccount { index: 4 }, "Switch to account 5", Application),
        shortcut!(alias "cmd-6", None, SwitchAccount { index: 5 }, "Switch to account 6", Application),
        shortcut!(alias "cmd-7", None, SwitchAccount { index: 6 }, "Switch to account 7", Application),
        shortcut!(alias "cmd-8", None, SwitchAccount { index: 7 }, "Switch to account 8", Application),
        shortcut!(alias "cmd-9", None, SwitchAccount { index: 8 }, "Switch to account 9", Application),
        shortcut!(
            "cmd-0",
            None,
            SwitchToAllAccounts,
            "All accounts",
            Application
        ),
        shortcut!(
            "cmd-alt-p",
            None,
            TogglePerfOverlay,
            "Toggle performance overlay",
            Application
        ),
        shortcut!(
            "cmd-alt-t",
            None,
            ToggleTheme,
            "Switch theme (system / light / dark)",
            Application
        ),
        shortcut!("cmd-n", None, Compose, "Compose", Compose),
        shortcut!("cmd-z", ROOT, Undo, "Undo", Actions),
        shortcut!("?", NAV, ShowHelp, "Keyboard shortcuts", Application),
        // ---- generic ----
        shortcut!("escape", ROOT, Cancel, "Close / back", Navigation),
        shortcut!(alias "enter", MODAL, Confirm, "Confirm", Navigation),
        shortcut!("tab", NAV, FocusNextPane, "Next pane", Navigation),
        shortcut!("shift-tab", NAV, FocusPrevPane, "Previous pane", Navigation),
        // ---- navigation ----
        shortcut!("j", NAV, SelectNext, "Next", Navigation),
        shortcut!("k", NAV, SelectPrev, "Previous", Navigation),
        shortcut!(alias "down", NAV, SelectNext, "Next", Navigation),
        shortcut!(alias "up", NAV, SelectPrev, "Previous", Navigation),
        shortcut!(alias "down", MODAL, SelectNext, "Next", Navigation),
        shortcut!(alias "up", MODAL, SelectPrev, "Previous", Navigation),
        shortcut!("g g", NAV, SelectFirst, "Jump to top", Navigation),
        shortcut!("shift-g", NAV, SelectLast, "Jump to bottom", Navigation),
        shortcut!(alias "home", NAV, SelectFirst, "Jump to top", Navigation),
        shortcut!(alias "end", NAV, SelectLast, "Jump to bottom", Navigation),
        shortcut!("space", NAV, PageDown, "Page down", Navigation),
        shortcut!("shift-space", NAV, PageUp, "Page up", Navigation),
        shortcut!(alias "pagedown", NAV, PageDown, "Page down", Navigation),
        shortcut!(alias "pageup", NAV, PageUp, "Page up", Navigation),
        shortcut!("enter", NAV, OpenSelected, "Open", Navigation),
        shortcut!(alias "o", NAV, OpenSelected, "Open", Navigation),
        shortcut!("u", NAV, BackToList, "Back to list", Navigation),
        shortcut!("n", READER, NextMessage, "Next message", Navigation),
        shortcut!("p", READER, PrevMessage, "Previous message", Navigation),
        shortcut!("g i", NAV, GoToInbox, "Go to Inbox", Navigation),
        shortcut!("g s", NAV, GoToStarred, "Go to Starred", Navigation),
        shortcut!("g d", NAV, GoToDrafts, "Go to Drafts", Navigation),
        shortcut!("g t", NAV, GoToSent, "Go to Sent", Navigation),
        shortcut!("g a", NAV, GoToAllMail, "Go to All Mail", Navigation),
        shortcut!("g l", NAV, GoToLabel, "Go to label…", Navigation),
        shortcut!(
            "right",
            Some(context::SIDEBAR),
            ExpandItem,
            "Expand label",
            Navigation
        ),
        shortcut!(
            "left",
            Some(context::SIDEBAR),
            CollapseItem,
            "Collapse label",
            Navigation
        ),
        shortcut!("/", NAV, Search, "Search", Navigation),
        // ---- thread actions ----
        shortcut!("e", LIST_OR_READER, Archive, "Archive", Actions),
        shortcut!("#", LIST_OR_READER, Trash, "Move to Trash", Actions),
        shortcut!("!", LIST_OR_READER, MarkSpam, "Report spam", Actions),
        shortcut!("s", LIST_OR_READER, ToggleStar, "Star / unstar", Actions),
        shortcut!(
            "shift-u",
            LIST_OR_READER,
            MarkUnread,
            "Mark unread",
            Actions
        ),
        shortcut!("shift-i", LIST_OR_READER, MarkRead, "Mark read", Actions),
        shortcut!("l", LIST_OR_READER, ApplyLabel, "Label…", Actions),
        shortcut!("v", LIST_OR_READER, MoveTo, "Move to…", Actions),
        shortcut!(
            "x",
            Some(context::THREAD_LIST),
            ToggleSelect,
            "Select thread",
            Actions
        ),
        shortcut!(
            "cmd-a",
            Some(context::THREAD_LIST),
            SelectAll,
            "Select all",
            Actions
        ),
        shortcut!("z", NAV, Undo, "Undo", Actions),
        // ---- composing ----
        shortcut!("c", NAV, Compose, "Compose", Compose),
        shortcut!("r", LIST_OR_READER, Reply, "Reply", Compose),
        shortcut!("a", LIST_OR_READER, ReplyAll, "Reply all", Compose),
        shortcut!("f", LIST_OR_READER, Forward, "Forward", Compose),
        shortcut!("cmd-enter", COMPOSER, Send, "Send", Compose),
        shortcut!(
            "cmd-shift-backspace",
            COMPOSER,
            DiscardDraft,
            "Discard draft",
            Compose
        ),
        shortcut!("cmd-shift-a", COMPOSER, AttachFile, "Attach file", Compose),
        shortcut!("cmd-shift-c", COMPOSER, ToggleCcBcc, "Show Cc/Bcc", Compose),
        // ---- AI ----
        shortcut!("cmd-shift-s", ROOT, AiSummarize, "Summarize thread", Ai),
        shortcut!("cmd-shift-r", ROOT, AiDraftReply, "Draft reply with AI", Ai),
        shortcut!("cmd-shift-k", ROOT, AiSearch, "Search with AI", Ai),
        // ---- labels ----
        shortcut!("cmd-shift-l", ROOT, ManageLabels, "Manage labels", Labels),
        shortcut!("cmd-shift-n", ROOT, NewLabel, "New label…", Labels),
        // ---- MCP, one-time codes ----
        shortcut!(
            "cmd-enter",
            Some(context::MCP_CONFIRM),
            ApproveConfirmation,
            "Approve agent request",
            Integrations
        ),
        shortcut!(
            "cmd-shift-v",
            ROOT,
            CopyLastCode,
            "Copy last one-time code",
            Integrations
        ),
    ]
}

/// Commands without a default key: listed in the command palette only.
pub fn palette_commands() -> Vec<Shortcut> {
    vec![
        shortcut!("", None, ManageSharedLabels, "Manage shared labels", Labels),
        shortcut!("", None, NewSharedLabel, "New shared label…", Labels),
        shortcut!("", None, EditAccountTag, "Edit account tag…", Labels),
        shortcut!("", None, AddAccount, "Add account…", Application),
        shortcut!("", None, EditDraft, "Edit draft", Compose),
        shortcut!(
            "",
            None,
            ToggleImportant,
            "Mark important / not important",
            Actions
        ),
        shortcut!(
            "",
            None,
            OpenMcpSettings,
            "MCP server settings",
            Integrations
        ),
        shortcut!("", None, CopyMcpToken, "Copy MCP token", Integrations),
        shortcut!(
            "",
            None,
            CopyMcpConfig,
            "Copy MCP client config",
            Integrations
        ),
        shortcut!(
            "",
            None,
            OpenNotificationSettings,
            "Notification settings",
            Integrations
        ),
        shortcut!(
            "",
            None,
            ToggleQuietHours,
            "Toggle quiet hours",
            Integrations
        ),
    ]
}

/// Everything the command palette lists: the default shortcuts (without
/// aliases) followed by the palette-only commands.
pub fn all_commands() -> Vec<Shortcut> {
    default_shortcuts()
        .into_iter()
        .filter(|s| !s.alias)
        .chain(palette_commands())
        .collect()
}

/// Install the default keymap. Call once at startup, before opening windows.
pub fn bind_default_keys(cx: &mut App) {
    cx.bind_keys(default_shortcuts().iter().map(Shortcut::binding));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_shortcut_builds_a_binding_and_an_action() {
        let shortcuts = default_shortcuts();
        assert!(shortcuts.len() > 60);
        for s in &shortcuts {
            // `KeyBinding::new` panics on an unparsable keystroke or context.
            let binding = s.binding();
            assert_eq!(
                binding.keystrokes().len(),
                s.keys.split(' ').count(),
                "{}",
                s.keys
            );
            assert_eq!(binding.action().name(), s.action().name(), "{}", s.keys);
            assert!(!s.title.is_empty());
        }
    }

    #[test]
    fn no_duplicate_key_in_the_same_context() {
        let mut seen = HashSet::new();
        for s in default_shortcuts() {
            assert!(
                seen.insert((s.keys, s.context)),
                "duplicate binding {} in {:?}",
                s.keys,
                s.context
            );
        }
    }

    #[test]
    fn single_letter_shortcuts_are_never_global() {
        for s in default_shortcuts() {
            let first = s.keys.split(' ').next().unwrap();
            let has_command_modifier = first.contains("cmd-") || first.contains("ctrl-");
            if !has_command_modifier {
                assert!(
                    s.context.is_some(),
                    "`{}` would fire while typing in a text field; give it a context",
                    s.keys
                );
            }
        }
    }

    #[test]
    fn required_default_keymap_is_present() {
        let shortcuts = default_shortcuts();
        let name_of = |keys: &str| -> Vec<String> {
            shortcuts
                .iter()
                .filter(|s| s.keys == keys)
                .map(|s| s.action().name().to_string())
                .collect()
        };
        for (keys, action) in [
            ("j", "romail::SelectNext"),
            ("k", "romail::SelectPrev"),
            ("enter", "romail::OpenSelected"),
            ("o", "romail::OpenSelected"),
            ("u", "romail::BackToList"),
            ("e", "romail::Archive"),
            ("#", "romail::Trash"),
            ("r", "romail::Reply"),
            ("a", "romail::ReplyAll"),
            ("f", "romail::Forward"),
            ("c", "romail::Compose"),
            ("/", "romail::Search"),
            ("cmd-k", "romail::ToggleCommandPalette"),
            ("g i", "romail::GoToInbox"),
            ("g s", "romail::GoToStarred"),
            ("g d", "romail::GoToDrafts"),
            ("s", "romail::ToggleStar"),
            ("shift-u", "romail::MarkUnread"),
            ("l", "romail::ApplyLabel"),
            ("v", "romail::MoveTo"),
            ("x", "romail::ToggleSelect"),
            ("cmd-1", "romail::SwitchAccount"),
            ("cmd-9", "romail::SwitchAccount"),
            ("cmd-enter", "romail::Send"),
            ("escape", "romail::Cancel"),
            ("?", "romail::ShowHelp"),
            ("cmd-j", "romail::ToggleAiPanel"),
            ("g l", "romail::GoToLabel"),
            ("right", "romail::ExpandItem"),
            ("left", "romail::CollapseItem"),
            ("cmd-shift-l", "romail::ManageLabels"),
            ("cmd-shift-n", "romail::NewLabel"),
            ("cmd-shift-v", "romail::CopyLastCode"),
        ] {
            assert!(
                name_of(keys).iter().any(|n| n == action),
                "{keys} should map to {action}"
            );
        }
    }

    #[test]
    fn approving_an_agent_request_needs_cmd_enter_in_its_own_context() {
        let shortcuts = default_shortcuts();
        let approve: Vec<&Shortcut> = shortcuts
            .iter()
            .filter(|s| s.action().name() == "romail::ApproveConfirmation")
            .collect();
        assert_eq!(approve.len(), 1);
        assert_eq!(approve[0].keys, "cmd-enter");
        assert_eq!(approve[0].context, Some(context::MCP_CONFIRM));
    }

    #[test]
    fn palette_only_commands_have_no_key_and_do_not_repeat_shortcuts() {
        let bound: HashSet<String> = default_shortcuts()
            .iter()
            .map(|s| s.action().name().to_string())
            .collect();
        let extra = palette_commands();
        assert!(extra.len() >= 8);
        let mut titles = HashSet::new();
        for command in &extra {
            assert!(command.keys.is_empty());
            assert!(command.display_keys().is_empty());
            assert!(
                !bound.contains(command.action().name()),
                "{} already has a key",
                command.title
            );
            assert!(titles.insert(command.title));
        }
        assert_eq!(
            all_commands().len(),
            default_shortcuts().iter().filter(|s| !s.alias).count() + extra.len()
        );
    }

    #[test]
    fn keys_are_displayed_with_mac_symbols() {
        let shortcuts = default_shortcuts();
        let display = |keys: &str| {
            shortcuts
                .iter()
                .find(|s| s.keys == keys)
                .map(Shortcut::display_keys)
                .unwrap()
        };
        assert_eq!(display("cmd-enter"), "⌘↵");
        assert_eq!(display("cmd-shift-backspace"), "⌘⇧⌫");
        assert_eq!(display("g i"), "g i");
        assert_eq!(display("shift-u"), "⇧u");
        assert_eq!(display("escape"), "esc");
        assert_eq!(display_keystroke("cmd--"), "⌘-");
        assert_eq!(display_keystroke("-"), "-");
        assert_eq!(display_keys("cmd-k"), "⌘k");
        assert_eq!(display_keys("g  i"), "g i");
        assert_eq!(display_keys_for("romail::Archive").as_deref(), Some("e"));
        assert_eq!(
            display_keys_for("romail::GoToInbox").as_deref(),
            Some("g i")
        );
        assert_eq!(display_keys_for("romail::NoSuchAction"), None);
    }
}
