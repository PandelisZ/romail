//! `roder app-server --listen stdio://` client. Protocol as observed with
//! Roder 0.7.6 (`crates/romail-ai/RODER.md`, section 6): newline-delimited
//! JSON-RPC 2.0.
//!
//! ```text
//! -> initialize {}                                   <- {backend, provider, model, cwd}
//! -> workspace/list {}                               <- {workspaces:[{id, roots:[{id,path}], defaultRootId}]}
//! -> thread/start {cwd, ephemeral, workspaceId, rootId}   (cwd must be the root or a child)
//! -> turn/start {threadId, prompt}                   <- {turnId}
//! <- item/agentMessage/delta {threadId, turnId, event:{itemId, delta:{type:"agentMessageText", delta}}}
//! <- item/started / item/completed (toolExecution items: tool_name, payload.command, …)
//! <- thread/approvalRequested {…}  -> thread/resolve_approval {approvalId, approved:true}
//! -> turn/interrupt {threadId, turnId}
//! <- turn/completed {threadId, turn:{id, status}}
//! ```
//!
//! STUB (canvas-engine): [`RoderAppServer::start`] refuses. To verify while
//! building (and record in `RODER.md`): the config keys that register an MCP
//! server (`[mcp_servers.<name>]` with `url` + `headers`, or `command` + `env`
//! for the `romail-mcp` bridge; Roder also reads `.mcp.json` `mcpServers`),
//! the tool allow-list names, that `accept_all` never waits for an approval
//! in app-server mode, and the exact item shapes for shell output.

use super::{AgentAvailability, AgentEvent, AgentRuntime, TurnRequest};
use crate::engine::RunId;
use romail_core::{Error, Result};
use std::path::PathBuf;

/// JSON-RPC method names used by the client.
pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const WORKSPACE_LIST: &str = "workspace/list";
    pub const THREAD_START: &str = "thread/start";
    pub const TURN_START: &str = "turn/start";
    pub const TURN_INTERRUPT: &str = "turn/interrupt";
    pub const RESOLVE_APPROVAL: &str = "thread/resolve_approval";
    pub const MODEL_LIST: &str = "model/list";
    pub const PROVIDERS_LIST: &str = "providers/list";
    // notifications
    pub const AGENT_DELTA: &str = "item/agentMessage/delta";
    pub const ITEM_STARTED: &str = "item/started";
    pub const ITEM_COMPLETED: &str = "item/completed";
    pub const APPROVAL_REQUESTED: &str = "thread/approvalRequested";
    pub const TURN_COMPLETED: &str = "turn/completed";
}

/// Tools Roder may offer the canvas agent (besides `mcp__romail__*`).
/// Desktop automation, sub-agents and media tools are left out.
pub const RODER_TOOL_ALLOWLIST: &[&str] = &[
    "shell",
    "exec_command",
    "write_stdin",
    "read_file",
    "list_dir",
    "grep",
    "glob",
    "apply_patch",
    "update_plan",
];

/// How to start the app-server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoderLaunch {
    pub roder: PathBuf,
    /// `CanvasPaths::workspaces` (the app-server's root).
    pub root: PathBuf,
    /// Private generated config dir (0700) for this process.
    pub config_dir: PathBuf,
    /// The user's Roder data dir (`RoderHome`), for the sign-in only.
    pub data_dir: PathBuf,
    pub model: Option<String>,
    pub web_search: bool,
    /// `canvas_*` + mail tools endpoint and this process's canvas token.
    pub mcp: Option<(crate::engine::McpEndpoint, String)>,
}

impl std::fmt::Debug for RoderAppServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the launch spec: it holds the canvas token.
        f.debug_struct("RoderAppServer").finish_non_exhaustive()
    }
}

/// The long-lived app-server process. STUB (canvas-engine).
pub struct RoderAppServer {
    _launch: RoderLaunch,
}

impl RoderAppServer {
    pub fn start(launch: RoderLaunch) -> Result<RoderAppServer> {
        let _ = launch;
        Err(Error::unimplemented("canvas: Roder app-server runtime"))
    }
}

impl AgentRuntime for RoderAppServer {
    fn status(&self) -> AgentAvailability {
        AgentAvailability::Failed {
            message: "The canvas agent is not built yet".into(),
        }
    }
    fn start_turn(&self, _request: TurnRequest) -> Result<async_channel::Receiver<AgentEvent>> {
        Err(Error::unimplemented("canvas: start_turn"))
    }
    fn interrupt(&self, _run: &RunId) -> Result<()> {
        Err(Error::unimplemented("canvas: interrupt"))
    }
    fn shutdown(&self) {}
}
