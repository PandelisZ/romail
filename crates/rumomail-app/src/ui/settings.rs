//! Settings (`cmd-,`). Owner: accounts agent.
//!
//! A modal with pages on the left and one list of rows on the right
//! ([`rows`] is the model, [`pages`] says what each page shows). It is
//! driven entirely from the keyboard:
//!
//! | Key | Effect |
//! |-----|--------|
//! | `down` / `up` (`j` / `k`) | move through the rows |
//! | `left` / `right` | change the value under the cursor (collapse / expand) |
//! | `enter` / `space` | toggle, cycle, press, expand, or start editing a text value |
//! | `enter` in a field | save it (`cmd-enter` in a multi-line field); `escape` cancels |
//! | `tab` / `shift-tab` | next / previous page |
//! | `escape` | close |
//!
//! Pages: General (theme, density, sync interval, undo-send window,
//! signatures), Accounts (alias, colour, name, signature, notification rule,
//! sync status, sign in again, remove; the Google OAuth client), Labels
//! (create, rename/nest, colour, sidebar visibility, notification rule,
//! delete; shared labels and merge suggestions), Notifications (new mail,
//! quiet hours, notch popup, one-time codes), Assistant (Roder on/off, path,
//! model, status), Agents (MCP server, permissions, token, client snippets,
//! audit trail), Shortcuts (the keymap reference) and Data (cache size,
//! clear cache).
//!
//! Account and label settings go through `MailService` (they live in
//! SQLite); everything else is `config.toml`, changed with
//! [`prefs::update_config`]. All of it runs off the UI thread.
//!
//! Entry points: [`Settings::new`], [`request_page`] (open on a given page),
//! [`set_theme_mode`], [`prefs`], and [`mcp_confirm`] (the dialog that asks
//! before an agent's guarded action).

pub mod assistant;
pub mod chrome;
pub mod font_picker;
pub mod learning;
pub mod mcp_confirm;
pub mod model_picker;
pub mod more;
pub mod pages;
pub mod prefs;
pub mod rows;
pub mod theme_builder;

use crate::integration::cloud;
use crate::keymap::{self, AddAccount, Cancel, Confirm, SelectNext, SelectPrev, display_keys};
use crate::persist;
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, ThemeMode, hex_color, radius, space, text};
use crate::ui::a11y::Accessible as _;
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Button, Icon, IconName, KeyHint, ListRow, ModalFrame, ScrollArea};
use crate::ui::text_input::{self as ti, TextField, TextInput, TextInputEvent};
use gpui::{
    AnyElement, App, ClipboardItem, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, FontWeight, Global, KeyDownEvent, Pixels, Role, ScrollHandle, Subscription, Toggled,
    Window, div, prelude::*, px,
};
use pages::{
    CLEAR_DELAYS, FONT_SIZES, NOTCH_DURATIONS_MS, POLICIES, POST_ACTIONS, UNDO_WINDOWS,
    account_swatches, label_swatches,
};
use prefs::{Density, presets_with};
use rows::{Control, Row, RowId, TextKind, Value};
use rumomail_core::ai::AiStatus;
use rumomail_core::backend::LabelSpec;
use rumomail_core::config::AppConfig;
use rumomail_core::identity::Identity;
use rumomail_core::mcp::{McpAuditEntry, McpServerStatus};
use rumomail_core::notify::NotifyRule;
use rumomail_core::query::{AccountScope, MailboxView, ThreadQuery};
use rumomail_core::service::{ColorTarget, MailService};
use rumomail_core::shared::{SharedLabelSpec, SharedLabelSuggestion};
use rumomail_core::store::StoreStats;
use rumomail_core::{Account, AccountId, Label, LabelColor, LabelId, ServiceEvent, system_labels};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// A stepper's arrow slot and the gap beside it: read-only values leave the
/// same room at their end so values share one trailing edge (A21).
const STEPPER_ARROW: Pixels = px(10.);
const STEPPER_GAP: Pixels = px(4.);
const STEPPER_TRAIL: Pixels = px(14.);

/// Which app opens `mailto:` links, as last read (A3). `None` until read.
#[derive(Clone, Debug, Default)]
pub struct DefaultMailAppState {
    pub loaded: bool,
    pub current: Option<rumomail_platform::mail_handler::DefaultMailApp>,
}
impl Global for DefaultMailAppState {}

/// Read which app opens `mailto:` links, off the UI thread, and redraw.
pub fn refresh_default_mail_app(cx: &mut App) {
    cx.spawn(async move |cx| {
        let current = cx
            .background_spawn(async move { rumomail_platform::mail_handler::current_default() })
            .await;
        cx.update(|cx| {
            cx.set_global(DefaultMailAppState {
                loaded: true,
                current,
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Whether RumoMail opens at login, as macOS last said (A2). `None` until
/// read.
#[derive(Clone, Debug, Default)]
pub struct LoginItemState(pub Option<rumomail_platform::login_item::LoginItemStatus>);
impl Global for LoginItemState {}

pub fn login_item_state(cx: &App) -> Option<rumomail_platform::login_item::LoginItemStatus> {
    cx.try_global::<LoginItemState>().and_then(|s| s.0.clone())
}

/// Ask macOS (off the UI thread: `SMAppService` talks to a daemon).
pub fn refresh_login_item(cx: &mut App) {
    let demo = AppState::get(cx).config.demo;
    cx.spawn(async move |cx| {
        let status = if demo {
            rumomail_platform::login_item::LoginItemStatus::Unavailable {
                reason: "Off in the demo".into(),
            }
        } else {
            cx.background_spawn(async move { rumomail_platform::login_item::status() })
                .await
        };
        cx.update(|cx| {
            cx.set_global(LoginItemState(Some(status)));
            cx.refresh_windows();
        });
    })
    .detach();
}

/// The "Default mail app" value: "RumoMail", "Mail", "Checking…".
pub fn default_mail_app_text(cx: &App) -> String {
    match cx.try_global::<DefaultMailAppState>() {
        Some(DefaultMailAppState {
            loaded: true,
            current: Some(app),
        }) if app.is_rumomail => "RumoMail".to_owned(),
        Some(DefaultMailAppState {
            loaded: true,
            current: Some(app),
        }) => app.name.clone(),
        Some(DefaultMailAppState { loaded: true, .. }) => "None".to_owned(),
        _ => "Checking…".to_owned(),
    }
}

/// Change the theme mode everywhere and remember it.
pub fn set_theme_mode(mode: ThemeMode, cx: &mut App) {
    Theme::set_mode(mode, cx);
    persist::update(cx, |state| state.theme = Some(mode.as_config().to_owned()));
    prefs::update_config(cx, |config| config.ui.theme = mode.as_config().to_owned());
    cx.refresh_windows();
}

/// Directory containing custom `.toml` themes for the current data directory.
pub fn themes_dir(cx: &App) -> Option<PathBuf> {
    cx.try_global::<AppState>()
        .map(|state| state.config.paths.themes_dir())
}

/// Change the active colour theme everywhere and remember it in `ui-state.json`
/// and `config.toml`.
pub fn set_color_theme(id: &str, cx: &mut App) -> std::sync::Arc<crate::theme::ThemeSpec> {
    let dir = themes_dir(cx);
    let spec = Theme::set_by_id(id, dir.as_deref(), cx);
    let saved_id = spec.id.clone();
    persist::update(cx, move |state| state.theme_name = Some(saved_id));
    let config_id = spec.id.clone();
    prefs::update_config(cx, move |config| config.ui.theme_name = Some(config_id));
    cx.refresh_windows();
    spec
}

/// Cycle to the next available colour theme (built-in + custom) and remember it.
pub fn cycle_color_theme(cx: &mut App) -> std::sync::Arc<crate::theme::ThemeSpec> {
    let dir = themes_dir(cx);
    let spec = Theme::cycle_theme(dir.as_deref(), cx);
    let saved_id = spec.id.clone();
    persist::update(cx, move |state| state.theme_name = Some(saved_id));
    let config_id = spec.id.clone();
    prefs::update_config(cx, move |config| config.ui.theme_name = Some(config_id));
    cx.refresh_windows();
    spec
}

/// Apply and persist global UI font (`None` = theme/system default).
pub fn set_font_ui(font: Option<String>, cx: &mut App) {
    let cleaned = font.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    prefs::update_config(cx, |config| config.ui.font_ui = cleaned.clone());
    let fonts = crate::theme::FontOverrides::from_ui_config(&AppState::get(cx).config.ui);
    Theme::set_fonts(fonts, cx);
}

/// Apply and persist global monospace font (`None` = theme/default Menlo).
pub fn set_font_mono(font: Option<String>, cx: &mut App) {
    let cleaned = font.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    prefs::update_config(cx, |config| config.ui.font_mono = cleaned.clone());
    let fonts = crate::theme::FontOverrides::from_ui_config(&AppState::get(cx).config.ui);
    Theme::set_fonts(fonts, cx);
}

/// Apply and persist reading body text size in pixels (12..=20).
pub fn set_font_size(size: u32, cx: &mut App) {
    let size = size.clamp(12, 20);
    prefs::update_config(cx, |config| config.ui.font_size = size);
    let fonts = crate::theme::FontOverrides::from_ui_config(&AppState::get(cx).config.ui);
    Theme::set_fonts(fonts, cx);
}

/// The pages, in the order of the left column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Page {
    #[default]
    General,
    Accounts,
    /// The rumomail.com account: the same on every computer.
    Sync,
    /// The order of the sidebar's entries and which are hidden.
    Sidebar,
    Labels,
    /// Gmail filters, vacation responder, blocked senders.
    Rules,
    Notifications,
    Assistant,
    /// What RumoMail learns from what the user does, and the heartbeat.
    Learning,
    Agents,
    Shortcuts,
    Data,
}

impl Page {
    pub const ALL: [Page; 12] = [
        Page::General,
        Page::Accounts,
        Page::Sync,
        Page::Sidebar,
        Page::Labels,
        Page::Rules,
        Page::Notifications,
        Page::Assistant,
        Page::Learning,
        Page::Agents,
        Page::Shortcuts,
        Page::Data,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Page::General => "General",
            Page::Accounts => "Accounts",
            Page::Sync => "Sync",
            Page::Sidebar => "Sidebar",
            Page::Labels => "Labels",
            Page::Rules => "Rules",
            Page::Notifications => "Notifications",
            Page::Assistant => "Assistant",
            Page::Learning => "Learning",
            Page::Agents => "Agents (MCP)",
            Page::Shortcuts => "Shortcuts",
            Page::Data => "Data",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Page::General => IconName::Settings,
            Page::Accounts => IconName::User,
            Page::Sync => IconName::Refresh,
            Page::Sidebar => IconName::Sidebar,
            Page::Labels => IconName::Tag,
            Page::Rules => IconName::Layers,
            Page::Notifications => IconName::Mail,
            Page::Assistant => IconName::Sparkles,
            Page::Learning => IconName::Clock,
            Page::Agents => IconName::Command,
            Page::Shortcuts => IconName::Keyboard,
            Page::Data => IconName::File,
        }
    }
}

struct RequestedPage(Page);
impl Global for RequestedPage {}

/// Make the next [`Settings::new`] open on `page`. For actions that lead to
/// one page (`OpenMcpSettings`, `OpenNotificationSettings`, `ManageLabels`,
/// `EditAccountTag`): call this, then open the Settings overlay.
pub fn request_page(page: Page, cx: &mut App) {
    cx.set_global(RequestedPage(page));
}

/// Where Settings should open: a page, a row on it and whether that row is
/// activated at once (a text row starts being edited). For commands that
/// lead to one field: "New label…", "New shared label…", "Edit account tag…".
#[derive(Clone, Debug, PartialEq)]
pub struct StartAt {
    pub page: Page,
    /// A disclosure row to open first (the account the row belongs to).
    pub expand: Option<RowId>,
    pub row: RowId,
    pub activate: bool,
}

struct RequestedStart(StartAt);
impl Global for RequestedStart {}

/// The account whose labels the next [`Settings::new`] shows (a label's
/// context menu in the sidebar, A6).
struct RequestedLabelsAccount(AccountId);
impl Global for RequestedLabelsAccount {}

/// Open Settings > Labels on `label` of `account`, at its `row` (name or
/// colour), editing it when `activate`.
pub fn open_label_settings(
    account: AccountId,
    row: RowId,
    label: LabelId,
    activate: bool,
    cx: &mut App,
) {
    cx.set_global(RequestedLabelsAccount(account));
    chrome::open_settings_at(
        StartAt {
            page: Page::Labels,
            expand: Some(RowId::Label(label)),
            row,
            activate,
        },
        cx,
    );
}

/// Make the next [`Settings::new`] open at `start`.
pub fn request_start(start: StartAt, cx: &mut App) {
    cx.set_global(RequestedStart(start));
}

pub struct Settings {
    focus_handle: FocusHandle,
    mailbox: Entity<Mailbox>,
    page: Page,
    /// The row under the cursor (rows are rebuilt on every render).
    cursor: Option<RowId>,
    expanded: HashSet<RowId>,
    /// A destructive row pressed once, waiting for the second press.
    confirm: Option<RowId>,
    labels_account: Option<AccountId>,
    editing: Option<(RowId, TextKind)>,
    editor: Entity<TextInput>,
    secret_editor: Entity<TextInput>,
    multiline_editor: Entity<TextInput>,
    scroll: ScrollHandle,
    stats: Option<StoreStats>,
    attachment_bytes: Option<u64>,
    ai_status: Option<AiStatus>,
    ai_checking: bool,
    /// What Roder reports (provider, models), read when the Assistant page
    /// is shown (A21); a copy of the session's [`assistant::RoderInfoCache`].
    roder_info: Option<assistant::RoderInfo>,
    /// The model picker, open over Settings.
    model_picker: Option<HostedModelPicker>,
    /// The searchable font picker, open over Settings.
    font_picker: Option<HostedFontPicker>,
    /// Live custom theme builder draft when creating/editing a custom theme.
    pub(super) theme_draft: Option<theme_builder::ThemeDraft>,
    suggestions: Vec<SharedLabelSuggestion>,
    audit: Vec<McpAuditEntry>,
    mcp_token: Option<Result<String, String>>,
    mcp_snippets: Vec<(String, String)>,
    mcp_status: Option<McpServerStatus>,
    /// Available colour themes (5 built-in + custom `.toml` files), discovered
    /// once when Settings opens so rendering never touches the filesystem.
    pub(super) themes: Vec<crate::theme::ThemeSpec>,
    /// Capabilities, retention, rules and the shortcut recorder (`more.rs`).
    extra: more::Extra,
    /// Settings › Learning (`learning.rs`).
    learning: learning::PageState,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for Settings {}

/// The model picker and what keeps it connected to Settings.
struct HostedModelPicker {
    view: Entity<model_picker::ModelPicker>,
    _subscriptions: [Subscription; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FontTarget {
    GlobalUi,
    GlobalMono,
    DraftUi,
    DraftMono,
}

struct HostedFontPicker {
    target: FontTarget,
    view: Entity<font_picker::FontPicker>,
    _subscriptions: [Subscription; 2],
}

impl Focusable for Settings {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Size of a directory tree in bytes. Blocking.
fn directory_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => directory_bytes(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

impl Settings {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        prefs::install(cx);
        if cx.has_global::<RequestedStart>() {
            let start = cx.remove_global::<RequestedStart>().0;
            let mut this = Self::on_page(start.page, window, cx);
            if cx.has_global::<RequestedLabelsAccount>() {
                this.labels_account = Some(cx.remove_global::<RequestedLabelsAccount>().0);
            }
            if let Some(parent) = start.expand.clone() {
                this.expanded.insert(parent);
            }
            // After the overlay has been given focus: starting to edit
            // moves focus into the field.
            cx.defer_in(window, move |this, window, cx| {
                this.select(start.row.clone(), cx);
                if start.activate && this.cursor.as_ref() == Some(&start.row) {
                    this.activate(window, cx);
                }
            });
            return this;
        }
        let page = if cx.has_global::<RequestedPage>() {
            cx.remove_global::<RequestedPage>().0
        } else {
            Page::default()
        };
        Self::on_page(page, window, cx)
    }

    /// Settings opened on a given page.
    pub fn on_page(page: Page, window: &mut Window, cx: &mut Context<Self>) -> Self {
        prefs::install(cx);
        let mailbox = AppState::mailbox(cx);
        let editor = cx.new(|cx| TextInput::single_line(window, cx));
        let secret_editor = cx.new(|cx| TextInput::single_line(window, cx).masked());
        let multiline_editor = cx.new(|cx| {
            TextInput::multi_line(window, cx)
                .min_rows(3)
                .max_height(px(140.))
        });
        let mut subscriptions = vec![
            cx.observe(&mailbox, |_, _, cx| cx.notify()),
            cx.subscribe(&mailbox, Self::on_mailbox_event),
            cx.observe_global::<Theme>(|_, cx| cx.notify()),
            cx.observe_global::<assistant::RoderInfoCache>(|this, cx| this.sync_roder_info(cx)),
        ];
        for input in [&editor, &secret_editor, &multiline_editor] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this, input, event: &TextInputEvent, window, cx| match event {
                    TextInputEvent::Submitted | TextInputEvent::Blurred => {
                        this.commit_edit(window, cx);
                    }
                    // A23: the Shortcuts filter narrows the list as it is
                    // typed.
                    TextInputEvent::Changed
                        if matches!(this.editing, Some((RowId::ShortcutsFilter, _))) =>
                    {
                        let text = input.read(cx).text().to_owned();
                        this.set_shortcut_filter(&text, cx);
                    }
                    _ => {}
                },
            ));
        }
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            mailbox,
            page,
            cursor: None,
            expanded: HashSet::new(),
            confirm: None,
            labels_account: None,
            editing: None,
            editor,
            secret_editor,
            multiline_editor,
            scroll: ScrollHandle::new(),
            stats: None,
            attachment_bytes: None,
            ai_status: None,
            ai_checking: false,
            roder_info: None,
            model_picker: None,
            font_picker: None,
            theme_draft: None,
            suggestions: Vec::new(),
            audit: Vec::new(),
            mcp_token: None,
            mcp_snippets: Vec::new(),
            mcp_status: None,
            themes: crate::theme::discover_themes(themes_dir(cx).as_deref()),
            extra: more::Extra::default(),
            learning: learning::PageState::default(),
            _subscriptions: subscriptions,
        };
        this.load_extra(cx);
        this.page_shown(cx);
        this
    }

    // ---- reading (tests and hosts) ----

    pub fn page(&self) -> Page {
        self.page
    }

    /// The row under the cursor.
    pub fn current_row(&self, cx: &App) -> Option<Row> {
        let rows = self.rows(cx);
        self.cursor_index(&rows).map(|index| rows[index].clone())
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    pub fn is_expanded(&self, id: &RowId) -> bool {
        self.expanded.contains(id)
    }

    pub fn stats(&self) -> Option<&StoreStats> {
        self.stats.as_ref()
    }

    fn cursor_index(&self, rows: &[Row]) -> Option<usize> {
        self.cursor
            .as_ref()
            .and_then(|id| rows.iter().position(|row| &row.id == id))
            .or_else(|| rows.iter().position(Row::is_selectable))
    }

    // ---- navigation ----

    pub fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page == page {
            return;
        }
        self.page = page;
        self.cursor = None;
        self.confirm = None;
        self.editing = None;
        self.cancel_recording(cx);
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        self.page_shown(cx);
        cx.notify();
    }

    fn step_page(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = Page::ALL.len() as isize;
        let at = Page::ALL.iter().position(|p| *p == self.page).unwrap_or(0) as isize;
        self.show_page(Page::ALL[(at + delta).rem_euclid(count) as usize], cx);
    }

    /// Load what a page shows beyond the shared state.
    fn page_shown(&mut self, cx: &mut Context<Self>) {
        match self.page {
            Page::Labels => self.load_suggestions(cx),
            Page::Rules => self.load_rules(true, cx),
            Page::Agents => self.load_agents(cx),
            Page::Data => self.load_stats(cx),
            Page::Assistant => self.load_roder_info(false, cx),
            Page::Learning => self.load_learning(cx),
            Page::General => {
                refresh_default_mail_app(cx);
                refresh_login_item(cx);
            }
            _ => {}
        }
    }

    /// Show what is known about Roder at once and read it again off the UI
    /// thread (A21), unless that was done a moment ago (`force`: "Check
    /// again"). Nothing is run under `--demo`.
    fn load_roder_info(&mut self, force: bool, cx: &mut Context<Self>) {
        assistant::RoderInfoCache::refresh(force, cx);
        self.sync_roder_info(cx);
    }

    /// Take the session's copy of what Roder reported; an open model
    /// picker gets the new list.
    fn sync_roder_info(&mut self, cx: &mut Context<Self>) {
        let info = assistant::RoderInfoCache::get(cx).cloned();
        let loading = assistant::RoderInfoCache::is_loading(cx);
        let changed = info != self.roder_info;
        if changed {
            self.roder_info = info;
        }
        if let Some(hosted) = &self.model_picker {
            let view = hosted.view.clone();
            if changed || view.read(cx).is_loading() != loading {
                let menu = self.model_menu(cx);
                view.update(cx, |picker, cx| picker.set_menu(menu, loading, cx));
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn model_menu(&self, cx: &App) -> assistant::ModelMenu {
        let info = self.roder_info.clone().unwrap_or_default();
        let configured = AppState::get(cx).config.ai.model.clone();
        assistant::model_menu(&info, configured.as_deref())
    }

    /// Open the model picker over Settings, with what is known now; Roder
    /// is asked again in the background.
    pub fn open_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.model_picker.is_some() {
            return;
        }
        let menu = self.model_menu(cx);
        let loading = assistant::RoderInfoCache::is_loading(cx);
        let view = cx.new(|cx| model_picker::ModelPicker::new(menu, loading, window, cx));
        let subscriptions = [
            cx.subscribe_in(
                &view,
                window,
                |this, view, event: &model_picker::ModelPickerEvent, window, cx| {
                    let model_picker::ModelPickerEvent::Chosen(choice) = event;
                    let query = view.read(cx).query(cx);
                    this.choose_model(choice.clone(), query, window, cx);
                },
            ),
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_model_picker(window, cx);
            }),
        ];
        window.focus(&view.focus_handle(cx), cx);
        self.model_picker = Some(HostedModelPicker {
            view,
            _subscriptions: subscriptions,
        });
        self.load_roder_info(false, cx);
        cx.notify();
    }

    /// The open model picker (tests).
    pub fn model_picker(&self) -> Option<Entity<model_picker::ModelPicker>> {
        self.model_picker.as_ref().map(|hosted| hosted.view.clone())
    }

    fn close_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.model_picker.take().is_some() {
            // Back to the Model row (unless a field is being edited: the
            // custom reference).
            if self.editing.is_none() {
                window.focus(&self.focus_handle, cx);
            }
            cx.notify();
        }
    }

    fn open_font_picker(
        &mut self,
        target: FontTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.font_picker.is_some() {
            return;
        }
        let (role, default_label, current) = match target {
            FontTarget::GlobalUi => (
                font_picker::FontRole::Ui,
                "System / theme default",
                AppState::get(cx).config.ui.font_ui.clone(),
            ),
            FontTarget::GlobalMono => (
                font_picker::FontRole::Mono,
                "Menlo / theme default",
                AppState::get(cx).config.ui.font_mono.clone(),
            ),
            FontTarget::DraftUi => {
                let dark = Theme::get(cx).dark;
                let cur = self
                    .theme_draft
                    .as_ref()
                    .and_then(|d| d.colors(dark).font_ui.clone());
                (font_picker::FontRole::Ui, "System default", cur)
            }
            FontTarget::DraftMono => {
                let dark = Theme::get(cx).dark;
                let cur = self
                    .theme_draft
                    .as_ref()
                    .and_then(|d| d.colors(dark).font_mono.clone());
                (font_picker::FontRole::Mono, "Menlo (default)", cur)
            }
        };
        let view =
            cx.new(|cx| font_picker::FontPicker::new(role, default_label, current, window, cx));
        let subscriptions = [
            cx.subscribe_in(
                &view,
                window,
                |this, _, event: &font_picker::FontPickerEvent, _window, cx| {
                    let font_picker::FontPickerEvent::Chosen(choice) = event;
                    this.choose_font(choice.clone(), cx);
                },
            ),
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_font_picker(window, cx);
            }),
        ];
        window.focus(&view.focus_handle(cx), cx);
        self.font_picker = Some(HostedFontPicker {
            target,
            view,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    fn close_font_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.font_picker.take().is_some() {
            if self.editing.is_none() {
                window.focus(&self.focus_handle, cx);
            }
            cx.notify();
        }
    }

    fn choose_font(&mut self, choice: font_picker::FontChoice, cx: &mut Context<Self>) {
        let Some(target) = self.font_picker.as_ref().map(|p| p.target) else {
            return;
        };
        let family = match choice {
            font_picker::FontChoice::Default => None,
            font_picker::FontChoice::Family(name) => Some(name),
        };
        match target {
            FontTarget::GlobalUi => set_font_ui(family, cx),
            FontTarget::GlobalMono => set_font_mono(family, cx),
            FontTarget::DraftUi => {
                let dark = Theme::get(cx).dark;
                if let Some(draft) = &mut self.theme_draft {
                    draft.colors_mut(dark).font_ui = family;
                    self.preview_theme_draft(cx);
                }
            }
            FontTarget::DraftMono => {
                let dark = Theme::get(cx).dark;
                if let Some(draft) = &mut self.theme_draft {
                    draft.colors_mut(dark).font_mono = family;
                    self.preview_theme_draft(cx);
                }
            }
        }
        cx.notify();
    }

    fn preview_theme_draft(&self, cx: &mut App) {
        if let Some(draft) = &self.theme_draft {
            Theme::set_spec(std::sync::Arc::new(draft.to_spec()), cx);
        }
    }

    fn cancel_theme_draft(&mut self, cx: &mut Context<Self>) {
        if let Some(draft) = self.theme_draft.take() {
            Theme::set_spec(draft.previous, cx);
            cx.notify();
        }
    }

    fn choose_model(
        &mut self,
        choice: assistant::Choice,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use assistant::Choice;
        match choice {
            Choice::Default => self.config(cx, |c| rumomail_ai::models::set_model(c, None)),
            Choice::Model(reference) | Choice::Custom(reference) => self.config(cx, |c| {
                let model = Some(reference.trim().to_owned()).filter(|m| !m.is_empty());
                rumomail_ai::models::set_model(c, model);
            }),
            Choice::CustomPrompt => {
                // Type the reference: what was typed in the picker, or the
                // current one.
                let value = match query.trim() {
                    "" => AppState::get(cx)
                        .config
                        .ai
                        .model
                        .clone()
                        .unwrap_or_default(),
                    typed => typed.to_owned(),
                };
                self.select(RowId::AiModel, cx);
                self.begin_edit(RowId::AiModel, value, TextKind::Plain, window, cx);
            }
        }
    }

    pub fn roder_info(&self) -> Option<&assistant::RoderInfo> {
        self.roder_info.as_ref()
    }

    /// Put the cursor on a row (and make sure it is on screen).
    pub fn select(&mut self, id: RowId, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        if let Some(index) = rows.iter().position(|row| row.id == id) {
            if self.cursor.as_ref() != Some(&id) {
                self.confirm = None;
            }
            self.cursor = Some(id);
            self.scroll.scroll_to_item(index);
            cx.notify();
        }
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        let selectable: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.is_selectable())
            .map(|(index, _)| index)
            .collect();
        if selectable.is_empty() {
            return;
        }
        let current = self.cursor_index(&rows);
        let at = current
            .and_then(|index| selectable.iter().position(|i| *i == index))
            .unwrap_or(0);
        let next = (at as isize)
            .saturating_add(delta)
            .clamp(0, selectable.len() as isize - 1) as usize;
        let index = selectable[next];
        self.cursor = Some(rows[index].id.clone());
        self.confirm = None;
        // Keep the section header above the first row in view.
        self.scroll
            .scroll_to_item(if next == 0 { 0 } else { index });
        cx.notify();
    }

    fn jump(&mut self, to_end: bool, cx: &mut Context<Self>) {
        self.move_cursor(
            if to_end {
                isize::MAX / 2
            } else {
                isize::MIN / 2
            },
            cx,
        );
    }

    // ---- activation ----

    fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.current_row(cx) else {
            return;
        };
        self.cursor = Some(row.id.clone());
        match &row.control {
            Control::Text { value, kind, .. } => {
                self.begin_edit(row.id.clone(), value.clone(), *kind, window, cx);
            }
            Control::Disclosure { open, .. } => self.set_expanded(row.id.clone(), !open, cx),
            _ => {
                if let Some(value) = row.activated() {
                    self.apply(row.id, value, window, cx);
                }
            }
        }
    }

    fn adjust(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.current_row(cx) else {
            return;
        };
        self.cursor = Some(row.id.clone());
        if let Control::Disclosure { .. } = row.control {
            self.set_expanded(row.id, delta > 0, cx);
        } else if let Some(value) = row.adjusted(delta) {
            self.apply(row.id, value, window, cx);
        }
    }

    fn set_expanded(&mut self, id: RowId, open: bool, cx: &mut Context<Self>) {
        if open {
            self.expanded.insert(id);
        } else {
            self.expanded.remove(&id);
        }
        cx.notify();
    }

    fn editor_for(&self, kind: TextKind) -> &Entity<TextInput> {
        match kind {
            TextKind::Plain => &self.editor,
            TextKind::Secret => &self.secret_editor,
            TextKind::Multiline => &self.multiline_editor,
        }
    }

    fn begin_edit(
        &mut self,
        id: RowId,
        value: String,
        kind: TextKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.editor_for(kind).clone();
        editor.update(cx, |input, cx| {
            input.set_text(value, cx);
            input.select_all_text(cx);
            input.focus(window, cx);
        });
        self.editing = Some((id, kind));
        cx.notify();
    }

    fn commit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, kind)) = self.editing.take() else {
            return;
        };
        let value = self.editor_for(kind).read(cx).text().to_owned();
        window.focus(&self.focus_handle, cx);
        self.apply(id, Value::Text(value), window, cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    /// Ask twice before something that cannot be taken back.
    fn confirmed(&mut self, id: &RowId, cx: &mut Context<Self>) -> bool {
        if self.confirm.as_ref() == Some(id) {
            self.confirm = None;
            true
        } else {
            self.confirm = Some(id.clone());
            cx.notify();
            false
        }
    }

    // ---- changing things ----

    /// Run a service call off the UI thread; say so if it fails.
    fn call(
        &mut self,
        what: &'static str,
        cx: &mut Context<Self>,
        work: impl FnOnce(&dyn MailService) -> rumomail_core::Result<()> + Send + 'static,
    ) {
        let service = AppState::service(cx);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { work(service.as_ref()) })
                .await;
            this.update(cx, |this, cx| {
                if let Err(error) = result {
                    toast::show(Toast::error(format!("Could not {what}: {error}")), cx);
                }
                if this.page == Page::Labels {
                    this.load_suggestions(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn config(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut AppConfig)) {
        prefs::update_config(cx, change);
        cx.notify();
    }

    fn update_account(
        &mut self,
        id: AccountId,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Account),
    ) {
        let Some(mut account) = self.mailbox.read(cx).account(id).cloned() else {
            return;
        };
        let before = account.clone();
        change(&mut account);
        if account != before {
            self.call("save the account", cx, move |service| {
                service.update_account(&account)
            });
        }
    }

    /// Change one of an account's own (manual) identities.
    fn update_identity(
        &mut self,
        account: AccountId,
        email: &str,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Identity),
    ) {
        let Some(mut identity) = self
            .mailbox
            .read(cx)
            .identities_of(account)
            .find(|i| i.email == email)
            .cloned()
        else {
            return;
        };
        if !identity.is_editable() {
            return;
        }
        let before = identity.clone();
        change(&mut identity);
        if identity != before {
            self.call("save the address", cx, move |service| {
                service.save_identity(&identity)
            });
        }
    }

    /// The account whose labels the Labels page shows.
    pub fn labels_account(&self, cx: &App) -> Option<AccountId> {
        let mailbox = self.mailbox.read(cx);
        self.labels_account
            .filter(|id| mailbox.account(*id).is_some())
            .or_else(|| mailbox.default_account().map(|a| a.id))
    }

    fn label(&self, id: &LabelId, cx: &App) -> Option<(AccountId, Label)> {
        let account = self.labels_account(cx)?;
        let label = self.mailbox.read(cx).label(account, id.as_str())?.clone();
        Some((account, label))
    }

    fn copy(&mut self, text: String, what: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        toast::show(Toast::copied(format!("{what} copied")), cx);
    }

    /// Close Settings, then run `action` in the shell.
    fn leave_for(
        &mut self,
        action: Box<dyn gpui::Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.emit(DismissEvent);
        window.defer(cx, move |window, cx| window.dispatch_action(action, cx));
    }

    /// Apply a new value to a row. This is the one place settings change.
    pub fn apply(&mut self, id: RowId, value: Value, window: &mut Window, cx: &mut Context<Self>) {
        use RowId as R;
        use Value as V;
        if !matches!(value, V::Press) {
            self.confirm = None;
        }
        let (id, value) = match self.apply_more(id, value, window, cx) {
            Ok(()) => return,
            Err(other) => other,
        };
        let (id, value) = match self.apply_learning(id, value, cx) {
            Ok(()) => return,
            Err(other) => other,
        };
        match (id, value) {
            // ---- general ----
            (R::Theme, V::Index(i)) => {
                let modes = [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark];
                if let Some(mode) = modes.get(i) {
                    set_theme_mode(*mode, cx);
                }
            }
            (R::Density, V::Index(i)) => {
                if let Some(density) = Density::ALL.get(i) {
                    prefs::set_density(*density, cx);
                }
            }
            (R::ColorTheme, V::Index(i)) => {
                if let Some(spec) = self.themes.get(i).cloned() {
                    self.theme_draft = None;
                    set_color_theme(&spec.id, cx);
                }
            }
            (R::CreateCustomTheme, V::Press) => {
                let draft = theme_builder::ThemeDraft::from_current(Theme::get(cx), false);
                self.theme_draft = Some(draft);
                self.preview_theme_draft(cx);
                self.cursor = Some(R::DraftThemeName);
                cx.notify();
            }
            (R::EditCustomTheme, V::Press) => {
                let draft = theme_builder::ThemeDraft::from_current(Theme::get(cx), true);
                self.theme_draft = Some(draft);
                self.preview_theme_draft(cx);
                self.cursor = Some(R::DraftThemeName);
                cx.notify();
            }
            (R::DeleteCustomTheme, V::Press) => {
                if self.confirmed(&R::DeleteCustomTheme, cx)
                    && let Some(dir) = themes_dir(cx)
                {
                    let active = Theme::get(cx).spec.clone();
                    match crate::theme::delete_custom_theme(&dir, &active.id) {
                        Ok(()) => {
                            self.themes = crate::theme::discover_themes(Some(&dir));
                            set_color_theme(crate::theme::DEFAULT_THEME_ID, cx);
                            toast::show(
                                Toast::new(format!("Deleted theme \"{}\"", active.name)),
                                cx,
                            );
                        }
                        Err(error) => {
                            toast::show(Toast::error(error), cx);
                        }
                    }
                    cx.notify();
                }
            }
            (R::DraftThemeName, V::Text(name)) => {
                if let Some(draft) = &mut self.theme_draft {
                    draft.name = name;
                    self.preview_theme_draft(cx);
                }
            }
            (R::DraftThemeDescription, V::Text(description)) => {
                if let Some(draft) = &mut self.theme_draft {
                    draft.description = description;
                }
            }
            (R::DraftThemeAppearance, V::Index(i)) => {
                if let (Some(draft), Some(&polarity)) = (
                    &mut self.theme_draft,
                    theme_builder::ThemePolarity::ALL.get(i),
                ) {
                    draft.polarity = polarity;
                    self.preview_theme_draft(cx);
                }
            }
            (R::DraftThemeAccentSwatch, V::Index(i)) => {
                let dark = Theme::get(cx).dark;
                if let (Some(draft), Some(&hex)) =
                    (&mut self.theme_draft, crate::theme::ACCENT_SWATCHES.get(i))
                {
                    draft.colors_mut(dark).accent = hex.to_owned();
                    self.preview_theme_draft(cx);
                }
            }
            (R::DraftThemeAccentHex, V::Text(raw)) => {
                let trimmed = raw.trim();
                if crate::theme::parse_hex(trimmed).is_some() {
                    let dark = Theme::get(cx).dark;
                    if let Some(draft) = &mut self.theme_draft {
                        draft.colors_mut(dark).accent = trimmed.to_owned();
                        self.preview_theme_draft(cx);
                    }
                } else {
                    toast::show(Toast::error("Enter a hex colour such as #0a84ff"), cx);
                }
            }
            (R::DraftThemeBgSwatch, V::Index(i)) => {
                let dark = Theme::get(cx).dark;
                if let Some(draft) = &mut self.theme_draft {
                    let palette = if draft.editing_dark(dark) {
                        &crate::theme::DARK_BG_SWATCHES
                    } else {
                        &crate::theme::LIGHT_BG_SWATCHES
                    };
                    if let Some(&hex) = palette.get(i) {
                        draft.set_background_preset(hex, dark);
                        self.preview_theme_draft(cx);
                    }
                }
            }
            (R::DraftThemeBgHex, V::Text(raw)) => {
                let trimmed = raw.trim();
                if crate::theme::parse_hex(trimmed).is_some() {
                    let dark = Theme::get(cx).dark;
                    if let Some(draft) = &mut self.theme_draft {
                        draft.set_background_preset(trimmed, dark);
                        self.preview_theme_draft(cx);
                    }
                } else {
                    toast::show(Toast::error("Enter a hex colour such as #1c1916"), cx);
                }
            }
            (R::DraftThemeSurfaceHex, V::Text(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || crate::theme::parse_hex(trimmed).is_some() {
                    let dark = Theme::get(cx).dark;
                    if let Some(draft) = &mut self.theme_draft {
                        draft.colors_mut(dark).surface = trimmed.to_owned();
                        self.preview_theme_draft(cx);
                    }
                } else {
                    toast::show(
                        Toast::error("Enter a hex colour or leave blank for auto"),
                        cx,
                    );
                }
            }
            (R::DraftThemeSidebarHex, V::Text(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || crate::theme::parse_hex(trimmed).is_some() {
                    let dark = Theme::get(cx).dark;
                    if let Some(draft) = &mut self.theme_draft {
                        draft.colors_mut(dark).sidebar = trimmed.to_owned();
                        self.preview_theme_draft(cx);
                    }
                } else {
                    toast::show(
                        Toast::error("Enter a hex colour or leave blank for auto"),
                        cx,
                    );
                }
            }
            (R::DraftThemeTextHex, V::Text(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || crate::theme::parse_hex(trimmed).is_some() {
                    let dark = Theme::get(cx).dark;
                    if let Some(draft) = &mut self.theme_draft {
                        draft.colors_mut(dark).text = trimmed.to_owned();
                        self.preview_theme_draft(cx);
                    }
                } else {
                    toast::show(
                        Toast::error("Enter a hex colour or leave blank for auto"),
                        cx,
                    );
                }
            }
            (R::DraftThemeFontUi, V::Press) => {
                self.open_font_picker(FontTarget::DraftUi, window, cx);
            }
            (R::DraftThemeFontMono, V::Press) => {
                self.open_font_picker(FontTarget::DraftMono, window, cx);
            }
            (R::DraftThemeSave, V::Press) => {
                if let (Some(draft), Some(dir)) = (self.theme_draft.clone(), themes_dir(cx)) {
                    let spec = draft.to_spec();
                    match crate::theme::save_custom_theme(&dir, &spec) {
                        Ok(_) => {
                            // If the user renamed an existing custom theme, remove the old file.
                            if let Some(old_id) = draft.editing_id.as_deref()
                                && old_id != spec.id
                            {
                                let _ = crate::theme::delete_custom_theme(&dir, old_id);
                            }
                            self.theme_draft = None;
                            self.themes = crate::theme::discover_themes(Some(&dir));
                            set_color_theme(&spec.id, cx);
                            self.cursor = Some(R::ColorTheme);
                            toast::show(
                                Toast::success(format!("Saved theme \"{}\"", spec.name)),
                                cx,
                            );
                        }
                        Err(error) => {
                            toast::show(Toast::error(error), cx);
                        }
                    }
                    cx.notify();
                }
            }
            (R::DraftThemeCancel, V::Press) => {
                self.cancel_theme_draft(cx);
                self.cursor = Some(R::ColorTheme);
            }
            (R::FontUi, V::Press) => {
                self.open_font_picker(FontTarget::GlobalUi, window, cx);
            }
            (R::FontMono, V::Press) => {
                self.open_font_picker(FontTarget::GlobalMono, window, cx);
            }
            (R::FontSize, V::Index(i)) => {
                if let Some(&size) = FONT_SIZES.get(i) {
                    set_font_size(size, cx);
                }
            }
            (R::OpenThemesFolder, V::Press) => {
                if let Some(dir) = themes_dir(cx) {
                    match crate::theme::ensure_themes_folder(&dir) {
                        Ok(()) => {
                            self.themes = crate::theme::discover_themes(Some(&dir));
                            #[cfg(target_os = "macos")]
                            let _ = std::process::Command::new("open").arg(&dir).spawn();
                            toast::show(
                                Toast::new(format!("Themes folder: {}", dir.display())),
                                cx,
                            );
                        }
                        Err(error) => {
                            toast::show(
                                Toast::error(format!("Could not create themes folder: {error}")),
                                cx,
                            );
                        }
                    }
                    cx.notify();
                }
            }
            (R::DayHeaders, V::Bool(on)) => self.config(cx, |c| c.list.day_headers = on),
            (R::UndoSend, V::Index(i)) => self.config(cx, |c| {
                let (values, _) = presets_with(c.sync.undo_send_secs, &UNDO_WINDOWS);
                if let Some(v) = values.get(i) {
                    c.sync.undo_send_secs = *v;
                }
            }),

            // ---- accounts ----
            (R::AccountAlias(id), V::Text(alias)) => {
                self.update_account(id, cx, |a| a.alias = Account::normalize_alias(&alias));
            }
            (R::AccountColor(id), V::Index(i)) => {
                if let Some(color) = account_swatches().get(i).cloned() {
                    self.update_account(id, cx, |a| a.color = color);
                }
            }
            (R::AccountName(id), V::Text(name)) => {
                self.update_account(id, cx, |a| a.display_name = name.trim().to_owned());
            }
            (R::AccountSignature(id), V::Text(signature)) => {
                self.update_account(id, cx, |a| a.signature = signature.trim_end().to_owned());
            }
            // ---- sender identities ----
            (R::IdentityAdd(id), V::Text(text)) => {
                let text = text.trim();
                if text.is_empty() {
                    return;
                }
                let Some(address) = rumomail_core::Address::parse(text) else {
                    toast::show(
                        Toast::error(format!("\"{text}\" is not an e-mail address.")),
                        cx,
                    );
                    return;
                };
                let name = address.name.clone().unwrap_or_default();
                let identity = Identity::manual(id, &address.email, name.trim());
                self.expanded
                    .insert(R::Identity(id, identity.email.clone()));
                self.call("add the address", cx, move |service| {
                    service.save_identity(&identity)
                });
            }
            (R::IdentityName(id, email), V::Text(name)) => {
                self.update_identity(id, &email, cx, |i| i.name = name.trim().to_owned());
            }
            (R::IdentityReplyTo(id, email), V::Text(reply_to)) => {
                self.update_identity(id, &email, cx, |i| {
                    i.reply_to = Some(reply_to.trim().to_owned()).filter(|r| !r.is_empty());
                });
            }
            (R::IdentitySignature(id, email), V::Text(signature)) => {
                self.update_identity(id, &email, cx, |i| {
                    i.signature =
                        Some(signature.trim_end().to_owned()).filter(|s| !s.trim().is_empty());
                });
            }
            (R::IdentityDefault(id, email), V::Press) => {
                self.call("change the default address", cx, move |service| {
                    service.set_default_identity(id, Some(&email))
                });
            }
            (R::IdentityRemove(id, email), V::Press) => {
                if self.confirmed(&R::IdentityRemove(id, email.clone()), cx) {
                    self.expanded.remove(&R::Identity(id, email.clone()));
                    self.cursor = None;
                    self.call("remove the address", cx, move |service| {
                        service.delete_identity(id, &email).map(|_| ())
                    });
                }
            }
            (R::IdentityRefresh(id), V::Press) => {
                self.call("refresh the addresses from Gmail", cx, move |service| {
                    service.refresh_identities(id)
                });
                toast::show(Toast::new("Reading \"Send mail as\" from Gmail…"), cx);
            }
            (R::AccountNotify(id), V::Index(i)) => {
                if let Some(rule) = NotifyRule::ALL.get(i).copied() {
                    self.update_account(id, cx, |a| a.notify = rule);
                }
            }
            (R::AccountReauth(id), V::Press) => {
                crate::ui::accounts::request_reauth(id, cx);
                self.leave_for(Box::new(AddAccount), window, cx);
            }
            (R::AccountRemove(id), V::Press) => {
                if self.confirmed(&R::AccountRemove(id), cx) {
                    self.expanded.remove(&R::Account(id));
                    self.cursor = None;
                    self.call("remove the account", cx, move |service| {
                        service.remove_account(id)
                    });
                    toast::show(Toast::new("Removing the account…"), cx);
                }
            }
            (R::AddAccount, V::Press) => self.leave_for(Box::new(AddAccount), window, cx),
            (R::AllAccounts, V::Press) => {
                self.mailbox
                    .update(cx, |mailbox, cx| mailbox.set_scope(AccountScope::All, cx));
                cx.emit(DismissEvent);
            }
            (R::GoogleClientId, V::Text(value)) => self.config(cx, |c| {
                c.google.client_id = Some(value.trim().to_owned()).filter(|v| !v.is_empty());
            }),
            (R::GoogleClientSecret, V::Text(value)) => self.config(cx, |c| {
                c.google.client_secret = Some(value.trim().to_owned()).filter(|v| !v.is_empty());
            }),

            // ---- rumomail.com ----
            (R::SyncSignIn, V::Press) => cloud::sign_in(cx),
            (R::SyncCancel, V::Press) => cloud::cancel(cx),
            (R::SyncNow, V::Press) => cloud::sync_now(cx),
            (R::SyncManage, V::Press) => cx.open_url(&cloud::get(cx).account_url()),
            (R::SyncSignOut, V::Press) => {
                if self.confirmed(&R::SyncSignOut, cx) {
                    self.cursor = None;
                    cloud::sign_out(cx);
                }
            }

            // ---- labels ----
            (R::LabelsAccount, V::Index(i)) => {
                let account = self.mailbox.read(cx).accounts().get(i).map(|a| a.id);
                if account.is_some() {
                    self.labels_account = account;
                    cx.notify();
                }
            }
            (R::NewLabel, V::Text(name)) => {
                let (Some(account), false) = (self.labels_account(cx), name.trim().is_empty())
                else {
                    return;
                };
                let spec = LabelSpec {
                    name: name.trim().to_owned(),
                    color: None,
                    show_in_sidebar: true,
                };
                self.call("create the label", cx, move |service| {
                    service.create_label(account, &spec).map(|_| ())
                });
            }
            (R::LabelName(id), V::Text(name)) => {
                let Some((account, label)) = self.label(&id, cx) else {
                    return;
                };
                let name = name.trim().to_owned();
                if !name.is_empty() && name != label.name {
                    self.call("rename the label", cx, move |service| {
                        service.rename_label(account, &id, &name).map(|_| ())
                    });
                }
            }
            (R::LabelColor(id), V::Index(i)) => {
                let Some((account, label)) = self.label(&id, cx) else {
                    return;
                };
                let (colors, _) =
                    label_swatches(label.effective_color().map(|c| c.background.as_str()));
                let Some(choice) = colors.get(i) else { return };
                let color = choice.as_deref().and_then(LabelColor::from_background);
                self.call("change the colour", cx, move |service| {
                    service
                        .set_label_color(account, &id, color.as_ref(), ColorTarget::Local)
                        .map(|_| ())
                });
            }
            (R::LabelPushColor(id), V::Press) => {
                let Some((account, label)) = self.label(&id, cx) else {
                    return;
                };
                let color = label.effective_color().cloned();
                self.call("change the colour in Gmail", cx, move |service| {
                    service
                        .set_label_color(account, &id, color.as_ref(), ColorTarget::Gmail)
                        .map(|_| ())
                });
            }
            (R::LabelVisible(id), V::Bool(show)) => {
                let Some((account, label)) = self.label(&id, cx) else {
                    return;
                };
                let spec = LabelSpec {
                    name: label.name.clone(),
                    color: label.color.clone(),
                    show_in_sidebar: show,
                };
                self.call("change the label", cx, move |service| {
                    service.update_label(account, &id, &spec).map(|_| ())
                });
            }
            (R::LabelNotify(id), V::Index(i)) => {
                let Some((account, label)) = self.label(&id, cx) else {
                    return;
                };
                let mut local = label.local.clone();
                local.notify = i
                    .checked_sub(1)
                    .and_then(|at| NotifyRule::ALL.get(at).copied());
                self.call("change the label", cx, move |service| {
                    service.set_label_prefs(account, &id, &local).map(|_| ())
                });
            }
            (R::LabelShare(id), V::Press) => {
                let Some(account) = self.labels_account(cx) else {
                    return;
                };
                self.call("share the label", cx, move |service| {
                    service
                        .promote_label_to_shared(account, &id, &[])
                        .map(|_| ())
                });
            }
            (R::LabelDelete(id), V::Press) => {
                let Some(account) = self.labels_account(cx) else {
                    return;
                };
                if self.confirmed(&R::LabelDelete(id.clone()), cx) {
                    self.expanded.remove(&R::Label(id.clone()));
                    self.cursor = None;
                    self.call("delete the label", cx, move |service| {
                        service.delete_label(account, &id)
                    });
                }
            }
            (R::NewSharedLabel, V::Text(name)) => {
                if name.trim().is_empty() {
                    return;
                }
                let spec = SharedLabelSpec {
                    name: name.trim().to_owned(),
                    color: None,
                };
                self.call("create the shared label", cx, move |service| {
                    service.create_shared_label(&spec, &[]).map(|_| ())
                });
            }
            (R::SharedName(id), V::Text(name)) => {
                let Some(shared) = self.mailbox.read(cx).shared_label(id).cloned() else {
                    return;
                };
                let name = name.trim().to_owned();
                if !name.is_empty() && name != shared.name {
                    let spec = SharedLabelSpec {
                        name,
                        color: shared.color,
                    };
                    self.call("rename the shared label", cx, move |service| {
                        service.update_shared_label(id, &spec, false).map(|_| ())
                    });
                }
            }
            (R::SharedColor(id), V::Index(i)) => {
                let Some(shared) = self.mailbox.read(cx).shared_label(id).cloned() else {
                    return;
                };
                let (colors, _) =
                    label_swatches(shared.color.as_ref().map(|c| c.background.as_str()));
                let Some(choice) = colors.get(i) else { return };
                let spec = SharedLabelSpec {
                    name: shared.name,
                    color: choice.as_deref().and_then(LabelColor::from_background),
                };
                self.call("change the colour", cx, move |service| {
                    service.update_shared_label(id, &spec, false).map(|_| ())
                });
            }
            (R::SharedPushColor(id), V::Press) => {
                let Some(shared) = self.mailbox.read(cx).shared_label(id).cloned() else {
                    return;
                };
                let spec = SharedLabelSpec {
                    name: shared.name,
                    color: shared.color,
                };
                self.call("change the colour in Gmail", cx, move |service| {
                    service.update_shared_label(id, &spec, true).map(|_| ())
                });
            }
            (R::SharedLink(id, account), V::Bool(linked)) => {
                self.call("change the shared label", cx, move |service| {
                    if linked {
                        service.link_shared_label(id, account, None).map(|_| ())
                    } else {
                        service.unlink_shared_label(id, account).map(|_| ())
                    }
                });
            }
            (R::SharedDelete(id), V::Press) => {
                if self.confirmed(&R::SharedDelete(id), cx) {
                    self.expanded.remove(&R::Shared(id));
                    self.cursor = None;
                    self.call("delete the shared label", cx, move |service| {
                        service.delete_shared_label(id, false)
                    });
                }
            }
            (R::Suggestion(index), V::Press) => {
                let Some(suggestion) = self.suggestions.get(index).cloned() else {
                    return;
                };
                self.cursor = None;
                self.call("merge the labels", cx, move |service| {
                    service
                        .accept_shared_label_suggestion(&suggestion)
                        .map(|_| ())
                });
            }

            // ---- notifications, notch, codes ----
            (R::NotificationsEnabled, V::Bool(on)) => {
                self.config(cx, |c| c.notifications.enabled = on)
            }
            (R::NotificationPreview, V::Bool(on)) => {
                self.config(cx, |c| c.notifications.show_preview = on);
            }
            (R::NotificationSound, V::Bool(on)) => self.config(cx, |c| c.notifications.sound = on),
            (R::DockBadge, V::Bool(on)) => self.config(cx, |c| c.notifications.dock_badge = on),
            (R::QuietHours, V::Bool(on)) => {
                self.config(cx, |c| c.notifications.quiet_hours.enabled = on);
            }
            (R::QuietStart, V::Index(hour)) if hour < 24 => self.config(cx, |c| {
                c.notifications.quiet_hours.start_minute = hour as u16 * 60;
            }),
            (R::QuietEnd, V::Index(hour)) if hour < 24 => self.config(cx, |c| {
                c.notifications.quiet_hours.end_minute = hour as u16 * 60;
            }),
            (R::NotchEnabled, V::Bool(on)) => self.config(cx, |c| c.notch.enabled = on),
            (R::NotchNewMail, V::Bool(on)) => {
                self.config(cx, |c| c.notifications.notch_for_new_mail = on);
            }
            (R::NotchDuration, V::Index(i)) => self.config(cx, |c| {
                let (values, _) = presets_with(c.notch.duration_ms, &NOTCH_DURATIONS_MS);
                if let Some(v) = values.get(i) {
                    c.notch.duration_ms = *v;
                }
            }),
            (R::OtpEnabled, V::Bool(on)) => self.config(cx, |c| c.otp.enabled = on),
            (R::OtpAutoCopy, V::Bool(on)) => self.config(cx, |c| c.otp.auto_copy = on),
            (R::OtpAutoClear, V::Index(i)) => self.config(cx, |c| {
                let (values, _) = presets_with(c.otp.auto_clear_secs, &CLEAR_DELAYS);
                if let Some(v) = values.get(i) {
                    c.otp.auto_clear_secs = *v;
                }
            }),
            (R::OtpPostAction, V::Index(i)) => {
                if let Some(action) = POST_ACTIONS.get(i).copied() {
                    self.config(cx, |c| c.otp.post_action = action);
                }
            }
            (R::OtpNotify, V::Bool(on)) => self.config(cx, |c| c.otp.notify = on),
            (R::OtpShowCode, V::Bool(on)) => {
                self.config(cx, |c| c.otp.show_code_in_notification = on);
            }

            // ---- assistant ----
            (R::AiEnabled, V::Bool(on)) => self.config(cx, |c| c.ai.enabled = on),
            (R::RoderPath, V::Text(path)) => self.config(cx, |c| {
                let path = path.trim();
                c.ai.roder_path = (!path.is_empty()).then(|| PathBuf::from(path));
            }),
            (R::AiModel, V::Text(model)) => self.config(cx, |c| {
                let model = Some(model.trim().to_owned()).filter(|m| !m.is_empty());
                rumomail_ai::models::set_model(c, model);
            }),
            (R::AiConnect, V::Press) => {
                window.dispatch_action(Box::new(crate::keymap::ConnectAssistant), cx);
            }
            (R::AiRecheck, V::Press) => {
                self.recheck_ai(cx);
                self.load_roder_info(true, cx);
            }
            (R::AiModelChoice, V::Press) => self.open_model_picker(window, cx),
            (R::CanvasEnabled, V::Bool(on)) => self.config(cx, |c| c.canvas.enabled = on),
            (R::CanvasBriefing, V::Bool(on)) => {
                self.config(cx, |c| c.canvas.briefing_enabled = on);
            }
            (R::CanvasUnattended, V::Bool(on)) => {
                self.config(cx, |c| c.canvas.unattended_actions = on);
            }
            (R::CanvasWebSearch, V::Bool(on)) => self.config(cx, |c| c.canvas.web_search = on),
            (R::HomeEnabled, V::Bool(on)) => self.config(cx, |c| c.reading.home = on),
            (R::HomeSummary, V::Bool(on)) => self.config(cx, |c| c.reading.home_summary = on),
            (R::HomeSuggestions, V::Bool(on)) => {
                self.config(cx, |c| c.reading.home_suggestions = on);
            }
            (R::HomeWaitingOnYou, V::Bool(on)) => {
                self.config(cx, |c| c.reading.home_waiting_on_you = on);
            }
            (R::HomeWaitingOnThem, V::Bool(on)) => {
                self.config(cx, |c| c.reading.home_waiting_on_them = on);
            }
            (R::PreferPlainText, V::Bool(on)) => {
                self.config(cx, |c| c.reading.prefer_plain_text = on);
            }
            (R::FullHtml, V::Bool(on)) => self.config(cx, |c| c.reading.full_html = on),
            (R::DarkenEmails, V::Bool(on)) => self.config(cx, |c| c.reading.darken_emails = on),
            (R::LoadRemoteImages, V::Bool(on)) => {
                self.config(cx, |c| c.reading.load_remote_images = on);
            }
            (R::MakeDefaultMailApp, V::Press) => chrome::make_default_mail_app(cx),
            (R::OpenAtLogin, V::Bool(on)) => chrome::set_open_at_login(on, cx),
            (R::UpdatesAutoCheck, V::Bool(on)) => {
                self.config(cx, |c| c.updates.automatically_check = on);
            }
            (R::UpdatesAutoDownload, V::Bool(on)) => {
                self.config(cx, |c| c.updates.automatically_download = on);
            }
            (R::UpdatesCheckNow, V::Press) => {
                window.dispatch_action(Box::new(crate::keymap::CheckForUpdates), cx);
            }
            (R::AvatarsRemote, V::Bool(on)) => {
                self.config(cx, |c| c.avatars.remote_lookups = on);
            }
            (R::AvatarsContacts, V::Bool(on)) => self.config(cx, |c| c.avatars.contacts = on),
            (R::AvatarsInList, V::Bool(on)) => self.config(cx, |c| c.avatars.in_list = on),
            (R::AvatarsClear, V::Press) => crate::integration::avatars::clear(cx),

            // ---- agents ----
            (R::McpEnabled, V::Bool(on)) => {
                self.config(cx, |c| c.mcp.enabled = on);
                self.load_agents(cx);
            }
            (R::McpPort, V::Text(port)) => match port.trim().parse::<u16>() {
                Ok(port) if port >= 1024 => self.config(cx, |c| c.mcp.port = port),
                _ => {
                    toast::show(
                        Toast::warning("The port must be a number from 1024 to 65535"),
                        cx,
                    );
                }
            },
            (R::McpReadOnly, V::Bool(on)) => self.config(cx, |c| c.mcp.read_only = on),
            (R::McpSend, V::Index(i)) => {
                if let Some(policy) = POLICIES.get(i).copied() {
                    self.config(cx, |c| c.mcp.send = policy);
                }
            }
            (R::McpTrash, V::Index(i)) => {
                if let Some(policy) = POLICIES.get(i).copied() {
                    self.config(cx, |c| c.mcp.trash = policy);
                }
            }
            (R::McpDeleteLabel, V::Index(i)) => {
                if let Some(policy) = POLICIES.get(i).copied() {
                    self.config(cx, |c| c.mcp.delete_label = policy);
                }
            }
            (R::McpExposeCodes, V::Bool(on)) => {
                self.config(cx, |c| c.mcp.expose_one_time_codes = on);
            }
            (R::McpCopyUrl, V::Press) => {
                let url = AppState::get(cx).config.mcp.endpoint_url();
                self.copy(url, "URL", cx);
            }
            (R::McpCopyToken, V::Press) => {
                if let Some(Ok(token)) = self.mcp_token.clone() {
                    self.copy(token, "Token", cx);
                }
            }
            (R::McpRegenerateToken, V::Press) => {
                if self.confirmed(&R::McpRegenerateToken, cx) {
                    self.regenerate_token(cx);
                }
            }
            (R::McpCopySnippet(index), V::Press) => {
                if let Some((title, snippet)) = self.mcp_snippets.get(index).cloned() {
                    self.copy(snippet, &format!("Configuration for {title}"), cx);
                }
            }
            (R::McpRefreshAudit, V::Press) => self.load_agents(cx),

            // ---- sidebar ----
            (R::SidebarItem(key), V::Bool(show)) => {
                crate::ui::sidebar::customize::set_hidden(&key, !show, cx);
                cx.notify();
            }
            (R::SidebarItem(key), V::Step(delta)) => {
                crate::ui::sidebar::customize::move_entry(&key, delta, cx);
                cx.notify();
            }
            (R::SidebarReset, V::Press) => {
                crate::ui::sidebar::customize::reset(cx);
                cx.notify();
            }

            // ---- data ----
            (R::RefreshStats, V::Press) => self.load_stats(cx),
            (R::ClearCache, V::Press) if self.confirmed(&R::ClearCache, cx) => {
                self.clear_cache(cx);
            }
            _ => {}
        }
    }

    // ---- background loads ----

    fn load_stats(&mut self, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        let config = &AppState::get(cx).config;
        let attachments = (!config.demo).then(|| config.paths.attachments_dir());
        cx.spawn(async move |this, cx| {
            let (stats, bytes) = cx
                .background_spawn(async move {
                    (store.stats(), attachments.as_deref().map(directory_bytes))
                })
                .await;
            this.update(cx, |this, cx| {
                this.stats = stats.ok();
                this.attachment_bytes = bytes;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_suggestions(&mut self, cx: &mut Context<Self>) {
        let service = AppState::service(cx);
        cx.spawn(async move |this, cx| {
            let suggestions = cx
                .background_spawn(async move { service.shared_label_suggestions() })
                .await
                .unwrap_or_default();
            this.update(cx, |this, cx| {
                if this.suggestions != suggestions {
                    this.suggestions = suggestions;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Token, snippets and status from the MCP hooks; the audit trail from
    /// the store.
    fn load_agents(&mut self, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        let hooks = prefs::mcp_hooks(cx);
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let audit = store
                        .list_mcp_audit(None, pages::AUDIT_ROWS)
                        .unwrap_or_default();
                    let token = hooks.token.as_ref().map(|token| token());
                    let snippets = match (&hooks.snippets, &token) {
                        (Some(snippets), Some(Ok(token))) => snippets(token),
                        _ => Vec::new(),
                    };
                    let status = hooks.status.as_ref().map(|status| status());
                    (audit, token, snippets, status)
                })
                .await;
            this.update(cx, |this, cx| {
                (
                    this.audit,
                    this.mcp_token,
                    this.mcp_snippets,
                    this.mcp_status,
                ) = loaded;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn regenerate_token(&mut self, cx: &mut Context<Self>) {
        let Some(regenerate) = prefs::mcp_hooks(cx).regenerate_token else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { regenerate() }).await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(_) => {
                        toast::show(Toast::new("New token created. Update your clients."), cx);
                    }
                    Err(message) => {
                        toast::show(
                            Toast::error(format!("Could not create a new token: {message}")),
                            cx,
                        );
                    }
                }
                this.load_agents(cx);
            })
            .ok();
        })
        .detach();
    }

    fn recheck_ai(&mut self, cx: &mut Context<Self>) {
        let ai = AppState::ai(cx);
        self.ai_checking = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let status = cx.background_spawn(async move { ai.status() }).await;
            this.update(cx, |this, cx| {
                this.ai_checking = false;
                this.ai_status = Some(status);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Drop cached mail and downloaded attachments; the next sync fetches
    /// the mailbox again. Accounts, labels, drafts and the outbox stay.
    fn clear_cache(&mut self, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        let service = AppState::service(cx);
        let config = &AppState::get(cx).config;
        let attachments = (!config.demo).then(|| config.paths.attachments_dir());
        let accounts: Vec<AccountId> = self
            .mailbox
            .read(cx)
            .accounts()
            .iter()
            .map(|a| a.id)
            .collect();
        toast::show(Toast::new("Clearing the cache…"), cx);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    for account in accounts {
                        store.clear_mailbox(account)?;
                    }
                    if let Some(dir) = attachments
                        && let Err(error) = std::fs::remove_dir_all(&dir)
                        && error.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(rumomail_core::Error::from(error));
                    }
                    store.optimize()?;
                    service.sync_now(None);
                    Ok(())
                })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        toast::show(
                            Toast::success("Cache cleared. Mail is downloading again."),
                            cx,
                        );
                    }
                    Err(error) => {
                        toast::show(
                            Toast::error(format!("Could not clear the cache: {error}")),
                            cx,
                        );
                    }
                }
                // Lists read from the cache: make them read again.
                this.mailbox.update(cx, |mailbox, cx| {
                    let scope = mailbox.scope();
                    mailbox.set_query(
                        ThreadQuery::new(scope, MailboxView::label(system_labels::ALL_MAIL)),
                        cx,
                    );
                    mailbox.set_query(ThreadQuery::inbox(scope), cx);
                    mailbox.reload_accounts(cx);
                });
                this.load_stats(cx);
            })
            .ok();
        })
        .detach();
    }

    // ---- events ----

    fn on_mailbox_event(
        &mut self,
        _mailbox: Entity<Mailbox>,
        event: &MailboxEvent,
        cx: &mut Context<Self>,
    ) {
        if let MailboxEvent::Service(event) = event {
            self.on_service_event(event, cx);
        }
        match event {
            // A label created here got its Gmail id: follow it.
            MailboxEvent::Service(ServiceEvent::LabelIdAssigned {
                local_id, label_id, ..
            }) => {
                if self.expanded.remove(&RowId::Label(local_id.clone())) {
                    self.expanded.insert(RowId::Label(label_id.clone()));
                }
                cx.notify();
            }
            MailboxEvent::SharedLabelsChanged | MailboxEvent::LabelsChanged(_)
                if self.page == Page::Labels =>
            {
                self.load_suggestions(cx);
            }
            _ => {}
        }
    }

    fn on_cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.font_picker.is_some() {
            self.close_font_picker(window, cx);
        } else if self.model_picker.is_some() {
            self.close_model_picker(window, cx);
        } else if self.editing.is_some() {
            self.cancel_edit(window, cx);
        } else if self.recording().is_some() {
            self.cancel_recording(cx);
        } else if self.theme_draft.is_some() {
            self.cancel_theme_draft(cx);
        } else if self.confirm.take().is_some() {
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        // A sub-picker's field has the keyboard: its keys are its own.
        if self.model_picker.is_some() || self.font_picker.is_some() {
            return;
        }
        if self.editing.is_some() {
            // `cmd-enter` saves a multi-line value (plain `enter` is a line break).
            if key == "enter" && keymap::primary_modifier(modifiers) {
                self.commit_edit(window, cx);
                cx.stop_propagation();
            }
            return;
        }
        // Settings › Sidebar: `alt-up` / `alt-down` move the entry.
        if modifiers.alt
            && !modifiers.platform
            && !modifiers.control
            && matches!(key, "up" | "down")
            && let Some(row) = self.current_row(cx)
            && let Control::Order { up, down, .. } = row.control
        {
            let delta = if key == "up" { -1 } else { 1 };
            if (delta < 0 && up) || (delta > 0 && down) {
                self.apply(row.id, Value::Step(delta), window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if modifiers.platform || modifiers.control || modifiers.alt {
            return;
        }
        if self.shortcut_key(key, modifiers.shift, cx) {
            cx.stop_propagation();
            return;
        }
        // A23: `/` on the Shortcuts page types into the filter.
        if self.page == Page::Shortcuts && event.keystroke.key_char.as_deref() == Some("/") {
            let value = self.shortcut_filter().to_owned();
            self.cursor = Some(RowId::ShortcutsFilter);
            self.begin_edit(RowId::ShortcutsFilter, value, TextKind::Plain, window, cx);
            cx.stop_propagation();
            return;
        }
        match key {
            "left" => self.adjust(-1, window, cx),
            "right" => self.adjust(1, window, cx),
            "space" => self.activate(window, cx),
            "tab" if modifiers.shift => self.step_page(-1, cx),
            "tab" => self.step_page(1, cx),
            "j" => self.move_cursor(1, cx),
            "k" => self.move_cursor(-1, cx),
            "home" => self.jump(false, cx),
            "end" => self.jump(true, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    // ---- rendering ----

    fn render_control(
        &self,
        index: usize,
        row: &Row,
        selected: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let id = row.id.clone();
        Some(match &row.control {
            Control::Header | Control::Note | Control::Art(_) => return None,
            // A21: every control ends at one trailing edge, the end of a
            // stepper's `›` slot (see `render_row`).
            Control::Info(value) => div()
                .max_w(px(360.))
                .text_color(theme.text_muted)
                .child(value.clone())
                .into_any_element(),
            Control::Menu { value, detail } => div()
                .flex()
                .min_w_0()
                .max_w(px(400.))
                .items_center()
                .gap(space::S2)
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.text_muted)
                        .child(value.clone()),
                )
                .when(!detail.is_empty(), |el| {
                    el.child(
                        div()
                            .flex_none()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(detail.clone()),
                    )
                })
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(px(12.))
                        .color(theme.text_faint),
                )
                .when(selected, |el| el.child(KeyHint::keys("enter").subtle()))
                .into_any_element(),
            Control::Toggle(on) => {
                let on = *on;
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .w(px(30.))
                    .h(px(18.))
                    .px(px(2.))
                    .rounded(radius::FULL)
                    .bg(if on {
                        theme.accent
                    } else {
                        theme.border_strong
                    })
                    .when(on, |el| el.justify_end())
                    .child(
                        div()
                            .size(px(14.))
                            .rounded(radius::FULL)
                            .bg(theme.text_on_accent),
                    )
                    .into_any_element()
            }
            Control::Choice {
                options,
                selected: at,
            } => {
                if !row.control.is_stepper() {
                    div()
                        .flex()
                        .flex_none()
                        .rounded(radius::MD)
                        .border_1()
                        .border_color(theme.border_strong)
                        .overflow_hidden()
                        .children(options.iter().enumerate().map(|(option, label)| {
                            let id = id.clone();
                            let active = option == *at;
                            // `overflow_hidden` clips to a rectangle: the end
                            // segments round their own fill (and hover) to
                            // the container's inner corners.
                            let inner = radius::MD - px(1.);
                            let last = option + 1 == options.len();
                            div()
                                .when(option == 0, |el| el.rounded_l(inner))
                                .when(last, |el| el.rounded_r(inner))
                                .a11y(
                                    ("settings-choice", index * 64 + option),
                                    Role::RadioButton,
                                    label.clone(),
                                )
                                .aria_toggled(if active {
                                    Toggled::True
                                } else {
                                    Toggled::False
                                })
                                .px(space::S2)
                                .h(px(22.))
                                .flex()
                                .items_center()
                                .text_size(text::SM)
                                .when(active, |el| {
                                    el.bg(theme.accent).text_color(theme.text_on_accent)
                                })
                                .when(!active, |el| {
                                    el.text_color(theme.text_muted)
                                        .hover(|style| style.bg(theme.surface_hover))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.cursor = Some(id.clone());
                                    this.apply(id.clone(), Value::Index(option), window, cx);
                                }))
                                .child(label.clone())
                        }))
                        .into_any_element()
                } else {
                    let arrow = |shown: bool, glyph: &'static str| {
                        div()
                            .flex_none()
                            .w(STEPPER_ARROW)
                            .text_color(theme.text_faint)
                            .when(shown && selected, |el| el.child(glyph))
                    };
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(STEPPER_GAP)
                        .child(arrow(*at > 0, "‹"))
                        .child(options.get(*at).cloned().unwrap_or_default())
                        .child(arrow(at + 1 < options.len(), "›"))
                        .into_any_element()
                }
            }
            Control::Themes {
                options,
                selected: at,
            } => {
                let dark = theme.dark;
                let sys_accent = theme.env.accent;
                div()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .max_w(px(430.))
                    .gap(space::S1_5)
                    .children(options.iter().enumerate().map(|(option, item)| {
                        let id = id.clone();
                        let active = option == *at;
                        let preview = self
                            .themes
                            .get(option)
                            .map(|spec| spec.preview(dark, sys_accent));
                        let (bg_dot, surface_dot, accent_dot) = match preview {
                            Some(p) => (p.background, p.surface, p.accent),
                            None => (theme.background, theme.sidebar_solid, theme.accent),
                        };
                        div()
                            .a11y(
                                ("settings-theme", index * 64 + option),
                                Role::RadioButton,
                                item.name.clone(),
                            )
                            .aria_toggled(if active {
                                Toggled::True
                            } else {
                                Toggled::False
                            })
                            .flex()
                            .items_center()
                            .gap(space::S1_5)
                            .px(space::S2)
                            .h(px(26.))
                            .rounded(radius::MD)
                            .border_1()
                            .border_color(if active {
                                theme.border_focused
                            } else {
                                theme.border_strong
                            })
                            .bg(if active {
                                theme.accent_subtle
                            } else {
                                theme.control_fill
                            })
                            .text_size(text::SM)
                            .text_color(if active { theme.text } else { theme.text_muted })
                            .when(!active, |el| {
                                el.hover(|style| style.bg(theme.surface_hover))
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.cursor = Some(id.clone());
                                this.apply(id.clone(), Value::Index(option), window, cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .overflow_hidden()
                                    .rounded(radius::FULL)
                                    .border_1()
                                    .border_color(theme.border_strong)
                                    .child(div().w(px(6.)).h(px(12.)).bg(bg_dot))
                                    .child(div().w(px(5.)).h(px(12.)).bg(surface_dot))
                                    .child(div().w(px(6.)).h(px(12.)).bg(accent_dot)),
                            )
                            .child(item.name.clone())
                    }))
                    .into_any_element()
            }
            Control::Swatches {
                colors,
                selected: at,
            } => div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(3.))
                .children(colors.iter().enumerate().map(|(swatch, color)| {
                    let id = id.clone();
                    let active = Some(swatch) == *at;
                    let fill = color.as_deref().and_then(hex_color);
                    div()
                        .a11y(
                            ("settings-swatch", index * 64 + swatch),
                            Role::RadioButton,
                            match color {
                                Some(color) => format!("Colour {color}"),
                                None => "No colour".to_owned(),
                            },
                        )
                        .aria_toggled(if active {
                            Toggled::True
                        } else {
                            Toggled::False
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(18.))
                        .rounded(radius::FULL)
                        .border_2()
                        .border_color(if active {
                            theme.text
                        } else {
                            gpui::transparent_black()
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.cursor = Some(id.clone());
                            this.apply(id.clone(), Value::Index(swatch), window, cx);
                        }))
                        .child(match fill {
                            Some(fill) => div().size(px(12.)).rounded(radius::FULL).bg(fill),
                            // "No colour": an empty ring.
                            None => div()
                                .size(px(12.))
                                .rounded(radius::FULL)
                                .border_1()
                                .border_color(theme.text_faint),
                        })
                }))
                .into_any_element(),
            Control::Text {
                value,
                placeholder,
                kind,
            } => {
                if self
                    .editing
                    .as_ref()
                    .is_some_and(|(editing, _)| *editing == id)
                {
                    div()
                        .w(px(if *kind == TextKind::Multiline {
                            380.
                        } else {
                            300.
                        }))
                        .child(TextField::new(self.editor_for(*kind)))
                        .into_any_element()
                } else {
                    let shown = match kind {
                        TextKind::Secret if !value.is_empty() => "•".repeat(12),
                        TextKind::Multiline => pages::first_line(value),
                        _ => value.clone(),
                    };
                    let empty = shown.is_empty();
                    div()
                        .flex()
                        .min_w_0()
                        .max_w(px(360.))
                        .items_center()
                        .gap(space::S2)
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(if empty {
                                    theme.text_faint
                                } else {
                                    theme.text_muted
                                })
                                .child(if empty { placeholder.clone() } else { shown }),
                        )
                        .when(selected, |el| el.child(KeyHint::keys("enter").subtle()))
                        .into_any_element()
                }
            }
            Control::Button { .. } => div()
                .flex_none()
                .when(selected, |el| el.child(KeyHint::keys("enter").subtle()))
                .into_any_element(),
            Control::Keys {
                keys,
                customized,
                recording,
            } => div()
                .flex()
                .flex_none()
                .items_center()
                .gap(space::S2)
                .when(*recording, |el| {
                    el.child(
                        div()
                            .text_size(text::SM)
                            .text_color(theme.accent)
                            .child("Recording…"),
                    )
                })
                .when(*customized && !*recording, |el| {
                    el.child(
                        div()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child("Changed"),
                    )
                })
                .child(if keys.is_empty() {
                    div()
                        .text_size(text::SM)
                        .text_color(theme.text_faint)
                        .child(if *recording { "" } else { "None" })
                        .into_any_element()
                } else {
                    // A23: the shared rendering (chords in one cap, "then"
                    // between steps, "or" between alternatives).
                    let alternatives: Vec<&str> = keys.split("  or  ").collect();
                    crate::ui::help::shortcut_keys::ShortcutKeys::display(&alternatives)
                        .into_any_element()
                })
                .into_any_element(),
            Control::Order { up, down, .. } => {
                let arrow = |glyph: &'static str,
                             label: &'static str,
                             enabled: bool,
                             delta: isize,
                             slot: usize| {
                    let id = id.clone();
                    div()
                        .a11y(("settings-order", index * 2 + slot), Role::Button, label)
                        .aria_disabled(!enabled)
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.))
                        .rounded(radius::MD)
                        .text_size(text::SM)
                        .text_color(if enabled {
                            theme.text_muted
                        } else {
                            theme.text_faint
                        })
                        .when(!enabled, |el| el.opacity(0.45))
                        .when(enabled, |el| {
                            el.cursor_pointer()
                                .hover(|style| style.bg(theme.surface_active))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.cursor = Some(id.clone());
                                    this.apply(id.clone(), Value::Step(delta), window, cx);
                                }))
                        })
                        .child(glyph)
                };
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(2.))
                    .when(*up || *down, |el| {
                        el.child(arrow("↑", "Move up", *up, -1, 0)).child(arrow(
                            "↓",
                            "Move down",
                            *down,
                            1,
                            1,
                        ))
                    })
                    .into_any_element()
            }
            Control::Disclosure { detail, .. } => div()
                .min_w_0()
                .max_w(px(400.))
                .truncate()
                .text_size(text::SM)
                .text_color(theme.text_faint)
                .child(detail.clone())
                .into_any_element(),
        })
    }

    // The scale factor is for the bitmaps of `Control::Art` rows.
    #[allow(clippy::too_many_arguments)]
    fn render_row(
        &self,
        index: usize,
        row: &Row,
        selected: bool,
        focused: bool,
        theme: &Theme,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let indent = space::S4 + px(18.) * f32::from(row.indent);
        match &row.control {
            Control::Header => {
                return div()
                    .a11y_heading(("settings-header", index), 2, row.label.clone())
                    .flex_none()
                    .px(space::S4)
                    .pt(if index == 0 { space::S3 } else { space::S5 })
                    .pb(space::S1)
                    .text_size(text::XS)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text_faint)
                    .child(row.label.to_uppercase())
                    .into_any_element();
            }
            Control::Note => {
                return div()
                    .a11y_text(("settings-note", index), row.label.clone())
                    .flex_none()
                    .px(space::S4)
                    .pb(space::S1_5)
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(row.label.clone())
                    .into_any_element();
            }
            Control::Art(picture) => {
                // Decorative: only the text is in the accessibility tree.
                let (image, side) = match picture {
                    rows::Picture::Illustration(art) => (art.image(theme.dark, scale), 64.),
                    rows::Picture::AppIcon => (crate::brand::app_icon(theme.dark, 56., scale), 56.),
                };
                return div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(space::S3)
                    .px(space::S4)
                    .pb(space::S2)
                    .child(
                        gpui::img(image)
                            .flex_none()
                            .size(px(side))
                            .object_fit(gpui::ObjectFit::Contain),
                    )
                    .child(
                        div()
                            .a11y_text(("settings-art", index), row.label.clone())
                            .flex_1()
                            .min_w_0()
                            .text_size(text::SM)
                            .text_color(theme.text_muted)
                            .child(row.label.clone()),
                    )
                    .into_any_element();
            }
            _ => {}
        }
        let id = row.id.clone();
        let selectable = row.is_selectable();
        let danger = matches!(row.control, Control::Button { danger: true });
        let button = matches!(row.control, Control::Button { .. });
        let lead = match &row.control {
            Control::Disclosure { open, marker, .. } => Some(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(space::S1_5)
                    .child(
                        Icon::new(if *open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(px(12.))
                        .color(theme.text_faint),
                    )
                    .when_some(marker.as_deref().and_then(hex_color), |el, color| {
                        el.child(div().size(px(10.)).rounded(radius::FULL).bg(color))
                    }),
            ),
            // A sidebar entry: its check box (the row toggles it).
            Control::Order { visible, .. } => Some(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(14.))
                    .rounded(radius::SM)
                    .border_1()
                    .border_color(if *visible {
                        theme.accent
                    } else {
                        theme.border_strong
                    })
                    .when(*visible, |el| {
                        el.bg(theme.accent).child(
                            Icon::new(IconName::Check)
                                .size(px(10.))
                                .color(theme.text_on_accent),
                        )
                    }),
            ),
            _ => None,
        };
        let control = self.render_control(index, row, selected, theme, cx);
        // The cursor row is what a screen reader treats as focused while
        // the settings list has the keyboard.
        let role = match row.control {
            Control::Toggle(_) => Role::Switch,
            Control::Order { .. } => Role::CheckBox,
            Control::Button { .. } => Role::Button,
            _ => Role::ListBoxOption,
        };
        let disabled = row.disabled;
        div()
            .a11y(("settings-row", index), role, row.spoken())
            .aria_selected(selected)
            .aria_disabled(disabled)
            .when(disabled, |el| el.opacity(0.45))
            .when(selected, |el| el.aria_active_descendant())
            .map(|el| match row.control {
                Control::Toggle(true) | Control::Order { visible: true, .. } => {
                    el.aria_toggled(Toggled::True)
                }
                Control::Toggle(false) | Control::Order { visible: false, .. } => {
                    el.aria_toggled(Toggled::False)
                }
                _ => el,
            })
            .flex()
            .flex_none()
            .items_center()
            .gap(space::S3)
            .min_h(px(32.))
            .py(space::S1)
            .pl(indent)
            .pr(space::S4)
            .when(selected, |el| {
                el.bg(if focused {
                    theme.selection
                } else {
                    theme.selection_inactive
                })
            })
            .when(selectable && !selected, |el| {
                el.hover(|style| style.bg(theme.surface_hover))
            })
            .when(selectable, |el| {
                el.when(!disabled, |el| el.cursor_pointer())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.editing.is_some() {
                            return;
                        }
                        if this.cursor.as_ref() != Some(&id) {
                            this.confirm = None;
                        }
                        this.cursor = Some(id.clone());
                        window.focus(&this.focus_handle, cx);
                        this.activate(window, cx);
                    }))
            })
            .children(lead)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .debug_selector(move || format!("settings-row-{index}-label"))
                    .child(
                        div()
                            .when(danger, |el| el.text_color(theme.danger))
                            .when(button && !danger, |el| el.text_color(theme.accent))
                            .child(row.label.clone()),
                    )
                    .when_some(row.help.clone(), |el, help| {
                        el.child(
                            div()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(help),
                        )
                    }),
            )
            .children(control.map(|control| {
                // Centred on the row like the label (standing alignment
                // rule); the box only measures, the control keeps its size.
                // A21: every control ends at one trailing edge, where a
                // stepper's `›` slot ends: the others keep that slot free.
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .when(!row.control.is_stepper(), |el| el.pr(STEPPER_TRAIL))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .min_w_0()
                            .debug_selector(move || format!("settings-row-{index}-control"))
                            .child(control),
                    )
            }))
            .into_any_element()
    }
}

impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let rows = self.rows(cx);
        let cursor = self.cursor_index(&rows);
        let focused = self.focus_handle.is_focused(window) || self.editing.is_some();
        let page = self.page;
        let nav = Page::ALL.iter().enumerate().map(|(index, target)| {
            let target = *target;
            ListRow::new(("settings-page", index))
                .selected(target == page)
                .pane_focused(false)
                .label(format!("{} settings", target.title()))
                .role(Role::Tab)
                .active(false)
                .leading(
                    Icon::new(target.icon())
                        .size(px(14.))
                        .color(theme.text_muted),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    this.show_page(target, cx);
                }))
                .child(target.title())
        });
        let nav: Vec<_> = nav.collect();
        let mut elements: Vec<AnyElement> = Vec::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            elements.push(self.render_row(
                index,
                row,
                cursor == Some(index),
                focused,
                &theme,
                window.scale_factor(),
                cx,
            ));
        }
        // A23: "↑↓ move  ←→ change": a pair of keys reads as one hint.
        let hint = |keys: &str, label: &'static str| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(space::S1)
                .child(KeyHint::new(keys.to_owned()).subtle())
                .child(label)
        };
        let model_picker = self.model_picker.as_ref().map(|hosted| {
            let settings = cx.weak_entity();
            crate::ui::thread_list::picker::window_layer(
                hosted.view.clone(),
                move |window, cx| {
                    settings
                        .update(cx, |settings, cx| settings.close_model_picker(window, cx))
                        .ok();
                },
                window,
                cx,
            )
        });
        let font_picker = self.font_picker.as_ref().map(|hosted| {
            let settings = cx.weak_entity();
            crate::ui::thread_list::picker::window_layer(
                hosted.view.clone(),
                move |window, cx| {
                    settings
                        .update(cx, |settings, cx| settings.close_font_picker(window, cx))
                        .ok();
                },
                window,
                cx,
            )
        });
        div()
            .a11y(
                "settings",
                Role::Group,
                format!("Settings, {}", page.title()),
            )
            .key_context("Settings Modal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_cursor(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_cursor(-1, cx)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                if this.editing.is_none() {
                    this.activate(window, cx);
                }
            }))
            .on_action(cx.listener(Self::on_cancel))
            // `tab` in a field being edited saves it instead of leaving it;
            // in the model picker's field it does nothing.
            .capture_action(cx.listener(|this, _: &ti::FocusNextField, window, cx| {
                if this.model_picker.is_some() || this.font_picker.is_some() {
                    cx.stop_propagation();
                } else if this.editing.is_some() {
                    this.commit_edit(window, cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &ti::FocusPrevField, window, cx| {
                if this.model_picker.is_some() || this.font_picker.is_some() {
                    cx.stop_propagation();
                } else if this.editing.is_some() {
                    this.commit_edit(window, cx);
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                ModalFrame::new()
                    .title("Settings")
                    .width(px(820.))
                    .flush()
                    .child(
                        // 500 px when there is room; shrinks with the window
                        // (the rows scroll, the page list is clipped last).
                        div()
                            .flex()
                            .h(px(500.))
                            .min_h_0()
                            .flex_shrink_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_none()
                                    .w(px(176.))
                                    .min_h_0()
                                    .overflow_hidden()
                                    .p(space::S2)
                                    .gap(px(1.))
                                    .border_r_1()
                                    .border_color(theme.border)
                                    .bg(theme.sidebar)
                                    .children(nav),
                            )
                            .child(
                                div().flex_1().min_w_0().min_h_0().child(
                                    ScrollArea::new("settings-rows", &self.scroll)
                                        .children(elements)
                                        .child(div().flex_none().h(space::S4)),
                                ),
                            ),
                    )
                    .footer(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .gap(space::S3)
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(hint("↑↓", "move"))
                            .child(hint("←→", "change"))
                            .when(page == Page::Sidebar, |el| {
                                el.child(hint(&display_keys("alt-up alt-down"), "reorder"))
                            })
                            .child(hint(&display_keys("enter"), "edit"))
                            .child(hint(&display_keys("tab"), "next page"))
                            .child(div().flex_1())
                            .child(
                                Button::new("settings-close", "Done")
                                    .primary()
                                    .key(display_keys("escape"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_theme_draft(cx);
                                        cx.emit(DismissEvent);
                                    })),
                            ),
                    ),
            )
            .children(model_picker)
            .children(font_picker)
    }
}
