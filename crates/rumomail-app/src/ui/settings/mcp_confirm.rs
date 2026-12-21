//! The dialog that asks before a local agent (MCP client) sends mail, moves
//! conversations to Trash or deletes a label, when that action's policy is
//! "Ask in app".
//!
//! Everything shown comes from the request the **server** built from the
//! tool call's real arguments: the recipients, the subject and the whole
//! outgoing text, not a description supplied by the agent. It is drawn as
//! plain text. The client name is shown as what the client calls itself.
//!
//! `cmd-enter` approves. Plain `enter` does nothing on purpose, so a stray
//! key press while typing elsewhere cannot approve. `escape` denies. A
//! request nobody answers expires on its own (the broker's time limit) and
//! the dialog closes.
//!
//! Entry points: [`McpConfirm::new`] for one request, and
//! [`watch_confirmations`] to be told about each new request on the UI
//! thread (the host opens the dialog there).

use crate::keymap::{ApproveConfirmation, Cancel, context, display_keys};
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::Accessible as _;
use crate::ui::components::{Button, ModalFrame, ScrollArea};
use gpui::{
    App, Context, DismissEvent, EventEmitter, FocusHandle, Focusable, FontWeight, ScrollHandle,
    Task, Window, div, prelude::*, px,
};
use rumomail_core::Timestamp;
use rumomail_core::mcp::{
    ConfirmationBroker, ConfirmationDecision, ConfirmationRequest, ConfirmationState,
    GuardedAction, McpEvent,
};
use std::sync::Arc;
use std::time::Duration;

/// What became of the request shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Waiting,
    Approved,
    Denied,
    /// Answered elsewhere or timed out before the user decided.
    Gone,
}

pub struct McpConfirm {
    focus_handle: FocusHandle,
    broker: Arc<ConfirmationBroker>,
    request: ConfirmationRequest,
    outcome: Outcome,
    scroll: ScrollHandle,
    _watch: Task<()>,
}

impl EventEmitter<DismissEvent> for McpConfirm {}

impl Focusable for McpConfirm {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Call `show` on the UI thread for every confirmation an agent asks for.
/// The returned task must be kept (dropping it stops watching).
pub fn watch_confirmations(
    broker: Arc<ConfirmationBroker>,
    cx: &mut App,
    show: impl Fn(ConfirmationRequest, Arc<ConfirmationBroker>, &mut App) + 'static,
) -> Task<()> {
    let events = broker.subscribe();
    cx.spawn(async move |cx| {
        while let Ok(event) = events.recv().await {
            if let McpEvent::ConfirmationRequested { request } = event {
                let broker = broker.clone();
                cx.update(|cx| show(request, broker, cx));
            }
        }
    })
}

fn action_title(action: GuardedAction) -> &'static str {
    match action {
        GuardedAction::Send => "An agent wants to send mail",
        GuardedAction::Trash => "An agent wants to move mail to Trash",
        GuardedAction::DeleteLabel => "An agent wants to delete a label",
    }
}

fn approve_label(action: GuardedAction) -> &'static str {
    match action {
        GuardedAction::Send => "Send",
        GuardedAction::Trash => "Move to Trash",
        GuardedAction::DeleteLabel => "Delete label",
    }
}

impl McpConfirm {
    pub fn new(
        request: ConfirmationRequest,
        broker: Arc<ConfirmationBroker>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Close when the request stops being pending for any other reason,
        // and keep the countdown moving.
        let id = request.id.clone();
        let watched = broker.clone();
        let watch = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let state = watched.state(&id, Timestamp::now());
                let open = this.update(cx, |this, cx| {
                    if this.outcome != Outcome::Waiting {
                        return false;
                    }
                    if state != ConfirmationState::Pending {
                        this.outcome = Outcome::Gone;
                        cx.emit(DismissEvent);
                        return false;
                    }
                    cx.notify();
                    true
                });
                if !matches!(open, Ok(true)) {
                    break;
                }
            }
        });
        Self {
            focus_handle: cx.focus_handle(),
            broker,
            request,
            outcome: Outcome::Waiting,
            scroll: ScrollHandle::new(),
            _watch: watch,
        }
    }

    pub fn request(&self) -> &ConfirmationRequest {
        &self.request
    }

    pub fn outcome(&self) -> Outcome {
        self.outcome
    }

    fn decide(&mut self, decision: ConfirmationDecision, cx: &mut Context<Self>) {
        if self.outcome != Outcome::Waiting {
            return;
        }
        // `resolve` is a short lock, not I/O.
        let accepted = self
            .broker
            .resolve(&self.request.id, decision, Timestamp::now());
        self.outcome = match (accepted, decision) {
            (false, _) => Outcome::Gone,
            (true, ConfirmationDecision::Approved) => Outcome::Approved,
            (true, ConfirmationDecision::Denied) => Outcome::Denied,
        };
        cx.emit(DismissEvent);
    }
}

impl Render for McpConfirm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let request = &self.request.request;
        let left = self.request.expires_at.since(Timestamp::now()).as_secs();
        let client = request
            .client
            .clone()
            .unwrap_or_else(|| "A client that did not give a name".to_owned());
        let details = request.details.iter().enumerate().map(|(n, detail)| {
            div()
                .a11y_text(
                    ("mcp-detail", n),
                    format!("{}: {}", detail.label, detail.value),
                )
                .flex()
                .flex_none()
                .gap(space::S3)
                .child(
                    div()
                        .flex_none()
                        .w(px(84.))
                        .text_size(text::SM)
                        .text_color(theme.text_faint)
                        .child(detail.label.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme.text)
                        .child(detail.value.clone()),
                )
        });
        // The whole question is the name of the focused element, so it is
        // read when the prompt takes the keyboard.
        let question = format!(
            "An agent asks: {}. {} Asked by \"{client}\" through the {} tool.",
            action_title(request.action),
            request.summary,
            request.tool
        );
        div()
            .a11y("mcp-confirm", gpui::Role::Group, question)
            .key_context(context::MCP_CONFIRM)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ApproveConfirmation, _, cx| {
                this.decide(ConfirmationDecision::Approved, cx);
            }))
            .on_action(cx.listener(|this, _: &Cancel, _, cx| {
                this.decide(ConfirmationDecision::Denied, cx);
            }))
            .child(
                ModalFrame::new()
                    .title(action_title(request.action))
                    .width(px(560.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(space::S3)
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(crate::ui::a11y::text(
                                        "mcp-summary",
                                        request.summary.clone(),
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(text::SM)
                                    .text_color(theme.text_muted)
                                    .child(format!(
                                        "Asked by \"{client}\" through the {} tool. The name is \
                                         what the client calls itself.",
                                        request.tool
                                    )),
                            )
                            .child(
                                div()
                                    .h(px(240.))
                                    .rounded(radius::MD)
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.surface)
                                    .child(
                                        ScrollArea::new("mcp-confirm-details", &self.scroll).child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(space::S2)
                                                .p(space::S3)
                                                .children(details),
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(text::XS)
                                    .text_color(theme.text_faint)
                                    .child(crate::ui::a11y::text(
                                        "mcp-expiry",
                                        format!(
                                            "Denied automatically in {}:{:02} if you do nothing.",
                                            left / 60,
                                            left % 60
                                        ),
                                    )),
                            ),
                    )
                    .footer(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .gap(space::S2)
                            .child(div().flex_1())
                            .child(
                                Button::new("mcp-deny", "Deny")
                                    .key(display_keys("escape"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.decide(ConfirmationDecision::Denied, cx);
                                    })),
                            )
                            .child(
                                Button::new("mcp-approve", approve_label(request.action))
                                    .primary()
                                    .key(display_keys("cmd-enter"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.decide(ConfirmationDecision::Approved, cx);
                                    })),
                            ),
                    ),
            )
    }
}
