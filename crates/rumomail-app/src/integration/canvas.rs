//! The Canvas engine in the service stack (`docs/CANVAS.md`, round 4).
//!
//! ```text
//! Backend::start ─ McpRuntime::apply (listener for the canvas profile)
//!                └ open_engine ─ CanvasEngine (SQLite, schedule, Roder app-server)
//!                                   │ McpEndpoint = the listener's loopback URL
//!                                   └ McpRuntime::set_canvas (token → principal)
//! ```
//!
//! The engine opens on the start-up thread after the window has painted, so
//! it never costs cold start; the UI installs it when it arrives
//! ([`crate::ui::canvas::install`]).
//!
//! `--demo` uses the real engine with the user's own Roder when Roder is
//! installed and signed in, on the demo mailboxes only (its own data
//! directory, the demo MCP listener). Otherwise, and in automation runs
//! (`--screenshot`, `--perf-report`, `--keys`) where the result has to be
//! reproducible, it uses [`FakeCanvas`] with a scripted briefing that says,
//! in its first block, that it is a demo written without a model.

use rumomail_canvas::agent::AgentAvailability;
use rumomail_canvas::engine::{CanvasDeps, CanvasPaths, McpEndpoint};
use rumomail_canvas::fake::FakeCanvas;
use rumomail_canvas::{Canvas, CanvasEngine};
use rumomail_core::Result;
use rumomail_core::config::AppConfig;
use rumomail_core::otp::OneTimeCodeScanner;
use rumomail_core::service::MailService;
use std::sync::Arc;

/// Which canvas `--demo` shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DemoCanvas {
    /// The real engine when Roder is ready, else the scripted one.
    #[default]
    Agent,
    /// Always the scripted engine (automation, `RUMOMAIL_DEMO_CANVAS=scripted`).
    Scripted,
}

impl DemoCanvas {
    /// `RUMOMAIL_DEMO_CANVAS=scripted|fake` forces the scripted canvas.
    pub fn from_env(automation: bool, env: impl Fn(&str) -> Option<String>) -> DemoCanvas {
        match env("RUMOMAIL_DEMO_CANVAS").as_deref().map(str::trim) {
            Some("scripted" | "fake" | "demo") => return DemoCanvas::Scripted,
            // Even in an automation run (checking the real agent).
            Some("agent" | "roder") => return DemoCanvas::Agent,
            _ => {}
        }
        if automation {
            DemoCanvas::Scripted
        } else {
            DemoCanvas::Agent
        }
    }
}

/// The canvas the app runs.
#[derive(Clone)]
pub enum CanvasHandle {
    Engine(Arc<CanvasEngine>),
    /// `--demo` without a usable Roder: scripted, labelled as a demo.
    Scripted(Arc<FakeCanvas>),
}

impl CanvasHandle {
    pub fn canvas(&self) -> Arc<dyn Canvas> {
        match self {
            CanvasHandle::Engine(engine) => engine.clone(),
            CanvasHandle::Scripted(fake) => fake.clone(),
        }
    }

    pub fn engine(&self) -> Option<&Arc<CanvasEngine>> {
        match self {
            CanvasHandle::Engine(engine) => Some(engine),
            CanvasHandle::Scripted(_) => None,
        }
    }

    pub fn is_scripted(&self) -> bool {
        matches!(self, CanvasHandle::Scripted(_))
    }
}

/// The endpoint the agent's Roder is configured with.
pub fn endpoint(url: Option<String>) -> Option<McpEndpoint> {
    url.map(|url| {
        let bridge = super::mcp::bridge_path();
        McpEndpoint {
            url,
            bridge: bridge.exists().then_some(bridge),
        }
    })
}

/// Open the real engine on `config`'s data directory. Blocking (opens the
/// canvas database); call off the UI thread. Starts its schedule thread,
/// which may begin the day's briefing at once.
pub fn open_engine(
    config: &AppConfig,
    service: Arc<dyn MailService>,
    scanner: Option<Arc<dyn OneTimeCodeScanner>>,
    mcp_url: Option<String>,
) -> Result<Arc<CanvasEngine>> {
    let engine = CanvasEngine::open(
        CanvasPaths::from_paths(&config.paths),
        config.canvas.clone(),
        CanvasDeps {
            service,
            code_scanner: scanner,
            ai: config.ai.clone(),
            mcp: endpoint(mcp_url),
        },
    )?;
    Ok(Arc::new(engine))
}

/// Whether the real agent can run: Roder is found, answers and has a
/// provider (a short probe; no files are written). Blocking.
pub fn agent_ready(config: &AppConfig) -> bool {
    use rumomail_canvas::agent::AgentRuntime as _;
    use rumomail_canvas::agent::roder::{RoderAppServer, RoderLaunch};
    let paths = CanvasPaths::from_paths(&config.paths);
    let probe = RoderAppServer::new(RoderLaunch {
        roder: None,
        ai: config.ai.clone(),
        root: paths.workspaces,
        runtime_dir: paths.runtime,
        roder_home: None,
        web_search: false,
        mcp: None,
        protected: Vec::new(),
    });
    matches!(probe.status(), AgentAvailability::Ready { .. })
}

/// The scripted demo canvas, seeded from the demo mail cache; its asks are
/// answered from the demo mail and what it does goes through `service`.
/// Blocking.
pub fn scripted_demo(
    store: Arc<dyn rumomail_core::store::MailStore>,
    service: Option<Arc<dyn MailService>>,
) -> Arc<FakeCanvas> {
    let fake = Arc::new(FakeCanvas::new());
    let day = crate::ui::canvas::model::today();
    if let Err(error) = crate::ui::canvas::demo::seed(&fake, store.as_ref(), day) {
        tracing::warn!(%error, "canvas demo: seeding failed");
    }
    // After seeding: its default scripts would drop the responder.
    crate::ui::canvas::demo::script_asks(&fake, store, service);
    if let Err(error) = label_as_demo(&fake, day) {
        tracing::warn!(%error, "canvas demo: label not added");
    }
    fake
}

/// What the first block of the scripted demo briefing says.
pub const DEMO_NOTICE: &str = "This briefing was written by a scripted stand-in, not by an AI \
     model: it is the demo's sample. With Roder installed and signed in, RumoMail writes \
     your briefing with your own subscription.";

/// Put the notice at the top of the day's scripted briefing.
fn label_as_demo(fake: &FakeCanvas, day: rumomail_canvas::LocalDay) -> Result<()> {
    use rumomail_canvas::blocks::{Block, CanvasIcon, Span, Tone};
    use rumomail_canvas::doc::Position;
    let doc = fake.briefing_doc(day)?;
    fake.apply_user_ops(
        &doc.id,
        vec![rumomail_canvas::CanvasOp::Insert {
            position: Position::Start,
            blocks: vec![(
                None,
                Block::Callout {
                    tone: Tone::Neutral,
                    icon: Some(CanvasIcon::Info),
                    title: vec![Span::plain("Demo briefing")],
                    text: vec![Span::plain(DEMO_NOTICE)],
                },
            )],
        }],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automation_and_the_variable_force_the_scripted_demo() {
        let none = |_: &str| None;
        assert_eq!(DemoCanvas::from_env(false, none), DemoCanvas::Agent);
        assert_eq!(DemoCanvas::from_env(true, none), DemoCanvas::Scripted);
        let scripted = |_: &str| Some("scripted".to_owned());
        assert_eq!(DemoCanvas::from_env(false, scripted), DemoCanvas::Scripted);
        let agent = |_: &str| Some("agent".to_owned());
        assert_eq!(DemoCanvas::from_env(false, agent), DemoCanvas::Agent);
        assert_eq!(
            DemoCanvas::from_env(true, agent),
            DemoCanvas::Agent,
            "forced, also in an automation run"
        );
        let other = |_: &str| Some("other".to_owned());
        assert_eq!(DemoCanvas::from_env(true, other), DemoCanvas::Scripted);
    }
}
