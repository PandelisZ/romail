//! The virtualised thread list. Owner: thread-list agent.
//!
//! Shows [`Mailbox::query`] (unified inbox, one account, a label, a shared
//! label's merged list or search results), keeps the cursor and the checked
//! threads in the [`Mailbox`], previews the cursor thread in the reader and
//! follows every change the service reports.
//!
//! ## Keys
//!
//! | Key | Does |
//! |---|---|
//! | `j` / `k`, arrows | move the cursor (always kept in view) |
//! | `g g` / `shift-g`, `space` / `shift-space` | jump, page |
//! | `enter` / `o` | open in the reader |
//! | `x` | check / uncheck the cursor row |
//! | `shift-j` / `shift-k`, `shift-down` / `shift-up` | extend the checked range |
//! | `cmd-a` | check every conversation of the view (again: uncheck) |
//! | `l` / `v` | label as… / move to… (shared labels first) |
//! | `e` `#` `!` `s` `shift-u` `shift-i` | thread actions on the checked rows, else the cursor row (handled by the shell) |
//! | `z` / `cmd-z` | undo (shell) |
//! | `h` / `shift-h` | snooze… (presets, or type a time) / bring back now |
//! | `m` | mute / unmute |
//! | `alt-r` | retry the failed change of the conversation |
//! | `g z` | Snoozed |
//!
//! The sidebar's Outbox, Scheduled and Contacts rows show their lists in
//! this pane ([`views`]). There the cursor keys work the
//! same; `enter` retries a failed change (or edits a send the server
//! refused) / edits a scheduled message /
//! shows a contact's conversations, and `#` discards an outbox entry or
//! cancels a scheduled send.
//!
//! Mouse: click moves the cursor, double-click opens, `cmd`-click and a
//! click in the left gutter check a row, `shift`-click checks a range.
//!
//! ## How it stays fast
//!
//! * `gpui::list` builds only the visible rows. Every row is exactly
//!   `Theme::row_height` tall; the first row of a day section also carries
//!   that section's header (see "Day sections" below), so the list measures
//!   the rows it draws and estimates the rest at one row height.
//! * The item count comes from `count_threads`; rows are fetched in pages of
//!   [`PAGE_SIZE`] by offset the first time a row of that page is rendered,
//!   so jumping to the end of a 50,000-thread mailbox loads one page. At
//!   most [`MAX_PAGES`] pages are kept; the ones furthest away are dropped.
//! * Each page is turned into [`RowDisplay`]s once, when it arrives: the
//!   sender summary, the smart date, the label chips and the account tag are
//!   ready-made strings. Drawing a row formats nothing and looks nothing up.
//! * Sender pictures: the row's person is chosen with the page
//!   ([`row::avatar_person`]; for rows the user alone wrote, whom they went
//!   to, read in the same background trip as the page). Only rows that are
//!   drawn ask the avatar store, from memory; a miss queues one coalesced
//!   lookup and the row keeps its initials until the picture arrives, made
//!   into a texture once.
//! * After a change, loaded pages stay on screen (marked stale) until their
//!   replacement arrives: no flicker, no blocking.
//! * Switching mailbox is instant: the first page, the count and the cursor
//!   of recently shown views are remembered and shown while the fresh data
//!   loads behind them.
//! * Results carry a generation number; anything that arrives for an older
//!   query is dropped.
//!
//!
//! ## Day sections
//!
//! With `[list] day_headers` on (the default) and conversations in date
//! order, the list is split into "Today", "Yesterday", "Friday 18
//! December", … sections ([`days`]). A header is **not a row**: it is drawn
//! at the top of the first row of its section, inside that row's list item.
//! Row indices (the cursor, the checked range, `cmd-a`, the
//! [`crate::state::Mailbox`] cursor, `thread-row-{ix}`) are therefore the
//! same with and without headers, `j` / `k` cannot land on one, and nothing
//! maps "visual rows" to threads. Whether row `ix` starts a section depends
//! only on rows `ix - 1` and `ix` ([`ThreadList::day_header`], the one
//! place), so headers need no rows beyond the loaded pages; each row's
//! section is computed with its page. A timer re-files the rows when the
//! local date changes.
//!
//! A header shows its section's buttons (check all, read / unread, archive,
//! more) while the pointer is over it, and a right click opens the
//! section's menu; they act on every conversation of the section, loaded
//! or not ([`day_actions`]). The palette's "Select day" checks the cursor's
//! section.
//!
//! Entry points: [`ThreadList::new`], [`ThreadList::select`],
//! [`ThreadListEvent`]. Submodules: [`row`] (display data), [`picker`] and
//! [`label_picker`] (the `l` / `v` pickers, also used by the reader).

pub mod day_actions;
pub mod days;
pub mod label_picker;
pub mod picker;
pub mod reveal;
pub mod row;
pub mod snooze;
pub mod views;

use crate::brand::Illustration;
use crate::format;
use crate::keymap::{
    ApplyLabel, Archive, ClearSelection, MarkRead, MarkUnread, MoveTo, OpenSelected, PageDown,
    PageUp, SelectAll, SelectFirst, SelectLast, SelectNext, SelectPrev, Snooze, ToggleMute,
    ToggleSelect, ToggleStar, Trash, Unsnooze, context, display_keys,
};
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::{self, Accessible as _};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{
    Avatar, Button, ContextMenu, Icon, IconButton, IconName, MenuItem, scroll, tooltip,
};
use day_actions::{DaySection, HeaderSpot};
use days::DayGroup;
use gpui::{
    Action, AnyElement, App, ClickEvent, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, FontWeight, Global, KeyBinding, ListAlignment, ListOffset, MouseButton,
    MouseDownEvent, Pixels, Point, Role, ScrollStrategy, SharedString, Subscription, Task,
    UniformListScrollHandle, Window, actions, div, list, prelude::*, px, uniform_list,
};
use label_picker::{LabelPicker, PickerKind};
use row::{RowContext, RowDisplay};
use rumomail_core::labels::ReservedLabel;
use rumomail_core::mutation::MailAction;
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadPage, ThreadQuery};
use rumomail_core::store::MailStore;
use rumomail_core::{ThreadKey, ThreadSummary, Timestamp};
use snooze::SnoozePicker;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;
use views::{AuxKind, MailViews, ViewsEvent};

/// Rows fetched per store read.
pub const PAGE_SIZE: usize = 100;
/// How long built rows may be reused when a refresh finds the same data:
/// their relative dates ("5 min") are at most this stale.
const DISPLAY_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(30);
/// Pages kept in memory; the ones furthest from the newest are dropped.
pub const MAX_PAGES: usize = 12;
/// Views whose first page and cursor are remembered for instant switching.
pub const VIEW_CACHE_SIZE: usize = 16;
/// Recipients remembered for rows the user alone wrote (Sent); past this
/// the map starts over (rows already built keep theirs).
const RECIPIENTS_LIMIT: usize = 4 * MAX_PAGES * PAGE_SIZE;
/// Size of the picture at the start of a row (the list-row avatar slot).
pub const ROW_AVATAR_SIZE: f32 = 28.;
/// Space between a row's picture and its text.
const ROW_AVATAR_GAP: Pixels = px(10.);

/// Height of a day section's header, drawn above the first row of the
/// section.
pub const DAY_HEADER_HEIGHT: Pixels = px(30.);
/// How often the list checks whether the local date changed (besides
/// waking at midnight): a Mac asleep at midnight wakes to a stale timer.
const DATE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// What a row draws at its start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowAvatar {
    /// No picture column (Compact density, or turned off in Settings).
    Hidden,
    /// The picture when one is known (memory lookup; never waits).
    Picture,
}
/// `cmd-a` checks at most this many conversations.
pub const SELECT_ALL_LIMIT: usize = 5_000;

actions!(
    rumomail_thread_list,
    [
        /// `shift-j` / `shift-down`: extend the checked range downwards.
        ExtendSelectionDown,
        /// `shift-k` / `shift-up`: extend the checked range upwards.
        ExtendSelectionUp,
        /// `alt-r`: retry the failed change of the selected conversations
        /// (the open one in the reader).
        RetryFailed,
        /// Show the messages held for a later time (sidebar, palette).
        GoToScheduled,
    ]
);

/// Frame-driven loads of one page allowed while nothing else changes (no
/// cursor move, no scrolling, no new data). See [`ThreadList::ensure_range`].
pub const MAX_IDLE_PAGE_LOADS: u8 = 3;

struct ListKeysBound;
impl Global for ListKeysBound {}

/// The list's own key bindings (they are not in `keymap.rs`, which belongs
/// to another owner; see the integrator notes).
pub fn key_bindings() -> Vec<KeyBinding> {
    let list = Some(context::THREAD_LIST);
    vec![
        KeyBinding::new("shift-j", ExtendSelectionDown, list),
        KeyBinding::new("shift-down", ExtendSelectionDown, list),
        KeyBinding::new("shift-k", ExtendSelectionUp, list),
        KeyBinding::new("shift-up", ExtendSelectionUp, list),
        KeyBinding::new("alt-r", RetryFailed, Some("ThreadList || Reader")),
    ]
}

fn bind_keys(cx: &mut App) {
    if !cx.has_global::<ListKeysBound>() {
        cx.set_global(ListKeysBound);
        cx.bind_keys(key_bindings());
    }
}

/// Where the list reads its rows from. The store in the app; tests swap in
/// one that fails or counts calls ([`ThreadList::set_source`]).
pub trait ThreadSource: Send + Sync + 'static {
    fn count(&self, query: &ThreadQuery) -> rumomail_core::Result<u64>;
    fn page(&self, query: &ThreadQuery, request: &PageRequest)
    -> rumomail_core::Result<ThreadPage>;
    /// Who the newest message of each thread went to
    /// ([`MailStore::thread_recipients`]); asked only for the rows of a page
    /// on which the user is the only sender. Default: nobody.
    fn recipients(
        &self,
        keys: &[ThreadKey],
    ) -> rumomail_core::Result<Vec<(ThreadKey, rumomail_core::Address)>> {
        let _ = keys;
        Ok(Vec::new())
    }
    /// One conversation's row as the store has it, wherever it is filed
    /// ([`MailStore::get_thread_summaries`]); used to find it in a view
    /// ([`reveal`]). Default: unknown, so it is only found among the rows
    /// already loaded.
    fn summary(&self, key: &ThreadKey) -> rumomail_core::Result<Option<ThreadSummary>> {
        let _ = key;
        Ok(None)
    }
}

struct StoreSource(Arc<dyn MailStore>);

impl ThreadSource for StoreSource {
    fn count(&self, query: &ThreadQuery) -> rumomail_core::Result<u64> {
        self.0.count_threads(query)
    }
    fn page(
        &self,
        query: &ThreadQuery,
        request: &PageRequest,
    ) -> rumomail_core::Result<ThreadPage> {
        self.0.list_threads(query, request)
    }
    fn recipients(
        &self,
        keys: &[ThreadKey],
    ) -> rumomail_core::Result<Vec<(ThreadKey, rumomail_core::Address)>> {
        self.0.thread_recipients(keys)
    }
    fn summary(&self, key: &ThreadKey) -> rumomail_core::Result<Option<ThreadSummary>> {
        Ok(self
            .0
            .get_thread_summaries(std::slice::from_ref(key))?
            .into_iter()
            .next())
    }
}

/// Emitted to whoever owns the list (the shell).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadListEvent {
    /// The cursor moved to this row.
    CursorMoved(usize),
    /// `enter` / `o` / double-click: read this thread.
    Opened(ThreadKey),
    /// `enter` on a scheduled message: open its draft in the composer.
    EditScheduled {
        account: rumomail_core::AccountId,
        draft: rumomail_core::DraftId,
    },
}

/// What the body of the list shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListState {
    /// The first count has not arrived and nothing is cached for the view.
    Loading,
    /// Loading failed and there is nothing to show instead.
    Error(SharedString),
    /// The view has no conversations.
    Empty,
    Rows,
}

struct Page {
    rows: Arc<Vec<ThreadSummary>>,
    display: Arc<Vec<RowDisplay>>,
    /// The clock the rows' relative dates were formatted against.
    built_at: Timestamp,
}

/// What is remembered about a view that was left.
struct CachedView {
    total: usize,
    first_page: Arc<Vec<ThreadSummary>>,
    selected: usize,
    cursor_key: Option<ThreadKey>,
}

/// A shift-extended range: everything between `anchor` and the cursor is
/// checked on top of what was checked before the range began.
struct RangeSelect {
    anchor: usize,
    base: Vec<ThreadKey>,
}

struct HostedPicker {
    view: Entity<LabelPicker>,
    _subscription: Subscription,
}

struct HostedSnooze {
    view: Entity<SnoozePicker>,
    _subscription: Subscription,
}

pub struct ThreadList {
    focus_handle: FocusHandle,
    /// The conversation rows' list element state (scroll position, measured
    /// row heights). Its item count follows `total` in [`Self::prepare_list`].
    list_state: gpui::ListState,
    /// The row to bring into view at the next frame, once the list knows the
    /// current row count.
    reveal: Option<usize>,
    /// Bring `reveal` toward the middle of the list when it is far off
    /// screen (a conversation opened from elsewhere; [`reveal`]).
    reveal_centered: bool,
    /// The conversation being brought into the list ([`reveal`]): the
    /// cursor sits on its row while that row's page loads.
    revealing: Option<ThreadKey>,
    /// The conversation being looked up in the store, while it is.
    locating: Option<ThreadKey>,
    /// A view switched to for a conversation, with its row there.
    pending_reveal: Option<reveal::PendingReveal>,
    /// Finding where a conversation is filed (store reads).
    reveal_task: Task<()>,
    /// Another view: the list starts over (top, unmeasured) at the next frame.
    list_reset: bool,
    /// What the last frame laid out with: day headers drawn, row height. A
    /// change measures the rows again.
    laid_out: Option<(bool, Pixels)>,
    /// Header text per day section, made once.
    day_labels: HashMap<DayGroup, SharedString>,
    mailbox: Entity<Mailbox>,
    source: Arc<dyn ThreadSource>,
    query: ThreadQuery,
    /// Bumped whenever results of earlier reads must be ignored.
    generation: u64,
    total: usize,
    pages: HashMap<usize, Page>,
    /// Loaded pages that predate the last change.
    stale: HashSet<usize>,
    in_flight: HashSet<usize>,
    /// Pages whose last read failed (not retried until asked).
    failed: HashSet<usize>,
    selected: usize,
    /// The way the cursor last moved: 1 down the list, -1 up. The reader
    /// warms more conversations that way ([`Mailbox::upcoming`]).
    travel: isize,
    /// The thread the cursor was last seen on; the cursor follows it when
    /// rows shift underneath.
    cursor_key: Option<ThreadKey>,
    /// Pages asked for since the last frame started; never evicted.
    wanted: HashSet<usize>,
    /// The reader shows a conversation that is not the cursor row because
    /// something else opened it (see [`ThreadList::sync_cursor`]).
    detached: bool,
    /// True until the first count for the current query has arrived.
    loading: bool,
    error: Option<SharedString>,
    now: Timestamp,
    /// Mirror of [`Mailbox::selection`] for O(1) lookups while drawing.
    checked: HashSet<ThreadKey>,
    range: Option<RangeSelect>,
    view_cache: HashMap<ThreadQuery, CachedView>,
    cache_order: VecDeque<ThreadQuery>,
    /// Fingerprint of everything row display data is derived from besides
    /// the rows themselves (accounts, labels, shared labels).
    decor_signature: u64,
    /// Whether the list had keyboard focus when it was last drawn.
    was_focused: bool,
    label_picker: Option<HostedPicker>,
    snooze_picker: Option<HostedSnooze>,
    /// The right-click menu of a row (A6), while it is open.
    row_menu: Option<(Entity<ContextMenu>, Subscription)>,
    /// The row under the pointer: its time gives way to archive, snooze
    /// and star buttons (A6).
    hovered_row: Option<usize>,
    /// The day header under the pointer: it shows its section's buttons
    /// ([`day_actions`]).
    hovered_header: Option<HeaderSpot>,
    /// The header whose menu is open (it keeps its buttons meanwhile).
    header_menu: Option<HeaderSpot>,
    /// The section the sticky header showed at the last frame.
    sticky_section: Option<DaySection>,
    /// What a day action last checked, for which section: that header keeps
    /// its buttons while the checked conversations are still exactly these.
    day_selection: Option<(DayGroup, Vec<ThreadKey>)>,
    /// Reading a day section that is not all loaded, to act on it.
    day_task: Task<()>,
    /// Who the newest message went to, for loaded rows on which the user is
    /// the only sender: their picture stands for the row (Sent).
    recipients: HashMap<ThreadKey, rumomail_core::Address>,
    /// Outbox state per conversation and the Outbox / Scheduled / Contacts
    /// views of this pane.
    views: Entity<MailViews>,
    /// The auxiliary view shown when the list was last told about a change.
    aux: Option<AuxKind>,
    aux_scroll: UniformListScrollHandle,
    /// How often each page was loaded because a frame asked for it, since
    /// the last thing that legitimately changes what a frame needs.
    idle_loads: HashMap<usize, u8>,
    /// Scroll offset at the last frame (scrolling resets `idle_loads`).
    last_scroll_top: ListOffset,
    select_all: Task<()>,
    /// Re-files the rows when the local date changes.
    _date_watch: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ThreadListEvent> for ThreadList {}

impl Focusable for ThreadList {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ThreadList {
    pub fn new(cx: &mut Context<Self>) -> Self {
        bind_keys(cx);
        let mailbox = AppState::mailbox(cx);
        let views = MailViews::global(cx);
        let subscriptions = vec![
            cx.subscribe(&mailbox, Self::on_mailbox_event),
            cx.observe(&mailbox, |_, _, cx| cx.notify()),
            cx.observe(&views, Self::on_views_changed),
            cx.subscribe(&views, |_, _, event: &ViewsEvent, cx| match event {
                ViewsEvent::EditScheduled { account, draft } => {
                    cx.emit(ThreadListEvent::EditScheduled {
                        account: *account,
                        draft: draft.clone(),
                    });
                }
            }),
        ];
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            list_state: gpui::ListState::new(0, ListAlignment::Top, px(0.)),
            reveal: None,
            reveal_centered: false,
            revealing: None,
            locating: None,
            pending_reveal: None,
            reveal_task: Task::ready(()),
            list_reset: true,
            laid_out: None,
            day_labels: HashMap::new(),
            source: Arc::new(StoreSource(AppState::store(cx))),
            query: mailbox.read(cx).query().clone(),
            mailbox,
            generation: 0,
            total: 0,
            pages: HashMap::new(),
            stale: HashSet::new(),
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            selected: 0,
            travel: 1,
            cursor_key: None,
            wanted: HashSet::new(),
            detached: false,
            loading: true,
            error: None,
            now: Timestamp::now(),
            checked: HashSet::new(),
            range: None,
            view_cache: HashMap::new(),
            cache_order: VecDeque::new(),
            decor_signature: 0,
            was_focused: true,
            label_picker: None,
            snooze_picker: None,
            views,
            aux: None,
            aux_scroll: UniformListScrollHandle::new(),
            idle_loads: HashMap::new(),
            last_scroll_top: ListOffset::default(),
            select_all: Task::ready(()),
            _date_watch: Self::watch_the_date(cx),
            row_menu: None,
            hovered_row: None,
            hovered_header: None,
            header_menu: None,
            sticky_section: None,
            day_selection: None,
            day_task: Task::ready(()),
            recipients: HashMap::new(),
            _subscriptions: subscriptions,
        };
        this.decor_signature = this.compute_decor_signature(cx);
        // Start-up: the first page was read while GPUI was starting
        // (`startup::prefetch_now`), before any sync started; show it in the
        // first frame without firing a redundant reload right away.
        match crate::startup::take_page(&this.query) {
            Some(first) => {
                this.total = first.total as usize;
                this.loading = false;
                this.learn_recipients(first.recipients);
                let rows = Arc::new(first.page.threads);
                let display = Arc::new(this.build_displays(&rows, cx));
                this.pages.insert(
                    0,
                    Page {
                        rows,
                        display,
                        built_at: this.now,
                    },
                );
                this.sync_cursor(cx);
                crate::startup::mark("list_page_loaded");
            }
            None => this.reload(cx),
        }
        this
    }

    // ---- model ----

    /// Number of threads in the current view (0 while the first count loads).
    pub fn len(&self) -> usize {
        self.total
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// The row at `index`, if its page has been loaded.
    pub fn row(&self, index: usize) -> Option<&ThreadSummary> {
        self.pages
            .get(&(index / PAGE_SIZE))
            .and_then(|page| page.rows.get(index % PAGE_SIZE))
    }

    /// The precomputed display data of the row at `index`.
    pub fn row_display(&self, index: usize) -> Option<&RowDisplay> {
        self.pages
            .get(&(index / PAGE_SIZE))
            .and_then(|page| page.display.get(index % PAGE_SIZE))
    }

    pub fn selected_thread(&self) -> Option<&ThreadSummary> {
        self.row(self.selected)
    }

    /// How many pages are in memory (tests assert paging stays lazy).
    pub fn loaded_pages(&self) -> usize {
        self.pages.len()
    }

    /// What the body shows right now.
    pub fn state(&self) -> ListState {
        if self.total > 0 {
            ListState::Rows
        } else if let Some(error) = &self.error {
            ListState::Error(error.clone())
        } else if self.loading {
            ListState::Loading
        } else {
            ListState::Empty
        }
    }

    /// The last load error, also while older rows are still shown.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The open `h` picker, if any.
    pub fn snooze_picker(&self) -> Option<&Entity<SnoozePicker>> {
        self.snooze_picker.as_ref().map(|hosted| &hosted.view)
    }

    /// The Outbox / Scheduled / Contacts view shown instead of
    /// conversations, if any.
    pub fn aux_view(&self) -> Option<AuxKind> {
        self.aux
    }

    /// The shared outbox and auxiliary-view model.
    pub fn views(&self) -> &Entity<MailViews> {
        &self.views
    }

    /// Drop a loaded page from memory (the rows come back the next time a
    /// frame needs them). Returns whether it was loaded.
    pub fn forget_page(&mut self, page: usize, cx: &mut Context<Self>) -> bool {
        let dropped = self.pages.remove(&page).is_some();
        self.stale.remove(&page);
        if dropped {
            cx.notify();
        }
        dropped
    }

    /// How often `page` was loaded by frames alone since the last cursor
    /// move, scroll or data change (tests of the paging bound).
    pub fn idle_loads_of(&self, page: usize) -> u8 {
        self.idle_loads.get(&page).copied().unwrap_or(0)
    }

    /// The open `l` / `v` picker, if any.
    pub fn label_picker(&self) -> Option<&Entity<LabelPicker>> {
        self.label_picker.as_ref().map(|hosted| &hosted.view)
    }

    /// Read rows from somewhere else (tests: a source that fails).
    pub fn set_source(&mut self, source: Arc<dyn ThreadSource>, cx: &mut Context<Self>) {
        self.source = source;
        self.view_cache.clear();
        self.cache_order.clear();
        self.clear_rows();
        self.start_loading(cx);
    }

    // ---- loading ----

    fn clear_rows(&mut self) {
        self.pages.clear();
        self.stale.clear();
        self.in_flight.clear();
        self.failed.clear();
        self.total = 0;
        self.selected = 0;
        self.cursor_key = None;
        self.loading = true;
        self.error = None;
    }

    /// Remember the view being left so coming back is instant.
    fn remember_view(&mut self) {
        let Some(first_page) = self.pages.get(&0).map(|page| page.rows.clone()) else {
            return;
        };
        if self.total == 0 {
            return;
        }
        let query = self.query.clone();
        self.cache_order.retain(|cached| cached != &query);
        self.cache_order.push_back(query.clone());
        self.view_cache.insert(
            query,
            CachedView {
                total: self.total,
                first_page,
                selected: self.selected,
                cursor_key: self.cursor_key.clone(),
            },
        );
        while self.cache_order.len() > VIEW_CACHE_SIZE {
            if let Some(oldest) = self.cache_order.pop_front() {
                self.view_cache.remove(&oldest);
            }
        }
    }

    /// The query changed: show what is remembered about the new view (or a
    /// loading state) and fetch it fresh.
    fn reload(&mut self, cx: &mut Context<Self>) {
        let query = self.mailbox.read(cx).query().clone();
        if query != self.query {
            self.remember_view();
        }
        self.query = query;
        self.range = None;
        self.clear_rows();
        if let Some(cached) = self.view_cache.get(&self.query) {
            let rows = cached.first_page.clone();
            self.total = cached.total;
            self.loading = false;
            // Only a cursor inside the remembered page can be restored
            // without waiting.
            if cached.selected < rows.len() {
                self.selected = cached.selected;
                self.cursor_key = cached.cursor_key.clone();
            }
            let display = Arc::new(self.build_displays(&rows, cx));
            self.pages.insert(
                0,
                Page {
                    rows,
                    display,
                    built_at: self.now,
                },
            );
            self.stale.insert(0);
        }
        // Switched to for a conversation opened elsewhere: start on its row.
        let pending = self.pending_reveal.take();
        if let Some(pending) = pending.filter(|pending| pending.query == self.query) {
            self.start_at(pending.index, pending.key);
        }
        self.list_reset = true;
        self.reveal = Some(self.selected);
        self.start_loading(cx);
        self.sync_cursor(cx);
    }

    fn start_loading(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.idle_loads.clear();
        self.in_flight.clear();
        self.failed.clear();
        self.now = Timestamp::now();
        self.load_count(cx);
        self.request_page(0, cx);
        if self.selected >= PAGE_SIZE {
            self.request_page(self.selected / PAGE_SIZE, cx);
        }
        cx.notify();
    }

    /// The data changed: keep showing what we have, refetch behind it.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.idle_loads.clear();
        self.in_flight.clear();
        self.failed.clear();
        self.stale = self.pages.keys().copied().collect();
        self.now = Timestamp::now();
        self.load_count(cx);
        self.request_page(self.selected / PAGE_SIZE, cx);
        cx.notify();
    }

    /// Try again after an error (the Retry button, `enter` on the error).
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        if self.total == 0 {
            self.loading = true;
        }
        self.refresh(cx);
        self.request_page(0, cx);
    }

    fn load_count(&mut self, cx: &mut Context<Self>) {
        let (source, query, generation) =
            (self.source.clone(), self.query.clone(), self.generation);
        cx.spawn(async move |this, cx| {
            let count = cx
                .background_spawn(async move { source.count(&query) })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match count {
                    Ok(count) => {
                        crate::startup::mark("list_count_loaded");
                        this.total = count as usize;
                        // Pages past the new end no longer exist.
                        let total = this.total;
                        let last_page = total.saturating_sub(1) / PAGE_SIZE;
                        this.pages.retain(|page, _| total > 0 && *page <= last_page);
                        this.stale.retain(|page| this.pages.contains_key(page));
                        this.selected = this.selected.min(this.total.saturating_sub(1));
                    }
                    Err(error) => {
                        tracing::error!(%error, "counting threads failed");
                        this.error = Some(error.to_string().into());
                    }
                }
                this.loading = false;
                this.sync_cursor(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn request_page(&mut self, page: usize, cx: &mut Context<Self>) {
        if !self.in_flight.insert(page) {
            return;
        }
        let (source, query, generation) =
            (self.source.clone(), self.query.clone(), self.generation);
        let own = self.mailbox.read(cx).me().clone();
        cx.spawn(async move |this, cx| {
            let request = PageRequest::offset((page * PAGE_SIZE) as u64, PAGE_SIZE as u32);
            let result = cx
                .background_spawn(async move {
                    let page = source.page(&query, &request)?;
                    // Rows the user alone wrote show whom they wrote to: one
                    // small read for just those rows, in the same trip.
                    let alone: Vec<ThreadKey> = page
                        .threads
                        .iter()
                        .filter(|thread| only_sender_is_me(thread, &own))
                        .map(|thread| thread.key.clone())
                        .collect();
                    let recipients = if alone.is_empty() {
                        Vec::new()
                    } else {
                        source.recipients(&alone).unwrap_or_else(|error| {
                            tracing::warn!(%error, "reading recipients for list rows failed");
                            Vec::new()
                        })
                    };
                    Ok::<_, rumomail_core::Error>((page, recipients))
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.in_flight.remove(&page);
                match result {
                    Ok((result, recipients)) => {
                        crate::startup::mark("list_page_loaded");
                        let new_recipients = this.learn_recipients(recipients);
                        let was_stale = this.stale.remove(&page);
                        this.failed.remove(&page);
                        if this.failed.is_empty() {
                            this.error = None;
                        }
                        let rows = Arc::new(result.threads);
                        // A refresh that found the same rows (the usual case
                        // while older mail is downloaded: it lands far below
                        // the loaded pages) keeps the rows already built.
                        // Building a page costs a few milliseconds of the
                        // frame it lands in; several accounts backfilling
                        // made that a steady trickle of long frames (P1).
                        let unchanged = this.pages.get(&page).filter(|loaded| {
                            !new_recipients
                                && *loaded.rows == *rows
                                && this.now.since(loaded.built_at) < DISPLAY_MAX_AGE
                        });
                        let (display, built_at) = match unchanged {
                            Some(loaded) => (loaded.display.clone(), loaded.built_at),
                            None => (Arc::new(this.build_displays(&rows, cx)), this.now),
                        };
                        let next = if was_stale {
                            this.rows_after_cursor(page)
                        } else {
                            Vec::new()
                        };
                        this.pages.insert(
                            page,
                            Page {
                                rows,
                                display,
                                built_at,
                            },
                        );
                        this.remeasure_page(page);
                        this.evict_far_pages(page);
                        if was_stale && page == this.selected / PAGE_SIZE {
                            this.follow_cursor(&next);
                        }
                        this.apply_range(cx);
                    }
                    Err(error) => {
                        // Keep whatever is on screen; do not retry by itself
                        // (drawing the list would ask again every frame).
                        tracing::error!(%error, page, "loading threads failed");
                        this.failed.insert(page);
                        this.error = Some(error.to_string().into());
                    }
                }
                this.sync_cursor(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Make sure the pages covering `range` are loaded and fresh. Called
    /// while a frame is drawn.
    ///
    /// A page that arrives redraws the list, and the redraw asks for what it
    /// needs: if a needed page were ever dropped again by the eviction, the
    /// two would feed each other for ever (the app would spin, and a window
    /// test would never leave `run_until_parked`; T1). The eviction keeps
    /// the pages a frame asked for, and this is the backstop that makes the
    /// cycle impossible rather than unlikely: while nothing changes what a
    /// frame needs (no cursor move, no scrolling, no new data), frames load
    /// a page at most [`MAX_IDLE_PAGE_LOADS`] times. After that the page
    /// is treated like a failed read: the rows stay skeletons and the
    /// Retry banner explains, instead of the pane burning a core.
    fn ensure_range(&mut self, range: &Range<usize>, cx: &mut Context<Self>) {
        if range.is_empty() {
            return;
        }
        for page in (range.start / PAGE_SIZE)..=((range.end - 1) / PAGE_SIZE) {
            self.wanted.insert(page);
            let wanted = !self.pages.contains_key(&page) || self.stale.contains(&page);
            if !wanted || self.failed.contains(&page) || self.in_flight.contains(&page) {
                continue;
            }
            let loads = self.idle_loads.entry(page).or_insert(0);
            if *loads >= MAX_IDLE_PAGE_LOADS {
                tracing::error!(
                    page,
                    "a page of the thread list kept reloading with nothing changing; stopped"
                );
                self.failed.insert(page);
                self.error = Some("Loading this part of the list kept restarting.".into());
                continue;
            }
            *loads += 1;
            self.request_page(page, cx);
        }
    }

    /// Keep memory bounded while scrolling through a huge mailbox: drop the
    /// pages farthest from the cursor. Pages the last frame drew from are
    /// kept (the list also asks for row 0 every frame to measure a row, so
    /// evicting by distance alone would reload and evict forever).
    fn evict_far_pages(&mut self, newest: usize) {
        while self.pages.len() > MAX_PAGES {
            let cursor_page = self.selected / PAGE_SIZE;
            let Some(victim) = self
                .pages
                .keys()
                .copied()
                .filter(|page| {
                    *page != newest && *page != cursor_page && !self.wanted.contains(page)
                })
                .max_by_key(|page| page.abs_diff(cursor_page))
            else {
                break;
            };
            self.pages.remove(&victim);
            self.stale.remove(&victim);
        }
    }

    /// Rows shifted under the cursor (new mail above it, an undo): stay on
    /// the same conversation. At the very top of a focused list the cursor
    /// stays at the top instead, so the newest conversation is the one
    /// selected. A cursor thread that is gone leaves the cursor where it is:
    /// the next conversation has moved up into its place.
    /// When it is gone, the cursor goes to the first of `next` still listed.
    fn follow_cursor(&mut self, next: &[ThreadKey]) {
        let Some(key) = self.cursor_key.clone() else {
            return;
        };
        if self.row(self.selected).is_some_and(|row| row.key == key) {
            return;
        }
        if self.was_focused && self.selected == 0 {
            return;
        }
        let find = |key: &ThreadKey| {
            self.pages
                .iter()
                .filter(|(page, _)| !self.stale.contains(page))
                .find_map(|(page, loaded)| {
                    loaded
                        .rows
                        .iter()
                        .position(|row| row.key == *key)
                        .map(|offset| page * PAGE_SIZE + offset)
                })
        };
        if let Some(index) = find(&key).or_else(|| next.iter().find_map(find)) {
            self.selected = index;
            self.reveal = Some(index);
        }
    }

    /// The rows of `page` below the cursor, as they are before a refresh:
    /// where the cursor goes when its own row, and others with it, are gone.
    fn rows_after_cursor(&self, page: usize) -> Vec<ThreadKey> {
        let Some(loaded) = self.pages.get(&page) else {
            return Vec::new();
        };
        let at = loaded
            .rows
            .iter()
            .position(|row| Some(&row.key) == self.cursor_key.as_ref());
        at.map_or(Vec::new(), |at| {
            let below = loaded.rows[at + 1..].iter();
            below.map(|row| row.key.clone()).collect()
        })
    }

    fn on_mailbox_event(
        &mut self,
        mailbox: Entity<Mailbox>,
        event: &MailboxEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            MailboxEvent::QueryChanged => {
                self.detached = false;
                self.reload(cx);
            }
            MailboxEvent::OpenThreadChanged => self.on_open_thread_changed(cx),
            MailboxEvent::ThreadsChanged(changes)
                if self.query.scope.includes(changes.account_id) =>
            {
                self.refresh(cx);
            }
            MailboxEvent::Service(rumomail_core::ServiceEvent::SnoozeEnded {
                account_id, ..
            }) if self.query.scope.includes(*account_id) => {
                self.refresh(cx);
            }
            MailboxEvent::SelectionChanged => {
                let selection = mailbox.read(cx).selection();
                if selection.is_empty() {
                    self.range = None;
                }
                if selection.len() != self.checked.len()
                    || !selection.iter().all(|key| self.checked.contains(key))
                {
                    self.checked = selection.iter().cloned().collect();
                }
                cx.notify();
            }
            MailboxEvent::AccountsChanged
            | MailboxEvent::LabelsChanged(_)
            | MailboxEvent::SharedLabelsChanged => {
                // Label counts change with every action; chips and tags only
                // need rebuilding when names, colours or links changed.
                let signature = self.compute_decor_signature(cx);
                if signature != self.decor_signature {
                    self.decor_signature = signature;
                    self.rebuild_displays(cx);
                }
                // The first load can race account creation (onboarding).
                // Not while the first read is still running: at start-up
                // the accounts arrive in the middle of it, and asking again
                // threw the first page away and doubled the cold start.
                if matches!(event, MailboxEvent::AccountsChanged)
                    && self.total == 0
                    && !self.loading
                    && self.in_flight.is_empty()
                {
                    self.refresh(cx);
                }
            }
            _ => {}
        }
    }

    // ---- display data ----

    fn compute_decor_signature(&self, cx: &App) -> u64 {
        let mailbox = self.mailbox.read(cx);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for account in mailbox.accounts() {
            (account.id, &account.email, &account.alias, &account.color).hash(&mut hasher);
            account.color_index.hash(&mut hasher);
            for label in mailbox.labels(account.id) {
                (
                    &label.id,
                    &label.name,
                    &label.color,
                    &label.local.color_override,
                )
                    .hash(&mut hasher);
            }
        }
        // Every address that reads "me" (accounts and their aliases).
        mailbox.me().emails().hash(&mut hasher);
        for shared in mailbox.shared_labels() {
            (shared.id, &shared.name, &shared.color).hash(&mut hasher);
            for link in &shared.links {
                (link.account_id, &link.label_id).hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    fn build_displays(&self, rows: &[ThreadSummary], cx: &App) -> Vec<RowDisplay> {
        // Warm the sender pictures the reader is about to show for this page
        // (lowest priority, off the UI thread; a no-op without a resolver).
        crate::ui::components::avatar::prefetch(
            cx,
            rows.iter()
                .flat_map(|thread| thread.participants.iter().rev().take(2))
                .map(|address| address.email.as_str()),
            rumomail_avatars::AvatarSlot::ReaderHeader,
        );
        let theme = Theme::get(cx);
        let mailbox = self.mailbox.read(cx);
        let context = RowContext {
            now: self.now,
            show_account: self.query.scope == AccountScope::All && mailbox.accounts().len() > 1,
            view: &self.query.view,
            shared: mailbox.shared_labels(),
            me: Some(mailbox.me()),
        };
        rows.iter()
            .map(|thread| {
                let account = mailbox.account(thread.key.account_id);
                RowDisplay::build(
                    thread,
                    account,
                    account.map(|account| theme.account_tag(account)),
                    mailbox.labels(thread.key.account_id),
                    self.recipients.get(&thread.key),
                    &context,
                )
            })
            .collect()
    }

    /// Remember who rows the user alone wrote went to. Returns whether
    /// anything was new (rows built without it must be built again).
    fn learn_recipients(&mut self, found: Vec<(ThreadKey, rumomail_core::Address)>) -> bool {
        if found.is_empty() {
            return false;
        }
        if self.recipients.len() + found.len() > RECIPIENTS_LIMIT {
            self.recipients.clear();
        }
        let mut new = false;
        for (key, address) in found {
            if self.recipients.get(&key) != Some(&address) {
                self.recipients.insert(key, address);
                new = true;
            }
        }
        new
    }

    fn rebuild_displays(&mut self, cx: &mut Context<Self>) {
        let rebuilt: Vec<(usize, Arc<Vec<RowDisplay>>)> = self
            .pages
            .iter()
            .map(|(page, loaded)| (*page, Arc::new(self.build_displays(&loaded.rows, cx))))
            .collect();
        for (page, display) in rebuilt {
            if let Some(loaded) = self.pages.get_mut(&page) {
                loaded.display = display;
            }
        }
        self.list_state.remeasure();
        cx.notify();
    }

    // ---- day sections ----

    /// Whether the conversations are split into day sections: the setting
    /// is on, the pane shows conversations (not the Outbox, Scheduled or
    /// Contacts) and they are listed in date order.
    pub fn day_headers_shown(&self, cx: &App) -> bool {
        day_headers_enabled(cx) && self.aux.is_none() && sorted_by_date(&self.query.view)
    }

    /// The day section whose header is drawn above row `ix`, if any (see
    /// "Day sections" in the module docs). This is the one place rows map to
    /// headers. Undecided, so no header, while the row or the one above it
    /// is not loaded; the header appears when they are.
    pub fn day_header(&self, ix: usize, cx: &App) -> Option<DayGroup> {
        if !self.day_headers_shown(cx) {
            return None;
        }
        self.section_start(ix)
    }

    /// [`Self::day_header`] without the setting and view checks.
    fn section_start(&self, ix: usize) -> Option<DayGroup> {
        let this = self.row_display(ix)?.day;
        let above = ix
            .checked_sub(1)
            .and_then(|above| self.row_display(above))
            .and_then(|row| row.day);
        if days::starts_section(above, this, ix == 0) {
            this
        } else {
            None
        }
    }

    /// The text of a section's header (made once per section).
    pub fn day_label(&mut self, group: DayGroup) -> SharedString {
        self.day_labels
            .entry(group)
            .or_insert_with(|| group.label().into())
            .clone()
    }

    /// The section the cursor enters moving from row `from` to row `to`,
    /// when it is another one: said aloud, like the header a sighted user
    /// sees go by.
    fn entered_section(&mut self, from: usize, to: usize, cx: &App) -> Option<SharedString> {
        if !self.day_headers_shown(cx) {
            return None;
        }
        let to = self.row_display(to)?.day?;
        let from = self.row_display(from).and_then(|row| row.day);
        (from != Some(to)).then(|| self.day_label(to))
    }

    /// A page's rows changed: their headers may have too. The list measures
    /// them again when it next draws them (the row after the page as well:
    /// whether it starts a section depends on the page's last row).
    fn remeasure_page(&mut self, page: usize) {
        let count = self.list_state.item_count();
        let start = page * PAGE_SIZE;
        let end = (start + PAGE_SIZE + 1).min(count);
        if start < end {
            self.list_state.remeasure_items(start..end);
        }
    }

    /// Wake when the local date changes (at midnight, and every
    /// [`DATE_CHECK_INTERVAL`] in case the Mac slept through it) and file
    /// the rows under their new sections: Today becomes Yesterday.
    fn watch_the_date(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut today = days::local_today();
            loop {
                let wait = days::until_next_local_day().min(DATE_CHECK_INTERVAL)
                    + std::time::Duration::from_secs(1);
                cx.background_executor().timer(wait).await;
                let now = days::local_today();
                if now == today {
                    continue;
                }
                today = now;
                if this
                    .update(cx, |this, cx| this.on_date_changed(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    /// A new day: rows say "Yesterday" for what was "Today", and their
    /// dates are formatted against the new clock.
    pub fn on_date_changed(&mut self, cx: &mut Context<Self>) {
        self.now = Timestamp::now();
        self.day_labels.clear();
        self.rebuild_displays(cx);
    }

    /// Bring the list element in line with the model before a frame lays it
    /// out: its item count, a reset for another view, row heights to measure
    /// again, and the row to scroll into view.
    fn prepare_list(&mut self, headers: bool, fallback_height: Pixels, cx: &App) {
        let row_height = Theme::get(cx).row_height;
        let count = self.list_state.item_count();
        if std::mem::take(&mut self.list_reset)
            || self
                .laid_out
                .is_some_and(|(_, height)| height != row_height)
        {
            // Another view, or another density: heights measured so far
            // are wrong; the cursor row is brought back into view.
            self.list_state
                .reset_with_uniform_height(self.total, row_height);
            self.reveal = self.reveal.or(Some(self.selected));
        } else if count < self.total {
            // More rows (new mail at the top shifts the rest down by index;
            // their heights are measured again as they are drawn).
            self.list_state.splice(count..count, self.total - count);
        } else if count > self.total {
            self.list_state.splice(self.total..count, 0);
        }
        if self
            .laid_out
            .is_some_and(|(shown, height)| shown != headers && height == row_height)
        {
            self.list_state.remeasure();
        }
        self.laid_out = Some((headers, row_height));
        let centered = std::mem::take(&mut self.reveal_centered);
        if let Some(ix) = self.reveal.take()
            && ix < self.total
        {
            if centered {
                let height = self.list_state.viewport_bounds().size.height;
                let height = if height > px(0.) {
                    height
                } else {
                    fallback_height
                };
                self.reveal_row_centered(ix, headers, row_height, height);
            } else {
                self.reveal_row(ix, headers, row_height);
            }
        }
    }

    /// Scroll row `ix` into view (the least scrolling that shows it). With
    /// day sections, a row that goes to the top is placed below the sticky
    /// header rather than under it.
    fn reveal_row(&mut self, ix: usize, headers: bool, row_height: Pixels) {
        let top = self.list_state.logical_scroll_top();
        // A row that starts a section shows its own header at the top.
        let inset = headers && self.section_start(ix).is_none();
        let above = ix < top.item_ix || (ix == top.item_ix && top.offset_in_item > px(0.));
        let under_header =
            inset && ix >= top.item_ix && self.item_top(top, ix, row_height) < DAY_HEADER_HEIGHT;
        if above || under_header {
            self.list_state.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.),
            });
            if inset {
                self.list_state.scroll_by(-DAY_HEADER_HEIGHT);
            }
        } else {
            self.list_state.scroll_to_reveal_item(ix);
        }
    }

    /// Height of list item `ix`: a row, plus a header when it starts a
    /// section (only called while headers are shown).
    fn item_height(&self, ix: usize, row_height: Pixels) -> Pixels {
        match self.section_start(ix) {
            Some(_) => row_height + DAY_HEADER_HEIGHT,
            None => row_height,
        }
    }

    /// Where item `ix` (at or below the scroll top) starts, from the top of
    /// the list's viewport. Exact for the few rows below the top that the
    /// sticky header needs: their heights follow from the rows.
    fn item_top(&self, top: ListOffset, ix: usize, row_height: Pixels) -> Pixels {
        (top.item_ix..ix).fold(-top.offset_in_item, |y, above| {
            y + self.item_height(above, row_height)
        })
    }

    /// The sticky header: the section of the row at the top of the list,
    /// once that section's own header has scrolled away. The next section's
    /// header pushes it up as it arrives. `None` at the very top and while
    /// the top row is not loaded.
    fn sticky_header(&mut self, row_height: Pixels) -> Option<(DayGroup, Pixels)> {
        self.sticky_section = None;
        let top = self.list_state.logical_scroll_top();
        if top.item_ix == 0 && top.offset_in_item <= px(0.) {
            return None;
        }
        let group = self.row_display(top.item_ix)?.day?;
        self.sticky_section = Some(DaySection {
            anchor: top.item_ix,
            group,
        });
        // At most two rows can start within one header height of the top.
        let mut offset = px(0.);
        for next in top.item_ix + 1..(top.item_ix + 3).min(self.total) {
            let y = self.item_top(top, next, row_height);
            if y >= DAY_HEADER_HEIGHT {
                break;
            }
            if self.section_start(next).is_some() {
                offset = y - DAY_HEADER_HEIGHT;
                break;
            }
        }
        Some((group, offset))
    }

    // ---- cursor ----

    /// Publish the cursor row to the mailbox; the reader previews it.
    ///
    /// While the reader shows a conversation that something else opened and
    /// that is not the cursor row (a notification, the palette, a search
    /// hit outside the loaded rows), refreshes leave it alone: only a cursor
    /// move by the user replaces it.
    fn sync_cursor(&mut self, cx: &mut Context<Self>) {
        if self.aux.is_some() || self.views.read(cx).kind().is_some() {
            // The pane shows the Outbox or Contacts: no conversation is
            // under the cursor, and thread keys must not find one.
            return;
        }
        self.settle_reveal();
        let key = self.selected_thread().map(|thread| thread.key.clone());
        if key.is_none() && (self.total > 0 || self.loading) {
            // The page is still loading; keep what is shown until it arrives.
            return;
        }
        self.cursor_key = key.clone();
        let keep_open = self.detached;
        let upcoming = self.upcoming();
        self.mailbox.update(cx, |mailbox, cx| {
            mailbox.set_cursor(key.clone(), cx);
            if !(keep_open && mailbox.open_thread().is_some()) {
                // Before the reader is told: it keeps what it warmed for
                // these (and for the cursor row) and drops the rest.
                mailbox.set_upcoming(upcoming, cx);
                mailbox.set_open_thread(key, cx);
            }
        });
    }

    /// The loaded conversations around the cursor, nearest first: the next
    /// [`WARM_AHEAD`] the way the cursor last moved and
    /// [`WARM_BEHIND`] the other way ([`Mailbox::upcoming`]).
    fn upcoming(&self) -> Vec<ThreadKey> {
        use crate::ui::reader::warm::{WARM_AHEAD, WARM_BEHIND};
        let at = self.selected as isize;
        let way = if self.travel < 0 { -1 } else { 1 };
        // Next, the one just left (likely wanted back soon), then on the
        // way the cursor moves, then further back.
        let mut ahead = (1..=WARM_AHEAD as isize).map(|n| at + n * way);
        let mut behind = (1..=WARM_BEHIND as isize).map(|n| at - n * way);
        let mut steps: Vec<isize> = Vec::with_capacity(WARM_AHEAD + WARM_BEHIND);
        steps.extend(ahead.next());
        steps.extend(behind.next());
        steps.extend(ahead);
        steps.extend(behind);
        steps
            .into_iter()
            .filter(|ix| *ix >= 0 && (*ix as usize) < self.total)
            .filter_map(|ix| self.row(ix as usize).map(|thread| thread.key.clone()))
            .collect()
    }

    /// Something other than the cursor changed what the reader shows: put
    /// the cursor on that conversation when it is in the list.
    fn on_open_thread_changed(&mut self, cx: &mut Context<Self>) {
        let open = self.mailbox.read(cx).open_thread().cloned();
        if open.is_some() && (open == self.revealing || open == self.locating) {
            // Being brought into the list already.
            return;
        }
        if open == self.cursor_key {
            self.detached = false;
            return;
        }
        let Some(open) = open else {
            // The open conversation went away: preview the cursor row again.
            self.detached = false;
            self.sync_cursor(cx);
            return;
        };
        match self.loaded_index(&open) {
            Some(index) => {
                self.detached = false;
                self.revealing = None;
                self.locating = None;
                self.reveal_task = Task::ready(());
                self.range = None;
                self.selected = index;
                self.cursor_key = Some(open.clone());
                let upcoming = self.upcoming();
                self.mailbox.update(cx, |mailbox, cx| {
                    mailbox.set_cursor(Some(open), cx);
                    mailbox.set_upcoming(upcoming, cx);
                });
                self.reveal = Some(index);
                cx.emit(ThreadListEvent::CursorMoved(index));
            }
            None => {
                // Somewhere in the view beyond the loaded rows, perhaps:
                // look it up (without leaving the view).
                self.detached = true;
                self.locate(open, reveal::RevealIn::CurrentView, cx);
            }
        }
        cx.notify();
    }

    fn move_cursor(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.total == 0 {
            return;
        }
        let index = index.min(self.total - 1);
        self.detached = false;
        self.idle_loads.clear();
        if index != self.selected {
            self.travel = if index > self.selected { 1 } else { -1 };
            let entered = self.entered_section(self.selected, index, cx);
            self.selected = index;
            cx.emit(ThreadListEvent::CursorMoved(index));
            if let Some(section) = entered {
                a11y::announce(section, cx);
            }
        }
        self.ensure_range(&(index..index + 1), cx);
        self.sync_cursor(cx);
        self.reveal = Some(index);
        cx.notify();
    }

    /// Move the cursor to `index` (clamped) and keep it in view.
    pub fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.range = None;
        self.move_cursor(index, cx);
    }

    /// Open the conversation `delta` rows from the selected one (the
    /// reader's `n` / `p` past its ends). False at either end of the list,
    /// or when the list shows something other than conversations.
    pub fn step_conversation(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        if self.aux.is_some() || self.total == 0 {
            return false;
        }
        let Some(to) = self.selected.checked_add_signed(delta) else {
            return false;
        };
        if to >= self.total || to == self.selected {
            return false;
        }
        self.select(to, cx);
        true
    }

    fn rows_per_page(&self, window: &Window, cx: &App) -> usize {
        let row = Theme::get(cx).row_height;
        let list_height = self.list_state.viewport_bounds().size.height;
        let height = if list_height > px(0.) {
            list_height
        } else {
            window.viewport_size().height - px(120.)
        };
        ((height / row).floor() as usize).saturating_sub(1).max(1)
    }

    fn open(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(key) = self.row(index).map(|thread| thread.key.clone()) {
            cx.emit(ThreadListEvent::Opened(key));
        }
    }

    /// Move the cursor of the Outbox / Scheduled / Contacts view; false
    /// when the pane shows conversations.
    fn aux_move(&mut self, to: impl FnOnce(usize) -> usize, cx: &mut Context<Self>) -> bool {
        if self.aux.is_none() {
            return false;
        }
        let cursor = self.views.update(cx, |views, cx| {
            let to = to(views.cursor());
            views.move_cursor(to, cx);
            views.cursor()
        });
        self.aux_scroll
            .scroll_to_item(cursor, ScrollStrategy::Nearest);
        true
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        if !self.aux_move(|at| at.saturating_add(1), cx) {
            self.select(self.selected.saturating_add(1), cx);
        }
    }
    fn select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        if !self.aux_move(|at| at.saturating_sub(1), cx) {
            self.select(self.selected.saturating_sub(1), cx);
        }
    }
    fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        if !self.aux_move(|_| 0, cx) {
            self.select(0, cx);
        }
    }
    fn select_last(&mut self, _: &SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        if !self.aux_move(|_| usize::MAX, cx) {
            self.select(usize::MAX, cx);
        }
    }
    fn page_down(&mut self, _: &PageDown, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.rows_per_page(window, cx);
        if !self.aux_move(|at| at.saturating_add(page), cx) {
            self.select(self.selected.saturating_add(page), cx);
        }
    }
    fn page_up(&mut self, _: &PageUp, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.rows_per_page(window, cx);
        if !self.aux_move(|at| at.saturating_sub(page), cx) {
            self.select(self.selected.saturating_sub(page), cx);
        }
    }
    fn open_selected(&mut self, _: &OpenSelected, _: &mut Window, cx: &mut Context<Self>) {
        if self.aux.is_some() {
            self.views.update(cx, |views, cx| views.activate(cx));
        } else if self.total == 0 && self.error.is_some() {
            self.retry(cx);
        } else {
            self.open(self.selected, cx);
        }
    }

    // ---- multi-select ----

    fn toggle_index(&mut self, index: usize, cx: &mut Context<Self>) {
        self.range = None;
        if let Some(key) = self.row(index).map(|thread| thread.key.clone()) {
            self.mailbox
                .update(cx, |mailbox, cx| mailbox.toggle_selected(key, cx));
        }
    }

    fn toggle_select(&mut self, _: &ToggleSelect, _: &mut Window, cx: &mut Context<Self>) {
        if self.aux.is_none() {
            self.toggle_index(self.selected, cx);
        }
    }

    /// Check everything between the range anchor and the cursor, on top of
    /// what was checked before the range began. Rows whose page is still
    /// loading join when it arrives.
    fn apply_range(&mut self, cx: &mut Context<Self>) {
        let Some(range) = &self.range else {
            return;
        };
        let (from, to) = (
            range.anchor.min(self.selected),
            range.anchor.max(self.selected),
        );
        let mut keys = range.base.clone();
        let mut seen: HashSet<ThreadKey> = keys.iter().cloned().collect();
        for index in from..=to {
            if let Some(row) = self.row(index)
                && seen.insert(row.key.clone())
            {
                keys.push(row.key.clone());
            }
        }
        self.mailbox
            .update(cx, |mailbox, cx| mailbox.set_selection(keys, cx));
    }

    fn extend_to(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.total == 0 || self.aux.is_some() {
            return;
        }
        if self.range.is_none() {
            self.range = Some(RangeSelect {
                anchor: self.selected,
                base: self.mailbox.read(cx).selection().to_vec(),
            });
        }
        self.move_cursor(index, cx);
        self.apply_range(cx);
    }

    fn extend_down(&mut self, _: &ExtendSelectionDown, _: &mut Window, cx: &mut Context<Self>) {
        self.extend_to(self.selected.saturating_add(1), cx);
    }
    fn extend_up(&mut self, _: &ExtendSelectionUp, _: &mut Window, cx: &mut Context<Self>) {
        self.extend_to(self.selected.saturating_sub(1), cx);
    }

    /// `cmd-a`: check every conversation of the view (up to
    /// [`SELECT_ALL_LIMIT`]); pressed again with everything checked, uncheck.
    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.range = None;
        if self.total == 0 || self.aux.is_some() {
            return;
        }
        let wanted = self.total.min(SELECT_ALL_LIMIT);
        if self.checked.len() >= wanted {
            self.mailbox
                .update(cx, |mailbox, cx| mailbox.set_selection(Vec::new(), cx));
            return;
        }
        // Everything is on hand when the view fits the loaded pages.
        let loaded: usize = self.pages.values().map(|page| page.rows.len()).sum();
        if loaded >= self.total && self.stale.is_empty() {
            let mut pages: Vec<_> = self.pages.iter().collect();
            pages.sort_by_key(|(page, _)| **page);
            let keys: Vec<ThreadKey> = pages
                .into_iter()
                .flat_map(|(_, page)| page.rows.iter().map(|thread| thread.key.clone()))
                .collect();
            self.mailbox
                .update(cx, |mailbox, cx| mailbox.set_selection(keys, cx));
            return;
        }
        let (source, query, generation) =
            (self.source.clone(), self.query.clone(), self.generation);
        let total = self.total;
        self.select_all = cx.spawn(async move |this, cx| {
            let keys = cx
                .background_spawn(async move {
                    let mut keys: Vec<ThreadKey> = Vec::with_capacity(wanted);
                    let step = PageRequest::MAX_PAGE_SIZE as usize;
                    while keys.len() < wanted {
                        let request = PageRequest::offset(keys.len() as u64, step as u32);
                        let page = source.page(&query, &request)?;
                        if page.threads.is_empty() {
                            break;
                        }
                        keys.extend(page.threads.into_iter().map(|thread| thread.key));
                    }
                    keys.truncate(wanted);
                    Ok::<_, rumomail_core::Error>(keys)
                })
                .await;
            this.update(cx, |this, cx| {
                // The view changed while reading: its keys no longer apply.
                if this.generation != generation {
                    return;
                }
                match keys {
                    Ok(keys) => {
                        if total > keys.len() {
                            toast::show(
                                Toast::new(format!(
                                    "Selected the first {}",
                                    format::count_noun(
                                        keys.len() as u64,
                                        "conversation",
                                        "conversations"
                                    )
                                )),
                                cx,
                            );
                        }
                        this.mailbox
                            .update(cx, |mailbox, cx| mailbox.set_selection(keys, cx));
                    }
                    Err(error) => {
                        toast::show(Toast::error(format!("Could not select all: {error}")), cx);
                    }
                }
            })
            .ok();
        });
    }

    // ---- context menu and hover actions (A6) ----

    /// Make `ix` what row actions act on: the selection when the row is
    /// part of it, otherwise that row alone (the selection is cleared and
    /// the cursor moves there).
    fn target_row(&mut self, ix: usize, cx: &mut Context<Self>) {
        let in_selection = self
            .row(ix)
            .is_some_and(|thread| self.checked.contains(&thread.key));
        if !in_selection {
            if !self.checked.is_empty() {
                self.mailbox
                    .update(cx, |mailbox, cx| mailbox.set_selection(Vec::new(), cx));
            }
            self.select(ix, cx);
        }
    }

    /// The items of a row's context menu, for the conversations it acts on.
    pub fn row_menu_items(&self, ix: usize, cx: &App) -> Vec<MenuItem> {
        let thread = self.row(ix);
        let several =
            thread.is_some_and(|t| self.checked.contains(&t.key)) && self.checked.len() > 1;
        let unread = thread.is_some_and(|t| t.unread);
        let starred = thread.is_some_and(|t| t.starred);
        let muted = thread.is_some_and(|t| t.local.muted);
        let keys = |action: &dyn Action| crate::keymap::display_keys_for(action.name());
        let item = |label: &str, icon: IconName, action: Box<dyn Action>| {
            let mut item = MenuItem::new(label.to_owned()).icon(icon);
            if let Some(keys) = keys(action.as_ref()) {
                item = item.keys(keys);
            }
            item.action(action)
        };
        let _ = cx;
        vec![
            item("Archive", IconName::Archive, Box::new(Archive)),
            item("Move to Trash", IconName::Trash, Box::new(Trash)),
            item("Snooze…", IconName::Clock, Box::new(Snooze)),
            item("Label…", IconName::Tag, Box::new(ApplyLabel)),
            item("Move to…", IconName::MoveTo, Box::new(MoveTo)),
            item(
                "Move to Channel…",
                IconName::Hash,
                Box::new(crate::keymap::MoveToChannel),
            ),
            if unread && !several {
                item("Mark as Read", IconName::MailOpen, Box::new(MarkRead))
            } else {
                item("Mark as Unread", IconName::Mail, Box::new(MarkUnread))
            },
            item(
                if starred && !several {
                    "Unstar"
                } else {
                    "Star"
                },
                IconName::Star,
                Box::new(ToggleStar),
            ),
            item(
                if muted && !several { "Unmute" } else { "Mute" },
                IconName::Bell,
                Box::new(ToggleMute),
            ),
            item(
                "Contact Details…",
                IconName::User,
                Box::new(crate::keymap::ContactDetails),
            ),
            item(
                "Block Sender",
                IconName::Spam,
                Box::new(crate::keymap::BlockSender),
            ),
            item(
                "Unsubscribe…",
                IconName::Mail,
                Box::new(crate::keymap::Unsubscribe),
            ),
            item(
                if several { "Copy Links" } else { "Copy Link" },
                IconName::Link,
                Box::new(crate::keymap::CopyThreadLink),
            ),
        ]
    }

    /// Open the context menu of row `ix` at `position` (a right click).
    pub fn open_row_menu(
        &mut self,
        ix: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.aux.is_some() || self.row(ix).is_none() {
            return;
        }
        window.focus(&self.focus_handle, cx);
        self.target_row(ix, cx);
        let items = self.row_menu_items(ix, cx);
        let menu = ContextMenu::build(position, window, cx, move |mut menu| {
            for (n, item) in items.into_iter().enumerate() {
                // Archive / Trash / Snooze… | labels | state | sender
                // (contact, block, unsubscribe) | link
                if matches!(n, 3 | 5 | 8 | 11) {
                    menu = menu.separator();
                }
                menu = menu.item(item);
            }
            menu
        });
        let subscription = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.row_menu = None;
            cx.notify();
        });
        self.row_menu = Some((menu, subscription));
        cx.notify();
    }

    /// Right click on a row of an auxiliary view: the Contacts list has a
    /// menu (the person's sheet, their conversations, VIP, suggestions,
    /// copy); the Outbox and Scheduled have none.
    pub fn open_aux_menu(
        &mut self,
        ix: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.views.update(cx, |views, cx| views.move_cursor(ix, cx));
        let Some(entry) = self.views.read(cx).selected_contact().cloned() else {
            return;
        };
        let menu = ContextMenu::build(position, window, cx, move |menu| {
            crate::ui::contact_menu::items(
                menu,
                crate::ui::contact_menu::Person {
                    email: entry.contact.email.clone(),
                    name: entry.display().to_owned(),
                    vip: entry.contact.vip,
                    hidden: entry.hide_from_suggestions,
                },
                crate::ui::contact_menu::Options {
                    conversations: true,
                    ..Default::default()
                },
            )
        });
        let subscription = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.row_menu = None;
            cx.notify();
        });
        self.row_menu = Some((menu, subscription));
        cx.notify();
    }

    /// `shift-f10`: the cursor row's menu, under the row.
    fn show_context_menu(
        &mut self,
        _: &crate::keymap::ShowContextMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let row = Theme::get(cx).row_height;
        let (ix, bottom) = match self.aux {
            Some(_) => {
                let ix = self.views.read(cx).cursor();
                let state = self.aux_scroll.0.borrow();
                let (bounds, offset) = (state.base_handle.bounds(), state.base_handle.offset());
                (
                    ix,
                    (
                        bounds.left(),
                        bounds.top() + offset.y + row * (ix as f32 + 1.),
                    ),
                )
            }
            None => {
                let ix = self.selected;
                // A row off screen opens its menu at the top of the list.
                let bounds = self
                    .list_state
                    .bounds_for_item(ix)
                    .unwrap_or_else(|| self.list_state.viewport_bounds());
                (
                    ix,
                    (
                        bounds.left(),
                        bounds
                            .bottom()
                            .min(self.list_state.viewport_bounds().bottom()),
                    ),
                )
            }
        };
        let position = gpui::point(bottom.0 + px(48.), bottom.1);
        if self.aux.is_some() {
            self.open_aux_menu(ix, position, window, cx);
        } else {
            self.open_row_menu(ix, position, window, cx);
        }
    }

    /// The person "Contact Details…" (`cmd-shift-i`) is about here, with
    /// the name to show: the contact under the cursor in Contacts, the
    /// person whose mail is listed, else the sender of the conversation
    /// under the cursor (the newest one who is not the user).
    pub fn contact_target(&self, cx: &App) -> Option<(String, String)> {
        if let Some(kind) = self.aux {
            return (kind == AuxKind::Contacts)
                .then(|| self.views.read(cx).selected_contact().cloned())
                .flatten()
                .map(|entry| (entry.contact.email.clone(), entry.display().to_owned()));
        }
        if let MailboxView::Contact(email) = &self.query.view {
            let name = self
                .views
                .read(cx)
                .person()
                .filter(|p| p.email.eq_ignore_ascii_case(email))
                .map_or_else(|| email.clone(), |p| p.display().to_owned());
            return Some((email.clone(), name));
        }
        let thread = self.selected_thread()?;
        let mailbox = self.mailbox.read(cx);
        let sender = thread
            .participants
            .iter()
            .rev()
            .find(|p| !mailbox.is_me(&p.email))
            .or_else(|| thread.participants.last())?;
        Some((sender.email.clone(), sender.display().to_owned()))
    }

    /// The open row menu (tests).
    pub fn row_menu(&self) -> Option<&Entity<ContextMenu>> {
        self.row_menu.as_ref().map(|(menu, _)| menu)
    }

    pub fn hovered_row(&self) -> Option<usize> {
        self.hovered_row
    }

    /// A hover button: act on the row (or the selection it is part of).
    fn hover_action(
        &mut self,
        ix: usize,
        action: Box<dyn Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.target_row(ix, cx);
        window.defer(cx, move |window, cx| window.dispatch_action(action, cx));
    }

    /// The archive, snooze and star buttons shown in place of the time
    /// while the pointer is over a row (A6). The box is as tall as the
    /// time's line, so nothing moves; the 22 pt buttons centre on it.
    fn render_hover_actions(&self, ix: usize, starred: bool, cx: &mut Context<Self>) -> AnyElement {
        let star_color = Theme::get(cx).star;
        let button = |id: &'static str,
                      icon: IconName,
                      label: &'static str,
                      action: fn() -> Box<dyn Action>,
                      cx: &mut Context<Self>| {
            let keys = crate::keymap::display_keys_for(action().name());
            HoverButton {
                id,
                button: IconButton::new((id, ix), icon)
                    .small()
                    .tooltip(label, keys.as_deref())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.hover_action(ix, action(), window, cx);
                    })),
            }
        };
        div()
            .id(("row-hover-actions", ix))
            .flex()
            .flex_none()
            .items_center()
            .justify_end()
            .h(px(16.))
            .gap(px(2.))
            .child(button(
                "row-hover-archive",
                IconName::Archive,
                "Archive",
                || Box::new(Archive),
                cx,
            ))
            .child(button(
                "row-hover-snooze",
                IconName::Clock,
                "Snooze…",
                || Box::new(Snooze),
                cx,
            ))
            .child(
                button(
                    "row-hover-star",
                    if starred {
                        IconName::StarFilled
                    } else {
                        IconName::Star
                    },
                    if starred { "Unstar" } else { "Star" },
                    || Box::new(ToggleStar),
                    cx,
                )
                .map(|b| HoverButton {
                    button: if starred {
                        b.button.color(star_color)
                    } else {
                        b.button
                    },
                    ..b
                }),
            )
            .into_any_element()
    }

    // ---- label / move pickers ----

    fn open_label_picker(&mut self, kind: PickerKind, window: &mut Window, cx: &mut Context<Self>) {
        if kind == PickerKind::Channel && !AppState::get(cx).config.channels.enabled {
            // Not set up yet: ask that first.
            window.dispatch_action(Box::new(crate::keymap::NewChannel), cx);
            return;
        }
        let targets = self.mailbox.read(cx).action_targets();
        if targets.is_empty() {
            toast::show(Toast::new("Select a conversation first"), cx);
            return;
        }
        // Labels of the targets that happen to be loaded; the picker reads
        // the rest in the background.
        let wanted: HashSet<&ThreadKey> = targets.iter().collect();
        let known: Vec<ThreadSummary> = self
            .pages
            .values()
            .flat_map(|page| page.rows.iter())
            .filter(|row| wanted.contains(&row.key))
            .cloned()
            .collect();
        let view = cx.new(|cx| LabelPicker::new(kind, targets, known, window, cx));
        let subscription =
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_label_picker(window, cx);
            });
        window.focus(&view.focus_handle(cx), cx);
        self.label_picker = Some(HostedPicker {
            view,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn close_label_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.label_picker.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    // ---- snooze, mute, outbox ----

    /// The auxiliary views changed (another view, rows, outbox state).
    fn on_views_changed(&mut self, views: Entity<MailViews>, cx: &mut Context<Self>) {
        let kind = views.read(cx).kind();
        if kind != self.aux {
            let leaving = self.aux.is_some() && kind.is_none();
            self.aux = kind;
            self.range = None;
            self.aux_scroll.scroll_to_item(0, ScrollStrategy::Top);
            if leaving {
                // Conversations again: the cursor row is the open one.
                self.sync_cursor(cx);
            }
        }
        cx.notify();
    }

    fn snooze(&mut self, _: &Snooze, window: &mut Window, cx: &mut Context<Self>) {
        if self.aux.is_some() {
            return;
        }
        let targets = self.mailbox.read(cx).action_targets();
        if targets.is_empty() {
            toast::show(Toast::new("Select a conversation first"), cx);
            return;
        }
        let wanted: HashSet<&ThreadKey> = targets.iter().collect();
        let subjects: Vec<String> = self
            .pages
            .values()
            .flat_map(|page| page.rows.iter())
            .filter(|row| wanted.contains(&row.key))
            .map(|row| row.subject.clone())
            .collect();
        let view = cx.new(|cx| {
            let mut picker = SnoozePicker::new(targets, window, cx);
            picker.set_subjects(&subjects, cx);
            picker
        });
        let subscription =
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_snooze_picker(window, cx);
            });
        window.focus(&view.focus_handle(cx), cx);
        self.snooze_picker = Some(HostedSnooze {
            view,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn close_snooze_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.snooze_picker.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    fn unsnooze(&mut self, _: &Unsnooze, _: &mut Window, cx: &mut Context<Self>) {
        let threads = self.mailbox.read(cx).action_targets();
        unsnooze_threads(&self.mailbox, threads, cx);
    }

    fn toggle_mute(&mut self, _: &ToggleMute, _: &mut Window, cx: &mut Context<Self>) {
        let threads = self.mailbox.read(cx).action_targets();
        toggle_mute(&self.mailbox, threads, cx);
    }

    fn retry_failed(&mut self, _: &RetryFailed, _: &mut Window, cx: &mut Context<Self>) {
        if self.aux.is_some() {
            self.views.update(cx, |views, cx| views.activate(cx));
            return;
        }
        let threads = self.mailbox.read(cx).action_targets();
        let retried = self
            .views
            .update(cx, |views, cx| views.retry_threads(&threads, cx));
        if retried == 0 {
            toast::show(Toast::new("No change to this conversation has failed"), cx);
        }
    }

    /// A click in an auxiliary view: select, and act on a double click.
    fn aux_click(&mut self, ix: usize, clicks: usize, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.views.update(cx, |views, cx| {
            views.move_cursor(ix, cx);
            if clicks > 1 {
                views.activate(cx);
            }
        });
    }

    // ---- rendering ----

    fn skeleton_row(&self, ix: usize, avatar: bool, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        let bars = div()
            .flex()
            .flex_col()
            .justify_center()
            .gap(space::S2)
            .child(
                div()
                    .h(px(9.))
                    .w(px(140.))
                    .rounded_sm()
                    .bg(theme.surface_hover),
            )
            .child(
                div()
                    .h(px(9.))
                    .w(px(260.))
                    .rounded_sm()
                    .bg(theme.surface_hover),
            );
        div()
            .id(ix)
            .h(theme.row_height)
            .w_full()
            .flex()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .map(|el| {
                if avatar {
                    // Where the picture will be (marker and gutter first).
                    el.pl(px(25.)).child(
                        div()
                            .flex_none()
                            .mr(ROW_AVATAR_GAP)
                            .size(px(ROW_AVATAR_SIZE))
                            .rounded_full()
                            .bg(theme.surface_hover),
                    )
                } else {
                    el.px(space::S4)
                }
            })
            .child(bars)
            .into_any_element()
    }

    /// One item of the list: row `ix`, under its day section's header when
    /// it is the first row of one.
    fn render_item(
        &mut self,
        ix: usize,
        focused: bool,
        avatar: RowAvatar,
        headers: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let header = if headers {
            self.section_start(ix)
        } else {
            None
        };
        let row = self.render_row(ix, focused, avatar, cx);
        match header {
            None => row,
            Some(group) => {
                let header = self.render_day_header(HeaderSpot::Row(ix), group, cx);
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(row)
                    .into_any_element()
            }
        }
    }

    /// Returns `AnyElement` rather than `impl IntoElement`: in edition 2024 an
    /// `impl Trait` return type captures the `&self`/`cx` lifetimes, which
    /// makes the rows unusable inside the list closure.
    fn render_row(
        &self,
        ix: usize,
        focused: bool,
        avatar: RowAvatar,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((thread, row)) = self.row(ix).zip(self.row_display(ix)) else {
            // Not loaded yet: a quiet skeleton of the same height.
            return self.skeleton_row(ix, avatar != RowAvatar::Hidden, cx);
        };
        let hovered = self.hovered_row == Some(ix) && self.aux.is_none();
        let starred = thread.starred;
        let mut hover_actions = hovered.then(|| self.render_hover_actions(ix, starred, cx));
        let theme = Theme::get(cx);
        let is_cursor = ix == self.selected;
        let checked = self.checked.contains(&thread.key);
        let views = self.views.read(cx);
        let failure = views
            .failure(&thread.key)
            .map(|(id, error)| (id, error.clone()));
        let waiting = failure.is_none() && views.is_waiting(&thread.key);
        let (primary, weight) = if row.unread {
            (theme.text, FontWeight::SEMIBOLD)
        } else {
            (theme.text_muted, FontWeight::NORMAL)
        };
        let background = if is_cursor {
            Some(if focused {
                theme.selection
            } else {
                theme.selection_inactive
            })
        } else if checked {
            Some(theme.accent_subtle)
        } else {
            None
        };
        let hover = theme.surface_hover;
        let marker = if is_cursor && focused {
            Some(theme.accent)
        } else {
            row.account.as_ref().map(|(_, color)| color.opacity(0.75))
        };
        let chips = row.chips.iter().enumerate().map(|(n, chip)| {
            div()
                .id(("row-chip", ix * 8 + n))
                .flex()
                .flex_none()
                .items_center()
                .gap(space::S1)
                .h(px(16.))
                .max_w(px(96.))
                .px(space::S1_5)
                .rounded(radius::SM)
                .border_1()
                .border_color(chip.color.map_or(theme.border_strong, |c| c.opacity(0.55)))
                .when_some(chip.color, |el, color| el.bg(color.opacity(0.14)))
                .text_size(text::XS)
                .line_height(px(14.))
                .text_color(theme.text_muted)
                .when_some(chip.color, |el, color| {
                    el.child(div().flex_none().size(px(6.)).rounded_full().bg(color))
                })
                .child(div().min_w_0().truncate().child(chip.text.clone()))
                .tooltip(tooltip::text(chip.tooltip.clone(), None))
        });
        // One node per conversation; the cursor row is what assistive
        // technology treats as focused while the list has the keyboard.
        let spoken: SharedString = match (&failure, waiting, checked) {
            (None, false, false) => row.spoken.clone(),
            (failure, waiting, checked) => {
                let mut text = String::new();
                if checked {
                    text.push_str("Checked, ");
                }
                text.push_str(&row.spoken);
                if let Some((_, error)) = failure {
                    text.push_str(&format!(", A change failed: {error}"));
                } else if waiting {
                    text.push_str(", A change is waiting to be saved");
                }
                text.into()
            }
        };
        div()
            .id(ix)
            .role(Role::ListBoxOption)
            .aria_label(spoken)
            // A20: snippet, date and flags are the description; the name
            // stays short (state, who, subject).
            .aria_description(row.description.clone())
            .aria_selected(is_cursor || checked)
            .aria_position_in_set(ix + 1)
            .aria_size_of_set(self.total)
            .when(is_cursor, |el| el.aria_active_descendant())
            .h(theme.row_height)
            .w_full()
            .flex()
            .border_b_1()
            .border_color(theme.border)
            .when_some(background, |el, color| el.bg(color))
            .when(background.is_none(), |el| {
                el.hover(move |style| style.bg(hover))
            })
            .cursor_pointer()
            .debug_selector(move || format!("thread-row-{ix}"))
            // A6: a right click opens the row's menu at the pointer.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_row_menu(ix, event.position, window, cx);
                }),
            )
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                let now = if *hovered {
                    Some(ix)
                } else if this.hovered_row == Some(ix) {
                    None
                } else {
                    this.hovered_row
                };
                if now != this.hovered_row {
                    this.hovered_row = now;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                window.focus(&this.focus_handle, cx);
                let modifiers = event.modifiers();
                if modifiers.shift {
                    this.extend_to(ix, cx);
                } else if crate::keymap::primary_modifier(modifiers) {
                    this.toggle_index(ix, cx);
                } else {
                    this.select(ix, cx);
                    if event.click_count() > 1 {
                        this.open(ix, cx);
                    } else if let Some(row) = this.row(ix).filter(|row| row.unread) {
                        // A click shows the mail to read it. (`j` and `k`
                        // only look: they leave it unread until `enter`.)
                        let threads = vec![row.key.clone()];
                        this.mailbox.update(cx, |mailbox, cx| {
                            let read = MailAction::SetRead {
                                threads,
                                read: true,
                            };
                            mailbox.dispatch_quiet(read, cx);
                        });
                    }
                }
            }))
            // Cursor marker; the account's colour in unified and merged views.
            .child(
                div()
                    .w(px(3.))
                    .h_full()
                    .flex_none()
                    .when_some(marker, |el, color| el.bg(color)),
            )
            // Unread dot / check mark gutter; a click checks the row.
            .child(
                div()
                    .id(("row-gutter", ix))
                    .w(px(22.))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        this.toggle_index(ix, cx);
                        cx.stop_propagation();
                    }))
                    .map(|el| {
                        if checked {
                            el.child(Icon::new(IconName::Check).size(px(13.)).color(theme.accent))
                        } else if row.unread {
                            el.child(div().size(px(7.)).rounded_full().bg(theme.accent))
                        } else {
                            el
                        }
                    }),
            )
            // The sender's picture (initials until one is known), centred
            // on the row like the text beside it. Fixed size: a picture that
            // arrives later moves nothing.
            .when(avatar != RowAvatar::Hidden, |el| {
                let person = Avatar::new(row.avatar_name.clone())
                    .email(row.avatar_email.clone())
                    .slot(rumomail_avatars::AvatarSlot::ListRow)
                    .size(px(ROW_AVATAR_SIZE));
                el.child(
                    div()
                        .flex_none()
                        .h_full()
                        .flex()
                        .items_center()
                        .pr(ROW_AVATAR_GAP)
                        .child(
                            div()
                                .flex_none()
                                .debug_selector(move || format!("thread-row-{ix}-avatar"))
                                .child(person),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pr(space::S3)
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(3.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S1_5)
                            .child(
                                div()
                                    .flex_shrink(1.)
                                    .min_w_0()
                                    .truncate()
                                    .text_size(text::BASE)
                                    .font_weight(weight)
                                    .text_color(primary)
                                    .debug_selector(move || format!("thread-row-{ix}-who"))
                                    .child(row.who.clone()),
                            )
                            .when(!row.count.is_empty(), |el| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .text_size(text::XS)
                                        .text_color(theme.text_faint)
                                        .child(row.count.clone()),
                                )
                            })
                            .when(row.has_draft, |el| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .text_size(text::XS)
                                        .text_color(theme.danger)
                                        .child("Draft"),
                                )
                            })
                            .when(row.resurfaced, |el| {
                                // Back from a snooze: why it is at the top.
                                el.child(
                                    div()
                                        .id(("row-resurfaced", ix))
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .gap(space::S1)
                                        .text_size(text::XS)
                                        .text_color(theme.accent)
                                        .child(
                                            Icon::new(IconName::Clock)
                                                .size(px(11.))
                                                .color(theme.accent),
                                        )
                                        .child("Back")
                                        .tooltip(tooltip::text("Back from snooze", None)),
                                )
                            })
                            .when(!row.snoozed.is_empty(), |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .gap(space::S1)
                                        .text_size(text::XS)
                                        .text_color(theme.warning)
                                        .child(
                                            Icon::new(IconName::Clock)
                                                .size(px(11.))
                                                .color(theme.warning),
                                        )
                                        .child(row.snoozed.clone()),
                                )
                            })
                            .when(row.muted, |el| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .text_size(text::XS)
                                        .text_color(theme.text_faint)
                                        .child("Muted"),
                                )
                            })
                            .when(waiting, |el| {
                                el.child(
                                    div()
                                        .id(("row-waiting", ix))
                                        .flex_none()
                                        .child(
                                            Icon::new(IconName::Refresh)
                                                .size(px(11.))
                                                .color(theme.text_faint),
                                        )
                                        .tooltip(tooltip::text(
                                            "A change is waiting to be saved; it will be tried again",
                                            None,
                                        )),
                                )
                            })
                            .child(div().flex_1())
                            .when(row.has_attachments, |el| {
                                el.child(
                                    Icon::new(IconName::Paperclip)
                                        .size(px(12.))
                                        .color(theme.text_faint),
                                )
                            })
                            .when(row.starred, |el| {
                                el.child(
                                    Icon::new(IconName::StarFilled)
                                        .size(px(12.))
                                        .color(theme.star),
                                )
                            })
                            .when_some(row.account.as_ref(), |el, (tag, color)| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .max_w(px(84.))
                                        .truncate()
                                        .text_size(text::XS)
                                        // A17: the tag's text reaches 4.5:1
                                        // on the row and the selection.
                                        .text_color(a11y::account_text_color(*color, theme))
                                        .child(tag.clone()),
                                )
                            })
                            .child(if hovered {
                                hover_actions.take().unwrap_or_else(|| div().into_any_element())
                            } else {
                                div()
                                    .flex_none()
                                    .text_size(text::XS)
                                    .text_color(if row.unread {
                                        theme.accent
                                    } else {
                                        theme.text_faint
                                    })
                                    .debug_selector(move || format!("thread-row-{ix}-date"))
                                    .child(row.date.clone())
                                    .into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .text_size(text::SM)
                            .child(
                                div()
                                    .flex_shrink(1.)
                                    .min_w_0()
                                    .truncate()
                                    .text_color(primary)
                                    .child(row.subject.clone()),
                            )
                            .map(|el| match &failure {
                                // A change to this conversation was refused:
                                // say so where the snippet is, with Retry.
                                Some((id, error)) => {
                                    let id = *id;
                                    el.child(
                                        div()
                                            .id(("row-failed", ix))
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap(space::S1)
                                            .text_color(theme.danger)
                                            .child(
                                                Icon::new(IconName::Warning)
                                                    .size(px(11.))
                                                    .color(theme.danger),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .child(format!("Not saved: {error}")),
                                            )
                                            .tooltip(tooltip::text(error.clone(), None)),
                                    )
                                    .child(
                                        Button::new(("row-retry", ix), "Retry")
                                            .small()
                                            .ghost()
                                            .key(display_keys("alt-r"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.views
                                                    .update(cx, |views, cx| views.retry(id, cx));
                                                cx.stop_propagation();
                                            })),
                                    )
                                }
                                None => el.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(theme.text_faint)
                                        .child(row.snippet.clone()),
                                ),
                            })
                            .children(chips)
                            .when(!row.more_chips.is_empty(), |el| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .text_size(text::XS)
                                        .text_color(theme.text_faint)
                                        .child(row.more_chips.clone()),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    /// A18: a person's mail starts with their card (picture, addresses,
    /// what the user noted, the correspondence, Compose / Edit Details… /
    /// Search / VIP / Block / Copy).
    fn render_contact_card(&self, cx: &App) -> Option<AnyElement> {
        let MailboxView::Contact(email) = &self.query.view else {
            return None;
        };
        let views = self.views.read(cx);
        let person = views
            .person()
            .filter(|person| person.email.eq_ignore_ascii_case(email));
        let known = person
            .and_then(|person| person.contact.clone())
            .or_else(|| {
                views
                    .contacts()
                    .iter()
                    .find(|e| e.contact.email.eq_ignore_ascii_case(email))
                    .map(|e| e.contact.clone())
            });
        let blocked = person.is_some_and(|person| person.is_blocked());
        let vip = views.is_vip(email);
        let name = match person {
            Some(person) => person.display().to_owned(),
            None => known
                .as_ref()
                .map(|c| c.display().to_owned())
                .unwrap_or_else(|| email.clone()),
        };
        let addresses: Vec<SharedString> = person
            .map(|p| p.addresses())
            .unwrap_or_else(|| vec![email.clone()])
            .into_iter()
            .map(SharedString::from)
            .collect();
        let mut card = crate::ui::components::avatar::ContactCard::new(name.clone(), addresses)
            .vip(vip)
            .blocked(blocked);
        if let Some(contact) = &known {
            card = card
                .counts(contact.sent_count as u64, contact.received_count as u64)
                .last_exchange(format!(
                    "Last mail {}",
                    crate::format::list_date(contact.last_seen, self.now)
                ));
        }
        if let Some(person) = person {
            match &person.meta {
                Some(meta) if !meta.is_empty() => {
                    let role: Vec<&str> = [meta.title.as_deref(), meta.company.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect();
                    card = card
                        .role(role.join(", "))
                        .tags(meta.tags.iter().cloned().map(SharedString::from).collect())
                        .note(&meta.notes);
                }
                _ => card = card.no_details(true),
            }
            if let Some(stats) = &person.stats {
                let lines = crate::ui::contact_sheet::stats_lines(stats, self.now);
                if !lines.is_empty() {
                    card = card.lines(lines);
                }
            }
            card = card.footnote("Trash and Spam are not listed or counted.");
        }
        let (to, search, copy) = (email.clone(), email.clone(), email.clone());
        let mailbox = self.mailbox.clone();
        let (vip_views, vip_email) = (self.views.clone(), email.clone());
        let (edit_email, edit_name) = (email.clone(), name.clone());
        let block_views = self.views.clone();
        let unblock_views = self.views.clone();
        // Block and Unblock act on the loaded person (their accounts).
        let card = card
            .on_compose(move |_, window, cx| {
                crate::ui::composer::open_mailto(&format!("mailto:{to}"), None, window, cx);
            })
            .on_edit(move |_, window, cx| {
                crate::ui::contact_sheet::open(
                    &edit_email,
                    Some(&edit_name),
                    crate::ui::contact_sheet::Start::Details,
                    window,
                    cx,
                );
            })
            .on_search(move |_, _, cx| {
                let query = ThreadQuery::new(
                    AccountScope::All,
                    MailboxView::Search(format!("from:{search} OR to:{search}")),
                );
                mailbox.update(cx, |mailbox, cx| mailbox.set_query(query, cx));
            })
            .on_vip(move |_, _, cx| {
                vip_views.update(cx, |views, cx| views.toggle_vip(&vip_email, &name, cx));
            })
            .on_copy(move |_, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy.clone()));
                toast::show(Toast::copied("Address copied"), cx);
            });
        let card = if person.is_some() {
            card.on_block(move |_, _, cx| {
                block_views.update(cx, |views, cx| views.block_person(cx));
            })
            .on_unblock(move |_, _, cx| {
                unblock_views.update(cx, |views, cx| views.unblock_person(cx));
            })
        } else {
            card
        };
        Some(
            div()
                .flex_none()
                .border_b_1()
                .border_color(Theme::get(cx).border)
                .child(card)
                .into_any_element(),
        )
    }

    /// The pane's top rows: the title row (the window's title bar here,
    /// see [`crate::ui::chrome`]) and the search field under it.
    fn render_header(&self, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        div()
            .flex_none()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(theme.border)
            .child(self.render_title_row(cx))
            .child(self.render_search_field(cx))
            .into_any_element()
    }

    /// The search "field": a button, the real input lives in the search
    /// overlay (`/`). While results are listed it shows what was searched
    /// for, as a search field would.
    fn render_search_field(&self, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        let searched: Option<SharedString> = match &self.mailbox.read(cx).query().view {
            MailboxView::Search(text) => Some(text.clone().into()),
            _ => None,
        };
        div()
            .px(space::S3)
            .pb(space::S2)
            .child(
                div()
                    .a11y(
                        "list-search",
                        Role::Button,
                        match &searched {
                            Some(text) => {
                                SharedString::from(format!("Search mail, showing {text}"))
                            }
                            None => "Search mail".into(),
                        },
                    )
                    .aria_keyshortcuts("/")
                    .debug_selector(|| "list-search".to_owned())
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .w_full()
                    .h(theme.control_height)
                    .px(space::S2)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.control_fill)
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.control_fill_hover))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(crate::keymap::Search), cx)
                    })
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(13.))
                            .color(theme.text_muted),
                    )
                    .child(match searched {
                        Some(text) => div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.text)
                            .child(text),
                        None => div().flex_1().min_w_0().truncate().child("Search mail"),
                    })
                    .child(crate::ui::components::KeyHint::new("/").subtle()),
            )
            .into_any_element()
    }

    fn render_title_row(&self, cx: &App) -> AnyElement {
        use crate::ui::chrome;
        let theme = Theme::get(cx);
        let mailbox = self.mailbox.read(cx);
        let selected = mailbox.selection().len();
        let leading = chrome::leading_controls(
            crate::ui::shell::Pane::ThreadList,
            // The gap after it, less the 4 pt more padding the row has
            // without it.
            space::S2 - (space::S4 - space::S3),
            cx,
        );
        let frame = chrome::header_row("list-header", cx)
            .gap(space::S2)
            .when(leading.is_none(), |el| el.pl(space::S4))
            .when(leading.is_some(), |el| el.pl(space::S3))
            .pr(space::S2)
            .children(leading);
        if selected > 0 {
            // The bulk bar: what the single keys do, for the mouse.
            let key = |keys: &str| display_keys(keys);
            return frame
                .bg(theme.accent_subtle)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(text::BASE)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.accent)
                        .child(a11y::text("bulk-count", format!("{selected} selected"))),
                )
                .child(
                    crate::ui::chrome::pane_controls()
                        .gap(space::S0_5)
                        .child(
                            IconButton::new("bulk-archive", IconName::Archive)
                                .small()
                                .tooltip("Archive", Some(&key("e")))
                                .action(Box::new(Archive)),
                        )
                        .child(
                            IconButton::new("bulk-trash", IconName::Trash)
                                .small()
                                .tooltip("Move to Trash", Some(&key("#")))
                                .action(Box::new(Trash)),
                        )
                        .child(
                            IconButton::new("bulk-read", IconName::MailOpen)
                                .small()
                                .tooltip("Mark read", Some(&key("shift-i")))
                                .action(Box::new(MarkRead)),
                        )
                        .child(
                            IconButton::new("bulk-unread", IconName::Mail)
                                .small()
                                .tooltip("Mark unread", Some(&key("shift-u")))
                                .action(Box::new(MarkUnread)),
                        )
                        .child(
                            IconButton::new("bulk-star", IconName::Star)
                                .small()
                                .tooltip("Star / unstar", Some(&key("s")))
                                .action(Box::new(ToggleStar)),
                        )
                        .child(
                            IconButton::new("bulk-label", IconName::Tag)
                                .small()
                                .tooltip("Label as…", Some(&key("l")))
                                .action(Box::new(ApplyLabel)),
                        )
                        .child(
                            IconButton::new("bulk-move", IconName::Layers)
                                .small()
                                .tooltip("Move to…", Some(&key("v")))
                                .action(Box::new(MoveTo)),
                        )
                        .child(
                            IconButton::new("bulk-clear", IconName::Close)
                                .small()
                                .tooltip("Clear selection", Some(&key("escape")))
                                .action(Box::new(ClearSelection)),
                        ),
                )
                .into_any_element();
        }
        let views = self.views.read(cx);
        let (title, detail) = match self.aux {
            Some(kind) => {
                let count = views.len() as u64;
                let detail = match kind {
                    AuxKind::Outbox if views.failed_count() > 0 => {
                        let enter = match views.selected_entry() {
                            Some(row) if row.enter_edits() => "enter edits",
                            _ => "enter retries",
                        };
                        format!("{} failed · {enter}", views.failed_count())
                    }
                    AuxKind::Outbox => format::count_noun(count, "change", "changes"),
                    AuxKind::Scheduled => format::count_noun(count, "message", "messages"),
                    AuxKind::Contacts => format::count_noun(count, "contact", "contacts"),
                };
                (SharedString::from(kind.title()), detail)
            }
            None if self.loading && self.total == 0 => (mailbox.title().into(), String::new()),
            None => (
                mailbox.title().into(),
                format::count_noun(self.total as u64, "conversation", "conversations"),
            ),
        };
        let account = mailbox
            .current_account()
            .filter(|_| mailbox.accounts().len() > 1)
            .map(|account| (account.tag().to_owned(), theme.account_tag(account)));
        // Every account's mail, said when the sidebar is not there to.
        let all_accounts = self.aux.is_none()
            && mailbox.current_account().is_none()
            && mailbox.accounts().len() > 1
            && !crate::ui::chrome::sidebar_column_shown(cx);
        // A18: a person's mail is reached from Contacts; the way back is a
        // breadcrumb ("Contacts ›" before their name).
        let in_contact = self.aux.is_none() && matches!(self.query.view, MailboxView::Contact(_));
        let (muted, strong) = (theme.text_muted, theme.text);
        frame
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(space::S2)
                    .when(in_contact, |el| {
                        el.child(
                            crate::ui::chrome::control(div().id("list-breadcrumb-contacts"))
                                .role(Role::Link)
                                .aria_label("Back to Contacts")
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(space::S1)
                                .text_size(text::BASE)
                                .text_color(muted)
                                .cursor_pointer()
                                .hover(move |style| style.text_color(strong))
                                .debug_selector(|| "list-breadcrumb-contacts".to_owned())
                                .on_click(|_, _, cx| MailViews::show(AuxKind::Contacts, cx))
                                .child("Contacts")
                                .child(
                                    Icon::new(IconName::ChevronRight)
                                        .size(px(12.))
                                        .color(theme.text_faint),
                                ),
                        )
                    })
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(text::BASE)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(title.clone())
                            .debug_selector(|| "list-title".to_owned())
                            .a11y_heading("list-title", 1, title),
                    )
                    .when_some(account, |el, (tag, color)| {
                        el.child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(space::S1)
                                .text_size(text::XS)
                                .text_color(theme.text_muted)
                                .child(div().size(px(7.)).rounded_full().bg(color))
                                .child(tag),
                        )
                    })
                    .when(all_accounts, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(a11y::text("list-scope", "All accounts")),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .pr(space::S2)
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(a11y::text("list-detail", detail)),
            )
            .into_any_element()
    }

    /// A slim notice above the rows when a refresh failed but older rows
    /// are still shown.
    fn render_error_banner(&self, error: &SharedString, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx);
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(space::S2)
            .px(space::S4)
            .py(space::S1)
            .border_b_1()
            .border_color(theme.border)
            .text_size(text::XS)
            .text_color(theme.danger)
            .child(
                Icon::new(IconName::Warning)
                    .size(px(12.))
                    .color(theme.danger),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(format!("Could not refresh: {error}")),
            )
            .child(
                Button::new("list-retry-banner", "Retry")
                    .small()
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
            )
            .into_any_element()
    }

    /// The Outbox / Scheduled / Contacts rows, or their empty state.
    fn render_aux(
        &self,
        kind: AuxKind,
        focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let count = self.views.read(cx).len();
        if count == 0 {
            let (title, hint) = views::empty_text(kind);
            let art = match kind {
                AuxKind::Contacts => Illustration::EmptyNoResults,
                _ => Illustration::EmptyInboxZero,
            };
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(space::S2)
                .px(space::S5)
                .text_size(text::BASE)
                .text_color(theme.text_muted)
                .child(art.element(theme.dark, window))
                .child(a11y::text("aux-empty-title", title))
                .child(
                    div()
                        .max_w(px(320.))
                        .text_size(text::SM)
                        .text_color(theme.text_faint)
                        .child(a11y::text("aux-empty-hint", hint)),
                )
                .into_any_element();
        }
        let list = cx.weak_entity();
        let on_click: views::RowClick = std::rc::Rc::new(move |ix, clicks, window, cx| {
            list.update(cx, |list, cx| list.aux_click(ix, clicks, window, cx))
                .ok();
        });
        let list = cx.weak_entity();
        let on_menu: views::RowMenu = std::rc::Rc::new(move |ix, position, window, cx| {
            list.update(cx, |list, cx| list.open_aux_menu(ix, position, window, cx))
                .ok();
        });
        let model = self.views.clone();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(
                uniform_list(
                    "aux-rows",
                    count,
                    move |range: Range<usize>, _window, cx| {
                        let handlers = views::RowHandlers {
                            click: &on_click,
                            menu: &on_menu,
                        };
                        views::render_rows(model.read(cx), range, focused, &handlers, cx)
                    },
                )
                .track_scroll(&self.aux_scroll)
                .size_full(),
            )
            .child(scroll::scrollbar(
                &self.aux_scroll.0.borrow().base_handle,
                cx,
            ))
            .into_any_element()
    }

    fn render_placeholder(
        &self,
        state: &ListState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::get(cx).clone();
        if *state == ListState::Loading {
            // Skeleton rows keep the pane from flashing an empty message
            // during the first read.
            let avatars = show_row_avatars(cx);
            return div()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .children((0..8).map(|ix| self.skeleton_row(ix, avatars, cx)))
                .into_any_element();
        }
        let mailbox = self.mailbox.read(cx);
        let first_sync = first_sync_note(
            mailbox
                .accounts_in_scope()
                .filter_map(|account| mailbox.sync_status(account.id)),
        );
        // The brand illustration of the state, where one was drawn for it.
        let mut art: Option<Illustration> = None;
        let (icon, title, hint): (IconName, String, String) = match state {
            ListState::Error(error) => (
                IconName::Warning,
                "Could not load this mailbox".to_owned(),
                error.to_string(),
            ),
            _ => match &self.query.view {
                MailboxView::Search(query) => {
                    art = Some(Illustration::EmptyNoResults);
                    (
                        IconName::Search,
                        format!("No conversations match “{query}”"),
                        "Press esc to go back to the Inbox".to_owned(),
                    )
                }
                // Nothing connected (the last account was removed while
                // the window stayed open).
                _ if mailbox.accounts().is_empty() && !mailbox.loading().accounts => {
                    art = Some(Illustration::EmptyNoAccount);
                    (
                        IconName::User,
                        "No account yet".to_owned(),
                        "Add one with your address and an app password".to_owned(),
                    )
                }
                // Nothing cached and no network to fetch it over: say that,
                // not "nothing here".
                _ if all_offline(
                    mailbox
                        .accounts_in_scope()
                        .map(|account| mailbox.sync_status(account.id)),
                ) =>
                {
                    art = Some(Illustration::EmptyOffline);
                    (
                        IconName::Warning,
                        "You are offline".to_owned(),
                        format!(
                            "Nothing in {} is stored on this Mac. New mail arrives when the \
                             connection is back.",
                            mailbox.title()
                        ),
                    )
                }
                // An empty list during the first download is not an
                // empty mailbox.
                _ if first_sync.is_some() => (
                    IconName::Refresh,
                    "Downloading your mail…".to_owned(),
                    first_sync.clone().unwrap_or_default(),
                ),
                MailboxView::Label(id) if id.as_str() == rumomail_core::system_labels::INBOX => {
                    art = Some(Illustration::EmptyInboxZero);
                    (
                        IconName::Check,
                        "Inbox zero".to_owned(),
                        "Nothing left to read here".to_owned(),
                    )
                }
                MailboxView::Reserved(ReservedLabel::Snoozed) => (
                    IconName::Clock,
                    "Nothing is snoozed".to_owned(),
                    format!(
                        "Press {} on a conversation to hide it until later",
                        display_keys("h")
                    ),
                ),
                MailboxView::Reserved(ReservedLabel::Muted) => (
                    IconName::MailOpen,
                    "Nothing is muted".to_owned(),
                    format!(
                        "Press {} to keep a conversation out of the Inbox",
                        display_keys("m")
                    ),
                ),
                MailboxView::Channel(_) => (
                    IconName::MailOpen,
                    format!("Nothing in {}", mailbox.title()),
                    format!(
                        "Press {} on a conversation to put it here. Similar mail will follow.",
                        display_keys("shift-c")
                    ),
                ),
                MailboxView::Contact(email) => (
                    IconName::User,
                    format!("No conversations with {email}"),
                    String::new(),
                ),
                _ => (
                    IconName::MailOpen,
                    format!("Nothing in {}", mailbox.title()),
                    String::new(),
                ),
            },
        };
        let is_error = matches!(state, ListState::Error(_));
        let art = art.map(|art| art.element(theme.dark, window));
        let has_art = art.is_some();
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(space::S2)
            .px(space::S5)
            .text_size(text::BASE)
            .text_color(theme.text_muted)
            .children(art)
            .when(!has_art, |el| {
                el.child(Icon::new(icon).size(px(22.)).color(if is_error {
                    theme.danger
                } else {
                    theme.text_faint
                }))
            })
            .child(a11y::text("list-empty-title", title))
            .when(!hint.is_empty(), |el| {
                el.child(
                    div()
                        .max_w(px(320.))
                        .text_size(text::SM)
                        .text_color(theme.text_faint)
                        .child(a11y::text("list-empty-hint", hint)),
                )
            })
            .when(is_error, |el| {
                el.child(
                    div().pt(space::S2).child(
                        Button::new("list-retry", "Retry")
                            .key(display_keys("enter"))
                            .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                    ),
                )
            })
            .into_any_element()
    }
}

/// Every account in view has no usable network (and there is at least one
/// account): an empty list then means "not fetched", not "nothing there".
pub fn all_offline<'a>(
    statuses: impl Iterator<Item = Option<&'a rumomail_core::SyncStatus>>,
) -> bool {
    let mut any = false;
    for status in statuses {
        if status.map(|status| status.phase) != Some(rumomail_core::SyncPhase::Offline) {
            return false;
        }
        any = true;
    }
    any
}

/// What to say under "Downloading your mail…" while an account in view is
/// in its first sync: `None` when none is.
pub fn first_sync_note<'a>(
    statuses: impl Iterator<Item = &'a rumomail_core::SyncStatus>,
) -> Option<String> {
    let (mut syncing, mut done, mut total) = (false, 0u64, 0u64);
    for status in statuses {
        if status.phase == rumomail_core::SyncPhase::Initial {
            syncing = true;
            done += status.threads_done;
            total += status.threads_total;
        }
    }
    if !syncing {
        return None;
    }
    Some(if total > 0 {
        format!(
            "{} of about {} conversations so far",
            done.min(total),
            total
        )
    } else if done > 0 {
        format!("{done} conversations so far")
    } else {
        "Conversations appear here as they arrive".to_owned()
    })
}

impl Render for ThreadList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // P1: the first frame that carries rows of cached mail.
        if self.total > 0 && !crate::startup::reached(crate::startup::FIRST_PAGE) {
            crate::startup::mark(crate::startup::FIRST_PAGE);
            window.on_next_frame(|_, cx| {
                crate::startup::mark(crate::startup::FIRST_PAGE_PRESENTED);
                if crate::startup::finish() {
                    cx.quit();
                }
            });
        }
        let theme = Theme::get(cx).clone();
        let focused = self.focus_handle.is_focused(window);
        self.wanted.clear();
        // The picker has focus while it is open; the list is still "the
        // pane the user is in".
        self.was_focused = focused || self.label_picker.is_some() || self.snooze_picker.is_some();
        // Scrolling is a reason for frames to need other pages.
        let scroll_top = self.list_state.logical_scroll_top();
        if scroll_top != self.last_scroll_top {
            self.last_scroll_top = scroll_top;
            self.idle_loads.clear();
        }
        let state = self.state();
        let avatar = if show_row_avatars(cx) {
            RowAvatar::Picture
        } else {
            RowAvatar::Hidden
        };
        let headers = self.day_headers_shown(cx);
        // Before the list was ever laid out (the app opened on the Canvas):
        // about the height it will have.
        let fallback_height = window.viewport_size().height - px(120.);
        self.prepare_list(headers, fallback_height, cx);
        let sticky = if headers && self.aux.is_none() && state == ListState::Rows {
            self.sticky_header(theme.row_height)
        } else {
            self.sticky_section = None;
            None
        };
        if sticky.is_none() && self.hovered_header == Some(HeaderSpot::Sticky) {
            self.hovered_header = None;
        }
        let sticky = sticky.map(|(group, offset)| {
            (
                self.render_day_header(HeaderSpot::Sticky, group, cx),
                offset,
            )
        });
        let body = if let Some(kind) = self.aux {
            self.render_aux(kind, focused, window, cx)
        } else if state == ListState::Rows {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    list(
                        self.list_state.clone(),
                        cx.processor(move |this, ix: usize, _window, cx| {
                            // The row above decides whether this one starts
                            // a day section: its page is needed too.
                            this.ensure_range(&(ix.saturating_sub(1)..ix + 1), cx);
                            this.render_item(ix, focused, avatar, headers, cx)
                        }),
                    )
                    .size_full(),
                )
                .children(sticky.map(|(header, offset)| {
                    div()
                        .absolute()
                        .top(offset)
                        .left_0()
                        .right_0()
                        .child(header)
                }))
                .child(scroll::list_scrollbar(&self.list_state, cx))
                .into_any_element()
        } else {
            self.render_placeholder(&state, window, cx)
        };
        let banner = match (&state, &self.error) {
            (ListState::Rows, Some(error)) if self.aux.is_none() => {
                Some(self.render_error_banner(&error.clone(), cx))
            }
            _ => None,
        };
        let snooze = self.snooze_picker.as_ref().map(|hosted| {
            let list = cx.weak_entity();
            picker::window_layer(
                hosted.view.clone(),
                move |window, cx| {
                    list.update(cx, |list, cx| list.close_snooze_picker(window, cx))
                        .ok();
                },
                window,
                cx,
            )
        });
        let picker = self.label_picker.as_ref().map(|hosted| {
            let list = cx.weak_entity();
            picker::window_layer(
                hosted.view.clone(),
                move |window, cx| {
                    list.update(cx, |list, cx| list.close_label_picker(window, cx))
                        .ok();
                },
                window,
                cx,
            )
        });
        // The outer element carries no key context: the picker's text field
        // must not sit inside `MailNav`.
        // The pane is the list box: it holds keyboard focus and its rows
        // are the options.
        let list_name: SharedString = match self.aux {
            Some(kind) => kind.title().into(),
            None => self.mailbox.read(cx).title().into(),
        };
        let frame = div()
            .id("thread-list")
            .role(Role::ListBox)
            .aria_label(list_name)
            .key_context(format!("{} {}", context::MAIL_NAV, context::THREAD_LIST).as_str())
            .track_focus(&self.focus_handle);
        div()
            .size_full()
            .child(
                views::navigation(frame, &self.mailbox)
                    .on_action(cx.listener(Self::select_next))
                    .on_action(cx.listener(Self::select_prev))
                    .on_action(cx.listener(Self::select_first))
                    .on_action(cx.listener(Self::select_last))
                    .on_action(cx.listener(Self::page_down))
                    .on_action(cx.listener(Self::page_up))
                    .on_action(cx.listener(Self::open_selected))
                    .on_action(cx.listener(Self::toggle_select))
                    .on_action(cx.listener(Self::select_all))
                    .on_action(cx.listener(Self::select_day))
                    .on_action(cx.listener(Self::extend_down))
                    .on_action(cx.listener(Self::extend_up))
                    .on_action(cx.listener(|this, _: &ApplyLabel, window, cx| {
                        this.open_label_picker(PickerKind::Label, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &MoveTo, window, cx| {
                        this.open_label_picker(PickerKind::Move, window, cx);
                    }))
                    .on_action(
                        cx.listener(|this, _: &crate::keymap::MoveToChannel, window, cx| {
                            this.open_label_picker(PickerKind::Channel, window, cx);
                        }),
                    )
                    .on_action(cx.listener(Self::snooze))
                    .on_action(cx.listener(Self::unsnooze))
                    .on_action(cx.listener(Self::toggle_mute))
                    .on_action(cx.listener(Self::retry_failed))
                    .on_action(cx.listener(|this, _: &crate::keymap::Print, _, cx| {
                        // The conversation under the cursor (not a checked
                        // batch: one print job at a time).
                        if this.aux.is_none()
                            && let Some(thread) = this.selected_thread()
                        {
                            crate::ui::reader::print_thread(thread.key.clone(), cx);
                        }
                    }))
                    .on_action(cx.listener(Self::show_context_menu))
                    .on_action(cx.listener(
                        |this, _: &crate::keymap::ContactDetails, window, cx| {
                            match this.contact_target(cx) {
                                Some((email, name)) => crate::ui::contact_sheet::open(
                                    &email,
                                    Some(&name),
                                    crate::ui::contact_sheet::Start::Details,
                                    window,
                                    cx,
                                ),
                                // Nothing here: the shell tries the reader.
                                None => cx.propagate(),
                            }
                        },
                    ))
                    .on_action(cx.listener(|this, _: &Trash, _, cx| {
                        // `#` in the Outbox discards the entry; on a
                        // conversation the shell's handler trashes it.
                        if this.aux.is_some() {
                            this.views
                                .update(cx, |views, cx| views.discard_selected(cx));
                        } else {
                            cx.propagate();
                        }
                    }))
                    .size_full()
                    .flex()
                    .flex_col()
                    .bg(theme.surface)
                    .child(self.render_header(cx))
                    .children(self.render_contact_card(cx))
                    .children(banner)
                    .child(body),
            )
            .children(picker)
            .children(snooze)
            .children(self.row_menu.as_ref().map(|(menu, _)| menu.clone()))
    }
}

/// A hover action button with a fixed debug name (only one row shows them
/// at a time), for window tests.
struct HoverButton {
    id: &'static str,
    button: IconButton,
}

impl IntoElement for HoverButton {
    type Element = gpui::Div;
    fn into_element(self) -> Self::Element {
        let id = self.id;
        div()
            .flex_none()
            .debug_selector(move || id.to_owned())
            .child(self.button)
    }
}

/// Whether day sections are turned on (`[list] day_headers`, default on).
pub fn day_headers_enabled(cx: &App) -> bool {
    cx.try_global::<AppState>()
        .is_none_or(|state| state.config.list.day_headers)
}

/// Whether a view lists its conversations in date order, the order day
/// sections follow. Every store query does today (`rumomail_core::query`:
/// newest first by sort date), search results included; a view sorted
/// another way (by relevance, by sender) answers `false` and is drawn
/// without headers.
fn sorted_by_date(view: &MailboxView) -> bool {
    match view {
        MailboxView::Label(_)
        | MailboxView::Search(_)
        | MailboxView::SharedLabel(_)
        | MailboxView::Reserved(_)
        | MailboxView::Contact(_)
        | MailboxView::Channel(_)
        | MailboxView::Waiting { .. } => true,
    }
}

/// Whether thread-list rows start with the sender's picture: on unless
/// turned off in Settings (`[avatars] in_list`); never in Compact density,
/// whose rows are kept to two tight lines of text.
pub fn show_row_avatars(cx: &App) -> bool {
    let enabled = cx
        .try_global::<AppState>()
        .is_none_or(|state| state.config.avatars.in_list);
    enabled
        && crate::ui::settings::prefs::density(cx) != crate::ui::settings::prefs::Density::Compact
}

/// The thread's only sender is the user (any of their addresses).
pub(crate) fn only_sender_is_me(thread: &ThreadSummary, own: &rumomail_core::identity::Me) -> bool {
    !thread.participants.is_empty() && thread.participants.iter().all(|p| own.is_me(&p.email))
}

/// Show `view` of the current scope (and leave any auxiliary view).
pub fn go_to_view(mailbox: &Entity<Mailbox>, view: MailboxView, cx: &mut App) {
    MailViews::leave(cx);
    mailbox.update(cx, |mailbox, cx| {
        let scope = mailbox.scope();
        mailbox.set_query(ThreadQuery::new(scope, view), cx);
    });
}

/// `shift-h`: bring snoozed conversations back now.
pub fn unsnooze_threads(mailbox: &Entity<Mailbox>, threads: Vec<ThreadKey>, cx: &mut App) {
    if threads.is_empty() {
        return;
    }
    mailbox.update(cx, |mailbox, cx| {
        mailbox.dispatch(MailAction::Unsnooze { threads }, cx);
    });
}

/// `m`: mute the conversations, or unmute them when all are muted. Reads
/// the store on the background executor to know which.
pub fn toggle_mute(mailbox: &Entity<Mailbox>, threads: Vec<ThreadKey>, cx: &mut App) {
    if threads.is_empty() {
        return;
    }
    let store = AppState::store(cx);
    let mailbox = mailbox.downgrade();
    cx.spawn(async move |cx| {
        let keys = threads.clone();
        let all_muted = cx
            .background_spawn(async move {
                store.get_thread_summaries(&keys).map(|summaries| {
                    !summaries.is_empty() && summaries.iter().all(|thread| thread.local.muted)
                })
            })
            .await
            .unwrap_or(false);
        mailbox
            .update(cx, |mailbox, cx| {
                mailbox.dispatch(
                    MailAction::SetMuted {
                        threads,
                        muted: !all_muted,
                    },
                    cx,
                );
            })
            .ok();
    })
    .detach();
}

#[cfg(test)]
mod first_sync_tests {
    use super::first_sync_note;
    use rumomail_core::{SyncPhase, SyncStatus};

    fn status(phase: SyncPhase, done: u64, total: u64) -> SyncStatus {
        SyncStatus {
            phase,
            threads_done: done,
            threads_total: total,
            ..Default::default()
        }
    }

    #[test]
    fn an_empty_list_during_the_first_sync_says_so() {
        // Nothing is downloading: the ordinary empty state.
        let idle = [
            status(SyncPhase::Idle, 0, 0),
            status(SyncPhase::Incremental, 3, 9),
        ];
        assert_eq!(first_sync_note(idle.iter()), None);
        assert_eq!(first_sync_note([].iter()), None);
        // One account of two is in its first sync.
        let mixed = [
            status(SyncPhase::Idle, 0, 0),
            status(SyncPhase::Initial, 120, 4000),
        ];
        assert_eq!(
            first_sync_note(mixed.iter()).as_deref(),
            Some("120 of about 4000 conversations so far")
        );
        // The estimate is not known yet, or wrong.
        let unknown = [status(SyncPhase::Initial, 0, 0)];
        assert_eq!(
            first_sync_note(unknown.iter()).as_deref(),
            Some("Conversations appear here as they arrive")
        );
        let over = [status(SyncPhase::Initial, 50, 40)];
        assert_eq!(
            first_sync_note(over.iter()).as_deref(),
            Some("40 of about 40 conversations so far")
        );
    }
}
