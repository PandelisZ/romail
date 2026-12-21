//! Conversations that started elsewhere and continue in the panel: the
//! quick prompt's "Open in assistant" (`ui::quick_prompt`) hands over its
//! questions and answers, and follow-ups typed in the panel carry them as
//! history.

use super::{AiPanel, AiRunState, Exchange, LastRun};
use gpui::Context;

impl AiPanel {
    /// Show `exchanges` as the panel's conversation, about the thread the
    /// panel's requests are about right now (the open one, else the cursor
    /// row), so the next question asked here carries them as history.
    /// Whatever the panel was asking is stopped.
    pub fn continue_conversation(&mut self, exchanges: Vec<Exchange>, cx: &mut Context<Self>) {
        if exchanges.is_empty() {
            return;
        }
        if let Some(run) = self.ask.take() {
            run.cancel();
        }
        self.conversation_thread = self.target_thread(cx);
        self.conversation = exchanges;
        // Settled answers are not replayed; the panel rebuilds these.
        self.reveals.clear();
        self.last = LastRun::Ask;
        let last = self.conversation.last().cloned();
        self.state = last
            .as_ref()
            .map_or(AiRunState::Idle, |exchange| exchange.state.clone());
        self.output = last.map(|exchange| exchange.answer).unwrap_or_default();
        self.notice = None;
        cx.notify();
    }
}
