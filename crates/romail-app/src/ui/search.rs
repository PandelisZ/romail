//! Search (`/`). Owner: search agent.
//!
//! The search bar is an overlay with a field and a result list:
//!
//! * **Instant local results.** Every keystroke runs the query against the
//!   local full-text index on the background executor and lists the newest
//!   matches under the field, with the matched words highlighted in sender,
//!   subject and snippet. The mailbox behind the overlay is not touched, so
//!   `escape` simply closes the bar and the previous view is still there.
//! * **Operators.** Gmail-style operators are understood by the store
//!   (`romail_core::search`); the bar shows how the query was read as chips
//!   and completes operators and their values with `tab` ([`complete`]).
//! * **Server results.** After a short pause the same query is sent to Gmail
//!   (`MailService::search_remote`) for every account in scope that is
//!   online; threads the local cache did not have are merged into the list
//!   and marked. `cmd-enter` asks the server without waiting.
//! * **History.** With an empty field the last queries are listed
//!   ([`history`]); they are stored in the settings table.
//! * **Natural language.** `cmd-shift-k` switches the field to a
//!   description ("emails from Sam about invoices last month"); `enter`
//!   has the AI engine turn it into a query, which is put into the field
//!   for the user to read, edit and run. It is never run unseen.
//!
//! `enter` on the first row shows all results in the thread list; on a
//! result it opens that conversation.
//!
//! Entry points: [`SearchBar::new`], [`SearchBar::new_ai`],
//! [`open_ai_search`], [`restore_prior_view`].

pub mod complete;
pub mod highlight;
pub mod history;

use crate::format;
use crate::keymap::{AiSearch, Cancel, Confirm, SelectNext, SelectPrev};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, radius, space, text};
use crate::ui::ai_panel::run::{self, AiRunState, RunHandle};
use crate::ui::command_palette::{open_search_overlay, open_search_result};
use crate::ui::components::{Badge, Icon, IconName, KeyHint, ListRow, ModalFrame, ScrollArea};
use crate::ui::help::local::{self, CompleteToken, SearchServer, with_shell};
use crate::ui::shell::{Pane, Shell};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use complete::Completion;
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Global,
    ScrollHandle, Subscription, Task, Window, div, prelude::*, px,
};
use highlight::{MatchStyle, find_terms, styled};
use romail_core::ai::{AiEvent, AiOutput, AiRequest, AiStatus, AiTask};
use romail_core::cancel::Supersede;
use romail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use romail_core::search::{Filter, SearchQuery};
use romail_core::{AccountId, SyncPhase, ThreadKey, ThreadSummary, Timestamp};
use std::sync::Arc;
use std::time::Duration;

/// Local results listed under the field.
pub const LOCAL_LIMIT: u32 = 8;
/// Threads asked of each account's server.
pub const REMOTE_LIMIT: u32 = 8;
/// Rows listed at most once server results are merged in.
pub const MAX_RESULTS: usize = 14;
/// Pause after the last keystroke before the server is asked.
pub const REMOTE_DEBOUNCE: Duration = Duration::from_millis(350);
/// The server is not asked about a single character.
const REMOTE_MIN_CHARS: usize = 2;
/// The match count is exact up to this many conversations and "N+" beyond:
/// counting is a (cancellable) page read, never a scan of every match.
pub const COUNT_CAP: u32 = PageRequest::MAX_PAGE_SIZE;
const HISTORY_ROWS: usize = 8;

const ROW_PLAIN: f32 = 32.;
const ROW_THREAD: f32 = 48.;

/// What the field holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchMode {
    /// A query with Gmail-style operators.
    Query,
    /// A description in plain words for the AI engine to translate.
    Natural,
}

/// Where a listed thread came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultSource {
    /// The local cache had it.
    Local,
    /// Only the server knew about it.
    Server,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchResult {
    pub summary: ThreadSummary,
    pub source: ResultSource,
}

/// Progress of the server-side search for the current text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteState {
    /// Nothing to ask (empty or too short a query).
    Idle,
    /// Waiting for typing to pause.
    Pending,
    Searching,
    /// Finished; `added` threads were not in the local cache.
    Done {
        added: usize,
    },
    /// No account in scope is online.
    Offline,
    Failed(String),
}

/// A selectable row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchRow {
    /// "Show all results in the list".
    ShowAll,
    Thread(usize),
    History(usize),
    ClearHistory,
}

/// Merge server results into the list: threads already listed are kept as
/// they are, new ones are marked [`ResultSource::Server`], the list stays
/// newest first and is cut to `limit`. Returns how many were added (before
/// the cut).
pub fn merge_remote(
    results: &mut Vec<SearchResult>,
    remote: Vec<ThreadSummary>,
    limit: usize,
) -> usize {
    let mut added = 0;
    for summary in remote {
        if results
            .iter()
            .any(|result| result.summary.key == summary.key)
        {
            continue;
        }
        results.push(SearchResult {
            summary,
            source: ResultSource::Server,
        });
        added += 1;
    }
    // Same total order as the store: newest first, then account, then id.
    results.sort_by(|a, b| {
        let key = |r: &SearchResult| {
            (
                r.summary.last_date,
                r.summary.key.account_id,
                r.summary.key.thread_id.clone(),
            )
        };
        key(b).cmp(&key(a))
    });
    results.truncate(limit);
    added
}

/// The structured (non-text) terms of a query in canonical form, for the
/// "read as" chips: `from:sam`, `-label:travel`, `has:attachment`.
pub fn operator_chips(query: &SearchQuery) -> Vec<String> {
    query
        .terms
        .iter()
        .filter(|term| !matches!(term.filter, Filter::Text(_) | Filter::Phrase(_)))
        .map(|term| {
            SearchQuery {
                terms: vec![term.clone()],
            }
            .to_string()
        })
        .collect()
}

/// Words to highlight in subject and snippet, and in the sender column.
fn highlight_words(query: &SearchQuery) -> (Vec<String>, Vec<String>) {
    let body: Vec<String> = query
        .highlight_terms()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut people = body.clone();
    for term in &query.terms {
        if let (false, Filter::From(value)) = (term.negated, &term.filter) {
            people.push(value.clone());
        }
    }
    (body, people)
}

/// The view the mailbox showed before the last search was committed.
struct PriorView(Option<(ThreadQuery, Option<ThreadKey>)>);
impl Global for PriorView {}

/// Go back to what the mailbox showed before the search (the list's
/// `escape` should call this). Returns `false` when there is nothing to
/// restore, in which case the caller falls back to the inbox.
pub fn restore_prior_view(cx: &mut App) -> bool {
    let Some((query, open)) = cx
        .try_global::<PriorView>()
        .and_then(|prior| prior.0.clone())
    else {
        return false;
    };
    cx.set_global(PriorView(None));
    AppState::mailbox(cx).update(cx, |mailbox, cx| {
        mailbox.set_query(query, cx);
        if open.is_some() {
            mailbox.set_open_thread(open, cx);
        }
    });
    true
}

/// Show `query` in the thread list as a committed search: remembered in
/// the history, noted for learning, and with the view it replaces kept for
/// `escape` ([`restore_prior_view`]). Also the quick prompt's "Show all in
/// list". An empty query goes back to the inbox.
pub fn show_in_list(query: &str, cx: &mut App) {
    let query = query.trim().to_owned();
    let mailbox = AppState::mailbox(cx);
    if !query.is_empty() {
        crate::ui::learn::note_search(&query, cx);
        let store = AppState::store(cx);
        let remembered = query.clone();
        cx.background_spawn(async move {
            history::record(store.as_ref(), &remembered).ok();
        })
        .detach();
        // Remember where the user was, unless that was itself a search.
        let prior = {
            let mailbox = mailbox.read(cx);
            (!matches!(mailbox.query().view, MailboxView::Search(_)))
                .then(|| (mailbox.query().clone(), mailbox.open_thread().cloned()))
        };
        if let Some(prior) = prior {
            cx.set_global(PriorView(Some(prior)));
        }
    }
    mailbox.update(cx, |mailbox, cx| mailbox.search(&query, cx));
}

/// Open the search bar in natural-language mode. The shell's `AiSearch`
/// handler should call this.
pub fn open_ai_search(shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) {
    let view = cx.new(|cx| SearchBar::new_ai(window, cx));
    open_search_overlay(shell, view, window, cx);
}

pub struct SearchBar {
    input: Entity<TextInput>,
    mailbox: Entity<Mailbox>,
    mode: SearchMode,
    scope: AccountScope,
    history: Vec<String>,
    results: Vec<SearchResult>,
    /// Local match count for the current text.
    total: Option<u64>,
    /// `total` is a lower bound (the count stopped at [`COUNT_CAP`]).
    total_is_floor: bool,
    /// One generation per keystroke: starting the next cancels the store
    /// query of the previous one (`MailStore::list_threads_cancellable`),
    /// and a result is applied only while its generation is current.
    supersede: Arc<Supersede>,
    remote: RemoteState,
    selected: usize,
    /// Bumped on every text change; stale background results are dropped.
    generation: u64,
    completions: Vec<Completion>,
    label_names: Vec<String>,
    /// The description the current query was generated from.
    described: Option<String>,
    ai_state: AiRunState,
    ai: Option<RunHandle>,
    scroll: ScrollHandle,
    local_task: Task<()>,
    remote_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for SearchBar {}

impl Focusable for SearchBar {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl SearchBar {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_mode(SearchMode::Query, window, cx)
    }

    /// Start in natural-language mode (`cmd-shift-k`).
    pub fn new_ai(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_mode(SearchMode::Natural, window, cx)
    }

    fn with_mode(mode: SearchMode, window: &mut Window, cx: &mut Context<Self>) -> Self {
        local::ensure_bound(cx);
        let mailbox = AppState::mailbox(cx);
        // Start from the search being shown, selected, so typing replaces it.
        let (current, scope, label_names) = {
            let mailbox = mailbox.read(cx);
            let current = match (&mailbox.query().view, mode) {
                (MailboxView::Search(text), SearchMode::Query) => text.clone(),
                _ => String::new(),
            };
            let mut names: Vec<String> = mailbox
                .shared_labels()
                .iter()
                .map(|shared| shared.name.clone())
                .collect();
            for account in mailbox.accounts_in_scope() {
                for label in mailbox.labels(account.id) {
                    if romail_core::labels::is_user_label(label) && !names.contains(&label.name) {
                        names.push(label.name.clone());
                    }
                }
            }
            (current, mailbox.scope(), names)
        };
        let input = cx.new(|cx| {
            let mut input = TextInput::single_line(window, cx)
                .placeholder(Self::placeholder(mode))
                .with_text(current.clone());
            input.select_all_text(cx);
            input
        });
        let subscriptions = vec![
            cx.subscribe_in(&input, window, Self::on_input_event),
            cx.observe(&mailbox, |_, _, cx| cx.notify()),
        ];
        // Closing the bar abandons whatever query is still running.
        cx.on_release(|this, _| this.supersede.cancel()).detach();
        let store = AppState::store(cx);
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move { history::load(store.as_ref()) })
                .await;
            this.update(cx, |this, cx| {
                this.history = loaded;
                cx.notify();
            })
            .ok();
        })
        .detach();
        let mut this = Self {
            input,
            mailbox,
            mode,
            scope,
            history: Vec::new(),
            results: Vec::new(),
            total: None,
            total_is_floor: false,
            supersede: Arc::new(Supersede::new()),
            remote: RemoteState::Idle,
            selected: 0,
            generation: 0,
            completions: Vec::new(),
            label_names,
            described: None,
            ai_state: AiRunState::Idle,
            ai: None,
            scroll: ScrollHandle::new(),
            local_task: Task::ready(()),
            remote_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        if !current.trim().is_empty() {
            this.text_changed(cx);
        }
        this
    }

    fn placeholder(mode: SearchMode) -> &'static str {
        match mode {
            SearchMode::Query => "Search mail",
            SearchMode::Natural => "Describe what you are looking for…",
        }
    }

    // ---- reading (tests, shell) ----

    /// Where the result rows were last drawn (window coordinates).
    pub fn rows_bounds(&self) -> gpui::Bounds<gpui::Pixels> {
        self.scroll.bounds()
    }

    pub fn input(&self) -> &Entity<TextInput> {
        &self.input
    }
    pub fn mode(&self) -> SearchMode {
        self.mode
    }
    pub fn results(&self) -> &[SearchResult] {
        &self.results
    }
    /// How many threads match locally (`None` until the first answer).
    pub fn total(&self) -> Option<u64> {
        self.total
    }
    /// Whether [`SearchBar::total`] is "at least" (more than [`COUNT_CAP`]
    /// conversations match).
    pub fn total_is_floor(&self) -> bool {
        self.total_is_floor
    }
    pub fn remote_state(&self) -> &RemoteState {
        &self.remote
    }
    pub fn history(&self) -> &[String] {
        &self.history
    }
    pub fn completions(&self) -> &[Completion] {
        &self.completions
    }
    pub fn selected(&self) -> usize {
        self.selected
    }
    /// The description the query in the field was generated from, if any.
    pub fn described(&self) -> Option<&str> {
        self.described.as_deref()
    }
    pub fn ai_state(&self) -> &AiRunState {
        &self.ai_state
    }

    /// The selectable rows, top to bottom.
    pub fn rows(&self, cx: &App) -> Vec<SearchRow> {
        if self.mode == SearchMode::Natural {
            return Vec::new();
        }
        if self.input.read(cx).text().trim().is_empty() {
            let mut rows: Vec<SearchRow> = (0..self.history.len().min(HISTORY_ROWS))
                .map(SearchRow::History)
                .collect();
            if !rows.is_empty() {
                rows.push(SearchRow::ClearHistory);
            }
            return rows;
        }
        std::iter::once(SearchRow::ShowAll)
            .chain((0..self.results.len()).map(SearchRow::Thread))
            .collect()
    }

    // ---- typing ----

    fn on_input_event(
        &mut self,
        _input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed => self.text_changed(cx),
            TextInputEvent::Submitted => self.confirm(window, cx),
            _ => {}
        }
    }

    fn text_changed(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.selected = 0;
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        self.remote_task = Task::ready(());
        if self.mode == SearchMode::Natural {
            if !self.ai_state.is_running() {
                self.ai_state = AiRunState::Idle;
            }
            cx.notify();
            return;
        }
        let (text, cursor) = {
            let input = self.input.read(cx);
            (input.text().to_owned(), input.cursor())
        };
        let token = complete::current_token(&text, cursor);
        self.completions = complete::completions(&text[token], &self.label_names);
        if self.described.is_some() && self.ai_state != AiRunState::Done {
            // The user edited a generated query: it is theirs now.
            self.described = None;
        }
        self.ai_state = AiRunState::Idle;
        let query = text.trim().to_owned();
        // Whatever the previous keystroke started is no longer wanted: its
        // running SQLite statement is interrupted, and nothing it returns
        // will be shown.
        let run = self.supersede.begin();
        if query.is_empty() {
            self.results.clear();
            self.total = None;
            self.total_is_floor = false;
            self.remote = RemoteState::Idle;
            self.local_task = Task::ready(());
            cx.notify();
            return;
        }
        let query_chars = query.chars().count();
        self.remote = if query_chars >= REMOTE_MIN_CHARS {
            RemoteState::Pending
        } else {
            RemoteState::Idle
        };
        let store = AppState::store(cx);
        let supersede = self.supersede.clone();
        let thread_query = ThreadQuery::new(self.scope, MailboxView::Search(query));
        // The rows come first; the number of matches (a second, bounded
        // read) follows and only when there are more matches than rows.
        // Both run under this keystroke's cancel token.
        self.local_task = cx.spawn(async move |this, cx| {
            let page_store = store.clone();
            let page_query = thread_query.clone();
            let page_cancel = run.cancel.clone();
            let found: romail_core::Result<Vec<ThreadSummary>> = cx
                .background_spawn(async move {
                    Ok(page_store
                        .list_threads_cancellable(
                            &page_query,
                            &PageRequest::top(LOCAL_LIMIT),
                            &page_cancel,
                        )?
                        .threads)
                })
                .await;
            let mut count_needed = false;
            this.update(cx, |this, cx| {
                // Superseded while it ran: the list keeps what it shows
                // until the newer query answers.
                if !supersede.is_current(&run) {
                    return;
                }
                match found {
                    Ok(threads) => {
                        let shown = threads.len();
                        this.results = threads
                            .into_iter()
                            .map(|summary| SearchResult {
                                summary,
                                source: ResultSource::Local,
                            })
                            .collect();
                        this.total_is_floor = false;
                        if shown < LOCAL_LIMIT as usize {
                            this.total = Some(shown as u64);
                        } else {
                            this.total = None;
                            count_needed = true;
                        }
                    }
                    Err(romail_core::Error::Cancelled) => return,
                    Err(_) => {
                        this.results.clear();
                        this.total = Some(0);
                        this.total_is_floor = false;
                    }
                }
                if this.remote == RemoteState::Pending {
                    this.search_server(REMOTE_DEBOUNCE, cx);
                }
                cx.notify();
            })
            .ok();
            if !count_needed {
                return;
            }
            let count_cancel = run.cancel.clone();
            let counted = cx
                .background_spawn(async move {
                    store
                        .list_threads_cancellable(
                            &thread_query,
                            &PageRequest::top(COUNT_CAP),
                            &count_cancel,
                        )
                        .map(|page| page.threads.len() as u64)
                })
                .await;
            this.update(cx, |this, cx| {
                if supersede.is_current(&run)
                    && let Ok(total) = counted
                {
                    this.total = Some(total);
                    this.total_is_floor = total >= u64::from(COUNT_CAP);
                    cx.notify();
                }
            })
            .ok();
        });
        cx.notify();
    }

    /// Accounts in scope whose server can be asked right now.
    fn online_accounts(&self, cx: &App) -> Vec<AccountId> {
        let mailbox = self.mailbox.read(cx);
        mailbox
            .accounts()
            .iter()
            .filter(|account| self.scope.includes(account.id))
            .filter(|account| {
                !matches!(
                    mailbox.sync_status(account.id).map(|status| status.phase),
                    Some(SyncPhase::Offline | SyncPhase::AuthRequired | SyncPhase::Stopped)
                )
            })
            .map(|account| account.id)
            .collect()
    }

    /// Ask Gmail for the current text after `delay` and merge the answer.
    fn search_server(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let query = self.input.read(cx).text().trim().to_owned();
        if self.mode != SearchMode::Query || query.is_empty() {
            return;
        }
        let accounts = self.online_accounts(cx);
        if accounts.is_empty() {
            self.remote = RemoteState::Offline;
            self.remote_task = Task::ready(());
            cx.notify();
            return;
        }
        self.remote = if delay.is_zero() {
            RemoteState::Searching
        } else {
            RemoteState::Pending
        };
        let service = AppState::service(cx);
        let generation = self.generation;
        self.remote_task = cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
                let current = this.update(cx, |this, cx| {
                    this.remote = RemoteState::Searching;
                    cx.notify();
                    this.generation == generation
                });
                if current.ok() != Some(true) {
                    return;
                }
            }
            let outcome = cx
                .background_spawn(async move {
                    let mut threads: Vec<ThreadSummary> = Vec::new();
                    let mut failure: Option<String> = None;
                    let mut answered = 0;
                    for account in accounts {
                        let page = PageRequest::top(REMOTE_LIMIT);
                        match service.search_remote(account, &query, &page, None) {
                            Ok((page, _next)) => {
                                answered += 1;
                                threads.extend(page.threads);
                            }
                            Err(error) => failure = Some(error.to_string()),
                        }
                    }
                    // One account failing does not hide the others' results.
                    match (answered, failure) {
                        (0, Some(message)) => Err(message),
                        _ => Ok(threads),
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.remote = match outcome {
                    Ok(threads) => RemoteState::Done {
                        added: merge_remote(&mut this.results, threads, MAX_RESULTS),
                    },
                    Err(message) => RemoteState::Failed(message),
                };
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    // ---- keys ----

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        if rows.is_empty() {
            return;
        }
        let count = rows.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(count) as usize;
        // Keyboard focus stays in the text field; say where the cursor is.
        crate::ui::a11y::announce(self.spoken_row(&rows[self.selected], cx), cx);
        // Scroll just enough to show the selected row.
        let height = |row: &SearchRow| match row {
            SearchRow::Thread(_) => ROW_THREAD,
            _ => ROW_PLAIN,
        };
        let top: f32 = rows[..self.selected].iter().map(height).sum();
        let bottom = top + height(&rows[self.selected]);
        let viewport = f32::from(self.scroll.bounds().size.height);
        let mut offset = self.scroll.offset();
        let scrolled = -f32::from(offset.y);
        if top < scrolled {
            offset.y = px(-top);
            self.scroll.set_offset(offset);
        } else if viewport > 0. && bottom > scrolled + viewport {
            offset.y = px(-(bottom - viewport));
            self.scroll.set_offset(offset);
        }
        cx.notify();
    }

    fn complete_token(&mut self, _: &CompleteToken, _: &mut Window, cx: &mut Context<Self>) {
        let Some(completion) = self.completions.first().cloned() else {
            return;
        };
        self.input.update(cx, |input, cx| {
            let (text, caret) = complete::apply(input.text(), input.cursor(), &completion);
            input.set_text(text, cx);
            input.set_selection(caret..caret, cx);
        });
    }

    fn toggle_mode(&mut self, _: &AiSearch, _: &mut Window, cx: &mut Context<Self>) {
        self.stop_ai();
        self.mode = match self.mode {
            SearchMode::Query => SearchMode::Natural,
            SearchMode::Natural => SearchMode::Query,
        };
        self.completions.clear();
        self.described = None;
        self.ai_state = AiRunState::Idle;
        let placeholder = Self::placeholder(self.mode);
        self.input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            // A query is not a description and the other way round.
            input.set_text("", cx);
        });
        self.text_changed(cx);
    }

    fn stop_ai(&mut self) -> bool {
        let running = self.ai_state.is_running();
        if let Some(run) = self.ai.take() {
            run.cancel();
        }
        if running {
            self.ai_state = AiRunState::Cancelled;
        }
        running
    }

    fn on_cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.stop_ai() {
            // The first escape stops the translation; the next one closes.
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == SearchMode::Natural {
            self.translate(cx);
            return;
        }
        let text = self.input.read(cx).text().trim().to_owned();
        match self.rows(cx).get(self.selected).copied() {
            Some(SearchRow::History(index)) => {
                let query = self.history[index].clone();
                self.commit(&query, None, window, cx);
            }
            Some(SearchRow::ClearHistory) => {
                self.history.clear();
                self.selected = 0;
                let store = AppState::store(cx);
                cx.background_spawn(async move {
                    history::save(store.as_ref(), &[]).ok();
                })
                .detach();
                cx.notify();
            }
            Some(SearchRow::Thread(index)) => {
                let key = self.results[index].summary.key.clone();
                self.commit(&text, Some(key), window, cx);
            }
            Some(SearchRow::ShowAll) => self.commit(&text, None, window, cx),
            // An empty field with no history: enter leaves the search.
            None => self.commit(&text, None, window, cx),
        }
    }

    /// Show `query` in the thread list (and optionally open one result),
    /// remember it, close.
    fn commit(
        &mut self,
        query: &str,
        open: Option<ThreadKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        show_in_list(query, cx);
        cx.emit(DismissEvent);
        match open {
            Some(key) => open_search_result(&self.mailbox, key, window, cx),
            None => with_shell(window, cx, |shell, window, cx| {
                shell.focus_pane(Pane::ThreadList, window, cx);
            }),
        }
    }

    // ---- natural language ----

    fn translate(&mut self, cx: &mut Context<Self>) {
        let request = self.input.read(cx).text().trim().to_owned();
        if request.is_empty() || self.ai_state.is_running() {
            return;
        }
        let unavailable = match self.mailbox.read(cx).ai_status() {
            Some(AiStatus::Disabled) => Some("The assistant is turned off in Settings.".to_owned()),
            Some(AiStatus::Unavailable { message }) => Some(message.clone()),
            _ => None,
        };
        if let Some(message) = unavailable {
            self.ai_state = AiRunState::Failed(message);
            cx.notify();
            return;
        }
        let labels = self.label_names.clone();
        let task = AiTask::SearchQuery {
            request: request.clone(),
            today: Timestamp::now(),
            labels,
        };
        self.ai_state = AiRunState::Running;
        self.ai = Some(run::start(
            cx,
            AppState::ai(cx),
            move || Ok(AiRequest::new(task)),
            move |this: &mut Self, event, cx| this.on_ai_event(&request, event, cx),
        ));
        cx.notify();
    }

    fn on_ai_event(&mut self, request: &str, event: AiEvent, cx: &mut Context<Self>) {
        let Some(state) = AiRunState::after(&event) else {
            return;
        };
        self.ai = None;
        self.ai_state = state;
        if let AiEvent::Done { output } = event {
            // The model's output is untrusted text: it is only used if it
            // reads as a query, and then only shown, never run.
            let query = match output {
                AiOutput::SearchQuery { query } => query.trim().to_owned(),
                _ => String::new(),
            };
            if query.is_empty() || SearchQuery::parse(&query).is_empty() {
                self.ai_state =
                    AiRunState::Failed("The assistant did not return a usable search.".to_owned());
            } else {
                self.mode = SearchMode::Query;
                self.described = Some(request.to_owned());
                let end = query.len();
                self.input.update(cx, |input, cx| {
                    input.set_placeholder(Self::placeholder(SearchMode::Query), cx);
                    input.set_text(query, cx);
                    input.set_selection(end..end, cx);
                });
                // `text_changed` runs from the input's event and keeps
                // `described` because the state is still `Done`.
            }
        }
        cx.notify();
    }

    // ---- rendering ----

    fn render_thread_row(
        &self,
        row_ix: usize,
        result: &SearchResult,
        words: &(Vec<String>, Vec<String>),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let mailbox = self.mailbox.read(cx);
        let summary = &result.summary;
        let account = mailbox.account(summary.key.account_id);
        let several = mailbox.accounts().len() > 1;
        let people = format::participants(
            &summary.participants,
            summary.message_count,
            account.map(|a| a.email.as_str()),
        );
        let subject = if summary.subject.trim().is_empty() {
            "(no subject)".to_owned()
        } else {
            summary.subject.clone()
        };
        let mark = MatchStyle {
            color: theme.text,
            background: Some(theme.accent_subtle),
        };
        let selected = row_ix == self.selected;
        let strong = if summary.unread {
            theme.text
        } else {
            theme.text_muted
        };
        ListRow::new(("search-row", row_ix))
            .selected(selected)
            .label(self.spoken_row(&SearchRow::Thread(self.result_index(result)), cx))
            .height(px(ROW_THREAD))
            .when(several, |row| {
                row.leading(
                    div()
                        .w(px(3.))
                        .h(px(30.))
                        .rounded(radius::SM)
                        .bg(account.map_or(theme.border, |account| theme.account_tag(account))),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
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
                                    .child(styled(
                                        people.clone(),
                                        &find_terms(&people, &words.1),
                                        mark,
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(strong)
                                    .child(styled(
                                        subject.clone(),
                                        &find_terms(&subject, &words.0),
                                        mark,
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(text::SM)
                            .text_color(theme.text_faint)
                            .child(styled(
                                summary.snippet.clone(),
                                &find_terms(&summary.snippet, &words.0),
                                mark,
                            )),
                    ),
            )
            .trailing(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .when(result.source == ResultSource::Server, |el| {
                        el.child(Badge::new("server"))
                    })
                    .when(several, |el| {
                        el.when_some(account, |el, account| {
                            el.child(
                                div()
                                    .text_size(text::XS)
                                    .text_color(theme.text_faint)
                                    .child(account.tag().to_owned()),
                            )
                        })
                    })
                    .child(
                        div()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(format::list_date(summary.last_date, Timestamp::now())),
                    ),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.selected = row_ix;
                this.confirm(window, cx);
            }))
            .into_any_element()
    }

    fn result_index(&self, result: &SearchResult) -> usize {
        self.results
            .iter()
            .position(|other| std::ptr::eq(other, result))
            .unwrap_or(usize::MAX)
    }

    /// A row as a screen reader says it.
    fn spoken_row(&self, row: &SearchRow, cx: &App) -> gpui::SharedString {
        match row {
            SearchRow::ShowAll => match self.total {
                Some(total) if self.total_is_floor => {
                    format!("Show all {total}+ results in the list").into()
                }
                Some(total) => format!(
                    "Show all {} in the list",
                    format::count_noun(total, "result", "results")
                )
                .into(),
                None => "Show results in the list".into(),
            },
            SearchRow::History(index) => match self.history.get(*index) {
                Some(text) => format!("Recent search: {text}").into(),
                None => gpui::SharedString::default(),
            },
            SearchRow::ClearHistory => "Clear search history".into(),
            SearchRow::Thread(index) => {
                let Some(result) = self.results.get(*index) else {
                    return gpui::SharedString::default();
                };
                let summary = &result.summary;
                let mailbox = self.mailbox.read(cx);
                let account = mailbox.account(summary.key.account_id);
                let people = format::participants(
                    &summary.participants,
                    summary.message_count,
                    account.map(|a| a.email.as_str()),
                );
                let subject = if summary.subject.trim().is_empty() {
                    "(no subject)"
                } else {
                    summary.subject.as_str()
                };
                let mut text = format!(
                    "{}{people}, {subject}, {}, {}",
                    if summary.unread { "Unread, " } else { "" },
                    summary.snippet,
                    format::list_date(summary.last_date, Timestamp::now())
                );
                if let Some(account) = account.filter(|_| mailbox.accounts().len() > 1) {
                    text.push_str(&format!(", Account {}", account.tag()));
                }
                text.into()
            }
        }
    }

    fn render_rows(&self, rows: &[SearchRow], cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = Theme::get(cx).clone();
        let text = self.input.read(cx).text().trim().to_owned();
        let words = highlight_words(&SearchQuery::parse(&text));
        rows.iter()
            .enumerate()
            .map(|(row_ix, row)| {
                let selected = row_ix == self.selected;
                let click =
                    cx.listener(move |this: &mut Self, _: &gpui::ClickEvent, window, cx| {
                        this.selected = row_ix;
                        this.confirm(window, cx);
                    });
                match row {
                    SearchRow::Thread(index) => {
                        self.render_thread_row(row_ix, &self.results[*index], &words, cx)
                    }
                    SearchRow::ShowAll => {
                        ListRow::new(("search-row", row_ix))
                            .selected(selected)
                            .label(self.spoken_row(row, cx))
                            .height(px(ROW_PLAIN))
                            .leading(
                                Icon::new(IconName::Search)
                                    .size(px(14.))
                                    .color(theme.text_faint),
                            )
                            .child(div().truncate().text_color(theme.text).child(
                                match self.total {
                                    Some(total) if self.total_is_floor => {
                                        format!("Show all {total}+ results in the list")
                                    }
                                    Some(total) => format!(
                                        "Show all {} in the list",
                                        format::count_noun(total, "result", "results")
                                    ),
                                    None => "Show results in the list".to_owned(),
                                },
                            ))
                            .trailing(KeyHint::keys("enter").subtle())
                            .on_click(click)
                            .into_any_element()
                    }
                    SearchRow::History(index) => ListRow::new(("search-row", row_ix))
                        .selected(selected)
                        .label(self.spoken_row(row, cx))
                        .height(px(ROW_PLAIN))
                        .leading(
                            Icon::new(IconName::Clock)
                                .size(px(14.))
                                .color(theme.text_faint),
                        )
                        .child(div().truncate().child(self.history[*index].clone()))
                        .on_click(click)
                        .into_any_element(),
                    SearchRow::ClearHistory => ListRow::new(("search-row", row_ix))
                        .selected(selected)
                        .label(self.spoken_row(row, cx))
                        .height(px(ROW_PLAIN))
                        .leading(
                            Icon::new(IconName::Trash)
                                .size(px(14.))
                                .color(theme.text_faint),
                        )
                        .child(
                            div()
                                .text_color(theme.text_faint)
                                .child("Clear search history"),
                        )
                        .on_click(click)
                        .into_any_element(),
                }
            })
            .collect()
    }

    /// One line under the list: what was searched and how far it got.
    fn status_line(&self, cx: &App) -> String {
        let mailbox = self.mailbox.read(cx);
        let scope = match self.scope {
            AccountScope::All if mailbox.accounts().len() > 1 => "all accounts".to_owned(),
            AccountScope::All => mailbox
                .accounts()
                .first()
                .map(|account| account.label().to_owned())
                .unwrap_or_default(),
            AccountScope::One(id) => mailbox
                .account(id)
                .map(|account| account.label().to_owned())
                .unwrap_or_default(),
        };
        let server = match &self.remote {
            RemoteState::Idle => "",
            RemoteState::Pending | RemoteState::Searching => " · asking Gmail…",
            RemoteState::Done { added: 0 } => " · Gmail has nothing more",
            RemoteState::Done { .. } => " · merged with Gmail’s results",
            RemoteState::Offline => " · offline: cached mail only",
            RemoteState::Failed(_) => " · Gmail search failed: cached mail only",
        };
        format!("Searching {scope}{server}")
    }
}

impl Render for SearchBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let text_value = self.input.read(cx).text().trim().to_owned();
        let natural = self.mode == SearchMode::Natural;
        let rows = self.rows(cx);
        let row_elements = self.render_rows(&rows, cx);
        let chips = if natural {
            Vec::new()
        } else {
            operator_chips(&SearchQuery::parse(&text_value))
        };
        let hint = |keys: &str, label: String| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(space::S1)
                .child(KeyHint::keys(keys).subtle())
                .child(label)
        };
        let note = |message: String, color: gpui::Hsla| {
            div()
                .px(space::S4)
                .py(space::S3)
                .text_size(text::SM)
                .text_color(color)
                .child(message)
        };

        let mut body: Vec<AnyElement> = Vec::new();
        if let Some(described) = &self.described {
            body.push(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .px(space::S4)
                    .pt(space::S2)
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(
                        Icon::new(IconName::Sparkles)
                            .size(px(13.))
                            .color(theme.accent),
                    )
                    .child(div().truncate().child(format!(
                        "Written from “{described}”. Edit it, then press enter."
                    )))
                    .into_any_element(),
            );
        }
        if !chips.is_empty() {
            body.push(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(space::S1_5)
                    .px(space::S4)
                    .pt(space::S2)
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child("Read as")
                    .children(chips.into_iter().map(|chip| {
                        div()
                            .px(space::S1_5)
                            .py(px(1.))
                            .rounded(radius::SM)
                            .bg(theme.accent_subtle)
                            .text_color(theme.text)
                            .font_family(theme.font_mono.clone())
                            .child(chip)
                    }))
                    .into_any_element(),
            );
        }
        if natural {
            body.push(match &self.ai_state {
                AiRunState::Running => {
                    note("Turning that into a search…".to_owned(), theme.text_muted)
                        .into_any_element()
                }
                AiRunState::Failed(message) => {
                    note(message.clone(), theme.danger).into_any_element()
                }
                AiRunState::Cancelled => {
                    note("Stopped.".to_owned(), theme.text_faint).into_any_element()
                }
                _ => note(
                    "Say it in your own words, for example “emails from Sam about invoices last \
                     month”. Enter turns it into a search you can read and edit before it runs."
                        .to_owned(),
                    theme.text_faint,
                )
                .into_any_element(),
            });
        } else if rows.is_empty() {
            body.push(
                note(
                    "Type to search. Operators: from: to: subject: label: is:unread \
                     has:attachment before: after: older_than: \"exact phrase\" -exclude"
                        .to_owned(),
                    theme.text_faint,
                )
                .into_any_element(),
            );
        } else {
            if text_value.is_empty() {
                body.push(
                    div()
                        .px(space::S4)
                        .pt(space::S2)
                        .text_size(text::XS)
                        .text_color(theme.text_faint)
                        .child("RECENT SEARCHES")
                        .into_any_element(),
                );
            }
            let no_matches = !text_value.is_empty()
                && self.results.is_empty()
                && self.total == Some(0)
                && !matches!(self.remote, RemoteState::Pending | RemoteState::Searching);
            body.push(
                div()
                    .max_h(px(400.))
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .py(space::S1)
                    .child(
                        ScrollArea::new("search-rows", &self.scroll).child(
                            div()
                                // A20: results are a list box of options.
                                .id("search-results")
                                .role(gpui::Role::ListBox)
                                .aria_label("Results")
                                .flex()
                                .flex_col()
                                .flex_none()
                                .pl(space::S1)
                                .pr(space::S3)
                                .children(row_elements),
                        ),
                    )
                    .into_any_element(),
            );
            if no_matches {
                // Decorative picture; the sentence under it carries the meaning.
                body.push(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(space::S1)
                        .py(space::S3)
                        .child(
                            crate::brand::Illustration::EmptyNoResults
                                .element(theme.dark, window)
                                .w(px(120.))
                                .h(px(96.)),
                        )
                        .child(
                            div()
                                .text_size(text::SM)
                                .text_color(theme.text_muted)
                                .child(crate::ui::a11y::text(
                                    "search-empty",
                                    "No conversations match.",
                                )),
                        )
                        .child(
                            div()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(format!(
                                    "{} asks the server too.",
                                    crate::keymap::display_keys("cmd-enter")
                                )),
                        )
                        .into_any_element(),
                );
            }
        }

        let completion_hint = self.completions.first().map(|completion| {
            hint(
                "tab",
                format!("{} ({})", completion.replacement, completion.hint),
            )
        });
        div()
            .key_context(local::context::SEARCH_BAR)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(Self::complete_token))
            .on_action(cx.listener(Self::toggle_mode))
            .on_action(cx.listener(Self::on_cancel))
            .on_action(cx.listener(|this, _: &SearchServer, _, cx| {
                this.search_server(Duration::ZERO, cx);
            }))
            .child(
                ModalFrame::new()
                    .label("Search mail")
                    .width(px(660.))
                    .max_height(px(560.))
                    .flush()
                    .header(
                        div().p(space::S2).child(
                            TextField::new(&self.input)
                                .icon(if natural {
                                    IconName::Sparkles
                                } else {
                                    IconName::Search
                                })
                                .trailing(Badge::new(if natural { "AI" } else { "Query" }))
                                .borderless(),
                        ),
                    )
                    .children(body)
                    .footer(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .justify_between()
                            .gap(space::S3)
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(div().min_w_0().truncate().child(crate::ui::a11y::text(
                                "search-status",
                                if natural {
                                    "The assistant only writes the query".to_owned()
                                } else {
                                    self.status_line(cx)
                                },
                            )))
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .gap(space::S3)
                                    .children(completion_hint)
                                    .child(hint(
                                        "cmd-shift-k",
                                        if natural { "query" } else { "describe" }.to_owned(),
                                    ))
                                    .child(hint(
                                        "enter",
                                        if natural { "translate" } else { "search" }.to_owned(),
                                    ))
                                    .child(hint("escape", "close".to_owned())),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use romail_core::{Address, ThreadId};

    fn thread(account: i64, id: &str, date_secs: i64) -> ThreadSummary {
        ThreadSummary {
            local: Default::default(),
            key: ThreadKey::new(AccountId(account), ThreadId::new(id)),
            subject: format!("Subject {id}"),
            snippet: String::new(),
            participants: vec![Address::new("Sam", "sam@example.com")],
            last_date: Timestamp::from_secs(date_secs),
            message_count: 1,
            unread: false,
            starred: false,
            important: false,
            has_attachments: false,
            has_draft: false,
            label_ids: Vec::new(),
        }
    }

    fn local(summary: ThreadSummary) -> SearchResult {
        SearchResult {
            summary,
            source: ResultSource::Local,
        }
    }

    fn ids(results: &[SearchResult]) -> Vec<(String, ResultSource)> {
        results
            .iter()
            .map(|r| (r.summary.key.thread_id.as_str().to_owned(), r.source))
            .collect()
    }

    #[test]
    fn server_results_are_merged_newest_first_without_duplicates() {
        let mut results = vec![local(thread(1, "b", 200)), local(thread(1, "d", 50))];
        let remote = vec![
            thread(1, "a", 300),
            thread(1, "b", 200), // already listed from the cache
            thread(2, "c", 100),
        ];
        let added = merge_remote(&mut results, remote, 10);
        assert_eq!(added, 2);
        assert_eq!(
            ids(&results),
            vec![
                ("a".to_owned(), ResultSource::Server),
                ("b".to_owned(), ResultSource::Local),
                ("c".to_owned(), ResultSource::Server),
                ("d".to_owned(), ResultSource::Local),
            ]
        );
    }

    #[test]
    fn the_same_thread_id_in_two_accounts_is_two_results() {
        let mut results = vec![local(thread(1, "x", 100))];
        let added = merge_remote(&mut results, vec![thread(2, "x", 100)], 10);
        assert_eq!(added, 1);
        assert_eq!(results.len(), 2);
        // Equal dates: the higher account id first, as in the store's order.
        assert_eq!(results[0].summary.key.account_id, AccountId(2));
    }

    #[test]
    fn merging_respects_the_row_limit_and_reports_what_was_new() {
        let mut results: Vec<SearchResult> = (0..5)
            .map(|i| local(thread(1, &format!("l{i}"), 100 + i)))
            .collect();
        let remote: Vec<ThreadSummary> = (0..5)
            .map(|i| thread(1, &format!("r{i}"), 50 + i))
            .collect();
        let added = merge_remote(&mut results, remote, 7);
        assert_eq!(added, 5, "counted before the cut");
        assert_eq!(results.len(), 7);
        assert!(results[..5].iter().all(|r| r.source == ResultSource::Local));
        // Nothing new: nothing changes.
        let before = results.clone();
        assert_eq!(merge_remote(&mut results, Vec::new(), 7), 0);
        assert_eq!(results, before);
    }

    #[test]
    fn chips_show_how_operators_were_read() {
        let query =
            SearchQuery::parse("from:sam invoices -label:travel has:attachment \"q3 plan\"");
        assert_eq!(
            operator_chips(&query),
            vec!["from:sam", "-label:travel", "has:attachment"]
        );
        assert!(operator_chips(&SearchQuery::parse("just words")).is_empty());
        // An operator the parser does not understand stays plain text.
        assert!(operator_chips(&SearchQuery::parse("is:purple")).is_empty());
    }

    #[test]
    fn highlighting_uses_text_terms_and_senders() {
        let query = SearchQuery::parse("from:sam invoices -draft \"q3 plan\" subject:budget");
        let (body, people) = highlight_words(&query);
        assert_eq!(body, vec!["invoices", "q3 plan", "budget"]);
        assert!(people.contains(&"sam".to_owned()));
        assert!(
            !body.contains(&"draft".to_owned()),
            "negated terms are not marked"
        );
    }
}
