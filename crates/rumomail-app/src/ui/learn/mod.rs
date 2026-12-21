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
//!   the next beat is due (`rumomail_learn::schedule::plan`), so an idle app
//!   does nothing. A beat runs on the background executor.
//! * "Tell RumoMail what you want instead": [`LearnHub::open_reply`] opens a
//!   one-line field under one suggestion (only one at a time); `enter`
//!   sends the words to `LearningStack::tell` (Roder or the parser,
//!   `rumomail_learn::feedback`), `escape` closes it. The outcome is one
//!   line ([`FeedbackNote`]); a revised rule is announced like an
//!   automation, with Undo and "Stop doing this".

pub mod band;

use crate::integration::learning::{ExistingMail, LearnSnapshot, LearningStack, Told, plural};
use crate::ui::components::toast::{self, Toast};
use crate::ui::text_input::{TextInput, TextInputEvent};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, FocusHandle, Focusable as _, Global,
    Subscription, Task, WeakEntity, Window,
};
use rumomail_core::ids::ThreadKey;
use rumomail_core::learn::{ActivityKind, ActivityNote, ActivitySource, notes_for_action};
use rumomail_core::mutation::MailAction;
use rumomail_core::time::Timestamp;
use rumomail_core::unsubscribe::UnsubscribeOutcome;
use rumomail_learn::feedback::Undo;
use rumomail_learn::rules::Accepted;
use rumomail_learn::schedule::{self, Plan};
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
        use rumomail_core::learn::ActivitySink as _;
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
    let Some(domain) = rumomail_core::learn::link_domain(url) else {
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

/// The placeholder of the "Tell RumoMail" field.
pub const REPLY_PLACEHOLDER: &str =
    "Something else? e.g. label these Rides instead, or keep them in the Inbox";
/// The placeholder of the free "Tell RumoMail" field.
pub const FREE_PLACEHOLDER: &str =
    "e.g. always label mail from uber.com as Rides, or stop suggesting anything about substack";
/// The id of the free "Tell RumoMail" field and of its note (not a
/// suggestion).
pub const FREE_ID: &str = "told";

/// The open "Tell RumoMail" field: under one suggestion at a time.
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
    /// The suggestion it answered ([`FREE_ID`] for the free field).
    pub id: String,
    pub line: String,
    /// The suggestion is gone (answered); otherwise it stays, the line
    /// under it.
    pub resolved: bool,
    pub undo: Option<Undo>,
    /// The mail the user already has: offered, or done.
    pub existing: ExistingMail,
}

impl FeedbackNote {
    /// The suggestion whose rule "Also apply to the N you already have"
    /// applies.
    pub fn rule_source(&self) -> Option<&str> {
        match &self.undo {
            Some(Undo::Revision(id) | Undo::Accept(id)) => Some(id),
            _ => None,
        }
    }

    /// The note as the band shows it: the rule as its title, what was
    /// done as the detail line under it ("From now on: X, and to the 15
    /// conversations you already have" is "X" over "New rule · also done
    /// to the 15 conversations you already have").
    pub fn band_lines(&self) -> (String, String) {
        let Some(rest) = self.line.strip_prefix("From now on: ") else {
            return (self.line.clone(), String::new());
        };
        let (rule, existing) = match rest.split_once(", and to the ") {
            Some((rule, already)) => (rule, format!(" · also done to the {already}")),
            None => (rest, String::new()),
        };
        let mut chars = rule.chars();
        let title = chars
            .next()
            .map(|c| c.to_uppercase().chain(chars).collect())
            .unwrap_or_default();
        (
            title,
            format!("New rule: from now on, as mail arrives{existing}"),
        )
    }

    /// "Also apply to the 4 you already have".
    pub fn offer(&self) -> Option<String> {
        match self.existing {
            ExistingMail::Offer(n) => Some(format!(
                "Also apply to the {} you already have",
                if n == 1 {
                    "1".to_owned()
                } else {
                    n.to_string()
                }
            )),
            _ => None,
        }
    }
}

/// What the UI knows of what RumoMail learned, and the heartbeat timer.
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
    /// The open "Tell RumoMail" field.
    pub reply: Option<Reply>,
    /// What the last thing the user typed did.
    pub note: Option<FeedbackNote>,
    /// A free instruction waiting for its sender ("Which sender?").
    pending_free: Option<String>,
    /// The suggestion the keyboard is on (Canvas `j`/`k` into the band):
    /// an index into [`Self::band_items`].
    pub band_cursor: Option<usize>,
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
            pending_free: None,
            band_cursor: None,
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
                // The keyboard stays in the band while there is something
                // to rest on.
                let len = this.band_items().len();
                this.band_cursor = this.band_cursor.filter(|_| len > 0).map(|i| i.min(len - 1));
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
        work: impl FnOnce(&LearningStack) -> rumomail_core::Result<Option<String>> + Send + 'static,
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

    /// Accept: do what the suggestion says (never asks first). A new rule
    /// is announced in a note with Undo, and "Also apply to the N you
    /// already have" when there are any.
    pub fn accept(&mut self, id: &str, source: ActivitySource, cx: &mut Context<Self>) {
        if !self.pending.insert(id.to_owned()) {
            return;
        }
        cx.notify();
        let stack = self.deps.stack.clone();
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let id_bg = id.clone();
            let result = cx
                .background_spawn(async move { stack.accept(&id_bg, source) })
                .await;
            let mut page = None;
            this.update(cx, |this, cx| {
                this.pending.remove(&id);
                match result {
                    Ok((suggestion, Accepted::Rule(rule), existing)) => {
                        let what = rumomail_learn::feedback::rule_phrase(
                            &rule,
                            suggestion.label_name.as_deref(),
                        );
                        this.note = Some(FeedbackNote {
                            id: id.clone(),
                            line: format!("From now on: {what}"),
                            resolved: true,
                            undo: Some(Undo::Accept(id.clone())),
                            existing,
                        });
                    }
                    Ok((suggestion, accepted, _)) => {
                        let message = match accepted {
                            Accepted::Vip => format!("{} is a VIP now", suggestion.target),
                            Accepted::Unsubscribed(UnsubscribeOutcome::OpenPage { url }) => {
                                page = Some(url);
                                format!("Opening the unsubscribe page of {}", suggestion.target)
                            }
                            Accepted::Unsubscribed(_) => {
                                format!("Unsubscribed from {}", suggestion.target)
                            }
                            Accepted::RuleStopped(_) => format!(
                                "Stopped: {}",
                                suggestion.label_name.as_deref().unwrap_or("the rule")
                            ),
                            Accepted::Rule(_) => unreachable!("handled above"),
                        };
                        toast::show(Toast::success(message), cx);
                    }
                    Err(error) => {
                        toast::show(Toast::error(format!("That did not work: {error}")), cx);
                    }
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

    /// "Also apply to the N you already have" on the current note.
    pub fn apply_existing(&mut self, cx: &mut Context<Self>) {
        let Some(note) = self.note.clone() else {
            return;
        };
        let Some(source) = note.rule_source().map(str::to_owned) else {
            return;
        };
        if !self.pending.insert(source.clone()) {
            return;
        }
        cx.notify();
        let stack = self.deps.stack.clone();
        cx.spawn(async move |this, cx| {
            let id = source.clone();
            let result = cx
                .background_spawn(async move { stack.apply_existing(&id) })
                .await;
            this.update(cx, |this, cx| {
                this.pending.remove(&source);
                match result {
                    Ok(n) => {
                        if let Some(note) = this.note.as_mut().filter(|n| n.id == note.id) {
                            note.existing = ExistingMail::Applied(n);
                            note.line =
                                format!("{}, and to the {} you already have", note.line, plural(n));
                        }
                    }
                    Err(error) => {
                        toast::show(Toast::error(format!("That did not work: {error}")), cx);
                    }
                }
                this.refresh(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Run a Settings action on what was learned, then refresh.
    pub fn manage(
        &mut self,
        key: String,
        cx: &mut Context<Self>,
        work: impl FnOnce(&LearningStack) -> rumomail_core::Result<Option<String>> + Send + 'static,
    ) {
        self.run(&key, cx, work, |_| {});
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
                    0 => "Undone. RumoMail will ask before doing this again".to_owned(),
                    1 => "Undone on 1 conversation. RumoMail will ask before doing this again"
                        .to_owned(),
                    n => format!(
                        "Undone on {n} conversations. RumoMail will ask before doing this again"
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
                    "Stopped. RumoMail will not suggest this again".to_owned(),
                ))
            },
            |_| {},
        );
    }

    // ---- "Tell RumoMail what you want instead" ----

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
        let free = id == FREE_ID;
        let input = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder(if free {
                    FREE_PLACEHOLDER
                } else {
                    REPLY_PLACEHOLDER
                })
                .labelled(if free {
                    "Tell RumoMail what you want"
                } else {
                    "Tell RumoMail what you want instead"
                })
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

    /// `enter`: send the words. The field stays, disabled, while RumoMail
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
        if id == FREE_ID {
            self.tell_free(text, source, cx);
        } else {
            self.tell(&id, text, source, cx);
        }
    }

    /// Whether RumoMail is reading what the user typed about `id`.
    pub fn is_thinking(&self, id: &str) -> bool {
        self.pending.contains(id) && self.reply_for() == Some(id)
    }

    /// Send the user's words about suggestion `id` (the band's field, or
    /// Settings' row) and show what they did.
    pub fn tell(&mut self, id: &str, text: String, source: ActivitySource, cx: &mut Context<Self>) {
        if text.trim().is_empty() {
            return;
        }
        let about = id.to_owned();
        self.send(id, cx, move |stack| stack.tell(&about, &text, source));
    }

    /// "Tell RumoMail" not tied to a suggestion (Settings, the band's "Tell
    /// RumoMail…"). Without a sender RumoMail asks back, and the next words
    /// complete the instruction.
    pub fn tell_free(&mut self, text: String, source: ActivitySource, cx: &mut Context<Self>) {
        let text = text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        let words = match self.pending_free.take() {
            // "Which sender?" answered with just the sender ("uber.com",
            // "from uber.com", "mail to me+x@…").
            Some(before) if text.split_whitespace().count() <= 4 => {
                let lower = text.to_lowercase();
                let named = ["from ", "to ", "at "]
                    .iter()
                    .any(|w| lower.starts_with(w) || lower.contains(&format!(" {w}")));
                if named {
                    format!("{before} {text}")
                } else {
                    format!("{before} from {text}")
                }
            }
            _ => text,
        };
        let asked = words.clone();
        self.send(FREE_ID, cx, move |stack| stack.tell_free(&asked, source));
        self.pending_free = Some(words);
    }

    /// Run a "Tell RumoMail" off the UI thread and show its note.
    fn send(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
        work: impl FnOnce(&LearningStack) -> rumomail_core::Result<Told> + Send + 'static,
    ) {
        if !self.pending.insert(id.to_owned()) {
            return;
        }
        let stack = self.deps.stack.clone();
        let id = id.to_owned();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { work(&stack) }).await;
            let mut page = None;
            this.update(cx, |this, cx| {
                this.pending.remove(&id);
                let asks = matches!(&result, Ok(told) if told.applied.needs_sender);
                if id == FREE_ID && !asks {
                    this.pending_free = None;
                }
                this.note = Some(match result {
                    Ok(Told {
                        decision,
                        applied,
                        existing,
                    }) => {
                        if let Some(decision) = decision {
                            tracing::debug!(by = ?decision.by, outcome = ?decision.outcome, "told RumoMail");
                        }
                        if let Some(UnsubscribeOutcome::OpenPage { url }) = &applied.unsubscribed {
                            page = Some(url.clone());
                        }
                        FeedbackNote {
                            id: id.clone(),
                            line: applied.line,
                            resolved: applied.resolved,
                            undo: applied.undo,
                            existing,
                        }
                    }
                    Err(error) => FeedbackNote {
                        id: id.clone(),
                        line: format!("That did not work: {error}"),
                        resolved: false,
                        undo: None,
                        existing: ExistingMail::None,
                    },
                });
                if this.reply_for() == Some(id.as_str()) && (id != FREE_ID || !asks) {
                    this.reply = None;
                } else if let Some(reply) = this.reply.as_ref().filter(|r| r.id == id) {
                    // "Which sender?": the field stays open, empty, for it.
                    reply.input.update(cx, |input, cx| {
                        input.set_text("", cx);
                        input.set_disabled(false, cx);
                    });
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
            Some(Undo::Accept(id)) => {
                let id_owned = id.clone();
                self.run(
                    &id,
                    cx,
                    move |stack| {
                        stack.undo(&id_owned)?;
                        Ok(Some("Undone. The suggestion is back".to_owned()))
                    },
                    |_| {},
                );
            }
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
        if self.collapsed {
            self.band_cursor = None;
        }
        cx.notify();
    }

    // ---- the keyboard in the band (Canvas) ----

    /// The suggestions the keyboard can rest on, top to bottom (those the
    /// band shows).
    pub fn band_items(&self) -> Vec<String> {
        if self.collapsed {
            return Vec::new();
        }
        self.snapshot
            .open
            .iter()
            .take(band::SHOWN)
            .map(|s| s.id.clone())
            .collect()
    }

    /// The suggestion the keyboard is on.
    pub fn band_focus(&self) -> Option<String> {
        self.band_cursor
            .and_then(|i| self.band_items().get(i).cloned())
    }

    /// `k` from the first block: onto the band's last suggestion. False
    /// when there is none.
    pub fn band_enter(&mut self, cx: &mut Context<Self>) -> bool {
        let items = self.band_items();
        if items.is_empty() {
            return false;
        }
        self.band_cursor = Some(items.len() - 1);
        cx.notify();
        true
    }

    /// `j`/`k` inside the band. False when `j` walks off its bottom (the
    /// keyboard goes back to the blocks).
    pub fn band_step(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let len = self.band_items().len();
        let Some(at) = self.band_cursor.filter(|_| len > 0) else {
            self.band_cursor = None;
            return false;
        };
        let next = at as isize + delta;
        cx.notify();
        if next >= len as isize {
            self.band_cursor = None;
            return false;
        }
        self.band_cursor = Some(next.max(0) as usize);
        true
    }

    pub fn band_leave(&mut self, cx: &mut Context<Self>) {
        if self.band_cursor.take().is_some() {
            cx.notify();
        }
    }

    /// `enter`/`a`, `d`, `t` on the suggestion the keyboard is on.
    pub fn band_key(&mut self, key: BandKey, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.band_focus() else {
            self.band_cursor = None;
            return false;
        };
        match key {
            BandKey::Accept => self.accept(&id, ActivitySource::Keyboard, cx),
            BandKey::Dismiss => self.dismiss(&id, cx),
            BandKey::Tell => self.open_reply(&id, window, cx),
        }
        // The next suggestion takes its place once the snapshot reloads.
        true
    }
}

/// What a key does to the band's focused suggestion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BandKey {
    Accept,
    Dismiss,
    Tell,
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
            Ok::<_, rumomail_core::Error>((outcome, stack.snapshot(now), stack.profile()))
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
