//! Adding an account (OAuth). Owner: accounts agent.
//!
//! **Baseline (shell):** a modal that calls `MailService::begin_add_account`
//! off the UI thread, opens Google's consent page in the system browser and
//! waits for `ServiceEvent::AccountAdded` / `AuthFailed`; errors (for
//! example a missing OAuth client id) are shown in place. Closing the modal
//! cancels the flow.
//!
//! Left for the owner: copy-URL button, a countdown/timeout, re-authenticating
//! an existing account whose token was revoked.
//!
//! Entry point: [`AddAccountFlow::new`].

use crate::state::{AppState, MailboxEvent};
use crate::theme::{Theme, text};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Button, ModalFrame};
use gpui::{
    App, Context, DismissEvent, EventEmitter, FocusHandle, Focusable, Subscription, Window, div,
    prelude::*, px,
};
use romail_core::ServiceEvent;
use romail_core::service::{AuthFlow, MailService};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowState {
    Starting,
    /// The browser is open; waiting for the redirect.
    Waiting(AuthFlow),
    Failed(String),
}

pub struct AddAccountFlow {
    focus_handle: FocusHandle,
    service: Arc<dyn MailService>,
    state: FlowState,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for AddAccountFlow {}

impl Focusable for AddAccountFlow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl AddAccountFlow {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let service = AppState::service(cx);
        let mailbox = AppState::mailbox(cx);
        let subscription = cx.subscribe(&mailbox, Self::on_mailbox_event);
        let starter = service.clone();
        cx.spawn(async move |this, cx| {
            let flow = cx
                .background_spawn(async move { starter.begin_add_account() })
                .await;
            this.update(cx, |this, cx| {
                this.state = match flow {
                    Ok(flow) => {
                        // The user asked to sign in; the consent page is Google's.
                        cx.open_url(&flow.authorize_url);
                        FlowState::Waiting(flow)
                    }
                    Err(error) => FlowState::Failed(error.to_string()),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
        // Closing the modal (any way) abandons the sign-in.
        cx.on_release(|this, _cx| {
            if let FlowState::Waiting(flow) = &this.state {
                this.service.cancel_add_account(flow.flow_id);
            }
        })
        .detach();
        Self {
            focus_handle: cx.focus_handle(),
            service,
            state: FlowState::Starting,
            _subscriptions: vec![subscription],
        }
    }

    pub fn state(&self) -> &FlowState {
        &self.state
    }

    fn on_mailbox_event(
        &mut self,
        _mailbox: gpui::Entity<crate::state::Mailbox>,
        event: &MailboxEvent,
        cx: &mut Context<Self>,
    ) {
        let FlowState::Waiting(flow) = &self.state else {
            return;
        };
        match event {
            MailboxEvent::Service(ServiceEvent::AccountAdded { flow_id, account })
                if *flow_id == flow.flow_id =>
            {
                toast::show(Toast::success(format!("Added {}", account.email)), cx);
                // Finished, not abandoned: nothing to cancel on release.
                self.state = FlowState::Starting;
                cx.emit(DismissEvent);
            }
            MailboxEvent::Service(ServiceEvent::AuthFailed { flow_id, message })
                if *flow_id == flow.flow_id =>
            {
                self.state = FlowState::Failed(message.clone());
                cx.notify();
            }
            _ => {}
        }
    }
}

impl Render for AddAccountFlow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let (message, color) = match &self.state {
            FlowState::Starting => ("Starting sign-in…".to_owned(), theme.text_muted),
            FlowState::Waiting(_) => (
                "Finish signing in with Google in your browser. This window updates \
                 when you are done."
                    .to_owned(),
                theme.text,
            ),
            FlowState::Failed(message) => (message.clone(), theme.danger),
        };
        div().track_focus(&self.focus_handle).child(
            ModalFrame::new()
                .title("Add Google account")
                .width(px(460.))
                .child(div().text_size(text::BASE).text_color(color).child(message))
                .footer(
                    Button::new("add-account-close", "Close")
                        .key(crate::keymap::display_keys("escape"))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                ),
        )
    }
}
