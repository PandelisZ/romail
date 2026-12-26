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
//! | `RumoMail`       | shell root                     | always on the focus path                  |
//! | `MailNav`      | sidebar, thread list, reader   | single-letter shortcuts are live          |
//! | `Sidebar`      | sidebar                        |                                           |
//! | `ThreadList`   | thread list                    |                                           |
//! | `Reader`       | reader                         |                                           |
//! | `Composer`     | composer                       |                                           |
//! | `TextInput`    | every text field               | letters type text; no `MailNav` shortcuts |
//! | `Modal`        | palette, search, pickers, help | `escape` closes, `enter` confirms         |
//! | `AiPanel`      | AI panel                       |                                           |
//! | `Canvas`       | canvas, block navigation mode  | **(Round 4)** block keys; a block being   |
//! |                |                                | edited is a `TextInput` (no `Canvas`)     |
//!
//! Single-letter bindings are scoped to `MailNav` so they can never fire
//! while a text field has focus (a text field must not be inside a `MailNav`
//! element; overlays are siblings of the panes, not children).

use gpui::{
    Action, App, Global, KeyBinding, KeyBindingContextPredicate, KeyBindingMetaIndex, Keystroke,
    actions,
};
use rumomail_core::keys::{self, BindingSpec, ConflictKind, KeymapOverrides};
use std::borrow::Cow;
use std::cell::RefCell;

/// Context names (see the table above).
pub mod context {
    pub const ROOT: &str = "RumoMail";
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
    /// **(Round 4)** The canvas in block-navigation mode (owner canvas-ui).
    /// The canvas root element sets `MailNav` (so `j`/`k`/`g g`/`space`, `c`
    /// and the go-to keys keep working) and the block list **inside it** sets
    /// `Canvas`, so the deeper `Canvas` bindings (`i`, `/`, `enter`, `x`, `z`,
    /// …) win over `MailNav`'s; the thread actions (`e`, `#`, `r`, `a`, `s`,
    /// `h`, …) are bound to `ThreadList || Reader || Canvas` and act on the
    /// focused thread embed. While a block is edited its text field
    /// has focus and is a sibling overlay of the block list, not a child of
    /// a `MailNav` element.
    pub const CANVAS: &str = "Canvas";
}

actions!(
    rumomail,
    [
        // ---- application ----
        Quit,
        OpenSettings,
        ShowHelp,
        ToggleCommandPalette,
        /// `cmd-p`: the quick prompt, a floating bar to search mail or ask
        /// the assistant (`ui::quick_prompt`).
        ToggleQuickPrompt,
        ToggleAiPanel,
        /// The Assistant panel's close button (audit A13); no key of its
        /// own (`cmd-j` closes the focused panel).
        CloseAiPanel,
        SyncNow,
        AddAccount,
        SwitchToAllAccounts,
        NextAccount,
        PrevAccount,
        /// `cmd-alt-p`: debug overlay with frame build time and fps.
        TogglePerfOverlay,
        /// `cmd-alt-t`: cycle System → Light → Dark.
        ToggleTheme,
        /// `cmd-shift-alt-t`: cycle colour theme (Default, Paper, Nord, Forest, Rosé Pine, custom).
        CycleColorTheme,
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
        /// `n` past a conversation's last message: the list's next
        /// conversation, opened in the reader (unbound; the reader sends it).
        NextConversation,
        /// `p` before a conversation's first message: the previous one.
        PrevConversation,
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
        /// `alt-up` / `alt-down` in the sidebar: move the entry under the
        /// cursor (mailboxes and accounts).
        MoveItemUp,
        MoveItemDown,
        /// `shift-f10`: the right-click menu of the cursor row (sidebar,
        /// conversation list, Contacts) or of the highlighted suggestion
        /// or last chip in a recipient field.
        ShowContextMenu,
        // ---- labels, accounts ----
        ManageLabels,
        NewLabel,
        /// Choose the AI that RumoMail uses.
        ConnectAssistant,
        /// The "New channel" dialog (or the one that sets channels up).
        NewChannel,
        ManageSharedLabels,
        NewSharedLabel,
        EditAccountTag,
        /// The rumomail.com account: sign in, or its settings.
        SyncSettings,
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
        /// `shift-c`: put the conversation in a channel (similar mail follows).
        MoveToChannel,
        ToggleSelect,
        SelectAll,
        ClearSelection,
        /// Check every conversation of the cursor's day section ("Today",
        /// "Yesterday", …) in the conversation list (palette).
        SelectDay,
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
        // ---- round 3: snooze, mute, outbox, contacts, print ----
        /// `h`: snooze the selected conversations (presets + custom time).
        Snooze,
        /// `shift-h`: bring a snoozed conversation back now.
        Unsnooze,
        /// `m`: mute / unmute the conversation.
        ToggleMute,
        /// `g z`: the Snoozed list.
        GoToSnoozed,
        /// `g o`: the Outbox (failed and waiting changes, scheduled sends).
        GoToOutbox,
        /// `g c`: contacts, ranked by how often you write to them.
        GoToContacts,
        /// `shift-r`: reply inline, under the message in the reader.
        ReplyInline,
        /// `cmd-shift-p`: print the conversation / save it as PDF.
        Print,
        /// `shift-d` in the reader: in dark mode, keep the sender of the
        /// message in its original colours, or darken its mail again
        /// (remembered per sender).
        ToggleOriginalColors,
        /// Unsubscribe from the open message's mailing list (asks first).
        Unsubscribe,
        /// Block the sender of the open (or selected) conversation.
        BlockSender,
        /// A18: make the person on screen (the contact whose mail is listed,
        /// else the sender of the open conversation) a VIP, or no longer
        /// one. A VIP's new mail always notifies.
        ToggleVip,
        /// `cmd-shift-i`: the contact sheet (the user's notes, company,
        /// tags and the correspondence) of the person in focus: the
        /// highlighted suggestion or last chip in a recipient field, the
        /// contact under the cursor in Contacts, the person whose mail is
        /// listed, else the sender of the conversation under the cursor.
        ContactDetails,
        /// Retry every failed change in the Outbox.
        RetryAllFailed,
        // ---- round 3: rich text and send later (composer) ----
        FormatBold,
        FormatItalic,
        FormatUnderline,
        FormatStrikethrough,
        FormatNumberedList,
        FormatBulletedList,
        FormatQuote,
        FormatCode,
        /// `cmd-shift-u`: insert or edit a link (`cmd-k` stays the palette).
        InsertLink,
        /// `cmd-shift-enter`: send later…
        SendLater,
        // ---- round 3: settings destinations (palette) ----
        /// Settings > Rules: Gmail filters.
        ManageFilters,
        /// Settings > Rules: the vacation responder.
        VacationResponder,
        /// Settings > Rules: blocked senders.
        ManageBlockedSenders,
        /// Settings > Shortcuts: rebind keys.
        CustomizeShortcuts,
        /// Settings > Sidebar: order and hide the sidebar's entries.
        CustomizeSidebar,
        /// Settings > Accounts: how much mail to keep on this Mac.
        MailToKeep,
        /// Pause or resume downloading older mail (all accounts).
        ToggleBackfillPaused,
        /// Change the app password or server settings of the current account.
        EditConnection,
        // ---- round 4 (ARCHITECTURE.md section 21; handlers by the owners
        // in section 22, wired by the integrator) ----
        /// `g b`: the Canvas (today's briefing). Owner canvas-ui.
        GoToCanvas,
        /// `g w`: the Waiting-for-reply view (audit A16). Owner app-items.
        GoToWaiting,
        /// `cmd-ctrl-s`: show / hide the sidebar (audit A8). Owner app-items.
        ToggleSidebar,
        /// RumoMail > Check for Updates… (Sparkle). Owner updater + integrator.
        CheckForUpdates,
        /// RumoMail > About RumoMail (audit A4). Owner app-items.
        ShowAbout,
        /// `cmd-h` / `cmd-alt-h` / Show All (audit A4). Owner app-items.
        HideApp,
        HideOthers,
        ShowAll,
        /// Window menu (audit A4). Owner app-items.
        Minimize,
        Zoom,
        BringAllToFront,
        /// Copy a `rumomail://` link to the selected conversation (A6).
        CopyThreadLink,
        /// Open at login on / off (audit A2). Owner engine-items.
        ToggleOpenAtLogin,
        /// Make RumoMail the default mail app (audit A3). Owner app-items.
        MakeDefaultMailApp,
        // ---- round 4: canvas (owner canvas-ui; context `Canvas`) ----
        /// `i`: ask the agent here (inserts an Ask block after the focused
        /// block). `a` stays Reply all, as on a thread embed.
        CanvasAsk,
        /// `/`: the insert-block menu (slash menu) after the focused block.
        CanvasInsertBlock,
        /// `enter` on a block: edit it (text blocks) or open it (thread embeds).
        CanvasActivate,
        /// `x`: tick / untick the focused to-do.
        CanvasToggleTodo,
        /// `alt-up` / `alt-down`: move the focused block.
        CanvasMoveBlockUp,
        CanvasMoveBlockDown,
        /// `cmd-backspace`: delete the focused block.
        CanvasDeleteBlock,
        /// `z` on an "actions taken" entry: undo what the agent did.
        CanvasUndoAction,
        /// `cmd-.`: stop the running agent.
        CanvasStop,
        /// `[` / `]` / `t`: previous day, next day, today.
        CanvasPrevDay,
        CanvasNextDay,
        CanvasToday,
        /// Palette: regenerate today's briefing.
        CanvasRegenerate,
        /// Palette: a new blank canvas page.
        CanvasNewPage,
    ]
);

/// `cmd-2` .. `cmd-9`: switch to the account at `index` (0-based, sidebar
/// order; `cmd-1` is "All accounts", listed first).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = rumomail, no_json)]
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
    /// Human form of the **default** keys: `cmd-enter` -> `⌘↵`, `g i` -> `g i`.
    /// What the key is right now (after the user's changes) is
    /// [`effective_shortcuts`].
    pub fn display_keys(&self) -> String {
        display_keys(self.keys)
    }
    /// The stable action id (`"rumomail::Archive"`): the key of `[keymap]` in
    /// `config.toml`.
    pub fn id(&self) -> &'static str {
        self.action().name()
    }
    /// Whether the shortcut editor offers this row. Aliases stay as they
    /// are, and so do the per-account `cmd-2`…`cmd-9` (one action name with
    /// eight different payloads cannot be told apart by an action id).
    pub fn customizable(&self) -> bool {
        !self.alias && !self.keys.is_empty() && self.id() != SWITCH_ACCOUNT
    }
    /// This default as a [`BindingSpec`] (keys in the canonical spelling).
    pub fn spec(&self) -> BindingSpec {
        let shortcuts = platform_keys(self.keys);
        BindingSpec {
            action: self.id().to_owned(),
            keys: keys::normalize_keys(&shortcuts).unwrap_or_else(|_| shortcuts.into_owned()),
            context: self.context.map(str::to_owned),
        }
    }
}

const SWITCH_ACCOUNT: &str = "rumomail::SwitchAccount";

pub(crate) fn platform_keys(keys: &str) -> Cow<'_, str> {
    if cfg!(windows) && keys.contains("cmd-") {
        Cow::Owned(keys.replace("cmd-", "ctrl-"))
    } else {
        Cow::Borrowed(keys)
    }
}

pub(crate) fn primary_modifier(modifiers: gpui::Modifiers) -> bool {
    modifiers.platform || (cfg!(windows) && modifiers.control)
}

/// Register pane-specific bindings, with Control equivalents on Windows.
pub(crate) fn bind_local_keys(cx: &mut App, bindings: impl IntoIterator<Item = KeyBinding>) {
    #[cfg(windows)]
    let bindings = {
        use gpui::AsKeystroke;

        bindings
            .into_iter()
            .flat_map(|binding| {
                let strokes = binding.keystrokes();
                let uses_command = strokes.iter().any(|stroke| {
                    let modifiers = stroke.as_keystroke().modifiers;
                    modifiers.platform && !modifiers.control
                });
                let equivalent = uses_command
                    .then(|| {
                        let keys = strokes
                            .iter()
                            .map(|stroke| stroke.as_keystroke().unparse(gpui::OperatingSystem::Mac))
                            .collect::<Vec<_>>()
                            .join(" ");
                        KeyBinding::load(
                            &platform_keys(&keys),
                            binding.action().boxed_clone(),
                            binding.predicate(),
                            false,
                            binding.action_input(),
                            cx,
                        )
                        .ok()
                    })
                    .flatten();
                std::iter::once(binding).chain(equivalent)
            })
            .collect::<Vec<_>>()
    };
    cx.bind_keys(bindings);
}

/// Human form of GPUI keystroke syntax: `"cmd-enter"` -> `⌘↵`,
/// `"g i"` -> `g i` (keystrokes of a sequence stay space-separated).
pub fn display_keys(keys: &str) -> String {
    platform_keys(keys)
        .split(' ')
        .filter(|k| !k.is_empty())
        .map(display_keystroke)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The display form of the key that runs the action with this name
/// (`"rumomail::Archive"`) **right now**: the user's key if they changed it,
/// else the default. `None` when the action has no key (palette-only, or
/// unbound by the user). For tooltips, menus, button hints and help.
pub fn display_keys_for(action_name: &str) -> Option<String> {
    effective_shortcuts()
        .into_iter()
        .find(|s| !s.alias && s.action == action_name && !s.keys.is_empty())
        .map(|s| s.display_keys())
}

/// How many accounts have a key of their own: `cmd-2`…`cmd-9` (`cmd-1` is
/// "All accounts", first in the sidebar).
pub const NUMBERED_ACCOUNTS: usize = 8;

/// The key of the account at `index` (0-based, sidebar order): `⌘2` for the
/// first. `None` past the eighth.
pub fn switch_account_keys(index: usize) -> Option<String> {
    (index < NUMBERED_ACCOUNTS).then(|| display_keys(&format!("cmd-{}", index + 2)))
}

/// The keys of every account at once, for lists of shortcuts: `⌘2–⌘9`.
pub fn switch_account_range() -> String {
    format!(
        "{}–{}",
        display_keys("cmd-2"),
        display_keys(&format!("cmd-{}", NUMBERED_ACCOUNTS + 1))
    )
}

/// [`display_keys_for`] by action type: `keymap::hint::<Archive>()`.
/// Empty when the action has no key.
pub fn hint<A: Action + Default>() -> String {
    display_keys_for(A::default().name()).unwrap_or_default()
}

fn display_keystroke(keystroke: &str) -> String {
    let mut out = String::new();
    let parts: Vec<&str> = keystroke.split('-').collect();
    // A trailing empty part means the key itself is `-`.
    let (modifiers, key) = match parts.split_last() {
        Some((last, rest)) if !last.is_empty() => (rest, *last),
        _ => (&parts[..parts.len().saturating_sub(2)], "-"),
    };
    // One order whatever the spelling (`cmd-shift-a` and the canonical
    // `shift-cmd-a` of a saved override both read `⌘⇧a`).
    let labels = if cfg!(windows) {
        [
            ("ctrl", "Ctrl+"),
            ("alt", "Alt+"),
            ("cmd", "Win+"),
            ("shift", "Shift+"),
        ]
    } else {
        [("ctrl", "⌃"), ("alt", "⌥"), ("cmd", "⌘"), ("shift", "⇧")]
    };
    for (name, symbol) in labels {
        if modifiers.contains(&name) {
            out.push_str(symbol);
        }
    }
    for m in modifiers {
        if !matches!(*m, "ctrl" | "alt" | "cmd" | "shift") {
            out.push_str(m);
        }
    }
    if cfg!(windows) && !modifiers.is_empty() {
        let mut characters = key.chars();
        out.extend(characters.next().into_iter().flat_map(char::to_uppercase));
        out.push_str(characters.as_str());
        return out;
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
    // Round 4: thread actions also work on a focused thread embed in the
    // Canvas (same bindings, so the user's rebinding applies there too).
    const LIST_OR_READER: Option<&str> = Some("ThreadList || Reader || Canvas");
    const READER: Option<&str> = Some(context::READER);
    const COMPOSER: Option<&str> = Some(context::COMPOSER);
    const MODAL: Option<&str> = Some(context::MODAL);
    const ROOT: Option<&str> = Some(context::ROOT);
    const CANVAS: Option<&str> = Some(context::CANVAS);
    vec![
        // ---- application (work everywhere, including inside text fields) ----
        shortcut!("cmd-q", None, Quit, "Quit RumoMail", Application),
        shortcut!("cmd-,", None, OpenSettings, "Settings", Application),
        shortcut!(
            "cmd-k",
            None,
            ToggleCommandPalette,
            "Command palette",
            Application
        ),
        shortcut!("cmd-p", None, ToggleQuickPrompt, "Quick prompt", Ai),
        shortcut!("cmd-j", None, ToggleAiPanel, "AI panel", Ai),
        shortcut!("cmd-r", None, SyncNow, "Sync now", Application),
        // The numbers follow the sidebar: "All accounts" first, then the
        // accounts in order. `cmd-0` (the old key for "All accounts") stays
        // as an alias, bound first: the menu bar shows the binding bound
        // last, `cmd-1`.
        shortcut!(alias "cmd-0", None, SwitchToAllAccounts, "All accounts", Application),
        shortcut!(
            "cmd-1",
            None,
            SwitchToAllAccounts,
            "All accounts",
            Application
        ),
        shortcut!(
            "cmd-2",
            None,
            SwitchAccount { index: 0 },
            "Switch to account 1–8",
            Application
        ),
        shortcut!(alias "cmd-3", None, SwitchAccount { index: 1 }, "Switch to account 2", Application),
        shortcut!(alias "cmd-4", None, SwitchAccount { index: 2 }, "Switch to account 3", Application),
        shortcut!(alias "cmd-5", None, SwitchAccount { index: 3 }, "Switch to account 4", Application),
        shortcut!(alias "cmd-6", None, SwitchAccount { index: 4 }, "Switch to account 5", Application),
        shortcut!(alias "cmd-7", None, SwitchAccount { index: 5 }, "Switch to account 6", Application),
        shortcut!(alias "cmd-8", None, SwitchAccount { index: 6 }, "Switch to account 7", Application),
        shortcut!(alias "cmd-9", None, SwitchAccount { index: 7 }, "Switch to account 8", Application),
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
        shortcut!(
            "cmd-shift-alt-t",
            None,
            CycleColorTheme,
            "Next colour theme",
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
        // In the reader `j` / `k` go to the next / previous conversation
        // (the list's cursor follows), as in Gmail; the arrows and
        // `space` / `shift-space` scroll it. Bound after the `MailNav`
        // pair so they win in the reader.
        shortcut!(
            "j",
            READER,
            NextConversation,
            "Next conversation",
            Navigation
        ),
        shortcut!(
            "k",
            READER,
            PrevConversation,
            "Previous conversation",
            Navigation
        ),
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
        shortcut!(
            "n",
            READER,
            NextMessage,
            "Next message in this conversation (then the next conversation)",
            Navigation
        ),
        shortcut!(
            "p",
            READER,
            PrevMessage,
            "Previous message in this conversation (then the previous conversation)",
            Navigation
        ),
        shortcut!("g i", NAV, GoToInbox, "Go to Inbox", Navigation),
        shortcut!("g s", NAV, GoToStarred, "Go to Starred", Navigation),
        shortcut!("g d", NAV, GoToDrafts, "Go to Drafts", Navigation),
        shortcut!("g t", NAV, GoToSent, "Go to Sent", Navigation),
        shortcut!("g a", NAV, GoToAllMail, "Go to All Mail", Navigation),
        shortcut!("g l", NAV, GoToLabel, "Go to label…", Navigation),
        shortcut!("g z", NAV, GoToSnoozed, "Go to Snoozed", Navigation),
        shortcut!("g o", NAV, GoToOutbox, "Go to Outbox", Navigation),
        shortcut!("g c", NAV, GoToContacts, "Go to Contacts", Navigation),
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
        shortcut!(
            "alt-up",
            Some(context::SIDEBAR),
            MoveItemUp,
            "Move up in the sidebar",
            Navigation
        ),
        shortcut!(
            "alt-down",
            Some(context::SIDEBAR),
            MoveItemDown,
            "Move down in the sidebar",
            Navigation
        ),
        shortcut!(
            "shift-f10",
            Some("Sidebar || ThreadList || Composer"),
            ShowContextMenu,
            "Show the row's menu",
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
            "shift-c",
            LIST_OR_READER,
            MoveToChannel,
            "Move to channel…",
            Actions
        ),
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
        shortcut!("h", LIST_OR_READER, Snooze, "Snooze…", Actions),
        shortcut!("shift-h", LIST_OR_READER, Unsnooze, "Unsnooze", Actions),
        shortcut!("m", LIST_OR_READER, ToggleMute, "Mute / unmute", Actions),
        // No question asked: `z` undoes it.
        shortcut!(
            "shift-b",
            LIST_OR_READER,
            BlockSender,
            "Block sender",
            Actions
        ),
        shortcut!(
            "=",
            LIST_OR_READER,
            ToggleImportant,
            "Mark important / not important",
            Actions
        ),
        shortcut!(
            "cmd-shift-p",
            LIST_OR_READER,
            Print,
            "Print / save as PDF",
            Actions
        ),
        shortcut!(
            "shift-d",
            READER,
            ToggleOriginalColors,
            "Dark mode: show original colours / darken",
            Actions
        ),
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
        shortcut!("shift-r", READER, ReplyInline, "Reply inline", Compose),
        shortcut!(
            "cmd-shift-enter",
            COMPOSER,
            SendLater,
            "Send later…",
            Compose
        ),
        shortcut!("cmd-b", COMPOSER, FormatBold, "Bold", Compose),
        shortcut!("cmd-i", COMPOSER, FormatItalic, "Italic", Compose),
        shortcut!("cmd-u", COMPOSER, FormatUnderline, "Underline", Compose),
        shortcut!(
            "cmd-shift-x",
            COMPOSER,
            FormatStrikethrough,
            "Strikethrough",
            Compose
        ),
        shortcut!(
            "cmd-shift-7",
            COMPOSER,
            FormatNumberedList,
            "Numbered list",
            Compose
        ),
        shortcut!(
            "cmd-shift-8",
            COMPOSER,
            FormatBulletedList,
            "Bulleted list",
            Compose
        ),
        shortcut!("cmd-shift-9", COMPOSER, FormatQuote, "Quote", Compose),
        shortcut!("cmd-e", COMPOSER, FormatCode, "Inline code", Compose),
        shortcut!("cmd-shift-u", COMPOSER, InsertLink, "Insert link…", Compose),
        // ---- AI ----
        shortcut!("cmd-shift-s", ROOT, AiSummarize, "Summarize thread", Ai),
        shortcut!("cmd-shift-r", ROOT, AiDraftReply, "Draft reply with AI", Ai),
        shortcut!("cmd-shift-k", ROOT, AiSearch, "Search with AI", Ai),
        // ---- labels ----
        shortcut!("cmd-shift-l", ROOT, ManageLabels, "Manage labels", Labels),
        shortcut!("cmd-shift-n", ROOT, NewLabel, "New label…", Labels),
        shortcut!(
            "cmd-shift-i",
            ROOT,
            ContactDetails,
            "Contact details…",
            Actions
        ),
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
        // ---- round 4 ----
        shortcut!("g b", NAV, GoToCanvas, "Go to Canvas", Navigation),
        shortcut!("g w", NAV, GoToWaiting, "Go to Waiting", Navigation),
        shortcut!(
            "cmd-ctrl-s",
            None,
            ToggleSidebar,
            "Show / hide sidebar",
            Application
        ),
        shortcut!("cmd-h", None, HideApp, "Hide RumoMail", Application),
        shortcut!("cmd-alt-h", None, HideOthers, "Hide others", Application),
        shortcut!("cmd-m", None, Minimize, "Minimize", Application),
        // ---- round 4: canvas ----
        shortcut!("i", CANVAS, CanvasAsk, "Ask here…", Ai),
        shortcut!("/", CANVAS, CanvasInsertBlock, "Insert block…", Ai),
        shortcut!("enter", CANVAS, CanvasActivate, "Edit / open block", Ai),
        shortcut!("x", CANVAS, CanvasToggleTodo, "Tick / untick to-do", Ai),
        shortcut!("alt-up", CANVAS, CanvasMoveBlockUp, "Move block up", Ai),
        shortcut!(
            "alt-down",
            CANVAS,
            CanvasMoveBlockDown,
            "Move block down",
            Ai
        ),
        shortcut!(
            "cmd-backspace",
            CANVAS,
            CanvasDeleteBlock,
            "Delete block",
            Ai
        ),
        shortcut!("z", CANVAS, CanvasUndoAction, "Undo agent action", Ai),
        shortcut!("cmd-.", CANVAS, CanvasStop, "Stop the agent", Ai),
        shortcut!("[", CANVAS, CanvasPrevDay, "Previous day", Ai),
        shortcut!("]", CANVAS, CanvasNextDay, "Next day", Ai),
        shortcut!("t", CANVAS, CanvasToday, "Today", Ai),
    ]
}

/// Commands without a default key: listed in the command palette only.
pub fn palette_commands() -> Vec<Shortcut> {
    vec![
        shortcut!("", None, ManageSharedLabels, "Manage shared labels", Labels),
        shortcut!("", None, NewSharedLabel, "New shared label…", Labels),
        shortcut!("", None, NewChannel, "New channel…", Labels),
        shortcut!("", None, EditAccountTag, "Edit account tag…", Labels),
        shortcut!("", None, AddAccount, "Add account…", Application),
        shortcut!("", None, ConnectAssistant, "Choose your AI…", Ai),
        shortcut!(
            "",
            None,
            EditConnection,
            "Change app password or server settings…",
            Labels
        ),
        shortcut!("", None, EditDraft, "Edit draft", Compose),
        shortcut!(
            "",
            None,
            Unsubscribe,
            "Unsubscribe from this list…",
            Actions
        ),
        shortcut!(
            "",
            None,
            ToggleVip,
            "VIP: always notify about this sender",
            Actions
        ),
        shortcut!(
            "",
            None,
            RetryAllFailed,
            "Retry all failed changes",
            Actions
        ),
        shortcut!("", None, ManageFilters, "Gmail filters…", Application),
        shortcut!(
            "",
            None,
            VacationResponder,
            "Vacation responder…",
            Application
        ),
        shortcut!(
            "",
            None,
            ManageBlockedSenders,
            "Blocked senders…",
            Application
        ),
        shortcut!(
            "",
            None,
            CustomizeShortcuts,
            "Customise keyboard shortcuts…",
            Application
        ),
        shortcut!(
            "",
            None,
            CustomizeSidebar,
            "Customise sidebar…",
            Application
        ),
        shortcut!(
            "",
            None,
            SyncSettings,
            "Sync with your other computers…",
            Application
        ),
        shortcut!("", None, MailToKeep, "How much mail to keep…", Application),
        shortcut!(
            "",
            None,
            ToggleBackfillPaused,
            "Pause / resume downloading older mail",
            Application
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
        // ---- round 4 ----
        shortcut!("", None, CheckForUpdates, "Check for updates…", Application),
        shortcut!("", None, ShowAbout, "About RumoMail", Application),
        shortcut!("", None, ShowAll, "Show all", Application),
        shortcut!("", None, Zoom, "Zoom window", Application),
        shortcut!("", None, BringAllToFront, "Bring all to front", Application),
        shortcut!(
            "",
            None,
            SelectDay,
            "Select day (the cursor's section)",
            Actions
        ),
        shortcut!(
            "",
            None,
            CopyThreadLink,
            "Copy link to conversation",
            Actions
        ),
        shortcut!(
            "",
            None,
            ToggleOpenAtLogin,
            "Open at login on / off",
            Application
        ),
        shortcut!(
            "",
            None,
            MakeDefaultMailApp,
            "Make RumoMail the default mail app",
            Application
        ),
        shortcut!(
            "",
            None,
            CanvasRegenerate,
            "Regenerate today's briefing",
            Ai
        ),
        shortcut!("", None, CanvasNewPage, "New canvas page", Ai),
    ]
}

/// Everything the command palette lists **by default**: the default
/// shortcuts (without aliases) followed by the palette-only commands. The
/// palette itself shows [`effective_commands`].
pub fn all_commands() -> Vec<Shortcut> {
    default_shortcuts()
        .into_iter()
        .filter(|s| !s.alias)
        .chain(palette_commands())
        .collect()
}

// ---------------------------------------------------------------------------
// The effective keymap: defaults + the user's `[keymap]` overrides
// ---------------------------------------------------------------------------

/// One binding (or key-less command) as it is right now. This is what the
/// help overlay, the command palette, tooltips and the shortcut editor show.
pub struct EffectiveShortcut {
    /// Action id (`"rumomail::Archive"`).
    pub action: &'static str,
    /// GPUI keystroke syntax; empty for a command without a key.
    pub keys: String,
    pub context: Option<&'static str>,
    pub title: &'static str,
    pub section: Section,
    /// Extra keys that are not listed on their own (arrow keys, `o`).
    pub alias: bool,
    /// The user changed (or removed) this action's keys.
    pub customized: bool,
    make_action: fn() -> Box<dyn Action>,
}

impl EffectiveShortcut {
    pub fn action(&self) -> Box<dyn Action> {
        (self.make_action)()
    }
    pub fn display_keys(&self) -> String {
        display_keys(&self.keys)
    }
    fn from_default(shortcut: &Shortcut, customized: bool) -> Self {
        Self {
            action: shortcut.id(),
            keys: platform_keys(shortcut.keys).into_owned(),
            context: shortcut.context,
            title: shortcut.title,
            section: shortcut.section,
            alias: shortcut.alias,
            customized,
            make_action: shortcut.make_action,
        }
    }
}

thread_local! {
    /// The overrides the running app applied last (GPUI apps live on one
    /// thread; every test has its own). Kept outside `App` so key hints can
    /// be computed where there is no context (`display_keys_for`).
    static OVERRIDES: RefCell<KeymapOverrides> = RefCell::new(KeymapOverrides::default());
}

/// The overrides in effect.
pub fn overrides() -> KeymapOverrides {
    OVERRIDES.with(|o| o.borrow().clone())
}

/// The keys of an override that can really be bound for `shortcut`; `None`
/// when one of them is malformed or would swallow typing (the default then
/// stays, so a hand-edited `config.toml` cannot lock the user out).
fn valid_override(shortcut: &Shortcut, keys: &[String]) -> Option<Vec<String>> {
    keys.iter()
        .map(|k| {
            keys::normalize_keys(&platform_keys(&k.to_ascii_lowercase()))
                .ok()
                .filter(|k| keys::validate_binding(k, shortcut.context).is_ok())
        })
        .collect()
}

fn effective_with(overrides: &KeymapOverrides, defaults: Vec<Shortcut>) -> Vec<EffectiveShortcut> {
    let mut out = Vec::with_capacity(defaults.len());
    let mut replaced: Vec<&'static str> = Vec::new();
    for shortcut in &defaults {
        let id = shortcut.id();
        let custom = shortcut
            .customizable()
            .then(|| overrides.get(id))
            .flatten()
            .and_then(|keys| valid_override(shortcut, keys));
        let Some(keys) = custom else {
            // An override replaces every listed default of the action
            // (`cmd-n` and `c` for Compose) with keys in the context of the
            // first one; aliases of the action stay.
            if !(replaced.contains(&id) && !shortcut.alias && !shortcut.keys.is_empty()) {
                out.push(EffectiveShortcut::from_default(shortcut, false));
            }
            continue;
        };
        if replaced.contains(&id) {
            continue;
        }
        replaced.push(id);
        if keys.is_empty() {
            // Unbound: still a command (palette, help), without a key.
            out.push(EffectiveShortcut {
                keys: String::new(),
                ..EffectiveShortcut::from_default(shortcut, true)
            });
        }
        for (index, keys) in keys.into_iter().enumerate() {
            out.push(EffectiveShortcut {
                keys,
                alias: index > 0,
                ..EffectiveShortcut::from_default(shortcut, true)
            });
        }
    }
    out
}

/// The keymap as it is bound right now: [`default_shortcuts`] with the
/// user's overrides applied (see `rumomail_core::keys`).
pub fn effective_shortcuts() -> Vec<EffectiveShortcut> {
    effective_with(&overrides(), default_shortcuts())
}

/// What the command palette lists: every effective shortcut that is not an
/// alias, then the commands without a key.
pub fn effective_commands() -> Vec<EffectiveShortcut> {
    effective_shortcuts()
        .into_iter()
        .filter(|s| !s.alias)
        .chain(
            palette_commands()
                .iter()
                .map(|s| EffectiveShortcut::from_default(s, false)),
        )
        .collect()
}

/// Every binding in effect as [`BindingSpec`]s (canonical key spelling),
/// aliases included: the input of the conflict check.
pub fn effective_specs() -> Vec<BindingSpec> {
    effective_shortcuts()
        .iter()
        .filter(|s| !s.keys.is_empty())
        .map(|s| BindingSpec {
            action: s.action.to_owned(),
            keys: keys::normalize_keys(&s.keys).unwrap_or_else(|_| s.keys.clone()),
            context: s.context.map(str::to_owned),
        })
        .collect()
}

/// Why a key cannot be given to an action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingProblem {
    /// Not a key combination, too long, or it would swallow typing.
    Invalid(String),
    /// Another action already has these keys (or they are the beginning of
    /// its sequence, or the other way round) where this one would be active.
    Conflict {
        kind: ConflictKind,
        /// Title of the other action ("Archive").
        with: String,
        /// Its keys, display form.
        keys: String,
    },
    /// The action cannot be customised (no such action, or an alias).
    NotCustomizable,
}

impl BindingProblem {
    /// A sentence for the user.
    pub fn message(&self) -> String {
        match self {
            BindingProblem::Invalid(message) => message.clone(),
            BindingProblem::Conflict {
                kind: ConflictKind::Prefix,
                with,
                keys,
            } => format!("Clashes with \"{with}\" ({keys}): one is the beginning of the other."),
            BindingProblem::Conflict { with, keys, .. } => {
                format!("{keys} is already \"{with}\". Change that one first.")
            }
            BindingProblem::NotCustomizable => "This shortcut cannot be changed.".to_owned(),
        }
    }
}

/// What giving `keys` to `action` would do, without doing it: the canonical
/// keys and the actions it would shadow (allowed, shown as a note), or why
/// it is refused.
pub fn check_binding(action: &str, keys: &str) -> Result<(String, Vec<String>), BindingProblem> {
    let defaults = default_shortcuts();
    let shortcut = defaults
        .iter()
        .find(|s| s.id() == action && s.customizable())
        .ok_or(BindingProblem::NotCustomizable)?;
    let keys = keys::normalize_keys(&platform_keys(&keys.to_ascii_lowercase()))
        .map_err(|e| BindingProblem::Invalid(e.to_string()))?;
    keys::validate_binding(&keys, shortcut.context)
        .map_err(|e| BindingProblem::Invalid(e.to_string()))?;
    let effective = effective_shortcuts();
    let specs: Vec<BindingSpec> = effective
        .iter()
        .map(|s| BindingSpec {
            action: s.action.to_owned(),
            keys: keys::normalize_keys(&s.keys).unwrap_or_else(|_| s.keys.clone()),
            context: s.context.map(str::to_owned),
        })
        .collect();
    let mut shadows = Vec::new();
    for (kind, index) in keys::conflicts_with(&specs, action, &keys, shortcut.context) {
        let other = &effective[index];
        if other.keys.is_empty() {
            continue;
        }
        if kind.blocks() {
            return Err(BindingProblem::Conflict {
                kind,
                with: other.title.to_owned(),
                keys: other.display_keys(),
            });
        }
        shadows.push(other.title.to_owned());
    }
    Ok((keys, shadows))
}

/// Marks the bindings this module owns inside GPUI's keymap, so they can be
/// replaced without touching the ones other modules registered (text
/// editing, overlay-local keys).
const KEYMAP_META: KeyBindingMetaIndex = KeyBindingMetaIndex(0x726d);

fn key_binding(shortcut: &EffectiveShortcut, cx: &App) -> Option<KeyBinding> {
    if shortcut.keys.is_empty() {
        return None;
    }
    let predicate = match shortcut.context {
        Some(context) => Some(KeyBindingContextPredicate::parse(context).ok()?.into()),
        None => None,
    };
    KeyBinding::load(
        &shortcut.keys,
        shortcut.action(),
        predicate,
        false,
        None,
        cx,
    )
    .ok()
    .map(|binding| binding.with_meta(KEYMAP_META))
}

/// Make `overrides` the keymap in effect: GPUI's bindings are rebuilt (this
/// module's only; everything other modules bound stays, in its order), and
/// from now on [`effective_shortcuts`], [`display_keys_for`], the help
/// overlay and the palette report the new keys. Does not persist anything:
/// the shortcut editor saves `[keymap]` through `settings::prefs`.
pub fn apply_overrides(overrides: &KeymapOverrides, cx: &mut App) {
    OVERRIDES.with(|o| *o.borrow_mut() = overrides.clone());
    let others: Vec<KeyBinding> = cx
        .key_bindings()
        .borrow()
        .bindings()
        .filter(|binding| binding.meta() != Some(KEYMAP_META))
        .cloned()
        .collect();
    // A key the user gave to one action wins over a default that used it
    // in the same context (`check_binding` reports that as "shadows"): the
    // shadowed default is not bound at all, and the user's keys are bound
    // last, which GPUI gives precedence.
    let effective = effective_shortcuts();
    let canonical = |s: &EffectiveShortcut| {
        (
            keys::normalize_keys(&s.keys).unwrap_or_else(|_| s.keys.clone()),
            s.context,
        )
    };
    let taken: std::collections::HashSet<(String, Option<&'static str>)> = effective
        .iter()
        .filter(|s| s.customized && !s.keys.is_empty())
        .map(canonical)
        .collect();
    let (customized, defaults): (Vec<&EffectiveShortcut>, Vec<&EffectiveShortcut>) =
        effective.iter().partition(|s| s.customized);
    let mine: Vec<KeyBinding> = defaults
        .into_iter()
        .filter(|s| !taken.contains(&canonical(s)))
        .chain(customized)
        .filter_map(|shortcut| key_binding(shortcut, cx))
        .collect();
    cx.clear_key_bindings();
    cx.bind_keys(mine);
    cx.bind_keys(others);
    cx.refresh_windows();
}

/// A recorded keystroke in binding syntax. A shifted symbol is named by the
/// symbol (`?`, `#`), as the defaults are; letters keep `shift-`.
pub fn keystroke_to_keys(keystroke: &Keystroke) -> String {
    let m = keystroke.modifiers;
    let plain = !(m.platform || m.control || m.alt || m.function);
    if plain
        && let Some(typed) = keystroke.key_char.as_deref()
        && typed.chars().count() == 1
        && typed != keystroke.key
        && !typed
            .chars()
            .any(|c| c.is_alphabetic() || c.is_whitespace())
    {
        return typed.to_owned();
    }
    keystroke.unparse(gpui::OperatingSystem::Mac)
}

struct GlobalActionsInstalled;
impl Global for GlobalActionsInstalled {}

/// Install the keymap: the defaults with the `[keymap]` overrides of the
/// configuration (when `AppState` is installed), and the app-level handlers
/// of the commands that belong to no pane (Outbox, Contacts, the Settings
/// destinations). Call once at startup, before opening windows; calling it
/// again re-applies the configuration.
pub fn bind_default_keys(cx: &mut App) {
    let overrides = cx
        .try_global::<crate::state::AppState>()
        .map(|state| state.config.keymap.clone())
        .unwrap_or_default();
    apply_overrides(&overrides, cx);
    if !cx.has_global::<GlobalActionsInstalled>() {
        cx.set_global(GlobalActionsInstalled);
        crate::ui::settings::chrome::install_global_actions(cx);
    }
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
            ("j", "rumomail::SelectNext"),
            ("k", "rumomail::SelectPrev"),
            ("enter", "rumomail::OpenSelected"),
            ("o", "rumomail::OpenSelected"),
            ("u", "rumomail::BackToList"),
            ("e", "rumomail::Archive"),
            ("#", "rumomail::Trash"),
            ("r", "rumomail::Reply"),
            ("a", "rumomail::ReplyAll"),
            ("f", "rumomail::Forward"),
            ("c", "rumomail::Compose"),
            ("/", "rumomail::Search"),
            ("cmd-k", "rumomail::ToggleCommandPalette"),
            ("cmd-p", "rumomail::ToggleQuickPrompt"),
            ("g i", "rumomail::GoToInbox"),
            ("g s", "rumomail::GoToStarred"),
            ("g d", "rumomail::GoToDrafts"),
            ("s", "rumomail::ToggleStar"),
            ("shift-u", "rumomail::MarkUnread"),
            ("l", "rumomail::ApplyLabel"),
            ("v", "rumomail::MoveTo"),
            ("x", "rumomail::ToggleSelect"),
            ("cmd-1", "rumomail::SwitchToAllAccounts"),
            ("cmd-0", "rumomail::SwitchToAllAccounts"),
            ("cmd-2", "rumomail::SwitchAccount"),
            ("cmd-9", "rumomail::SwitchAccount"),
            ("cmd-enter", "rumomail::Send"),
            ("escape", "rumomail::Cancel"),
            ("?", "rumomail::ShowHelp"),
            ("cmd-j", "rumomail::ToggleAiPanel"),
            ("g l", "rumomail::GoToLabel"),
            ("right", "rumomail::ExpandItem"),
            ("left", "rumomail::CollapseItem"),
            ("cmd-shift-l", "rumomail::ManageLabels"),
            ("cmd-shift-n", "rumomail::NewLabel"),
            ("cmd-shift-v", "rumomail::CopyLastCode"),
        ] {
            assert!(
                name_of(keys).iter().any(|n| n == action),
                "{keys} should map to {action}"
            );
        }
    }

    #[test]
    fn the_account_numbers_follow_the_sidebar() {
        let shortcuts = default_shortcuts();
        let index_of = |keys: &str| {
            shortcuts.iter().find(|s| s.keys == keys).and_then(|s| {
                s.action()
                    .as_any()
                    .downcast_ref::<SwitchAccount>()
                    .map(|a| a.index)
            })
        };
        // `cmd-1` is "All accounts" (first in the sidebar), `cmd-2`… the
        // accounts in order.
        assert_eq!(index_of("cmd-1"), None);
        for n in 2..=9 {
            assert_eq!(index_of(&format!("cmd-{n}")), Some(n - 2));
        }
        assert_eq!(switch_account_keys(0), Some(display_keys("cmd-2")));
        assert_eq!(switch_account_keys(7), Some(display_keys("cmd-9")));
        assert_eq!(switch_account_keys(8), None);
        // The menu bar shows the binding bound last: `cmd-1`, not the
        // `cmd-0` alias. Tooltips and help show the primary too.
        let all: Vec<&Shortcut> = shortcuts
            .iter()
            .filter(|s| s.id() == "rumomail::SwitchToAllAccounts")
            .collect();
        assert_eq!(all.last().map(|s| s.keys), Some("cmd-1"));
        assert!(all.iter().any(|s| s.keys == "cmd-0" && s.alias));
        assert_eq!(
            display_keys_for("rumomail::SwitchToAllAccounts"),
            Some(display_keys("cmd-1"))
        );
    }

    #[test]
    fn approving_an_agent_request_needs_cmd_enter_in_its_own_context() {
        let shortcuts = default_shortcuts();
        let approve: Vec<&Shortcut> = shortcuts
            .iter()
            .filter(|s| s.action().name() == "rumomail::ApproveConfirmation")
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
    fn key_labels_use_the_platform_modifiers() {
        let shortcuts = default_shortcuts();
        let display = |keys: &str| {
            shortcuts
                .iter()
                .find(|s| s.keys == keys)
                .map(Shortcut::display_keys)
                .unwrap()
        };
        if cfg!(windows) {
            assert_eq!(display("cmd-enter"), "Ctrl+Enter");
            assert_eq!(display("cmd-shift-backspace"), "Ctrl+Shift+Backspace");
            assert_eq!(display("shift-u"), "Shift+U");
            assert_eq!(display_keys("cmd--"), "Ctrl+-");
            assert_eq!(display_keys("cmd-k"), "Ctrl+K");
            assert_eq!(keys_of(ToggleCommandPalette.name()), ["ctrl-k"]);
        } else {
            assert_eq!(display("cmd-enter"), "⌘↵");
            assert_eq!(display("cmd-shift-backspace"), "⌘⇧⌫");
            assert_eq!(display("shift-u"), "⇧u");
            assert_eq!(display_keys("cmd--"), "⌘-");
            assert_eq!(display_keys("cmd-k"), "⌘k");
        }
        assert_eq!(display("g i"), "g i");
        assert_eq!(display("escape"), "esc");
        assert_eq!(display_keystroke("-"), "-");
        assert_eq!(display_keys("g  i"), "g i");
        assert_eq!(display_keys_for("rumomail::Archive").as_deref(), Some("e"));
        assert_eq!(
            display_keys_for("rumomail::GoToInbox").as_deref(),
            Some("g i")
        );
        assert_eq!(display_keys_for("rumomail::NoSuchAction"), None);
    }

    // ---- round 3: new defaults, the effective keymap, rebinding ----

    fn with_overrides<T>(overrides: KeymapOverrides, f: impl FnOnce() -> T) -> T {
        OVERRIDES.with(|o| *o.borrow_mut() = overrides);
        let out = f();
        OVERRIDES.with(|o| *o.borrow_mut() = KeymapOverrides::default());
        out
    }

    fn keys_of(action: &str) -> Vec<String> {
        effective_shortcuts()
            .into_iter()
            .filter(|s| s.action == action && !s.alias)
            .map(|s| s.keys)
            .collect()
    }

    #[test]
    fn round_three_defaults_are_bound() {
        let shortcuts = default_shortcuts();
        for (keys, action) in [
            ("h", Snooze.name()),
            ("shift-h", Unsnooze.name()),
            ("m", ToggleMute.name()),
            ("g z", GoToSnoozed.name()),
            ("g o", GoToOutbox.name()),
            ("g c", GoToContacts.name()),
            ("shift-r", ReplyInline.name()),
            ("cmd-shift-p", Print.name()),
            ("cmd-shift-enter", SendLater.name()),
            ("shift-b", BlockSender.name()),
            ("cmd-b", FormatBold.name()),
            ("cmd-i", FormatItalic.name()),
            ("cmd-u", FormatUnderline.name()),
        ] {
            assert!(
                shortcuts.iter().any(|s| s.keys == keys && s.id() == action),
                "{keys} should run {action}"
            );
        }
    }

    #[test]
    fn every_new_action_is_in_the_palette() {
        let listed: HashSet<&str> = effective_commands().iter().map(|c| c.action).collect();
        for action in [
            Snooze.name(),
            Unsnooze.name(),
            ToggleMute.name(),
            GoToSnoozed.name(),
            GoToOutbox.name(),
            GoToContacts.name(),
            ReplyInline.name(),
            Print.name(),
            SendLater.name(),
            Unsubscribe.name(),
            BlockSender.name(),
            ToggleVip.name(),
            ContactDetails.name(),
            RetryAllFailed.name(),
            ManageFilters.name(),
            VacationResponder.name(),
            ManageBlockedSenders.name(),
            CustomizeShortcuts.name(),
            CustomizeSidebar.name(),
            MailToKeep.name(),
            ToggleBackfillPaused.name(),
            EditConnection.name(),
            ToggleImportant.name(),
        ] {
            assert!(
                listed.contains(action),
                "{action} is missing from the palette"
            );
        }
        // Those with a default key show it as their hint.
        assert_eq!(hint::<GoToOutbox>(), "g o");
        assert_eq!(hint::<GoToContacts>(), "g c");
        assert_eq!(hint::<ManageFilters>(), "", "palette only");
    }

    #[test]
    fn the_defaults_do_not_block_each_other() {
        let specs: Vec<BindingSpec> = default_shortcuts().iter().map(|s| s.spec()).collect();
        let blocking: Vec<String> = keys::find_conflicts(&specs)
            .into_iter()
            .filter(|c| c.kind.blocks())
            .map(|c| {
                format!(
                    "{:?}: {} ({}) / {} ({})",
                    c.kind,
                    specs[c.first].action,
                    specs[c.first].keys,
                    specs[c.second].action,
                    specs[c.second].keys
                )
            })
            .collect();
        assert!(blocking.is_empty(), "{blocking:#?}");
    }

    #[test]
    fn an_override_replaces_the_default_everywhere_it_is_shown() {
        let mut overrides = KeymapOverrides::default();
        overrides.set(Archive.name(), vec!["cmd-shift-e".into()]);
        with_overrides(overrides, || {
            // Kept in the canonical spelling.
            assert_eq!(
                keys_of(Archive.name()),
                [keys::normalize_keys(&platform_keys("cmd-shift-e")).unwrap()]
            );
            assert_eq!(hint::<Archive>(), display_keys("cmd-shift-e"));
            assert_eq!(
                display_keys_for(Archive.name()).as_deref(),
                Some(display_keys("cmd-shift-e").as_str())
            );
            let command = effective_commands()
                .into_iter()
                .find(|c| c.action == Archive.name())
                .unwrap();
            assert!(command.customized);
            assert_eq!(command.display_keys(), display_keys("cmd-shift-e"));
            // The old key is free again.
            assert!(check_binding(Trash.name(), "e").is_ok());
        });
        // Without overrides the default is back.
        assert_eq!(keys_of(Archive.name()), ["e"]);
    }

    #[test]
    fn a_sequence_can_be_bound_and_an_action_can_be_left_without_a_key() {
        let mut overrides = KeymapOverrides::default();
        overrides.set(Archive.name(), vec!["g x a".into()]);
        overrides.set(Trash.name(), Vec::new());
        with_overrides(overrides, || {
            assert_eq!(keys_of(Archive.name()), ["g x a"]);
            assert_eq!(hint::<Archive>(), "g x a");
            assert_eq!(hint::<Trash>(), "", "unbound");
            // Still a command, so the palette can run it.
            assert!(
                effective_commands()
                    .iter()
                    .any(|c| c.action == Trash.name() && c.keys.is_empty())
            );
            assert!(
                effective_specs().iter().all(|s| s.action != Trash.name()),
                "nothing is bound for it"
            );
        });
    }

    #[test]
    fn a_broken_override_leaves_the_default() {
        let mut overrides = KeymapOverrides::default();
        overrides.set(Archive.name(), vec!["not a key at all !!".into()]);
        with_overrides(overrides, || {
            assert_eq!(keys_of(Archive.name()), ["e"]);
        });
    }

    #[test]
    fn taken_keys_are_refused_with_the_other_actions_name() {
        // `#` is Trash by default.
        let problem = check_binding(Archive.name(), "#").unwrap_err();
        let BindingProblem::Conflict { kind, with, .. } = &problem else {
            panic!("expected a conflict, got {problem:?}");
        };
        assert_eq!(*kind, ConflictKind::Same);
        assert_eq!(with, "Move to Trash");
        assert!(problem.message().contains("Move to Trash"));

        // `g` alone would make every `g …` sequence unreachable.
        let problem = check_binding(Archive.name(), "g").unwrap_err();
        assert!(
            matches!(
                problem,
                BindingProblem::Conflict {
                    kind: ConflictKind::Prefix,
                    ..
                }
            ),
            "{problem:?}"
        );

        // Rubbish and unknown actions.
        assert!(matches!(
            check_binding(Archive.name(), "").unwrap_err(),
            BindingProblem::Invalid(_)
        ));
        assert_eq!(
            check_binding("rumomail::NoSuchAction", "cmd-shift-e").unwrap_err(),
            BindingProblem::NotCustomizable
        );
        // A free key is accepted in its canonical spelling.
        let (keys, _) = check_binding(Archive.name(), "shift-cmd-e").unwrap();
        assert_eq!(
            keys,
            keys::normalize_keys(&platform_keys("cmd-shift-e")).unwrap()
        );
    }

    #[test]
    fn modifiers_are_shown_in_one_order() {
        assert_eq!(display_keys("cmd-shift-x"), display_keys("shift-cmd-x"));
        assert_eq!(display_keys("cmd-alt-p"), display_keys("alt-cmd-p"));
        assert_eq!(display_keys("g i"), "g i");
    }

    #[test]
    fn recorded_keystrokes_use_binding_syntax() {
        let parse = |s: &'static str| Keystroke::parse(s).unwrap();
        assert_eq!(keystroke_to_keys(&parse("cmd-shift-e")), "cmd-shift-e");
        assert_eq!(keystroke_to_keys(&parse("g")), "g");
        // A shifted symbol is named by what it types.
        let mut question = parse("shift-/");
        question.key_char = Some("?".into());
        assert_eq!(keystroke_to_keys(&question), "?");
        // Letters keep their modifier.
        let mut capital = parse("shift-h");
        capital.key_char = Some("H".into());
        assert_eq!(keystroke_to_keys(&capital), "shift-h");
    }
}
