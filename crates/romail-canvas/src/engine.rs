//! The engine facade the UI talks to: [`Canvas`].
//!
//! Every method is **blocking** (SQLite, process start) and is called from
//! GPUI's background executor, never from `render` or an action handler
//! directly. Changes reach the UI as [`CanvasEvent`]s over an
//! `async_channel` ([`Canvas::subscribe`]); like `ServiceEvent`s they are
//! invalidation hints plus small payloads for streaming.
//!
//! Implementations:
//! * [`CanvasEngine`]: the real one (SQLite store, Roder app-server agent,
//!   schedule). STUB (canvas-engine) where marked.
//! * [`crate::fake::FakeCanvas`]: in-memory store and a scripted agent, for
//!   `#[gpui::test]` view tests and `--demo` until the real agent is wired.

use crate::actions::{ActionId, StoredAction};
use crate::doc::{CanvasDoc, CanvasOp, DocId, LocalDay};
use romail_core::canvas::{CanvasConfig, CanvasToolHost};
use romail_core::service::MailService;
use romail_core::time::Timestamp;
use romail_core::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// One agent run (a briefing generation or one ask-in-place).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RunId(pub String);

impl RunId {
    pub fn mint() -> RunId {
        RunId(format!("run_{}", uuid::Uuid::new_v4().simple()))
    }
}

/// Why a run started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunKind {
    /// The daily briefing. `scheduled` = nobody asked (the schedule, or the
    /// first open of the day): unattended rules apply
    /// (`CanvasConfig::unattended_actions`).
    Briefing { day: LocalDay, scheduled: bool },
    /// "Regenerate" / "Update since last time" on a briefing the user asked
    /// for.
    Refresh { since: Option<Timestamp> },
    /// Ask-in-place: the user's words, answered after `anchor` (the `Ask`
    /// block the UI inserted).
    Ask {
        prompt: String,
        anchor: crate::doc::BlockId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Queued,
    Running,
    Done,
    Cancelled,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunInfo {
    pub id: RunId,
    pub doc: DocId,
    pub kind: RunKind,
    pub state: RunState,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    pub model: Option<String>,
    pub error: Option<String>,
}

/// Summary row for the day list / past days.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocSummary {
    pub id: DocId,
    pub kind: crate::doc::DocKind,
    pub title: String,
    pub updated_at: Timestamp,
    pub generated_at: Option<Timestamp>,
    /// "3 need you": the briefing's badge for the sidebar row.
    pub badge: Option<String>,
}

/// What changed. Payloads are small; the UI re-reads the document with
/// [`Canvas::doc`] on `DocChanged` unless the version it holds is current.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum CanvasEvent {
    DocChanged {
        doc: DocId,
        version: u64,
    },
    DocsListChanged,
    RunChanged {
        run: RunId,
        doc: DocId,
        state: RunState,
    },
    /// Streaming commentary for the run's status block (latest delta,
    /// already capped). Not persisted per delta; the status block holds the
    /// last value.
    RunProgress {
        run: RunId,
        doc: DocId,
        detail: String,
    },
    ActionRecorded {
        doc: DocId,
        action: ActionId,
    },
    /// The sidebar badge changed.
    BadgeChanged {
        badge: Option<String>,
    },
    /// The agent cannot run (Roder missing / signed out); `message` is for
    /// the empty state.
    AgentUnavailable {
        message: String,
    },
}

/// Where the engine keeps its files (`romail_core::config::Paths`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanvasPaths {
    /// `Paths::canvas_database_file()`.
    pub database: PathBuf,
    /// `Paths::canvas_workspaces_dir()`.
    pub workspaces: PathBuf,
    /// Private scratch for Roder's generated config dir (0700, swept on
    /// start).
    pub runtime: PathBuf,
}

impl CanvasPaths {
    pub fn from_paths(paths: &romail_core::config::Paths) -> CanvasPaths {
        CanvasPaths {
            database: paths.canvas_database_file(),
            workspaces: paths.canvas_workspaces_dir(),
            runtime: paths.canvas_dir().join("runtime"),
        }
    }
}

/// How the agent reaches Romail's MCP server (filled in by the app once the
/// server runs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpEndpoint {
    /// `http://127.0.0.1:<port>/mcp`.
    pub url: String,
    /// The `romail-mcp` stdio bridge binary (for Roder configs that only
    /// start local commands), if found next to the app binary.
    pub bridge: Option<PathBuf>,
}

/// What the engine needs from the rest of the app.
#[derive(Clone)]
pub struct CanvasDeps {
    pub service: Arc<dyn MailService>,
    /// Redacts one-time codes from mail text before it enters a prompt.
    pub code_scanner: Option<Arc<dyn romail_core::otp::OneTimeCodeScanner>>,
    pub ai: romail_core::config::AiConfig,
    pub mcp: Option<McpEndpoint>,
}

/// The UI-facing engine API. Blocking; call off the UI thread.
pub trait Canvas: Send + Sync + 'static {
    fn subscribe(&self) -> async_channel::Receiver<CanvasEvent>;
    /// Newest first: briefings (one per day) and pages.
    fn list_docs(&self, limit: usize) -> Result<Vec<DocSummary>>;
    fn doc(&self, id: &DocId) -> Result<Option<CanvasDoc>>;
    /// The briefing document for `day`, created empty if missing (no run is
    /// started).
    fn briefing_doc(&self, day: LocalDay) -> Result<CanvasDoc>;
    fn new_page(&self, title: &str) -> Result<CanvasDoc>;
    fn delete_doc(&self, id: &DocId) -> Result<()>;
    /// Apply the user's edits (`Author::User`). Returns the new version.
    fn apply_user_ops(&self, doc: &DocId, ops: Vec<CanvasOp>) -> Result<u64>;
    /// Start (or queue) a run. Never blocks on the model.
    fn start_run(&self, doc: &DocId, kind: RunKind) -> Result<RunId>;
    fn cancel_run(&self, run: &RunId) -> Result<()>;
    fn runs(&self, doc: &DocId) -> Result<Vec<RunInfo>>;
    fn actions(&self, doc: &DocId) -> Result<Vec<StoredAction>>;
    /// One-key undo of an action-log entry.
    fn undo_action(&self, action: ActionId) -> Result<()>;
    /// The tool host the app hands to the MCP server
    /// (`McpHost::canvas_tools`).
    fn tool_host(&self) -> Arc<dyn CanvasToolHost>;
    /// Resolve a presented MCP bearer token to the canvas principal
    /// (`McpHost::canvas_principal`). Constant-time comparison.
    fn principal_for_token(&self, token: &str) -> Option<romail_core::canvas::CanvasPrincipal>;
    /// Record that the user looked at the canvas (the "since last time"
    /// boundary of the next briefing).
    fn mark_seen(&self, at: Timestamp) -> Result<()>;
    fn config(&self) -> CanvasConfig;
    fn set_config(&self, config: CanvasConfig) -> Result<()>;
    /// Stop the agent process and the schedule (app quit).
    fn shutdown(&self);
}

/// The real engine. STUB (canvas-engine): opening works (paths are
/// validated) but every operation answers `Error::unimplemented` until the
/// SQLite store, the Roder runtime and the schedule are built.
pub struct CanvasEngine {
    paths: CanvasPaths,
    config: parking_lot::Mutex<CanvasConfig>,
    deps: CanvasDeps,
    events: (
        async_channel::Sender<CanvasEvent>,
        async_channel::Receiver<CanvasEvent>,
    ),
}

impl CanvasEngine {
    /// Open the store (creating `canvas/`), sweep stale runtime dirs, start
    /// the schedule thread. Must not block for long: cold start never waits
    /// on the canvas (the app opens it after the first frame).
    pub fn open(
        paths: CanvasPaths,
        config: CanvasConfig,
        deps: CanvasDeps,
    ) -> Result<CanvasEngine> {
        Ok(CanvasEngine {
            paths,
            config: parking_lot::Mutex::new(config),
            deps,
            events: async_channel::unbounded(),
        })
    }

    pub fn paths(&self) -> &CanvasPaths {
        &self.paths
    }

    pub fn deps(&self) -> &CanvasDeps {
        &self.deps
    }
}

fn stub<T>(what: &str) -> Result<T> {
    Err(Error::unimplemented(&format!("canvas: {what}")))
}

impl Canvas for CanvasEngine {
    fn subscribe(&self) -> async_channel::Receiver<CanvasEvent> {
        self.events.1.clone()
    }
    fn list_docs(&self, _limit: usize) -> Result<Vec<DocSummary>> {
        stub("list_docs")
    }
    fn doc(&self, _id: &DocId) -> Result<Option<CanvasDoc>> {
        stub("doc")
    }
    fn briefing_doc(&self, _day: LocalDay) -> Result<CanvasDoc> {
        stub("briefing_doc")
    }
    fn new_page(&self, _title: &str) -> Result<CanvasDoc> {
        stub("new_page")
    }
    fn delete_doc(&self, _id: &DocId) -> Result<()> {
        stub("delete_doc")
    }
    fn apply_user_ops(&self, _doc: &DocId, _ops: Vec<CanvasOp>) -> Result<u64> {
        stub("apply_user_ops")
    }
    fn start_run(&self, _doc: &DocId, _kind: RunKind) -> Result<RunId> {
        stub("start_run")
    }
    fn cancel_run(&self, _run: &RunId) -> Result<()> {
        stub("cancel_run")
    }
    fn runs(&self, _doc: &DocId) -> Result<Vec<RunInfo>> {
        stub("runs")
    }
    fn actions(&self, _doc: &DocId) -> Result<Vec<StoredAction>> {
        stub("actions")
    }
    fn undo_action(&self, _action: ActionId) -> Result<()> {
        stub("undo_action")
    }
    fn tool_host(&self) -> Arc<dyn CanvasToolHost> {
        Arc::new(crate::tools::StubToolHost)
    }
    fn principal_for_token(&self, _token: &str) -> Option<romail_core::canvas::CanvasPrincipal> {
        None
    }
    fn mark_seen(&self, _at: Timestamp) -> Result<()> {
        stub("mark_seen")
    }
    fn config(&self) -> CanvasConfig {
        self.config.lock().clone()
    }
    fn set_config(&self, config: CanvasConfig) -> Result<()> {
        *self.config.lock() = config;
        Ok(())
    }
    fn shutdown(&self) {
        self.events.0.close();
    }
}
