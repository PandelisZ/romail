//! The canvas agent runtime: Roder's app-server over stdio.
//!
//! ```text
//! CanvasEngine ──(AgentRuntime::start_turn)──▶ RoderAppServer ──stdio JSON-RPC──▶ roder app-server
//!      ▲                                            │                                  │
//!      │ AgentEvent (deltas, tool items, done)      │                                  │ MCP (HTTP or the
//!      └────────────────────────────────────────────┘                                  ▼ romail-mcp bridge)
//!                                                                      Romail MCP server, canvas profile:
//!                                                                      mail tools + canvas_emit/status/context
//! ```
//!
//! * One `roder app-server --listen stdio://` process per app session,
//!   started lazily on the first run and stopped after 10 idle minutes or
//!   at quit. Runs are serialised (one turn at a time); a second request
//!   queues.
//! * Process environment: built from scratch like `romail_ai::sandbox`
//!   (HOME, fixed PATH, locale, proxies) plus `RODER_CONFIG_DIR` = a private
//!   generated config dir under `CanvasPaths::runtime` and `RODER_DATA_DIR` =
//!   the user's Roder data dir (sign-in). **No Romail secret, app password,
//!   OAuth token or one-time code is ever in the environment or the config**;
//!   the only credential is the canvas session's MCP token, minted for this
//!   process, held in memory by the engine and revoked when it exits.
//! * Tools: Roder's shell/file tools (shell, exec_command, read_file,
//!   apply_patch, grep, …) with `path_scope = "workspace"`, the Romail MCP
//!   server (`mcp__romail__*`), no desktop automation (`cua.enabled = false`),
//!   no sub-agents, web search per `CanvasConfig::web_search`. Approval
//!   requests never block: the policy is `accept_all` and any
//!   `thread/approvalRequested` is answered `approved: true` (user decision:
//!   no approval prompts). This is the opposite of the Assistant's sandbox
//!   (`romail-ai`, no tools at all), which stays as it is.
//! * Working directory: each document has its own workspace
//!   (`canvas/workspaces/<doc-id>/`, [`crate::workspace`]); the app-server's
//!   root is `canvas/workspaces/` and each thread starts with `cwd` = the
//!   document's folder.
//! * Cancellation: `turn/interrupt` (observed to work), then a process-group
//!   kill after 2 s; a run also ends at `CanvasConfig::run_timeout_secs`.
//! * Streaming: `item/agentMessage/delta` → `AgentEvent::Commentary` (shown in
//!   the run's status block, capped); `canvas_emit` writes blocks as they
//!   arrive (through MCP, on the MCP worker thread); `toolExecution` items →
//!   `AgentEvent::Tool` → the actions log.

pub mod context;
pub mod prompt;
pub mod roder;

use crate::engine::RunId;
use romail_core::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// One turn to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnRequest {
    pub run: RunId,
    /// The document's workspace folder (the turn's `cwd`).
    pub workspace: PathBuf,
    /// Standing instructions + context (already fenced) + the user's words.
    pub prompt: String,
    pub model: Option<String>,
    /// Scheduled run while `unattended_actions` is off: the engine has told
    /// the MCP server (via the principal) and Roder gets no shell tools.
    pub read_only: bool,
}

/// What a turn reports while it runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    Started {
        run: RunId,
    },
    /// Assistant text delta (commentary or final answer).
    Commentary {
        run: RunId,
        delta: String,
        final_answer: bool,
    },
    /// A Roder tool item started or finished (shell, file, MCP).
    Tool {
        run: RunId,
        item: ToolItem,
    },
    Finished {
        run: RunId,
        outcome: TurnOutcome,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolItem {
    pub id: String,
    /// `shell`, `exec_command`, `apply_patch`, `mcp__romail__archive`, …
    pub tool: String,
    /// The command line / path, as Roder reports it.
    pub detail: String,
    pub done: bool,
    pub exit_code: Option<i32>,
    pub output: Option<String>,
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed { final_text: String },
    Interrupted,
    Failed { message: String },
}

/// The runtime behind the engine (real: [`roder::RoderAppServer`]; tests: a
/// scripted fake). Blocking; events arrive on the returned channel.
pub trait AgentRuntime: Send + Sync + 'static {
    /// "Signed in with Codex", or why the agent cannot run.
    fn status(&self) -> AgentAvailability;
    fn start_turn(&self, request: TurnRequest) -> Result<async_channel::Receiver<AgentEvent>>;
    fn interrupt(&self, run: &RunId) -> Result<()>;
    fn shutdown(&self);
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentAvailability {
    Ready {
        provider: String,
        model: Option<String>,
    },
    NotInstalled,
    SignedOut {
        provider: Option<String>,
    },
    Failed {
        message: String,
    },
}
