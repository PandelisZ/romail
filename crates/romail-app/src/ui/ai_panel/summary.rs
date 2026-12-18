//! Thread summaries: asked for on demand, streamed, kept per thread.
//!
//! [`Summaries`] is one shared entity (a GPUI global) that runs the requests
//! and remembers the answers. [`SummaryBanner`] is the view of the summary
//! of the open thread: a card that streams the text in, with refresh and
//! dismiss. It renders nothing while the open thread has no summary, so it
//! can sit permanently **at the top of the reader**; the AI panel mounts the
//! same view at the top of its own column.

use super::ai_status;
use super::context::{self, ai_thread};
use super::run::{self, AiRunState, RunHandle};
use crate::keymap::display_keys;
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::{Icon, IconButton, IconName};
use gpui::{
    App, AppContext as _, Context, Entity, FontWeight, Global, Subscription, Window, div,
    prelude::*, px,
};
use romail_core::ThreadKey;
use romail_core::ai::{AiEvent, AiOutput, AiRequest, AiStatus, AiTask};
use std::collections::HashMap;

/// Summaries kept in memory; the oldest are dropped beyond this.
const MAX_KEPT: usize = 48;

/// The summary of one thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryEntry {
    pub state: AiRunState,
    /// Streamed so far, then the final text.
    pub text: String,
    /// Insertion order, for eviction.
    serial: u64,
}

pub struct Summaries {
    mailbox: Entity<Mailbox>,
    entries: HashMap<ThreadKey, SummaryEntry>,
    running: Option<(ThreadKey, RunHandle)>,
    serial: u64,
}

struct GlobalSummaries(Entity<Summaries>);
impl Global for GlobalSummaries {}

impl Summaries {
    /// The shared instance, created on first use. Requires `AppState`.
    pub fn global(cx: &mut App) -> Entity<Summaries> {
        if let Some(existing) = cx.try_global::<GlobalSummaries>() {
            return existing.0.clone();
        }
        let mailbox = AppState::mailbox(cx);
        let summaries = cx.new(|_| Summaries {
            mailbox,
            entries: HashMap::new(),
            running: None,
            serial: 0,
        });
        cx.set_global(GlobalSummaries(summaries.clone()));
        summaries
    }

    pub fn get(&self, key: &ThreadKey) -> Option<&SummaryEntry> {
        self.entries.get(key)
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    fn set(&mut self, key: &ThreadKey, state: AiRunState, text: String) {
        self.serial += 1;
        let serial = self.serial;
        self.entries.insert(
            key.clone(),
            SummaryEntry {
                state,
                text,
                serial,
            },
        );
        if self.entries.len() > MAX_KEPT
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.serial)
                .map(|(key, _)| key.clone())
        {
            self.entries.remove(&oldest);
        }
    }

    /// Summarize `key` (again). One summary runs at a time; a new request
    /// replaces a running one.
    pub fn summarize(&mut self, key: ThreadKey, cx: &mut Context<Self>) {
        self.stop(cx);
        let unavailable = match ai_status(cx) {
            Some(AiStatus::Disabled) => Some("The assistant is turned off in Settings.".to_owned()),
            Some(AiStatus::Unavailable { message }) => Some(message),
            _ => None,
        };
        if let Some(message) = unavailable {
            self.set(&key, AiRunState::Failed(message), String::new());
            cx.notify();
            return;
        }
        self.set(&key, AiRunState::Running, String::new());
        let mailbox = self.mailbox.read(cx);
        let (service, ai) = (mailbox.service(), mailbox.ai());
        let guard = context::code_guard(cx);
        let prepare_key = key.clone();
        let event_key = key.clone();
        let handle = run::start(
            cx,
            ai,
            move || {
                let detail = service.load_thread(&prepare_key)?;
                let thread = ai_thread(service.as_ref(), &detail, guard.as_ref());
                Ok(AiRequest::new(AiTask::Summarize { thread }))
            },
            move |this: &mut Self, event, cx| this.on_event(&event_key, event, cx),
        );
        self.running = Some((key, handle));
        cx.notify();
    }

    fn on_event(&mut self, key: &ThreadKey, event: AiEvent, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get_mut(key) else {
            return;
        };
        match &event {
            AiEvent::Started => {}
            AiEvent::Delta { text } => entry.text.push_str(text),
            AiEvent::Done { output } => {
                entry.text = match output {
                    AiOutput::Text { text } => text.clone(),
                    AiOutput::Draft { body, .. } => body.clone(),
                    _ => std::mem::take(&mut entry.text),
                };
            }
            AiEvent::Failed { .. } | AiEvent::Cancelled => {}
        }
        if let Some(state) = AiRunState::after(&event) {
            entry.state = state;
            if self
                .running
                .as_ref()
                .is_some_and(|(running, _)| running == key)
            {
                self.running = None;
            }
        }
        cx.notify();
    }

    /// Stop the running summary. Returns whether there was one.
    pub fn stop(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((key, handle)) = self.running.take() else {
            return false;
        };
        handle.cancel();
        if let Some(entry) = self.entries.get_mut(&key)
            && entry.state.is_running()
        {
            entry.state = AiRunState::Cancelled;
        }
        cx.notify();
        true
    }

    /// Forget the summary of `key` (the banner's close button).
    pub fn dismiss(&mut self, key: &ThreadKey, cx: &mut Context<Self>) {
        if self
            .running
            .as_ref()
            .is_some_and(|(running, _)| running == key)
        {
            self.stop(cx);
        }
        self.entries.remove(key);
        cx.notify();
    }
}

/// The summary of the open thread, or nothing.
pub struct SummaryBanner {
    summaries: Entity<Summaries>,
    mailbox: Entity<Mailbox>,
    _subscriptions: Vec<Subscription>,
}

impl SummaryBanner {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let summaries = Summaries::global(cx);
        let mailbox = AppState::mailbox(cx);
        let subscriptions = vec![
            cx.observe(&summaries, |_, _, cx| cx.notify()),
            cx.subscribe(&mailbox, |_, _, event: &MailboxEvent, cx| {
                if matches!(event, MailboxEvent::OpenThreadChanged) {
                    cx.notify();
                }
            }),
        ];
        Self {
            summaries,
            mailbox,
            _subscriptions: subscriptions,
        }
    }

    /// The thread whose summary is shown: the open one, else the cursor row.
    fn thread(&self, cx: &App) -> Option<ThreadKey> {
        let mailbox = self.mailbox.read(cx);
        mailbox.open_thread().or(mailbox.cursor()).cloned()
    }

    /// Whether anything is drawn right now.
    pub fn is_visible(&self, cx: &App) -> bool {
        self.thread(cx)
            .is_some_and(|key| self.summaries.read(cx).get(&key).is_some())
    }
}

impl Render for SummaryBanner {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let Some(key) = self.thread(cx) else {
            return div();
        };
        let Some(entry) = self.summaries.read(cx).get(&key).cloned() else {
            return div();
        };
        let running = entry.state.is_running();
        let (note, note_color) = match &entry.state {
            AiRunState::Running if entry.text.is_empty() => (
                Some("Reading the conversation…".to_owned()),
                theme.text_faint,
            ),
            AiRunState::Cancelled => (Some("Stopped.".to_owned()), theme.text_faint),
            AiRunState::Failed(message) => (Some(message.clone()), theme.danger),
            _ => (None, theme.text_faint),
        };
        let refresh_key = key.clone();
        let dismiss_key = key.clone();
        div().p(space::S3).child(
            div()
                .id("thread-summary")
                .flex()
                .flex_col()
                .gap(space::S1_5)
                .p(space::S3)
                .rounded(radius::LG)
                .border_1()
                .border_color(theme.border)
                .bg(theme.accent_subtle)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(space::S2)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S1_5)
                                .child(
                                    Icon::new(IconName::Sparkles)
                                        .size(px(13.))
                                        .color(theme.accent),
                                )
                                .child(
                                    div()
                                        .text_size(text::SM)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(if running { "Summarizing…" } else { "Summary" }),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S0_5)
                                .when(!running, |el| {
                                    el.child(
                                        IconButton::new("summary-refresh", IconName::Refresh)
                                            .small()
                                            .tooltip(
                                                "Summarize again",
                                                Some(&display_keys("cmd-shift-s")),
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let key = refresh_key.clone();
                                                this.summaries.update(cx, |summaries, cx| {
                                                    summaries.summarize(key, cx);
                                                });
                                            })),
                                    )
                                })
                                .child(
                                    IconButton::new("summary-dismiss", IconName::Close)
                                        .small()
                                        .tooltip(if running { "Stop" } else { "Hide" }, None)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let key = dismiss_key.clone();
                                            this.summaries.update(cx, |summaries, cx| {
                                                summaries.dismiss(&key, cx);
                                            });
                                        })),
                                ),
                        ),
                )
                .when(!entry.text.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(text::BASE)
                            .line_height(px(20.))
                            .text_color(theme.text)
                            .child(entry.text.clone()),
                    )
                })
                .when_some(note, |el, note| {
                    el.child(div().text_size(text::SM).text_color(note_color).child(note))
                }),
        )
    }
}
