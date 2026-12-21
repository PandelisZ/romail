//! **Home**: what the reader shows when no conversation is open (nothing
//! selected, the last one archived, right after launch). A compact Canvas
//! for today, top to bottom:
//!
//! * the date and a greeting (local time, the default account's first
//!   name);
//! * the briefing's summary with "Prepared at 08:02" (or "Your briefing is
//!   being written…"; nothing when the Canvas is off);
//! * Ask: the question goes to the Canvas, which opens with the answer
//!   streaming in (`CanvasView::ask`);
//! * suggested actions built from the briefing ([`digest::suggestions`]);
//! * **Waiting on you**: the briefing's "Needs you" conversations that
//!   still need the user (the badge's rule), up to five;
//! * **Waiting on them**: the Waiting view's conversations (the user wrote
//!   last, nobody answered for days), up to five, each with **Nudge**.
//!
//! Showing Home never calls the assistant: it reads today's briefing from
//! the Canvas engine's store and two small queries from the mail cache, off
//! the UI thread, and only while it is on screen. Ask and Nudge are the only
//! ways it reaches the AI, and Nudge only opens a reply to edit: nothing is
//! sent.
//!
//! Keys (the reader has the keyboard): `j` / `k` move through the rows,
//! `enter` opens one, `r` replies (nudges, on a "Waiting on them" row), `/`
//! or `i` go to Ask. The reader routes them here while Home is shown.
//!
//! Sections can be hidden in Settings › Assistant › Home (`[reading]
//! home*` in `config.toml`).

use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::{self, Accessible as _};
use crate::ui::canvas::digest::{self, Digest, NeedItem, Suggestion};
use crate::ui::components::motion;
use crate::ui::components::{Avatar, Button, Icon, IconButton, IconName, KeyHint, glass};
use crate::ui::shell::Shell;
use crate::ui::text_input::{TextInput, TextInputEvent};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, Context, Entity, EventEmitter, FocusHandle,
    Focusable as _, FontWeight, Render, ScrollHandle, SharedString, Subscription, Window, div,
    prelude::*, px,
};
use rumomail_avatars::AvatarSlot;
use rumomail_canvas::{CanvasEvent, DocId};
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::{Address, ThreadKey, Timestamp};
use std::time::Duration;

/// Rows each section shows at most.
pub const SECTION_ROWS: usize = 5;
/// Width of Home's column.
pub const COLUMN_MAX: f32 = 720.;
/// How long Home takes to fade in (scaled by `RUMOMAIL_MOTION_SCALE`; none
/// under Reduce Motion).
const FADE_IN: Duration = Duration::from_millis(260);
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// What Home asks the shell to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HomeEvent {
    /// Show this conversation in the reader.
    OpenThread(ThreadKey),
    /// Reply to it in the composer.
    Reply(ThreadKey),
    /// Open a reply with a short, polite follow-up to edit (never sent).
    Nudge {
        thread: ThreadKey,
        /// Whom it goes to, for the template ("Hi Priya").
        name: String,
        days: u32,
    },
    /// Ask the Canvas this question (it opens with the answer).
    Ask(String),
    /// Show today's Canvas.
    OpenCanvas,
    /// Show the Waiting list.
    ShowWaiting,
    /// Show the unread conversations of the Inbox.
    ShowUnread,
    /// Settings › Assistant, where Home's sections are chosen.
    Customise,
}

/// A conversation the briefing says needs the user, as Home lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct NeedRow {
    pub key: ThreadKey,
    pub item: NeedItem,
    /// The sender's address, for the picture.
    pub email: Option<String>,
}

/// A conversation waiting on someone else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingRow {
    pub key: ThreadKey,
    /// Whom the user wrote to.
    pub name: String,
    pub email: Option<String>,
    pub subject: String,
    /// Days since the user's message.
    pub days: u32,
}

/// One row the keyboard cursor can be on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HomeRow {
    Need(usize),
    Waiting(usize),
}

/// Which sections are shown (`[reading] home_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sections {
    summary: bool,
    suggestions: bool,
    needs: bool,
    waiting: bool,
}

impl Sections {
    fn read(cx: &App) -> Self {
        let reading = &AppState::get(cx).config.reading;
        Self {
            summary: reading.home_summary,
            suggestions: reading.home_suggestions,
            needs: reading.home_waiting_on_you,
            waiting: reading.home_waiting_on_them,
        }
    }
}

/// What one load found.
#[derive(Default)]
struct Loaded {
    digest: Option<Digest>,
    needs: Vec<NeedRow>,
    waiting: Vec<WaitingRow>,
    waiting_total: u64,
    unread: Option<u64>,
}

pub struct Home {
    mailbox: Entity<Mailbox>,
    /// The reader's navigation element: rows clicked give it the keyboard.
    reader_focus: FocusHandle,
    digest: Option<Digest>,
    needs: Vec<NeedRow>,
    waiting: Vec<WaitingRow>,
    waiting_total: u64,
    unread: Option<u64>,
    /// The first load has come back.
    loaded: bool,
    /// What is shown may be out of date: load again at the next draw.
    stale: bool,
    loading: bool,
    generation: u64,
    cursor: Option<usize>,
    ask: Option<Entity<TextInput>>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<HomeEvent> for Home {}

impl Home {
    pub fn new(reader_focus: FocusHandle, cx: &mut Context<Self>) -> Self {
        let mailbox = AppState::mailbox(cx);
        let mut subscriptions = vec![cx.subscribe(&mailbox, |this: &mut Home, _, event, cx| {
            if matches!(
                event,
                MailboxEvent::ThreadsChanged(_) | MailboxEvent::AccountsChanged
            ) {
                this.invalidate(cx);
            }
        })];
        if let Some(hub) = crate::ui::canvas::hub(cx) {
            subscriptions.push(Self::follow_hub(&hub, cx));
        }
        Self {
            mailbox,
            reader_focus,
            digest: None,
            needs: Vec::new(),
            waiting: Vec::new(),
            waiting_total: 0,
            unread: None,
            loaded: false,
            stale: true,
            loading: false,
            generation: 0,
            cursor: None,
            ask: None,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    fn follow_hub(
        hub: &Entity<crate::ui::canvas::CanvasHub>,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(hub, |this: &mut Home, _, event: &CanvasEvent, cx| {
            let today = DocId::briefing(crate::ui::canvas::model::today());
            let relevant = match event {
                CanvasEvent::DocChanged { doc, .. } => *doc == today,
                CanvasEvent::RunChanged { .. } | CanvasEvent::BadgeChanged { .. } => true,
                _ => false,
            };
            if relevant {
                this.invalidate(cx);
            }
        })
    }

    /// The Canvas engine was installed after Home was made.
    pub fn canvas_installed(&mut self, cx: &mut Context<Self>) {
        if let Some(hub) = crate::ui::canvas::hub(cx) {
            self._subscriptions.push(Self::follow_hub(&hub, cx));
        }
        self.invalidate(cx);
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.stale = true;
        cx.notify();
    }

    // ---- what tests and the reader read ----

    pub fn digest(&self) -> Option<&Digest> {
        self.digest.as_ref()
    }
    /// "Waiting on you", as shown (at most [`SECTION_ROWS`]).
    pub fn needs(&self) -> &[NeedRow] {
        &self.needs
    }
    /// "Waiting on them", as shown (at most [`SECTION_ROWS`]).
    pub fn waiting(&self) -> &[WaitingRow] {
        &self.waiting
    }
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }
    /// The row under the keyboard cursor.
    pub fn cursor(&self, cx: &App) -> Option<HomeRow> {
        self.row_at(cx)
    }
    /// The suggestion chips, in order.
    pub fn suggestions(&self) -> Vec<Suggestion> {
        digest::suggestions(
            self.digest.as_ref(),
            self.waiting.first().map(|w| w.name.as_str()),
            self.unread,
        )
    }
    /// The Ask field, once drawn.
    pub fn ask_input(&self) -> Option<&Entity<TextInput>> {
        self.ask.as_ref()
    }
    /// Whether the keyboard is in the Ask field.
    pub fn ask_focused(&self, window: &Window, cx: &App) -> bool {
        self.ask
            .as_ref()
            .is_some_and(|ask| ask.focus_handle(cx).is_focused(window))
    }

    /// The rows the keyboard walks through, in order.
    fn rows(&self, sections: Sections) -> Vec<HomeRow> {
        let mut rows = Vec::new();
        if sections.needs {
            rows.extend((0..self.needs.len()).map(HomeRow::Need));
        }
        if sections.waiting {
            rows.extend((0..self.waiting.len()).map(HomeRow::Waiting));
        }
        rows
    }

    // ---- loading ----

    /// Read today's briefing, the conversations it says need the user, the
    /// Waiting list and the unread count: local reads only, off the UI
    /// thread, with a generation guard.
    fn load(&mut self, cx: &mut Context<Self>) {
        self.stale = false;
        self.loading = true;
        self.generation += 1;
        let generation = self.generation;
        let store = AppState::store(cx);
        let accounts = self.mailbox.read(cx).accounts().to_vec();
        // Every address of the user (accounts and aliases).
        let own = self.mailbox.read(cx).me().clone();
        // Unread in the Inbox: the sidebar's own count, already in memory.
        let unread: u64 = {
            let mailbox = self.mailbox.read(cx);
            accounts
                .iter()
                .map(|account| u64::from(mailbox.inbox_unread(account.id)))
                .sum()
        };
        let canvas = crate::ui::canvas::hub(cx)
            .filter(|hub| hub.read(cx).enabled())
            .and_then(|_| crate::ui::canvas::canvas(cx));
        let task = cx.background_spawn(async move {
            let mut out = Loaded {
                unread: Some(unread),
                ..Loaded::default()
            };
            let me = |address: &Address| own.is_me(&address.email);
            // Today's briefing, as written (never made or regenerated here).
            if let Some(canvas) = canvas {
                let today = DocId::briefing(crate::ui::canvas::model::today());
                out.digest = canvas
                    .doc(&today)
                    .ok()
                    .flatten()
                    .and_then(|doc| digest::digest(&doc));
            }
            if let Some(digest) = &out.digest {
                let keyed: Vec<(ThreadKey, &NeedItem)> = digest
                    .needs
                    .iter()
                    .filter_map(|item| {
                        crate::ui::canvas::model::thread_key(&item.thread, &accounts)
                            .map(|key| (key, item))
                    })
                    .collect();
                let keys: Vec<ThreadKey> = keyed.iter().map(|(key, _)| key.clone()).collect();
                let live = store.get_thread_summaries(&keys).unwrap_or_default();
                for (key, item) in keyed {
                    // The badge's rule: still unread in the Inbox and not
                    // snoozed. Read, answered, archived or snoozed since,
                    // it no longer waits on the user.
                    let Some(summary) = live.iter().find(|s| s.key == key) else {
                        continue;
                    };
                    let inbox = summary
                        .label_ids
                        .iter()
                        .any(|l| l.as_str() == rumomail_core::system_labels::INBOX);
                    if !summary.unread || !inbox || summary.local.snoozed_until.is_some() {
                        continue;
                    }
                    let email = summary
                        .participants
                        .iter()
                        .rev()
                        .find(|a| !me(a))
                        .map(|a| a.email.clone());
                    let mut item = item.clone();
                    if item.subject.is_empty() {
                        item.subject = summary.subject.clone();
                    }
                    out.needs.push(NeedRow { key, item, email });
                    if out.needs.len() == SECTION_ROWS {
                        break;
                    }
                }
            }
            // Waiting on them: the Waiting view, newest first.
            let waiting = ThreadQuery::new(AccountScope::All, MailboxView::waiting());
            let page = store
                .list_threads(&waiting, &PageRequest::top(SECTION_ROWS as u32))
                .map(|page| page.threads)
                .unwrap_or_default();
            out.waiting_total = store.count_threads(&waiting).unwrap_or(page.len() as u64);
            let keys: Vec<ThreadKey> = page.iter().map(|t| t.key.clone()).collect();
            let recipients = store.thread_recipients(&keys).unwrap_or_default();
            let now = Timestamp::now().as_millis();
            for thread in page {
                let person = recipients
                    .iter()
                    .find(|(key, _)| *key == thread.key)
                    .map(|(_, address)| address.clone())
                    .or_else(|| thread.participants.iter().rev().find(|a| !me(a)).cloned());
                let (name, email) = match &person {
                    Some(address) => (address.display().to_owned(), Some(address.email.clone())),
                    None => ("Someone".to_owned(), None),
                };
                out.waiting.push(WaitingRow {
                    key: thread.key.clone(),
                    name,
                    email,
                    subject: thread.subject.clone(),
                    days: ((now - thread.last_date.as_millis()).max(0) / DAY_MS) as u32,
                });
            }
            out
        });
        cx.spawn(async move |this, cx| {
            let loaded = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                this.loaded = true;
                this.digest = loaded.digest;
                this.needs = loaded.needs;
                this.waiting = loaded.waiting;
                this.waiting_total = loaded.waiting_total;
                this.unread = loaded.unread;
                let rows = this.rows(Sections::read(cx)).len();
                this.cursor = this.cursor.filter(|_| rows > 0).map(|c| c.min(rows - 1));
                this.update_placeholder(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- the keyboard (routed here by the reader) ----

    /// Move the row cursor (`j` / `k`); the first press lands on the first
    /// row.
    pub fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.rows(Sections::read(cx)).len();
        if count == 0 {
            return;
        }
        self.cursor = Some(match self.cursor {
            None if delta >= 0 => 0,
            None => count - 1,
            Some(at) => (at as isize + delta).clamp(0, count as isize - 1) as usize,
        });
        cx.notify();
    }

    /// `g g` / `shift-g`.
    pub fn select_edge(&mut self, last: bool, cx: &mut Context<Self>) {
        let count = self.rows(Sections::read(cx)).len();
        if count > 0 {
            self.cursor = Some(if last { count - 1 } else { 0 });
            cx.notify();
        }
    }

    fn row_at(&self, cx: &App) -> Option<HomeRow> {
        self.cursor
            .and_then(|ix| self.rows(Sections::read(cx)).get(ix).copied())
    }

    /// `enter`: open the row under the cursor. `false` when there is none.
    pub fn open_current(&mut self, cx: &mut Context<Self>) -> bool {
        match self.row_at(cx) {
            Some(row) => {
                self.open_row(row, cx);
                true
            }
            None => false,
        }
    }

    /// `r`: reply to the row under the cursor (a nudge on a "Waiting on
    /// them" row). `false` when there is none.
    pub fn reply_current(&mut self, cx: &mut Context<Self>) -> bool {
        match self.row_at(cx) {
            Some(HomeRow::Need(ix)) => {
                let key = self.needs[ix].key.clone();
                cx.emit(HomeEvent::Reply(key));
                true
            }
            Some(HomeRow::Waiting(ix)) => {
                self.nudge(ix, cx);
                true
            }
            None => false,
        }
    }

    fn open_row(&mut self, row: HomeRow, cx: &mut Context<Self>) {
        let key = match row {
            HomeRow::Need(ix) => self.needs.get(ix).map(|n| n.key.clone()),
            HomeRow::Waiting(ix) => self.waiting.get(ix).map(|w| w.key.clone()),
        };
        if let Some(key) = key {
            cx.emit(HomeEvent::OpenThread(key));
        }
    }

    fn nudge(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(row) = self.waiting.get(ix) {
            cx.emit(HomeEvent::Nudge {
                thread: row.key.clone(),
                name: row.name.clone(),
                days: row.days,
            });
        }
    }

    /// `/` or `i`: the keyboard goes to Ask (when it is shown).
    pub fn focus_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.ask_available(cx) {
            return false;
        }
        let input = self.ask_field(window, cx);
        input.update(cx, |input, cx| input.focus(window, cx));
        true
    }

    /// Run a suggestion chip: the same thing the Canvas would do.
    pub fn run_suggestion(&mut self, suggestion: &Suggestion, cx: &mut Context<Self>) {
        let accounts = self.mailbox.read(cx).accounts().to_vec();
        let key = |mail| crate::ui::canvas::model::thread_key(mail, &accounts);
        match suggestion {
            Suggestion::Reply { thread, .. } => {
                if let Some(key) = key(thread) {
                    cx.emit(HomeEvent::Reply(key));
                }
            }
            Suggestion::Open { thread, .. } => {
                if let Some(key) = key(thread) {
                    cx.emit(HomeEvent::OpenThread(key));
                }
            }
            Suggestion::Ask { prompt, .. } => cx.emit(HomeEvent::Ask(prompt.clone())),
            Suggestion::ShowUnread { .. } => cx.emit(HomeEvent::ShowUnread),
            Suggestion::Nudge { index, .. } => self.nudge(*index, cx),
        }
    }

    // ---- Ask ----

    /// Ask needs the Canvas switched on and the assistant usable.
    fn ask_available(&self, cx: &App) -> bool {
        let canvas = crate::ui::canvas::hub(cx).is_some_and(|hub| {
            let hub = hub.read(cx);
            hub.enabled() && hub.unavailable().is_none()
        });
        let ai = !matches!(
            crate::ui::ai_panel::ai_status(cx),
            Some(
                rumomail_core::ai::AiStatus::Disabled
                    | rumomail_core::ai::AiStatus::Unavailable { .. }
            )
        );
        canvas && ai
    }

    fn ask_field(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<TextInput> {
        if let Some(input) = &self.ask {
            return input.clone();
        }
        let input = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder(self.placeholder())
                .labelled("Ask Canvas")
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this: &mut Home, input, event: &TextInputEvent, window, cx| {
                if matches!(event, TextInputEvent::Submitted) {
                    let prompt = input.read(cx).text().trim().to_owned();
                    if prompt.is_empty() {
                        return;
                    }
                    input.update(cx, |input, cx| input.clear(cx));
                    window.focus(&this.reader_focus, cx);
                    cx.emit(HomeEvent::Ask(prompt));
                }
            },
        ));
        self.ask = Some(input.clone());
        input
    }

    /// A question the user might ask, from today's briefing.
    fn placeholder(&self) -> String {
        match self.needs.first() {
            Some(need) => format!(
                "What does {} need from me?",
                digest::first_name(&need.item.name)
            ),
            None => "Ask Canvas about your mail…".to_owned(),
        }
    }

    fn update_placeholder(&mut self, cx: &mut Context<Self>) {
        let placeholder = self.placeholder();
        if let Some(input) = &self.ask {
            input.update(cx, |input, cx| input.set_placeholder(placeholder, cx));
        }
    }

    // ---- drawing ----

    fn greeting(&self, cx: &App) -> (String, String) {
        use chrono::Timelike as _;
        let now = chrono::Local::now();
        let date = now.format("%A %-d %B").to_string();
        let greeting = crate::ui::canvas::model::greeting(now.hour());
        let name = self
            .mailbox
            .read(cx)
            .default_account()
            .map(|account| digest::first_name(&account.display_name))
            .filter(|name| !name.is_empty() && !name.contains('@'));
        let line = match name {
            Some(name) => format!("{greeting}, {name}"),
            None => greeting.to_owned(),
        };
        (date, line)
    }

    fn render_header(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let (date, greeting) = self.greeting(cx);
        div()
            .flex()
            .items_start()
            .gap(space::S3)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(space::S1)
                    .child(
                        div()
                            .text_size(text::SM)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_faint)
                            .child(a11y::text("home-date", date)),
                    )
                    .child(
                        div()
                            .text_size(px(26.))
                            .line_height(px(32.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(a11y::text("home-greeting", greeting)),
                    ),
            )
            .child(
                Button::new("home-customise", "Customise")
                    .small()
                    .ghost()
                    .icon(IconName::Settings)
                    .tooltip("Choose what Home shows", None)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(HomeEvent::Customise))),
            )
            .into_any_element()
    }

    /// The briefing's summary, or a quiet line while it is written; `None`
    /// with the Canvas off or nothing to say.
    fn render_summary(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let hub = crate::ui::canvas::hub(cx)?;
        if !hub.read(cx).enabled() {
            return None;
        }
        let running = hub.read(cx).is_running();
        let digest = self.digest.as_ref();
        let summary = digest
            .map(|d| d.summary.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let count = digest?.needs.len();
                (count > 0).then(|| match count {
                    1 => "One conversation needs a reply from you.".to_owned(),
                    n => format!("{n} conversations need a reply from you."),
                })
            });
        // No briefing yet: one is on its way only if the daily briefing is
        // on (or a run is going).
        let briefing_on = AppState::get(cx).config.canvas.briefing_enabled;
        let writing = running
            || match digest {
                Some(d) => d.writing || (!d.has_content && briefing_on),
                None => briefing_on,
            };
        if summary.is_none() && !writing {
            return None;
        }
        if !self.loaded {
            return None;
        }
        let Some(summary) = summary.filter(|_| digest.is_some_and(|d| d.has_content)) else {
            return Some(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .text_size(text::BASE)
                    .text_color(theme.text_faint)
                    .child(crate::ui::canvas::sidebar_icon(false, cx))
                    .child(a11y::text(
                        "home-writing",
                        "Your briefing is being written…",
                    ))
                    .into_any_element(),
            );
        };
        let prepared = digest.and_then(|d| d.prepared_at).and_then(|at| {
            use chrono::TimeZone as _;
            chrono::Local
                .timestamp_millis_opt(at.as_millis())
                .single()
                .map(|t| format!("Prepared at {}", t.format("%H:%M")))
        });
        Some(
            glass::card(cx)
                .id("home-summary")
                .debug_selector(|| "home-summary".to_owned())
                .w_full()
                .px(space::S4)
                .py(space::S3)
                .flex()
                .flex_col()
                .gap(space::S2)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .child(crate::ui::canvas::sidebar_icon(false, cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(text::SM)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .child("Today’s briefing"),
                        )
                        .child(
                            Button::new("home-open-canvas", "Open Canvas")
                                .small()
                                .ghost()
                                .tooltip("Open today’s Canvas", Some("g b"))
                                .on_click(
                                    cx.listener(|_, _, _, cx| cx.emit(HomeEvent::OpenCanvas)),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_size(text::LG)
                        .line_height(px(23.))
                        .text_color(theme.text)
                        .child(a11y::text("home-summary-text", summary)),
                )
                .children(prepared.map(|p| {
                    div()
                        .text_size(text::XS)
                        .text_color(theme.text_faint)
                        .child(a11y::text("home-prepared", p))
                }))
                .into_any_element(),
        )
    }

    fn render_ask(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let input = self.ask_field(window, cx);
        let focused = input.focus_handle(cx).is_focused(window);
        // `/` reaches Ask from the reader's rows, not from the list.
        let keyed = self.reader_focus.is_focused(window);
        let prefs = motion::prefs(cx);
        glass::panel(cx)
            .id("home-ask")
            .debug_selector(|| "home-ask".to_owned())
            .relative()
            .w_full()
            .h(px(46.))
            .rounded(radius::FULL)
            .px(space::S4)
            .flex()
            .items_center()
            .gap(space::S2)
            .cursor_text()
            .when(focused, |el| el.border_color(theme.accent.opacity(0.6)))
            .hover(|el| el.border_color(theme.accent.opacity(0.45)))
            .child(
                Icon::new(IconName::Sparkles)
                    .size(px(15.))
                    .color(theme.accent),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(text::BODY)
                    .child(input.clone()),
            )
            .when(keyed, |el| el.child(KeyHint::keys("/")))
            .when(focused, |el| el.child(KeyHint::keys("enter")))
            .child(motion::GlassOverlay::new(theme, prefs, radius::FULL))
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(input) = &this.ask {
                    input.update(cx, |input, cx| input.focus(window, cx));
                }
            }))
            .into_any_element()
    }

    fn render_chips(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let suggestions = self.suggestions();
        if suggestions.is_empty() {
            return None;
        }
        let chips = suggestions.into_iter().enumerate().map(|(i, suggestion)| {
            let icon = match &suggestion {
                Suggestion::Reply { .. } => IconName::Reply,
                Suggestion::Open { .. } => IconName::Check,
                Suggestion::Ask { .. } => IconName::Sparkles,
                Suggestion::ShowUnread { .. } => IconName::Mail,
                Suggestion::Nudge { .. } => IconName::Bell,
            };
            let label = suggestion.label();
            div()
                .id(("home-chip", i))
                .role(gpui::Role::Button)
                .aria_label(SharedString::from(label.clone()))
                .h(px(28.))
                .max_w_full()
                .px(space::S3)
                .flex()
                .items_center()
                .gap(space::S1_5)
                .rounded(radius::FULL)
                .border_1()
                .border_color(theme.border)
                .bg(theme.control_fill)
                .text_size(text::SM)
                .text_color(theme.text_muted)
                .cursor_pointer()
                .hover(|el| {
                    el.bg(theme.control_fill_hover)
                        .text_color(theme.text)
                        .border_color(theme.border_strong)
                })
                .child(Icon::new(icon).size(px(12.)).color(theme.text_faint))
                .child(div().min_w_0().truncate().child(label))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.run_suggestion(&suggestion, cx);
                }))
        });
        Some(
            div()
                .debug_selector(|| "home-chips".to_owned())
                .flex()
                .flex_wrap()
                .gap(space::S2)
                .children(chips)
                .into_any_element(),
        )
    }

    fn section_title(
        &self,
        id: &'static str,
        title: &'static str,
        count: Option<u64>,
        show_all: Option<(&'static str, Option<&'static str>, HomeEvent)>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .items_center()
            .gap(space::S2)
            .h(px(28.))
            .child(
                div()
                    .a11y_heading(id, 2, title)
                    .text_size(text::SM)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text_muted)
                    .child(title),
            )
            .children(count.map(|count| {
                div()
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .child(format!("· {count}"))
            }))
            .child(div().flex_1())
            .children(show_all.map(|(tooltip, keys, event)| {
                Button::new(SharedString::from(format!("{id}-all")), "Show all")
                    .small()
                    .ghost()
                    .tooltip(tooltip, keys)
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(event.clone())))
            }))
            .into_any_element()
    }

    /// A row's frame: hover and keyboard highlight, click to open.
    fn row_frame(
        &self,
        id: (&'static str, usize),
        row: HomeRow,
        selected: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let group: SharedString = format!("{}-{}", id.0, id.1).into();
        div()
            .id(id)
            .group(group)
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap(space::S3)
            .px(space::S2)
            .py(space::S1_5)
            .rounded(radius::CONTROL)
            .cursor_pointer()
            .when(selected, |el| el.bg(theme.selection))
            .when(!selected, |el| el.hover(|el| el.bg(theme.surface_hover)))
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(ix) = this.rows(Sections::read(cx)).iter().position(|r| *r == row) {
                    this.cursor = Some(ix);
                }
                window.focus(&this.reader_focus, cx);
                this.open_row(row, cx);
            }))
    }

    fn person(&self, name: &str, email: Option<&str>, theme: &Theme) -> Avatar {
        Avatar::new(SharedString::from(name.to_owned()))
            .when_some(email, |a, email| {
                a.email(SharedString::from(email.to_owned()))
            })
            .size(px(30.))
            .slot(AvatarSlot::ReaderHeader)
            .edge(theme.border)
    }

    fn render_needs(
        &self,
        selected: Option<HomeRow>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = self.needs.iter().enumerate().map(|(ix, need)| {
            let row = HomeRow::Need(ix);
            let is_selected = selected == Some(row);
            let group: SharedString = format!("home-need-{ix}").into();
            let key = need.key.clone();
            self.row_frame(("home-need", ix), row, is_selected, theme, cx)
                .aria_label(SharedString::from(format!(
                    "{}, {}: {}",
                    need.item.name, need.item.reason, need.item.subject
                )))
                .child(self.person(&need.item.name, need.email.as_deref(), theme))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S2)
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(text::BASE)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(need.item.name.clone()),
                                )
                                .child(reason_chip(need.item.reason, theme)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(text::SM)
                                .text_color(theme.text_muted)
                                .child(subject_or_none(&need.item.subject)),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .when(!is_selected, |el| {
                            el.opacity(0.).group_hover(group, |s| s.opacity(1.))
                        })
                        .child(
                            IconButton::new(("home-reply", ix), IconName::Reply)
                                .small()
                                .tooltip("Reply", Some("r"))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(HomeEvent::Reply(key.clone()));
                                })),
                        ),
                )
        });
        // Bleeds into the column's margin by the rows' own padding, so
        // names line up with the headings above.
        div()
            .mx(-space::S2)
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(rows)
            .into_any_element()
    }

    fn render_waiting(
        &self,
        selected: Option<HomeRow>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = self.waiting.iter().enumerate().map(|(ix, waiting)| {
            let row = HomeRow::Waiting(ix);
            let is_selected = selected == Some(row);
            let days = match waiting.days {
                0 => "today".to_owned(),
                1 => "1 day".to_owned(),
                n => format!("{n} days"),
            };
            self.row_frame(("home-waiting", ix), row, is_selected, theme, cx)
                .aria_label(SharedString::from(format!(
                    "{}, {days}: {}",
                    waiting.name, waiting.subject
                )))
                .child(self.person(&waiting.name, waiting.email.as_deref(), theme))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S1_5)
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(text::BASE)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(waiting.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(text::SM)
                                        .text_color(theme.text_faint)
                                        .child(format!("· {days}")),
                                ),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(text::SM)
                                .text_color(theme.text_muted)
                                .child(subject_or_none(&waiting.subject)),
                        ),
                )
                .child(
                    div().flex_none().child(
                        Button::new(("home-nudge", ix), "Nudge")
                            .small()
                            .icon(IconName::Bell)
                            .tooltip(
                                "Write a short follow-up",
                                if is_selected { Some("r") } else { None },
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.nudge(ix, cx);
                            })),
                    ),
                )
        });
        // Bleeds into the column's margin by the rows' own padding, so
        // names line up with the headings above.
        div()
            .mx(-space::S2)
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(rows)
            .into_any_element()
    }

    fn quiet(&self, id: &'static str, line: &'static str, theme: &Theme) -> AnyElement {
        div()
            .py(space::S1_5)
            .text_size(text::SM)
            .text_color(theme.text_faint)
            .child(a11y::text(id, line))
            .into_any_element()
    }
}

/// The short reason beside a name: a warm tint, a word or two.
fn reason_chip(reason: &'static str, theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .px(space::S1_5)
        .h(px(18.))
        .rounded(radius::SM)
        .flex()
        .items_center()
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .bg(theme.warning.opacity(0.14))
        .text_color(theme.warning)
        .child(reason)
        .into_any_element()
}

fn subject_or_none(subject: &str) -> String {
    if subject.trim().is_empty() {
        "(no subject)".to_owned()
    } else {
        subject.to_owned()
    }
}

impl Render for Home {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Loads only while on screen; a newer load supersedes one in
        // flight (generation guard). During cold start, wait until after the
        // first frame so Home's queries do not compete with first paint.
        if self.stale {
            if crate::startup::launching() {
                let home = cx.weak_entity();
                window.on_next_frame(move |_, cx| {
                    let _ = home.update(cx, |this, cx| {
                        if this.stale {
                            this.load(cx);
                        }
                    });
                });
            } else {
                self.load(cx);
            }
        }
        let theme = Theme::get(cx).clone();
        let sections = Sections::read(cx);
        let selected = self.row_at(cx);
        let canvas_on = crate::ui::canvas::hub(cx).is_some_and(|hub| hub.read(cx).enabled());

        let mut column = div()
            .w_full()
            .max_w(px(COLUMN_MAX))
            .flex()
            .flex_col()
            .gap(space::S6)
            .child(self.render_header(&theme, cx));
        if sections.summary
            && let Some(summary) = self.render_summary(&theme, cx)
        {
            column = column.child(summary);
        }
        if sections.suggestions {
            let mut ask_block = div().flex().flex_col().gap(space::S3);
            if self.ask_available(cx) {
                ask_block = ask_block.child(self.render_ask(&theme, window, cx));
            }
            if let Some(chips) = self.render_chips(&theme, cx) {
                ask_block = ask_block.child(chips);
            }
            column = column.child(ask_block);
        }
        if sections.needs && canvas_on && self.loaded && self.digest.is_some() {
            let count = self.needs.len() as u64;
            let mut section = div()
                .debug_selector(|| "home-needs".to_owned())
                .flex()
                .flex_col()
                .gap(space::S1)
                .child(self.section_title(
                    "home-needs-title",
                    "Waiting on you",
                    (count > 0).then_some(count),
                    Some(("Open today’s Canvas", Some("g b"), HomeEvent::OpenCanvas)),
                    &theme,
                    cx,
                ));
            section = section.child(if self.needs.is_empty() {
                self.quiet(
                    "home-needs-empty",
                    "Nothing needs a reply from you.",
                    &theme,
                )
            } else {
                self.render_needs(selected, &theme, cx)
            });
            column = column.child(section);
        }
        if sections.waiting && self.loaded {
            let mut section = div()
                .debug_selector(|| "home-waiting".to_owned())
                .flex()
                .flex_col()
                .gap(space::S1)
                .child(self.section_title(
                    "home-waiting-title",
                    "Waiting on them",
                    (self.waiting_total > 0).then_some(self.waiting_total),
                    (!self.waiting.is_empty()).then_some((
                        "Go to Waiting",
                        Some("g w"),
                        HomeEvent::ShowWaiting,
                    )),
                    &theme,
                    cx,
                ));
            section = section.child(if self.waiting.is_empty() {
                self.quiet("home-waiting-empty", "Nobody owes you a reply.", &theme)
            } else {
                self.render_waiting(selected, &theme, cx)
            });
            column = column.child(section);
        }

        // Fades in once as Home appears; still under Reduce Motion.
        let column: AnyElement = if motion::prefs(cx).reduce_motion {
            column.into_any_element()
        } else {
            column
                .with_animation(
                    "home-fade-in",
                    Animation::new(motion::scaled(FADE_IN)).with_easing(gpui::ease_out_quint()),
                    |el, t| el.opacity(t),
                )
                .into_any_element()
        };
        div()
            .id("home")
            .debug_selector(|| "reader-home".to_owned())
            .role(gpui::Role::Group)
            .aria_label("Home")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .bg(theme.background)
            .text_color(theme.text)
            .flex()
            .flex_col()
            .items_center()
            .px(space::S5)
            .pt(px(40.))
            .pb(space::S8)
            .on_action(cx.listener(|this, _: &crate::keymap::Cancel, window, cx| {
                // Escape leaves Ask for the rows.
                if this.ask_focused(window, cx) {
                    window.focus(&this.reader_focus, cx);
                } else {
                    cx.propagate();
                }
            }))
            .child(column)
    }
}

// ---------------------------------------------------------------------------
// Nudge
// ---------------------------------------------------------------------------

/// What the assistant is asked to write for a nudge.
pub fn nudge_instructions(name: &str, days: u32) -> String {
    format!(
        "Write a short, polite follow-up. I wrote last, {} ago, and {} has not answered yet. \
         Ask kindly whether they had a chance to look at it, in two or three sentences, \
         without pressure and without repeating my whole message.",
        days_text(days),
        digest::first_name(name)
    )
}

/// The follow-up written without the assistant.
pub fn nudge_template(name: &str, days: u32) -> String {
    let first = digest::first_name(name);
    let hello = if first.is_empty() || first.contains('@') {
        "Hi,".to_owned()
    } else {
        format!("Hi {first},")
    };
    let when = if days == 0 {
        "my earlier message".to_owned()
    } else {
        format!("my message from {} ago", days_text(days))
    };
    format!(
        "{hello}\n\nJust following up on {when}. Did you have a chance to look at it? \
         Happy to help if anything is unclear.\n\nThanks!\n"
    )
}

fn days_text(days: u32) -> String {
    match days {
        0 | 1 => "a day".to_owned(),
        n => format!("{n} days"),
    }
}

/// Open a reply to `thread` holding a short follow-up to edit: written by
/// the assistant when it is available (its usual draft-reply path, with
/// instructions), else from [`nudge_template`]. Nothing is sent.
pub fn open_nudge(
    shell: &mut Shell,
    thread: ThreadKey,
    name: &str,
    days: u32,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let ai = matches!(
        crate::ui::ai_panel::ai_status(cx),
        Some(rumomail_core::ai::AiStatus::Available { .. })
    );
    if ai {
        crate::ui::ai_panel::compose::open_reply(
            shell,
            thread,
            Some(nudge_instructions(name, days)),
            window,
            cx,
        );
        return;
    }
    shell.open_composer(
        crate::ui::composer::ComposeIntent::Respond {
            thread,
            mode: rumomail_core::ComposeMode::Reply,
        },
        window,
        cx,
    );
    let Some(view) = shell.overlay_as::<crate::ui::ai_panel::compose::AiComposer>() else {
        return;
    };
    let composer = view.read(cx).composer().clone();
    let text = nudge_template(name, days);
    let fill = move |composer: &Entity<crate::ui::composer::Composer>, cx: &mut App| {
        let body = composer.read(cx).body().clone();
        body.update(cx, |input, cx| input.replace_range(0..0, &text, cx));
    };
    if composer.read(cx).is_ready() {
        fill(&composer, cx);
        return;
    }
    // The reply's draft is made off the UI thread: fill it once it exists.
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    cx.observe(&composer, move |_, composer, cx| {
        if !done.get() && composer.read(cx).is_ready() {
            done.set(true);
            fill(&composer, cx);
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nudge_template_is_short_and_names_the_person() {
        let text = nudge_template("Priya Shah", 4);
        assert!(text.starts_with("Hi Priya,"), "{text}");
        assert!(text.contains("4 days ago"), "{text}");
        assert!(nudge_template("ops@example.com", 1).starts_with("Hi,"));
        assert!(nudge_instructions("Priya Shah", 3).contains("Priya"));
    }
}
