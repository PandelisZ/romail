//! The root view: title bar, panes, overlays, focus and global actions.
//! Owner: shell.
//!
//! ```text
//! +--------------------------------------------------------------------+
//! | title bar: view title            [ search ]      compose sync ai    |
//! +-----------+----------------------+----------------------+----------+
//! | Sidebar   | ThreadList           | Reader               | AiPanel  |
//! | accounts  | (uniform_list)       | (conversation)       | (cmd-j)  |
//! | + labels  |                      |                      |          |
//! +-----------+----------------------+----------------------+----------+
//! | status bar: sync state      pending keys            key hints      |
//! +--------------------------------------------------------------------+
//!   overlay layer (palette, search, composer, settings, help, sign-in)
//!   toast stack · perf overlay
//! ```
//!
//! What the shell owns, so feature views do not have to:
//!
//! * **Layout**: the panes sit in nested [`SplitPane`]s with draggable
//!   dividers; sizes persist in `ui-state.json`.
//! * **Focus**: [`Shell::focus_pane`] / [`Shell::focused_pane`]; `tab` and
//!   `shift-tab` cycle the mail panes; opening an overlay remembers where
//!   focus was and closing it puts focus back.
//! * **Overlays**: one at a time, through [`Shell::open_overlay`]. A view
//!   closes itself by emitting `gpui::DismissEvent`.
//! * **Global actions**: everything in `keymap.rs` that is not specific to
//!   one pane is handled here (go-to, account switching, thread operations
//!   on `Mailbox::action_targets`, compose/reply, AI commands, undo, sync,
//!   theme, perf overlay).
//!
//! Overlays, toasts and the title/status bars are siblings of the pane row
//! and never inside a `MailNav` key context, so single-letter shortcuts
//! cannot fire while a text field has focus.

use crate::keymap::{self as km, context};
use crate::persist;
use crate::state::{AppState, Mailbox, ThreadOp};
use crate::theme::{Theme, radius, space, text};
use crate::ui::accounts::AddAccountFlow;
use crate::ui::ai_panel::{AiCommand, AiPanel};
use crate::ui::command_palette::CommandPalette;
use crate::ui::components::modal::modal_layer;
use crate::ui::components::perf::PerfMonitor;
use crate::ui::components::toast::{self, Toast, ToastStack};
use crate::ui::components::{
    FixedSide, Icon, IconButton, IconName, KeyHint, ModalPlacement, SplitPane, SplitState,
};
use crate::ui::composer::{ComposeIntent, Composer};
use crate::ui::help::HelpOverlay;
use crate::ui::onboarding::Onboarding;
use crate::ui::reader::Reader;
use crate::ui::search::SearchBar;
use crate::ui::settings::{Settings, set_theme_mode};
use crate::ui::sidebar::Sidebar;
use crate::ui::thread_list::{ThreadList, ThreadListEvent};
use gpui::{
    AnyElement, AnyView, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, MouseButton, Render, SharedString, Subscription, Window, WindowBounds,
    WindowControlArea, deferred, div, prelude::*, px,
};
use romail_core::mutation::MailAction;
use romail_core::query::{AccountScope, MailboxView};
use romail_core::{ComposeMode, SyncPhase, system_labels};

/// The panes that can hold keyboard focus, in `tab` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pane {
    Sidebar,
    ThreadList,
    Reader,
    /// Not part of the `tab` cycle (its text field owns `tab`); reached with
    /// `cmd-j`, left with `escape`.
    AiPanel,
}

impl Pane {
    pub fn next(self) -> Pane {
        match self {
            Pane::Sidebar => Pane::ThreadList,
            Pane::ThreadList => Pane::Reader,
            Pane::Reader | Pane::AiPanel => Pane::Sidebar,
        }
    }
    pub fn prev(self) -> Pane {
        match self {
            Pane::Sidebar => Pane::Reader,
            Pane::ThreadList => Pane::Sidebar,
            Pane::Reader | Pane::AiPanel => Pane::ThreadList,
        }
    }
}

/// Which overlay is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OverlayKind {
    CommandPalette,
    Search,
    Help,
    Settings,
    Composer,
    AddAccount,
}

struct ActiveOverlay {
    kind: OverlayKind,
    view: AnyView,
    placement: ModalPlacement,
    /// Where focus goes when the overlay closes.
    previous_focus: Option<FocusHandle>,
    _subscription: Subscription,
}

pub struct Shell {
    focus_handle: FocusHandle,
    mailbox: Entity<Mailbox>,
    sidebar: Entity<Sidebar>,
    thread_list: Entity<ThreadList>,
    reader: Entity<Reader>,
    ai_panel: Entity<AiPanel>,
    onboarding: Entity<Onboarding>,
    sidebar_split: Entity<SplitState>,
    list_split: Entity<SplitState>,
    ai_split: Entity<SplitState>,
    ai_open: bool,
    overlay: Option<ActiveOverlay>,
    toasts: Entity<ToastStack>,
    perf: PerfMonitor,
    perf_visible: bool,
    /// Keys of a multi-key sequence typed so far (`g` of `g i`).
    pending_keys: SharedString,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for Shell {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Shell {
    /// Requires `Theme` and `AppState` to be installed (`app::init`).
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = Theme::get(cx).clone();
        let saved = persist::get(cx);
        let mailbox = AppState::mailbox(cx);
        let toasts = toast::stack(cx).unwrap_or_else(|| ToastStack::install(cx));

        let sidebar = cx.new(Sidebar::new);
        let thread_list = cx.new(ThreadList::new);
        let reader = cx.new(Reader::new);
        let ai_panel = cx.new(|cx| AiPanel::new(window, cx));
        let onboarding = cx.new(Onboarding::new);

        let split = |size: Option<f32>, default: gpui::Pixels, min: f32, max: f32| {
            SplitState::new(size.map_or(default, px), px(min), px(max))
        };
        let sidebar_split = cx.new(|_| split(saved.sidebar_width, theme.sidebar_width, 168., 360.));
        let list_split = cx.new(|_| split(saved.list_width, theme.list_width, 280., 640.));
        let ai_split = cx.new(|_| split(saved.ai_panel_width, theme.ai_panel_width, 260., 520.));

        let subscriptions = vec![
            cx.subscribe_in(&thread_list, window, Self::on_thread_list_event),
            cx.observe_in(&mailbox, window, Self::on_mailbox_changed),
            cx.observe(&toasts, |_, _, cx| cx.notify()),
            cx.observe_global::<Theme>(|_, cx| cx.notify()),
            cx.observe(&sidebar_split, |this, _, cx| this.save_layout(cx)),
            cx.observe(&list_split, |this, _, cx| this.save_layout(cx)),
            cx.observe(&ai_split, |this, _, cx| this.save_layout(cx)),
            cx.observe_window_appearance(window, |_, window, cx| {
                Theme::sync_with_system(window, cx);
            }),
            cx.observe_window_bounds(window, |_, window, cx| save_window_bounds(window, cx)),
            cx.observe_pending_input(window, |this, window, cx| {
                this.pending_keys = window
                    .pending_input_keystrokes()
                    .map(|keys| {
                        keys.iter()
                            .map(|key| km::display_keys(&key.unparse(gpui::OperatingSystem::Mac)))
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default()
                    .into();
                cx.notify();
            }),
        ];

        // Keyboard-first: the list has focus as soon as the window opens.
        window.focus(&thread_list.focus_handle(cx), cx);
        Self {
            focus_handle: cx.focus_handle(),
            mailbox,
            sidebar,
            thread_list,
            reader,
            ai_panel,
            onboarding,
            sidebar_split,
            list_split,
            ai_split,
            ai_open: saved.ai_panel_open,
            overlay: None,
            toasts,
            perf: PerfMonitor::new(),
            perf_visible: false,
            pending_keys: SharedString::default(),
            _subscriptions: subscriptions,
        }
    }

    // ---- accessors (feature code and tests) ----

    pub fn mailbox(&self) -> &Entity<Mailbox> {
        &self.mailbox
    }
    pub fn sidebar(&self) -> &Entity<Sidebar> {
        &self.sidebar
    }
    pub fn thread_list(&self) -> &Entity<ThreadList> {
        &self.thread_list
    }
    pub fn reader(&self) -> &Entity<Reader> {
        &self.reader
    }
    pub fn ai_panel(&self) -> &Entity<AiPanel> {
        &self.ai_panel
    }
    pub fn toasts(&self) -> &Entity<ToastStack> {
        &self.toasts
    }
    pub fn is_ai_panel_open(&self) -> bool {
        self.ai_open
    }
    pub fn is_perf_overlay_visible(&self) -> bool {
        self.perf_visible
    }
    pub fn perf(&self) -> &PerfMonitor {
        &self.perf
    }
    /// The overlay currently open, if any.
    pub fn overlay(&self) -> Option<OverlayKind> {
        self.overlay.as_ref().map(|overlay| overlay.kind)
    }
    /// Keys of an unfinished sequence, as shown in the status bar.
    pub fn pending_keys(&self) -> &str {
        &self.pending_keys
    }

    // ---- focus ----

    /// Which pane currently contains keyboard focus, if any.
    pub fn focused_pane(&self, window: &Window, cx: &App) -> Option<Pane> {
        let contains = |handle: FocusHandle| handle.contains_focused(window, cx);
        if contains(self.sidebar.focus_handle(cx)) {
            Some(Pane::Sidebar)
        } else if contains(self.thread_list.focus_handle(cx)) {
            Some(Pane::ThreadList)
        } else if contains(self.reader.focus_handle(cx)) {
            Some(Pane::Reader)
        } else if contains(self.ai_panel.focus_handle(cx)) {
            Some(Pane::AiPanel)
        } else {
            None
        }
    }

    pub fn focus_pane(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        let handle = match pane {
            Pane::Sidebar => self.sidebar.focus_handle(cx),
            Pane::ThreadList => self.thread_list.focus_handle(cx),
            Pane::Reader => self.reader.focus_handle(cx),
            Pane::AiPanel => {
                self.set_ai_panel_open(true, cx);
                self.ai_panel.focus_handle(cx)
            }
        };
        window.focus(&handle, cx);
        cx.notify();
    }

    fn has_accounts(&self, cx: &App) -> bool {
        let mailbox = self.mailbox.read(cx);
        mailbox.loading().accounts || !mailbox.accounts().is_empty()
    }

    // ---- overlays ----

    /// Show `view` in the modal layer, replacing any open overlay. The view
    /// is focused; when it emits `DismissEvent` (or `escape` is pressed) it
    /// is closed and focus returns to where it was.
    pub fn open_overlay<V>(
        &mut self,
        kind: OverlayKind,
        placement: ModalPlacement,
        view: Entity<V>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        V: Render + Focusable + EventEmitter<DismissEvent>,
    {
        // Replacing an overlay keeps the original place to return to.
        let previous_focus = match self.overlay.take() {
            Some(old) => old.previous_focus,
            None => window.focused(cx),
        };
        let subscription =
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_overlay(window, cx);
            });
        window.focus(&view.focus_handle(cx), cx);
        self.overlay = Some(ActiveOverlay {
            kind,
            view: view.into(),
            placement,
            previous_focus,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// Close the open overlay, if any, and restore focus.
    pub fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(overlay) = self.overlay.take() else {
            return false;
        };
        match overlay.previous_focus {
            Some(handle) => window.focus(&handle, cx),
            None => window.focus(&self.thread_list.focus_handle(cx), cx),
        }
        cx.notify();
        true
    }

    fn toggle_overlay(
        &mut self,
        kind: OverlayKind,
        window: &mut Window,
        cx: &mut Context<Self>,
        open: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>),
    ) {
        if self.overlay() == Some(kind) {
            self.close_overlay(window, cx);
        } else {
            open(self, window, cx);
        }
    }

    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| CommandPalette::new(window, cx));
        self.open_overlay(
            OverlayKind::CommandPalette,
            ModalPlacement::Top,
            view,
            window,
            cx,
        );
    }

    pub fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| SearchBar::new(window, cx));
        self.open_overlay(OverlayKind::Search, ModalPlacement::Top, view, window, cx);
    }

    pub fn open_help(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| HelpOverlay::new(window, cx));
        self.open_overlay(OverlayKind::Help, ModalPlacement::Center, view, window, cx);
    }

    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| Settings::new(window, cx));
        self.open_overlay(
            OverlayKind::Settings,
            ModalPlacement::Center,
            view,
            window,
            cx,
        );
    }

    pub fn open_add_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| AddAccountFlow::new(window, cx));
        self.open_overlay(
            OverlayKind::AddAccount,
            ModalPlacement::Center,
            view,
            window,
            cx,
        );
    }

    pub fn open_composer(
        &mut self,
        intent: ComposeIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|cx| Composer::new(intent, window, cx));
        self.open_overlay(
            OverlayKind::Composer,
            ModalPlacement::Center,
            view,
            window,
            cx,
        );
    }

    fn compose_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.mailbox.read(cx).default_account().map(|a| a.id) {
            Some(account) => self.open_composer(ComposeIntent::New { account }, window, cx),
            None => self.open_add_account(window, cx),
        }
    }

    fn respond(&mut self, mode: ComposeMode, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.mailbox.read(cx).action_targets().into_iter().next();
        match target {
            Some(thread) => {
                self.open_composer(ComposeIntent::Respond { thread, mode }, window, cx);
            }
            None => {
                toast::show(Toast::new("Select a conversation first"), cx);
            }
        }
    }

    // ---- AI panel ----

    pub fn set_ai_panel_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.ai_open != open {
            self.ai_open = open;
            persist::update(cx, |state| state.ai_panel_open = open);
            cx.notify();
        }
    }

    fn toggle_ai_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ai_open && self.focused_pane(window, cx) == Some(Pane::AiPanel) {
            self.set_ai_panel_open(false, cx);
            self.focus_pane(Pane::ThreadList, window, cx);
        } else {
            self.focus_pane(Pane::AiPanel, window, cx);
        }
    }

    fn run_ai(&mut self, command: AiCommand, cx: &mut Context<Self>) {
        self.set_ai_panel_open(true, cx);
        self.ai_panel.update(cx, |panel, cx| panel.run(command, cx));
    }

    // ---- events ----

    fn on_thread_list_event(
        &mut self,
        _list: &Entity<ThreadList>,
        event: &ThreadListEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let ThreadListEvent::Opened(key) = event {
            let key = key.clone();
            self.mailbox.update(cx, |mailbox, cx| {
                mailbox.set_open_thread(Some(key.clone()), cx);
                // Reading a thread marks it read; no toast, no undo entry.
                mailbox.dispatch_quiet(
                    MailAction::SetRead {
                        threads: vec![key],
                        read: true,
                    },
                    cx,
                );
            });
            self.focus_pane(Pane::Reader, window, cx);
        }
    }

    fn on_mailbox_changed(
        &mut self,
        _mailbox: Entity<Mailbox>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The last account went away while a mail pane had focus: move focus
        // to the onboarding screen so keys still have somewhere to go.
        if !self.has_accounts(cx) && self.overlay.is_none() {
            let onboarding = self.onboarding.focus_handle(cx);
            if !onboarding.is_focused(window) {
                window.focus(&onboarding, cx);
            }
        } else if self.has_accounts(cx) && self.onboarding.focus_handle(cx).is_focused(window) {
            window.focus(&self.thread_list.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn save_layout(&mut self, cx: &mut Context<Self>) {
        let sidebar = f32::from(self.sidebar_split.read(cx).size());
        let list = f32::from(self.list_split.read(cx).size());
        let ai = f32::from(self.ai_split.read(cx).size());
        persist::update(cx, |state| {
            state.sidebar_width = Some(sidebar);
            state.list_width = Some(list);
            state.ai_panel_width = Some(ai);
        });
        cx.notify();
    }

    // ---- action handlers ----

    fn go_to(&mut self, label: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        self.mailbox
            .update(cx, |mailbox, cx| mailbox.go_to_label(label, cx));
        if self.overlay.is_none() && self.focused_pane(window, cx) != Some(Pane::Sidebar) {
            self.focus_pane(Pane::ThreadList, window, cx);
        }
    }

    fn perform(&mut self, op: ThreadOp, cx: &mut Context<Self>) {
        self.mailbox
            .update(cx, |mailbox, cx| mailbox.perform(op, cx));
    }

    fn cancel(&mut self, _: &km::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_overlay(window, cx) {
            return;
        }
        if !self.mailbox.read(cx).selection().is_empty() {
            self.mailbox
                .update(cx, |mailbox, cx| mailbox.set_selection(Vec::new(), cx));
            return;
        }
        if self.focused_pane(window, cx) != Some(Pane::ThreadList) && self.has_accounts(cx) {
            self.focus_pane(Pane::ThreadList, window, cx);
            return;
        }
        // Already in the list: escape leaves a search.
        if matches!(self.mailbox.read(cx).query().view, MailboxView::Search(_)) {
            self.mailbox.update(cx, |mailbox, cx| {
                mailbox.go_to_label(system_labels::INBOX, cx)
            });
        }
    }

    fn not_yet(&mut self, what: &str, cx: &mut Context<Self>) {
        toast::show(Toast::new(format!("{what} is not available yet")), cx);
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let mode = Theme::get(cx).mode.next();
        set_theme_mode(mode, cx);
        toast::show(Toast::new(format!("Theme: {}", mode.label())), cx);
    }

    // ---- rendering ----

    fn render_titlebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = Theme::get(cx).clone();
        let mailbox = self.mailbox.read(cx);
        let scope: SharedString = match mailbox.current_account() {
            Some(account) => account.email.clone().into(),
            None if mailbox.accounts().len() > 1 => "All accounts".into(),
            None => mailbox
                .accounts()
                .first()
                .map(|a| a.email.clone())
                .unwrap_or_default()
                .into(),
        };
        let title: SharedString = mailbox.title().into();
        let syncing = mailbox.accounts_in_scope().any(|account| {
            mailbox.sync_status(account.id).is_some_and(|status| {
                matches!(
                    status.phase,
                    SyncPhase::Initial | SyncPhase::Incremental | SyncPhase::Outbox
                )
            })
        });
        // Full-screen windows have no traffic lights to leave room for.
        let lights = if window.is_fullscreen() { 12. } else { 78. };
        let key = |keys: &str| km::display_keys(keys);
        div()
            .id("titlebar")
            .h(theme.titlebar_height)
            .flex_none()
            .flex()
            .items_center()
            .gap(space::S3)
            .pl(px(lights))
            .pr(space::S2)
            .bg(theme.sidebar)
            .border_b_1()
            .border_color(theme.border)
            .window_control_area(WindowControlArea::Drag)
            .on_click(|event, window, _| {
                if event.click_count() == 2 {
                    window.titlebar_double_click();
                }
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_baseline()
                    .gap(space::S2)
                    .child(
                        div()
                            .flex_none()
                            .text_size(text::BASE)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(title),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(text::SM)
                            .text_color(theme.text_faint)
                            .child(scope),
                    ),
            )
            // The search "field" is a button: the real input lives in the overlay.
            .child(
                div()
                    .id("titlebar-search")
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(space::S2)
                    .w(px(300.))
                    .h(px(26.))
                    .px(space::S2)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .cursor_pointer()
                    .hover(|style| style.border_color(theme.border_strong))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(km::Search), cx))
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(13.))
                            .color(theme.text_faint),
                    )
                    .child(div().flex_1().child("Search mail"))
                    .child(KeyHint::new("/").subtle()),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_end()
                    .gap(space::S0_5)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        IconButton::new("titlebar-compose", IconName::Compose)
                            .tooltip("Compose", Some(&key("c")))
                            .action(Box::new(km::Compose)),
                    )
                    .child(
                        IconButton::new("titlebar-sync", IconName::Refresh)
                            .tooltip(
                                if syncing { "Syncing…" } else { "Sync now" },
                                Some(&key("cmd-r")),
                            )
                            .selected(syncing)
                            .action(Box::new(km::SyncNow)),
                    )
                    .child(
                        IconButton::new("titlebar-palette", IconName::Command)
                            .tooltip("Command palette", Some(&key("cmd-k")))
                            .action(Box::new(km::ToggleCommandPalette)),
                    )
                    .child(
                        IconButton::new("titlebar-ai", IconName::Sparkles)
                            .tooltip("Assistant", Some(&key("cmd-j")))
                            .selected(self.ai_open)
                            .action(Box::new(km::ToggleAiPanel)),
                    )
                    .child(
                        IconButton::new("titlebar-settings", IconName::Settings)
                            .tooltip("Settings", Some(&key("cmd-,")))
                            .action(Box::new(km::OpenSettings)),
                    ),
            )
    }

    fn render_statusbar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = Theme::get(cx).clone();
        let mailbox = self.mailbox.read(cx);
        let summary = mailbox.sync_summary();
        let dot = match summary.as_str() {
            "Up to date" => theme.success,
            "Offline" | "Sign-in required" => theme.danger,
            "No accounts" => theme.text_faint,
            _ => theme.warning,
        };
        let hints: &[(&str, &str)] = match self.focused_pane(window, cx) {
            _ if self.overlay.is_some() => &[("escape", "close")],
            Some(Pane::ThreadList) => &[
                ("j", "next"),
                ("k", "previous"),
                ("enter", "open"),
                ("e", "archive"),
                ("x", "select"),
                ("?", "shortcuts"),
            ],
            Some(Pane::Reader) => &[
                ("u", "back"),
                ("n", "next message"),
                ("r", "reply"),
                ("e", "archive"),
                ("?", "shortcuts"),
            ],
            Some(Pane::Sidebar) => &[("j", "next"), ("k", "previous"), ("enter", "show")],
            Some(Pane::AiPanel) => &[("enter", "ask"), ("escape", "back")],
            None => &[("cmd-k", "commands")],
        };
        let busy = mailbox.loading().actions > 0;
        div()
            .id("statusbar")
            .h(theme.statusbar_height)
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(space::S4)
            .px(space::S3)
            .bg(theme.sidebar)
            .border_t_1()
            .border_color(theme.border)
            .text_size(text::XS)
            .text_color(theme.text_faint)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(space::S1_5)
                    .child(div().size(px(6.)).rounded_full().bg(dot))
                    .child(summary)
                    .when(busy, |el| el.child("· Saving…")),
            )
            .when(!self.pending_keys.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(space::S1_5)
                        .text_color(theme.text_muted)
                        .child(KeyHint::new(self.pending_keys.clone()))
                        .child("…"),
                )
            })
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(space::S3)
                    .overflow_hidden()
                    .children(hints.iter().map(|(keys, label)| {
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(space::S1)
                            .child(KeyHint::keys(keys).subtle())
                            .child(*label)
                    })),
            )
    }

    fn render_panes(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.has_accounts(cx) {
            return self.onboarding.clone().into_any_element();
        }
        let reader: AnyElement = if self.ai_open {
            SplitPane::new(
                "ai-split",
                &self.ai_split,
                FixedSide::End,
                self.reader.clone(),
                self.ai_panel.clone(),
            )
            .into_any_element()
        } else {
            self.reader.clone().into_any_element()
        };
        SplitPane::new(
            "sidebar-split",
            &self.sidebar_split,
            FixedSide::Start,
            self.sidebar.clone(),
            SplitPane::new(
                "list-split",
                &self.list_split,
                FixedSide::Start,
                self.thread_list.clone(),
                reader,
            ),
        )
        .into_any_element()
    }
}

fn save_window_bounds(window: &Window, cx: &mut App) {
    let (bounds, fullscreen) = match window.window_bounds() {
        WindowBounds::Windowed(bounds) | WindowBounds::Maximized(bounds) => (bounds, false),
        WindowBounds::Fullscreen(bounds) => (bounds, true),
    };
    persist::update(cx, |state| {
        state.fullscreen = fullscreen;
        state.window = Some(persist::SavedBounds {
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
        });
    });
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.perf.begin_frame();
        let theme = Theme::get(cx).clone();
        let overlay = self.overlay.as_ref().map(|overlay| {
            let shell = cx.weak_entity();
            modal_layer(
                overlay.placement,
                move |window, cx| {
                    shell
                        .update(cx, |shell, cx| {
                            shell.close_overlay(window, cx);
                        })
                        .ok();
                },
                overlay.view.clone(),
                cx,
            )
        });
        div()
            .id("romail-shell")
            .key_context(context::ROOT)
            .track_focus(&self.focus_handle)
            // ---- overlays ----
            .on_action(cx.listener(Self::cancel))
            .on_action(
                cx.listener(|this, _: &km::ToggleCommandPalette, window, cx| {
                    this.toggle_overlay(
                        OverlayKind::CommandPalette,
                        window,
                        cx,
                        |this, window, cx| {
                            this.open_command_palette(window, cx);
                        },
                    );
                }),
            )
            .on_action(cx.listener(|this, _: &km::Search, window, cx| {
                this.open_search(window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::ShowHelp, window, cx| {
                this.toggle_overlay(OverlayKind::Help, window, cx, |this, window, cx| {
                    this.open_help(window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &km::OpenSettings, window, cx| {
                this.toggle_overlay(OverlayKind::Settings, window, cx, |this, window, cx| {
                    this.open_settings(window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &km::AddAccount, window, cx| {
                this.open_add_account(window, cx);
            }))
            // ---- composing ----
            .on_action(cx.listener(|this, _: &km::Compose, window, cx| {
                this.compose_new(window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::Reply, window, cx| {
                this.respond(ComposeMode::Reply, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::ReplyAll, window, cx| {
                this.respond(ComposeMode::ReplyAll, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::Forward, window, cx| {
                this.respond(ComposeMode::Forward, window, cx);
            }))
            // ---- panes and focus ----
            .on_action(cx.listener(|this, _: &km::FocusNextPane, window, cx| {
                let next = this
                    .focused_pane(window, cx)
                    .map_or(Pane::ThreadList, Pane::next);
                this.focus_pane(next, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::FocusPrevPane, window, cx| {
                let prev = this
                    .focused_pane(window, cx)
                    .map_or(Pane::ThreadList, Pane::prev);
                this.focus_pane(prev, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::BackToList, window, cx| {
                this.focus_pane(Pane::ThreadList, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::ToggleAiPanel, window, cx| {
                this.toggle_ai_panel(window, cx);
            }))
            // ---- where the list points ----
            .on_action(cx.listener(|this, _: &km::GoToInbox, window, cx| {
                this.go_to(system_labels::INBOX, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::GoToStarred, window, cx| {
                this.go_to(system_labels::STARRED, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::GoToDrafts, window, cx| {
                this.go_to(system_labels::DRAFT, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::GoToSent, window, cx| {
                this.go_to(system_labels::SENT, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::GoToAllMail, window, cx| {
                this.go_to(system_labels::ALL_MAIL, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::GoToTrash, window, cx| {
                this.go_to(system_labels::TRASH, window, cx);
            }))
            .on_action(cx.listener(|this, action: &km::SwitchAccount, _, cx| {
                let index = action.index;
                let switched = this
                    .mailbox
                    .update(cx, |mailbox, cx| mailbox.switch_account(index, cx));
                if !switched {
                    toast::show(Toast::new(format!("There is no account {}", index + 1)), cx);
                }
            }))
            .on_action(cx.listener(|this, _: &km::SwitchToAllAccounts, _, cx| {
                this.mailbox
                    .update(cx, |mailbox, cx| mailbox.set_scope(AccountScope::All, cx));
            }))
            .on_action(cx.listener(|this, _: &km::NextAccount, _, cx| {
                this.mailbox
                    .update(cx, |mailbox, cx| mailbox.cycle_account(1, cx));
            }))
            .on_action(cx.listener(|this, _: &km::PrevAccount, _, cx| {
                this.mailbox
                    .update(cx, |mailbox, cx| mailbox.cycle_account(-1, cx));
            }))
            // ---- thread operations (selection, else cursor, else open thread) ----
            .on_action(cx.listener(|this, _: &km::Archive, _, cx| {
                this.perform(ThreadOp::Archive, cx);
            }))
            .on_action(cx.listener(|this, _: &km::Trash, _, cx| {
                this.perform(ThreadOp::Trash, cx);
            }))
            .on_action(cx.listener(|this, _: &km::MarkSpam, _, cx| {
                this.perform(ThreadOp::MarkSpam, cx);
            }))
            .on_action(cx.listener(|this, _: &km::ToggleStar, _, cx| {
                this.perform(ThreadOp::ToggleStar, cx);
            }))
            .on_action(cx.listener(|this, _: &km::MarkRead, _, cx| {
                this.perform(ThreadOp::MarkRead, cx);
            }))
            .on_action(cx.listener(|this, _: &km::MarkUnread, _, cx| {
                this.perform(ThreadOp::MarkUnread, cx);
            }))
            .on_action(cx.listener(|this, _: &km::ToggleImportant, _, cx| {
                this.perform(ThreadOp::ToggleImportant, cx);
            }))
            .on_action(cx.listener(|this, _: &km::ClearSelection, _, cx| {
                this.mailbox
                    .update(cx, |mailbox, cx| mailbox.set_selection(Vec::new(), cx));
            }))
            .on_action(cx.listener(|this, _: &km::Undo, _, cx| {
                this.mailbox.update(cx, |mailbox, cx| mailbox.undo(cx));
            }))
            .on_action(cx.listener(|this, _: &km::SyncNow, _, cx| {
                this.mailbox.read(cx).sync_now();
                toast::show(Toast::new("Checking for new mail…"), cx);
            }))
            // Entry points the feature owners still have to provide.
            .on_action(cx.listener(|this, _: &km::ApplyLabel, _, cx| {
                this.not_yet("The label picker", cx);
            }))
            .on_action(cx.listener(|this, _: &km::MoveTo, _, cx| {
                this.not_yet("The move picker", cx);
            }))
            .on_action(cx.listener(|this, _: &km::AiSearch, _, cx| {
                this.not_yet("AI search", cx);
            }))
            .on_action(cx.listener(|this, _: &km::GoToLabel, _, cx| {
                this.not_yet("The label picker", cx);
            }))
            .on_action(cx.listener(|this, _: &km::ManageLabels, _, cx| {
                this.not_yet("The label manager", cx);
            }))
            .on_action(cx.listener(|this, _: &km::NewLabel, _, cx| {
                this.not_yet("Creating labels", cx);
            }))
            .on_action(cx.listener(|this, _: &km::ManageSharedLabels, _, cx| {
                this.not_yet("The shared-label manager", cx);
            }))
            .on_action(cx.listener(|this, _: &km::NewSharedLabel, _, cx| {
                this.not_yet("Creating shared labels", cx);
            }))
            .on_action(cx.listener(|this, _: &km::EditAccountTag, _, cx| {
                this.not_yet("Editing the account tag", cx);
            }))
            .on_action(cx.listener(|this, _: &km::OpenMcpSettings, _, cx| {
                this.not_yet("The MCP server", cx);
            }))
            .on_action(cx.listener(|this, _: &km::CopyMcpToken, _, cx| {
                this.not_yet("The MCP server", cx);
            }))
            .on_action(cx.listener(|this, _: &km::CopyMcpConfig, _, cx| {
                this.not_yet("The MCP server", cx);
            }))
            .on_action(
                cx.listener(|this, _: &km::OpenNotificationSettings, _, cx| {
                    this.not_yet("Notification settings", cx);
                }),
            )
            .on_action(cx.listener(|this, _: &km::ToggleQuietHours, _, cx| {
                this.not_yet("Quiet hours", cx);
            }))
            .on_action(cx.listener(|this, _: &km::CopyLastCode, _, cx| {
                this.not_yet("One-time code handling", cx);
            }))
            // ---- AI ----
            .on_action(cx.listener(|this, _: &km::AiSummarize, _, cx| {
                this.run_ai(AiCommand::Summarize, cx);
            }))
            .on_action(cx.listener(|this, _: &km::AiDraftReply, _, cx| {
                this.run_ai(AiCommand::DraftReply, cx);
            }))
            .on_action(cx.listener(|this, _: &km::AiTriage, _, cx| {
                this.run_ai(AiCommand::Triage, cx);
            }))
            .on_action(cx.listener(|this, _: &km::AiAsk, window, cx| {
                this.focus_pane(Pane::AiPanel, window, cx);
            }))
            // ---- app chrome ----
            .on_action(cx.listener(|this, _: &km::TogglePerfOverlay, _, cx| {
                this.perf_visible = !this.perf_visible;
                this.perf.reset();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &km::ToggleTheme, _, cx| {
                this.toggle_theme(cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.text)
            .font_family(theme.font_ui.clone())
            .text_size(text::BASE)
            .child(self.render_titlebar(window, cx))
            .child(div().flex_1().min_h_0().flex().child(self.render_panes(cx)))
            .child(self.render_statusbar(window, cx))
            .children(overlay)
            // Toasts float above everything, centred over the status bar.
            .child(
                deferred(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(theme.statusbar_height + space::S3)
                        .flex()
                        .justify_center()
                        .child(self.toasts.clone()),
                )
                .priority(2),
            )
            .when(self.perf_visible, |el| el.child(self.perf.overlay(cx)))
    }
}
