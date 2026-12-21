//! Quick prompt (`cmd-p`). Owner: quick prompt.
//!
//! A floating bar over whatever is on screen (list, reader, Canvas, search,
//! the assistant panel): type what you want, press `enter`.
//!
//! * **Routing, fast path first** ([`route`]). Text that reads as a plain
//!   search (a few words, or search syntax such as `from:`) runs the local
//!   search on every keystroke, with no AI, and lists the top results in
//!   the bar; `enter` opens the first, `cmd-enter` ("Show all in list")
//!   shows them all in the thread list. Everything else goes to the
//!   assistant on `enter`.
//! * **The assistant is the Canvas agent** (`romail_canvas::Canvas`, the
//!   runtime behind Canvas's ask: Roder's app-server with Romail's mail
//!   tools over MCP). Nothing new is built: each question is an ask-in-place
//!   on one page of its own, "Quick prompts", so everything the agent did
//!   is also on that page. The bar reads the run back ([`answer`]): the
//!   answer text streams in under the question, the conversations it named
//!   are result rows (`down` then `j`/`k`, `enter` opens), and its mail
//!   actions come from the engine's actions log, each with Undo.
//!   "Open in assistant" carries the questions and answers over to the
//!   assistant panel, where follow-ups keep them as history.
//! * **Context.** What the user was looking at goes with the question as a
//!   block just above it on the page: where they are (mailbox, search,
//!   Canvas) and links to the selected (else open, else highlighted)
//!   conversations, which "this" and "these" mean. The engine reads those
//!   conversations itself, fenced as untrusted mail with one-time codes
//!   removed; the block carries no mail text. "Reply …" with one
//!   conversation in context takes the existing draft path instead: the
//!   composer opens with the assistant's reply for the user to review and
//!   send. Nothing is ever sent automatically.
//! * **No assistant** (Roder missing, signed out or off, or a run fails):
//!   the search still works, matching commands from the command palette
//!   are offered ("archive" offers Archive), and one line says where to set
//!   the assistant up.
//! * **History.** `up` in an empty field recalls earlier prompts. They are
//!   kept in the local store's settings table and go nowhere else.
//!
//! The guardrails are the engine's: mail is delimited as untrusted data,
//! "delete" means Trash, every action is in the actions log with undo, no
//! confirmation dialogs, and no secret ever reaches the agent.
//!
//! Entry points: [`toggle`] (the shell's `ToggleQuickPrompt`),
//! [`QuickPrompt::new`].

pub mod answer;
pub mod route;

use crate::format;
use crate::keymap::{self, Cancel, Confirm, EffectiveShortcut, SelectNext, SelectPrev};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::Accessible;
use crate::ui::ai_panel::run::{self as ai_run, RunHandle};
use crate::ui::ai_panel::stream::{self, StreamReveal};
use crate::ui::ai_panel::{Exchange, ai_status, unavailable_reason};
use crate::ui::canvas::model as canvas_model;
use crate::ui::command_palette::fuzzy;
use crate::ui::components::motion::{self, Easing, Tween};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Button, Icon, IconName, KeyHint, ListRow, ModalFrame, ModalPlacement};
use crate::ui::help::local::{self, PromptShowAll, PromptStop, PromptSubmit, with_shell};
use crate::ui::settings::Page as SettingsPage;
use crate::ui::shell::{OverlayKind, Pane, Shell};
use crate::ui::text_input::{self as ti, TextField, TextInput, TextInputEvent};
use answer::{Answer, FoundThread};
use gpui::{
    Action, AnyElement, AnyWindowHandle, App, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, KeyDownEvent, ScrollHandle, SharedString, StyledText,
    Subscription, Task, Window, div, prelude::*, px,
};
use romail_canvas::actions::{ActionId, ActionRecord, StoredAction};
use romail_canvas::blocks::{AgentState, Block, InlineLink, MailRef, Span};
use romail_canvas::doc::{CanvasOp, DocId, Position};
use romail_canvas::{BlockId, Canvas, CanvasEvent, RunId, RunKind};
use romail_core::ai::{AiEvent, AiOutput, AiRequest, AiTask};
use romail_core::cancel::Supersede;
use romail_core::query::{MailboxView, PageRequest, ThreadQuery};
use romail_core::search::SearchQuery;
use romail_core::store::MailStore;
use romail_core::{Account, ThreadKey, ThreadSummary, Timestamp};
use route::Route;
use std::sync::Arc;
use std::time::Instant;

/// The one line shown when the assistant cannot be used.
pub const NOT_SET_UP: &str = "The assistant isn't set up";
pub const PLACEHOLDER: &str =
    "Ask or tell Romail… e.g. find the Fernhill invoice, or archive everything from Uber this week";
/// Title of the Canvas page the questions are asked on.
pub const DOC_TITLE: &str = "Quick prompts";
/// Local search results listed in the bar.
pub const SEARCH_LIMIT: u32 = 6;
/// Command matches offered without the assistant.
pub const MAX_COMMANDS: usize = 4;
/// Conversations passed as context at most.
pub const MAX_CONTEXT_THREADS: usize = 20;
/// Settings keys (the local store's settings table; never synced).
const HISTORY_KEY: &str = "ui.quick_prompt.history";
const DOC_KEY: &str = "ui.quick_prompt.doc";
const HISTORY_MAX: usize = 30;
const ROW_HEIGHT: f32 = 44.;
const COMMAND_ROW_HEIGHT: f32 = 32.;

// ---------------------------------------------------------------------------
// Opening
// ---------------------------------------------------------------------------

/// The shell's `cmd-p`: open the bar, or close it when it is open. Does
/// nothing while a view that owns typing has the keyboard (the composer,
/// Settings, sign-in, an agent's confirmation), like the other overlays
/// would not take over there.
pub fn toggle(shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) {
    match shell.overlay() {
        Some(OverlayKind::QuickPrompt) => {
            shell.close_overlay(window, cx);
            return;
        }
        Some(
            OverlayKind::Composer
            | OverlayKind::Settings
            | OverlayKind::AddAccount
            | OverlayKind::McpConfirm,
        ) => return,
        _ => {}
    }
    // The inline reply in the reader is a composer too.
    let composing = window
        .context_stack()
        .iter()
        .any(|context| context.contains(keymap::context::COMPOSER));
    if composing {
        return;
    }
    let context = PromptContext::capture(shell, window, cx);
    let view = cx.new(|cx| QuickPrompt::new(context, window, cx));
    shell.open_overlay(
        OverlayKind::QuickPrompt,
        ModalPlacement::Top,
        view,
        window,
        cx,
    );
}

/// What the user was looking at when the bar opened.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptContext {
    /// "Inbox", "Search: invoices", "Canvas", a label or a person.
    pub place: String,
    pub pane: Option<Pane>,
    pub selected: Vec<ThreadKey>,
    pub open: Option<ThreadKey>,
    pub cursor: Option<ThreadKey>,
}

impl PromptContext {
    pub fn capture(shell: &Shell, window: &Window, cx: &App) -> Self {
        let mailbox = shell.mailbox().read(cx);
        let canvas = shell.is_canvas_open();
        Self {
            place: if canvas {
                "Canvas".to_owned()
            } else {
                mailbox.title()
            },
            pane: shell.focused_pane(window, cx),
            selected: mailbox.selection().to_vec(),
            // In the Canvas only a selection is "this"; the list behind it
            // is not on screen.
            open: mailbox.open_thread().cloned().filter(|_| !canvas),
            cursor: mailbox.cursor().cloned().filter(|_| !canvas),
        }
    }

    /// The conversations "this" and "these" mean, and how they are chosen:
    /// the selection, else the open conversation, else the highlighted one.
    pub fn conversations(&self) -> (&'static str, Vec<ThreadKey>) {
        if !self.selected.is_empty() {
            let keys = self
                .selected
                .iter()
                .take(MAX_CONTEXT_THREADS)
                .cloned()
                .collect();
            return ("selected", keys);
        }
        if let Some(open) = &self.open
            && self.pane != Some(Pane::ThreadList)
        {
            return ("open", vec![open.clone()]);
        }
        match self.cursor.clone().or_else(|| self.open.clone()) {
            Some(key) => ("highlighted", vec![key]),
            None => ("", Vec::new()),
        }
    }

    /// The one conversation a "reply …" answers, if there is exactly one.
    pub fn reply_target(&self) -> Option<ThreadKey> {
        let (_, keys) = self.conversations();
        match keys.as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        }
    }

    /// The block put just above the question on the page. It names the
    /// place and links the conversations; no mail text (the engine reads
    /// the linked conversations itself, fenced and with codes removed).
    pub fn block(&self, accounts: &[Account]) -> Option<Block> {
        let (kind, keys) = self.conversations();
        if self.place.trim().is_empty() && keys.is_empty() {
            return None;
        }
        let mut spans = vec![Span::plain(format!(
            "Context of the request below: the user is in {}.",
            self.place.trim()
        ))];
        if !keys.is_empty() {
            let noun = if keys.len() == 1 {
                "conversation"
            } else {
                "conversations"
            };
            spans.push(Span::plain(format!(
                " \"This\" or \"these\" means the {} {kind} {noun}: ",
                keys.len()
            )));
            for (ix, key) in keys.iter().enumerate() {
                if ix > 0 {
                    spans.push(Span::plain(", "));
                }
                let mut link = Span::plain(format!("conversation {}", ix + 1));
                link.link = Some(InlineLink::Thread {
                    thread: MailRef {
                        account: accounts
                            .iter()
                            .find(|a| a.id == key.account_id)
                            .map(|a| a.email.clone())
                            .unwrap_or_default(),
                        account_id: Some(key.account_id),
                        thread: key.thread_id.clone(),
                        message: None,
                    },
                });
                spans.push(link);
            }
            spans.push(Span::plain("."));
        }
        Some(Block::Paragraph { text: spans })
    }
}

/// Why the assistant cannot be used right now (`None`: it can, or it is
/// still being checked).
pub fn assistant_issue(cx: &App) -> Option<String> {
    if crate::ui::canvas::canvas(cx).is_none() {
        return Some("Canvas, which runs the assistant, is not available.".to_owned());
    }
    if let Some(status) = ai_status(cx)
        && let Some((headline, _)) = unavailable_reason(&status)
    {
        return Some(headline.to_owned());
    }
    if let Some(hub) = crate::ui::canvas::hub(cx) {
        let hub = hub.read(cx);
        if !hub.enabled() {
            return Some("Canvas is turned off.".to_owned());
        }
        if let Some(message) = hub.unavailable() {
            return Some(message.to_owned());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// Where one question to the assistant is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The page and the question are being written.
    Starting,
    Running,
    /// Stop was asked; the engine has not confirmed yet.
    Stopping,
    Done,
    Cancelled,
    Failed(String),
}

impl Phase {
    pub fn is_running(&self) -> bool {
        matches!(self, Phase::Starting | Phase::Running | Phase::Stopping)
    }
}

/// A conversation the agent named, resolved against this app's accounts.
#[derive(Clone, Debug)]
pub struct Found {
    pub thread: FoundThread,
    pub key: Option<ThreadKey>,
    pub summary: Option<ThreadSummary>,
}

impl Found {
    pub fn subject(&self) -> String {
        let subject = self
            .summary
            .as_ref()
            .map(|s| s.subject.clone())
            .or_else(|| self.thread.snapshot.as_ref().map(|s| s.subject.clone()))
            .unwrap_or_default();
        if subject.trim().is_empty() {
            "(no subject)".to_owned()
        } else {
            subject
        }
    }
}

/// One question and what the agent did with it.
struct Turn {
    prompt: String,
    anchor: BlockId,
    doc: Option<DocId>,
    run: Option<RunId>,
    phase: Phase,
    answer: Answer,
    found: Vec<Found>,
    actions: Vec<StoredAction>,
    reveal: StreamReveal,
}

/// A row that `enter` (or a click) acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    /// A conversation: the agent's, else a search result.
    Thread(usize),
    /// A command (offered without the assistant).
    Command(usize),
}

pub struct QuickPrompt {
    input: Entity<TextInput>,
    results_focus: FocusHandle,
    window: AnyWindowHandle,
    mailbox: Entity<Mailbox>,
    context: PromptContext,
    /// Why the assistant cannot be used (checked at open and after a
    /// failed run).
    issue: Option<String>,
    route: Route,
    // ---- the search fast path ----
    results: Vec<ThreadSummary>,
    /// The search for the current text has answered.
    searched: bool,
    supersede: Arc<Supersede>,
    search_task: Task<()>,
    // ---- commands, without the assistant ----
    all_commands: Vec<EffectiveShortcut>,
    commands: Vec<usize>,
    // ---- the assistant ----
    turns: Vec<Turn>,
    reloading: bool,
    reload_again: bool,
    thinking_since: Option<Instant>,
    translating: Option<RunHandle>,
    // ---- rows and keys ----
    selected: usize,
    history: Vec<String>,
    history_at: Option<usize>,
    scroll: ScrollHandle,
    opened: Instant,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for QuickPrompt {}

impl Focusable for QuickPrompt {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl QuickPrompt {
    pub fn new(context: PromptContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        local::ensure_bound(cx);
        let mailbox = AppState::mailbox(cx);
        let input = cx.new(|cx| {
            TextInput::multi_line(window, cx)
                .placeholder(PLACEHOLDER)
                .labelled("Ask or search")
                .max_height(px(96.))
        });
        let mut subscriptions = vec![cx.subscribe_in(&input, window, Self::on_input_event)];
        if let Some(hub) = crate::ui::canvas::hub(cx) {
            subscriptions.push(cx.subscribe(&hub, |this, _, event: &CanvasEvent, cx| {
                this.on_canvas_event(event, cx);
            }));
        }
        let own = keymap::ToggleQuickPrompt.name();
        let mut all_commands: Vec<EffectiveShortcut> = Vec::new();
        for command in keymap::effective_commands() {
            let name = command.action().name();
            let duplicate = all_commands
                .iter()
                .any(|seen| seen.title == command.title && seen.action().name() == name);
            if name != own && name != keymap::Quit.name() && !duplicate {
                all_commands.push(command);
            }
        }
        // The prompts typed before, off the UI thread.
        let store = AppState::store(cx);
        cx.spawn(async move |this, cx| {
            let history = cx
                .background_spawn(async move { load_history(store.as_ref()) })
                .await;
            this.update(cx, |this, cx| {
                this.history = history;
                cx.notify();
            })
            .ok();
        })
        .detach();
        let supersede = Arc::new(Supersede::new());
        {
            let supersede = supersede.clone();
            cx.on_release(move |_, _| supersede.cancel()).detach();
        }
        Self {
            input,
            results_focus: cx.focus_handle(),
            window: window.window_handle(),
            mailbox,
            context,
            issue: assistant_issue(cx),
            route: Route::Empty,
            results: Vec::new(),
            searched: false,
            supersede,
            search_task: Task::ready(()),
            all_commands,
            commands: Vec::new(),
            turns: Vec::new(),
            reloading: false,
            reload_again: false,
            thinking_since: None,
            translating: None,
            selected: 0,
            history: Vec::new(),
            history_at: None,
            scroll: ScrollHandle::new(),
            opened: motion::now(cx),
            _subscriptions: subscriptions,
        }
    }

    // ---- reading (tests) ----

    pub fn input(&self) -> &Entity<TextInput> {
        &self.input
    }
    pub fn context(&self) -> &PromptContext {
        &self.context
    }
    pub fn route(&self) -> Route {
        self.route
    }
    /// Why the assistant cannot be used, if it cannot.
    pub fn issue(&self) -> Option<&str> {
        self.issue.as_deref()
    }
    /// The local search results listed.
    pub fn results(&self) -> &[ThreadSummary] {
        &self.results
    }
    /// The titles of the command rows.
    pub fn command_titles(&self) -> Vec<&'static str> {
        self.commands
            .iter()
            .map(|&ix| self.all_commands[ix].title)
            .collect()
    }
    pub fn history(&self) -> &[String] {
        &self.history
    }
    pub fn selected(&self) -> usize {
        self.selected
    }
    pub fn results_focused(&self, window: &Window) -> bool {
        self.results_focus.is_focused(window)
    }
    /// The latest question to the assistant, if any.
    pub fn question(&self) -> Option<&str> {
        self.turns.last().map(|turn| turn.prompt.as_str())
    }
    /// The run answering the latest question, once started.
    pub fn run(&self) -> Option<RunId> {
        self.turns.last().and_then(|turn| turn.run.clone())
    }
    pub fn phase(&self) -> Option<&Phase> {
        self.turns.last().map(|turn| &turn.phase)
    }
    /// The latest answer's text (Markdown).
    pub fn answer_text(&self) -> &str {
        self.turns
            .last()
            .map_or("", |turn| turn.answer.markdown.as_str())
    }
    /// The latest answer's progress line.
    pub fn progress(&self) -> &str {
        self.turns
            .last()
            .map_or("", |turn| turn.answer.detail.as_str())
    }
    /// The conversations the latest answer named.
    pub fn found(&self) -> &[Found] {
        self.turns.last().map_or(&[], |turn| turn.found.as_slice())
    }
    /// The latest answer's actions, from the actions log.
    pub fn actions(&self) -> &[StoredAction] {
        self.turns
            .last()
            .map_or(&[], |turn| turn.actions.as_slice())
    }
    pub fn is_running(&self) -> bool {
        self.turns
            .last()
            .is_some_and(|turn| turn.phase.is_running())
    }

    /// The rows `enter` can act on, in order.
    pub fn rows(&self) -> Vec<Row> {
        (0..self.thread_rows())
            .map(Row::Thread)
            .chain((0..self.commands.len()).map(Row::Command))
            .collect()
    }

    /// Whether the conversation rows are the agent's (else the search's).
    fn showing_found(&self) -> bool {
        self.turns.last().is_some_and(|turn| !turn.found.is_empty())
    }

    fn thread_rows(&self) -> usize {
        if self.showing_found() {
            self.found().len()
        } else {
            self.results.len()
        }
    }

    fn fallback(&self) -> bool {
        self.issue.is_some()
            || self
                .turns
                .last()
                .is_some_and(|turn| matches!(turn.phase, Phase::Failed(_)))
    }

    fn text(&self, cx: &App) -> String {
        self.input.read(cx).text().to_owned()
    }

    // ---- typing ----

    fn on_input_event(
        &mut self,
        _: &Entity<TextInput>,
        event: &TextInputEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *event == TextInputEvent::Changed {
            // Typing over a recalled prompt starts afresh.
            let text = self.input.read(cx).text();
            if self
                .history_at
                .and_then(|ix| self.history.get(ix))
                .map(String::as_str)
                != Some(text)
            {
                self.history_at = None;
            }
            self.text_changed(cx);
        }
    }

    fn text_changed(&mut self, cx: &mut Context<Self>) {
        let text = self.text(cx);
        self.route = route::route(&text, self.issue.is_none());
        self.selected = 0;
        self.commands = if self.fallback() {
            rank_commands(&self.all_commands, text.trim())
        } else {
            Vec::new()
        };
        match self.route {
            Route::Search => self.search(text.trim().to_owned(), cx),
            _ => {
                // Searching an instruction for its words finds noise.
                self.supersede.cancel();
                self.search_task = Task::ready(());
                if !self.fallback() {
                    self.results.clear();
                    self.searched = false;
                }
            }
        }
        cx.notify();
    }

    /// The fast path: the local full-text search, off the UI thread, the
    /// previous keystroke's search interrupted.
    fn search(&mut self, query: String, cx: &mut Context<Self>) {
        let run = self.supersede.begin();
        let supersede = self.supersede.clone();
        let store = AppState::store(cx);
        let scope = self.mailbox.read(cx).scope();
        self.searched = false;
        self.search_task = cx.spawn(async move |this, cx| {
            let cancel = run.cancel.clone();
            let found = cx
                .background_spawn(async move {
                    store
                        .list_threads_cancellable(
                            &ThreadQuery::new(scope, MailboxView::Search(query)),
                            &PageRequest::top(SEARCH_LIMIT),
                            &cancel,
                        )
                        .map(|page| page.threads)
                })
                .await;
            this.update(cx, |this, cx| {
                if !supersede.is_current(&run) {
                    return;
                }
                match found {
                    Ok(threads) => this.results = threads,
                    Err(romail_core::Error::Cancelled) => return,
                    Err(_) => this.results.clear(),
                }
                this.searched = true;
                this.selected = this.selected.min(this.rows().len().saturating_sub(1));
                cx.notify();
            })
            .ok();
        });
    }

    // ---- keys ----

    fn submit(&mut self, _: &PromptSubmit, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.text(cx).trim().to_owned();
        let ai = self.issue.is_none();
        match self.route {
            Route::Empty => {
                if !self.rows().is_empty() {
                    self.activate(window, cx);
                }
            }
            Route::Search => {
                if !self.rows().is_empty() {
                    remember(&mut self.history, &text, cx);
                    self.activate(window, cx);
                } else if ai && self.searched {
                    // Nothing in the mail: maybe the assistant knows.
                    self.ask(text, cx);
                }
            }
            Route::Reply => match self.context.reply_target() {
                Some(thread) if ai => self.draft_reply(thread, text, window, cx),
                _ => self.ask(text, cx),
            },
            Route::Ask => self.ask(text, cx),
        }
    }

    fn on_up(&mut self, _: &ti::Up, _: &mut Window, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        let text = input.text().to_owned();
        let on_first_line = !text[..input.cursor()].contains('\n');
        let recalled = self
            .history_at
            .is_some_and(|ix| self.history.get(ix) == Some(&text));
        if (text.is_empty() || recalled) && on_first_line {
            let next = self.history_at.map_or(0, |ix| ix + 1);
            if next < self.history.len() {
                cx.stop_propagation();
                self.recall(Some(next), cx);
            } else if recalled {
                cx.stop_propagation();
            }
        }
    }

    fn on_down(&mut self, _: &ti::Down, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        let on_last_line = !input.text()[input.cursor()..].contains('\n');
        if !on_last_line {
            return;
        }
        if let Some(ix) = self.history_at {
            cx.stop_propagation();
            self.recall(ix.checked_sub(1), cx);
            return;
        }
        if !self.rows().is_empty() {
            cx.stop_propagation();
            self.selected = 0;
            window.focus(&self.results_focus, cx);
            self.announce_selected(cx);
            cx.notify();
        }
    }

    /// Put history entry `ix` (or nothing: back to an empty field) in the
    /// field.
    fn recall(&mut self, ix: Option<usize>, cx: &mut Context<Self>) {
        let text = ix
            .and_then(|ix| self.history.get(ix).cloned())
            .unwrap_or_default();
        self.history_at = ix;
        let end = text.len();
        self.input.update(cx, |input, cx| {
            input.set_text(text, cx);
            input.set_selection(end..end, cx);
        });
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        let count = self.rows().len();
        if count > 0 {
            self.selected = (self.selected + 1).min(count - 1);
            self.announce_selected(cx);
            cx.notify();
        }
    }

    fn select_prev(&mut self, _: &SelectPrev, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected == 0 {
            // Above the first row: back to typing.
            self.input.read(cx).focus_handle(cx).focus(window, cx);
        } else {
            self.selected -= 1;
            self.announce_selected(cx);
        }
        cx.notify();
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.activate(window, cx);
    }

    /// A letter typed while the rows have the keyboard goes to the field.
    fn on_results_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keystroke = &event.keystroke;
        if keystroke.modifiers.platform || keystroke.modifiers.control {
            return;
        }
        let Some(typed) = keystroke.key_char.clone() else {
            return;
        };
        if typed.chars().any(char::is_control) {
            return;
        }
        cx.stop_propagation();
        let focus = self.input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.input.update(cx, |input, cx| input.insert(&typed, cx));
    }

    fn on_cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if !self.stop(cx) {
            cx.emit(DismissEvent);
        }
    }

    fn on_stop(&mut self, _: &PromptStop, _: &mut Window, cx: &mut Context<Self>) {
        self.stop(cx);
    }

    fn announce_selected(&self, cx: &mut App) {
        if let Some(row) = self.rows().get(self.selected) {
            let text = self.row_label(*row, cx);
            crate::ui::a11y::announce(text, cx);
        }
    }

    fn row_label(&self, row: Row, cx: &App) -> SharedString {
        match row {
            Row::Thread(ix) if self.showing_found() => self
                .found()
                .get(ix)
                .map(|found| found.subject())
                .unwrap_or_default()
                .into(),
            Row::Thread(ix) => self
                .results
                .get(ix)
                .map(|summary| {
                    let me = self
                        .mailbox
                        .read(cx)
                        .account(summary.key.account_id)
                        .map(|a| a.email.clone());
                    format!(
                        "{}, {}",
                        format::participants(
                            &summary.participants,
                            summary.message_count,
                            me.as_deref()
                        ),
                        summary.subject
                    )
                })
                .unwrap_or_default()
                .into(),
            Row::Command(ix) => self
                .commands
                .get(ix)
                .map(|&c| self.all_commands[c].title)
                .unwrap_or_default()
                .into(),
        }
    }

    // ---- acting on rows ----

    /// Do what the selected row stands for, and close.
    fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows().get(self.selected).copied() else {
            return;
        };
        match row {
            Row::Thread(ix) => {
                let key = if self.showing_found() {
                    self.found().get(ix).and_then(|found| found.key.clone())
                } else {
                    self.results.get(ix).map(|summary| summary.key.clone())
                };
                let Some(key) = key else {
                    toast::show(
                        Toast::warning("That conversation's account is not here"),
                        cx,
                    );
                    return;
                };
                let search_hit = !self.showing_found();
                cx.emit(DismissEvent);
                self.open_conversation(key, search_hit, window, cx);
            }
            Row::Command(ix) => {
                let Some(action) = self
                    .commands
                    .get(ix)
                    .map(|&c| self.all_commands[c].action())
                else {
                    return;
                };
                run_command(action, window, cx);
            }
        }
    }

    /// The one place the bar opens a conversation: in the reader, with the
    /// list selecting it and scrolled to it. A local search hit keeps the
    /// list's view (as the search bar does), unless the Canvas is on
    /// screen; a conversation the agent named may switch the list to a
    /// view that holds it.
    fn open_conversation(
        &self,
        key: ThreadKey,
        search_hit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if search_hit && self.context.place != "Canvas" {
            crate::ui::command_palette::open_search_result(&self.mailbox, key, window, cx);
        } else {
            with_shell(window, cx, move |shell, window, cx| {
                shell.open_thread(key, false, window, cx);
            });
        }
    }

    /// "Show all in list": the search's results, or the assistant's
    /// question turned into a search, in the thread list.
    fn show_all(&mut self, _: &PromptShowAll, window: &mut Window, cx: &mut Context<Self>) {
        if self.showing_found() {
            if let Some(prompt) = self.question().map(str::to_owned) {
                self.translate(prompt, cx);
            }
            return;
        }
        let text = self.text(cx).trim().to_owned();
        if text.is_empty() || self.route != Route::Search && !self.fallback() {
            return;
        }
        remember(&mut self.history, &text, cx);
        cx.emit(DismissEvent);
        crate::ui::search::show_in_list(&text, cx);
        with_shell(window, cx, |shell, window, cx| {
            shell.focus_pane(Pane::ThreadList, window, cx);
        });
    }

    /// Turn the question into a search with the AI engine (the search
    /// bar's natural-language path) and show it in the list, where its
    /// query is the list's title.
    fn translate(&mut self, request: String, cx: &mut Context<Self>) {
        if self.translating.is_some() {
            return;
        }
        let task = AiTask::SearchQuery {
            request,
            today: Timestamp::now(),
            labels: Vec::new(),
        };
        self.translating = Some(ai_run::start(
            cx,
            AppState::ai(cx),
            move || Ok(AiRequest::new(task)),
            |this: &mut Self, event, cx| this.on_translated(event, cx),
        ));
        cx.notify();
    }

    fn on_translated(&mut self, event: AiEvent, cx: &mut Context<Self>) {
        if crate::ui::ai_panel::AiRunState::after(&event).is_none() {
            return;
        }
        self.translating = None;
        // Model output is untrusted: used only when it reads as a query,
        // and then shown as the list's title.
        let query = match event {
            AiEvent::Done {
                output: AiOutput::SearchQuery { query },
            } => query.trim().to_owned(),
            _ => String::new(),
        };
        if query.is_empty() || SearchQuery::parse(&query).is_empty() {
            toast::show(Toast::warning("That could not be turned into a search"), cx);
            cx.notify();
            return;
        }
        cx.emit(DismissEvent);
        crate::ui::search::show_in_list(&query, cx);
        let window = self.window;
        cx.defer(move |cx| {
            window
                .update(cx, |_, window, cx| {
                    if let Some(Some(shell)) = window.root::<Shell>() {
                        shell.update(cx, |shell, cx| {
                            shell.focus_pane(Pane::ThreadList, window, cx);
                        });
                    }
                })
                .ok();
        });
    }

    /// The existing draft path: a composer with the assistant's reply to
    /// `thread`, following the user's words, to review and send.
    fn draft_reply(
        &mut self,
        thread: ThreadKey,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        remember(&mut self.history, &prompt, cx);
        cx.emit(DismissEvent);
        with_shell(window, cx, move |shell, window, cx| {
            crate::ui::ai_panel::compose::open_reply(shell, thread, Some(prompt), window, cx);
        });
    }

    /// "Open in assistant": the questions and answers of this bar, in the
    /// assistant panel, where follow-ups carry them as history.
    fn open_in_assistant(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let exchanges: Vec<Exchange> = self
            .turns
            .iter()
            .filter(|turn| !turn.phase.is_running())
            .map(|turn| Exchange {
                question: turn.prompt.clone(),
                answer: transcript(turn),
                state: match &turn.phase {
                    Phase::Failed(message) => {
                        crate::ui::ai_panel::AiRunState::Failed(message.clone())
                    }
                    Phase::Cancelled => crate::ui::ai_panel::AiRunState::Cancelled,
                    _ => crate::ui::ai_panel::AiRunState::Done,
                },
            })
            .collect();
        if exchanges.is_empty() {
            return;
        }
        cx.emit(DismissEvent);
        with_shell(window, cx, move |shell, window, cx| {
            shell.ai_panel().clone().update(cx, |panel, cx| {
                panel.continue_conversation(exchanges, cx);
            });
            shell.focus_pane(Pane::AiPanel, window, cx);
        });
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
        with_shell(window, cx, |shell, window, cx| {
            shell.open_settings_page(SettingsPage::Assistant, window, cx);
        });
    }

    // ---- the assistant ----

    /// Ask the Canvas agent `prompt`, with the context, on the quick
    /// prompts page.
    fn ask(&mut self, prompt: String, cx: &mut Context<Self>) {
        let prompt = prompt.trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        let Some(canvas) = crate::ui::canvas::canvas(cx).filter(|_| self.issue.is_none()) else {
            return;
        };
        remember(&mut self.history, &prompt, cx);
        self.stop(cx);
        let anchor = BlockId::mint();
        let context = self.context.block(self.mailbox.read(cx).accounts());
        self.turns.push(Turn {
            prompt: prompt.clone(),
            anchor: anchor.clone(),
            doc: None,
            run: None,
            phase: Phase::Starting,
            answer: Answer::default(),
            found: Vec::new(),
            actions: Vec::new(),
            reveal: StreamReveal::new(),
        });
        // The field is free for the next question; `up` brings this one back.
        self.input.update(cx, |input, cx| input.clear(cx));
        self.history_at = None;
        self.results.clear();
        self.commands.clear();
        self.route = Route::Empty;
        self.selected = 0;
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        let store = AppState::store(cx);
        let started = cx.background_spawn(async move {
            let doc = quick_doc(canvas.as_ref(), store.as_ref())?;
            let mut blocks = Vec::new();
            if let Some(context) = context {
                blocks.push((None, context));
            }
            blocks.push((
                Some(anchor.clone()),
                Block::Ask {
                    prompt: prompt.clone(),
                    run: None,
                },
            ));
            canvas.apply_user_ops(
                &doc,
                vec![CanvasOp::Insert {
                    position: Position::End,
                    blocks,
                }],
            )?;
            let run = canvas.start_run(&doc, RunKind::Ask { prompt, anchor })?;
            Ok::<_, romail_core::Error>((doc, run))
        });
        cx.spawn(async move |this, cx| {
            let result = started.await;
            this.update(cx, |this, cx| {
                let Some(turn) = this.turns.last_mut() else {
                    return;
                };
                match result {
                    Ok((doc, run)) => {
                        turn.doc = Some(doc);
                        turn.run = Some(run);
                        if turn.phase == Phase::Starting {
                            turn.phase = Phase::Running;
                        }
                        this.reload(cx);
                    }
                    Err(error) => {
                        turn.phase =
                            Phase::Failed(format!("The assistant could not start: {error}"));
                        this.after_failure(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Stop the running question. Returns whether one was running.
    fn stop(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(turn) = self.turns.last_mut() else {
            return false;
        };
        if !turn.phase.is_running() {
            return false;
        }
        match turn.run.clone() {
            Some(run) => {
                turn.phase = Phase::Stopping;
                if let Some(canvas) = crate::ui::canvas::canvas(cx) {
                    cx.background_spawn(async move {
                        if let Err(error) = canvas.cancel_run(&run) {
                            tracing::debug!(%error, "quick prompt: cancel");
                        }
                    })
                    .detach();
                }
            }
            // Not started yet: whatever arrives for it is ignored.
            None => turn.phase = Phase::Cancelled,
        }
        cx.notify();
        true
    }

    fn after_failure(&mut self, cx: &mut Context<Self>) {
        // A failed run: the fallback (search, commands) for its words.
        if let Some(prompt) = self.question().map(str::to_owned) {
            self.commands = rank_commands(&self.all_commands, &prompt);
            self.search(prompt, cx);
        }
    }

    fn on_canvas_event(&mut self, event: &CanvasEvent, cx: &mut Context<Self>) {
        let Some(turn) = self.turns.last_mut() else {
            return;
        };
        let doc = turn.doc.clone();
        let mine = |id: &DocId| doc.as_ref() == Some(id);
        match event {
            CanvasEvent::DocChanged { doc, .. } | CanvasEvent::ActionRecorded { doc, .. }
                if mine(doc) =>
            {
                self.reload(cx)
            }
            CanvasEvent::RunChanged { run, .. } if turn.run.as_ref() == Some(run) => {
                self.reload(cx)
            }
            CanvasEvent::RunProgress { run, detail, .. } if turn.run.as_ref() == Some(run) => {
                turn.answer.detail = detail.clone();
                cx.notify();
            }
            CanvasEvent::AgentUnavailable { message } if turn.phase.is_running() => {
                self.issue = Some(message.clone());
                cx.notify();
            }
            _ => {}
        }
    }

    /// Read the latest question's answer, its conversations and actions
    /// from the engine (one read at a time; changes meanwhile ask for
    /// another).
    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(turn) = self.turns.last() else {
            return;
        };
        let (Some(doc), Some(canvas)) = (turn.doc.clone(), crate::ui::canvas::canvas(cx)) else {
            return;
        };
        if self.reloading {
            self.reload_again = true;
            return;
        }
        self.reloading = true;
        let anchor = turn.anchor.clone();
        let known_run = turn.run.clone();
        let store = AppState::store(cx);
        let accounts: Vec<Account> = self.mailbox.read(cx).accounts().to_vec();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    load_turn(
                        canvas.as_ref(),
                        store.as_ref(),
                        &accounts,
                        &doc,
                        &anchor,
                        known_run,
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                this.reloading = false;
                if let Some(turn) = this.turns.last_mut()
                    && let Ok(loaded) = loaded
                    && loaded.anchor == turn.anchor
                {
                    turn.run = loaded.run.or(turn.run.take());
                    turn.answer = loaded.answer;
                    turn.found = loaded.found;
                    turn.actions = loaded.actions;
                    let failed_before = matches!(turn.phase, Phase::Failed(_));
                    turn.phase = phase_after(&turn.phase, turn.answer.state.as_ref());
                    if !failed_before && matches!(turn.phase, Phase::Failed(_)) {
                        this.after_failure(cx);
                    }
                    let rows = this.rows().len();
                    this.selected = this.selected.min(rows.saturating_sub(1));
                }
                if std::mem::take(&mut this.reload_again) {
                    this.reload(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// One-key undo of something the agent did.
    fn undo(&mut self, action: ActionId, cx: &mut Context<Self>) {
        let Some(canvas) = crate::ui::canvas::canvas(cx) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { canvas.undo_action(action) })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        if let Some(stored) = this
                            .turns
                            .iter_mut()
                            .flat_map(|turn| turn.actions.iter_mut())
                            .find(|stored| stored.id == action)
                        {
                            stored.undone_at = Some(Timestamp::now());
                        }
                        toast::show(Toast::success("Undone"), cx);
                    }
                    Err(error) => {
                        toast::show(Toast::error(format!("Could not undo: {error}")), cx);
                    }
                }
                this.reload(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

/// The phase once the run's status block says `state`.
fn phase_after(phase: &Phase, state: Option<&AgentState>) -> Phase {
    match state {
        Some(AgentState::Done) => Phase::Done,
        Some(AgentState::Cancelled) => Phase::Cancelled,
        Some(AgentState::Failed { message }) => Phase::Failed(message.clone()),
        Some(AgentState::Queued | AgentState::Thinking | AgentState::Working { .. })
            if *phase == Phase::Starting =>
        {
            Phase::Running
        }
        _ => phase.clone(),
    }
}

/// What a reload read.
struct Loaded {
    anchor: BlockId,
    run: Option<RunId>,
    answer: Answer,
    found: Vec<Found>,
    actions: Vec<StoredAction>,
}

/// Blocking: read the run that answers `anchor` in `doc`.
fn load_turn(
    canvas: &dyn Canvas,
    store: &dyn MailStore,
    accounts: &[Account],
    doc: &DocId,
    anchor: &BlockId,
    known_run: Option<RunId>,
) -> romail_core::Result<Loaded> {
    let snapshot = canvas
        .doc(doc)?
        .ok_or_else(|| romail_core::Error::not_found("the quick prompts page"))?;
    let run = known_run.or_else(|| answer::run_of(&snapshot, anchor));
    let Some(run) = run else {
        return Ok(Loaded {
            anchor: anchor.clone(),
            run: None,
            answer: Answer::default(),
            found: Vec::new(),
            actions: Vec::new(),
        });
    };
    let answer = answer::extract(&snapshot, &run);
    let actions = canvas
        .actions(doc)?
        .into_iter()
        .filter(|action| action.run == run)
        .collect();
    let keys: Vec<Option<ThreadKey>> = answer
        .threads
        .iter()
        .map(|thread| canvas_model::thread_key(&thread.mail, accounts))
        .collect();
    let wanted: Vec<ThreadKey> = keys.iter().flatten().cloned().collect();
    let summaries = store.get_thread_summaries(&wanted).unwrap_or_default();
    let found = answer
        .threads
        .iter()
        .zip(keys)
        .map(|(thread, key)| Found {
            summary: key
                .as_ref()
                .and_then(|key| summaries.iter().find(|s| &s.key == key).cloned()),
            thread: thread.clone(),
            key,
        })
        .collect();
    Ok(Loaded {
        anchor: anchor.clone(),
        run: Some(run),
        answer,
        found,
        actions,
    })
}

/// Blocking: the page the questions are asked on, made the first time.
fn quick_doc(canvas: &dyn Canvas, store: &dyn MailStore) -> romail_core::Result<DocId> {
    if let Some(id) = store
        .get_setting(DOC_KEY)?
        .filter(|id| !id.trim().is_empty())
    {
        let id = DocId(id);
        if canvas.doc(&id)?.is_some() {
            return Ok(id);
        }
    }
    let doc = canvas.new_page(DOC_TITLE)?;
    store.set_setting(DOC_KEY, &doc.id.0)?;
    Ok(doc.id)
}

/// The answer as text for the assistant panel: what it said, the
/// conversations it found and what it did.
fn transcript(turn: &Turn) -> String {
    let mut out = turn.answer.markdown.trim().to_owned();
    if !turn.found.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        for found in &turn.found {
            let people = found
                .summary
                .as_ref()
                .and_then(|s| s.participants.first().map(|a| a.display().to_owned()))
                .or_else(|| {
                    found
                        .thread
                        .snapshot
                        .as_ref()
                        .and_then(|s| s.people.first().cloned())
                })
                .unwrap_or_default();
            if people.is_empty() {
                out.push_str(&format!("- {}\n", found.subject()));
            } else {
                out.push_str(&format!("- **{people}**: {}\n", found.subject()));
            }
        }
    }
    let done: Vec<String> = turn
        .actions
        .iter()
        .map(|action| {
            let summary = action_summary(&action.record);
            if action.undone_at.is_some() {
                format!("- {summary} (undone)")
            } else {
                format!("- {summary}")
            }
        })
        .collect();
    if !done.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str("**Done**\n");
        out.push_str(&done.join("\n"));
    }
    if out.trim().is_empty() {
        "No answer.".to_owned()
    } else {
        out
    }
}

fn action_summary(record: &ActionRecord) -> String {
    match record {
        ActionRecord::Mail(mail) => mail.summary.clone(),
        ActionRecord::Shell { command, .. } => format!("Ran `{command}`"),
        ActionRecord::File { summary, .. } => summary.clone(),
    }
}

/// Run a command the way the palette does: after the bar has closed, from
/// wherever focus went back to, so "Archive" acts on what was in view.
fn run_command(action: Box<dyn Action>, window: &mut Window, cx: &mut Context<QuickPrompt>) {
    let name = action.name();
    crate::ui::command_palette::recent::init(cx)
        .update(cx, |recents, _| recents.note_command(name));
    cx.emit(DismissEvent);
    window.defer(cx, move |window, cx| window.dispatch_action(action, cx));
}

/// The commands that match `query` best (fuzzy, as in the palette).
fn rank_commands(commands: &[EffectiveShortcut], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(i32, usize)> = commands
        .iter()
        .enumerate()
        .filter_map(|(ix, command)| {
            fuzzy::match_query(query, command.title, command.section.title())
                .map(|found| (found.score, ix))
        })
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored
        .into_iter()
        .take(MAX_COMMANDS)
        .map(|(_, ix)| ix)
        .collect()
}

// ---- history (local) ----

fn load_history(store: &dyn MailStore) -> Vec<String> {
    match store.get_setting(HISTORY_KEY) {
        Ok(Some(raw)) => {
            let mut entries: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
            entries.retain(|entry| !entry.trim().is_empty());
            entries.truncate(HISTORY_MAX);
            entries
        }
        _ => Vec::new(),
    }
}

/// Put `prompt` first in the history and save it in the local store.
fn remember(history: &mut Vec<String>, prompt: &str, cx: &mut App) {
    if !crate::ui::search::history::push(history, prompt) {
        return;
    }
    history.truncate(HISTORY_MAX);
    let Ok(raw) = serde_json::to_string(&*history) else {
        return;
    };
    let store = AppState::store(cx);
    cx.background_spawn(async move {
        if let Err(error) = store.set_setting(HISTORY_KEY, &raw) {
            tracing::debug!(%error, "quick prompt: history not saved");
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/// What one conversation row shows: people, subject, second line, date,
/// unread, and the conversation it opens.
type RowText = (
    String,
    String,
    String,
    Option<Timestamp>,
    bool,
    Option<ThreadKey>,
);

impl QuickPrompt {
    fn render_thread_rows(&self, focused: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = Theme::get(cx).clone();
        let now = Timestamp::now();
        let mailbox = self.mailbox.read(cx);
        let several = mailbox.accounts().len() > 1;
        let count = self.thread_rows();
        let rows: Vec<RowText> = if self.showing_found() {
            self.found()
                .iter()
                .map(|found| {
                    let people = match &found.summary {
                        Some(summary) => format::participants(
                            &summary.participants,
                            summary.message_count,
                            mailbox
                                .account(summary.key.account_id)
                                .map(|a| a.email.as_str()),
                        ),
                        None => found
                            .thread
                            .snapshot
                            .as_ref()
                            .map(|s| s.people.join(", "))
                            .unwrap_or_default(),
                    };
                    let second = if found.thread.note.trim().is_empty() {
                        found
                            .summary
                            .as_ref()
                            .map(|s| s.snippet.clone())
                            .or_else(|| found.thread.snapshot.as_ref().map(|s| s.snippet.clone()))
                            .unwrap_or_default()
                    } else {
                        found.thread.note.clone()
                    };
                    let date = found
                        .summary
                        .as_ref()
                        .map(|s| s.last_date)
                        .or_else(|| found.thread.snapshot.as_ref().and_then(|s| s.last_date));
                    let unread = found
                        .summary
                        .as_ref()
                        .map(|s| s.unread)
                        .or_else(|| found.thread.snapshot.as_ref().map(|s| s.unread))
                        .unwrap_or(false);
                    (
                        people,
                        found.subject(),
                        second,
                        date,
                        unread,
                        found.key.clone(),
                    )
                })
                .collect()
        } else {
            self.results
                .iter()
                .map(|summary| {
                    let people = format::participants(
                        &summary.participants,
                        summary.message_count,
                        mailbox
                            .account(summary.key.account_id)
                            .map(|a| a.email.as_str()),
                    );
                    let subject = if summary.subject.trim().is_empty() {
                        "(no subject)".to_owned()
                    } else {
                        summary.subject.clone()
                    };
                    (
                        people,
                        subject,
                        summary.snippet.clone(),
                        Some(summary.last_date),
                        summary.unread,
                        Some(summary.key.clone()),
                    )
                })
                .collect()
        };
        rows.into_iter()
            .enumerate()
            .map(|(ix, (people, subject, second, date, unread, key))| {
                let selected = focused && ix == self.selected;
                let strong = if unread { theme.text } else { theme.text_muted };
                let account = key
                    .as_ref()
                    .and_then(|key| mailbox.account(key.account_id))
                    .cloned();
                ListRow::new(SharedString::from(format!("quick-prompt-row-{ix}")))
                    .selected(selected)
                    .label(format!("{people}, {subject}"))
                    .position(ix + 1, count)
                    .height(px(ROW_HEIGHT))
                    .leading(match (&account, several) {
                        (Some(account), true) => div()
                            .w(px(3.))
                            .h(px(28.))
                            .rounded(radius::SM)
                            .bg(theme.account_tag(account))
                            .into_any_element(),
                        _ => Icon::new(if unread {
                            IconName::Mail
                        } else {
                            IconName::MailOpen
                        })
                        .size(px(14.))
                        .color(theme.text_faint)
                        .into_any_element(),
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(1.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(space::S2)
                                    .child(
                                        div()
                                            .flex_none()
                                            .max_w(px(180.))
                                            .truncate()
                                            .text_color(strong)
                                            .when(unread, |el| el.font_weight(FontWeight::SEMIBOLD))
                                            .child(people),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(strong)
                                            .child(subject),
                                    ),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(text::SM)
                                    .text_color(theme.text_faint)
                                    .child(second),
                            ),
                    )
                    .when_some(date, |row, date| {
                        row.trailing(
                            div()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(format::list_date(date, now)),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected = ix;
                        this.activate(window, cx);
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn render_command_rows(&self, focused: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = Theme::get(cx).clone();
        let offset = self.thread_rows();
        let count = self.rows().len();
        self.commands
            .iter()
            .enumerate()
            .map(|(n, &command)| {
                let ix = offset + n;
                let shortcut = &self.all_commands[command];
                let keys = shortcut.display_keys();
                ListRow::new(SharedString::from(format!("quick-prompt-command-{n}")))
                    .selected(focused && ix == self.selected)
                    .label(shortcut.title)
                    .position(ix + 1, count)
                    .height(px(COMMAND_ROW_HEIGHT))
                    .leading(
                        Icon::new(IconName::Command)
                            .size(px(14.))
                            .color(theme.text_faint),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.text)
                            .child(shortcut.title),
                    )
                    .when(!keys.is_empty(), |row| {
                        row.trailing(KeyHint::new(keys).subtle())
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected = ix;
                        this.activate(window, cx);
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn render_actions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let actions = self.actions();
        if actions.is_empty() {
            return None;
        }
        let theme = Theme::get(cx).clone();
        let rows: Vec<AnyElement> = actions
            .iter()
            .enumerate()
            .map(|(ix, stored)| {
                let undone = stored.undone_at.is_some();
                let failed = matches!(&stored.record, ActionRecord::Mail(m) if !m.ok);
                let can_undo = !undone && !failed && stored.record.undoable();
                let id = stored.id;
                let icon = match &stored.record {
                    ActionRecord::Mail(mail) if mail.tool.contains("trash") => IconName::Trash,
                    ActionRecord::Mail(mail) if mail.tool.contains("archive") => IconName::Archive,
                    ActionRecord::Mail(mail) if mail.draft.is_some() => IconName::Compose,
                    ActionRecord::Mail(_) => IconName::Check,
                    ActionRecord::Shell { .. } => IconName::Code,
                    ActionRecord::File { .. } => IconName::File,
                };
                div()
                    .debug_selector(move || format!("quick-prompt-action-{ix}"))
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .min_h(px(30.))
                    .px(space::S2)
                    .child(Icon::new(icon).size(px(14.)).color(if failed {
                        theme.danger
                    } else {
                        theme.success
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(if undone { theme.text_faint } else { theme.text })
                            .when(undone, |el| el.line_through())
                            .child(crate::ui::a11y::text(
                                SharedString::from(format!("quick-prompt-action-{ix}")),
                                action_summary(&stored.record),
                            )),
                    )
                    .when(undone, |el| {
                        el.child(
                            div()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child("Undone"),
                        )
                    })
                    .when(can_undo, |el| {
                        el.child(
                            Button::new(
                                SharedString::from(format!("quick-prompt-undo-{ix}")),
                                "Undo",
                            )
                            .small()
                            .icon(IconName::Undo)
                            .on_click(cx.listener(move |this, _, _, cx| this.undo(id, cx))),
                        )
                    })
                    .into_any_element()
            })
            .collect();
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(section_label("Done", &theme))
                .children(rows)
                .into_any_element(),
        )
    }

    fn render_turn(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = Theme::get(cx).clone();
        let prefs = motion::prefs(cx);
        let now = motion::now(cx);
        let turn = self.turns.last_mut()?;
        let running = turn.phase.is_running();
        let text_len = turn.answer.markdown.chars().count();
        let frame = turn.reveal.step(text_len, running, now, prefs);
        let mut animating = frame.animating;
        let thinking = running && turn.answer.markdown.trim().is_empty();
        if running {
            self.thinking_since.get_or_insert(now);
        } else {
            self.thinking_since = None;
        }
        let since = self.thinking_since.unwrap_or(now);
        let working = running.then(|| {
            let label = match &turn.phase {
                Phase::Stopping => "Stopping…".to_owned(),
                _ if !turn.answer.detail.trim().is_empty() => turn.answer.detail.clone(),
                _ if thinking => "Working…".to_owned(),
                _ => "Still working…".to_owned(),
            };
            let highlights = if prefs.reduce_motion {
                Vec::new()
            } else {
                animating = true;
                stream::shimmer(&label, now, since, theme.text_faint, theme.text)
            };
            div()
                .flex()
                .items_center()
                .gap(space::S2)
                .text_size(text::SM)
                .text_color(theme.text_faint)
                .child(
                    Icon::new(IconName::Sparkles)
                        .size(px(12.))
                        .color(theme.accent),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .a11y_text("quick-prompt-working", label.clone())
                        .debug_selector(|| "quick-prompt-working".into())
                        .child(StyledText::new(label).with_highlights(highlights)),
                )
                .child(KeyHint::new(keymap::display_keys("cmd-.")).subtle())
        });
        let note = match &turn.phase {
            Phase::Cancelled => Some(("Stopped.".to_owned(), theme.text_faint)),
            Phase::Failed(message) => Some((message.clone(), theme.danger)),
            _ => None,
        };
        let question = turn.prompt.clone();
        let markdown = turn.answer.markdown.clone();
        if animating {
            window.request_animation_frame();
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap(space::S2)
                .px(space::S2)
                .child(
                    div()
                        .text_size(text::SM)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .debug_selector(|| "quick-prompt-question".into())
                        .child(crate::ui::a11y::text("quick-prompt-question", question)),
                )
                .when(!markdown.trim().is_empty(), |el| {
                    el.child(
                        div()
                            .a11y_text("quick-prompt-answer", markdown.clone())
                            .debug_selector(|| "quick-prompt-answer".into())
                            .text_size(text::BASE)
                            .line_height(px(20.))
                            .text_color(theme.text)
                            .child(crate::ui::ai_panel::markdown::render_stream(
                                markdown.trim(),
                                Some(frame),
                                cx,
                            )),
                    )
                })
                .children(working)
                .when_some(note, |el, (note, color)| {
                    el.child(
                        div()
                            .text_size(text::SM)
                            .text_color(color)
                            .child(crate::ui::a11y::text("quick-prompt-note", note)),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_issue(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let issue = self.issue.clone()?;
        let theme = Theme::get(cx).clone();
        Some(
            div()
                .id("quick-prompt-setup")
                .debug_selector(|| "quick-prompt-setup".into())
                .flex()
                .items_center()
                .gap(space::S2)
                .px(space::S2)
                .min_h(px(28.))
                .text_size(text::SM)
                .text_color(theme.text_muted)
                .rounded(radius::MD)
                .cursor_pointer()
                .hover(|style| style.bg(theme.surface_hover))
                .tooltip(crate::ui::components::tooltip::text(issue, None))
                .child(
                    Icon::new(IconName::Info)
                        .size(px(13.))
                        .color(theme.text_faint),
                )
                .child(crate::ui::a11y::text(
                    "quick-prompt-issue",
                    format!("{NOT_SET_UP} · Settings › Assistant"),
                ))
                .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx)))
                .into_any_element(),
        )
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let hint = |keys: &str, label: &'static str| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(space::S1)
                .child(KeyHint::new(keys.to_owned()).subtle())
                .child(label)
        };
        let enter = match self.route {
            Route::Search if !self.results.is_empty() => Some("open"),
            Route::Search => None,
            Route::Ask => Some("ask the assistant"),
            Route::Reply if self.context.reply_target().is_some() => Some("draft the reply"),
            Route::Reply => Some("ask the assistant"),
            Route::Empty if !self.rows().is_empty() => Some("open"),
            Route::Empty => None,
        };
        let show_all = self.showing_found()
            || (!self.results.is_empty() && (self.route == Route::Search || self.fallback()));
        let can_hand_over = self.turns.iter().any(|turn| !turn.phase.is_running());
        let translating = self.translating.is_some();
        div()
            .flex()
            .flex_1()
            .items_center()
            .justify_between()
            .gap(space::S3)
            .text_size(text::XS)
            .text_color(theme.text_faint)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S3)
                    .when_some(enter, |el, label| el.child(hint("↵", label)))
                    .when(
                        self.route == Route::Empty && !self.history.is_empty(),
                        |el| el.child(hint("↑", "earlier")),
                    )
                    .child(hint(
                        "esc",
                        if self.is_running() { "stop" } else { "close" },
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .when(show_all, |el| {
                        el.child(
                            Button::new(
                                "quick-prompt-show-all",
                                if translating {
                                    "Finding…"
                                } else {
                                    "Show all in list"
                                },
                            )
                            .small()
                            .ghost()
                            .disabled(translating)
                            .key(keymap::display_keys("cmd-enter"))
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.show_all(&PromptShowAll, window, cx);
                                },
                            )),
                        )
                    })
                    .when(can_hand_over, |el| {
                        el.child(
                            Button::new("quick-prompt-open-assistant", "Open in assistant")
                                .small()
                                .icon(IconName::AssistantPanel)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_in_assistant(window, cx);
                                })),
                        )
                    }),
            )
            .into_any_element()
    }
}

fn section_label(label: &'static str, theme: &Theme) -> impl IntoElement + use<> {
    div()
        .px(space::S2)
        .pt(space::S1)
        .text_size(text::XS)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_faint)
        .child(label)
}

impl Render for QuickPrompt {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let prefs = motion::prefs(cx);
        let now = motion::now(cx);
        // A light open: fade and drop in over the theme's base duration.
        let appear = Tween::new(
            0.,
            1.,
            self.opened,
            motion::scaled(theme.duration(crate::theme::motion::BASE)),
            Easing::EaseOut,
        );
        let progress = if prefs.reduce_motion {
            1.
        } else {
            appear.value_at(now)
        };
        if !prefs.reduce_motion && !appear.is_done(now) {
            window.request_animation_frame();
        }
        let focused = self.results_focus.is_focused(window);
        let turn = self.render_turn(window, cx);
        let thread_rows = self.render_thread_rows(focused, cx);
        let command_rows = self.render_command_rows(focused, cx);
        let actions = self.render_actions(cx);
        let issue = self.render_issue(cx);
        let empty_search = self.route == Route::Search
            && self.searched
            && self.results.is_empty()
            && !self.showing_found();
        let thread_label = if self.showing_found() {
            "Conversations"
        } else {
            "Mail"
        };
        let has_body = turn.is_some()
            || !thread_rows.is_empty()
            || !command_rows.is_empty()
            || actions.is_some()
            || issue.is_some()
            || empty_search;
        let field_icon = match self.route {
            Route::Search => IconName::Search,
            _ => IconName::Sparkles,
        };
        let route_chip = match self.route {
            Route::Search => Some("Search"),
            Route::Ask => Some("Ask"),
            Route::Reply => Some("Reply"),
            Route::Empty => None,
        };
        div()
            .key_context(local::context::QUICK_PROMPT)
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::show_all))
            .on_action(cx.listener(Self::on_stop))
            .on_action(cx.listener(Self::on_cancel))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::confirm))
            .child(
                ModalFrame::new()
                    .label("Quick prompt")
                    .width(px(640.))
                    .max_height(px(540.))
                    .flush()
                    .appear(progress)
                    .scroll(&self.scroll)
                    .header(
                        div()
                            .p(space::S2)
                            .text_color(theme.text)
                            .flex()
                            .items_start()
                            .gap(space::S2)
                            .capture_action(cx.listener(Self::on_up))
                            .capture_action(cx.listener(Self::on_down))
                            .child(
                                div().flex_1().min_w_0().child(
                                    TextField::new(&self.input).icon(field_icon).borderless(),
                                ),
                            )
                            .when_some(route_chip, |el, chip| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .gap(space::S1)
                                        .h(px(28.))
                                        .text_size(text::XS)
                                        .text_color(theme.text_faint)
                                        .child(chip)
                                        .child(KeyHint::keys("enter").subtle()),
                                )
                            }),
                    )
                    .when(has_body, |frame| {
                        frame.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(space::S2)
                                .p(space::S2)
                                .children(turn)
                                .when(!thread_rows.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .id("quick-prompt-results")
                                            .key_context(local::context::QUICK_PROMPT_RESULTS)
                                            .track_focus(&self.results_focus)
                                            .on_key_down(cx.listener(Self::on_results_key))
                                            .role(gpui::Role::ListBox)
                                            .aria_label("Results")
                                            .flex()
                                            .flex_col()
                                            .child(section_label(thread_label, &theme))
                                            .children(thread_rows),
                                    )
                                })
                                .when(empty_search, |el| {
                                    el.child(
                                        div()
                                            .px(space::S2)
                                            .text_size(text::SM)
                                            .text_color(theme.text_faint)
                                            .child(crate::ui::a11y::text(
                                                "quick-prompt-empty",
                                                if self.issue.is_none() {
                                                    "No mail matches. Press ↵ to ask the assistant."
                                                } else {
                                                    "No mail matches."
                                                },
                                            )),
                                    )
                                })
                                .children(actions)
                                .children(issue)
                                .when(!command_rows.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .id("quick-prompt-commands")
                                            .key_context(local::context::QUICK_PROMPT_RESULTS)
                                            .track_focus(&self.results_focus)
                                            .on_key_down(cx.listener(Self::on_results_key))
                                            .flex()
                                            .flex_col()
                                            .child(section_label("Commands", &theme))
                                            .children(command_rows),
                                    )
                                }),
                        )
                    })
                    .footer(self.render_footer(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use romail_core::AccountId;

    fn key(n: i64, id: &str) -> ThreadKey {
        ThreadKey::new(AccountId(n), id)
    }

    #[test]
    fn this_means_the_selection_then_the_open_then_the_highlighted_conversation() {
        let mut context = PromptContext {
            place: "Inbox".into(),
            pane: Some(Pane::Reader),
            selected: vec![key(1, "a"), key(1, "b")],
            open: Some(key(1, "c")),
            cursor: Some(key(1, "d")),
        };
        assert_eq!(
            context.conversations(),
            ("selected", vec![key(1, "a"), key(1, "b")])
        );
        assert_eq!(
            context.reply_target(),
            None,
            "two selected: no single reply"
        );
        context.selected.clear();
        assert_eq!(context.conversations(), ("open", vec![key(1, "c")]));
        assert_eq!(context.reply_target(), Some(key(1, "c")));
        context.pane = Some(Pane::ThreadList);
        assert_eq!(context.conversations(), ("highlighted", vec![key(1, "d")]));
    }

    #[test]
    fn the_context_block_links_conversations_without_mail_text() {
        let context = PromptContext {
            place: "Inbox".into(),
            pane: Some(Pane::ThreadList),
            selected: vec![key(7, "t1"), key(7, "t2")],
            open: None,
            cursor: None,
        };
        let block = context.block(&[]).expect("a block");
        let text = romail_canvas::blocks::inline_text(match &block {
            Block::Paragraph { text } => text,
            _ => panic!("a paragraph"),
        });
        assert!(text.contains("the user is in Inbox"));
        assert!(text.contains("conversation 1, conversation 2"));
        let refs: Vec<&str> = block
            .thread_refs()
            .iter()
            .map(|r| r.thread.as_str())
            .collect();
        assert_eq!(refs, ["t1", "t2"]);
        assert!(block.validate(false).is_ok());
        assert_eq!(
            PromptContext::default().block(&[]),
            None,
            "nothing to say, no block"
        );
    }

    #[test]
    fn phases_follow_the_status_block() {
        assert_eq!(
            phase_after(&Phase::Starting, Some(&AgentState::Thinking)),
            Phase::Running
        );
        assert_eq!(
            phase_after(&Phase::Stopping, Some(&AgentState::Thinking)),
            Phase::Stopping
        );
        assert_eq!(
            phase_after(&Phase::Running, Some(&AgentState::Done)),
            Phase::Done
        );
        assert_eq!(
            phase_after(
                &Phase::Running,
                Some(&AgentState::Failed {
                    message: "no".into()
                })
            ),
            Phase::Failed("no".into())
        );
        assert_eq!(phase_after(&Phase::Running, None), Phase::Running);
    }
}
