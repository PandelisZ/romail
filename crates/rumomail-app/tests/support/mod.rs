//! Shared helpers for the palette / search / AI / help window tests: the
//! shell on the in-memory demo provider, keyboard helpers, and a scriptable
//! AI engine.
#![allow(dead_code)]

#[path = "../hang_guard/mod.rs"]
pub mod hang_guard;

use gpui::{Entity, TestAppContext, VisualTestContext};
use parking_lot::Mutex;
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::state::{AppState, Services};
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};
use rumomail_core::ai::{
    AiEngine, AiEvent, AiOutput, AiRequest, AiStatus, AiStream, AiTask, TriageAction,
    TriagePriority, TriageSuggestion,
};
use rumomail_core::async_channel::{self, Sender};
use rumomail_core::config::AppConfig;
use rumomail_core::{CancelToken, ThreadSummary};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub fn open_services(
    services: Services,
    cx: &mut TestAppContext,
) -> (Entity<Shell>, &mut VisualTestContext) {
    // No window test may run for ever (T1).
    hang_guard::arm();
    cx.update(|cx| {
        AppState::install(services, cx);
        app::init(
            &LaunchOptions {
                dark: Some(true),
                ..Default::default()
            },
            cx,
        );
    });
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    (shell, cx)
}

pub fn open_shell(
    cx: &mut TestAppContext,
) -> (Entity<Shell>, DemoProvider, &mut VisualTestContext) {
    let provider = DemoProvider::with_size(60);
    let (shell, cx) = open_services(Services::from_demo(&provider, DemoAi::instant()), cx);
    (shell, provider, cx)
}

/// The shell on demo mail with a scriptable AI engine.
pub fn open_with_ai<'a>(
    ai: &TestAi,
    cx: &'a mut TestAppContext,
) -> (Entity<Shell>, DemoProvider, &'a mut VisualTestContext) {
    let provider = DemoProvider::with_size(60);
    let services = Services {
        store: provider.store(),
        service: provider.service(),
        ai: Arc::new(ai.clone()),
        config: AppConfig {
            demo: true,
            ..AppConfig::default()
        },
    };
    let (shell, cx) = open_services(services, cx);
    (shell, provider, cx)
}

/// Type text one key at a time, the way a keyboard would.
pub fn type_text(cx: &mut VisualTestContext, text: &str) {
    for ch in text.chars() {
        if ch == ' ' {
            cx.simulate_keystrokes("space");
        } else {
            cx.simulate_keystrokes(&ch.to_string());
        }
    }
    cx.run_until_parked();
}

pub fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

pub fn title(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> String {
    shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).title())
}

pub fn focused_pane(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<Pane> {
    let shell = shell.clone();
    cx.update(|window, cx| shell.read(cx).focused_pane(window, cx))
}

pub fn overlay(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<OverlayKind> {
    shell.read_with(cx, |shell, _| shell.overlay())
}

pub fn cursor_thread(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> ThreadSummary {
    shell.read_with(cx, |shell, cx| {
        shell
            .thread_list()
            .read(cx)
            .selected_thread()
            .cloned()
            .expect("the cursor row is loaded")
    })
}

pub fn toasts(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Vec<String> {
    shell.read_with(cx, |shell, cx| {
        shell
            .toasts()
            .read(cx)
            .messages()
            .iter()
            .map(ToString::to_string)
            .collect()
    })
}

/// A request the engine accepted but has not finished: the test plays the
/// model by sending events, and can see whether it was cancelled.
#[derive(Clone)]
pub struct Held {
    pub request: AiRequest,
    pub events: Sender<AiEvent>,
    pub cancel: CancelToken,
}

impl Held {
    pub fn send(&self, event: AiEvent) {
        self.events.try_send(event).expect("the stream is open");
    }
    pub fn delta(&self, text: &str) {
        self.send(AiEvent::Delta {
            text: text.to_owned(),
        });
    }
}

type ScriptedTriage = (TriageAction, Vec<String>);

/// An `AiEngine` for tests. By default it answers like the demo engine,
/// synchronously. It records every request, can be switched to unavailable,
/// can hold requests open so streaming and cancelling can be observed, and
/// can be told which triage action to suggest.
#[derive(Clone)]
pub struct TestAi {
    pub requests: Arc<Mutex<Vec<AiRequest>>>,
    available: Arc<AtomicBool>,
    hold: Arc<AtomicBool>,
    pub held: Arc<Mutex<Vec<Held>>>,
    triage: Arc<Mutex<Option<ScriptedTriage>>>,
    search_query: Arc<Mutex<Option<String>>>,
    demo: Arc<DemoAi>,
}

pub const NOT_INSTALLED: &str =
    "Roder is not installed. Install it from https://roder.sh and try again.";

impl TestAi {
    pub fn new() -> Self {
        Self {
            requests: Arc::default(),
            available: Arc::new(AtomicBool::new(true)),
            hold: Arc::new(AtomicBool::new(false)),
            held: Arc::default(),
            triage: Arc::default(),
            search_query: Arc::default(),
            demo: Arc::new(DemoAi::instant()),
        }
    }
    pub fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::SeqCst);
    }
    /// Keep new requests open until the test finishes them.
    pub fn set_hold(&self, hold: bool) {
        self.hold.store(hold, Ordering::SeqCst);
    }
    pub fn suggest(&self, action: TriageAction, labels: &[&str]) {
        *self.triage.lock() = Some((action, labels.iter().map(|l| (*l).to_owned()).collect()));
    }
    /// The query every natural-language search is translated to.
    pub fn translate_to(&self, query: &str) {
        *self.search_query.lock() = Some(query.to_owned());
    }
    pub fn request_count(&self) -> usize {
        self.requests.lock().len()
    }
    pub fn last_request(&self) -> AiRequest {
        self.requests
            .lock()
            .last()
            .cloned()
            .expect("a request was made")
    }
    pub fn last_held(&self) -> Held {
        self.held.lock().last().cloned().expect("a request is held")
    }
}

impl AiEngine for TestAi {
    fn status(&self) -> AiStatus {
        if self.available.load(Ordering::SeqCst) {
            AiStatus::Available {
                version: "test".to_owned(),
            }
        } else {
            AiStatus::Unavailable {
                message: NOT_INSTALLED.to_owned(),
            }
        }
    }

    fn start(&self, request: AiRequest) -> rumomail_core::Result<AiStream> {
        self.requests.lock().push(request.clone());
        if !self.available.load(Ordering::SeqCst) {
            return Err(rumomail_core::Error::Ai(NOT_INSTALLED.to_owned()));
        }
        if self.hold.load(Ordering::SeqCst) {
            let (tx, rx) = async_channel::unbounded();
            let cancel = CancelToken::new();
            tx.try_send(AiEvent::Started).unwrap();
            self.held.lock().push(Held {
                request,
                events: tx,
                cancel: cancel.clone(),
            });
            return Ok(AiStream::new(rx, cancel));
        }
        let scripted = match &request.task {
            AiTask::Triage { .. } => {
                self.triage
                    .lock()
                    .clone()
                    .map(|(action, labels)| AiOutput::Triage {
                        suggestion: TriageSuggestion {
                            priority: TriagePriority::Low,
                            action,
                            labels,
                            reason: "Scripted by the test.".to_owned(),
                        },
                    })
            }
            AiTask::SearchQuery { .. } => self
                .search_query
                .lock()
                .clone()
                .map(|query| AiOutput::SearchQuery { query }),
            _ => None,
        };
        match scripted {
            Some(output) => {
                let (tx, rx) = async_channel::unbounded();
                tx.try_send(AiEvent::Started).unwrap();
                tx.try_send(AiEvent::Done { output }).unwrap();
                Ok(AiStream::new(rx, CancelToken::new()))
            }
            None => self.demo.start(request),
        }
    }
}
