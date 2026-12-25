//! **(Round 4)** The Canvas: RumoMail's signature surface. Owner:
//! **canvas-ui** (`crates/rumomail-app/src/ui/canvas/**`). Contract:
//! `docs/CANVAS.md`, "Build contract", section 6 (UI interaction model),
//! and the engine API `rumomail_canvas::Canvas`.
//!
//! A canvas is a block document: a day's briefing (`brief-YYYY-MM-DD`) or
//! a page. This module draws it natively (typography, cards, timelines,
//! sender stacks, live thread embeds, charts, callouts, the "actions taken"
//! log with one-key undo, the agent's streaming status), lets the user edit
//! it like a markdown-ish block editor (typing shortcuts, slash menu,
//! keyboard and drag reorder, selection, copy and paste, undo) and ask the
//! agent in place.
//!
//! ## Pieces
//!
//! | File | What |
//! |---|---|
//! | `mod.rs` | [`CanvasHub`] (the one consumer of the engine's events), [`install`], [`CanvasView`] (state, keys, loading), the sidebar entry |
//! | `model.rs` | pure logic: days, numbering, typing shortcuts, inline markdown, inverse ops, slash items, splices |
//! | `inline.rs` | drawing inline spans; spans ↔ the rich text field |
//! | `blocks.rs` | the renderers of every block type, the header, the empty states |
//! | `senders.rs` | sender groups: the card, and quick actions on its rows (hover buttons, keys, right-click menu, snooze / unsubscribe dialogs, rows leaving) |
//! | `charts.rs` | sparklines, bar and line charts (painted paths) |
//! | `editor.rs` | edit mode: the block's text field, enter / backspace / arrows / tab, typing shortcuts |
//! | `menu.rs` | the slash menu and the conversation picker |
//! | `demo.rs` | a seeded [`rumomail_canvas::fake::FakeCanvas`] for `--demo` and the preview |
//! | `../../../examples/canvas_preview.rs` | render the canvas to a PNG on the demo mailbox and the fake engine (feature `screenshot`; `--dark`, `--empty`, `--keys`, `--size`) |
//!
//! ## Rules this module keeps
//!
//! * The engine is reached only through [`CanvasGlobal`] / [`CanvasHub`],
//!   every call on `cx.background_spawn`; results are applied with a
//!   generation guard. The view keeps the last `CanvasDoc` it read, applies
//!   the user's own edits to it at once (`doc::apply_ops`, the engine's own
//!   rules) and re-reads on `DocChanged`.
//! * Blocks are drawn with the component kit, never as HTML; links open only
//!   on click and only `http`, `https` and `mailto` (`blocks::is_safe_url`
//!   and the reader's `is_safe_link`).
//! * Keys: the navigation element sets `MailNav` and, inside it, `Canvas`
//!   (`keymap::context::CANVAS`), and it is a **sibling** of the block list:
//!   a block being edited is a text field inside the list, never inside a
//!   `MailNav` element, so letters typed into it are text. Actions bubble to
//!   the view's root, which handles them for both modes.
//! * The document is a virtualised `gpui::list`: only visible blocks are
//!   laid out; a changed document splices only the changed region
//!   (`model::splice_for`).
//! * No approval prompts anywhere (user decision): the empty state lists the
//!   five `GUARDRAIL_SUMMARIES`, the actions-taken block offers undo, and a
//!   command the agent ran shows what it ran and printed (`enter`).
//! * Motion (the motion owner's kit, `ui/components/motion`): blocks the
//!   agent writes rise in one after another and a band of light crosses
//!   each once; the ask bar is glass and glows while the agent writes; the
//!   slash menu opens with a sweep. Frames are requested only while
//!   something moves (idle CPU ~0); Reduce Motion stills all of it, Reduce
//!   Transparency drops the sheen and glow; `RUMOMAIL_MOTION_SCALE` slows it.
//!
//! ## For the integrator
//!
//! * [`install`] (or [`demo::install_demo`] for `--demo`) at startup.
//! * Create one [`CanvasView`] with [`CanvasView::new`]; show it as
//!   `Pane::Canvas` (it replaces the list and the reader). On `GoToCanvas`
//!   call [`CanvasView::show_today`] and focus [`Focusable::focus_handle`];
//!   [`CanvasView::contains_focus`] tells whether the keyboard is in it.
//! * Subscribe to [`CanvasViewEvent`]: `OpenThread` (show the reader on it),
//!   `ThreadCommand` (show it, then dispatch the action there: reply,
//!   label, snooze, mute …), `OpenContact`, `Back` (escape with nothing
//!   left to close).
//! * The sidebar row: [`sidebar_entry`] + [`sidebar_icon`].
//! * Palette `CanvasRegenerate` / `CanvasNewPage` while another pane has the
//!   keyboard: [`CanvasView::regenerate`] / [`CanvasView::new_page`].

mod blocks;
pub use blocks::{ASK_BAR_CLEARANCE, COLUMN_WIDTH, GUTTER};
mod charts;
pub mod demo;
pub mod digest;
mod editor;
pub mod inline;
mod menu;
pub mod model;
mod senders;
pub use senders::RowAction;

use crate::keymap::{self as km, context};
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::Theme;
use crate::ui::components::toast::{self, Toast};
use crate::ui::text_input::TextInput;
use gpui::{
    Action, App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, FocusHandle,
    Focusable, Global, KeyDownEvent, ListAlignment, ListState, Render, SharedString, Subscription,
    Task, Window, div, prelude::*, px,
};
use model::Target;
use rumomail_canvas::actions::{ActionId, ActionKindTag, StoredAction};
use rumomail_canvas::blocks::{AgentState, Block};
use rumomail_canvas::doc::{Author, BlockId, BlockNode, DocKind, Position, apply_ops};
use rumomail_canvas::engine::{DocSummary, RunInfo};
use rumomail_canvas::{Canvas, CanvasDoc, CanvasEvent, CanvasOp, DocId, LocalDay, RunId, RunKind};
use rumomail_core::mutation::MailAction;
use rumomail_core::{ThreadKey, ThreadSummary, Timestamp};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

// ---------------------------------------------------------------------------
// The engine as globals
// ---------------------------------------------------------------------------

/// The engine, as a GPUI global.
#[derive(Clone)]
pub struct CanvasGlobal(pub Arc<dyn Canvas>);

impl Global for CanvasGlobal {}

struct HubGlobal(Entity<CanvasHub>);
impl Global for HubGlobal {}

/// Install the engine (integrator, at startup) and start the one task that
/// reads its events ([`CanvasHub`]). Installing again replaces both.
pub fn install(canvas: Arc<dyn Canvas>, cx: &mut App) {
    cx.set_global(CanvasGlobal(canvas.clone()));
    let hub = cx.new(|cx| CanvasHub::new(canvas, cx));
    cx.set_global(HubGlobal(hub));
}

/// The engine is on its way (it opens after the window). Its row has its
/// place in the sidebar from the first frame, so nothing moves under the
/// pointer when it arrives.
pub fn expect(cx: &mut App) {
    cx.set_global(CanvasExpected);
}

struct CanvasExpected;
impl Global for CanvasExpected {}

/// The engine, if installed.
pub fn canvas(cx: &App) -> Option<Arc<dyn Canvas>> {
    cx.try_global::<CanvasGlobal>().map(|g| g.0.clone())
}

/// The event hub, if the engine is installed.
pub fn hub(cx: &App) -> Option<Entity<CanvasHub>> {
    cx.try_global::<HubGlobal>().map(|g| g.0.clone())
}

/// The single reader of `Canvas::subscribe` (its channel hands each event
/// to one receiver only). Re-emits every event to any number of GPUI
/// subscribers and keeps what the sidebar row needs.
pub struct CanvasHub {
    canvas: Arc<dyn Canvas>,
    badge: Option<String>,
    /// A badge recount is running; `badge_stale` asks for another after it.
    counting: bool,
    badge_stale: bool,
    _mail: Option<Subscription>,
    unavailable: Option<String>,
    enabled: bool,
    running: usize,
    _pump: Task<()>,
}

impl EventEmitter<CanvasEvent> for CanvasHub {}

impl CanvasHub {
    fn new(canvas: Arc<dyn Canvas>, cx: &mut Context<Self>) -> Self {
        let events = canvas.subscribe();
        let pump = cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                let alive = this.update(cx, |hub, cx| {
                    hub.apply(&event);
                    if matches!(event, CanvasEvent::BadgeChanged { .. }) {
                        hub.recount_badge(cx);
                    }
                    cx.emit(event);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        // The configuration and today's badge, read once off the UI thread.
        let engine = canvas.clone();
        cx.spawn(async move |this, cx| {
            let (enabled, badge) = cx
                .background_spawn(async move {
                    let enabled = engine.config().enabled;
                    let today = DocId::briefing(model::today());
                    let badge = engine
                        .doc(&today)
                        .ok()
                        .flatten()
                        .and_then(|doc| derived_badge(&doc));
                    (enabled, badge)
                })
                .await;
            this.update(cx, |hub, cx| {
                hub.enabled = enabled;
                if hub.badge.is_none() {
                    hub.badge = badge;
                }
                hub.recount_badge(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        // Mail read, archived, deleted or snoozed elsewhere in the app no
        // longer needs the user: recount when conversations change.
        let mailbox = cx
            .try_global::<AppState>()
            .map(|state| state.mailbox.clone());
        let mail = mailbox.map(|mailbox| {
            cx.subscribe(&mailbox, |hub: &mut CanvasHub, _, event, cx| {
                if matches!(event, MailboxEvent::ThreadsChanged(_)) {
                    hub.recount_badge(cx);
                }
            })
        });
        Self {
            canvas,
            badge: None,
            counting: false,
            badge_stale: false,
            _mail: mail,
            unavailable: None,
            enabled: true,
            running: 0,
            _pump: pump,
        }
    }

    fn apply(&mut self, event: &CanvasEvent) {
        match event {
            CanvasEvent::BadgeChanged { badge } => self.badge = badge.clone(),
            CanvasEvent::AgentUnavailable { message } => self.unavailable = Some(message.clone()),
            CanvasEvent::RunChanged { state, .. } => match state {
                rumomail_canvas::RunState::Running | rumomail_canvas::RunState::Queued => {
                    self.running += 1;
                    self.unavailable = None;
                }
                _ => self.running = self.running.saturating_sub(1),
            },
            _ => {}
        }
    }

    pub fn canvas(&self) -> Arc<dyn Canvas> {
        self.canvas.clone()
    }
    /// "3 need you", for the sidebar row.
    pub fn badge(&self) -> Option<&str> {
        self.badge.as_deref()
    }
    /// Why the agent cannot run (Roder missing or signed out).
    pub fn unavailable(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }
    /// Whether Canvas is switched on (`[canvas] enabled`).
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    /// Whether an agent run is going on.
    pub fn is_running(&self) -> bool {
        self.running > 0
    }
    /// Count again what still needs the user in today's briefing: its
    /// open to-dos, plus the conversations it asked a reply for that are
    /// still unread in the Inbox. One that was read, replied to, archived,
    /// deleted or snoozed since no longer counts. Runs off the UI thread;
    /// calls while one runs are folded into one more pass.
    pub fn recount_badge(&mut self, cx: &mut Context<Self>) {
        if self.counting {
            self.badge_stale = true;
            return;
        }
        let Some(state) = cx.try_global::<AppState>() else {
            return;
        };
        let store = state.store.clone();
        let accounts: Vec<(rumomail_core::AccountId, String)> = state
            .mailbox
            .read(cx)
            .accounts()
            .iter()
            .map(|account| (account.id, account.email.clone()))
            .collect();
        let engine = self.canvas.clone();
        self.counting = true;
        self.badge_stale = false;
        cx.spawn(async move |this, cx| {
            let count = cx
                .background_spawn(async move {
                    let today = DocId::briefing(model::today());
                    let doc = engine.doc(&today).ok().flatten()?;
                    if !matches!(doc.kind, DocKind::Briefing { .. }) {
                        return None;
                    }
                    let items = rumomail_canvas::briefing::needs_you_items(&doc);
                    Some(still_needs_you(&items, &accounts, store.as_ref()))
                })
                .await;
            this.update(cx, |hub, cx| {
                hub.counting = false;
                if let Some(count) = count {
                    let badge = model::badge_text(count);
                    if hub.badge != badge {
                        hub.badge = badge;
                        cx.notify();
                    }
                }
                if hub.badge_stale {
                    hub.recount_badge(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Set the badge (a view that derived it from today's briefing).
    fn set_derived_badge(&mut self, badge: Option<String>, cx: &mut Context<Self>) {
        if self.badge != badge {
            self.badge = badge;
            cx.notify();
        }
    }
}

/// What "need you" counts when the engine has not said: the same rule as
/// the engine's own badge ([`rumomail_canvas::briefing::needs_you`]), so the
/// two never disagree: the conversations the briefing's "Needs you" section
/// offers a reply for, each once, plus its open to-dos, and nothing an
/// ask-in-place answer added.
pub fn derived_badge(doc: &CanvasDoc) -> Option<String> {
    model::badge_text(rumomail_canvas::briefing::needs_you(doc))
}

/// How many of `items` still need the user, by the mail as it is now: open
/// to-dos, plus each conversation that is still unread in the Inbox (and
/// not snoozed). One missing from the cache (deleted for good) no longer
/// counts; one whose account is not here is counted, as it cannot be
/// checked.
pub fn still_needs_you(
    items: &rumomail_canvas::briefing::NeedsYou,
    accounts: &[(rumomail_core::AccountId, String)],
    store: &dyn rumomail_core::store::MailStore,
) -> usize {
    let mut unknown = 0;
    let keys: Vec<ThreadKey> = items
        .threads
        .iter()
        .filter_map(|mail| {
            let key = model::thread_key_in(
                mail,
                accounts.iter().map(|(id, email)| (*id, email.as_str())),
            );
            if key.is_none() {
                unknown += 1;
            }
            key
        })
        .collect();
    let open = if keys.is_empty() {
        0
    } else {
        match store.get_thread_summaries(&keys) {
            Ok(summaries) => summaries
                .iter()
                .filter(|summary| {
                    summary.unread
                        && summary
                            .label_ids
                            .iter()
                            .any(|label| label.as_str() == rumomail_core::system_labels::INBOX)
                        && summary.local.snoozed_until.is_none()
                })
                .count(),
            // The cache could not answer: keep the page's own count.
            Err(_) => keys.len(),
        }
    };
    items.todos + unknown + open
}

// ---------------------------------------------------------------------------
// The sidebar row (rendered by the sidebar's owner)
// ---------------------------------------------------------------------------

/// What the sidebar's "Canvas" row shows. `None` when Canvas is not
/// installed or is switched off (the row is hidden).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarEntry {
    pub title: SharedString,
    /// "3 need you".
    pub badge: Option<SharedString>,
    /// The agent is writing: the icon glows.
    pub running: bool,
    /// The go-to key, for the tooltip ("g b").
    pub key: SharedString,
}

pub fn sidebar_entry(cx: &App) -> Option<SidebarEntry> {
    let hub = hub(cx);
    let hub = hub.as_ref().map(|hub| hub.read(cx));
    let enabled = match hub {
        Some(hub) => hub.enabled(),
        None => cx.has_global::<CanvasExpected>() && AppState::get(cx).config.canvas.enabled,
    };
    enabled.then(|| SidebarEntry {
        title: "Canvas".into(),
        badge: hub
            .and_then(CanvasHub::badge)
            .map(|b| SharedString::from(b.to_owned())),
        running: hub.is_some_and(CanvasHub::is_running),
        key: km::display_keys_for("rumomail::GoToCanvas")
            .unwrap_or_else(|| km::display_keys("g b"))
            .into(),
    })
}

/// The row's leading glyph: the canvas mark on a small accent gradient tile
/// (the one place the sidebar is allowed a colour of its own).
pub fn sidebar_icon(current: bool, cx: &App) -> gpui::AnyElement {
    blocks::canvas_mark(px(18.), current, cx)
}

// ---------------------------------------------------------------------------
// The view
// ---------------------------------------------------------------------------

/// What the canvas asks the rest of the app to do.
pub enum CanvasViewEvent {
    /// Show this conversation in the reader.
    OpenThread(ThreadKey),
    /// Show this conversation and run `action` there (reply, label,
    /// snooze, mute …: the commands that need the reader or a picker).
    ThreadCommand {
        thread: ThreadKey,
        action: Box<dyn Action>,
    },
    /// Open the Contact view for this address.
    OpenContact(String),
    /// `escape` with nothing left to close in the canvas.
    Back,
}

impl EventEmitter<CanvasViewEvent> for CanvasView {}

/// An edit the user made, for `cmd-z` / redo.
#[derive(Clone, Debug)]
struct UndoEntry {
    doc: DocId,
    undo: Vec<CanvasOp>,
    redo: Vec<CanvasOp>,
}

/// Selection of whole blocks (shift-arrows, shift-click).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    anchor: usize,
}

/// The canvas pane.
pub struct CanvasView {
    /// The navigation element (`MailNav` › `Canvas`).
    focus: FocusHandle,
    canvas: Option<Arc<dyn Canvas>>,
    mailbox: Entity<Mailbox>,
    target: Target,
    today: LocalDay,
    doc: Option<CanvasDoc>,
    /// The engine said the document does not exist (a day without one).
    missing: bool,
    loading: bool,
    error: Option<String>,
    generation: u64,
    list: ListState,
    /// Block under the keyboard cursor.
    cursor: usize,
    /// Entry inside an "actions taken" block, or row of a sender group
    /// (`j`/`k` step through them).
    sub_cursor: usize,
    /// Sender groups: hover, rows leaving, their menu and dialogs.
    senders: senders::SenderState,
    selection: Option<Selection>,
    editing: Option<editor::Editing>,
    menu: Option<menu::Menu>,
    undo: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
    live: HashMap<ThreadKey, ThreadSummary>,
    actions: HashMap<ActionId, StoredAction>,
    runs: Vec<RunInfo>,
    progress: HashMap<RunId, String>,
    days: Vec<DocSummary>,
    /// Blocks that arrived while the canvas was open, with the moment
    /// each starts to fade in (staggered within a batch).
    arrived: HashMap<BlockId, Instant>,
    /// "Actions taken" entries whose command and output are shown.
    expanded_actions: std::collections::HashSet<ActionId>,
    /// Block to start editing once the document holds it.
    pending_edit: Option<(BlockId, editor::Caret)>,
    /// The pane's width as last laid out (0 before the first frame): the
    /// header sizes its day strip by it, not by the window, which also
    /// holds the sidebar and maybe the assistant.
    pane_width: std::rc::Rc<std::cell::Cell<f32>>,
    /// A block to put the cursor on once the document holds it (a
    /// question asked from Home, [`CanvasView::ask`]).
    reveal: Option<BlockId>,
    _subscriptions: Vec<Subscription>,
    _load: Option<Task<()>>,
}

impl Focusable for CanvasView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// How far `space` / `shift-space` move the block cursor.
const PAGE_BLOCKS: usize = 8;
/// Threads refreshed live per document.
const LIVE_THREADS: usize = 200;
/// Overdraw of the block list (pixels laid out beyond the viewport).
const OVERDRAW: f32 = 600.;

impl CanvasView {
    /// The canvas on today's briefing.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_target(None, window, cx)
    }

    /// The canvas on `day`'s briefing (today when `None`).
    pub fn with_target(
        day: Option<LocalDay>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let today = model::today();
        let mailbox = AppState::mailbox(cx);
        let mut subscriptions = vec![cx.subscribe(&mailbox, |this, _, event, cx| {
            if let MailboxEvent::ThreadsChanged(_) | MailboxEvent::AccountsChanged = event {
                this.refresh_live(cx);
            }
        })];
        if let Some(hub) = hub(cx) {
            subscriptions.push(cx.subscribe(&hub, |this, _, event: &CanvasEvent, cx| {
                this.on_engine_event(event, cx);
            }));
        }
        let mut view = Self {
            focus: cx.focus_handle(),
            canvas: canvas(cx),
            mailbox,
            target: Target::Day(day.unwrap_or(today)),
            today,
            doc: None,
            missing: false,
            loading: false,
            error: None,
            generation: 0,
            list: ListState::new(0, ListAlignment::Top, px(OVERDRAW)),
            cursor: 0,
            sub_cursor: 0,
            senders: Default::default(),
            selection: None,
            editing: None,
            menu: None,
            undo: Vec::new(),
            redo: Vec::new(),
            live: HashMap::new(),
            actions: HashMap::new(),
            runs: Vec::new(),
            progress: HashMap::new(),
            days: Vec::new(),
            arrived: HashMap::new(),
            expanded_actions: Default::default(),
            pending_edit: None,
            pane_width: Default::default(),
            reveal: None,
            _subscriptions: subscriptions,
            _load: None,
        };
        view.load(true, cx);
        view.reload_days(cx);
        view
    }

    // ---- what the integrator and tests read ----

    /// The day shown (`None` = a page).
    pub fn day(&self) -> Option<LocalDay> {
        match &self.target {
            Target::Day(day) => Some(*day),
            Target::Page(_) => None,
        }
    }
    /// The document on screen, as last read.
    pub fn doc(&self) -> Option<&CanvasDoc> {
        self.doc.as_ref()
    }
    /// Index of the block under the cursor.
    pub fn cursor(&self) -> usize {
        self.cursor
    }
    /// The block under the cursor.
    pub fn cursor_block(&self) -> Option<&BlockNode> {
        self.doc.as_ref()?.blocks.get(self.cursor)
    }
    /// Indices of the selected blocks (the cursor alone when nothing is
    /// selected).
    pub fn selected_range(&self) -> std::ops::Range<usize> {
        let len = self.block_count();
        if len == 0 {
            return 0..0;
        }
        match self.selection {
            Some(Selection { anchor }) => {
                let a = anchor.min(len - 1);
                a.min(self.cursor)..a.max(self.cursor) + 1
            }
            None => self.cursor..self.cursor + 1,
        }
    }
    /// The block being edited, if any.
    pub fn editing_block(&self) -> Option<&BlockId> {
        self.editing.as_ref().map(|e| &e.id)
    }
    /// The text field of the block being edited.
    pub fn editor_input(&self) -> Option<Entity<TextInput>> {
        self.editing.as_ref().map(|e| e.input.clone())
    }
    /// Whether the slash menu (or the conversation picker) is open.
    pub fn menu_open(&self) -> bool {
        self.menu.is_some()
    }
    /// Whether the keyboard is anywhere in the canvas (navigation, a block's
    /// text field, the menu).
    pub fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx)
            || self
                .editing
                .as_ref()
                .is_some_and(|e| e.input.focus_handle(cx).contains_focused(window, cx))
            || self
                .menu
                .as_ref()
                .is_some_and(|m| m.input.focus_handle(cx).contains_focused(window, cx))
    }
    /// Live state of a referenced conversation (tests).
    pub fn live_thread(&self, key: &ThreadKey) -> Option<&ThreadSummary> {
        self.live.get(key)
    }

    fn block_count(&self) -> usize {
        self.doc.as_ref().map_or(0, |d| d.blocks.len())
    }

    fn doc_id(&self) -> DocId {
        match &self.target {
            Target::Day(day) => DocId::briefing(*day),
            Target::Page(id) => id.clone(),
        }
    }

    // ---- what the integrator calls ----

    /// Show today's briefing (`g b`) and record that the user looked.
    pub fn show_today(&mut self, cx: &mut Context<Self>) {
        self.today = model::today();
        self.go_to(Target::Day(self.today), cx);
        if let Some(canvas) = self.canvas.clone() {
            cx.background_spawn(async move {
                if let Err(error) = canvas.mark_seen(Timestamp::now()) {
                    tracing::debug!(%error, "canvas: mark_seen");
                }
            })
            .detach();
        }
    }

    /// Show `day`'s briefing.
    pub fn show_day(&mut self, day: LocalDay, cx: &mut Context<Self>) {
        self.go_to(Target::Day(day), cx);
    }

    /// Show a page.
    pub fn show_doc(&mut self, id: DocId, cx: &mut Context<Self>) {
        let target = match id.as_str().strip_prefix("brief-").and_then(LocalDay::parse) {
            Some(day) => Target::Day(day),
            None => Target::Page(id),
        };
        self.go_to(target, cx);
    }

    fn go_to(&mut self, target: Target, cx: &mut Context<Self>) {
        if self.target == target && self.doc.is_some() {
            cx.notify();
            return;
        }
        self.commit_edit(cx);
        self.menu = None;
        self.target = target;
        self.doc = None;
        self.missing = false;
        self.cursor = 0;
        self.sub_cursor = 0;
        self.selection = None;
        self.live.clear();
        self.actions.clear();
        self.runs.clear();
        self.arrived.clear();
        self.list.reset(0);
        self.load(true, cx);
        cx.notify();
    }

    /// Ask the agent `prompt` at the end of today's briefing, as the ask
    /// bar does, and bring the question (and the answer that streams in
    /// under it) into view. Home's Ask field hands its question over here.
    pub fn ask(&mut self, prompt: String, cx: &mut Context<Self>) {
        let prompt = prompt.trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        let Some(canvas) = self.canvas.clone() else {
            return self.not_installed(cx);
        };
        self.commit_edit(cx);
        let id = BlockId::mint();
        self.reveal = Some(id.clone());
        let day = model::today();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let doc = canvas.briefing_doc(day)?.id;
                    canvas.apply_user_ops(
                        &doc,
                        vec![CanvasOp::Insert {
                            position: Position::End,
                            blocks: vec![(
                                Some(id.clone()),
                                Block::Ask {
                                    prompt: prompt.clone(),
                                    run: None,
                                },
                            )],
                        }],
                    )?;
                    canvas.start_run(&doc, RunKind::Ask { prompt, anchor: id })
                })
                .await;
            this.update(cx, |this, cx| match result {
                Ok(_) => {
                    this.missing = false;
                    this.load(false, cx);
                }
                Err(error) => {
                    this.reveal = None;
                    toast::show(
                        Toast::error(format!("The canvas agent could not start: {error}")),
                        cx,
                    );
                }
            })
            .ok();
        })
        .detach();
    }

    /// Generate (or regenerate) the briefing on screen; on a page, refresh
    /// it from mail since the last run.
    pub fn regenerate(&mut self, cx: &mut Context<Self>) {
        let kind = match &self.target {
            Target::Day(day) => {
                let empty = self.doc.as_ref().is_none_or(|d| {
                    d.blocks
                        .iter()
                        .all(|n| matches!(n.block, Block::Ask { .. }))
                });
                if empty {
                    RunKind::Briefing {
                        day: *day,
                        scheduled: false,
                    }
                } else {
                    RunKind::Refresh { since: None }
                }
            }
            Target::Page(_) => RunKind::Refresh { since: None },
        };
        self.start_run(kind, cx);
    }

    /// A new blank page, shown and ready to type in.
    pub fn new_page(&mut self, cx: &mut Context<Self>) {
        let Some(canvas) = self.canvas.clone() else {
            return self.not_installed(cx);
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { canvas.new_page("Untitled") })
                .await;
            this.update(cx, |this, cx| match result {
                Ok(doc) => {
                    let id = doc.id.clone();
                    this.target = Target::Page(id);
                    this.apply_doc(doc, true, cx);
                    this.reload_days(cx);
                    this.insert_and_edit(
                        Position::End,
                        Block::Heading {
                            level: 1,
                            text: Vec::new(),
                        },
                        cx,
                    );
                }
                Err(error) => {
                    toast::show(Toast::error(format!("Could not make a page: {error}")), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn not_installed(&self, cx: &mut App) {
        toast::show(Toast::warning("Canvas is not available"), cx);
    }

    // ---- loading ----

    fn load(&mut self, first: bool, cx: &mut Context<Self>) {
        let Some(canvas) = self.canvas.clone() else {
            self.error = Some("Canvas is not available in this build.".to_owned());
            return;
        };
        self.generation += 1;
        let generation = self.generation;
        let target = self.target.clone();
        self.loading = true;
        self._load = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let doc = match &target {
                        // A day with no document shows "no briefing" (only
                        // today's is made when it is first shown).
                        Target::Day(day) if *day == model::today() => {
                            canvas.briefing_doc(*day).map(Some)
                        }
                        Target::Day(day) => canvas.doc(&DocId::briefing(*day)),
                        Target::Page(id) => canvas.doc(id),
                    }?;
                    let (actions, runs) = match &doc {
                        Some(doc) => (
                            canvas.actions(&doc.id).unwrap_or_default(),
                            canvas.runs(&doc.id).unwrap_or_default(),
                        ),
                        None => (Vec::new(), Vec::new()),
                    };
                    rumomail_core::Result::Ok((doc, actions, runs))
                })
                .await;
            let result: rumomail_core::Result<_> = result;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                match result {
                    Ok((doc, actions, runs)) => {
                        this.error = None;
                        this.actions = actions.into_iter().map(|a| (a.id, a)).collect();
                        this.runs = runs;
                        match doc {
                            Some(doc) => {
                                this.missing = false;
                                this.apply_doc(doc, first, cx);
                            }
                            None => {
                                this.missing = true;
                                this.doc = None;
                                this.list.reset(0);
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "canvas: load");
                        this.error = Some(error.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Take a freshly read document: splice the list, keep the cursor on
    /// the same block, mark new blocks for their entrance.
    fn apply_doc(&mut self, doc: CanvasDoc, first: bool, cx: &mut Context<Self>) {
        let old_blocks = self
            .doc
            .as_ref()
            .map(|d| d.blocks.clone())
            .unwrap_or_default();
        let cursor_id = self.cursor_block().map(|n| n.id.clone());
        let same_doc = self.doc.as_ref().is_some_and(|d| d.id == doc.id);
        if !same_doc || first {
            self.list.reset(doc.blocks.len());
        } else if let Some((range, count)) = model::splice_for(&old_blocks, &doc.blocks) {
            self.list.splice(range, count);
        }
        if same_doc && !first {
            // New blocks arrive one after another (a short stagger, capped,
            // so a whole briefing lands in well under a second).
            let now = Instant::now();
            let mut k = 0u32;
            for node in &doc.blocks {
                if !old_blocks.iter().any(|o| o.id == node.id) {
                    let delay = crate::ui::components::motion::scaled(
                        blocks::ARRIVE_STAGGER * k.min(blocks::ARRIVE_STAGGER_MAX),
                    );
                    self.arrived.insert(node.id.clone(), now + delay);
                    k += 1;
                }
            }
        }
        let now = Instant::now();
        self.arrived.retain(|_, at| {
            *at > now
                || now.duration_since(*at)
                    < crate::ui::components::motion::scaled(blocks::ARRIVE_TOTAL)
        });
        self.cursor = cursor_id
            .and_then(|id| doc.index_of(&id))
            .unwrap_or(self.cursor)
            .min(doc.blocks.len().saturating_sub(1));
        // An edit whose block went away (the agent replaced it, another
        // device deleted it) ends.
        if let Some(editing) = &self.editing
            && doc.index_of(&editing.id).is_none()
        {
            self.editing = None;
        }
        if let Some(ix) = self.reveal.as_ref().and_then(|id| doc.index_of(id)) {
            self.reveal = None;
            self.cursor = ix;
            self.list.scroll_to_reveal_item(ix);
        }
        let is_today = matches!(self.target, Target::Day(day) if day == self.today);
        self.doc = Some(doc);
        if is_today && let (Some(hub), Some(doc)) = (hub(cx), self.doc.as_ref()) {
            let badge = derived_badge(doc);
            hub.update(cx, |hub, cx| {
                if hub.badge.is_none() || badge.is_some() {
                    hub.set_derived_badge(badge, cx)
                }
                // Then by the mail as it is now.
                hub.recount_badge(cx);
            });
        }
        self.refresh_live(cx);
        cx.notify();
    }

    fn reload_days(&mut self, cx: &mut Context<Self>) {
        let Some(canvas) = self.canvas.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let days = cx
                .background_spawn(async move { canvas.list_docs(120) })
                .await;
            this.update(cx, |this, cx| {
                if let Ok(days) = days {
                    this.days = days;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Re-read the live state of every conversation the document shows.
    fn refresh_live(&mut self, cx: &mut Context<Self>) {
        let Some(doc) = &self.doc else {
            return;
        };
        let accounts = self.mailbox.read(cx).accounts().to_vec();
        let keys = model::referenced_threads(doc, &accounts, LIVE_THREADS);
        self.load_unsubscribe_offers(cx);
        if keys.is_empty() {
            return;
        }
        let store = AppState::store(cx);
        cx.spawn(async move |this, cx| {
            let summaries = cx
                .background_spawn(async move { store.get_thread_summaries(&keys) })
                .await;
            this.update(cx, |this, cx| {
                if let Ok(summaries) = summaries {
                    for summary in summaries {
                        this.live.insert(summary.key.clone(), summary);
                    }
                    this.settle_sender_exits(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn reload_actions(&mut self, cx: &mut Context<Self>) {
        let (Some(canvas), Some(doc)) = (self.canvas.clone(), self.doc.as_ref()) else {
            return;
        };
        let id = doc.id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { (canvas.actions(&id), canvas.runs(&id)) })
                .await;
            this.update(cx, |this, cx| {
                if let Ok(actions) = result.0 {
                    this.actions = actions.into_iter().map(|a| (a.id, a)).collect();
                }
                if let Ok(runs) = result.1 {
                    this.runs = runs;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn on_engine_event(&mut self, event: &CanvasEvent, cx: &mut Context<Self>) {
        let mine = |doc: &DocId| *doc == self.doc_id();
        match event {
            CanvasEvent::DocChanged { doc, version } if mine(doc) => {
                let stale = self.doc.as_ref().is_none_or(|d| d.version <= *version);
                if stale || self.missing {
                    self.load(false, cx);
                }
            }
            CanvasEvent::DocsListChanged => self.reload_days(cx),
            CanvasEvent::RunChanged { run, doc, state } if mine(doc) => {
                if !matches!(
                    state,
                    rumomail_canvas::RunState::Running | rumomail_canvas::RunState::Queued
                ) {
                    self.progress.remove(run);
                }
                self.reload_actions(cx);
                cx.notify();
            }
            CanvasEvent::RunProgress { run, doc, detail } if mine(doc) => {
                self.progress.insert(run.clone(), detail.clone());
                // Only the status block's text changes; the list re-lays out
                // the visible rows anyway.
                cx.notify();
            }
            CanvasEvent::ActionRecorded { doc, .. } if mine(doc) => self.reload_actions(cx),
            CanvasEvent::AgentUnavailable { message } => {
                toast::show(Toast::warning(message.clone()), cx);
                cx.notify();
            }
            _ => {}
        }
    }

    // ---- applying the user's edits ----

    /// Apply a batch: to the local copy at once (the engine's own rules),
    /// then to the engine. With `record`, it can be undone with `cmd-z`.
    fn apply_user(&mut self, ops: Vec<CanvasOp>, record: bool, cx: &mut Context<Self>) -> bool {
        let Some(canvas) = self.canvas.clone() else {
            self.not_installed(cx);
            return false;
        };
        let Some(doc) = self.doc.as_mut() else {
            return false;
        };
        let before = doc.clone();
        let old_blocks = before.blocks.clone();
        if let Err(error) = apply_ops(doc, &Author::User, &ops, Timestamp::now()) {
            toast::show(Toast::warning(format!("Not changed: {error}")), cx);
            return false;
        }
        if let Some((range, count)) = model::splice_for(&old_blocks, &doc.blocks) {
            self.list.splice(range, count);
        }
        if record && let Some(undo) = model::inverse_ops(&before, &ops) {
            self.undo.push(UndoEntry {
                doc: before.id.clone(),
                undo,
                redo: ops.clone(),
            });
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
            self.redo.clear();
        }
        let id = before.id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { canvas.apply_user_ops(&id, ops) })
                .await;
            if let Err(error) = result {
                this.update(cx, |this, cx| {
                    toast::show(Toast::error(format!("Could not save: {error}")), cx);
                    // The engine's copy is the truth.
                    this.load(false, cx);
                })
                .ok();
            }
        })
        .detach();
        cx.notify();
        true
    }

    fn undo_edit(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(entry) = self.undo.pop() else {
            return false;
        };
        if entry.doc != self.doc_id() {
            self.undo.clear();
            return false;
        }
        let ok = self.apply_user(entry.undo.clone(), false, cx);
        if ok {
            self.redo.push(entry);
            toast::show(Toast::new("Undid the last edit"), cx);
        }
        ok
    }

    fn redo_edit(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(entry) = self.redo.pop() else {
            return false;
        };
        let ok = self.apply_user(entry.redo.clone(), false, cx);
        if ok {
            self.undo.push(entry);
        }
        ok
    }

    /// Insert `block` and start editing it.
    fn insert_and_edit(&mut self, position: Position, block: Block, cx: &mut Context<Self>) {
        let id = BlockId::mint();
        let ok = self.apply_user(
            vec![CanvasOp::Insert {
                position,
                blocks: vec![(Some(id.clone()), block)],
            }],
            true,
            cx,
        );
        if ok && let Some(ix) = self.doc.as_ref().and_then(|d| d.index_of(&id)) {
            self.cursor = ix;
            self.selection = None;
            self.list.scroll_to_reveal_item(ix);
            self.edit_soon(id, editor::Caret::End, cx);
        }
    }

    /// Where an insert "after the cursor" goes.
    fn after_cursor(&self) -> Position {
        match self.cursor_block() {
            Some(node) => Position::After {
                id: node.id.clone(),
            },
            None => Position::End,
        }
    }

    // ---- runs ----

    fn start_run(&mut self, kind: RunKind, cx: &mut Context<Self>) {
        let Some(canvas) = self.canvas.clone() else {
            return self.not_installed(cx);
        };
        let target = self.target.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let doc = match &target {
                        Target::Day(day) => canvas.briefing_doc(*day)?.id,
                        Target::Page(id) => id.clone(),
                    };
                    canvas.start_run(&doc, kind)
                })
                .await;
            this.update(cx, |this, cx| match result {
                Ok(_) => {
                    this.missing = false;
                    this.load(false, cx);
                }
                Err(error) => {
                    toast::show(
                        Toast::error(format!("The canvas agent could not start: {error}")),
                        cx,
                    );
                }
            })
            .ok();
        })
        .detach();
    }

    /// The runs still going in this document.
    fn running_runs(&self) -> Vec<RunId> {
        let Some(doc) = &self.doc else {
            return Vec::new();
        };
        doc.blocks
            .iter()
            .filter_map(|n| match &n.block {
                Block::AgentStatus {
                    run,
                    state: AgentState::Queued | AgentState::Thinking | AgentState::Working { .. },
                    ..
                } => Some(run.clone()),
                _ => None,
            })
            .collect()
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        let runs = self.running_runs();
        let Some(canvas) = self.canvas.clone() else {
            return;
        };
        if runs.is_empty() {
            toast::show(Toast::new("Nothing is running"), cx);
            return;
        }
        cx.background_spawn(async move {
            for run in runs {
                if let Err(error) = canvas.cancel_run(&run) {
                    tracing::debug!(%error, "canvas: cancel");
                }
            }
        })
        .detach();
        toast::show(Toast::new("Stopping the agent…"), cx);
    }

    /// Ask in place: an `ask` block after the cursor, being edited.
    fn ask_here(&mut self, cx: &mut Context<Self>) {
        let position = self.after_cursor();
        self.insert_and_edit(
            position,
            Block::Ask {
                prompt: String::new(),
                run: None,
            },
            cx,
        );
    }

    /// Ask at the end of the document (the ask bar).
    fn ask_at_end(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.doc.is_none() {
            return;
        }
        self.commit_edit(cx);
        self.insert_and_edit(
            Position::End,
            Block::Ask {
                prompt: String::new(),
                run: None,
            },
            cx,
        );
        self.list.scroll_to_reveal_item(self.cursor);
        let _ = window;
    }

    /// Send an ask block's prompt to the agent.
    fn submit_ask(&mut self, id: BlockId, prompt: String, cx: &mut Context<Self>) {
        let prompt = prompt.trim().to_owned();
        if prompt.is_empty() {
            self.apply_user(vec![CanvasOp::Remove { id }], false, cx);
            return;
        }
        let ok = self.apply_user(
            vec![CanvasOp::Replace {
                id: id.clone(),
                block: Box::new(Block::Ask {
                    prompt: prompt.clone(),
                    run: None,
                }),
            }],
            true,
            cx,
        );
        if ok {
            self.start_run(RunKind::Ask { prompt, anchor: id }, cx);
        }
    }

    // ---- the keyboard cursor ----

    fn move_cursor(&mut self, to: usize, extend: bool, cx: &mut Context<Self>) {
        let len = self.block_count();
        if len == 0 {
            return;
        }
        let to = to.min(len - 1);
        if extend {
            if self.selection.is_none() {
                self.selection = Some(Selection {
                    anchor: self.cursor,
                });
            }
        } else {
            self.selection = None;
        }
        if let Some(band) = self.band(cx) {
            band.update(cx, |b, cx| b.band_leave(cx));
        }
        self.cursor = to;
        self.list.scroll_to_reveal_item(to);
        cx.notify();
    }

    /// The suggestions band when it is on screen (today's briefing).
    pub(super) fn band(&self, cx: &App) -> Option<Entity<crate::ui::learn::LearnHub>> {
        let enabled = hub(cx).is_none_or(|h| h.read(cx).enabled());
        (enabled && self.target == Target::Day(self.today))
            .then(|| crate::ui::learn::hub(cx))
            .flatten()
    }

    /// `j`/`k` in the suggestions band above the blocks: `k` from the first
    /// block goes into it, `j` off its last suggestion comes back.
    fn step_band(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some(band) = self.band(cx) else {
            return false;
        };
        if band.read(cx).band_cursor.is_some() {
            band.update(cx, |b, cx| b.band_step(delta, cx));
            cx.notify();
            return true;
        }
        let at_top = self.cursor == 0 && self.sub_cursor == 0 && self.selection.is_none();
        if delta < 0 && at_top && band.update(cx, |b, cx| b.band_enter(cx)) {
            self.list.scroll_to_reveal_item(0);
            cx.notify();
            return true;
        }
        false
    }

    /// `enter`/`a`, `d`, `t` and `escape` while the keyboard is in the
    /// band; false (the key goes on) otherwise.
    fn band_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        use crate::ui::learn::BandKey;
        let Some(band) = self.band(cx).filter(|b| b.read(cx).band_cursor.is_some()) else {
            return false;
        };
        let key = match key {
            "enter" | "a" => BandKey::Accept,
            "d" => BandKey::Dismiss,
            "t" => BandKey::Tell,
            "escape" => {
                band.update(cx, |b, cx| b.band_leave(cx));
                cx.notify();
                return true;
            }
            _ => return false,
        };
        band.update(cx, |b, cx| b.band_key(key, window, cx))
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        // The suggestions band above the blocks.
        if self.step_band(delta, cx) {
            return;
        }
        // Inside a sender group, j/k walk its rows first.
        if self.step_sender(delta, cx) {
            return;
        }
        // Inside "actions taken", j/k walk its entries first.
        if let Some(Block::ActionLog { entries, .. }) = self.cursor_block().map(|n| &n.block) {
            let next = self.sub_cursor as isize + delta;
            if next >= 0 && (next as usize) < entries.len() {
                self.sub_cursor = next as usize;
                cx.notify();
                return;
            }
        }
        let next = (self.cursor as isize + delta).clamp(0, self.block_count() as isize - 1);
        if next < 0 {
            return;
        }
        self.move_cursor(next as usize, false, cx);
        self.sub_cursor = match self.cursor_block().map(|n| &n.block) {
            Some(Block::ActionLog { entries, .. }) if delta < 0 => entries.len().saturating_sub(1),
            Some(Block::SenderStack { .. }) => self.entry_row(self.cursor, delta),
            _ => 0,
        };
    }

    // ---- block commands ----

    /// `enter` / `o`: edit a text block, open a conversation, submit an ask.
    fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(node) = self.cursor_block().cloned() else {
            if self.doc.is_some() {
                self.insert_and_edit(Position::End, Block::Paragraph { text: Vec::new() }, cx);
            }
            return;
        };
        match &node.block {
            Block::ThreadEmbed { thread, .. } => self.open_ref(thread, cx),
            Block::Todo {
                thread: Some(thread),
                ..
            } if node.origin != rumomail_canvas::doc::Origin::User => self.open_ref(thread, cx),
            Block::SenderStack { .. } => {
                if let Some(key) = self.selected_row_thread(cx) {
                    self.open_thread(key, cx);
                }
            }
            Block::Timeline { items, .. } => {
                if let Some(thread) = items.iter().find_map(|i| i.thread.as_ref()) {
                    self.open_ref(thread, cx);
                }
            }
            Block::Ask { run: None, .. } => self.begin_edit(self.cursor, true, window, cx),
            Block::ActionLog { entries, .. } => {
                // A command shows what it ran and printed; a mail action
                // opens its conversation. Undo stays on `z`.
                if let Some(entry) =
                    entries.get(self.sub_cursor.min(entries.len().saturating_sub(1)))
                {
                    if matches!(entry.kind, ActionKindTag::Shell | ActionKindTag::File) {
                        self.toggle_action_details(entry.id, window, cx);
                    } else if let Some(thread) = entry.threads.first().cloned() {
                        self.open_ref(&thread, cx);
                    }
                }
            }
            Block::AgentStatus {
                state: AgentState::Failed { .. },
                ..
            } => self.regenerate(cx),
            block if model::is_text_block(block) => self.begin_edit(self.cursor, true, window, cx),
            Block::Divider => {
                let position = Position::After { id: node.id };
                self.insert_and_edit(position, Block::Paragraph { text: Vec::new() }, cx);
            }
            _ => {}
        }
    }

    fn toggle_todo(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(node) = self.doc.as_ref().and_then(|d| d.blocks.get(ix)) else {
            return;
        };
        if let Block::Todo { checked, .. } = node.block {
            let id = node.id.clone();
            self.apply_user(
                vec![CanvasOp::SetChecked {
                    id,
                    checked: !checked,
                }],
                true,
                cx,
            );
        }
    }

    fn move_block(&mut self, delta: isize, cx: &mut Context<Self>) {
        let range = self.selected_range();
        let Some(doc) = &self.doc else {
            return;
        };
        if range.is_empty() {
            return;
        }
        let len = doc.blocks.len();
        let ops = if delta < 0 {
            if range.start == 0 {
                return;
            }
            // The block above jumps below the selection.
            vec![CanvasOp::Move {
                id: doc.blocks[range.start - 1].id.clone(),
                position: Position::After {
                    id: doc.blocks[range.end - 1].id.clone(),
                },
            }]
        } else {
            if range.end >= len {
                return;
            }
            let below = doc.blocks[range.end].id.clone();
            let position = if range.start == 0 {
                Position::Start
            } else {
                Position::After {
                    id: doc.blocks[range.start - 1].id.clone(),
                }
            };
            vec![CanvasOp::Move {
                id: below,
                position,
            }]
        };
        if self.apply_user(ops, true, cx) {
            let shift = |i: usize| (i as isize + delta).clamp(0, len as isize - 1) as usize;
            self.cursor = shift(self.cursor);
            if let Some(sel) = &mut self.selection {
                sel.anchor = shift(sel.anchor);
            }
            self.list.scroll_to_reveal_item(self.cursor);
        }
    }

    /// Move the block `from` to just before `to` (drag and drop).
    fn drop_block(&mut self, from: BlockId, to: usize, cx: &mut Context<Self>) {
        let Some(doc) = &self.doc else {
            return;
        };
        let Some(from_ix) = doc.index_of(&from) else {
            return;
        };
        if to == from_ix || to == from_ix + 1 {
            return;
        }
        let position = if to == 0 {
            Position::Start
        } else {
            let mut prev = to - 1;
            if prev == from_ix {
                if prev == 0 {
                    return;
                }
                prev -= 1;
            }
            Position::After {
                id: doc.blocks[prev].id.clone(),
            }
        };
        if self.apply_user(
            vec![CanvasOp::Move {
                id: from.clone(),
                position,
            }],
            true,
            cx,
        ) && let Some(ix) = self.doc.as_ref().and_then(|d| d.index_of(&from))
        {
            self.cursor = ix;
            self.selection = None;
        }
    }

    fn delete_blocks(&mut self, cx: &mut Context<Self>) {
        let range = self.selected_range();
        let Some(doc) = &self.doc else {
            return;
        };
        let ops: Vec<CanvasOp> = doc.blocks[range.clone()]
            .iter()
            .map(|n| CanvasOp::Remove { id: n.id.clone() })
            .collect();
        if ops.is_empty() {
            return;
        }
        let count = ops.len();
        if self.apply_user(ops, true, cx) {
            self.selection = None;
            self.cursor = range.start.min(self.block_count().saturating_sub(1));
            toast::show(
                Toast::new(if count == 1 {
                    "Block deleted".to_owned()
                } else {
                    format!("{count} blocks deleted")
                })
                .action("Undo", "⌘Z", Box::new(km::Undo)),
                cx,
            );
        }
    }

    // ---- clipboard ----

    fn copy(&mut self, cut: bool, cx: &mut Context<Self>) {
        let range = self.selected_range();
        let Some(doc) = &self.doc else {
            return;
        };
        let blocks: Vec<Block> = doc.blocks[range]
            .iter()
            .map(|n| n.block.clone())
            .filter(|b| !b.is_engine_only())
            .collect();
        if blocks.is_empty() {
            return;
        }
        let text = model::blocks_markdown(&blocks);
        let count = blocks.len();
        cx.write_to_clipboard(ClipboardItem::new_string_with_json_metadata(
            text,
            CanvasClip { blocks },
        ));
        if cut {
            self.delete_blocks(cx);
        } else {
            toast::show(
                Toast::success(if count == 1 {
                    "Copied".to_owned()
                } else {
                    format!("Copied {count} blocks")
                }),
                cx,
            );
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let blocks = paste_blocks(&item);
        if blocks.is_empty() {
            return;
        }
        let position = self.after_cursor();
        let ids: Vec<BlockId> = blocks.iter().map(|_| BlockId::mint()).collect();
        let count = blocks.len();
        let ok = self.apply_user(
            vec![CanvasOp::Insert {
                position,
                blocks: ids.iter().cloned().map(Some).zip(blocks).collect(),
            }],
            true,
            cx,
        );
        if ok && let Some(ix) = ids.last().and_then(|id| self.doc.as_ref()?.index_of(id)) {
            self.selection = Some(Selection {
                anchor: ix + 1 - count,
            });
            self.cursor = ix;
            self.list.scroll_to_reveal_item(ix);
        }
    }

    // ---- mail ----

    fn accounts_key(&self, mail: &rumomail_canvas::blocks::MailRef, cx: &App) -> Option<ThreadKey> {
        model::thread_key(mail, self.mailbox.read(cx).accounts())
    }

    fn open_ref(&mut self, mail: &rumomail_canvas::blocks::MailRef, cx: &mut Context<Self>) {
        match self.accounts_key(mail, cx) {
            Some(key) => self.open_thread(key, cx),
            None => {
                toast::show(
                    Toast::warning("That conversation's account is not here"),
                    cx,
                );
            }
        }
    }

    fn open_thread(&mut self, key: ThreadKey, cx: &mut Context<Self>) {
        self.mailbox.update(cx, |mailbox, cx| {
            mailbox.set_cursor(Some(key.clone()), cx);
            mailbox.set_open_thread(Some(key.clone()), cx);
        });
        cx.emit(CanvasViewEvent::OpenThread(key));
    }

    /// The conversation under the cursor (a thread embed, a to-do found
    /// in mail, or the newest of the selected sender row's).
    fn cursor_thread(&self, cx: &App) -> Option<ThreadKey> {
        let mail = match &self.cursor_block()?.block {
            Block::SenderStack { .. } => return self.selected_row_thread(cx),
            Block::ThreadEmbed { thread, .. } => thread,
            Block::Todo {
                thread: Some(thread),
                ..
            } => thread,
            _ => return None,
        };
        self.accounts_key(mail, cx)
    }

    /// A thread key acted on directly (archive, trash, star …).
    fn thread_op(&mut self, op: ThreadOp, cx: &mut Context<Self>) {
        // A sender row: every conversation it stands for.
        if self.row_thread_op(op, cx) {
            return;
        }
        let Some(key) = self.cursor_thread(cx) else {
            toast::show(Toast::new("Move to a conversation card first"), cx);
            return;
        };
        self.dispatch_on(key, op, cx);
    }

    fn dispatch_on(&mut self, key: ThreadKey, op: ThreadOp, cx: &mut Context<Self>) {
        let threads = vec![key.clone()];
        let current = self.live.get(&key).cloned();
        let action = match op {
            ThreadOp::Archive => MailAction::Archive { threads },
            ThreadOp::Trash => MailAction::Trash { threads },
            ThreadOp::Spam => MailAction::MarkSpam { threads },
            ThreadOp::Read(read) => MailAction::SetRead { threads, read },
            ThreadOp::ToggleStar => MailAction::SetStarred {
                threads,
                starred: !current.as_ref().is_some_and(|s| s.starred),
            },
            ThreadOp::ToggleImportant => MailAction::SetImportant {
                threads,
                important: !current.as_ref().is_some_and(|s| s.important),
            },
        };
        self.mailbox
            .update(cx, |mailbox, cx| mailbox.dispatch(action, cx));
    }

    /// Commands that need the reader or a picker run there.
    fn thread_command(&mut self, action: Box<dyn Action>, cx: &mut Context<Self>) {
        let Some(key) = self.cursor_thread(cx) else {
            toast::show(Toast::new("Move to a conversation card first"), cx);
            return;
        };
        self.mailbox.update(cx, |mailbox, cx| {
            mailbox.set_cursor(Some(key.clone()), cx);
            mailbox.set_open_thread(Some(key.clone()), cx);
        });
        cx.emit(CanvasViewEvent::ThreadCommand {
            thread: key,
            action,
        });
    }

    fn follow_link(&mut self, click: inline::LinkClick, cx: &mut Context<Self>) {
        match click {
            inline::LinkClick::Url(url) => {
                if crate::ui::reader::is_safe_link(&url)
                    && rumomail_canvas::blocks::is_safe_url(&url)
                {
                    cx.open_url(&url);
                }
            }
            inline::LinkClick::Thread(mail) => self.open_ref(&mail, cx),
            inline::LinkClick::Person(email) => cx.emit(CanvasViewEvent::OpenContact(email)),
        }
    }

    // ---- the agent's actions ----

    /// The entry `z` undoes: the focused one inside an "actions taken"
    /// block, else the newest undoable one in the document.
    fn undo_target(&self) -> Option<ActionId> {
        let doc = self.doc.as_ref()?;
        let can = |e: &rumomail_canvas::blocks::ActionEntry| {
            e.undoable
                && !e.undone
                && !e.failed
                && self
                    .actions
                    .get(&e.id)
                    .is_none_or(|stored| stored.undone_at.is_none())
        };
        if let Some(Block::ActionLog { entries, .. }) = self.cursor_block().map(|n| &n.block)
            && let Some(entry) = entries.get(self.sub_cursor)
        {
            return can(entry).then_some(entry.id);
        }
        doc.blocks
            .iter()
            .rev()
            .filter_map(|n| match &n.block {
                Block::ActionLog { entries, .. } => Some(entries),
                _ => None,
            })
            .flat_map(|entries| entries.iter().rev())
            .find(|e| can(e))
            .map(|e| e.id)
    }

    /// Show or hide a command's details in the "actions taken" block.
    pub fn toggle_action_details(
        &mut self,
        action: ActionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = !self.expanded_actions.remove(&action);
        if shown {
            self.expanded_actions.insert(action);
        }
        // The block changes height; once it is measured again, bring the
        // output into view (above the ask bar).
        let ix = self.cursor;
        self.list.remeasure_items(ix..ix + 1);
        if shown {
            // GPUI keeps the old height as the item's size hint until it is
            // laid out again, so reveal it on the frame after that layout.
            cx.on_next_frame(window, move |_, window, cx| {
                cx.on_next_frame(window, move |this, _, cx| {
                    this.list.scroll_to_reveal_item(ix);
                    cx.notify();
                });
                cx.notify();
            });
        }
        cx.notify();
    }

    /// Whether a command's details are showing.
    pub fn action_details_shown(&self, action: ActionId) -> bool {
        self.expanded_actions.contains(&action)
    }

    fn undo_agent_action(&mut self, cx: &mut Context<Self>) {
        match self.undo_target() {
            Some(action) => self.undo_action(action, cx),
            None => {
                toast::show(Toast::new("Nothing the agent did can be undone here"), cx);
            }
        }
    }

    fn undo_action(&mut self, action: ActionId, cx: &mut Context<Self>) {
        let Some(canvas) = self.canvas.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { canvas.undo_action(action) })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        if let Some(stored) = this.actions.get_mut(&action) {
                            stored.undone_at = Some(Timestamp::now());
                        }
                        toast::show(Toast::success("Undone"), cx);
                    }
                    Err(error) => {
                        toast::show(Toast::error(format!("Could not undo: {error}")), cx);
                    }
                }
                this.reload_actions(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn is_undone(&self, entry: &rumomail_canvas::blocks::ActionEntry) -> bool {
        entry.undone
            || self
                .actions
                .get(&entry.id)
                .is_some_and(|stored| stored.undone_at.is_some())
    }

    // ---- days ----

    fn step_day(&mut self, delta: i64, cx: &mut Context<Self>) {
        let from = match &self.target {
            Target::Day(day) => *day,
            Target::Page(_) => self.today,
        };
        if let Some(day) = rumomail_canvas::schedule::shift_day(from, delta) {
            if day > self.today {
                toast::show(Toast::new("Tomorrow's briefing is not written yet"), cx);
                return;
            }
            self.show_day(day, cx);
        }
    }

    /// Days that have a briefing (the day strip marks them).
    fn has_briefing(&self, day: LocalDay) -> bool {
        self.days
            .iter()
            .any(|d| matches!(d.kind, DocKind::Briefing { day: d } if d == day))
    }

    // ---- escape ----

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.is_some() {
            self.close_menu(window, cx);
        } else if self.editing.is_some() {
            self.end_edit(window, cx);
        } else if self.selection.is_some() {
            self.selection = None;
            cx.notify();
        } else {
            cx.emit(CanvasViewEvent::Back);
            cx.propagate();
        }
    }

    // ---- key handling in navigation mode ----

    fn on_nav_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let m = ks.modifiers;
        let key = ks.key.as_str();
        let handled = match (m.platform, m.shift, m.alt, m.control, key) {
            // Unbound in Canvas, so it arrives as a key (see band_key).
            (false, false, false, false, "d") if self.band_key(key, window, cx) => true,
            (true, false, false, false, "c") => {
                self.copy(false, cx);
                true
            }
            (true, false, false, false, "x") => {
                self.copy(true, cx);
                true
            }
            (true, false, false, false, "v") => {
                self.paste(cx);
                true
            }
            (true, false, false, false, "a") => {
                if self.block_count() > 0 {
                    self.selection = Some(Selection { anchor: 0 });
                    self.cursor = self.block_count() - 1;
                    cx.notify();
                }
                true
            }
            (true, true, false, false, "z") => {
                self.redo_edit(cx);
                true
            }
            (false, true, false, false, "down" | "j") => {
                self.move_cursor(self.cursor + 1, true, cx);
                true
            }
            (false, true, false, false, "up" | "k") => {
                self.move_cursor(self.cursor.saturating_sub(1), true, cx);
                true
            }
            _ => false,
        };
        if handled {
            cx.stop_propagation();
        }
        let _ = window;
    }

    fn focus_nav(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
    }
}

/// What a copy of canvas blocks carries for a paste back into a canvas.
#[derive(serde::Serialize, serde::Deserialize)]
struct CanvasClip {
    blocks: Vec<Block>,
}

/// The blocks a clipboard item pastes as: canvas blocks copied from a
/// canvas (validated again by the engine's user rules), else its text read
/// as markdown. Engine-only blocks never paste.
pub fn paste_blocks(item: &ClipboardItem) -> Vec<Block> {
    if let Some(gpui::ClipboardEntry::String(string)) = item.entries().first()
        && let Some(clip) = string.metadata_json::<CanvasClip>()
    {
        return clip
            .blocks
            .into_iter()
            .filter(|b| !b.is_engine_only() && b.validate(false).is_ok())
            .collect();
    }
    item.text()
        .map(|text| rumomail_canvas::markdown::to_blocks(&text))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThreadOp {
    Archive,
    Trash,
    Spam,
    Read(bool),
    ToggleStar,
    ToggleImportant,
}

/// Bind a thread action to an op on the conversation under the cursor.
macro_rules! thread_ops {
    ($el:expr, $cx:expr, [$($action:ident => $op:expr),* $(,)?]) => {
        $el$(.on_action($cx.listener(|this, _: &km::$action, _, cx| this.thread_op($op, cx))))*
    };
}

/// Commands that run in the reader on the conversation under the cursor.
macro_rules! thread_commands {
    ($el:expr, $cx:expr, [$($action:ident),* $(,)?]) => {
        $el$(.on_action($cx.listener(|this, _: &km::$action, _, cx| {
            this.thread_command(Box::new(km::$action), cx)
        })))*
    };
}

impl Render for CanvasView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        self.senders.nav_focused = self.focus.contains_focused(window, cx);
        self.animate_sender_exits(window, cx);
        // The navigation element: `MailNav` › `Canvas`, behind the list and
        // a sibling of it, so a block's text field is never inside it.
        let nav = div()
            .absolute()
            .inset_0()
            .key_context(context::MAIL_NAV)
            .child(
                div()
                    .key_context(context::CANVAS)
                    .track_focus(&self.focus)
                    .size_full()
                    .on_key_down(cx.listener(Self::on_nav_key)),
            );
        let body = div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(nav)
            .child(self.render_document(window, cx));
        let root = div()
            .id("canvas")
            .role(gpui::Role::Document)
            .aria_label("Canvas")
            .size_full()
            .flex()
            .flex_col()
            .relative()
            .bg(theme.background)
            .text_color(theme.text)
            .child(self.render_header(window, cx))
            .child(body);
        let root = root
            .on_action(cx.listener(|this, _: &km::SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &km::SelectPrev, _, cx| this.step(-1, cx)))
            .on_action(
                cx.listener(|this, _: &km::SelectFirst, _, cx| this.move_cursor(0, false, cx)),
            )
            .on_action(cx.listener(|this, _: &km::SelectLast, _, cx| {
                this.move_cursor(usize::MAX, false, cx)
            }))
            .on_action(cx.listener(|this, _: &km::PageDown, _, cx| {
                this.move_cursor(this.cursor + PAGE_BLOCKS, false, cx)
            }))
            .on_action(cx.listener(|this, _: &km::PageUp, _, cx| {
                this.move_cursor(this.cursor.saturating_sub(PAGE_BLOCKS), false, cx)
            }))
            // While the keyboard is in the suggestions band, `enter`, `a`,
            // `t` and `escape` are the band's (bound keys arrive as actions).
            .on_action(cx.listener(|this, _: &km::CanvasActivate, window, cx| {
                if !this.band_key("enter", window, cx) {
                    this.activate(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &km::OpenSelected, window, cx| {
                if !this.band_key("enter", window, cx) {
                    this.activate(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &km::ReplyAll, window, cx| {
                if !this.band_key("a", window, cx) {
                    this.thread_command(Box::new(km::ReplyAll), cx);
                }
            }))
            .on_action(cx.listener(|this, _: &km::CanvasAsk, _, cx| this.ask_here(cx)))
            .on_action(cx.listener(|this, _: &km::CanvasInsertBlock, window, cx| {
                this.open_menu(menu::MenuMode::Insert, window, cx)
            }))
            .on_action(cx.listener(|this, _: &km::CanvasToggleTodo, _, cx| {
                this.toggle_todo(this.cursor, cx)
            }))
            .on_action(
                cx.listener(|this, _: &km::CanvasMoveBlockUp, _, cx| this.move_block(-1, cx)),
            )
            .on_action(
                cx.listener(|this, _: &km::CanvasMoveBlockDown, _, cx| this.move_block(1, cx)),
            )
            .on_action(cx.listener(|this, _: &km::CanvasDeleteBlock, _, cx| this.delete_blocks(cx)))
            .on_action(
                cx.listener(|this, _: &km::CanvasUndoAction, _, cx| this.undo_agent_action(cx)),
            )
            .on_action(cx.listener(|this, _: &km::CanvasStop, _, cx| this.stop(cx)))
            .on_action(cx.listener(|this, _: &km::CanvasPrevDay, _, cx| this.step_day(-1, cx)))
            .on_action(cx.listener(|this, _: &km::CanvasNextDay, _, cx| this.step_day(1, cx)))
            .on_action(cx.listener(|this, _: &km::CanvasToday, window, cx| {
                if !this.band_key("t", window, cx) {
                    this.show_today(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &km::CanvasRegenerate, _, cx| this.regenerate(cx)))
            .on_action(cx.listener(|this, _: &km::CanvasNewPage, _, cx| this.new_page(cx)))
            .on_action(cx.listener(|this, _: &km::Cancel, window, cx| {
                if !this.band_key("escape", window, cx) {
                    this.cancel(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &km::Undo, _, cx| {
                if !this.undo_edit(cx) {
                    cx.propagate();
                }
            }))
            // On a sender row: the row's own snooze picker, unsubscribe and
            // block; elsewhere what they always do.
            .on_action(cx.listener(|this, _: &km::Snooze, window, cx| {
                if !this.selected_row_action(RowAction::Snooze, window, cx) {
                    this.thread_command(Box::new(km::Snooze), cx);
                }
            }))
            .on_action(cx.listener(|this, _: &km::Unsubscribe, window, cx| {
                if !this.selected_row_action(RowAction::Unsubscribe, window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &km::BlockSender, window, cx| {
                if this.selected_row_action(RowAction::Block, window, cx) {
                    return;
                }
                // A conversation card: its sender, like `B` in the list.
                match this.cursor_thread(cx) {
                    Some(key) => crate::ui::block::block_senders_of(&this.mailbox, vec![key], cx),
                    None => cx.propagate(),
                }
            }));
        let root = thread_ops!(root, cx, [
            Archive => ThreadOp::Archive,
            Trash => ThreadOp::Trash,
            MarkSpam => ThreadOp::Spam,
            MarkRead => ThreadOp::Read(true),
            MarkUnread => ThreadOp::Read(false),
            ToggleStar => ThreadOp::ToggleStar,
            ToggleImportant => ThreadOp::ToggleImportant,
        ]);
        let root = thread_commands!(
            root,
            cx,
            [
                Reply, Forward, ApplyLabel, MoveTo, Unsnooze, ToggleMute, Print,
            ]
        );
        root.children(self.render_menu(window, cx))
            .children(self.render_sender_layers(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_blocks_paste_back_and_text_pastes_as_markdown() {
        let blocks = vec![
            Block::Heading {
                level: 2,
                text: vec![rumomail_canvas::Span::plain("Plans")],
            },
            Block::AgentStatus {
                run: RunId("r".into()),
                state: AgentState::Done,
                detail: String::new(),
            },
        ];
        let item = ClipboardItem::new_string_with_json_metadata(
            "## Plans".to_owned(),
            CanvasClip {
                blocks: blocks.clone(),
            },
        );
        let pasted = paste_blocks(&item);
        assert_eq!(pasted, vec![blocks[0].clone()], "engine blocks never paste");
        let text = ClipboardItem::new_string("- [ ] one\n- two".to_owned());
        let kinds: Vec<&str> = paste_blocks(&text).iter().map(Block::kind).collect();
        assert_eq!(kinds, ["todo", "bullet"]);
    }

    #[test]
    fn the_badge_counts_replies_owed_and_open_todos() {
        use rumomail_canvas::blocks::{EmbedAction, MailRef, ThreadSnapshot};
        let mut doc = CanvasDoc::new(
            DocId::briefing(LocalDay::parse("2026-12-19").unwrap()),
            DocKind::Briefing {
                day: LocalDay::parse("2026-12-19").unwrap(),
            },
            "",
            Timestamp::ZERO,
        );
        assert_eq!(derived_badge(&doc), None);
        let embed = |actions| Block::ThreadEmbed {
            thread: MailRef {
                account: "a@example.com".into(),
                account_id: None,
                thread: rumomail_core::ThreadId::new("t"),
                message: None,
            },
            snapshot: ThreadSnapshot::default(),
            note: Vec::new(),
            actions,
        };
        let todo = |checked| Block::Todo {
            depth: 0,
            checked,
            text: Vec::new(),
            due: None,
            thread: None,
        };
        for block in [
            embed(vec![EmbedAction::Reply]),
            embed(vec![EmbedAction::Archive]),
            todo(false),
            todo(true),
        ] {
            doc.blocks.push(BlockNode {
                id: BlockId::mint(),
                block,
                origin: rumomail_canvas::doc::Origin::Engine,
                updated_at: Timestamp::ZERO,
            });
        }
        assert_eq!(derived_badge(&doc).as_deref(), Some("2 need you"));
    }
}
