//! One streaming AI request, driven from a view.
//!
//! [`start`] prepares the request on the background executor (loading the
//! thread is blocking), starts the engine there too, then drains the stream
//! on the UI executor and hands every event to the view. The view gets
//! exactly one terminal event (`Done`, `Failed` or `Cancelled`) per run,
//! whatever goes wrong on the way.

use gpui::{AppContext as _, Context, Task};
use parking_lot::Mutex;
use rumomail_core::CancelToken;
use rumomail_core::ai::{AiEngine, AiEvent, AiRequest};
use std::sync::Arc;

/// Where a request is in its life.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiRunState {
    Idle,
    Running,
    Done,
    Cancelled,
    Failed(String),
}

impl AiRunState {
    pub fn is_running(&self) -> bool {
        matches!(self, AiRunState::Running)
    }

    /// The state an event leaves a run in (`None`: still running).
    pub fn after(event: &AiEvent) -> Option<AiRunState> {
        match event {
            AiEvent::Started | AiEvent::Delta { .. } => None,
            AiEvent::Done { .. } => Some(AiRunState::Done),
            AiEvent::Failed { message } => Some(AiRunState::Failed(message.clone())),
            AiEvent::Cancelled => Some(AiRunState::Cancelled),
        }
    }
}

/// A running request. Dropping it stops listening and cancels the request;
/// [`RunHandle::cancel`] asks the engine to stop and keeps listening, so the
/// view still receives the terminal `Cancelled`.
pub struct RunHandle {
    /// Set as soon as the user cancels, even before the stream exists.
    abort: CancelToken,
    /// The stream's own token, once the engine has started.
    stream: Arc<Mutex<Option<CancelToken>>>,
    _task: Task<()>,
}

impl RunHandle {
    pub fn cancel(&self) {
        self.abort.cancel();
        if let Some(token) = self.stream.lock().as_ref() {
            token.cancel();
        }
    }
}

/// Start a request. `prepare` runs on the background executor and builds the
/// request (or explains why it cannot); `on_event` runs on the UI thread.
pub fn start<V: 'static>(
    cx: &mut Context<V>,
    ai: Arc<dyn AiEngine>,
    prepare: impl FnOnce() -> rumomail_core::Result<AiRequest> + Send + 'static,
    on_event: impl Fn(&mut V, AiEvent, &mut Context<V>) + 'static,
) -> RunHandle {
    let abort = CancelToken::new();
    let stream_token: Arc<Mutex<Option<CancelToken>>> = Arc::new(Mutex::new(None));
    let task = cx.spawn({
        let abort = abort.clone();
        let stream_token = stream_token.clone();
        async move |this, cx| {
            let started = cx
                .background_spawn(async move { ai.start(prepare()?) })
                .await;
            let stream = match started {
                Ok(stream) => stream,
                Err(error) => {
                    let event = if abort.is_cancelled() {
                        AiEvent::Cancelled
                    } else {
                        AiEvent::Failed {
                            message: error.to_string(),
                        }
                    };
                    this.update(cx, |this, cx| on_event(this, event, cx)).ok();
                    return;
                }
            };
            *stream_token.lock() = Some(stream.cancel_token());
            if abort.is_cancelled() {
                stream.cancel();
            }
            let mut finished = false;
            while let Ok(event) = stream.events.recv().await {
                finished = event.is_terminal();
                if this
                    .update(cx, |this, cx| on_event(this, event, cx))
                    .is_err()
                    || finished
                {
                    break;
                }
            }
            if !finished {
                // The engine closed the stream without a terminal event.
                let event = if abort.is_cancelled() {
                    AiEvent::Cancelled
                } else {
                    AiEvent::Failed {
                        message: "The assistant stopped unexpectedly.".to_owned(),
                    }
                };
                this.update(cx, |this, cx| on_event(this, event, cx)).ok();
            }
        }
    });
    RunHandle {
        abort,
        stream: stream_token,
        _task: task,
    }
}
