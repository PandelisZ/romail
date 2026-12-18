//! Search (`/`). Owner: search agent.
//!
//! **Baseline (shell):** a search field in the modal layer; `enter` shows
//! the local results for the text in the thread list (the list renders
//! `MailboxView::Search`), an empty query returns to the inbox.
//!
//! Left for the owner: live results while typing, operator completion
//! (`from:`, `label:`, `has:attachment` — see `romail_core::search`),
//! recent searches, "search all mail on the server"
//! (`MailService::search_remote`), natural-language search through
//! `AiTask::SearchQuery` (`cmd-shift-k`).
//!
//! Entry point: [`SearchBar::new`].

use crate::state::AppState;
use crate::theme::{Theme, space, text};
use crate::ui::components::{IconName, KeyHint, ModalFrame};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Subscription, Window,
    div, prelude::*, px,
};
use romail_core::query::MailboxView;

pub struct SearchBar {
    input: Entity<TextInput>,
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
        // Start from the search being shown, selected, so typing replaces it.
        let current = match &AppState::mailbox(cx).read(cx).query().view {
            MailboxView::Search(text) => text.clone(),
            MailboxView::Label(_) | MailboxView::SharedLabel(_) => String::new(),
        };
        let input = cx.new(|cx| {
            let mut input = TextInput::single_line(window, cx)
                .placeholder("Search mail")
                .with_text(current);
            input.select_all_text(cx);
            input
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            |_this, input, event: &TextInputEvent, _window, cx| {
                if matches!(event, TextInputEvent::Submitted) {
                    let query = input.read(cx).text().to_owned();
                    AppState::mailbox(cx).update(cx, |mailbox, cx| mailbox.search(&query, cx));
                    cx.emit(DismissEvent);
                }
            },
        );
        Self {
            input,
            _subscriptions: vec![subscription],
        }
    }

    pub fn input(&self) -> &Entity<TextInput> {
        &self.input
    }
}

impl Render for SearchBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let scope = AppState::mailbox(cx)
            .read(cx)
            .current_account()
            .map_or_else(
                || "all accounts".to_owned(),
                |account| account.email.clone(),
            );
        ModalFrame::new()
            .width(px(580.))
            .flush()
            .header(
                div().p(space::S2).child(
                    TextField::new(&self.input)
                        .icon(IconName::Search)
                        .borderless(),
                ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(space::S4)
                    .py(space::S2)
                    .text_size(text::SM)
                    .text_color(theme.text_faint)
                    .child(format!("Searching {scope}"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .child(KeyHint::keys("enter").subtle())
                            .child("search")
                            .child(KeyHint::keys("escape").subtle())
                            .child("close"),
                    ),
            )
    }
}
