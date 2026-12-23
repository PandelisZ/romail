//! The AI side panel (`cmd-j`). Owner: AI agent.
//!
//! Everything goes through the `rumomail_core::ai::AiEngine` trait held by
//! `AppState` (a canned engine in demo mode and tests, Roder once the
//! integration wires `rumomail-ai`), one streaming request per feature:
//!
//! * **Summary** (`cmd-shift-s`): streams into a card ([`summary`]) that the
//!   panel shows at its top and the reader can mount above the conversation.
//! * **Draft reply** (`cmd-shift-r`): opens the composer and streams the
//!   reply into its body with keep / again / discard ([`compose`]). Text in
//!   the panel's field is passed along as instructions.
//! * **Ask**: free-form questions about the open thread; follow-ups carry
//!   the earlier questions and answers of that thread.
//! * **Triage**: suggestions for the conversations the list is showing,
//!   one request per thread. `up`/`down` move through them, `enter` applies
//!   the selected suggestion (with an undo toast), `shift-enter` opens the
//!   thread. Nothing is ever applied without that key.
//! * **Unavailable**: when Roder is not installed, not signed in, or turned
//!   off, the panel says which, what to do, and offers to check again.
//!
//! `escape` (or Stop) cancels whatever is running. Natural-language search
//! lives in the search bar (`ui::search`).
//!
//! **Security:** mail text is untrusted. It reaches the engine only as data
//! inside an `AiThread` ([`context`], which also strips one-time codes when
//! a scanner is installed); delimiting it in the prompt and running Roder
//! without tools is the engine's job. Model output is shown as plain text
//! or put into an editable draft; it is never executed, sent or applied on
//! its own.
//!
//! Entry points: [`AiPanel::new`], [`AiPanel::run`], [`AiCommand`],
//! [`summary::SummaryBanner`], [`compose::AiComposer`], [`ai_status`],
//! [`context::set_code_guard`].

pub mod compose;
pub mod context;
pub mod handoff;
pub mod markdown;
pub mod run;
pub mod stream;
pub mod summary;

pub use run::AiRunState;

use crate::keymap::{
    AiCancel, Cancel, ConnectAssistant, OpenSelected, SelectNext, SelectPrev, context as kctx,
    display_keys,
};
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::{self, Accessible as _};
use crate::ui::command_palette::open_thread;
use crate::ui::components::motion;
use crate::ui::components::scroll::scroll_by;
use crate::ui::components::{
    Badge, BadgeTone, Button, Chip, Icon, IconButton, IconName, KeyHint, ScrollArea,
};
use crate::ui::help::local;
use crate::ui::shell::Shell;
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use compose::{AiComposer, AssistChanged, AssistPhase};
use context::ai_thread;
use gpui::{
    AnyElement, AnyWindowHandle, App, Context, Entity, FocusHandle, Focusable, FontWeight, Global,
    ScrollHandle, StyledText, Subscription, Task, Window, div, prelude::*, px,
};
use rumomail_core::ai::{
    AiEvent, AiOutput, AiRequest, AiStatus, AiTask, TriageAction, TriagePriority, TriageSuggestion,
};
use rumomail_core::mutation::{LabelDelta, MailAction};
use rumomail_core::query::PageRequest;
use rumomail_core::{LabelId, ThreadKey, ThreadSummary};
use run::RunHandle;
use summary::{Summaries, SummaryBanner};

/// How many conversations of the visible list one triage run covers.
pub const TRIAGE_COUNT: u32 = 8;

/// What to ask the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiCommand {
    /// Summarize the open thread.
    Summarize,
    /// Draft a reply to the open thread in the composer.
    DraftReply,
    /// Suggest what to do with the conversations in the list.
    Triage,
    /// Answer a question about the open thread.
    Ask(String),
}

impl AiCommand {
    pub fn title(&self) -> String {
        match self {
            AiCommand::Summarize => "Summary".to_owned(),
            AiCommand::DraftReply => "Suggested reply".to_owned(),
            AiCommand::Triage => "Triage".to_owned(),
            AiCommand::Ask(question) => question.clone(),
        }
    }
}

/// A status found by "Check again", newer than the one probed at start-up.
struct StatusOverride(AiStatus);
impl Global for StatusOverride {}

/// Whether the assistant can be used: the latest re-check if there was one,
/// else what the mailbox probed at start-up (`None` while that is running).
pub fn ai_status(cx: &App) -> Option<AiStatus> {
    if let Some(found) = cx.try_global::<StatusOverride>() {
        return Some(found.0.clone());
    }
    AppState::mailbox(cx).read(cx).ai_status().cloned()
}

/// Why the assistant cannot be used, as a headline and what to do about it.
pub fn unavailable_reason(status: &AiStatus) -> Option<(&'static str, String)> {
    match status {
        AiStatus::Available { .. } => None,
        AiStatus::Disabled => Some((
            "The assistant is turned off",
            format!("Turn it on in Settings ({}).", display_keys("cmd-,")),
        )),
        AiStatus::Unavailable { message } => {
            let lower = message.to_lowercase();
            let claude = lower.contains("claude");
            let headline =
                if lower.contains("sign") || lower.contains("auth") || lower.contains("log in") {
                    if claude {
                        "Claude Code is not signed in"
                    } else {
                        "Roder is not signed in"
                    }
                } else if lower.contains("install")
                    || lower.contains("not found")
                    || lower.contains("path")
                {
                    if claude {
                        "Claude Code is not installed"
                    } else {
                        "Roder is not installed"
                    }
                } else {
                    "The assistant is unavailable"
                };
            Some((headline, message.clone()))
        }
    }
}

/// One question and its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exchange {
    pub question: String,
    /// Streamed so far, then the final text.
    pub answer: String,
    pub state: AiRunState,
}

/// Where one conversation is in a triage run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriageItemState {
    Waiting,
    Running,
    Suggested(TriageSuggestion),
    /// The user applied the suggestion; what was done.
    Applied(&'static str),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriageItem {
    pub summary: ThreadSummary,
    pub state: TriageItemState,
}

pub fn priority_label(priority: TriagePriority) -> &'static str {
    match priority {
        TriagePriority::High => "High",
        TriagePriority::Normal => "Normal",
        TriagePriority::Low => "Low",
    }
}

/// The verb on the suggestion, and what applying it is called afterwards.
pub fn action_labels(action: TriageAction) -> (&'static str, &'static str) {
    match action {
        TriageAction::Reply => ("Reply", "Opened"),
        TriageAction::Archive => ("Archive", "Archived"),
        TriageAction::ReadLater => ("Star for later", "Starred"),
        TriageAction::Trash => ("Move to Trash", "Moved to Trash"),
        TriageAction::None => ("Nothing to do", "Left as it is"),
    }
}

/// Which request `state()` / `output()` describe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LastRun {
    None,
    Summary,
    Ask,
    Triage,
    Draft,
}

pub struct AiPanel {
    focus_handle: FocusHandle,
    window: AnyWindowHandle,
    mailbox: Entity<Mailbox>,
    input: Entity<TextInput>,
    scroll: ScrollHandle,
    summaries: Entity<Summaries>,
    banner: Entity<SummaryBanner>,

    last: LastRun,
    /// Mirrors of the most recent request, for `state()` / `output()`.
    state: AiRunState,
    output: String,
    /// A one-line message that is not tied to a request ("open a thread").
    notice: Option<String>,

    summary_thread: Option<ThreadKey>,

    conversation_thread: Option<ThreadKey>,
    conversation: Vec<Exchange>,
    /// How far each answer has flowed onto the screen ([`stream`]).
    reveals: Vec<stream::StreamReveal>,
    /// When the current "Thinking…" shimmer started.
    thinking_since: Option<std::time::Instant>,
    ask: Option<RunHandle>,

    triage: Vec<TriageItem>,
    triage_state: AiRunState,
    triage_selected: usize,
    triage_run: Option<RunHandle>,
    triage_load: Task<()>,

    draft: Option<Entity<AiComposer>>,
    draft_subscription: Option<Subscription>,

    checking: bool,
    /// The running sign-in; cancelled when the panel goes away.
    sign_in: Option<SignIn>,
    _subscriptions: Vec<Subscription>,
}

/// Cancels Roder's sign-in when dropped, so it stops listening for the browser.
struct SignIn(rumomail_core::CancelToken);

impl Drop for SignIn {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Whether the panel can do what `status` asks for: sign Roder in to the
/// provider that needs nothing but the browser.
fn can_sign_in(status: &AiStatus) -> bool {
    matches!(status, AiStatus::Unavailable { message }
        if message.contains(&format!("auth login {}`", rumomail_ai::SIGN_IN_PROVIDER)))
}

impl Focusable for AiPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl AiPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        local::ensure_bound(cx);
        let mailbox = AppState::mailbox(cx);
        let summaries = Summaries::global(cx);
        let banner = cx.new(SummaryBanner::new);
        let input = cx.new(|cx| {
            TextInput::single_line(window, cx).placeholder("Ask about this conversation…")
        });
        let subscriptions = vec![
            cx.observe(&mailbox, |_, _, cx| cx.notify()),
            cx.subscribe(&mailbox, |this, _, event: &MailboxEvent, cx| {
                if matches!(event, MailboxEvent::OpenThreadChanged) {
                    this.notice = None;
                    cx.notify();
                }
            }),
            cx.observe(&summaries, |this, _, cx| {
                this.mirror_summary(cx);
                cx.notify();
            }),
            cx.subscribe_in(&input, window, Self::on_input_event),
        ];
        Self {
            focus_handle: cx.focus_handle(),
            window: window.window_handle(),
            mailbox,
            input,
            scroll: ScrollHandle::new(),
            summaries,
            banner,
            last: LastRun::None,
            state: AiRunState::Idle,
            output: String::new(),
            notice: None,
            summary_thread: None,
            conversation_thread: None,
            conversation: Vec::new(),
            reveals: Vec::new(),
            thinking_since: None,
            ask: None,
            triage: Vec::new(),
            triage_state: AiRunState::Idle,
            triage_selected: 0,
            triage_run: None,
            triage_load: Task::ready(()),
            draft: None,
            draft_subscription: None,
            checking: false,
            sign_in: None,
            _subscriptions: subscriptions,
        }
    }

    // ---- reading ----

    /// State of the most recent request.
    pub fn state(&self) -> &AiRunState {
        &self.state
    }

    /// Text of the most recent request (streamed deltas, then the result).
    pub fn output(&self) -> &str {
        &self.output
    }

    pub fn conversation(&self) -> &[Exchange] {
        &self.conversation
    }

    pub fn triage_items(&self) -> &[TriageItem] {
        &self.triage
    }

    pub fn triage_selected(&self) -> usize {
        self.triage_selected
    }

    /// The composer the last "draft reply" opened, while it is open.
    pub fn draft(&self) -> Option<&Entity<AiComposer>> {
        self.draft.as_ref()
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn input(&self) -> &Entity<TextInput> {
        &self.input
    }

    /// The thread requests are about: the open one, else the cursor row.
    fn target_thread(&self, cx: &App) -> Option<ThreadKey> {
        let mailbox = self.mailbox.read(cx);
        mailbox.open_thread().or(mailbox.cursor()).cloned()
    }

    fn is_busy(&self, cx: &App) -> bool {
        self.ask.is_some() || self.triage_state.is_running() || self.summaries.read(cx).is_running()
    }

    /// `Some(message)` when the engine cannot be used right now.
    fn blocked(&self, cx: &App) -> Option<String> {
        let status = ai_status(cx)?;
        unavailable_reason(&status).map(|(headline, detail)| format!("{headline}. {detail}"))
    }

    fn fail(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.state = AiRunState::Failed(message.clone());
        self.output.clear();
        self.notice = Some(message);
        cx.notify();
    }

    // ---- commands ----

    /// Start a request, replacing a running one of the same kind.
    pub fn run(&mut self, command: AiCommand, cx: &mut Context<Self>) {
        self.notice = None;
        if let Some(message) = self.blocked(cx) {
            self.last = LastRun::None;
            self.fail(message, cx);
            return;
        }
        match command {
            AiCommand::Summarize => self.summarize(cx),
            AiCommand::DraftReply => self.draft_reply(cx),
            AiCommand::Triage => self.start_triage(cx),
            AiCommand::Ask(question) => self.ask(question, cx),
        }
    }

    fn summarize(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.target_thread(cx) else {
            self.last = LastRun::None;
            self.fail("Open a conversation first.", cx);
            return;
        };
        self.last = LastRun::Summary;
        self.summary_thread = Some(key.clone());
        self.state = AiRunState::Running;
        self.output.clear();
        self.summaries
            .update(cx, |summaries, cx| summaries.summarize(key, cx));
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        cx.notify();
    }

    fn mirror_summary(&mut self, cx: &App) {
        if self.last != LastRun::Summary {
            return;
        }
        let entry = self
            .summary_thread
            .as_ref()
            .and_then(|key| self.summaries.read(cx).get(key).cloned());
        match entry {
            Some(entry) => {
                self.state = entry.state;
                self.output = entry.text;
            }
            None => {
                self.state = AiRunState::Idle;
                self.output.clear();
            }
        }
    }

    fn draft_reply(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.target_thread(cx) else {
            self.last = LastRun::None;
            self.fail("Open a conversation first.", cx);
            return;
        };
        // Whatever is typed in the field guides the reply.
        let instructions = {
            let typed = self.input.read(cx).text().trim().to_owned();
            (!typed.is_empty()).then_some(typed)
        };
        if instructions.is_some() {
            self.input.update(cx, |input, cx| input.clear(cx));
        }
        self.last = LastRun::Draft;
        self.state = AiRunState::Running;
        self.output.clear();
        let window = self.window;
        let this = cx.weak_entity();
        // The shell may be in the middle of dispatching the action that got
        // us here; open its overlay once that has finished.
        cx.defer(move |cx| {
            let opened = window.update(cx, |_, window, cx| {
                let Some(Some(shell)) = window.root::<Shell>() else {
                    return None;
                };
                Some(shell.update(cx, |shell, cx| {
                    compose::open_reply(shell, key, instructions, window, cx)
                }))
            });
            this.update(cx, |this, cx| match opened {
                Ok(Some(view)) => this.follow_draft(view, cx),
                _ => this.fail("The composer could not be opened here.", cx),
            })
            .ok();
        });
        cx.notify();
    }

    fn follow_draft(&mut self, view: Entity<AiComposer>, cx: &mut Context<Self>) {
        self.draft_subscription = Some(cx.subscribe(&view, |this, view, _: &AssistChanged, cx| {
            this.mirror_draft(&view, cx);
        }));
        self.mirror_draft(&view, cx);
        self.draft = Some(view);
    }

    fn mirror_draft(&mut self, view: &Entity<AiComposer>, cx: &mut Context<Self>) {
        if self.last == LastRun::Draft {
            let composer = view.read(cx);
            self.state = match composer.phase() {
                AssistPhase::Review => AiRunState::Done,
                AssistPhase::WaitingForDraft | AssistPhase::Streaming => AiRunState::Running,
                AssistPhase::Idle | AssistPhase::StyleMenu => composer.state().clone(),
            };
            if let Some(text) = composer.suggestion_text(cx) {
                self.output = text;
            }
        }
        cx.notify();
    }

    fn ask(&mut self, question: String, cx: &mut Context<Self>) {
        let question = question.trim().to_owned();
        if question.is_empty() {
            return;
        }
        let Some(key) = self.target_thread(cx) else {
            self.last = LastRun::None;
            self.fail("Open a conversation first.", cx);
            return;
        };
        if let Some(run) = self.ask.take() {
            run.cancel();
            if let Some(last) = self.conversation.last_mut()
                && last.state.is_running()
            {
                last.state = AiRunState::Cancelled;
            }
        }
        if self.conversation_thread.as_ref() != Some(&key) {
            // A different thread is a different conversation.
            self.conversation.clear();
            self.reveals.clear();
            self.conversation_thread = Some(key.clone());
        }
        let history: Vec<(String, String)> = self
            .conversation
            .iter()
            .filter(|exchange| exchange.state == AiRunState::Done)
            .map(|exchange| (exchange.question.clone(), exchange.answer.clone()))
            .collect();
        self.conversation.push(Exchange {
            question: question.clone(),
            answer: String::new(),
            state: AiRunState::Running,
        });
        self.last = LastRun::Ask;
        self.state = AiRunState::Running;
        self.output.clear();
        let (service, ai) = {
            let mailbox = self.mailbox.read(cx);
            (mailbox.service(), mailbox.ai())
        };
        let guard = context::code_guard(cx);
        let profile = crate::ui::learn::profile(cx);
        self.ask = Some(run::start(
            cx,
            ai,
            move || {
                let detail = service.load_thread(&key)?;
                let thread = ai_thread(service.as_ref(), &detail, guard.as_ref());
                Ok(AiRequest::new(AiTask::Ask {
                    thread,
                    question,
                    history,
                })
                .with_profile(profile))
            },
            Self::on_ask_event,
        ));
        scroll_by(&self.scroll, px(1.0e6));
        cx.notify();
    }

    fn on_ask_event(&mut self, event: AiEvent, cx: &mut Context<Self>) {
        let Some(exchange) = self.conversation.last_mut() else {
            return;
        };
        match &event {
            AiEvent::Started => {}
            AiEvent::Delta { text } => exchange.answer.push_str(text),
            AiEvent::Done { output } => {
                exchange.answer = match output {
                    AiOutput::Text { text } => text.clone(),
                    AiOutput::Draft { body, .. } => body.clone(),
                    _ => std::mem::take(&mut exchange.answer),
                };
            }
            AiEvent::Failed { .. } | AiEvent::Cancelled => {}
        }
        if let Some(state) = AiRunState::after(&event) {
            exchange.state = state;
            self.ask = None;
        }
        if self.last == LastRun::Ask {
            self.state = exchange.state.clone();
            self.output = exchange.answer.clone();
        }
        // Keep the newest text in view while it streams (the frames of
        // the reveal follow it from here), unless the reader scrolled up.
        if self.follow_stream() {
            scroll_by(&self.scroll, px(1.0e6));
        }
        cx.notify();
    }

    // ---- triage ----

    fn start_triage(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = self.triage_run.take() {
            run.cancel();
        }
        self.last = LastRun::Triage;
        self.state = AiRunState::Running;
        self.output.clear();
        self.triage.clear();
        self.triage_selected = 0;
        self.triage_state = AiRunState::Running;
        let (store, query) = {
            let mailbox = self.mailbox.read(cx);
            (mailbox.store(), mailbox.query().clone())
        };
        self.triage_load = cx.spawn(async move |this, cx| {
            let page = cx
                .background_spawn(async move {
                    store.list_threads(&query, &PageRequest::top(TRIAGE_COUNT))
                })
                .await;
            this.update(cx, |this, cx| match page {
                Ok(page) if !page.threads.is_empty() => {
                    this.triage = page
                        .threads
                        .into_iter()
                        .map(|summary| TriageItem {
                            summary,
                            state: TriageItemState::Waiting,
                        })
                        .collect();
                    this.triage_next(cx);
                }
                Ok(_) => {
                    this.triage_state = AiRunState::Idle;
                    this.fail("There are no conversations in this view to triage.", cx);
                }
                Err(error) => {
                    this.triage_state = AiRunState::Failed(error.to_string());
                    this.fail(error.to_string(), cx);
                }
            })
            .ok();
        });
        cx.notify();
    }

    /// Start the request for the next conversation still waiting.
    fn triage_next(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self
            .triage
            .iter()
            .position(|item| item.state == TriageItemState::Waiting)
        else {
            self.triage_run = None;
            self.triage_state = AiRunState::Done;
            self.mirror_triage();
            cx.notify();
            return;
        };
        self.triage[index].state = TriageItemState::Running;
        let key = self.triage[index].summary.key.clone();
        let (store, service, ai, labels) = {
            let mailbox = self.mailbox.read(cx);
            let labels: Vec<String> = mailbox
                .labels(key.account_id)
                .iter()
                // A12: reserved labels are not suggestions.
                .filter(|label| rumomail_core::labels::is_user_label(label))
                .map(|label| label.name.clone())
                .collect();
            (mailbox.store(), mailbox.service(), mailbox.ai(), labels)
        };
        let guard = context::code_guard(cx);
        let profile = crate::ui::learn::profile(cx);
        self.triage_run = Some(run::start(
            cx,
            ai,
            move || {
                // Cached mail only: triage must not start downloads.
                let detail = store
                    .get_thread(&key)?
                    .ok_or_else(|| rumomail_core::Error::not_found("the thread is not cached"))?;
                let thread = ai_thread(service.as_ref(), &detail, guard.as_ref());
                Ok(AiRequest::new(AiTask::Triage { thread, labels }).with_profile(profile))
            },
            move |this: &mut Self, event, cx| this.on_triage_event(index, event, cx),
        ));
        self.mirror_triage();
        cx.notify();
    }

    fn on_triage_event(&mut self, index: usize, event: AiEvent, cx: &mut Context<Self>) {
        let Some(item) = self.triage.get_mut(index) else {
            return;
        };
        match event {
            AiEvent::Started | AiEvent::Delta { .. } => return,
            AiEvent::Done {
                output: AiOutput::Triage { suggestion },
            } => item.state = TriageItemState::Suggested(suggestion),
            AiEvent::Done { .. } => {
                item.state = TriageItemState::Failed("No suggestion came back.".to_owned());
            }
            AiEvent::Failed { message } => item.state = TriageItemState::Failed(message),
            AiEvent::Cancelled => {
                item.state = TriageItemState::Waiting;
                self.triage_run = None;
                self.triage_state = AiRunState::Cancelled;
                self.mirror_triage();
                cx.notify();
                return;
            }
        }
        self.triage_next(cx);
    }

    fn mirror_triage(&mut self) {
        if self.last != LastRun::Triage {
            return;
        }
        self.state = self.triage_state.clone();
        self.output = self
            .triage
            .iter()
            .filter_map(|item| match &item.state {
                TriageItemState::Suggested(suggestion) => Some(format!(
                    "{}: {} ({})",
                    item.summary.subject,
                    action_labels(suggestion.action).0,
                    priority_label(suggestion.priority)
                )),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
    }

    fn move_triage_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.triage.is_empty() {
            return;
        }
        let count = self.triage.len() as isize;
        self.triage_selected = (self.triage_selected as isize + delta).rem_euclid(count) as usize;
        cx.notify();
    }

    /// Do what the selected suggestion says. Only ever called from a key or
    /// a click.
    pub fn apply_selected_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.triage.get(self.triage_selected) else {
            return;
        };
        let TriageItemState::Suggested(suggestion) = item.state.clone() else {
            return;
        };
        let key = item.summary.key.clone();
        // Suggested labels are names offered in the request; resolve them
        // against the account again and ignore anything that is not there.
        let label_ids: Vec<LabelId> = {
            let mailbox = self.mailbox.read(cx);
            suggestion
                .labels
                .iter()
                .filter_map(|name| {
                    mailbox
                        .labels(key.account_id)
                        .iter()
                        .find(|label| {
                            rumomail_core::labels::is_user_label(label)
                                && label.name.eq_ignore_ascii_case(name)
                        })
                        .map(|label| label.id.clone())
                })
                .collect()
        };
        let threads = vec![key.clone()];
        let action = match suggestion.action {
            TriageAction::Archive => Some(MailAction::Archive {
                threads: threads.clone(),
            }),
            TriageAction::Trash => Some(MailAction::Trash {
                threads: threads.clone(),
            }),
            TriageAction::ReadLater => Some(MailAction::SetStarred {
                threads: threads.clone(),
                starred: true,
            }),
            TriageAction::Reply | TriageAction::None => None,
        };
        self.mailbox.update(cx, |mailbox, cx| {
            if !label_ids.is_empty() {
                mailbox.dispatch(
                    MailAction::ModifyLabels {
                        threads: threads.clone(),
                        delta: LabelDelta {
                            add: label_ids,
                            remove: Vec::new(),
                        },
                    },
                    cx,
                );
            }
            if let Some(action) = action {
                mailbox.dispatch(action, cx);
            }
        });
        if suggestion.action == TriageAction::Reply {
            open_thread(&self.mailbox, key, window, cx);
        }
        self.triage[self.triage_selected].state =
            TriageItemState::Applied(action_labels(suggestion.action).1);
        // On to the next suggestion that is still open.
        if let Some(next) = (self.triage_selected + 1..self.triage.len())
            .find(|ix| matches!(self.triage[*ix].state, TriageItemState::Suggested(_)))
        {
            self.triage_selected = next;
        }
        self.mirror_triage();
        cx.notify();
    }

    fn open_selected_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = self.triage.get(self.triage_selected) {
            open_thread(&self.mailbox, item.summary.key.clone(), window, cx);
        }
    }

    // ---- stop, status ----

    /// Stop whatever is running. Returns whether anything was.
    pub fn stop(&mut self, cx: &mut Context<Self>) -> bool {
        let mut stopped = false;
        if let Some(run) = self.ask.take() {
            run.cancel();
            if let Some(last) = self.conversation.last_mut()
                && last.state.is_running()
            {
                last.state = AiRunState::Cancelled;
            }
            stopped = true;
        }
        if self.triage_state.is_running() {
            if let Some(run) = self.triage_run.take() {
                run.cancel();
            }
            self.triage_load = Task::ready(());
            for item in &mut self.triage {
                if item.state == TriageItemState::Running {
                    item.state = TriageItemState::Waiting;
                }
            }
            self.triage_state = AiRunState::Cancelled;
            stopped = true;
        }
        if self
            .summaries
            .update(cx, |summaries, cx| summaries.stop(cx))
        {
            stopped = true;
        }
        if stopped && self.state.is_running() && self.last != LastRun::Draft {
            self.state = AiRunState::Cancelled;
        }
        cx.notify();
        stopped
    }

    fn on_cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if !self.stop(cx) {
            // Nothing to stop: let the shell handle escape (leave the panel).
            cx.propagate();
        }
    }

    /// Probe the engine again (after installing or signing in).
    pub fn check_again(&mut self, cx: &mut Context<Self>) {
        if self.checking {
            return;
        }
        self.checking = true;
        let ai = AppState::ai(cx);
        cx.spawn(async move |this, cx| {
            let status = cx.background_spawn(async move { ai.status() }).await;
            this.update(cx, |this, cx| {
                this.checking = false;
                if matches!(status, AiStatus::Available { .. }) {
                    this.notice = None;
                    if matches!(this.state, AiRunState::Failed(_)) {
                        this.state = AiRunState::Idle;
                    }
                }
                cx.set_global(StatusOverride(status));
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Sign Roder in through the browser, then check again. A second call
    /// cancels.
    pub fn sign_in(&mut self, cx: &mut Context<Self>) {
        if self.sign_in.take().is_some() {
            cx.notify();
            return;
        }
        let config = AppState::get(cx).config.clone();
        if config.demo {
            return;
        }
        let cancel = rumomail_core::CancelToken::new();
        self.sign_in = Some(SignIn(cancel.clone()));
        self.notice = None;
        cx.spawn(async move |this, cx| {
            let token = cancel.clone();
            let result = cx
                .background_spawn(
                    async move { rumomail_ai::RoderEngine::sign_in(&config.ai, &token) },
                )
                .await;
            this.update(cx, |this, cx| {
                // Cancelled here, and perhaps started again since.
                if cancel.is_cancelled() {
                    return;
                }
                this.sign_in = None;
                match result {
                    Ok(()) => this.check_again(cx),
                    Err(reason) => {
                        this.state = AiRunState::Failed(format!("Could not sign in: {reason}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn on_input_event(
        &mut self,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(event, TextInputEvent::Submitted) {
            return;
        }
        let question = input.read(cx).text().trim().to_owned();
        if !question.is_empty() {
            input.update(cx, |input, cx| input.clear(cx));
            self.run(AiCommand::Ask(question), cx);
        } else if self.blocked(cx).is_some() {
            self.check_again(cx);
        } else {
            // An empty field: enter applies the selected suggestion.
            self.apply_selected_suggestion(window, cx);
        }
    }

    // ---- rendering ----

    fn render_unavailable(&self, status: &AiStatus, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = Theme::get(cx).clone();
        let (headline, detail) = unavailable_reason(status)?;
        let help = match status {
            AiStatus::Unavailable { .. } => {
                Some("Use your Claude or ChatGPT account, or an API key. Mail works without it.")
            }
            _ => None,
        };
        Some(
            div()
                .a11y(
                    "ai-unavailable",
                    gpui::Role::Note,
                    format!("{headline}. {detail}"),
                )
                .flex()
                .flex_col()
                .gap(space::S2)
                .p(space::S3)
                .rounded(radius::LG)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .child(
                            Icon::new(IconName::Warning)
                                .size(px(15.))
                                .color(theme.warning),
                        )
                        .child(
                            div()
                                .text_size(text::BASE)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(headline),
                        ),
                )
                .child(
                    div()
                        .text_size(text::SM)
                        .line_height(px(18.))
                        .text_color(theme.text_muted)
                        .child(detail),
                )
                .when_some(help, |el, help| {
                    el.child(
                        div()
                            .text_size(text::SM)
                            .line_height(px(18.))
                            .text_color(theme.text_faint)
                            .child(help),
                    )
                })
                .child(
                    div()
                        .flex()
                        .gap(space::S2)
                        .when(can_sign_in(status), |el| {
                            el.child(
                                Button::new(
                                    "ai-sign-in",
                                    if self.sign_in.is_some() {
                                        "Cancel sign-in"
                                    } else {
                                        "Sign in with ChatGPT"
                                    },
                                )
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| this.sign_in(cx))),
                            )
                        })
                        .child(
                            Button::new("ai-connect", "Choose your AI…")
                                .small()
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(ConnectAssistant), cx);
                                }),
                        )
                        .child(
                            Button::new(
                                "ai-check-again",
                                if self.checking {
                                    "Checking…"
                                } else {
                                    "Check again"
                                },
                            )
                            .small()
                            .disabled(self.checking)
                            .key(display_keys("enter"))
                            .on_click(cx.listener(|this, _, _, cx| this.check_again(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_conversation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = Theme::get(cx).clone();
        let prefs = motion::prefs(cx);
        let now = motion::now(cx);
        // Answers already there when the panel first shows them are not
        // replayed; new ones flow in.
        while self.reveals.len() < self.conversation.len() {
            let index = self.reveals.len();
            let exchange = &self.conversation[index];
            self.reveals.push(if exchange.state.is_running() {
                stream::StreamReveal::new()
            } else {
                stream::StreamReveal::settled(exchange.answer.chars().count())
            });
        }
        self.reveals.truncate(self.conversation.len());
        let thinking = self
            .conversation
            .iter()
            .any(|exchange| exchange.state.is_running() && exchange.answer.is_empty());
        if thinking {
            self.thinking_since.get_or_insert(now);
        } else {
            self.thinking_since = None;
        }
        let thinking_since = self.thinking_since.unwrap_or(now);
        let mut animating = thinking && !prefs.reduce_motion;
        let mut elements = Vec::with_capacity(self.conversation.len());
        for (turn, exchange) in self.conversation.iter().enumerate() {
            let running = exchange.state.is_running();
            let frame =
                self.reveals[turn].step(exchange.answer.chars().count(), running, now, prefs);
            animating |= frame.animating;
            let (note, color) = match &exchange.state {
                AiRunState::Cancelled => (Some("Stopped.".to_owned()), theme.text_faint),
                AiRunState::Failed(message) => (Some(message.clone()), theme.danger),
                _ => (None, theme.text_faint),
            };
            let thinking_line = (running && exchange.answer.is_empty()).then(|| {
                let label = "Thinking…";
                let highlights = if prefs.reduce_motion {
                    Vec::new()
                } else {
                    stream::shimmer(label, now, thinking_since, theme.text_faint, theme.text)
                };
                div()
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .a11y_text(("ai-note", turn), label)
                    .child(StyledText::new(label).with_highlights(highlights))
            });
            // The card grows in softly as its first words arrive.
            let card_opacity = if exchange.answer.is_empty() || frame.chars >= 12 {
                1.
            } else {
                0.55 + 0.45 * (frame.chars as f32 / 12.)
            };
            elements.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(space::S1_5)
                    .child(
                        div()
                            .text_size(text::SM)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted)
                            .child(a11y::text(("ai-question", turn), exchange.question.clone())),
                    )
                    .when(!exchange.answer.is_empty(), |el| {
                        el.child(
                            div()
                                // The answer as one piece of text (it is
                                // drawn line by line from its Markdown).
                                .a11y_text(("ai-answer", turn), exchange.answer.clone())
                                .p(space::S3)
                                .rounded(radius::LG)
                                .border_1()
                                .border_color(if running {
                                    theme.accent.alpha(0.28)
                                } else {
                                    theme.border
                                })
                                .bg(theme.background)
                                .opacity(card_opacity)
                                .text_size(text::BASE)
                                .line_height(px(20.))
                                .text_color(theme.text)
                                .child(markdown::render_stream(&exchange.answer, Some(frame), cx)),
                        )
                    })
                    .children(thinking_line)
                    .when_some(note, |el, note| {
                        el.child(
                            div()
                                .text_size(text::SM)
                                .text_color(color)
                                .child(a11y::text(("ai-note", turn), note)),
                        )
                    })
                    .into_any_element(),
            );
        }
        if animating {
            // Follow the text as it flows, unless the reader scrolled up.
            if self.follow_stream() {
                scroll_by(&self.scroll, px(1.0e6));
            }
            window.request_animation_frame();
        }
        elements
    }

    /// The conversation is scrolled to (or within a line of) its end.
    fn follow_stream(&self) -> bool {
        let max = self.scroll.max_offset().y;
        -self.scroll.offset().y >= max - px(28.)
    }

    fn render_triage(&self, focused: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.triage.is_empty() {
            return None;
        }
        let theme = Theme::get(cx).clone();

        let rows = self.triage.iter().enumerate().map(|(index, item)| {
            let selected = index == self.triage_selected;
            let subject = if item.summary.subject.trim().is_empty() {
                "(no subject)".to_owned()
            } else {
                item.summary.subject.clone()
            };
            let detail: AnyElement = match &item.state {
                TriageItemState::Waiting => div()
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .child("Waiting…")
                    .into_any_element(),
                TriageItemState::Running => div()
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .child("Reading…")
                    .into_any_element(),
                TriageItemState::Failed(message) => div()
                    .text_size(text::SM)
                    .text_color(theme.danger)
                    .child(message.clone())
                    .into_any_element(),
                TriageItemState::Applied(done) => div()
                    .flex()
                    .items_center()
                    .gap(space::S1)
                    .text_size(text::SM)
                    .text_color(theme.success)
                    .child(
                        Icon::new(IconName::Check)
                            .size(px(12.))
                            .color(theme.success),
                    )
                    .child(*done)
                    .into_any_element(),
                TriageItemState::Suggested(suggestion) => div()
                    .flex()
                    .flex_col()
                    .gap(space::S1)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(space::S1_5)
                            .child(Badge::new(priority_label(suggestion.priority)).tone(
                                match suggestion.priority {
                                    TriagePriority::High => BadgeTone::Accent,
                                    _ => BadgeTone::default(),
                                },
                            ))
                            .child(
                                div()
                                    .text_size(text::SM)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(action_labels(suggestion.action).0),
                            )
                            .children(
                                suggestion
                                    .labels
                                    .iter()
                                    .map(|label| Chip::new(label.clone())),
                            ),
                    )
                    .child(
                        div()
                            .text_size(text::SM)
                            .line_height(px(17.))
                            .text_color(theme.text_muted)
                            .child(suggestion.reason.clone()),
                    )
                    .into_any_element(),
            };
            let spoken = format!(
                "{subject}: {}",
                match &item.state {
                    TriageItemState::Waiting => "waiting".to_owned(),
                    TriageItemState::Running => "reading".to_owned(),
                    TriageItemState::Failed(message) => message.clone(),
                    TriageItemState::Applied(done) => (*done).to_owned(),
                    TriageItemState::Suggested(suggestion) => format!(
                        "{} priority, suggestion: {}{}. {}",
                        priority_label(suggestion.priority),
                        action_labels(suggestion.action).0,
                        if suggestion.labels.is_empty() {
                            String::new()
                        } else {
                            format!(", labels {}", suggestion.labels.join(", "))
                        },
                        suggestion.reason
                    ),
                }
            );
            div()
                .a11y(("triage-item", index), gpui::Role::ListBoxOption, spoken)
                .aria_selected(selected)
                .when(selected, |el| el.aria_active_descendant())
                .flex()
                .flex_col()
                .gap(space::S1)
                .p(space::S2)
                .rounded(radius::MD)
                .when(selected, |el| {
                    el.bg(if focused {
                        theme.selection
                    } else {
                        theme.selection_inactive
                    })
                })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.triage_selected = index;
                    cx.notify();
                }))
                .child(
                    div()
                        .truncate()
                        .text_size(text::BASE)
                        .text_color(theme.text)
                        .child(subject),
                )
                .child(detail)
        });
        let heading = match &self.triage_state {
            AiRunState::Running => "Triage: working through the list…".to_owned(),
            AiRunState::Cancelled => "Triage: stopped".to_owned(),
            _ => "Triage suggestions".to_owned(),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap(space::S1)
                .child(
                    div()
                        .text_size(text::SM)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .child(heading),
                )
                .children(rows)
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(space::S2)
                        .pt(space::S1)
                        .text_size(text::XS)
                        .text_color(theme.text_faint)
                        .child(KeyHint::new("↑↓").subtle())
                        .child("move")
                        .child(KeyHint::keys("enter").subtle())
                        .child("apply")
                        .child(KeyHint::keys("shift-enter").subtle())
                        .child("open"),
                )
                .into_any_element(),
        )
    }

    fn render_draft_note(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.last != LastRun::Draft {
            return None;
        }
        let theme = Theme::get(cx).clone();
        let (message, color) = match &self.state {
            AiRunState::Running => (
                "Writing the reply in the composer…".to_owned(),
                theme.text_muted,
            ),
            AiRunState::Done => (
                "The suggested reply is in the composer: keep it, ask again, or discard it there."
                    .to_owned(),
                theme.text_muted,
            ),
            AiRunState::Failed(message) => (message.clone(), theme.danger),
            // Stopping removes the half-written text from the composer;
            // nothing the user wrote is touched.
            AiRunState::Cancelled => ("Stopped.".to_owned(), theme.text_faint),
            AiRunState::Idle => return None,
        };
        Some(
            div()
                .flex()
                .gap(space::S2)
                .p(space::S3)
                .rounded(radius::LG)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .child(Icon::new(IconName::Reply).size(px(14.)).color(theme.accent))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(text::SM)
                        .line_height(px(18.))
                        .text_color(color)
                        .child(message),
                )
                .into_any_element(),
        )
    }
}

impl Render for AiPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let status = ai_status(cx);
        let has_thread = self.target_thread(cx).is_some();
        let status_text = match &status {
            None => "Checking…".to_owned(),
            Some(AiStatus::Available { version }) => format!("Roder {version}"),
            Some(AiStatus::Disabled) => "Off".to_owned(),
            Some(AiStatus::Unavailable { .. }) => "Unavailable".to_owned(),
        };
        let unavailable = status
            .as_ref()
            .and_then(|status| self.render_unavailable(status, cx));
        let usable = unavailable.is_none();
        let busy = self.is_busy(cx);
        let conversation = self.render_conversation(window, cx);
        let focused = self.input.focus_handle(cx).is_focused(window);
        let triage = self.render_triage(focused, cx);
        let draft_note = self.render_draft_note(cx);
        let banner_visible = self.banner.read(cx).is_visible(cx);
        let nothing_yet = usable
            && conversation.is_empty()
            && triage.is_none()
            && draft_note.is_none()
            && !banner_visible;
        // Failures of the last request are shown where the request is
        // shown; this line is for the ones that have no place of their own.
        let notice = self.notice.clone().filter(|_| usable);
        let command_button = |id: &'static str,
                              label: &'static str,
                              keys: &str,
                              enabled: bool,
                              command: AiCommand| {
            let button = Button::new(id, label).small().disabled(!enabled);
            let button = if keys.is_empty() {
                button
            } else {
                button.tooltip(label, Some(&display_keys(keys)))
            };
            button.on_click(cx.listener(move |this, _, _, cx| this.run(command.clone(), cx)))
        };
        div()
            .a11y("ai-panel", gpui::Role::Complementary, "Assistant")
            .key_context(kctx::AI_PANEL)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_cancel))
            .on_action(cx.listener(|this, _: &AiCancel, _, cx| {
                this.stop(cx);
            }))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| {
                this.move_triage_selection(1, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| {
                this.move_triage_selection(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSelected, window, cx| {
                this.open_selected_thread(window, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .child(
                // The window's title bar here (see `crate::ui::chrome`).
                crate::ui::chrome::header_row("ai-header", cx)
                    .justify_between()
                    .px(space::S3)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .children(crate::ui::chrome::leading_controls(
                                crate::ui::shell::Pane::AiPanel,
                                space::S2,
                                cx,
                            ))
                            .child(Icon::new(IconName::Sparkles).color(theme.accent))
                            .child(
                                div()
                                    .text_size(text::BASE)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .a11y_heading("ai-title", 1, "Assistant")
                                    .child("Assistant"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S1)
                            .child(
                                div()
                                    .text_size(text::XS)
                                    .text_color(theme.text_faint)
                                    .child(a11y::text("ai-status", status_text)),
                            )
                            .child(
                                crate::ui::chrome::controls().child(
                                    IconButton::new("ai-close", IconName::Close)
                                        .small()
                                        .tooltip("Close assistant", Some(&display_keys("cmd-j")))
                                        .action(Box::new(crate::keymap::CloseAiPanel)),
                                ),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_wrap()
                    .gap(space::S1_5)
                    .p(space::S3)
                    .child(command_button(
                        "ai-summarize",
                        "Summarize",
                        "cmd-shift-s",
                        usable && has_thread,
                        AiCommand::Summarize,
                    ))
                    .child(command_button(
                        "ai-draft",
                        "Draft reply",
                        "cmd-shift-r",
                        usable && has_thread,
                        AiCommand::DraftReply,
                    ))
                    .child(command_button(
                        "ai-triage",
                        "Triage list",
                        "",
                        usable,
                        AiCommand::Triage,
                    ))
                    .when(busy, |el| {
                        el.child(
                            Button::new("ai-stop", "Stop")
                                .small()
                                .ghost()
                                .key(display_keys("escape"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.stop(cx);
                                })),
                        )
                    }),
            )
            .child(
                div().flex_1().min_h_0().child(
                    ScrollArea::new("ai-output", &self.scroll).child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_none()
                            .gap(space::S3)
                            .pb(space::S3)
                            .when_some(unavailable, |el, card| {
                                el.child(div().px(space::S3).child(card))
                            })
                            // The banner brings its own padding and draws
                            // nothing when the thread has no summary.
                            .child(self.banner.clone())
                            .when_some(draft_note, |el, note| {
                                el.child(div().px(space::S3).child(note))
                            })
                            .when_some(triage, |el, triage| {
                                el.child(div().px(space::S3).child(triage))
                            })
                            .when(!conversation.is_empty(), |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(space::S3)
                                        .px(space::S3)
                                        .children(conversation),
                                )
                            })
                            .when_some(notice, |el, notice| {
                                el.child(
                                    div()
                                        .px(space::S3)
                                        .text_size(text::SM)
                                        .text_color(theme.danger)
                                        .child(notice),
                                )
                            })
                            .when(nothing_yet, |el| {
                                el.child(
                                    div()
                                        .px(space::S3)
                                        .text_size(text::SM)
                                        .line_height(px(18.))
                                        .text_color(theme.text_faint)
                                        .child(if has_thread {
                                            "Summarize the conversation, draft a reply, ask a \
                                             question, or triage the list. Whatever you type \
                                             before “Draft reply” guides the reply."
                                        } else {
                                            "Open a conversation to summarize it, reply to it or \
                                             ask about it. “Triage list” works on the list as it is."
                                        }),
                                )
                            }),
                    ),
                ),
            )
            .child(
                div()
                    .flex_none()
                    .p(space::S2)
                    .border_t_1()
                    .border_color(theme.border)
                    .child(TextField::new(&self.input).icon(IconName::Sparkles)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_states_get_a_headline_and_an_instruction() {
        assert_eq!(
            unavailable_reason(&AiStatus::Available {
                version: "0.7.6".into()
            }),
            None
        );
        let (headline, detail) = unavailable_reason(&AiStatus::Disabled).unwrap();
        assert_eq!(headline, "The assistant is turned off");
        assert!(detail.contains("Settings"));

        let cases = [
            (
                "Roder is not installed. Install it from https://roder.sh",
                "Roder is not installed",
            ),
            (
                "roder was not found at /opt/roder (wrong path)",
                "Roder is not installed",
            ),
            (
                "Not signed in, run `roder auth login codex`",
                "Roder is not signed in",
            ),
            (
                "Claude Code is not signed in. Choose it again.",
                "Claude Code is not signed in",
            ),
            ("roder exited with status 3", "The assistant is unavailable"),
        ];
        for (message, expected) in cases {
            let (headline, detail) = unavailable_reason(&AiStatus::Unavailable {
                message: message.to_owned(),
            })
            .unwrap();
            assert_eq!(headline, expected, "{message}");
            assert_eq!(detail, message, "the engine's own instruction is kept");
        }
    }

    #[test]
    fn the_panel_offers_the_browser_sign_in_only_where_it_helps() {
        let status = |message: &str| AiStatus::Unavailable {
            message: message.to_owned(),
        };
        assert!(can_sign_in(&status(
            "Roder 0.7.51 is installed but not signed in. Run \
             `\"/Applications/RumoMail.app/Contents/Helpers/roder\" auth login codex` in a \
             terminal, then try again."
        )));
        assert!(!can_sign_in(&status(
            "Roder is not signed in. Run `roder auth login supergrok` in a terminal."
        )));
        assert!(!can_sign_in(&status("Roder is not installed.")));
        assert!(!can_sign_in(&AiStatus::Disabled));
    }

    #[test]
    fn every_triage_action_has_a_verb_and_a_result() {
        for action in [
            TriageAction::Reply,
            TriageAction::Archive,
            TriageAction::ReadLater,
            TriageAction::Trash,
            TriageAction::None,
        ] {
            let (verb, done) = action_labels(action);
            assert!(!verb.is_empty() && !done.is_empty());
            assert_ne!(verb, done);
        }
        assert_eq!(priority_label(TriagePriority::High), "High");
    }

    #[test]
    fn command_titles() {
        assert_eq!(AiCommand::Summarize.title(), "Summary");
        assert_eq!(AiCommand::Ask("why?".into()).title(), "why?");
    }
}
