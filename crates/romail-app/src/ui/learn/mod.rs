//! The UI side of learning: what the user does goes into the activity log,
//! the heartbeat runs on one timer, and what it learned is shown and acted
//! on (`band`: Canvas "Suggestions"; Settings › Learning).
//!
//! * [`note`] and [`note_action`] hand a small note to the recorder (a
//!   channel send; enrichment and the SQLite write happen on its thread).
//! * The source of a UI action is the keyboard when a key went down in the
//!   last [`KEYBOARD_WINDOW`], else the mouse. Agents and learned rules are
//!   recorded by the backend with their own source.
//! * [`viewing`] times how long a conversation is on screen in the reader
//!   (the "seen" event and its dwell time).
//! * [`LearnHub`] owns the heartbeat timer: one GPUI timer, sleeping until
//!   the next beat is due (`romail_learn::schedule::plan`), so an idle app
//!   does nothing. A beat runs on the background executor.
//! * "Tell Romail what you want instead": [`LearnHub::open_reply`] opens a
//!   one-line field under one suggestion (only one at a time); `enter`
//!   sends the words to `LearningStack::tell` (Roder or the parser,
//!   `romail_learn::feedback`), `escape` closes it. The outcome is one
//!   line ([`FeedbackNote`]); a revised rule is announced like an
//!   automation, with Undo and "Stop doing this".

pub mod band;

use crate::integration::learning::{LearnSnapshot, LearningStack};
use crate::ui::components::toast::{self, Toast};
use crate::ui::text_input::{TextInput, TextInputEvent};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, FocusHandle, Focusable as _, Global,
    Subscription, Task, WeakEntity, Window,
};
use romail_core::ids::ThreadKey;
use romail_core::learn::{ActivityKind, ActivityNote, ActivitySource, notes_for_action};
use romail_core::mutation::MailAction;
use romail_core::time::Timestamp;
use romail_core::unsubscribe::UnsubscribeOutcome;
use romail_learn::feedback::Undo;
use romail_learn::rules::Accepted;
use romail_learn::schedule::{self, Plan};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A UI action this soon after a key went down came from the keyboard.
pub const KEYBOARD_WINDOW: Duration = Duration::from_millis(750);
/// The longest the driver sleeps before looking at the schedule again (so a
/// changed interval or active hours take effect without a restart).
pub const MAX_WAIT: Duration = Duration::from_secs(15 * 60);
/// Shorter looks than this are not recorded as "seen".
pub const MIN_DWELL: Duration = Duration::from_millis(400);
/// A conversation left on screen longer than this counts this long.
pub const MAX_DWELL: Duration = Duration::from_secs(10 * 60);

/// What the UI side is built on.
#[derive(Clone)]
pub struct LearnDeps {
    pub stack: Arc<LearningStack>,
    /// Post the heartbeat's note (respecting notification settings and
    /// quiet hours); returns whether it was shown.
    pub notify: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// Wall-clock time (tests derive it from the test executor's clock).
    pub clock: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    /// How long after launch the driver first looks at the schedule.
    pub launch_delay: Duration,
}

struct Viewing {
    key: ThreadKey,
    since: Instant,
    at: Timestamp,
}

/// The installed learning side (absent in tests on the sample provider).
pub struct Learning {
    deps: LearnDeps,
    hub: Entity<LearnHub>,
    /// When a key last went down (executor clock).
    last_key: Option<Instant>,
    viewing: Option<Viewing>,
    _keys: gpui::Subscription,
}

impl Global for Learning {}

/// Install the learning side and start the heartbeat timer.
pub fn install(deps: LearnDeps, cx: &mut App) -> Entity<LearnHub> {
    let hub = cx.new(|cx| LearnHub::new(deps.clone(), cx));
    let keys = cx.intercept_keystrokes(|_, _, cx| {
        let now = cx.background_executor().now();
        if cx.has_global::<Learning>() {
            cx.global_mut::<Learning>().last_key = Some(now);
        }
    });
    cx.set_global(Learning {
        deps,
        hub: hub.clone(),
        last_key: None,
        viewing: None,
        _keys: keys,
    });
    hub
}

pub fn hub(cx: &App) -> Option<Entity<LearnHub>> {
    cx.try_global::<Learning>().map(|l| l.hub.clone())
}

pub fn stack(cx: &App) -> Option<Arc<LearningStack>> {
    cx.try_global::<Learning>().map(|l| l.deps.stack.clone())
}

/// How long ago a key went down.
fn since_last_key(cx: &App) -> Option<Duration> {
    let learning = cx.try_global::<Learning>()?;
    let now = cx.background_executor().now();
    learning
        .last_key
        .map(|at| now.saturating_duration_since(at))
}

/// Where a UI action that is happening now came from.
pub fn source(cx: &App) -> ActivitySource {
    match since_last_key(cx) {
        Some(quiet) if quiet <= KEYBOARD_WINDOW => ActivitySource::Keyboard,
        _ => ActivitySource::Mouse,
    }
}

/// Record a note (cheap: a channel send).
pub fn note(note: ActivityNote, cx: &App) {
    if let Some(learning) = cx.try_global::<Learning>() {
        use romail_core::learn::ActivitySink as _;
        learning.deps.stack.note(note);
    }
}

/// Record a mail action the user took.
pub fn note_action(action: &MailAction, source: ActivitySource, cx: &App) {
    if cx.try_global::<Learning>().is_none() {
        return;
    }
    for n in notes_for_action(action, source) {
        note(n, cx);
    }
}

/// The reader shows `key` (or nothing). A change ends the previous look and
/// records it as "seen" with its dwell time.
pub fn viewing(key: Option<&ThreadKey>, cx: &mut App) {
    let now = cx.background_executor().now();
    let source = source(cx);
    if !cx.has_global::<Learning>() {
        return;
    }
    let learning = cx.global_mut::<Learning>();
    if learning.viewing.as_ref().map(|v| &v.key) == key {
        return;
    }
    let ended = learning.viewing.take();
    learning.viewing = key.map(|key| Viewing {
        key: key.clone(),
        since: now,
        at: Timestamp::now(),
    });
    if let Some(ended) = ended {
        let dwell = now.saturating_duration_since(ended.since).min(MAX_DWELL);
        if dwell >= MIN_DWELL {
            let n = ActivityNote::new(ActivityKind::Seen, source, vec![ended.key])
                .value(dwell.as_millis().to_string())
                .at(ended.at);
            note(n, cx);
        }
    }
}

/// Record a search the user ran (the query is cut by the recorder).
pub fn note_search(query: &str, cx: &App) {
    if query.trim().is_empty() {
        return;
    }
    note(
        ActivityNote::new(ActivityKind::Searched, source(cx), Vec::new()).value(query.trim()),
        cx,
    );
}

/// Record a link opened from a message: the domain only.
pub fn note_link(url: &str, thread: Option<&ThreadKey>, cx: &App) {
    let Some(domain) = romail_core::learn::link_domain(url) else {
        return;
    };
    note(
        ActivityNote::new(
            ActivityKind::LinkClicked,
            source(cx),
            thread.cloned().into_iter().collect(),
        )
        .value(domain),
        cx,
    );
}

/// The learned profile for prompts (cached by the hub; `None` until known).
pub fn profile(cx: &App) -> Option<String> {
    hub(cx).and_then(|hub| hub.read(cx).profile.clone())
}

// ---------------------------------------------------------------------------
// The hub
// ---------------------------------------------------------------------------

/// The placeholder of the "Tell Romail" field.
pub const REPLY_PLACEHOLDER: &str =
    "Something else? e.g. label these Rides instead, or keep them in the Inbox";

/// The open "Tell Romail" field: under one suggestion at a time.
pub struct Reply {
    /// The suggestion it answers.
    pub id: String,
    pub input: Entity<TextInput>,
    /// Where the keyboard was before (it goes back there).
    return_focus: Option<FocusHandle>,
    _submit: Subscription,
}

/// The one-line outcome of what the user typed.
#[derive(Clone, Debug, PartialEq)]
pub struct FeedbackNote {
    /// The suggestion it answered.
    pub id: String,
    pub line: String,
    /// The suggestion is gone (answered); otherwise it stays, the line
    /// under it.
    pub resolved: bool,
    pub undo: Option<Undo>,
}

/// What the UI knows of what Romail learned, and the heartbeat timer.
pub struct LearnHub {
    deps: LearnDeps,
    pub snapshot: LearnSnapshot,
    /// USER.md + MEMORY.md within the prompt budget.
    pub profile: Option<String>,
    /// Suggestions being accepted or dismissed.
    pending: HashSet<String>,
    /// Beats run since launch.
    pub beats: usize,
    /// The band is folded away (this session).
    pub collapsed: bool,
    /// The open "Tell Romail" field.
    pub reply: Option<Reply>,
    /// What the last thing the user typed did.
    pub note: Option<FeedbackNote>,
    _driver: Task<()>,
    /// Refreshes after any heartbeat (the demo's first one runs before
    /// the timer's).
    _watch: Task<()>,
}

impl LearnHub {
    fn new(deps: LearnDeps, cx: &mut Context<Self>) -> Self {
        let driver = cx.spawn({
            let deps = deps.clone();
            async move |this, cx| drive(this, deps, cx).await
        });
        let changes = deps.stack.changes();
        let watch = cx.spawn(async move |this, cx| {
            while changes.recv().await.is_ok() {
                if this.update(cx, |this, cx| this.refresh(cx)).is_err() {
                    break;
                }
            }
        });
        let mut hub = Self {
            deps,
            snapshot: LearnSnapshot::default(),
            profile: None,
            pending: HashSet::new(),
            beats: 0,
            collapsed: false,
            reply: None,
            note: None,
            _driver: driver,
            _watch: watch,
        };
        hub.refresh(cx);
        hub
    }

    pub fn is_pending(&self, id: &str) -> bool {
        self.pending.contains(id)
    }

    /// Reload the snapshot and the profile (off the UI thread).
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let stack = self.deps.stack.clone();
        let now = (self.deps.clock)();
        cx.spawn(async move |this, cx| {
            let (snapshot, profile) = cx
                .background_spawn(async move { (stack.snapshot(now), stack.profile()) })
                .await;
            this.update(cx, |this, cx| {
                this.snapshot = snapshot;
                this.profile = profile;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn run(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
        work: impl FnOnce(&LearningStack) -> romail_core::Result<Option<String>> + Send + 'static,
        after: impl FnOnce(&mut App) + 'static,
    ) {
        if !self.pending.insert(id.to_owned()) {
            return;
        }
        cx.notify();
        let stack = self.deps.stack.clone();
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { work(&stack) }).await;
            this.update(cx, |this, cx| {
                this.pending.remove(&id);
                match result {
                    Ok(Some(message)) => {
                        toast::show(Toast::success(message), cx);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        toast::show(Toast::error(format!("That did not work: {error}")), cx);
                    }
                }
                this.refresh(cx);
            })
            .ok();
            cx.update(after);
        })
        .detach();
    }

    /// Accept: do what the suggestion says (never asks first).
    pub fn accept(&mut self, id: &str, source: ActivitySource, cx: &mut Context<Self>) {
        let page: Arc<parking_lot::Mutex<Option<String>>> = Arc::default();
        let found = page.clone();
        let id_owned = id.to_owned();
        self.run(
            id,
            cx,
            move |stack| {
                let (suggestion, accepted) = stack.accept(&id_owned, source)?;
                Ok(Some(match accepted {
                    Accepted::Rule(rule) => format!(
                        "From now on: {} ({})",
                        suggestion.kind.verb(),
                        rule.matcher.describe()
                    ),
                    Accepted::Vip => format!("{} is a VIP now", suggestion.target),
                    Accepted::Unsubscribed(UnsubscribeOutcome::OpenPage { url }) => {
                        *found.lock() = Some(url);
                        format!("Opening the unsubscribe page of {}", suggestion.target)
                    }
                    Accepted::Unsubscribed(_) => {
                        format!("Unsubscribed from {}", suggestion.target)
                    }
                }))
            },
            move |cx| {
                if let Some(url) = page.lock().take() {
                    cx.open_url(&url);
                }
            },
        );
    }

    pub fn dismiss(&mut self, id: &str, cx: &mut Context<Self>) {
        let id_owned = id.to_owned();
        self.run(
            id,
            cx,
            move |stack| stack.dismiss(&id_owned).map(|()| None),
            |_| {},
        );
    }

    /// Undo an automation (its labels come off again).
    pub fn undo(&mut self, id: &str, cx: &mut Context<Self>) {
        let id_owned = id.to_owned();
        self.run(
            id,
            cx,
            move |stack| {
                let changed = stack.undo(&id_owned)?;
                Ok(Some(match changed {
                    0 => "Undone. Romail will ask before doing this again".to_owned(),
                    1 => "Undone on 1 conversation. Romail will ask before doing this again"
                        .to_owned(),
                    n => format!(
                        "Undone on {n} conversations. Romail will ask before doing this again"
                    ),
                }))
            },
            |_| {},
        );
    }

    /// "Stop doing this".
    pub fn stop(&mut self, id: &str, cx: &mut Context<Self>) {
        let id_owned = id.to_owned();
        self.run(
            id,
            cx,
            move |stack| {
                stack.stop(&id_owned)?;
                Ok(Some(
                    "Stopped. Romail will not suggest this again".to_owned(),
                ))
            },
            |_| {},
        );
    }

    // ---- "Tell Romail what you want instead" ----

    /// The suggestion whose field is open.
    pub fn reply_for(&self) -> Option<&str> {
        self.reply.as_ref().map(|r| r.id.as_str())
    }

    /// Open the field under suggestion `id` (closing any other) and put
    /// the keyboard in it.
    pub fn open_reply(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(reply) = &self.reply
            && reply.id == id
        {
            let focus = reply.input.focus_handle(cx);
            window.focus(&focus, cx);
            return;
        }
        let return_focus = match self.reply.take() {
            Some(old) => old.return_focus,
            None => window.focused(cx),
        };
        let input = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder(REPLY_PLACEHOLDER)
                .labelled("Tell Romail what you want instead")
        });
        let submit = cx.subscribe_in(
            &input,
            window,
            |this, _, event: &TextInputEvent, window, cx| {
                if *event == TextInputEvent::Submitted {
                    this.send_reply(window, cx);
                }
            },
        );
        let focus = input.focus_handle(cx);
        window.focus(&focus, cx);
        if self.note.as_ref().is_some_and(|n| n.id == id || n.resolved) {
            self.note = None;
        }
        self.reply = Some(Reply {
            id: id.to_owned(),
            input,
            return_focus,
            _submit: submit,
        });
        cx.notify();
    }

    /// `escape`: close the field, the keyboard back where it was.
    pub fn close_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(reply) = self.reply.take() {
            if let Some(focus) = reply.return_focus {
                window.focus(&focus, cx);
            }
            cx.notify();
        }
    }

    /// `enter`: send the words. The field stays, disabled, while Romail
    /// thinks (the keyboard goes back where it was); the outcome replaces
    /// it with one line.
    pub fn send_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reply) = &mut self.reply else {
            return;
        };
        let text = reply.input.read(cx).text().trim().to_owned();
        if text.is_empty() {
            self.close_reply(window, cx);
            return;
        }
        let id = reply.id.clone();
        reply
            .input
            .update(cx, |input, cx| input.set_disabled(true, cx));
        if let Some(focus) = reply.return_focus.take() {
            window.focus(&focus, cx);
        }
        let source = source(cx);
        self.tell(&id, text, source, cx);
    }

    /// Whether Romail is reading what the user typed about `id`.
    pub fn is_thinking(&self, id: &str) -> bool {
        self.pending.contains(id) && self.reply_for() == Some(id)
    }

    /// Send the user's words about suggestion `id` (the band's field, or
    /// Settings' row) and show what they did.
    pub fn tell(&mut self, id: &str, text: String, source: ActivitySource, cx: &mut Context<Self>) {
        if text.trim().is_empty() || !self.pending.insert(id.to_owned()) {
            return;
        }
        let stack = self.deps.stack.clone();
        let id = id.to_owned();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let id_bg = id.clone();
            let result = cx
                .background_spawn(async move { stack.tell(&id_bg, &text, source) })
                .await;
            let mut page = None;
            this.update(cx, |this, cx| {
                this.pending.remove(&id);
                this.note = Some(match result {
                    Ok((_, decision, applied)) => {
                        tracing::debug!(by = ?decision.by, outcome = ?decision.outcome, "told Romail");
                        if let Some(UnsubscribeOutcome::OpenPage { url }) = &applied.unsubscribed {
                            page = Some(url.clone());
                        }
                        FeedbackNote {
                            id: id.clone(),
                            line: applied.line,
                            resolved: applied.resolved,
                            undo: applied.undo,
                        }
                    }
                    Err(error) => FeedbackNote {
                        id: id.clone(),
                        line: format!("That did not work: {error}"),
                        resolved: false,
                        undo: None,
                    },
                });
                if this.reply_for() == Some(id.as_str()) {
                    this.reply = None;
                }
                this.refresh(cx);
            })
            .ok();
            if let Some(url) = page {
                cx.update(|cx| cx.open_url(&url));
            }
        })
        .detach();
    }

    /// Undo what the note says was done.
    pub fn undo_note(&mut self, cx: &mut Context<Self>) {
        let Some(note) = self.note.take() else {
            return;
        };
        match note.undo {
            Some(Undo::Revision(id)) => self.undo(&id, cx),
            Some(Undo::Preference(id)) => {
                let id_owned = id.clone();
                self.run(
                    &id,
                    cx,
                    move |stack| {
                        stack.undo_keep(&id_owned)?;
                        Ok(Some("Undone. The suggestion is back".to_owned()))
                    },
                    |_| {},
                );
            }
            None => cx.notify(),
        }
    }

    pub fn clear_note(&mut self, cx: &mut Context<Self>) {
        if self.note.take().is_some() {
            cx.notify();
        }
    }

    /// Run a heartbeat now (Settings › Learning).
    pub fn beat_now(&mut self, cx: &mut Context<Self>) {
        let deps = self.deps.clone();
        cx.spawn(async move |this, cx| {
            run_beat(&this, &deps, false, cx).await;
        })
        .detach();
    }

    pub fn toggle_collapsed(&mut self, cx: &mut Context<Self>) {
        self.collapsed = !self.collapsed;
        cx.notify();
    }
}

/// After a failed beat (nothing recorded as done), wait this long.
pub const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(5 * 60);

/// One beat and what follows it: the snapshot, the notification. Returns
/// whether it ran.
async fn run_beat(
    this: &WeakEntity<LearnHub>,
    deps: &LearnDeps,
    deep: bool,
    cx: &mut AsyncApp,
) -> bool {
    let stack = deps.stack.clone();
    let now = (deps.clock)();
    let notify = deps.notify.clone();
    let result = cx
        .background_spawn(async move {
            let outcome = stack.beat(now, deep)?;
            if let Some(text) = &outcome.notify {
                notify(text);
            }
            Ok::<_, romail_core::Error>((outcome, stack.snapshot(now), stack.profile()))
        })
        .await;
    let ran = result.is_ok();
    this.update(cx, |this, cx| {
        this.beats += 1;
        match result {
            Ok((_, snapshot, profile)) => {
                this.snapshot = snapshot;
                this.profile = profile;
            }
            Err(error) => tracing::warn!(%error, "heartbeat failed"),
        }
        cx.notify();
    })
    .ok();
    ran
}

/// The heartbeat timer. One task; between beats it sleeps on one timer.
async fn drive(this: WeakEntity<LearnHub>, deps: LearnDeps, cx: &mut AsyncApp) {
    let executor = cx.background_executor().clone();
    executor.timer(deps.launch_delay).await;
    let mut first = true;
    loop {
        if this.upgrade().is_none() {
            return;
        }
        let now = (deps.clock)();
        let quiet = cx.update(|cx| since_last_key(cx));
        let stack = deps.stack.clone();
        let (config, moment) = cx
            .background_spawn(
                async move { (stack.heartbeat_config(), stack.moment(now, quiet, first)) },
            )
            .await;
        // "First since launch" catches up a nightly pass missed while the
        // app was closed; one that falls due while it runs waits for the
        // active hours like any beat.
        if first && !schedule::deep_due(moment.now, moment.last_deep) {
            first = false;
        }
        match schedule::plan(&config, &moment) {
            Plan::Wait(wait) => executor.timer(wait.min(MAX_WAIT)).await,
            Plan::Beat { deep } => {
                first = false;
                if !run_beat(&this, &deps, deep, cx).await {
                    executor.timer(RETRY_AFTER_FAILURE).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
