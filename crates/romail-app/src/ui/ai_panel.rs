//! The AI side panel (`cmd-j`). Owner: AI agent.
//!
//! **Baseline (shell):** runs one request at a time against
//! `AppState::ai` for the open thread: Summarize, Draft reply, Triage, or a
//! free-form question typed into the field. The thread is loaded and turned
//! into plain text on the background executor, the engine is started there
//! too, and the stream is drained on the UI executor so text appears as it
//! arrives. `escape` (or Stop) cancels.
//!
//! Left for the owner: a conversation history for follow-up questions,
//! "Insert into reply" for drafts (hand `AiOutput::Draft` to the composer),
//! applying a triage suggestion with one key, AI search, rewrite of the
//! composer selection, model choice, rendering markdown.
//!
//! **Security:** message text given to the engine is untrusted. This view
//! only passes it as data inside `AiThread`; delimiting it in the prompt
//! and running Roder without tools is the engine's job (`romail-ai`), and
//! nothing the model returns is ever executed or applied automatically.
//!
//! Entry points: [`AiPanel::new`], [`AiPanel::run`], [`AiCommand`].

use crate::keymap::{AiCancel, Cancel, context, display_keys};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::scroll::scroll_by;
use crate::ui::components::{Button, Icon, IconName, ScrollArea};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, FontWeight, ScrollHandle, Subscription, Task,
    Window, div, prelude::*, px,
};
use romail_core::ai::{
    AiEngine, AiEvent, AiOutput, AiRequest, AiStatus, AiStream, AiTask, AiThread,
};
use romail_core::service::MailService;
use romail_core::{Address, CancelToken, ThreadKey};

/// What to ask the engine about the open thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiCommand {
    Summarize,
    DraftReply,
    Triage,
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

/// Where a request is in its life.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiRunState {
    Idle,
    Running,
    Done,
    Cancelled,
    Failed(String),
}

/// Load the thread and start the engine. Blocking; background executor only.
fn start_request(
    service: &dyn MailService,
    ai: &dyn AiEngine,
    key: &ThreadKey,
    me: Address,
    command: &AiCommand,
) -> romail_core::Result<AiStream> {
    let detail = service.load_thread(key)?;
    let thread = AiThread::from_detail(&detail, |index| {
        detail.messages[index]
            .body
            .as_ref()
            .map(|body| service.render_body(body).to_plain_text())
            .unwrap_or_default()
    });
    let task = match command {
        AiCommand::Summarize => AiTask::Summarize { thread },
        AiCommand::DraftReply => AiTask::DraftReply {
            thread,
            me,
            instructions: None,
        },
        AiCommand::Triage => AiTask::Triage {
            thread,
            labels: Vec::new(),
        },
        AiCommand::Ask(question) => AiTask::Ask {
            thread,
            question: question.clone(),
            history: Vec::new(),
        },
    };
    ai.start(AiRequest::new(task))
}

fn describe_output(output: &AiOutput) -> String {
    match output {
        AiOutput::Text { text } => text.clone(),
        AiOutput::Draft { subject, body } => match subject {
            Some(subject) => format!("Subject: {subject}\n\n{body}"),
            None => body.clone(),
        },
        AiOutput::SearchQuery { query } => query.clone(),
        AiOutput::Triage { suggestion } => format!(
            "Priority: {:?}\nSuggested action: {:?}\n\n{}",
            suggestion.priority, suggestion.action, suggestion.reason
        ),
    }
}

pub struct AiPanel {
    focus_handle: FocusHandle,
    mailbox: Entity<Mailbox>,
    input: Entity<TextInput>,
    scroll: ScrollHandle,
    title: String,
    output: String,
    state: AiRunState,
    cancel: Option<CancelToken>,
    run: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for AiPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl AiPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mailbox = AppState::mailbox(cx);
        let input = cx.new(|cx| {
            TextInput::single_line(window, cx).placeholder("Ask about this conversation…")
        });
        let subscriptions = vec![
            cx.observe(&mailbox, |_, _, cx| cx.notify()),
            cx.subscribe_in(
                &input,
                window,
                |this, input, event: &TextInputEvent, _window, cx| {
                    if matches!(event, TextInputEvent::Submitted) {
                        let question = input.read(cx).text().trim().to_owned();
                        if !question.is_empty() {
                            input.update(cx, |input, cx| input.clear(cx));
                            this.run(AiCommand::Ask(question), cx);
                        }
                    }
                },
            ),
        ];
        Self {
            focus_handle: cx.focus_handle(),
            mailbox,
            input,
            scroll: ScrollHandle::new(),
            title: String::new(),
            output: String::new(),
            state: AiRunState::Idle,
            cancel: None,
            run: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    pub fn state(&self) -> &AiRunState {
        &self.state
    }

    /// The text shown so far (streamed deltas, then the final output).
    pub fn output(&self) -> &str {
        &self.output
    }

    /// Start a request for the open thread, replacing any running one.
    pub fn run(&mut self, command: AiCommand, cx: &mut Context<Self>) {
        self.cancel_running();
        self.title = command.title();
        self.output.clear();
        let mailbox = self.mailbox.read(cx);
        let Some(key) = mailbox.open_thread().cloned() else {
            self.state = AiRunState::Failed("Open a conversation first.".into());
            cx.notify();
            return;
        };
        if let Some(AiStatus::Disabled | AiStatus::Unavailable { .. }) = mailbox.ai_status() {
            self.state = AiRunState::Failed(match mailbox.ai_status() {
                Some(AiStatus::Unavailable { message }) => message.clone(),
                _ => "The assistant is turned off in Settings.".to_owned(),
            });
            cx.notify();
            return;
        }
        let me = mailbox
            .account(key.account_id)
            .map(|account| Address::new(account.display_name.clone(), account.email.clone()))
            .unwrap_or_default();
        let (service, ai) = (mailbox.service(), mailbox.ai());
        self.state = AiRunState::Running;
        self.run = cx.spawn(async move |this, cx| {
            let stream = cx
                .background_spawn(async move {
                    start_request(service.as_ref(), ai.as_ref(), &key, me, &command)
                })
                .await;
            let stream = match stream {
                Ok(stream) => stream,
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.state = AiRunState::Failed(error.to_string());
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            if this
                .update(cx, |this, _| this.cancel = Some(stream.cancel_token()))
                .is_err()
            {
                stream.cancel();
                return;
            }
            while let Ok(event) = stream.events.recv().await {
                let finished = !matches!(event, AiEvent::Started | AiEvent::Delta { .. });
                let alive = this
                    .update(cx, |this, cx| {
                        match event {
                            AiEvent::Started => {}
                            AiEvent::Delta { text } => {
                                this.output.push_str(&text);
                                // Keep the newest text in view while it streams.
                                scroll_by(&this.scroll, px(1.0e6));
                            }
                            AiEvent::Done { output } => {
                                this.output = describe_output(&output);
                                this.state = AiRunState::Done;
                            }
                            AiEvent::Failed { message } => {
                                this.state = AiRunState::Failed(message);
                            }
                            AiEvent::Cancelled => this.state = AiRunState::Cancelled,
                        }
                        cx.notify();
                    })
                    .is_ok();
                if finished || !alive {
                    break;
                }
            }
            this.update(cx, |this, cx| {
                this.cancel = None;
                if this.state == AiRunState::Running {
                    // The stream ended without a terminal event.
                    this.state = AiRunState::Failed("The assistant stopped unexpectedly.".into());
                }
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn cancel_running(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        // Dropping the task stops draining a stream that has not started.
        self.run = Task::ready(());
        if self.state == AiRunState::Running {
            self.state = AiRunState::Cancelled;
        }
    }

    /// Stop the running request, if any. Returns whether there was one.
    pub fn stop(&mut self, cx: &mut Context<Self>) -> bool {
        let running = self.state == AiRunState::Running;
        self.cancel_running();
        cx.notify();
        running
    }

    fn on_cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if !self.stop(cx) {
            // Nothing to stop: let the shell handle escape (leave the panel).
            cx.propagate();
        }
    }
}

impl Render for AiPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let mailbox = self.mailbox.read(cx);
        let has_thread = mailbox.open_thread().is_some();
        let status = match mailbox.ai_status() {
            None => "Checking…".to_owned(),
            Some(AiStatus::Available { version }) => format!("Roder {version}"),
            Some(AiStatus::Disabled) => "Off".to_owned(),
            Some(AiStatus::Unavailable { .. }) => "Unavailable".to_owned(),
        };
        let running = self.state == AiRunState::Running;
        let (note, note_color) = match &self.state {
            AiRunState::Idle if !has_thread => (
                Some("Open a conversation to summarize it or draft a reply.".to_owned()),
                theme.text_faint,
            ),
            AiRunState::Idle => (
                Some("Summarize the conversation, draft a reply, or ask a question.".to_owned()),
                theme.text_faint,
            ),
            AiRunState::Running if self.output.is_empty() => {
                (Some("Thinking…".to_owned()), theme.text_faint)
            }
            AiRunState::Cancelled => (Some("Stopped.".to_owned()), theme.text_faint),
            AiRunState::Failed(message) => (Some(message.clone()), theme.danger),
            _ => (None, theme.text_faint),
        };
        let command_button = |id: &'static str, label: &'static str, command: AiCommand| {
            Button::new(id, label)
                .small()
                .disabled(!has_thread)
                .on_click(cx.listener(move |this, _, _, cx| this.run(command.clone(), cx)))
        };
        div()
            .id("ai-panel")
            .key_context(context::AI_PANEL)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_cancel))
            .on_action(cx.listener(|this, _: &AiCancel, _, cx| {
                this.stop(cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .child(
                div()
                    .h(px(36.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(space::S3)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .child(Icon::new(IconName::Sparkles).color(theme.accent))
                            .child(
                                div()
                                    .text_size(text::BASE)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child("Assistant"),
                            ),
                    )
                    .child(
                        div()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(status),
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
                        AiCommand::Summarize,
                    ))
                    .child(command_button(
                        "ai-draft",
                        "Draft reply",
                        AiCommand::DraftReply,
                    ))
                    .child(command_button("ai-triage", "Triage", AiCommand::Triage))
                    .when(running, |el| {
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
                            .gap(space::S2)
                            .px(space::S3)
                            .pb(space::S3)
                            .when(!self.title.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(text::SM)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child(self.title.clone()),
                                )
                            })
                            .when(!self.output.is_empty(), |el| {
                                el.child(
                                    div()
                                        .p(space::S3)
                                        .rounded(radius::LG)
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(theme.background)
                                        .text_size(text::BASE)
                                        .line_height(px(20.))
                                        .text_color(theme.text)
                                        .child(self.output.clone()),
                                )
                            })
                            .when_some(note, |el, note| {
                                el.child(
                                    div().text_size(text::SM).text_color(note_color).child(note),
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
