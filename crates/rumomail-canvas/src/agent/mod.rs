//! The canvas agent runtime: Roder's app-server over stdio.
//!
//! ```text
//! CanvasEngine ──(AgentRuntime::start_turn)──▶ RoderAppServer ──stdio JSON-RPC──▶ roder app-server
//!      ▲                                            │                                  │
//!      │ AgentEvent (deltas, tool items, done)      │                                  │ MCP over HTTP
//!      └────────────────────────────────────────────┘                                  ▼ (bearer tokens)
//!                                                                      RumoMail MCP server, canvas profile:
//!                                                                      mail tools + canvas_emit/status/context
//! ```
//!
//! Everything below was checked against Roder 0.7.6 on this machine
//! (`crates/rumomail-ai/RODER.md`, section 6):
//!
//! * One `roder app-server --listen stdio:// --mode accept_all` process per
//!   app session, started lazily on the first run and stopped after 10 idle
//!   minutes or at quit. Runs are serialised (one turn at a time); a second
//!   request queues. Every run gets its **own ephemeral thread** with
//!   `cwd` = the document's workspace, a per-thread tool allow-list and a
//!   per-thread MCP bearer token (`mcpAuthToken`), so each MCP call is
//!   attributed to its run.
//! * Process environment: built from scratch ([`roder::canvas_env`]): HOME,
//!   a fixed PATH, locale, proxies, `RODER_CONFIG_DIR` = a private generated
//!   config dir and `RODER_DATA_DIR` = the user's Roder data dir (sign-in),
//!   `SHELL=/bin/zsh` with `ZDOTDIR` pointing at an empty private folder so
//!   the user's shell profile (which may export tokens) is not read. **No
//!   RumoMail secret, app password, OAuth token or one-time code is ever in
//!   the environment or the config**, and no `*_API_KEY` variable of the
//!   app is passed on; the only credentials RumoMail creates are the canvas
//!   MCP tokens, minted per process and per run, held in memory and revoked
//!   when the run / process ends.
//! * Tools: Roder's shell/file tools ([`roder::RODER_TOOL_ALLOWLIST`]) with
//!   `path_scope = "workspace"`, the RumoMail MCP server (`mcp__rumomail__*`),
//!   no desktop automation, no sub-agents, web search per
//!   `CanvasConfig::web_search`. Policy `accept_all`: no approval is ever
//!   asked; should Roder emit `thread/approvalRequested` anyway it is
//!   answered `approved: true` at once and never shown (user decision: no
//!   approval prompts). This is the opposite of the Assistant's sandbox
//!   (`rumomail-ai`, no tools at all), which stays as it is.
//! * Read-only runs (the scheduled briefing while `unattended_actions` is
//!   off) get a per-thread allow-list of read-only mail tools and the canvas
//!   tools only (no shell, no file tools), and their MCP token resolves to an
//!   unattended principal, so the MCP server refuses writes too.
//! * Working directory: each document has its own workspace
//!   (`canvas/workspaces/<doc-id>/`, [`crate::workspace`]); the app-server's
//!   root and cwd is `canvas/workspaces/`.
//! * Optional hardening: the app-server runs under `sandbox-exec` with a
//!   profile denying RumoMail's data directories except the workspaces and the
//!   private runtime folder ([`roder::sandbox_profile`]), and refusing
//!   RumoMail's own executables, LaunchServices, `launchctl`, Apple events
//!   and the pasteboard; children inherit it.
//! * Credentials: the per-process session token (in `mcp.json`, deleted once
//!   `initialize` has answered) only discovers tools; every `tools/call`
//!   needs a run's own token (`rumomail_core::canvas::canvas_may_call`).
//! * Cancellation: `turn/interrupt` (observed: the turn completes as
//!   `interrupted` within ~20 ms and Roder kills the running command's
//!   process group), then a process-group kill after 2 s; a run also ends at
//!   `CanvasConfig::run_timeout_secs`.
//! * Streaming: `item/agentMessage/delta` → [`AgentEvent::Commentary`];
//!   `canvas_emit` writes blocks as they arrive (through MCP, on the MCP
//!   worker thread); `toolExecution` items → [`AgentEvent::Tool`] → the
//!   actions log.

pub mod context;
pub mod prompt;
pub mod roder;

use crate::engine::RunId;
use rumomail_core::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// One turn to run.
#[derive(Clone, PartialEq, Eq)]
pub struct TurnRequest {
    pub run: RunId,
    /// The document's workspace folder (the turn's `cwd`).
    pub workspace: PathBuf,
    /// Standing instructions, guardrails and the block vocabulary (the
    /// thread's developer slot).
    pub developer_instructions: String,
    /// The turn prompt: context (already fenced) + the user's words.
    pub prompt: String,
    /// `backend/provider/model` or `provider/model`; `None` = Roder's
    /// default.
    pub model: Option<String>,
    /// Scheduled run while `unattended_actions` is off: no shell or file
    /// tools and read-only mail tools.
    pub read_only: bool,
    /// The run's MCP bearer token (thread-scoped), when MCP is connected.
    pub mcp_token: Option<String>,
}

impl std::fmt::Debug for TurnRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the token (or the prompt, which holds mail text).
        f.debug_struct("TurnRequest")
            .field("run", &self.run)
            .field("workspace", &self.workspace)
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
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
    /// The complete text of a finished assistant message.
    Message {
        run: RunId,
        text: String,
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
    /// `shell`, `exec_command`, `apply_patch`, `mcp__rumomail__archive`, …
    pub tool: String,
    /// The command line / path, as Roder reports it.
    pub detail: String,
    pub done: bool,
    /// The tool failed (Roder's `status: "failed"`), e.g. a path outside the
    /// workspace.
    pub failed: bool,
    pub exit_code: Option<i32>,
    pub output: Option<String>,
    pub duration_ms: Option<u64>,
}

impl ToolItem {
    /// An MCP tool of RumoMail's server (recorded by the MCP server, not from
    /// Roder's stream).
    pub fn is_rumomail_mcp(&self) -> bool {
        self.tool.starts_with("mcp__rumomail__")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed { final_text: String },
    Interrupted,
    Failed { message: String },
}

/// Where a runtime delivers a turn's events. Called from the runtime's
/// reader thread; must not block.
pub type EventSink = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// The runtime behind the engine (real: [`roder::RoderAppServer`]).
/// Blocking; called from the engine's worker thread.
pub trait AgentRuntime: Send + Sync + 'static {
    /// "Signed in with Codex", or why the agent cannot run. May spawn a
    /// short probe; the result is cached.
    fn status(&self) -> AgentAvailability;
    /// Whether RumoMail's MCP server is wired in (mail and canvas tools).
    fn mail_tools(&self) -> bool;
    /// Start a turn; events go to `sink` until [`AgentEvent::Finished`].
    fn start_turn(&self, request: TurnRequest, sink: EventSink) -> Result<()>;
    /// Ask the running turn of `run` to stop (`turn/interrupt`).
    fn interrupt(&self, run: &RunId) -> Result<()>;
    /// Stop the process now (after an interrupt that did not finish, or when
    /// idle); the next turn starts a new one.
    fn stop(&self);
    /// If `presented` is the running process's session token (used by Roder
    /// for MCP tool discovery), the session id. Constant-time comparison.
    fn session_for_token(&self, presented: &str) -> Option<String>;
    /// The running process's session id, if one runs.
    fn current_session(&self) -> Option<String> {
        None
    }
    /// Whether the process runs under `sandbox-exec`.
    fn sandboxed(&self) -> bool {
        false
    }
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

impl AgentAvailability {
    pub fn is_ready(&self) -> bool {
        matches!(self, AgentAvailability::Ready { .. })
    }

    /// One sentence for the empty state and the fallback briefing.
    pub fn message(&self) -> String {
        match self {
            AgentAvailability::Ready { provider, .. } => {
                format!("The canvas agent is ready ({provider}).")
            }
            AgentAvailability::NotInstalled => "Roder is not installed, so the canvas agent cannot run. Install it from https://roder.sh and sign in.".into(),
            AgentAvailability::SignedOut { provider } => format!(
                "Roder is not signed in{}, so the canvas agent cannot run.",
                provider
                    .as_deref()
                    .map(|p| format!(" to {p}"))
                    .unwrap_or_default()
            ),
            AgentAvailability::Failed { message } => format!("The canvas agent cannot run: {message}"),
        }
    }
}

/// Compare two secrets without an early exit on the first difference.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// A fresh random credential (two v4 UUIDs: 244 random bits from the OS).
pub fn mint_token(prefix: &str) -> String {
    format!(
        "{prefix}{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_and_compared_in_full() {
        let a = mint_token("rc_");
        let b = mint_token("rc_");
        assert_ne!(a, b);
        assert_eq!(a.len(), 3 + 64);
        assert!(constant_time_eq(&a, &a.clone()));
        assert!(!constant_time_eq(&a, &b));
        assert!(!constant_time_eq(&a, &a[..a.len() - 1]));
        assert!(!constant_time_eq("", &a));
        let request = TurnRequest {
            run: RunId("r".into()),
            workspace: "/w".into(),
            developer_instructions: String::new(),
            prompt: "mail text".into(),
            model: None,
            read_only: false,
            mcp_token: Some(a.clone()),
        };
        let debug = format!("{request:?}");
        assert!(!debug.contains(&a) && !debug.contains("mail text"));
    }
}
