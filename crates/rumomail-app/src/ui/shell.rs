//! The root view: panes, overlays, focus and global actions.
//! Owner: shell.
//!
//! ```text
//! +-----------+----------------------+----------------------+----------+
//! | ooo  + [▯]| Inbox            351 | archive … reply …  ✦ | Assistant|
//! |           | [ Search mail     / ]|                      |          |
//! | Sidebar   | ThreadList           | Reader               | AiPanel  |
//! | accounts  | (uniform_list)       | (conversation)       | (cmd-j)  |
//! | + labels  |                      |                      |          |
//! | status  ⚙ |                      |                      |          |
//! +-----------+----------------------+----------------------+----------+
//! |           | status bar: ✓ Archived  Undo z · pending keys key hints|
//! +--------------------------------------------------------------------+
//!   overlay layer (palette, search, composer, settings, help, sign-in)
//!   floating toasts (errors, bottom left) · perf overlay
//! ```
//!
//! There is no title bar of its own: each pane's top row is the title bar
//! where it lies (see [`crate::ui::chrome`]).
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
//! Overlays, toasts and the status bar are siblings of the pane row
//! and never inside a `MailNav` key context, so single-letter shortcuts
//! cannot fire while a text field has focus.

use crate::keymap::{self as km, context};
use crate::persist;
use crate::state::{AppState, Mailbox, ThreadOp};
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::{self, Announcer};
use crate::ui::accounts::AddAccountFlow;
use crate::ui::ai_panel::{AiCommand, AiPanel};
use crate::ui::assistant_setup::AssistantSetup;
use crate::ui::canvas::{CanvasView, CanvasViewEvent};
use crate::ui::channels::{ChannelDialog, Purpose};
use crate::ui::command_palette::CommandPalette;
use crate::ui::components::modal::modal_layer;
use crate::ui::components::motion::{self, slide::PaneSlide};
use crate::ui::components::perf::PerfMonitor;
use crate::ui::components::shortcut_hints;
use crate::ui::components::toast::{self, Toast, ToastStack};
use crate::ui::components::{
    FixedSide, IconButton, IconName, KeyHint, ModalPlacement, SplitPane, SplitState,
};
use crate::ui::composer::{ComposeIntent, Composer};
use crate::ui::help::HelpOverlay;
use crate::ui::onboarding::Onboarding;
use crate::ui::reader::Reader;
use crate::ui::search::SearchBar;
use crate::ui::settings::mcp_confirm::McpConfirm;
use crate::ui::settings::rows::RowId as SettingsRow;
use crate::ui::settings::{Page as SettingsPage, Settings, cycle_color_theme, set_theme_mode};
use crate::ui::sidebar::{Sidebar, SidebarEvent};
use crate::ui::thread_list::reveal::RevealIn;
use crate::ui::thread_list::{ThreadList, ThreadListEvent};
use gpui::{
    AnyElement, AnyView, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    MouseButton, Render, Role, SharedString, StyleRefinement, Subscription, Window, WindowBounds,
    deferred, div, prelude::*, px,
};
use rumomail_core::mutation::MailAction;
use rumomail_core::query::{AccountScope, MailboxView};
use rumomail_core::{ComposeMode, system_labels};

/// The panes that can hold keyboard focus, in `tab` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pane {
    Sidebar,
    ThreadList,
    Reader,
    /// Not part of the `tab` cycle (its text field owns `tab`); reached with
    /// `cmd-j`, left with `escape`.
    AiPanel,
    /// **(Round 4)** The Canvas (`g b`): takes the place of the list and the
    /// reader while it is open and keeps the sidebar (and the assistant).
    Canvas,
}

impl Pane {
    pub fn next(self) -> Pane {
        match self {
            Pane::Sidebar => Pane::ThreadList,
            Pane::ThreadList => Pane::Reader,
            Pane::Reader | Pane::AiPanel | Pane::Canvas => Pane::Sidebar,
        }
    }
    pub fn prev(self) -> Pane {
        match self {
            Pane::Sidebar => Pane::Reader,
            Pane::ThreadList | Pane::Canvas => Pane::Sidebar,
            Pane::Reader | Pane::AiPanel => Pane::ThreadList,
        }
    }

    /// The pane `self` stands for while the canvas is open (the list and
    /// the reader are the canvas then) or closed (the canvas is the list).
    pub fn in_layout(self, canvas: bool) -> Pane {
        match (self, canvas) {
            (Pane::ThreadList | Pane::Reader, true) => Pane::Canvas,
            (Pane::Canvas, false) => Pane::ThreadList,
            (pane, _) => pane,
        }
    }
}

/// Narrowest the reader is shown at; below that it gives way to the panes
/// with more claim to the space (see [`visible_panes`]).
pub const READER_MIN_WIDTH: f32 = 340.;

/// Narrowest the canvas is shown beside other panes.
pub const CANVAS_MIN_WIDTH: f32 = 420.;

/// Room after Compose at the trailing end of the sidebar column's strip.
const STRIP_TRAILING_PADDING: gpui::Pixels = space::S2;

/// Over how many points the strip's Compose fades in once it is clear of
/// the pinned sidebar button, while the column slides.
const STRIP_CLEAR_RAMP: f32 = 16.;

/// Widths of the fixed-size panes (the reader takes what is left).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaneWidths {
    pub sidebar: f32,
    pub list: f32,
    pub ai: f32,
}

/// What the window is arranged around, besides its width.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    /// The canvas replaces the list and the reader.
    pub canvas: bool,
    /// The user hid the sidebar (A8, `cmd-ctrl-s`); it is still shown while
    /// it has the keyboard.
    pub sidebar_hidden: bool,
}

/// The panes a window `width` wide has room for, in layout order. A wide
/// window shows them all. A narrower one drops panes, keeping the one with
/// keyboard focus and then those it is used with: from the list that is the
/// reader and then the sidebar, from the sidebar the list, from the
/// assistant the reader. The narrowest window shows the focused pane alone,
/// so `tab`, `enter`, `u` and `escape` walk between full-width panes.
pub fn visible_panes(width: f32, focus: Pane, ai_open: bool, widths: PaneWidths) -> Vec<Pane> {
    layout_panes(width, focus, ai_open, widths, Layout::default())
}

/// [`visible_panes`] for a [`Layout`]: with the canvas open it stands where
/// the list and the reader were; a hidden sidebar is left out unless it has
/// the keyboard.
pub fn layout_panes(
    width: f32,
    focus: Pane,
    ai_open: bool,
    widths: PaneWidths,
    layout: Layout,
) -> Vec<Pane> {
    let focus = focus.in_layout(layout.canvas);
    let priority: &[Pane] = match (focus, layout.canvas) {
        (Pane::Sidebar, false) => &[Pane::Sidebar, Pane::ThreadList, Pane::Reader, Pane::AiPanel],
        (Pane::ThreadList, _) => &[Pane::ThreadList, Pane::Reader, Pane::Sidebar, Pane::AiPanel],
        (Pane::Reader, _) => &[Pane::Reader, Pane::ThreadList, Pane::Sidebar, Pane::AiPanel],
        (Pane::AiPanel, false) => &[Pane::AiPanel, Pane::Reader, Pane::ThreadList, Pane::Sidebar],
        (Pane::Sidebar, true) => &[Pane::Sidebar, Pane::Canvas, Pane::AiPanel],
        (Pane::Canvas, _) => &[Pane::Canvas, Pane::Sidebar, Pane::AiPanel],
        (Pane::AiPanel, true) => &[Pane::AiPanel, Pane::Canvas, Pane::Sidebar],
    };
    let mut shown: Vec<Pane> = Vec::new();
    let mut used = 0.;
    for &pane in priority {
        if pane == Pane::AiPanel && !ai_open {
            continue;
        }
        if pane == Pane::Sidebar && layout.sidebar_hidden && focus != Pane::Sidebar {
            continue;
        }
        // One more pixel for the divider.
        let needs = 1.
            + match pane {
                Pane::Sidebar => widths.sidebar,
                Pane::ThreadList => widths.list,
                Pane::Reader => READER_MIN_WIDTH,
                Pane::AiPanel => widths.ai,
                Pane::Canvas => CANVAS_MIN_WIDTH,
            };
        if !shown.is_empty() && used + needs > width {
            break;
        }
        used += needs;
        shown.push(pane);
    }
    let order = |pane: &Pane| match pane {
        Pane::Sidebar => 0,
        Pane::ThreadList => 1,
        Pane::Reader | Pane::Canvas => 2,
        Pane::AiPanel => 3,
    };
    shown.sort_by_key(order);
    shown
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
    /// An agent asks for approval (MCP "ask in app").
    McpConfirm,
    /// `cmd-p` (`ui::quick_prompt`).
    QuickPrompt,
    /// Set up, make, edit or delete a channel (`ui::channels`).
    Channel,
    /// Choose the AI RumoMail uses (`ui::assistant_setup`).
    Assistant,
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
    had_accounts: bool,
    sidebar_split: Entity<SplitState>,
    list_split: Entity<SplitState>,
    ai_split: Entity<SplitState>,
    ai_open: bool,
    /// The canvas pane, made the first time it is shown (`g b`).
    canvas: Option<Entity<CanvasView>>,
    /// The canvas is on screen in place of the list and the reader.
    canvas_open: bool,
    _canvas_subscriptions: Vec<Subscription>,
    /// The pane that had focus last (while an overlay has it, or nothing):
    /// a narrow window keeps showing that pane.
    last_pane: Pane,
    /// Whether the assistant panel was on screen at the last draw.
    ai_shown: bool,
    /// The sidebar column sliding in and out (`ui/components/motion/slide`).
    sidebar_slide: PaneSlide,
    /// The assistant panel sliding in and out.
    ai_slide: PaneSlide,
    /// The window width and the panes at the last frame: a change of either
    /// beside a pane's own is a re-layout, which snaps instead of sliding.
    motion_layout: Option<(f32, Vec<Pane>)>,
    overlay: Option<ActiveOverlay>,
    toasts: Entity<ToastStack>,
    /// The live region spoken announcements go through (`a11y::announce`).
    announcer: Entity<Announcer>,
    perf: PerfMonitor,
    perf_visible: bool,
    /// Keys of a multi-key sequence typed so far (`g` of `g i`).
    pending_keys: SharedString,
    /// Agent confirmations that arrived while another one was showing.
    queued_confirmations: std::collections::VecDeque<(
        rumomail_core::mcp::ConfirmationRequest,
        std::sync::Arc<rumomail_core::mcp::ConfirmationBroker>,
    )>,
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
        let sheet_host = crate::ui::contact_sheet::SheetHost::global(cx);
        let announcer = a11y::announcer(cx).unwrap_or_else(|| Announcer::install(cx));

        let sidebar = cx.new(Sidebar::new);
        let thread_list = cx.new(ThreadList::new);
        let reader = cx.new(Reader::new);
        let ai_panel = cx.new(|cx| AiPanel::new(window, cx));
        let onboarding = cx.new(|cx| Onboarding::new(window, cx));

        let split = |size: Option<f32>, default: gpui::Pixels, min: f32, max: f32| {
            SplitState::new(size.map_or(default, px), px(min), px(max))
        };
        let sidebar_split = cx.new(|_| split(saved.sidebar_width, theme.sidebar_width, 168., 360.));
        let list_split = cx.new(|_| split(saved.list_width, theme.list_width, 280., 640.));
        let ai_split = cx.new(|_| split(saved.ai_panel_width, theme.ai_panel_width, 260., 520.));

        let list_views = crate::ui::thread_list::views::MailViews::global(cx);
        if persist::get(cx).sidebar_hidden {
            crate::ui::sidebar::set_sidebar_hidden(true, cx);
        }
        let home = reader.read(cx).home().clone();
        let subscriptions = vec![
            cx.subscribe_in(&thread_list, window, Self::on_thread_list_event),
            cx.subscribe_in(&home, window, Self::on_home_event),
            cx.observe_in(&mailbox, window, Self::on_mailbox_changed),
            // Another mailbox, label, search or account: the canvas gives
            // way to the list.
            cx.subscribe(
                &mailbox,
                |this, _, event: &crate::state::MailboxEvent, cx| {
                    if matches!(event, crate::state::MailboxEvent::QueryChanged) {
                        this.close_canvas(cx);
                    }
                },
            ),
            // An undo brought an archived (trashed, moved…) conversation
            // back: put the user back on it.
            cx.subscribe_in(
                &mailbox,
                window,
                |this, _, event: &crate::state::MailboxEvent, window, cx| {
                    if let crate::state::MailboxEvent::Restored(restored) = event {
                        this.reopen_restored(restored, window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &sidebar,
                window,
                |this, _, event: &SidebarEvent, window, cx| match event {
                    SidebarEvent::OpenCanvas => this.open_canvas(true, window, cx),
                    SidebarEvent::ShowMail => this.close_canvas(cx),
                    SidebarEvent::Channel(purpose) => {
                        this.open_channel_dialog(*purpose, window, cx)
                    }
                },
            ),
            cx.observe(&toasts, |_, _, cx| cx.notify()),
            // The contact sheet floats above the overlays.
            cx.observe(&sheet_host, |_, _, cx| cx.notify()),
            // The header names the list pane's view (Outbox, Contacts…).
            cx.observe(&list_views, |this, views, cx| {
                if views.read(cx).kind().is_some() {
                    this.close_canvas(cx);
                }
                cx.notify()
            }),
            cx.observe_global::<Theme>(|_, cx| cx.notify()),
            cx.observe(&sidebar_split, |this, _, cx| this.save_layout(cx)),
            cx.observe(&list_split, |this, _, cx| this.save_layout(cx)),
            cx.observe(&ai_split, |this, _, cx| this.save_layout(cx)),
            cx.observe_window_appearance(window, |_, window, cx| {
                Theme::sync_with_system(window, cx);
            }),
            cx.observe_window_bounds(window, |_, window, cx| save_window_bounds(window, cx)),
            // Coming back to the window: the keys go to a pane, whatever
            // happened to focus meanwhile.
            cx.observe_window_activation(window, |this, window, cx| {
                shortcut_hints::window_activation_changed(window, cx);
                if window.is_window_active() {
                    this.restore_pane_focus(window, cx);
                }
            }),
            // The focused element went away (a picker, the inline reply).
            cx.on_focus_lost(window, |this, window, cx| {
                this.restore_pane_focus(window, cx);
            }),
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
            had_accounts: false,
            sidebar_split,
            list_split,
            ai_split,
            ai_open: saved.ai_panel_open,
            canvas: None,
            canvas_open: false,
            _canvas_subscriptions: Vec::new(),
            last_pane: Pane::ThreadList,
            ai_shown: false,
            sidebar_slide: PaneSlide::new(),
            ai_slide: PaneSlide::new(),
            motion_layout: None,
            overlay: None,
            toasts,
            announcer,
            perf: PerfMonitor::new(),
            perf_visible: false,
            pending_keys: SharedString::default(),
            queued_confirmations: std::collections::VecDeque::new(),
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
    /// The canvas pane, once it has been shown.
    pub fn canvas(&self) -> Option<&Entity<CanvasView>> {
        self.canvas.as_ref()
    }
    /// Whether the canvas stands in place of the list and the reader.
    pub fn is_canvas_open(&self) -> bool {
        self.canvas_open
    }
    pub fn is_perf_overlay_visible(&self) -> bool {
        self.perf_visible
    }
    /// Show or hide the performance overlay (`--perf-report`).
    pub fn set_perf_overlay_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.perf_visible = visible;
        self.perf.reset();
        cx.notify();
    }

    pub fn perf(&self) -> &PerfMonitor {
        &self.perf
    }
    /// The overlay currently open, if any.
    pub fn overlay(&self) -> Option<OverlayKind> {
        self.overlay.as_ref().map(|overlay| overlay.kind)
    }
    /// The open overlay's view, if it is a `V` (tests: the Settings view).
    pub fn overlay_as<V: 'static>(&self) -> Option<Entity<V>> {
        self.overlay
            .as_ref()
            .and_then(|overlay| overlay.view.clone().downcast::<V>().ok())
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
        } else if self
            .canvas
            .as_ref()
            .is_some_and(|canvas| canvas.read(cx).contains_focus(window, cx))
        {
            Some(Pane::Canvas)
        } else {
            None
        }
    }

    /// The focus handle of a pane as the layout has it now (the list and
    /// the reader stand for the canvas while it is open).
    fn pane_handle(&mut self, pane: Pane, cx: &mut Context<Self>) -> FocusHandle {
        match pane.in_layout(self.canvas_open) {
            Pane::Sidebar => self.sidebar.focus_handle(cx),
            Pane::ThreadList => self.thread_list.focus_handle(cx),
            Pane::Reader => self.reader.focus_handle(cx),
            Pane::AiPanel => self.ai_panel.focus_handle(cx),
            Pane::Canvas => match &self.canvas {
                Some(canvas) => canvas.focus_handle(cx),
                None => self.thread_list.focus_handle(cx),
            },
        }
    }

    pub fn focus_pane(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        // Asking for the canvas opens it; asking for the list or the reader
        // while it is open lands in the canvas (tab, escape): the mail
        // panes come back through the sidebar or a go-to key.
        if pane == Pane::Canvas && !self.canvas_open {
            return self.open_canvas(false, window, cx);
        }
        if pane == Pane::AiPanel {
            self.set_ai_panel_open(true, cx);
        }
        let pane = pane.in_layout(self.canvas_open);
        let handle = self.pane_handle(pane, cx);
        // Remembered here as well: in a narrow window the pane may not be
        // on screen yet, and it is shown because it is the one asked for.
        self.last_pane = pane;
        window.focus(&handle, cx);
        cx.notify();
    }

    /// Keyboard focus is nowhere a key can do anything: on nothing, on the
    /// window's root (the chrome around the panes), or on an element that
    /// is no longer drawn (a closed picker or inline composer, a dropped
    /// view). Single-letter shortcuts are scoped to the panes, so they
    /// would all fall through. Not stray while an overlay or the
    /// onboarding screen holds the keyboard.
    pub fn focus_is_stray(&self, window: &Window, cx: &App) -> bool {
        if self.overlay.is_some() || !self.has_accounts(cx) || crate::ui::contact_sheet::is_open(cx)
        {
            return false;
        }
        if self.focused_pane(window, cx).is_some() {
            return false;
        }
        match window.focused(cx) {
            None => true,
            Some(handle) => handle == self.focus_handle || !handle.is_rendered(window),
        }
    }

    /// Give the keyboard back to the pane that had it last (the list when
    /// that was the assistant and it is closed) if focus is stray: see
    /// [`Self::focus_is_stray`]. Runs after every frame that finds focus
    /// stray, on window activation, and when the focused element goes away,
    /// so the next key always lands in a pane.
    pub fn restore_pane_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_is_stray(window, cx) {
            return;
        }
        let pane = match self.last_pane {
            Pane::AiPanel if !self.ai_open => Pane::ThreadList,
            pane => pane.in_layout(self.canvas_open),
        };
        let handle = self.pane_handle(pane, cx);
        // Already there, only not drawn yet (a narrow window bringing the
        // pane on screen): the next frame settles it.
        if window.focused(cx).as_ref() == Some(&handle) {
            return;
        }
        self.focus_pane(pane, window, cx);
    }

    /// The panes on screen for this window width (all of them when it is
    /// wide enough): see [`visible_panes`].
    pub fn panes_shown(&self, window: &Window, cx: &App) -> Vec<Pane> {
        let focus = self.focused_pane(window, cx).unwrap_or(self.last_pane);
        layout_panes(
            f32::from(window.viewport_size().width),
            focus,
            self.ai_open,
            PaneWidths {
                sidebar: f32::from(self.sidebar_split.read(cx).size()),
                list: f32::from(self.list_split.read(cx).size()),
                ai: f32::from(self.ai_split.read(cx).size()),
            },
            Layout {
                canvas: self.canvas_open,
                sidebar_hidden: crate::ui::sidebar::sidebar_hidden(cx),
            },
        )
    }

    // ---- the canvas ----

    /// Show the canvas (`g b`, its sidebar row, the palette). With `today`,
    /// on today's briefing (and the user's visit is recorded as "seen").
    pub fn open_canvas(&mut self, today: bool, window: &mut Window, cx: &mut Context<Self>) {
        if crate::ui::canvas::canvas(cx).is_none() {
            let message = if crate::ui::canvas::hub(cx).is_none()
                && crate::integration::ui::backend(cx).is_some_and(|b| b.config().canvas.enabled)
            {
                "The Canvas is still starting"
            } else {
                "The Canvas is off (Settings > Assistant)"
            };
            toast::show(Toast::new(message), cx);
            return;
        }
        if self.overlay.is_some() {
            self.close_overlay(window, cx);
        }
        let canvas = self.ensure_canvas(window, cx);
        let first = !self.canvas_open;
        self.canvas_open = true;
        cx.set_global(crate::ui::sidebar::CanvasShown(true));
        if today || first {
            canvas.update(cx, |canvas, cx| canvas.show_today(cx));
        }
        self.last_pane = Pane::Canvas;
        window.focus(&canvas.focus_handle(cx), cx);
        self.sidebar.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    /// The list and the reader again (a mailbox was chosen).
    pub fn close_canvas(&mut self, cx: &mut Context<Self>) {
        if !self.canvas_open {
            return;
        }
        self.canvas_open = false;
        cx.set_global(crate::ui::sidebar::CanvasShown(false));
        if self.last_pane == Pane::Canvas {
            self.last_pane = Pane::ThreadList;
        }
        self.sidebar.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    /// The canvas engine was installed ([`crate::ui::canvas::install`]):
    /// the sidebar follows its badge from now on.
    pub fn canvas_installed(&mut self, cx: &mut Context<Self>) {
        let home = self.reader.read(cx).home().clone();
        home.update(cx, |home, cx| home.canvas_installed(cx));
        if let Some(hub) = crate::ui::canvas::hub(cx) {
            let sidebar = self.sidebar.clone();
            self._canvas_subscriptions
                .push(cx.observe(&hub, move |_, _, cx| {
                    sidebar.update(cx, |_, cx| cx.notify())
                }));
        }
        self.sidebar.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    fn ensure_canvas(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<CanvasView> {
        if let Some(canvas) = &self.canvas {
            return canvas.clone();
        }
        let canvas = cx.new(|cx| CanvasView::new(window, cx));
        self._canvas_subscriptions
            .push(cx.subscribe_in(&canvas, window, Self::on_canvas_event));
        self.canvas = Some(canvas.clone());
        canvas
    }

    fn on_canvas_event(
        &mut self,
        _canvas: &Entity<CanvasView>,
        event: &CanvasViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            CanvasViewEvent::OpenThread(key) => {
                self.close_canvas(cx);
                self.open_thread(key.clone(), false, window, cx);
            }
            CanvasViewEvent::ThreadCommand { thread, action } => {
                // Writing to the conversation keeps the canvas behind the
                // composer; everything else (pickers, snooze) runs in the
                // reader, which needs to be on screen.
                let any = action.as_any();
                let mode = if any.is::<km::Reply>() {
                    Some(ComposeMode::Reply)
                } else if any.is::<km::ReplyAll>() {
                    Some(ComposeMode::ReplyAll)
                } else if any.is::<km::Forward>() {
                    Some(ComposeMode::Forward)
                } else {
                    None
                };
                if let Some(mode) = mode {
                    let intent = ComposeIntent::Respond {
                        thread: thread.clone(),
                        mode,
                    };
                    self.open_composer(intent, window, cx);
                    return;
                }
                self.close_canvas(cx);
                self.open_thread(thread.clone(), false, window, cx);
                window.dispatch_action(action.boxed_clone(), cx);
            }
            CanvasViewEvent::OpenContact(email) => {
                self.close_canvas(cx);
                let query = rumomail_core::query::ThreadQuery::new(
                    AccountScope::All,
                    MailboxView::Search(format!("from:{email} OR to:{email}")),
                );
                self.mailbox
                    .update(cx, |mailbox, cx| mailbox.set_query(query, cx));
                self.focus_pane(Pane::ThreadList, window, cx);
            }
            CanvasViewEvent::Back => {
                self.close_canvas(cx);
                self.focus_pane(Pane::ThreadList, window, cx);
            }
        }
    }

    /// What Home (the reader with no conversation open) asks for.
    fn on_home_event(
        &mut self,
        _home: &Entity<crate::ui::reader::home::Home>,
        event: &crate::ui::reader::home::HomeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::reader::home::{self, HomeEvent};
        match event {
            HomeEvent::OpenThread(key) => self.open_thread(key.clone(), false, window, cx),
            HomeEvent::Reply(key) => self.open_composer(
                ComposeIntent::Respond {
                    thread: key.clone(),
                    mode: ComposeMode::Reply,
                },
                window,
                cx,
            ),
            HomeEvent::Nudge { thread, name, days } => {
                home::open_nudge(self, thread.clone(), name, *days, window, cx);
            }
            HomeEvent::Ask(prompt) => {
                self.open_canvas(true, window, cx);
                if self.canvas_open
                    && let Some(canvas) = self.canvas.clone()
                {
                    canvas.update(cx, |canvas, cx| canvas.ask(prompt.clone(), cx));
                }
            }
            HomeEvent::OpenCanvas => self.open_canvas(true, window, cx),
            HomeEvent::ShowWaiting | HomeEvent::ShowUnread => {
                let view = if *event == HomeEvent::ShowWaiting {
                    MailboxView::waiting()
                } else {
                    MailboxView::Search("in:inbox is:unread".into())
                };
                let query = rumomail_core::query::ThreadQuery::new(AccountScope::All, view);
                self.mailbox
                    .update(cx, |mailbox, cx| mailbox.set_query(query, cx));
                self.focus_pane(Pane::ThreadList, window, cx);
            }
            HomeEvent::Customise => self.open_settings_at(
                SettingsPage::Assistant,
                None,
                SettingsRow::HomeEnabled,
                false,
                window,
                cx,
            ),
        }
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
        // The next agent request waiting for an answer, if any.
        if let Some((request, broker)) = self.queued_confirmations.pop_front() {
            self.show_mcp_confirmation(request, broker, window, cx);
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

    pub fn open_channel_dialog(
        &mut self,
        purpose: Purpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|cx| ChannelDialog::new(purpose, window, cx));
        self.open_overlay(
            OverlayKind::Channel,
            ModalPlacement::Center,
            view,
            window,
            cx,
        );
    }

    pub fn open_assistant_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| AssistantSetup::new(true, window, cx));
        self.open_overlay(
            OverlayKind::Assistant,
            ModalPlacement::Center,
            view,
            window,
            cx,
        );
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

    /// Open Settings on a specific page (label manager, account tags,
    /// notifications, agents).
    pub fn open_settings_page(
        &mut self,
        page: SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::ui::settings::request_page(page, cx);
        self.open_settings(window, cx);
    }

    /// Open Settings on one row of a page, optionally activating it (a text
    /// row starts being edited): "New label…" lands in the name field.
    pub fn open_settings_at(
        &mut self,
        page: SettingsPage,
        expand: Option<SettingsRow>,
        row: SettingsRow,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::ui::settings::request_start(
            crate::ui::settings::StartAt {
                page,
                expand,
                row,
                activate,
            },
            cx,
        );
        // Asked for while Settings is open: reopen at the new place.
        if self.overlay() == Some(OverlayKind::Settings) {
            self.close_overlay(window, cx);
        }
        self.open_settings(window, cx);
    }

    /// Ask the user to approve or deny what an agent wants to do. One
    /// request is shown at a time; later ones wait their turn.
    pub fn show_mcp_confirmation(
        &mut self,
        request: rumomail_core::mcp::ConfirmationRequest,
        broker: std::sync::Arc<rumomail_core::mcp::ConfirmationBroker>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay() == Some(OverlayKind::McpConfirm) {
            self.queued_confirmations.push_back((request, broker));
            return;
        }
        let view = cx.new(|cx| McpConfirm::new(request, broker, window, cx));
        self.open_overlay(
            OverlayKind::McpConfirm,
            ModalPlacement::Center,
            view,
            window,
            cx,
        );
    }

    /// Show a thread in the reader from outside the list (notification
    /// click, notch popup, deep link, the Canvas, Home, the palette),
    /// optionally starting a reply. The list selects it and scrolls to it,
    /// switching to a view that holds it if need be
    /// ([`Self::reveal_conversation`]).
    pub fn open_thread(
        &mut self,
        key: rumomail_core::ThreadKey,
        reply: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay.is_some() && self.overlay() != Some(OverlayKind::McpConfirm) {
            self.close_overlay(window, cx);
        }
        self.mailbox.update(cx, |mailbox, cx| {
            mailbox.set_open_thread(Some(key.clone()), cx);
            mailbox.dispatch_quiet(
                MailAction::SetRead {
                    threads: vec![key.clone()],
                    read: true,
                },
                cx,
            );
        });
        self.reveal_conversation(key.clone(), RevealIn::AnyView, cx);
        if reply {
            self.open_composer(
                ComposeIntent::Respond {
                    thread: key,
                    mode: ComposeMode::Reply,
                },
                window,
                cx,
            );
        } else if self.overlay.is_none() {
            self.focus_pane(Pane::Reader, window, cx);
        }
    }

    /// After an undo brought conversations back ("Archived", `z`): the one
    /// that was under the cursor opens in the reader and the list selects
    /// it and scrolls to it ([`Self::reveal_conversation`]); a multi-selection
    /// is checked again. A search keeps its results; elsewhere the list
    /// switches views only if the conversation is not in this one. On the
    /// Canvas, its card simply comes back and the Canvas stays.
    pub fn reopen_restored(
        &mut self,
        restored: &crate::state::Restored,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.canvas_open && self.panes_shown(window, cx).contains(&Pane::Canvas) {
            return;
        }
        let key = restored.first.clone();
        let search = matches!(self.mailbox.read(cx).query().view, MailboxView::Search(_));
        self.mailbox.update(cx, |mailbox, cx| {
            if !restored.selection.is_empty() {
                mailbox.set_selection(restored.selection.clone(), cx);
            }
            mailbox.set_open_thread(Some(key.clone()), cx);
        });
        let within = if search {
            RevealIn::CurrentView
        } else {
            RevealIn::AnyView
        };
        self.reveal_conversation(key, within, cx);
        // The list or the reader keeps the keyboard (where the user was);
        // from anywhere else, the reader takes it.
        if !matches!(
            self.focused_pane(window, cx),
            Some(Pane::ThreadList | Pane::Reader)
        ) {
            self.focus_pane(Pane::Reader, window, cx);
        }
    }

    /// Bring the conversation the reader shows into the list: the list and
    /// the reader replace the Canvas, and the list selects `key` and
    /// scrolls to it (see [`crate::ui::thread_list::reveal`]). The one way
    /// for anything outside the list to put the list on a conversation;
    /// [`Self::open_thread`] (and `command_palette::open_thread`) call it.
    pub fn reveal_conversation(
        &mut self,
        key: rumomail_core::ThreadKey,
        within: RevealIn,
        cx: &mut Context<Self>,
    ) {
        self.close_canvas(cx);
        self.thread_list
            .update(cx, |list, cx| list.reveal_conversation(key, within, cx));
    }

    /// Navigate to what a `rumomail://` link names. Links only navigate or
    /// pre-fill; nothing is sent or changed by opening one.
    pub fn open_deep_link(
        &mut self,
        link: rumomail_core::deeplink::DeepLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use rumomail_core::deeplink::DeepLink;
        let account_id = |email: &str, cx: &App| {
            self.mailbox
                .read(cx)
                .accounts()
                .iter()
                .find(|account| account.email.eq_ignore_ascii_case(email))
                .map(|account| account.id)
        };
        let unknown = |cx: &mut Context<Self>| {
            toast::show(
                Toast::new("That link names an account that is not signed in"),
                cx,
            );
        };
        match link {
            DeepLink::Inbox { account } => {
                let scope = match account.as_deref() {
                    None => AccountScope::All,
                    Some(email) => match account_id(email, cx) {
                        Some(id) => AccountScope::One(id),
                        None => return unknown(cx),
                    },
                };
                self.close_overlay(window, cx);
                self.mailbox.update(cx, |mailbox, cx| {
                    mailbox.set_scope(scope, cx);
                    mailbox.go_to_label(system_labels::INBOX, cx);
                });
                self.close_canvas(cx);
                self.focus_pane(Pane::ThreadList, window, cx);
            }
            DeepLink::Thread { account, thread_id } => match account_id(&account, cx) {
                Some(id) => {
                    let key =
                        rumomail_core::ThreadKey::new(id, rumomail_core::ThreadId::new(thread_id));
                    self.open_thread(key, false, window, cx);
                }
                None => unknown(cx),
            },
            DeepLink::Label { account, label_id } => match account_id(&account, cx) {
                Some(id) => {
                    self.close_overlay(window, cx);
                    self.mailbox.update(cx, |mailbox, cx| {
                        mailbox.set_scope(AccountScope::One(id), cx);
                        mailbox.go_to_label(&label_id, cx);
                    });
                    self.close_canvas(cx);
                    self.focus_pane(Pane::ThreadList, window, cx);
                }
                None => unknown(cx),
            },
            DeepLink::Compose {
                account,
                to,
                cc,
                bcc, // app-items (A3): mailto bcc; minimal change, reported
                subject,
                body,
            } => {
                let from = account
                    .as_deref()
                    .and_then(|email| account_id(email, cx))
                    .or_else(|| self.mailbox.read(cx).default_account().map(|a| a.id));
                let Some(from) = from else {
                    return self.open_add_account(window, cx);
                };
                let blank = to.is_empty()
                    && cc.is_empty()
                    && bcc.is_empty()
                    && subject.is_empty()
                    && body.is_empty();
                let intent = if blank {
                    ComposeIntent::New { account: from }
                } else {
                    ComposeIntent::Prefilled {
                        account: from,
                        to: rumomail_core::Address::parse_list(&to).0,
                        cc: rumomail_core::Address::parse_list(&cc).0,
                        bcc: rumomail_core::Address::parse_list(&bcc).0,
                        subject,
                        body,
                    }
                };
                self.open_composer(intent, window, cx);
            }
        }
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
        // The AI strip (draft a reply, rewrite the selection) needs the
        // conversation being answered, when there is one.
        let thread = match &intent {
            ComposeIntent::Respond { thread, .. } => Some(thread.clone()),
            _ => None,
        };
        let composer = cx.new(|cx| Composer::new(intent, window, cx));
        let view = cx
            .new(|cx| crate::ui::ai_panel::compose::AiComposer::wrap(composer, thread, window, cx));
        self.open_overlay(
            OverlayKind::Composer,
            ModalPlacement::Center,
            view,
            window,
            cx,
        );
    }

    /// Opening a conversation in Drafts continues writing its draft: the
    /// local one, or the Gmail draft written in another client, which is
    /// fetched and adopted first (`integration::drafts`). The lookup runs
    /// off the UI thread; `announce` says so when there is nothing to edit.
    fn edit_draft_of(
        &mut self,
        key: rumomail_core::ThreadKey,
        announce: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = AppState::store(cx);
        let backend = crate::integration::ui::backend(cx);
        let lookup = key.clone();
        let find = cx.background_spawn(async move {
            match backend {
                Some(backend) => backend
                    .adopt_server_draft(&lookup)
                    .map(|draft| draft.map(|draft| draft.id)),
                // No Gmail stack (the in-memory sample provider): local only.
                None => Ok(store
                    .list_drafts(AccountScope::One(lookup.account_id))
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|draft| draft.thread_id.as_ref() == Some(&lookup.thread_id))
                    .max_by_key(|draft| draft.updated_at)
                    .map(|draft| draft.id)),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let found = find.await;
            this.update_in(cx, |this, window, cx| {
                // Only if the user is still on that conversation.
                if this.mailbox.read(cx).open_thread() != Some(&key) || this.overlay.is_some() {
                    return;
                }
                match found {
                    Ok(Some(draft)) => this.open_composer(
                        ComposeIntent::Edit {
                            account: key.account_id,
                            draft,
                        },
                        window,
                        cx,
                    ),
                    Ok(None) if announce => {
                        toast::show(Toast::new("This conversation has no draft to edit"), cx);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(%error, "could not open the draft for editing");
                        toast::show(
                            Toast::error(format!("Could not open this draft for editing: {error}")),
                            cx,
                        );
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// `Edit draft` (reader button, palette): the open conversation, else
    /// the one under the cursor.
    fn edit_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = {
            let mailbox = self.mailbox.read(cx);
            mailbox
                .open_thread()
                .cloned()
                .or_else(|| mailbox.cursor().cloned())
        };
        match target {
            Some(key) => {
                self.mailbox.update(cx, |mailbox, cx| {
                    mailbox.set_open_thread(Some(key.clone()), cx)
                });
                self.edit_draft_of(key, true, window, cx);
            }
            None => {
                toast::show(Toast::new("Select a conversation first"), cx);
            }
        }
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

    /// Run a reader command that asks in a dialog (block, unsubscribe)
    /// while the keyboard is in another pane. It acts on the conversation
    /// the reader shows, which is the one under the list's cursor; the
    /// dialog is the reader's, so the reader is brought on screen for it in
    /// a narrow window, and the keyboard goes back to where it was.
    /// A18: VIP on or off for the person on screen: the contact whose mail
    /// the list shows, else the sender of the conversation in the reader.
    pub fn toggle_vip(&mut self, cx: &mut Context<Self>) {
        let views = crate::ui::thread_list::views::MailViews::global(cx);
        let target = match &self.mailbox.read(cx).query().view {
            MailboxView::Contact(email) => {
                let name = views
                    .read(cx)
                    .person()
                    .filter(|person| person.email.eq_ignore_ascii_case(email))
                    .map_or_else(|| email.clone(), |person| person.display().to_owned());
                Some((email.clone(), name))
            }
            _ => self.reader.read(cx).vip_target(cx),
        };
        match target {
            Some((email, name)) => {
                views.update(cx, |views, cx| views.toggle_vip(&email, &name, cx));
            }
            None => {
                toast::show(
                    Toast::new("Open a conversation or a contact to choose a VIP"),
                    cx,
                );
            }
        }
    }

    /// "Contact Details…" (`cmd-shift-i`) where no pane answered it: the
    /// person the list is about (Contacts cursor, a person's mail, the
    /// conversation under the cursor), else the sender of the conversation
    /// in the reader.
    pub fn contact_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self
            .thread_list
            .read(cx)
            .contact_target(cx)
            .or_else(|| self.reader.read(cx).vip_target(cx));
        match target {
            Some((email, name)) => crate::ui::contact_sheet::open(
                &email,
                Some(&name),
                crate::ui::contact_sheet::Start::Details,
                window,
                cx,
            ),
            None => {
                toast::show(
                    Toast::new("Open a conversation or a contact to see their details"),
                    cx,
                );
            }
        }
    }

    fn reader_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        ask: impl FnOnce(&mut Reader, &mut Window, &mut Context<Reader>),
    ) {
        let back = window.focused(cx);
        let reader = self.reader.clone();
        reader.update(cx, |reader, cx| ask(reader, window, cx));
        if !reader.read(cx).has_dialog() {
            // Nothing to ask (the reader said why).
            return;
        }
        reader.update(cx, |reader, _| reader.return_focus_to(back));
        if !self.panes_shown(window, cx).contains(&Pane::Reader) {
            self.last_pane = Pane::Reader;
            cx.notify();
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

    /// Show or hide the panel without regard to focus (the title-bar
    /// button and the panel's close button). Hiding it moves focus back to
    /// the list only if the panel had it.
    pub fn show_hide_ai_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ai_open {
            self.close_ai_panel(window, cx);
        } else {
            self.focus_pane(Pane::AiPanel, window, cx);
        }
    }

    fn close_ai_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_focus = self.focused_pane(window, cx) == Some(Pane::AiPanel);
        self.set_ai_panel_open(false, cx);
        if had_focus {
            self.focus_pane(Pane::ThreadList, window, cx);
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
        if let ThreadListEvent::EditScheduled { account, draft } = event {
            // The composer takes the message off the schedule while it is
            // open and puts it back (same time) when closed.
            self.open_composer(
                ComposeIntent::Edit {
                    account: *account,
                    draft: draft.clone(),
                },
                window,
                cx,
            );
            return;
        }
        if let ThreadListEvent::Opened(key) = event {
            let key = key.clone();
            let draft_key = key.clone();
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
            if self.mailbox.read(cx).current_label_id() == Some(system_labels::DRAFT) {
                self.edit_draft_of(draft_key, false, window, cx);
            }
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
            let onboarding = self.onboarding.read(cx);
            if !onboarding.has_focus(window, cx) {
                window.focus(&onboarding.focus_handle(cx), cx);
            }
        } else if self.has_accounts(cx) && self.onboarding.read(cx).has_focus(window, cx) {
            window.focus(&self.thread_list.focus_handle(cx), cx);
        }
        // The first account: the welcome gives way to its mail.
        let accounts = !self.mailbox.read(cx).accounts().is_empty();
        if accounts && !std::mem::replace(&mut self.had_accounts, accounts) {
            self.onboarding
                .update(cx, |onboarding, cx| onboarding.leave(cx));
        }
        self.had_accounts = accounts;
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
        self.close_canvas(cx);
        self.mailbox
            .update(cx, |mailbox, cx| mailbox.go_to_label(label, cx));
        if self.overlay.is_none() {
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
        // Already in the list: escape leaves a search, back to where the
        // user was before searching.
        if matches!(self.mailbox.read(cx).query().view, MailboxView::Search(_))
            && !crate::ui::search::restore_prior_view(cx)
        {
            self.mailbox.update(cx, |mailbox, cx| {
                mailbox.go_to_label(system_labels::INBOX, cx)
            });
        }
    }

    /// An action the list handles arrived here because another pane had
    /// focus (the sidebar): hand it to the list. If the list already had
    /// focus and passed, there is nothing to act on.
    fn redirect_to_list(
        &mut self,
        action: Box<dyn gpui::Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.focused_pane(window, cx) {
            Some(Pane::ThreadList | Pane::Reader) => {
                toast::show(Toast::new("Select a conversation first"), cx);
            }
            _ if self.has_accounts(cx) && self.overlay.is_none() => {
                self.focus_pane(Pane::ThreadList, window, cx);
                window.dispatch_action(action, cx);
            }
            _ => {}
        }
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let mode = Theme::get(cx).mode.next();
        set_theme_mode(mode, cx);
        toast::show(Toast::new(format!("Theme: {}", mode.label())), cx);
    }

    fn cycle_color_theme(&mut self, cx: &mut Context<Self>) {
        let spec = cycle_color_theme(cx);
        toast::show(Toast::new(format!("Colour theme: {}", spec.name)), cx);
    }

    /// What the window header calls the list on screen. The Outbox,
    /// Scheduled and Contacts lists take the place of the mailbox in the
    /// list pane, so they name the header while they are shown.
    pub fn header_title(&self, cx: &App) -> String {
        if self.canvas_open {
            return "Canvas".to_owned();
        }
        let aux = crate::ui::thread_list::views::MailViews::try_global(cx)
            .and_then(|views| views.read(cx).kind());
        let mailbox = self.mailbox.read(cx);
        match (&mailbox.query().view, aux) {
            (_, Some(kind)) => kind.title().to_owned(),
            (MailboxView::Search(_), None) => "Search".to_owned(),
            (_, None) => mailbox.title(),
        }
    }

    // ---- rendering ----

    /// Follow this frame's layout with the sliding panes (the sidebar
    /// column, the assistant): a pane that comes or goes while nothing else
    /// about the layout changes (the user's toggle) slides; the first frame,
    /// a resize or a re-arranged narrow window snap. Asks for the next frame
    /// only while one moves.
    fn update_motion(&mut self, shown: &[Pane], window: &mut Window, cx: &mut Context<Self>) {
        let now = motion::now(cx);
        let prefs = motion::prefs(cx);
        let width = f32::from(window.viewport_size().width);
        let previous = self.motion_layout.replace((width, shown.to_vec()));
        let without = |panes: &[Pane], pane: Pane| -> Vec<Pane> {
            panes.iter().copied().filter(|p| *p != pane).collect()
        };
        // Whether, `pane` aside, the layout is the last frame's.
        let steady = |pane: Pane| {
            previous.as_ref().is_some_and(|(last_width, last)| {
                *last_width == width && without(last, pane) == without(shown, pane)
            })
        };
        let content = without(shown, Pane::Sidebar);
        let sidebar_stable = steady(Pane::Sidebar) && !content.is_empty();
        self.sidebar_slide
            .follow(shown.contains(&Pane::Sidebar), sidebar_stable, now, prefs);
        // The assistant slides beside the reader or the canvas (alone in a
        // narrow window it is the whole content: no slide).
        let beside = shown.contains(&Pane::Reader) || shown.contains(&Pane::Canvas);
        let ai_stable = steady(Pane::AiPanel) && beside;
        self.ai_slide
            .follow(shown.contains(&Pane::AiPanel), ai_stable, now, prefs);
        let sidebar_moving = self.sidebar_slide.advance(now, prefs);
        let ai_moving = self.ai_slide.advance(now, prefs);
        if sidebar_moving || ai_moving {
            window.request_animation_frame();
        }
    }

    /// The status bar's key hints, `(keys, label)`, for the pane with the
    /// keyboard. When a confirmation's line needs the room they give way
    /// from the right, so put the most useful first.
    pub fn key_hints(&self, window: &Window, cx: &App) -> &'static [(&'static str, &'static str)] {
        let search = matches!(self.mailbox.read(cx).query().view, MailboxView::Search(_));
        let aux = crate::ui::thread_list::views::MailViews::try_global(cx)
            .and_then(|views| views.read(cx).kind());
        use crate::ui::thread_list::views::AuxKind;
        match self.focused_pane(window, cx) {
            _ if self.overlay.is_some() => &[("escape", "close")],
            // The Outbox, Scheduled and Contacts lists have their own keys.
            Some(Pane::ThreadList) if aux == Some(AuxKind::Outbox) => &[
                ("j", "next"),
                ("k", "previous"),
                ("enter", "retry"),
                ("#", "discard"),
                ("g i", "inbox"),
            ],
            Some(Pane::ThreadList) if aux == Some(AuxKind::Scheduled) => &[
                ("j", "next"),
                ("k", "previous"),
                ("enter", "edit"),
                ("#", "cancel sending"),
                ("g i", "inbox"),
            ],
            Some(Pane::ThreadList) if aux == Some(AuxKind::Contacts) => &[
                ("j", "next"),
                ("k", "previous"),
                ("enter", "show mail"),
                ("g i", "inbox"),
            ],
            Some(Pane::ThreadList) => &[
                ("j", "next"),
                ("k", "previous"),
                ("enter", "open"),
                ("e", "archive"),
                ("x", "select"),
                ("?", "shortcuts"),
            ],
            // In the reader `j` / `k` go to the next / previous
            // conversation and `u` back to the list (over search results,
            // to them). The first hints stay longest.
            Some(Pane::Reader) if search => &[
                ("j", "next"),
                ("k", "previous"),
                ("u", "results"),
                ("r", "reply"),
                ("e", "archive"),
                ("?", "shortcuts"),
            ],
            Some(Pane::Reader) => &[
                ("j", "next"),
                ("k", "previous"),
                ("u", "list"),
                ("r", "reply"),
                ("e", "archive"),
                ("?", "shortcuts"),
            ],
            Some(Pane::Sidebar) => &[("j", "next"), ("k", "previous"), ("enter", "show")],
            Some(Pane::AiPanel) => &[("enter", "ask"), ("escape", "back")],
            Some(Pane::Canvas) => &[
                ("j", "next"),
                ("k", "previous"),
                ("enter", "open"),
                ("i", "ask here"),
                ("/", "insert"),
                ("[", "previous day"),
            ],
            None => &[("cmd-k", "commands")],
        }
    }

    fn render_statusbar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = Theme::get(cx).clone();
        // A9: one status area. The sidebar's footer shows it; this bar
        // repeats it only when the sidebar is not on screen (hidden, or a
        // narrow window), and always tells assistive technology.
        let line = self.sidebar.read(cx).status_line(cx);
        let sidebar_shown =
            self.has_accounts(cx) && self.panes_shown(window, cx).contains(&Pane::Sidebar);
        let mailbox = self.mailbox.read(cx);
        let summary = line.text.clone();
        let dot = {
            use crate::ui::sidebar::status::{StatusKind, Tone};
            match (line.kind, line.tone) {
                (StatusKind::NoAccounts, _) => theme.text_faint,
                (_, Tone::Calm) => theme.success,
                (_, Tone::Failure) => theme.danger,
                (_, Tone::Attention | Tone::Busy) => theme.warning,
                (_, Tone::Quiet) => theme.text_faint,
            }
        };
        let hints = self.key_hints(window, cx);
        let busy = mailbox.loading().actions > 0;
        let mail = !mailbox.accounts().is_empty();
        let spoken_status: SharedString = if busy {
            format!("{summary}, saving").into()
        } else {
            summary.clone().into()
        };
        // The line of a confirmation, unless a dialog covers the bar (then
        // it floats with the errors).
        let line = if self.toasts.read(cx).bar_present() {
            toast::bar_line(&self.toasts, window, cx)
        } else {
            None
        };
        let line_shown = line.is_some();
        div()
            .id("statusbar")
            .debug_selector(|| "statusbar".to_owned())
            .role(Role::Status)
            .aria_label(spoken_status)
            .h(theme.statusbar_height)
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(space::S4)
            .px(space::S3)
            .bg(theme.glass_chrome)
            .border_t_1()
            .border_color(theme.border)
            .text_size(text::XS)
            .text_color(theme.text_muted)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S1_5)
                    // The line of a confirmation can shrink (its message
                    // is cut short) once the hints have given way.
                    .when_else(
                        line.is_some(),
                        |el| el.min_w_0().flex_shrink_1(),
                        |el| el.flex_none(),
                    )
                    // Without the sidebar's footer, Settings is here.
                    .when(!sidebar_shown, |el| {
                        el.child(
                            IconButton::new("statusbar-settings", IconName::Settings)
                                .small()
                                .tooltip("Settings", Some(&km::display_keys("cmd-,")))
                                .action(Box::new(km::OpenSettings)),
                        )
                    })
                    // A confirmation ("Archived · Undo z") takes the left
                    // of the bar while it is up.
                    .children(line)
                    // Otherwise, without the sidebar's footer, its status
                    // (a click syncs) is here.
                    .when(!sidebar_shown && !line_shown, |el| {
                        el.child(
                            div()
                                .id("statusbar-sync")
                                .flex()
                                .items_center()
                                .gap(space::S1_5)
                                .px(space::S1)
                                .rounded(radius::MD)
                                .when(mail, |el| {
                                    el.role(Role::Button)
                                        .aria_label(format!("{summary}. Sync now"))
                                        .aria_keyshortcuts(km::display_keys("cmd-r"))
                                        .cursor_pointer()
                                        .hover(|style| style.bg(theme.surface_hover))
                                        .tooltip(crate::ui::components::tooltip::text(
                                            "Sync now",
                                            Some(&km::display_keys("cmd-r")),
                                        ))
                                        .on_click(|_, window, cx| {
                                            window.dispatch_action(Box::new(km::SyncNow), cx)
                                        })
                                })
                                .child(div().size(px(6.)).rounded_full().bg(dot))
                                .child(summary),
                        )
                    })
                    .when(busy && !line_shown, |el| {
                        el.child(if sidebar_shown {
                            "Saving…"
                        } else {
                            "· Saving…"
                        })
                    }),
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
            // The key hints: whole ones only (those that do not fit wrap
            // onto a hidden second row), and they give way first to a
            // confirmation's line.
            .child(
                div()
                    .id("statusbar-hints")
                    .debug_selector(|| "statusbar-hints".to_owned())
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .min_w_0()
                    .flex_shrink(1000.)
                    .h(theme.statusbar_height)
                    .gap(space::S3)
                    .overflow_hidden()
                    .children(hints.iter().enumerate().map(|(ix, (keys, label))| {
                        div()
                            .debug_selector(move || format!("statusbar-hint-{ix}"))
                            .flex()
                            .flex_none()
                            .h(theme.statusbar_height)
                            .items_center()
                            .gap(space::S1)
                            .child(KeyHint::keys(keys).subtle())
                            .child(*label)
                    })),
            )
    }

    /// The window below the overlays: the glass sidebar column (full height,
    /// its top strip beside the traffic lights) next to the content column
    /// (panes, status bar). There is no title bar: each pane's top row is
    /// the title bar where it lies ([`crate::ui::chrome`]). Nothing here
    /// paints the window itself: what the sidebar and chrome leave
    /// translucent shows the blurred desktop.
    fn render_body(&self, shown: &[Pane], window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let mail = self.has_accounts(cx);
        let now = motion::now(cx);
        // The column is drawn while it slides out, too.
        let sidebar_column = mail && self.sidebar_slide.visible();
        let sidebar_frame = self.sidebar_slide.frame(now).filter(|_| sidebar_column);
        let sidebar_progress = if sidebar_column {
            self.sidebar_slide.progress()
        } else {
            0.
        };
        // Without the sidebar column at rest the leftmost pane carries the
        // window controls (beside the column while it slides). Full-screen
        // windows have no traffic lights to leave room for, and Windows
        // draws its caption above the panes.
        let lights = !cfg!(windows) && !window.is_fullscreen();
        crate::ui::chrome::set(
            crate::ui::chrome::WindowChrome {
                leading: if sidebar_column && sidebar_frame.is_none() {
                    None
                } else {
                    shown.iter().copied().find(|pane| *pane != Pane::Sidebar)
                },
                sidebar: sidebar_progress,
                sidebar_target: shown.contains(&Pane::Sidebar),
                lights,
                ai_open: self.ai_open,
            },
            cx,
        );
        let statusbar = self.render_statusbar(window, cx);
        if !sidebar_column {
            let panes = if mail {
                self.render_panes(shown, cx)
            } else {
                // Onboarding: an empty title bar, room for the traffic
                // lights, above the welcome.
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .bg(theme.background)
                    .child(crate::ui::chrome::header_row("onboarding-titlebar", cx))
                    .child(div().flex_1().min_h_0().child(self.onboarding.clone()))
                    .into_any_element()
            };
            return div()
                .size_full()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().flex_1().min_h_0().flex().child(panes))
                .child(statusbar)
                .into_any_element();
        }
        // While the column slides, the strip's Compose hands over with the
        // leading pane's (`chrome::leading_controls`), and stays unseen
        // while it passes under the pinned sidebar button.
        let strip_controls = sidebar_frame.map(|frame| {
            let chrome = crate::ui::chrome::get(cx);
            let width = self.sidebar_split.read(cx).size();
            let compose_left = frame.content_offset(motion::slide::Side::Start, width) + width
                - STRIP_TRAILING_PADDING
                - theme.control_height;
            let clear = (f32::from(compose_left)
                - crate::ui::chrome::toggle_clearance(&chrome, cx))
                / STRIP_CLEAR_RAMP;
            crate::ui::chrome::handover_opacity(sidebar_progress).min(clear.clamp(0., 1.))
        });
        let sidebar = div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                // Beside the traffic lights and the pinned sidebar button
                // (drawn over it by the shell): Compose at the trailing
                // end; the rest drags the window.
                crate::ui::chrome::header_row("sidebar-titlebar", cx)
                    .bg(theme.glass_sidebar)
                    .justify_end()
                    .pr(STRIP_TRAILING_PADDING)
                    .child(
                        crate::ui::chrome::controls()
                            .when_some(strip_controls, |el, opacity| el.opacity(opacity))
                            .child(crate::ui::chrome::compose_button("sidebar-compose")),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.sidebar_element()));
        // Alone in a narrow window the sidebar is the content.
        if shown == [Pane::Sidebar] {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .child(div().flex_1().min_h_0().child(sidebar))
                .child(statusbar)
                .into_any_element();
        }
        let content = div()
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(self.render_panes(shown, cx)),
            )
            .child(statusbar);
        SplitPane::new(
            "sidebar-split",
            &self.sidebar_split,
            FixedSide::Start,
            sidebar,
            content,
        )
        .fixed_selector("sidebar-column")
        .reveal(sidebar_frame)
        .into_any_element()
    }

    /// The sidebar as a cached view: its subtree (every mailbox and label
    /// row) is reused from the previous frame until the sidebar itself is
    /// notified (mailbox, outbox or canvas changes, its own cursor), focus
    /// moves or the window refreshes (theme, density, keymap). Without this
    /// every animation frame elsewhere (list scroll, palette spring, toast
    /// flourish, canvas caret) rebuilt and laid out all of it, at a cost
    /// that grew with the user's label count.
    fn sidebar_element(&self) -> AnyElement {
        self.sidebar
            .clone()
            .cached(StyleRefinement::default().size_full())
            .into_any_element()
    }

    /// The panes of the content column, right of the sidebar column (which
    /// [`Self::render_body`] draws).
    fn render_panes(&self, shown: &[Pane], cx: &mut Context<Self>) -> AnyElement {
        let has = |pane: Pane| shown.contains(&pane);
        // The assistant is drawn while it slides out, too.
        let ai_frame = self.ai_slide.frame(motion::now(cx));
        let ai_split = |main: AnyElement, ai: AnyElement| {
            SplitPane::new("ai-split", &self.ai_split, FixedSide::End, main, ai)
                .fixed_selector("ai-column")
                .reveal(ai_frame)
                .into_any_element()
        };
        // Built right to left: each fixed-width pane splits off what is
        // left, and the reader (or, without it, the last pane) flexes.
        let mut rest: Option<AnyElement> = None;
        if has(Pane::AiPanel) || self.ai_slide.visible() {
            rest = Some(self.ai_panel.clone().into_any_element());
        }
        if has(Pane::Canvas)
            && let Some(canvas) = &self.canvas
        {
            rest = Some(match rest {
                Some(ai) => ai_split(canvas.clone().into_any_element(), ai),
                None => canvas.clone().into_any_element(),
            });
        }
        if has(Pane::Reader) {
            rest = Some(match rest {
                Some(ai) => ai_split(self.reader.clone().into_any_element(), ai),
                None => self.reader.clone().into_any_element(),
            });
        }
        if has(Pane::ThreadList) {
            rest = Some(match rest {
                Some(right) => SplitPane::new(
                    "list-split",
                    &self.list_split,
                    FixedSide::Start,
                    self.thread_list.clone(),
                    right,
                )
                .into_any_element(),
                None => self.thread_list.clone().into_any_element(),
            });
        }
        rest.unwrap_or_else(|| self.thread_list.clone().into_any_element())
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
        if !crate::startup::reached(crate::startup::FIRST_FRAME) {
            window.on_next_frame(|_, _| {
                crate::startup::mark(crate::startup::FIRST_FRAME);
                crate::startup::notify_first_frame();
            });
        }
        self.perf.begin_frame();
        if let Some(pane) = self.focused_pane(window, cx) {
            self.last_pane = pane;
        } else if self.focus_is_stray(window, cx) {
            // Every focus change redraws, so this catches whatever left the
            // keyboard nowhere before the next key arrives.
            cx.defer_in(window, |this, window, cx| {
                this.restore_pane_focus(window, cx)
            });
        }
        let toast_lift = if self.has_accounts(cx)
            && self.canvas_open
            && self.panes_shown(window, cx).contains(&Pane::Canvas)
        {
            crate::ui::canvas::ASK_BAR_CLEARANCE
        } else {
            space::S3
        };
        // The summary is shown once: in the assistant panel while that is
        // on screen, above the conversation otherwise.
        let ai_shown =
            self.has_accounts(cx) && self.panes_shown(window, cx).contains(&Pane::AiPanel);
        if ai_shown != self.ai_shown {
            self.ai_shown = ai_shown;
            cx.defer(move |cx| {
                crate::ui::ai_panel::summary::Summaries::global(cx).update(cx, |summaries, cx| {
                    summaries.set_shown_in_panel(ai_shown, cx)
                });
            });
        }
        let theme = Theme::get(cx).clone();
        let shown = if self.has_accounts(cx) {
            self.panes_shown(window, cx)
        } else {
            Vec::new()
        };
        self.update_motion(&shown, window, cx);
        // The status bar shows the line of a confirmation unless a dialog's
        // scrim covers it; then the line floats with the errors.
        let sheet = crate::ui::contact_sheet::layer(window, cx);
        let bar_present = self.overlay.is_none() && sheet.is_none();
        self.toasts
            .update(cx, |toasts, _| toasts.set_bar_present(bar_present));
        // Floating toasts sit at the bottom left of the content, clear of
        // the sidebar column.
        let toast_left = if shown.contains(&Pane::Sidebar) {
            self.sidebar_split.read(cx).size() + space::S3
        } else {
            space::S3
        };
        let body = self.render_body(&shown, window, cx);
        // Paint only: the mail under it can be used at once.
        let leaving = self.onboarding.read(cx).is_leaving(cx).then(|| {
            self.onboarding
                .update(cx, |onboarding, cx| onboarding.render_leaving(window, cx))
        });
        // The show / hide sidebar button, pinned beside the traffic lights
        // over whatever pane tops the window there (drawn after the panes,
        // so it is above them).
        let sidebar_toggle = self
            .has_accounts(cx)
            .then(|| crate::ui::chrome::sidebar_toggle(cx));
        shortcut_hints::set_covered(window, self.overlay.is_some(), cx);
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
                window,
                cx,
            )
        });
        div()
            .id("rumomail-shell")
            .key_context(context::ROOT)
            .track_focus(&self.focus_handle)
            // A click on the chrome (toolbar, status bar, the space by the
            // traffic lights, a divider) must not take the keyboard away
            // from the pane that has it: GPUI focuses the innermost
            // focusable element under a mouse-down, which outside the
            // panes is this root, where no mail shortcut applies. A pane
            // under the pointer has already taken focus by then (its own
            // mouse-down runs first), so this only stops the root.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_mouse_down(MouseButton::Right, |_, window, _| window.prevent_default())
            // Hold ⌘: every button shows its shortcut.
            .map(shortcut_hints::listen)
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
            .on_action(cx.listener(|this, _: &km::ToggleQuickPrompt, window, cx| {
                crate::ui::quick_prompt::toggle(this, window, cx);
            }))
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
                if crate::integration::ui::backend(cx).is_some_and(|b| b.add_demo_accounts()) {
                    return;
                }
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
            .on_action(cx.listener(|this, _: &km::EditDraft, window, cx| {
                this.edit_draft(window, cx);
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
            .on_action(cx.listener(|this, _: &km::NextConversation, _, cx| {
                this.thread_list
                    .update(cx, |list, cx| list.step_conversation(1, cx));
            }))
            .on_action(cx.listener(|this, _: &km::PrevConversation, _, cx| {
                this.thread_list
                    .update(cx, |list, cx| list.step_conversation(-1, cx));
            }))
            .on_action(cx.listener(|this, _: &km::ToggleAiPanel, window, cx| {
                this.toggle_ai_panel(window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::CloseAiPanel, window, cx| {
                this.close_ai_panel(window, cx);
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
            // ---- the canvas (round 4) ----
            .on_action(cx.listener(|this, _: &km::GoToCanvas, window, cx| {
                this.open_canvas(true, window, cx);
            }))
            // From the palette while another pane has the keyboard (the
            // canvas handles these itself while it has it).
            .on_action(cx.listener(|this, _: &km::CanvasRegenerate, window, cx| {
                this.open_canvas(false, window, cx);
                if let Some(canvas) = this.canvas.clone() {
                    canvas.update(cx, |canvas, cx| canvas.regenerate(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &km::CanvasNewPage, window, cx| {
                this.open_canvas(false, window, cx);
                if let Some(canvas) = this.canvas.clone() {
                    canvas.update(cx, |canvas, cx| canvas.new_page(cx));
                }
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
            // The label and move pickers belong to the list and the reader,
            // which handle these before the shell when they have focus.
            .on_action(cx.listener(|this, _: &km::ApplyLabel, window, cx| {
                this.redirect_to_list(Box::new(km::ApplyLabel), window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::MoveTo, window, cx| {
                this.redirect_to_list(Box::new(km::MoveTo), window, cx);
            }))
            // "Select day" acts on the list's cursor row, whichever pane
            // had focus (the reader, after the palette).
            .on_action(cx.listener(|this, _: &km::SelectDay, window, cx| {
                if this.focused_pane(window, cx) != Some(Pane::ThreadList)
                    && this.has_accounts(cx)
                    && this.overlay.is_none()
                {
                    this.focus_pane(Pane::ThreadList, window, cx);
                    window.dispatch_action(Box::new(km::SelectDay), cx);
                }
            }))
            .on_action(cx.listener(|this, _: &km::AiSearch, window, cx| {
                crate::ui::search::open_ai_search(this, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::GoToLabel, window, cx| {
                crate::ui::command_palette::open_label_picker(this, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::ManageLabels, window, cx| {
                this.open_settings_page(SettingsPage::Labels, window, cx);
            }))
            // Each of these lands on its own field, ready to type.
            .on_action(cx.listener(|this, _: &km::NewLabel, window, cx| {
                this.open_settings_at(
                    SettingsPage::Labels,
                    None,
                    SettingsRow::NewLabel,
                    true,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &km::MoveToChannel, window, cx| {
                this.redirect_to_list(Box::new(km::MoveToChannel), window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::ConnectAssistant, window, cx| {
                this.open_assistant_setup(window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::NewChannel, window, cx| {
                let purpose = if AppState::get(cx).config.channels.enabled {
                    Purpose::New
                } else {
                    Purpose::SetUp
                };
                this.open_channel_dialog(purpose, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::ManageSharedLabels, window, cx| {
                this.open_settings_at(
                    SettingsPage::Labels,
                    None,
                    SettingsRow::NewSharedLabel,
                    false,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &km::NewSharedLabel, window, cx| {
                this.open_settings_at(
                    SettingsPage::Labels,
                    None,
                    SettingsRow::NewSharedLabel,
                    true,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &km::EditAccountTag, window, cx| {
                // The account in view (else the one mail is written from).
                let account = this.mailbox.read(cx).default_account().map(|a| a.id);
                match account {
                    Some(id) => this.open_settings_at(
                        SettingsPage::Accounts,
                        Some(SettingsRow::Account(id)),
                        SettingsRow::AccountAlias(id),
                        true,
                        window,
                        cx,
                    ),
                    None => this.open_settings_page(SettingsPage::Accounts, window, cx),
                }
            }))
            .on_action(cx.listener(|this, _: &km::SyncSettings, window, cx| {
                this.open_settings_page(SettingsPage::Sync, window, cx);
            }))
            .on_action(cx.listener(|this, _: &km::OpenMcpSettings, window, cx| {
                this.open_settings_page(SettingsPage::Agents, window, cx);
            }))
            .on_action(cx.listener(|_, _: &km::CopyMcpToken, _, cx| {
                crate::integration::ui::copy_mcp_secret(false, cx);
            }))
            .on_action(cx.listener(|_, _: &km::CopyMcpConfig, _, cx| {
                crate::integration::ui::copy_mcp_secret(true, cx);
            }))
            .on_action(
                cx.listener(|this, _: &km::OpenNotificationSettings, window, cx| {
                    this.open_settings_page(SettingsPage::Notifications, window, cx);
                }),
            )
            .on_action(cx.listener(|_, _: &km::ToggleQuietHours, _, cx| {
                crate::integration::ui::toggle_quiet_hours(cx);
            }))
            .on_action(cx.listener(|_, _: &km::CopyLastCode, _, cx| {
                crate::integration::ui::copy_last_code(cx);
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
            // ---- the conversation in the reader, from any pane ----
            // The reader handles these itself while it has the keyboard;
            // from the list or the sidebar (where the palette leaves the
            // keyboard) they arrive here.
            .on_action(cx.listener(|this, _: &km::Unsubscribe, window, cx| {
                this.reader_dialog(window, cx, |reader, window, cx| {
                    reader.confirm_unsubscribe(window, cx);
                });
            }))
            // `B` from the list: the sender of each checked conversation,
            // else of the one under the cursor; `z` undoes it.
            .on_action(cx.listener(|this, _: &km::BlockSender, _, cx| {
                let targets = this.mailbox.read(cx).action_targets();
                crate::ui::block::block_senders_of(&this.mailbox, targets, cx);
            }))
            .on_action(cx.listener(|this, _: &km::ToggleVip, _, cx| {
                this.toggle_vip(cx);
            }))
            .on_action(cx.listener(|this, _: &km::ContactDetails, window, cx| {
                this.contact_details(window, cx);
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
            .on_action(cx.listener(|this, _: &km::CycleColorTheme, _, cx| {
                this.cycle_color_theme(cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            // No window fill: the sidebar and chrome are glass over the
            // blurred window, and every pane paints its own surface.
            .text_color(theme.text)
            .font_family(theme.font_ui.clone())
            .text_size(text::BASE)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(body)
                    .children(sidebar_toggle),
            )
            .children(leaving)
            .child(self.announcer.clone())
            .children(overlay)
            // The contact sheet: above any overlay (it opens from the
            // composer's To field), below the toasts.
            .children(sheet)
            // Floating toasts (errors; a confirmation while a dialog covers
            // the status bar) above everything, at the bottom left of the
            // content just above the status bar; over the Canvas, above its
            // floating ask bar.
            .child(
                deferred(
                    div()
                        .absolute()
                        .left(toast_left)
                        .bottom(theme.statusbar_height + toast_lift)
                        .debug_selector(|| "toast-layer".to_owned())
                        .child(self.toasts.clone()),
                )
                .priority(2),
            )
            .when(self.perf_visible, |el| el.child(self.perf.overlay(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTHS: PaneWidths = PaneWidths {
        sidebar: 220.,
        list: 380.,
        ai: 320.,
    };

    #[test]
    fn a_wide_window_shows_every_pane() {
        use Pane::*;
        for focus in [Sidebar, ThreadList, Reader] {
            assert_eq!(
                visible_panes(1280., focus, false, WIDTHS),
                [Sidebar, ThreadList, Reader]
            );
            assert_eq!(
                visible_panes(1280., focus, true, WIDTHS),
                [Sidebar, ThreadList, Reader, AiPanel]
            );
        }
        // The assistant is only a pane while it is open.
        assert!(!visible_panes(4000., AiPanel, false, WIDTHS).contains(&AiPanel));
    }

    #[test]
    fn a_narrow_window_keeps_the_focused_pane_and_its_companions() {
        use Pane::*;
        // Two panes: reading keeps list + reader, navigating sidebar + list.
        assert_eq!(
            visible_panes(800., ThreadList, false, WIDTHS),
            [ThreadList, Reader]
        );
        assert_eq!(
            visible_panes(800., Reader, false, WIDTHS),
            [ThreadList, Reader]
        );
        assert_eq!(
            visible_panes(800., Sidebar, false, WIDTHS),
            [Sidebar, ThreadList]
        );
        // The assistant comes with the reader and pushes the sidebar out.
        assert_eq!(
            visible_panes(1100., AiPanel, true, WIDTHS),
            [ThreadList, Reader, AiPanel]
        );
        assert_eq!(
            visible_panes(1100., ThreadList, true, WIDTHS),
            [Sidebar, ThreadList, Reader]
        );
        // The minimum window: one or two panes, never a squeezed reader.
        let (min, _) = crate::app::MIN_WINDOW;
        for focus in [Sidebar, ThreadList, Reader, AiPanel] {
            let shown = visible_panes(min, focus, true, WIDTHS);
            assert!(
                shown.contains(&focus),
                "{focus:?} has focus, so it is shown"
            );
            let fixed: f32 = shown
                .iter()
                .map(|pane| match pane {
                    Sidebar => WIDTHS.sidebar,
                    ThreadList => WIDTHS.list,
                    AiPanel => WIDTHS.ai,
                    Reader | Canvas => 0.,
                })
                .sum();
            if shown.contains(&Reader) {
                assert!(min - fixed >= READER_MIN_WIDTH, "{focus:?}: {shown:?}");
            }
        }
        assert_eq!(visible_panes(min, Reader, false, WIDTHS), [Reader]);
        // Whatever the size, something is shown.
        assert_eq!(visible_panes(10., Sidebar, false, WIDTHS), [Sidebar]);
    }

    /// Round 4: the canvas stands where the list and the reader were, keeps
    /// the sidebar and the assistant, and a hidden sidebar (A8) comes back
    /// only while it has the keyboard.
    #[test]
    fn the_canvas_replaces_the_list_and_the_reader() {
        use Pane::*;
        let canvas = Layout {
            canvas: true,
            sidebar_hidden: false,
        };
        assert_eq!(
            layout_panes(1600., Canvas, true, WIDTHS, canvas),
            [Sidebar, Canvas, AiPanel]
        );
        // Focus on the list or the reader means the canvas while it is open.
        assert_eq!(
            layout_panes(1600., ThreadList, false, WIDTHS, canvas),
            [Sidebar, Canvas]
        );
        // Narrow: the canvas keeps the room.
        let (min, _) = crate::app::MIN_WINDOW;
        assert_eq!(
            layout_panes(min, Canvas, false, WIDTHS, canvas)[..1],
            [Canvas]
        );
        // Closed: a stale canvas focus means the list.
        assert!(
            layout_panes(1600., Canvas, false, WIDTHS, Layout::default()).contains(&ThreadList)
        );
        // A8: a hidden sidebar.
        let hidden = Layout {
            canvas: false,
            sidebar_hidden: true,
        };
        assert_eq!(
            layout_panes(1600., ThreadList, false, WIDTHS, hidden),
            [ThreadList, Reader]
        );
        assert_eq!(
            layout_panes(1600., Sidebar, false, WIDTHS, hidden)[0],
            Sidebar,
            "shown while it has the keyboard"
        );
        // Tab never lands on the canvas from the cycle; shift-tab leaves it.
        assert_eq!(Canvas.next(), Sidebar);
        assert_eq!(Canvas.prev(), Sidebar);
    }
}
