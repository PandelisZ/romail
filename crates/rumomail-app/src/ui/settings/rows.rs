//! The row model Settings is built from.
//!
//! Every page is a flat list of [`Row`]s rebuilt from current state on each
//! render (a few dozen small structs). One cursor moves over the selectable
//! rows, so every setting is reachable and changeable from the keyboard the
//! same way: `up`/`down` move, `left`/`right` change a value, `enter`
//! toggles, cycles, presses, expands or starts editing.

use rumomail_core::{AccountId, LabelId, SharedLabelId};

/// Identifies a row: the cursor, expansion state and edits refer to rows by
/// id, so they survive the list being rebuilt.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RowId {
    /// A row that cannot be selected (headers, notes, read-only values).
    Static,
    // ---- general ----
    Theme,
    Density,
    /// Colour theme preset (Default, Paper, Nord, Forest, Rosé Pine, or custom).
    ColorTheme,
    /// Start creating a new custom theme cloned from the active theme.
    CreateCustomTheme,
    /// Edit the currently active custom theme.
    EditCustomTheme,
    /// Delete the currently active custom theme (two-press confirm).
    DeleteCustomTheme,
    /// In-app custom theme builder fields (shown while a draft is open).
    DraftThemeName,
    DraftThemeDescription,
    DraftThemeAppearance,
    DraftThemeAccentSwatch,
    DraftThemeAccentHex,
    DraftThemeBgSwatch,
    DraftThemeBgHex,
    DraftThemeSurfaceHex,
    DraftThemeSidebarHex,
    DraftThemeTextHex,
    DraftThemeFontUi,
    DraftThemeFontMono,
    DraftThemeSave,
    DraftThemeCancel,
    /// Open `<data_dir>/themes/` in Finder and ensure the sample template exists.
    OpenThemesFolder,
    /// Global UI font override (opens the searchable FontPicker).
    FontUi,
    /// Global monospace font override (opens the searchable FontPicker).
    FontMono,
    /// Reading body font size in pixels (12..=20).
    FontSize,
    /// `[list] day_headers`: day sections in the conversation list.
    DayHeaders,
    UndoSend,
    PollActive,
    PollIdle,
    PollMaxIdle,
    PollPushReconcile,
    SnoozeLater,
    SnoozeMorning,
    SnoozeEvening,
    SnoozeWeekStart,
    SendLaterMorning,
    SendLaterAfternoon,
    // ---- accounts ----
    Account(AccountId),
    AccountAlias(AccountId),
    AccountColor(AccountId),
    AccountName(AccountId),
    AccountSignature(AccountId),
    // ---- sender identities (an address of an account, by e-mail) ----
    /// One address the account sends as (a disclosure).
    Identity(AccountId, String),
    IdentityName(AccountId, String),
    IdentityReplyTo(AccountId, String),
    IdentitySignature(AccountId, String),
    /// New mail of the account starts from this address.
    IdentityDefault(AccountId, String),
    IdentityRemove(AccountId, String),
    /// "Add an address": a manual identity.
    IdentityAdd(AccountId),
    /// Read "Send mail as" from Gmail again.
    IdentityRefresh(AccountId),
    AccountNotify(AccountId),
    AccountReauth(AccountId),
    /// Re-authorise a Gmail API account for the settings scope.
    AccountReauthorize(AccountId),
    /// Change an IMAP account's app password or servers.
    AccountConnection(AccountId),
    /// How much mail to keep on this Mac.
    AccountBackfill(AccountId),
    AccountBackfillPause(AccountId),
    /// Give the account a colour no other account uses.
    AccountColorSuggest(AccountId),
    /// "Advanced": the Google OAuth client and "Sign in with Google".
    AccountsAdvanced,
    AddGoogleAccount,
    AccountRemove(AccountId),
    AddAccount,
    AllAccounts,
    GoogleClientId,
    GoogleClientSecret,
    // ---- rumomail.com ----
    SyncSignIn,
    SyncCancel,
    SyncNow,
    /// Devices and synced data, on the website.
    SyncManage,
    SyncSignOut,
    // ---- labels ----
    LabelsAccount,
    NewLabel,
    Label(LabelId),
    LabelName(LabelId),
    LabelColor(LabelId),
    LabelPushColor(LabelId),
    LabelVisible(LabelId),
    LabelNotify(LabelId),
    LabelShare(LabelId),
    LabelDelete(LabelId),
    NewSharedLabel,
    Shared(SharedLabelId),
    SharedName(SharedLabelId),
    SharedColor(SharedLabelId),
    SharedPushColor(SharedLabelId),
    SharedLink(SharedLabelId, AccountId),
    SharedDelete(SharedLabelId),
    Suggestion(usize),
    // ---- rules: filters, vacation responder, blocked senders ----
    RulesAccount,
    RulesReauthorize,
    RulesRefresh,
    Filter(String),
    FilterDelete(String),
    NewFilter,
    NewFilterFrom,
    NewFilterTo,
    NewFilterSubject,
    NewFilterQuery,
    NewFilterNegatedQuery,
    NewFilterHasAttachment,
    NewFilterArchive,
    NewFilterMarkRead,
    NewFilterStar,
    NewFilterImportant,
    NewFilterTrash,
    NewFilterNeverSpam,
    NewFilterLabel,
    NewFilterCreate,
    VacationEnabled,
    VacationSubject,
    VacationBody,
    VacationContactsOnly,
    VacationDomainOnly,
    VacationStart,
    VacationEnd,
    VacationSave,
    BlockSender,
    Blocked(AccountId, String),
    // ---- shortcuts ----
    /// One action's shortcut (the action's name).
    Shortcut(String),
    ShortcutsResetAll,
    /// The filter field at the top of Settings > Shortcuts (A23).
    ShortcutsFilter,
    // ---- notifications, codes, notch ----
    NotificationsEnabled,
    NotificationPreview,
    NotificationSound,
    DockBadge,
    QuietHours,
    QuietStart,
    QuietEnd,
    NotchEnabled,
    NotchNewMail,
    NotchDuration,
    OtpEnabled,
    OtpAutoCopy,
    OtpAutoClear,
    OtpPostAction,
    OtpNotify,
    OtpShowCode,
    // ---- assistant ----
    AiEnabled,
    RoderPath,
    AiModel,
    /// The model picker filled from Roder (A21): opens a searchable list;
    /// `AiModel` is the reference as text.
    AiModelChoice,
    AiConnect,
    AiRecheck,
    // ---- canvas agent (A21) ----
    CanvasEnabled,
    CanvasBriefing,
    CanvasUnattended,
    CanvasWebSearch,
    // ---- Home: the reader with no conversation open ----
    HomeEnabled,
    HomeSummary,
    HomeSuggestions,
    HomeWaitingOnYou,
    HomeWaitingOnThem,
    // ---- learning ----
    LearnRecord,
    LearnAutomate,
    LearnAiPass,
    HeartbeatEnabled,
    HeartbeatEvery,
    HeartbeatHours,
    HeartbeatChecklist,
    HeartbeatNow,
    LearnAccept(String),
    LearnDismiss(String),
    /// "Tell RumoMail what you want instead" about an open suggestion: a
    /// text row (`enter` opens the field, `enter` sends, `escape` closes).
    LearnTell(String),
    /// Undo what the last typed instruction did.
    LearnNoteUndo,
    LearnUndo(String),
    LearnRuleDelete(i64),
    /// "Tell RumoMail a new rule": not about a suggestion.
    LearnTellFree,
    /// "Also apply to the N you already have" (the last note's rule).
    LearnExisting,
    /// "Also save as a Gmail filter".
    LearnRuleGmail(i64),
    /// Let a paused rule run again.
    LearnRuleResume(i64),
    /// Take back a "don't suggest" (by the suggestion it was said about).
    LearnPrefRemove(String),
    LearnUserMd,
    LearnMemoryMd,
    LearnFilterKind,
    LearnFilterSource,
    LearnClear,
    // ---- general: mail app and reading (A3, R1) ----
    MakeDefaultMailApp,
    PreferPlainText,
    /// Full HTML ("Show emails as designed") and its remote images.
    FullHtml,
    LoadRemoteImages,
    /// "Darken emails in dark mode".
    DarkenEmails,
    // ---- general: start-up, updates, sender pictures (round 4) ----
    OpenAtLogin,
    UpdatesAutoCheck,
    UpdatesAutoDownload,
    UpdatesCheckNow,
    AvatarsRemote,
    AvatarsContacts,
    AvatarsInList,
    AvatarsClear,
    // ---- agents (MCP) ----
    McpEnabled,
    McpPort,
    McpReadOnly,
    McpSend,
    McpTrash,
    McpDeleteLabel,
    McpExposeCodes,
    McpCopyToken,
    McpCopyUrl,
    McpRegenerateToken,
    McpCopySnippet(usize),
    McpRefreshAudit,
    // ---- data ----
    ClearCache,
    RefreshStats,
    // ---- sidebar ----
    /// One sidebar entry, by its layout key (`ui::sidebar::layout`): shown
    /// or hidden, moved up or down.
    SidebarItem(String),
    SidebarReset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextKind {
    Plain,
    /// Shown as bullets, edited in a masked field.
    Secret,
    /// Edited in a multi-line field (`cmd-enter` saves).
    Multiline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    /// Section title.
    Header,
    /// Explanatory text.
    Note,
    /// Explanatory text with a brand picture beside it: what a page or a
    /// section is for. The picture is decorative; the text says it all.
    Art(Picture),
    /// A read-only value.
    Info(String),
    Toggle(bool),
    Choice {
        options: Vec<String>,
        selected: usize,
    },
    /// Colour theme selector (built-in and custom themes with mini-palette previews).
    Themes {
        options: Vec<ThemeOption>,
        selected: usize,
    },
    /// Colour picker. `None` is "no colour".
    Swatches {
        colors: Vec<Option<String>>,
        selected: Option<usize>,
    },
    Text {
        value: String,
        placeholder: String,
        kind: TextKind,
    },
    Button {
        danger: bool,
    },
    /// A keyboard shortcut that can be recorded. `keys` is the display form
    /// (empty = no shortcut).
    Keys {
        keys: String,
        customized: bool,
        recording: bool,
    },
    /// A value chosen from a list that opens over Settings (the model
    /// picker): `enter` or a click opens it.
    Menu {
        value: String,
        /// Faint text after the value (the provider).
        detail: String,
    },
    /// A sidebar entry: a check box (shown or hidden) and up / down
    /// buttons. `enter` / `space` toggle it, `alt-up` / `alt-down` move it.
    Order {
        visible: bool,
        /// It can move up / down.
        up: bool,
        down: bool,
    },
    /// A row that opens to show more rows below it.
    Disclosure {
        open: bool,
        detail: String,
        /// `#rrggbb` dot before the label (account or label colour).
        marker: Option<String>,
    },
}

impl Control {
    /// A choice drawn as `‹ value ›` (too many or too long options for a
    /// segmented control). Its arrows fill the trailing slot every other
    /// control leaves free, so all values end at one edge (A21).
    pub fn is_stepper(&self) -> bool {
        match self {
            Control::Choice { options, .. } => {
                !(options.len() <= 4 && options.iter().map(String::len).sum::<usize>() <= 44)
            }
            _ => false,
        }
    }
}

/// One selectable colour theme entry inside [`Control::Themes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeOption {
    pub id: String,
    pub name: String,
    pub description: String,
    pub builtin: bool,
}

/// The picture of a [`Control::Art`] row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Picture {
    Illustration(crate::brand::Illustration),
    /// The app icon (About).
    AppIcon,
}

/// A new value for a row, produced by the keyboard or the mouse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Bool(bool),
    Index(usize),
    Text(String),
    Press,
    /// Move the row's item by this many places (an [`Control::Order`] row).
    Step(isize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: RowId,
    pub label: String,
    pub help: Option<String>,
    pub control: Control,
    /// Nesting level (rows inside an opened disclosure).
    pub indent: u8,
    /// Shown dimmed and does nothing (a setting this build cannot use,
    /// such as the updater's in the demo).
    pub disabled: bool,
}

impl Row {
    /// The row as a screen reader says it: label, current value, help.
    /// A secret is "set" or "not set", never its value.
    pub fn spoken(&self) -> String {
        let value = match &self.control {
            Control::Header
            | Control::Note
            | Control::Art(_)
            | Control::Button { .. }
            | Control::Toggle(_) => String::new(),
            Control::Info(value) => value.clone(),
            Control::Order { visible, .. } => if *visible { "shown" } else { "hidden" }.to_owned(),
            Control::Menu { value, detail } if detail.is_empty() => value.clone(),
            Control::Menu { value, detail } => format!("{value}, {detail}"),
            Control::Choice { options, selected } => {
                options.get(*selected).cloned().unwrap_or_default()
            }
            Control::Themes { options, selected } => options
                .get(*selected)
                .map(|t| t.name.clone())
                .unwrap_or_default(),
            Control::Swatches { colors, selected } => {
                match selected.and_then(|at| colors.get(at)) {
                    Some(Some(color)) => format!("colour {color}"),
                    Some(None) => "no colour".to_owned(),
                    None => "no colour chosen".to_owned(),
                }
            }
            Control::Text {
                value,
                placeholder,
                kind,
            } => match kind {
                TextKind::Secret if value.is_empty() => "not set".to_owned(),
                TextKind::Secret => "set, hidden".to_owned(),
                _ if value.is_empty() => format!("empty, {placeholder}"),
                TextKind::Multiline => value.lines().next().unwrap_or_default().to_owned(),
                _ => value.clone(),
            },
            Control::Keys {
                keys,
                customized,
                recording,
            } => {
                let mut text = if *recording {
                    "recording a shortcut".to_owned()
                } else if keys.is_empty() {
                    "no shortcut".to_owned()
                } else {
                    format!("shortcut {keys}")
                };
                if *customized {
                    text.push_str(", changed");
                }
                text
            }
            Control::Disclosure { open, detail, .. } => {
                let state = if *open { "expanded" } else { "collapsed" };
                if detail.is_empty() {
                    state.to_owned()
                } else {
                    format!("{detail}, {state}")
                }
            }
        };
        let mut text = self.label.clone();
        if !value.is_empty() {
            text.push_str(&format!(", {value}"));
        }
        if self.disabled {
            text.push_str(", unavailable");
        }
        if let Some(help) = self.help.as_deref().filter(|help| !help.is_empty()) {
            text.push_str(&format!(". {help}"));
        }
        text
    }

    fn new(id: RowId, label: impl Into<String>, control: Control) -> Self {
        Self {
            id,
            label: label.into(),
            help: None,
            control,
            indent: 0,
            disabled: false,
        }
    }

    pub fn header(label: impl Into<String>) -> Self {
        Self::new(RowId::Static, label, Control::Header)
    }
    pub fn note(text: impl Into<String>) -> Self {
        Self::new(RowId::Static, text, Control::Note)
    }
    /// A note with a brand illustration beside it.
    pub fn art(illustration: crate::brand::Illustration, text: impl Into<String>) -> Self {
        Self::new(
            RowId::Static,
            text,
            Control::Art(Picture::Illustration(illustration)),
        )
    }
    /// The app icon with `text` beside it.
    pub fn about(text: impl Into<String>) -> Self {
        Self::new(RowId::Static, text, Control::Art(Picture::AppIcon))
    }
    pub fn info(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self::new(RowId::Static, label, Control::Info(value.into()))
    }
    pub fn toggle(id: RowId, label: impl Into<String>, on: bool) -> Self {
        Self::new(id, label, Control::Toggle(on))
    }
    pub fn choice(
        id: RowId,
        label: impl Into<String>,
        options: impl IntoIterator<Item = impl Into<String>>,
        selected: usize,
    ) -> Self {
        let options: Vec<String> = options.into_iter().map(Into::into).collect();
        let selected = selected.min(options.len().saturating_sub(1));
        Self::new(id, label, Control::Choice { options, selected })
    }
    pub fn swatches(
        id: RowId,
        label: impl Into<String>,
        colors: Vec<Option<String>>,
        selected: Option<usize>,
    ) -> Self {
        Self::new(id, label, Control::Swatches { colors, selected })
    }
    pub fn themes(
        id: RowId,
        label: impl Into<String>,
        options: Vec<ThemeOption>,
        selected: usize,
    ) -> Self {
        let selected = selected.min(options.len().saturating_sub(1));
        Self::new(id, label, Control::Themes { options, selected })
    }
    pub fn text(
        id: RowId,
        label: impl Into<String>,
        value: impl Into<String>,
        placeholder: impl Into<String>,
        kind: TextKind,
    ) -> Self {
        Self::new(
            id,
            label,
            Control::Text {
                value: value.into(),
                placeholder: placeholder.into(),
                kind,
            },
        )
    }
    pub fn menu(
        id: RowId,
        label: impl Into<String>,
        value: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(
            id,
            label,
            Control::Menu {
                value: value.into(),
                detail: detail.into(),
            },
        )
    }
    pub fn button(id: RowId, label: impl Into<String>) -> Self {
        Self::new(id, label, Control::Button { danger: false })
    }
    pub fn danger(id: RowId, label: impl Into<String>) -> Self {
        Self::new(id, label, Control::Button { danger: true })
    }
    pub fn keys(
        id: RowId,
        label: impl Into<String>,
        keys: impl Into<String>,
        customized: bool,
        recording: bool,
    ) -> Self {
        Self::new(
            id,
            label,
            Control::Keys {
                keys: keys.into(),
                customized,
                recording,
            },
        )
    }
    /// A sidebar entry (Settings › Sidebar).
    pub fn order(id: RowId, label: impl Into<String>, visible: bool, up: bool, down: bool) -> Self {
        Self::new(id, label, Control::Order { visible, up, down })
    }
    pub fn disclosure(
        id: RowId,
        label: impl Into<String>,
        open: bool,
        detail: impl Into<String>,
        marker: Option<String>,
    ) -> Self {
        Self::new(
            id,
            label,
            Control::Disclosure {
                open,
                detail: detail.into(),
                marker,
            },
        )
    }

    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }
    pub fn indent(mut self, level: u8) -> Self {
        self.indent = level;
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Whether the cursor can rest on this row.
    pub fn is_selectable(&self) -> bool {
        !matches!(
            self.control,
            Control::Header | Control::Note | Control::Art(_) | Control::Info(_)
        )
    }

    /// What `enter` does to this row, as a new value; `None` for rows that
    /// open (disclosures) or start an edit (text).
    pub fn activated(&self) -> Option<Value> {
        if self.disabled {
            return None;
        }
        match &self.control {
            Control::Toggle(on) | Control::Order { visible: on, .. } => Some(Value::Bool(!on)),
            Control::Choice { options, selected } if !options.is_empty() => {
                Some(Value::Index((selected + 1) % options.len()))
            }
            Control::Themes { options, selected } if !options.is_empty() => {
                Some(Value::Index((selected + 1) % options.len()))
            }
            Control::Swatches { colors, selected } if !colors.is_empty() => Some(Value::Index(
                selected.map_or(0, |at| (at + 1) % colors.len()),
            )),
            Control::Button { .. } | Control::Keys { .. } | Control::Menu { .. } => {
                Some(Value::Press)
            }
            _ => None,
        }
    }

    /// What `left` (-1) / `right` (+1) does to this row. Choices stop at
    /// their ends; colours wrap around.
    pub fn adjusted(&self, delta: isize) -> Option<Value> {
        if self.disabled {
            return None;
        }
        match &self.control {
            Control::Toggle(on) | Control::Order { visible: on, .. } => {
                let wanted = delta > 0;
                (wanted != *on).then_some(Value::Bool(wanted))
            }
            Control::Choice { options, selected } => {
                let next = selected.checked_add_signed(delta)?;
                (next < options.len()).then_some(Value::Index(next))
            }
            Control::Themes { options, selected } => {
                let next = selected.checked_add_signed(delta)?;
                (next < options.len()).then_some(Value::Index(next))
            }
            Control::Swatches { colors, selected } if !colors.is_empty() => {
                let count = colors.len() as isize;
                let next = match selected {
                    Some(at) => (*at as isize + delta).rem_euclid(count),
                    None if delta > 0 => 0,
                    None => count - 1,
                };
                Some(Value::Index(next as usize))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disabled_row_does_nothing() {
        let row = Row::toggle(RowId::UpdatesAutoCheck, "Check automatically", true).disabled(true);
        assert_eq!(row.activated(), None);
        assert_eq!(row.adjusted(-1), None);
        assert!(row.spoken().contains("unavailable"));
        let row = Row::button(RowId::UpdatesCheckNow, "Check now");
        assert_eq!(row.activated(), Some(Value::Press));
    }

    #[test]
    fn only_controls_take_the_cursor() {
        assert!(!Row::header("Appearance").is_selectable());
        assert!(!Row::note("text").is_selectable());
        assert!(!Row::info("Cache", "12 MB").is_selectable());
        assert!(Row::toggle(RowId::AiEnabled, "AI", true).is_selectable());
        assert!(Row::button(RowId::AddAccount, "Add").is_selectable());
    }

    #[test]
    fn enter_toggles_cycles_and_presses() {
        assert_eq!(
            Row::toggle(RowId::AiEnabled, "AI", true).activated(),
            Some(Value::Bool(false))
        );
        let choice = Row::choice(RowId::Theme, "Theme", ["System", "Light", "Dark"], 2);
        assert_eq!(choice.activated(), Some(Value::Index(0)), "wraps");
        assert_eq!(
            Row::button(RowId::AddAccount, "Add").activated(),
            Some(Value::Press)
        );
        let text = Row::text(RowId::AiModel, "Model", "", "default", TextKind::Plain);
        assert_eq!(text.activated(), None, "enter edits instead");
        let menu = Row::menu(RowId::AiModelChoice, "Model", "GPT-6.3 Astra", "Codex");
        assert_eq!(menu.activated(), Some(Value::Press), "enter opens the list");
        assert_eq!(menu.adjusted(1), None);
        assert_eq!(menu.spoken(), "Model, GPT-6.3 Astra, Codex");
    }

    #[test]
    fn a_sidebar_entry_toggles_and_says_whether_it_is_shown() {
        let row = Row::order(
            RowId::SidebarItem("inbox".into()),
            "Inbox",
            true,
            false,
            true,
        );
        assert!(row.is_selectable());
        assert_eq!(row.activated(), Some(Value::Bool(false)));
        assert_eq!(row.adjusted(-1), Some(Value::Bool(false)));
        assert_eq!(row.adjusted(1), None, "already shown");
        assert_eq!(row.spoken(), "Inbox, shown");
        let hidden = Row::order(RowId::SidebarItem("spam".into()), "Spam", false, true, true);
        assert_eq!(hidden.spoken(), "Spam, hidden");
    }

    #[test]
    fn arrows_change_values_within_bounds() {
        let choice = Row::choice(RowId::Theme, "Theme", ["System", "Light", "Dark"], 0);
        assert_eq!(choice.adjusted(-1), None, "stops at the first option");
        assert_eq!(choice.adjusted(1), Some(Value::Index(1)));
        let last = Row::choice(RowId::Theme, "Theme", ["System", "Light", "Dark"], 9);
        assert_eq!(
            last.adjusted(1),
            None,
            "selection is clamped to the options"
        );

        let toggle = Row::toggle(RowId::AiEnabled, "AI", false);
        assert_eq!(toggle.adjusted(1), Some(Value::Bool(true)));
        assert_eq!(toggle.adjusted(-1), None, "already off");

        let colors = vec![None, Some("#ff0000".to_owned()), Some("#00ff00".to_owned())];
        let none = Row::swatches(
            RowId::AccountColor(AccountId(1)),
            "Colour",
            colors.clone(),
            None,
        );
        assert_eq!(none.adjusted(1), Some(Value::Index(0)));
        assert_eq!(none.adjusted(-1), Some(Value::Index(2)));
        let last = Row::swatches(RowId::AccountColor(AccountId(1)), "Colour", colors, Some(2));
        assert_eq!(last.adjusted(1), Some(Value::Index(0)), "colours wrap");
    }
}
