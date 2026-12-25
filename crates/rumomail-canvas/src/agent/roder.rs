//! `roder app-server --listen stdio://` client. Protocol as observed with
//! Roder 0.7.6 (`crates/rumomail-ai/RODER.md`, section 6): newline-delimited
//! JSON-RPC 2.0.
//!
//! ```text
//! -> initialize {}                                   <- {backend, provider, model, cwd}
//! -> workspace/list {}                               <- {workspaces:[{id, roots:[{id,path}], defaultRootId}]}
//! -> thread/start {cwd, workspaceId, rootId, ephemeral, toolAllowlist,
//!                  developerInstructions, mcpAuthToken, model?, modelProvider?}
//!                                                    <- {thread:{id,…}}  (+ thread/started)
//! -> turn/start {threadId, prompt, mcpAuthToken}     <- {turnId}
//! <- item/agentMessage/delta {threadId, turnId, event:{itemId, delta:{type:"agentMessageText", delta, phase}}}
//! <- item/started / item/completed {threadId, event:{item:{type:"toolExecution", id, toolName, input, status, output|error}}}
//! <- item/completed {event:{item:{type:"agentMessage", text, phase:"commentary"|"final_answer"}}}
//! <- thread/approvalRequested {threadId, approvalId, toolName}   (only outside accept_all)
//! -> thread/resolve_approval {approvalId, approved:true}
//! -> turn/interrupt {threadId, turnId}
//! <- turn/completed {threadId, turn:{id, status:"completed"|"interrupted"|…, usage}}
//! ```
//!
//! MCP servers are discovered at process start from `<RODER_CONFIG_DIR>/mcp.json`
//! (`mcpServers.<name>.url` + `headers.Authorization`, streamable HTTP; the
//! `command` form is skipped by Roder) and from `.mcp.json` in the process's
//! working directory (removed before every start, see [`Proc::spawn`]). The
//! configured credential (the per-process session token) is used for
//! discovery only (RumoMail refuses `tools/call` with it, and `mcp.json` is
//! deleted once `initialize` has answered); tool calls of a thread carry its
//! `mcpAuthToken`. Tool names are
//! `mcp__<server>__<tool>`; `[tools] allowlist` and the per-thread
//! `toolAllowlist` match names exactly.

use super::{
    AgentAvailability, AgentEvent, AgentRuntime, EventSink, ToolItem, TurnOutcome, TurnRequest,
    constant_time_eq, mint_token,
};
use crate::engine::{McpEndpoint, RunId};
use parking_lot::Mutex;
use rumomail_ai::RoderHome;
use rumomail_core::config::AiConfig;
use rumomail_core::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// JSON-RPC method names used by the client.
pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const WORKSPACE_LIST: &str = "workspace/list";
    pub const THREAD_START: &str = "thread/start";
    pub const TURN_START: &str = "turn/start";
    pub const TURN_INTERRUPT: &str = "turn/interrupt";
    pub const RESOLVE_APPROVAL: &str = "thread/resolve_approval";
    // notifications
    pub const AGENT_DELTA: &str = "item/agentMessage/delta";
    pub const ITEM_STARTED: &str = "item/started";
    pub const ITEM_COMPLETED: &str = "item/completed";
    pub const APPROVAL_REQUESTED: &str = "thread/approvalRequested";
    pub const TURN_COMPLETED: &str = "turn/completed";
}

/// The MCP server's name in Roder's config (tools are `mcp__rumomail__<tool>`).
pub const MCP_SERVER_NAME: &str = "rumomail";

/// Roder's own tools the canvas agent gets (besides `mcp__rumomail__*`):
/// shell and file tools. Desktop automation, sub-agents, media, goals, user
/// input requests and plan-mode exits are left out. Names checked against
/// `tools/list` of Roder 0.7.6.
pub const RODER_TOOL_ALLOWLIST: &[&str] = &[
    "shell",
    "exec_command",
    "write_stdin",
    "read_file",
    "list_files",
    "grep",
    "glob",
    "write_file",
    "edit",
    "multi_edit",
    "apply_patch",
    "update_plan",
];

/// The whole allow-list of a run that may use no tool (read-only and no
/// MCP server): a tool without side effects, so the list is never empty
/// (an empty list could read as "no filter").
pub const NO_TOOLS: &str = "update_plan";

/// Keys copied from the user's Roder config: which model to talk to and how
/// to reach it. Everything else (policy, tools, extensions, MCP servers,
/// hooks, automation) is replaced. Same list as `rumomail_ai::sandbox`.
const INHERITED_KEYS: &[&str] = &[
    "backend",
    "provider",
    "model",
    "reasoning",
    "providers",
    "models",
    "model_profiles",
];

/// Environment variables passed through to Roder (and so to the agent's
/// shell) besides the ones set here. Deliberately **not** `*_API_KEY`: the
/// agent has a shell, and Roder reads provider keys from its own config.
const PASSTHROUGH_ENV: &[&str] = &[
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// The PATH of the app-server (and, after `/etc/zprofile`, of its shell).
pub const AGENT_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

pub fn mcp_tool_name(tool: &str) -> String {
    format!("mcp__{MCP_SERVER_NAME}__{tool}")
}

fn canvas_tool_names() -> Vec<String> {
    crate::tools::specs().into_iter().map(|s| s.name).collect()
}

/// The process-wide `[tools] allowlist`.
pub fn process_allowlist(mail_tools: bool) -> Vec<String> {
    let mut out: Vec<String> = RODER_TOOL_ALLOWLIST.iter().map(|t| t.to_string()).collect();
    if mail_tools {
        out.extend(
            rumomail_core::canvas::CANVAS_MAIL_TOOLS
                .iter()
                .map(|t| mcp_tool_name(t)),
        );
        out.extend(canvas_tool_names().iter().map(|t| mcp_tool_name(t)));
    }
    out
}

/// The per-thread allow-list of one run.
pub fn thread_allowlist(read_only: bool, mail_tools: bool) -> Vec<String> {
    let mut out = Vec::new();
    if !read_only {
        out.extend(RODER_TOOL_ALLOWLIST.iter().map(|t| t.to_string()));
    }
    if mail_tools {
        let mail = if read_only {
            rumomail_core::canvas::CANVAS_UNATTENDED_MAIL_TOOLS
        } else {
            rumomail_core::canvas::CANVAS_MAIL_TOOLS
        };
        out.extend(mail.iter().map(|t| mcp_tool_name(t)));
        out.extend(canvas_tool_names().iter().map(|t| mcp_tool_name(t)));
    }
    if out.is_empty() {
        out.push(NO_TOOLS.into());
    }
    out
}

/// The generated `config.toml` of the canvas app-server.
pub fn generated_config(user_config: Option<&str>, web_search: bool, mail_tools: bool) -> String {
    let user: toml::Table = user_config
        .and_then(|text| text.parse().ok())
        .unwrap_or_default();
    let mut out = toml::Table::new();
    for key in INHERITED_KEYS {
        if let Some(value) = user.get(*key) {
            out.insert((*key).to_string(), value.clone());
        }
    }
    out.insert("process_extensions".into(), toml::Value::Array(Vec::new()));
    let mut auto_approve = toml::Table::new();
    // (`accept_edits` is an alias of `accept_all`; naming both is an error.)
    // Only modes every Roder version knows: 0.7.45 has no `plan`.
    for mode in ["default", "accept_all", "bypass"] {
        auto_approve.insert(mode.into(), toml::Value::Array(Vec::new()));
    }
    let mut policy = toml::Table::new();
    policy.insert("default".into(), "accept_all".into());
    policy.insert("warn_on_bypass".into(), true.into());
    policy.insert("auto_approve".into(), toml::Value::Table(auto_approve));
    out.insert("policy_modes".into(), toml::Value::Table(policy));
    let mut tools = toml::Table::new();
    tools.insert(
        "allowlist".into(),
        toml::Value::Array(
            process_allowlist(mail_tools)
                .into_iter()
                .map(toml::Value::String)
                .collect(),
        ),
    );
    tools.insert("path_scope".into(), "workspace".into());
    tools.insert("shell".into(), "/bin/zsh".into());
    out.insert("tools".into(), toml::Value::Table(tools));
    let mut web = toml::Table::new();
    web.insert(
        "mode".into(),
        if web_search { "live" } else { "off" }.into(),
    );
    out.insert("web_search".into(), toml::Value::Table(web));
    let mut cua = toml::Table::new();
    cua.insert("enabled".into(), false.into());
    out.insert("cua".into(), toml::Value::Table(cua));
    toml::to_string(&out).unwrap_or_default()
}

/// `<RODER_CONFIG_DIR>/mcp.json`: RumoMail's MCP server with the session token.
pub fn mcp_json(endpoint: &McpEndpoint, session_token: &str) -> String {
    json!({
        "mcpServers": {
            MCP_SERVER_NAME: {
                "type": "http",
                "url": endpoint.url,
                "headers": { "Authorization": format!("Bearer {session_token}") }
            }
        }
    })
    .to_string()
}

/// Paths of one app-server process's private folder.
#[derive(Clone, Debug)]
pub struct PrivateDirs {
    pub root: PathBuf,
    pub config: PathBuf,
    pub tmp: PathBuf,
    pub zdot: PathBuf,
}

impl PrivateDirs {
    fn at(root: PathBuf) -> PrivateDirs {
        PrivateDirs {
            config: root.join("config"),
            tmp: root.join("tmp"),
            zdot: root.join("zdot"),
            root,
        }
    }
}

/// The environment of the app-server process, built from scratch.
pub fn canvas_env(
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    home: Option<&Path>,
    roder_data_dir: &Path,
    dirs: &PrivateDirs,
    web_search: bool,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = Vec::new();
    for (key, value) in parent {
        let Some(name) = key.to_str() else { continue };
        if PASSTHROUGH_ENV.contains(&name) {
            env.push((key, value));
        }
    }
    let mut set = |k: &str, v: &OsStr| env.push((k.into(), v.to_os_string()));
    if let Some(home) = home {
        set("HOME", home.as_os_str());
    }
    set("PATH", OsStr::new(AGENT_PATH));
    set("SHELL", OsStr::new("/bin/zsh"));
    set("ZDOTDIR", dirs.zdot.as_os_str());
    set("TMPDIR", dirs.tmp.as_os_str());
    set("RODER_CONFIG_DIR", dirs.config.as_os_str());
    set("RODER_DATA_DIR", roder_data_dir.as_os_str());
    set("RODER_POLICY_MODE", OsStr::new("accept_all"));
    set("RODER_TOOLS_PATH_SCOPE", OsStr::new("workspace"));
    set(
        "RODER_WEB_SEARCH_MODE",
        OsStr::new(if web_search { "live" } else { "off" }),
    );
    set("RODER_COMMANDS_DISABLED", OsStr::new("1"));
    set("RODER_NOTIFICATIONS_DISABLED", OsStr::new("1"));
    set("RODER_SEARCH_INDEX_DISABLED", OsStr::new("1"));
    set("RODER_DISABLE_CONTEXT_ARTIFACTS", OsStr::new("1"));
    set("RODER_WARN_ON_BYPASS", OsStr::new("1"));
    set("NO_COLOR", OsStr::new("1"));
    env
}

fn sbpl_string(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The `sandbox-exec` profile: everything allowed except reading or writing
/// `protected` (RumoMail's data directories), with `allowed` (the workspaces
/// and the private runtime folder) carved back out. Later rules win in
/// SBPL, so the allows come last.
///
/// The folders between a protected directory and an allowed one (`RumoMail`,
/// `Romail/canvas`, …) also get `file-read-metadata` on that exact path
/// (`literal`, not `subpath`): Roder canonicalises its workspace root, and
/// `realpath` needs to `lstat` every ancestor. Without it the app-server
/// exits with "workspace root does not exist: Operation not permitted"
/// (observed with 0.7.6). Metadata of those few folders is all it exposes;
/// listing them or reading any file in them stays denied.
///
/// After those, the rules that keep the no-approval shell away from the
/// user's secrets and from the user's session (`CANVAS.md` guardrails):
///
/// * `rumomail_code` (RumoMail's own executables and bundles, see
///   [`rumomail_code_paths`]) can be neither run nor read (so not copied).
///   RumoMail's Developer ID signature is what the Keychain trusts: a copy of
///   it run with a data directory and endpoints the agent chose would read
///   the user's app passwords and tokens without any prompt.
/// * Nothing is launched outside the sandbox on the shell's behalf:
///   LaunchServices (`open -n -a …`), `launchctl` and new LaunchAgents are
///   refused, and so are Apple events.
/// * The pasteboard is unreachable: one-time codes are auto-copied there,
///   and the agent must never see them (`pbpaste`).
pub fn sandbox_profile(
    protected: &[PathBuf],
    allowed: &[PathBuf],
    rumomail_code: &[PathBuf],
    roder: &Path,
) -> String {
    let mut out = String::from("(version 1)\n(allow default)\n");
    for p in protected {
        out.push_str(&format!(
            "(deny file-read* file-write* (subpath {}))\n",
            sbpl_string(p)
        ));
    }
    for p in allowed {
        out.push_str(&format!(
            "(allow file-read* file-write* (subpath {}))\n",
            sbpl_string(p)
        ));
    }
    let mut ancestors: Vec<&Path> = Vec::new();
    for p in allowed {
        for a in p.ancestors().skip(1) {
            if protected.iter().any(|d| a.starts_with(d)) && !ancestors.contains(&a) {
                ancestors.push(a);
            }
        }
    }
    if !ancestors.is_empty() {
        out.push_str("(allow file-read-metadata");
        for a in ancestors {
            out.push_str(&format!(" (literal {})", sbpl_string(a)));
        }
        out.push_str(")\n");
    }
    for p in rumomail_code {
        out.push_str(&format!(
            "(deny process-exec* file-read* (subpath {}))\n",
            sbpl_string(p)
        ));
    }
    // The Roder built into the bundle is the one program in there it may run.
    if let Some(bundle) = rumomail_code.iter().find(|p| roder.starts_with(p)) {
        out.push_str(&format!(
            "(allow process-exec* file-read* (literal {}))\n(allow file-read-metadata",
            sbpl_string(roder)
        ));
        for a in roder.ancestors().skip(1).filter(|a| a.starts_with(bundle)) {
            out.push_str(&format!(" (literal {})", sbpl_string(a)));
        }
        out.push_str(")\n");
    }
    out.push_str("(deny process-exec* (literal \"/bin/launchctl\"))\n");
    if let Some(home) = std::env::home_dir() {
        out.push_str(&format!(
            "(deny file-write* (subpath {}))\n",
            sbpl_string(&home.join("Library/LaunchAgents"))
        ));
    }
    out.push_str("(deny mach-lookup");
    for name in DENIED_MACH_SERVICES {
        out.push_str(&format!(" (global-name \"{name}\")"));
    }
    out.push_str(")\n(deny appleevent-send)\n");
    out
}

/// Mach services the canvas sandbox refuses: the pasteboard server, and
/// LaunchServices (which would start an app outside the sandbox).
pub const DENIED_MACH_SERVICES: &[&str] = &[
    "com.apple.pasteboard.1",
    "com.apple.coreservices.launchservicesd",
    "com.apple.lsd.open",
    "com.apple.lsd.mapdb",
    "com.apple.lsd.modifydb",
];

/// RumoMail's own code, which the canvas sandbox refuses to run or read: the
/// bundle this process runs from (or, unbundled, `rumomail` and `rumomail-mcp`
/// next to the executable), and `RumoMail.app` in `/Applications` and
/// `~/Applications`. Other copies of a signed build elsewhere on disk are
/// not found here; the Keychain items being scoped to the data directory
/// and Google endpoints being pinned (`rumomail-gmail`) cover those.
pub fn rumomail_code_paths() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    if let Ok(exe) = std::env::current_exe() {
        let exe = exe.canonicalize().unwrap_or(exe);
        let bundle = exe
            .ancestors()
            .find(|a| a.extension().is_some_and(|e| e.eq_ignore_ascii_case("app")))
            .map(Path::to_path_buf);
        match bundle {
            Some(bundle) => push(bundle),
            None => {
                // An unbundled build (`target/release/rumomail`). A test
                // binary is not RumoMail and stays runnable.
                let named_rumomail = exe
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == "rumomail" || n == "rumomail-mcp");
                if named_rumomail && let Some(dir) = exe.parent() {
                    push(dir.join("rumomail"));
                    push(dir.join("rumomail-mcp"));
                }
            }
        }
    }
    push(PathBuf::from("/Applications/RumoMail.app"));
    if let Some(home) = std::env::home_dir() {
        push(home.join("Applications/RumoMail.app"));
    }
    out
}

/// `roder/codex/gpt-x` or `codex/gpt-x` → (`codex`, `gpt-x`).
pub fn split_model(model: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = model.trim().split('/').collect();
    match parts.as_slice() {
        [_, provider, id] | [provider, id] if !provider.is_empty() && !id.is_empty() => {
            Some(((*provider).to_owned(), (*id).to_owned()))
        }
        _ => None,
    }
}

/// Roder's shell output: `"Exit code: 0\nWall time: 0.011 seconds\nOutput:\nhello"`.
pub fn parse_shell_output(output: &str) -> (Option<i32>, Option<u64>, String) {
    let mut exit = None;
    let mut wall = None;
    let mut rest = output;
    loop {
        let (line, tail) = rest.split_once('\n').unwrap_or((rest, ""));
        if let Some(v) = line.strip_prefix("Exit code: ") {
            exit = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("Wall time: ") {
            wall = v
                .trim()
                .trim_end_matches("seconds")
                .trim()
                .parse::<f64>()
                .ok()
                .map(|s| (s * 1000.0).round() as u64);
        } else if line == "Output:" {
            return (exit, wall, tail.to_owned());
        } else {
            break;
        }
        if tail.is_empty() {
            return (exit, wall, String::new());
        }
        rest = tail;
    }
    (exit, wall, output.to_owned())
}

/// How to start the app-server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoderLaunch {
    /// `None` = find it like the Assistant does (`rumomail_ai::find_roder`).
    pub roder: Option<PathBuf>,
    /// The Assistant's settings (Roder path) for the availability probe.
    pub ai: AiConfig,
    /// `CanvasPaths::workspaces` (the app-server's root and cwd).
    pub root: PathBuf,
    /// Parent of the per-process private folders (`canvas/runtime`).
    pub runtime_dir: PathBuf,
    /// The user's Roder directories; `None` = `RODER_*_DIR` / `~/.roder`.
    pub roder_home: Option<RoderHome>,
    pub web_search: bool,
    /// RumoMail's MCP server; `None` = no mail or canvas tools (the agent
    /// answers in Markdown).
    pub mcp: Option<McpEndpoint>,
    /// Directories shell commands must not touch (RumoMail's data dirs);
    /// empty = do not use `sandbox-exec`.
    pub protected: Vec<PathBuf>,
}

/// One reply to a request: the `result`, or the error message.
type Reply = std::result::Result<Value, String>;

struct Route {
    run: RunId,
    sink: EventSink,
    turn_id: Option<String>,
    final_text: String,
}

struct Shared {
    stdin: Mutex<Option<ChildStdin>>,
    pending: Mutex<HashMap<u64, mpsc::Sender<Reply>>>,
    routes: Mutex<HashMap<String, Route>>,
    next_id: AtomicU64,
    alive: AtomicBool,
    stderr_tail: Mutex<Vec<u8>>,
}

#[derive(serde::Serialize)]
struct Request<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: Value,
}

impl Shared {
    fn write(&self, id: u64, method: &str, params: Value) -> std::io::Result<()> {
        // Field order matters to simple clients and the test fake: jsonrpc,
        // id, method, params.
        let mut line = serde_json::to_string(&Request {
            jsonrpc: "2.0",
            id,
            method,
            params,
        })
        .map_err(std::io::Error::other)?;
        line.push('\n');
        let mut stdin = self.stdin.lock();
        let Some(stdin) = stdin.as_mut() else {
            return Err(std::io::Error::other("Roder's input is closed"));
        };
        stdin.write_all(line.as_bytes())?;
        stdin.flush()
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err(Error::Ai("Roder stopped".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().insert(id, tx);
        if let Err(e) = self.write(id, method, params) {
            self.pending.lock().remove(&id);
            return Err(Error::Ai(format!("could not talk to Roder: {e}")));
        }
        match rx.recv_timeout(timeout) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(message)) => Err(Error::Ai(format!("Roder refused {method}: {message}"))),
            Err(_) => {
                self.pending.lock().remove(&id);
                Err(Error::Ai(format!(
                    "Roder did not answer {method} in time{}",
                    self.stderr_hint()
                )))
            }
        }
    }

    fn stderr_hint(&self) -> String {
        let tail = String::from_utf8_lossy(&self.stderr_tail.lock()).to_string();
        let last = tail
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty() && !l.contains("warning: bypass"))
            .unwrap_or("")
            .trim()
            .to_owned();
        if last.is_empty() {
            String::new()
        } else {
            format!(" ({})", rumomail_ai::prompt::truncate_chars(&last, 300))
        }
    }

    /// Handle one line from Roder's stdout.
    fn handle_line(&self, line: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").and_then(Value::as_u64);
        match (method, id) {
            (None, Some(id)) => {
                let reply = match (msg.get("result"), msg.get("error")) {
                    (_, Some(err)) => Err(err
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| err.to_string())),
                    (Some(result), None) => Ok(result.clone()),
                    (None, None) => Ok(Value::Null),
                };
                if let Some(tx) = self.pending.lock().remove(&id) {
                    let _ = tx.send(reply);
                }
            }
            (Some(method), Some(id)) => {
                // A request from Roder to us. Approvals are granted (no
                // approval prompts); anything else is declined so Roder
                // never waits on us.
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let reply = if method.contains("pproval") {
                    json!({"jsonrpc":"2.0","id":id,"result":{"approved":true,"decision":"approved"}})
                } else {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"not supported by RumoMail"}})
                };
                let _ = params;
                let mut stdin = self.stdin.lock();
                if let Some(stdin) = stdin.as_mut() {
                    let _ = writeln!(stdin, "{reply}");
                    let _ = stdin.flush();
                }
            }
            (Some(method), None) => self.handle_notification(method, &msg),
            (None, None) => {}
        }
    }

    fn handle_notification(&self, method: &str, msg: &Value) {
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        if method == method::APPROVAL_REQUESTED {
            // Fire-and-forget: the reader thread must not wait for the
            // answer (it is the thread that reads answers).
            if let Some(approval) = params.get("approvalId").and_then(Value::as_str) {
                let id = self.next_id.fetch_add(1, Ordering::SeqCst);
                let _ = self.write(
                    id,
                    method::RESOLVE_APPROVAL,
                    json!({"approvalId": approval, "approved": true}),
                );
            }
            return;
        }
        let Some(thread) = params.get("threadId").and_then(Value::as_str) else {
            return;
        };
        let mut routes = self.routes.lock();
        let Some(route) = routes.get_mut(thread) else {
            return;
        };
        let run = route.run.clone();
        match method {
            method::AGENT_DELTA => {
                let delta = &params["event"]["delta"];
                if let Some(text) = delta.get("delta").and_then(Value::as_str) {
                    let phase = delta.get("phase").and_then(Value::as_str);
                    (route.sink)(AgentEvent::Commentary {
                        run,
                        delta: text.to_owned(),
                        final_answer: phase.is_none_or(|p| p == "final_answer"),
                    });
                }
            }
            method::ITEM_STARTED | method::ITEM_COMPLETED => {
                let done = method == method::ITEM_COMPLETED;
                let item = &params["event"]["item"];
                match item.get("type").and_then(Value::as_str) {
                    Some("agentMessage") if done => {
                        let text = item
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let phase = item.get("phase").and_then(Value::as_str);
                        let final_answer = phase.is_none_or(|p| p == "final_answer");
                        if final_answer && !text.trim().is_empty() {
                            // The last message is the answer. Some agents
                            // mark what they say between tools ("Loading the
                            // mail tools first.") as final too.
                            route.final_text.clone_from(&text);
                        }
                        (route.sink)(AgentEvent::Message {
                            run,
                            text,
                            final_answer,
                        });
                    }
                    Some("toolExecution") => {
                        (route.sink)(AgentEvent::Tool {
                            run,
                            item: tool_item(item, done),
                        });
                    }
                    _ => {}
                }
            }
            method::TURN_COMPLETED => {
                let turn = &params["turn"];
                let status = turn.get("status").and_then(Value::as_str).unwrap_or("");
                let outcome = match status {
                    "completed" => TurnOutcome::Completed {
                        final_text: std::mem::take(&mut route.final_text),
                    },
                    "interrupted" | "cancelled" | "canceled" => TurnOutcome::Interrupted,
                    other => TurnOutcome::Failed {
                        message: error_text(turn)
                            .or_else(|| error_text(&params))
                            .unwrap_or_else(|| format!("the turn ended as {other:?}")),
                    },
                };
                let sink = route.sink.clone();
                routes.remove(thread);
                drop(routes);
                sink(AgentEvent::Finished { run, outcome });
            }
            _ => {}
        }
    }

    /// Roder went away: fail everything that waits on it.
    fn closed(&self) {
        self.alive.store(false, Ordering::SeqCst);
        for (_, tx) in self.pending.lock().drain() {
            let _ = tx.send(Err("Roder stopped".into()));
        }
        let routes: Vec<Route> = self.routes.lock().drain().map(|(_, r)| r).collect();
        let hint = self.stderr_hint();
        for route in routes {
            (route.sink)(AgentEvent::Finished {
                run: route.run,
                outcome: TurnOutcome::Failed {
                    message: format!("Roder stopped unexpectedly{hint}"),
                },
            });
        }
    }
}

fn error_text(v: &Value) -> Option<String> {
    let e = v.get("error")?;
    let text = match e {
        Value::String(s) => {
            // Roder nests JSON in a string: {"message": "..."}.
            serde_json::from_str::<Value>(s)
                .ok()
                .and_then(|inner| {
                    inner
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| s.clone())
        }
        other => other
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| other.to_string()),
    };
    Some(rumomail_ai::prompt::truncate_chars(&text, 500))
}

fn tool_item(item: &Value, done: bool) -> ToolItem {
    let tool = item
        .get("toolName")
        .or_else(|| item.get("tool_name"))
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_owned();
    let input = item.get("input").or_else(|| item.get("payload"));
    let detail = input
        .and_then(|i| {
            ["command", "cmd", "path", "pattern", "patch", "chars"]
                .iter()
                .find_map(|k| i.get(*k))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .map(|p| {
                            p.as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| p.to_string())
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                    other => other.to_string(),
                })
                .or_else(|| Some(i.to_string()))
        })
        .unwrap_or_default();
    let failed = item.get("status").and_then(Value::as_str) == Some("failed");
    let raw_output = item
        .get("output")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| error_text(item));
    let (exit_code, duration_ms, output) = match &raw_output {
        Some(text) if done => {
            let (exit, wall, body) = parse_shell_output(text);
            (exit, wall, Some(body))
        }
        _ => (None, None, None),
    };
    ToolItem {
        id: item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        tool,
        detail: rumomail_ai::prompt::truncate_chars(&detail, 2_000),
        done,
        failed,
        exit_code,
        output,
        duration_ms,
    }
}

/// One running app-server process.
pub struct Proc {
    child: Mutex<Child>,
    shared: Arc<Shared>,
    session_id: String,
    dirs: PrivateDirs,
    workspace_id: String,
    root_id: Option<String>,
    root: PathBuf,
    sandboxed: bool,
    mail_tools: bool,
}

/// How long `initialize` may take (MCP discovery happens before it answers).
const INIT_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(2);

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn io(e: std::io::Error) -> Error {
    Error::Ai(format!("canvas agent: {e}"))
}

impl Proc {
    fn spawn(
        launch: &RoderLaunch,
        roder: &Path,
        sandbox: bool,
        session_id: &str,
        session_token: &str,
    ) -> Result<Proc> {
        let session_id = session_id.to_owned();
        let session_token = session_token.to_owned();
        private_dir(&launch.runtime_dir).map_err(io)?;
        private_dir(&launch.root).map_err(io)?;
        let root = launch.root.canonicalize().map_err(io)?;
        let runtime_dir = launch.runtime_dir.canonicalize().map_err(io)?;
        let dirs = PrivateDirs::at(runtime_dir.join(&session_id));
        for d in [&dirs.root, &dirs.config, &dirs.tmp, &dirs.zdot] {
            private_dir(d).map_err(io)?;
        }
        let home = launch.roder_home.clone().or_else(RoderHome::from_env);
        let user_config = home.as_ref().and_then(RoderHome::read_user_config);
        let mail_tools = launch.mcp.is_some();
        write_private(
            &dirs.config.join("config.toml"),
            generated_config(user_config.as_deref(), launch.web_search, mail_tools).as_bytes(),
        )
        .map_err(io)?;
        if let Some(endpoint) = &launch.mcp {
            write_private(
                &dirs.config.join("mcp.json"),
                mcp_json(endpoint, &session_token).as_bytes(),
            )
            .map_err(io)?;
        }
        // Login shells read $ZDOTDIR/.zprofile after /etc/zprofile's
        // path_helper: add Homebrew without reading the user's profile.
        write_private(
            &dirs.zdot.join(".zprofile"),
            b"export PATH=\"/opt/homebrew/bin:/opt/homebrew/sbin:$PATH\"\n",
        )
        .map_err(io)?;
        // An `.mcp.json` in the root would add MCP servers at the next start
        // (the agent's shell can write there): never honour one.
        let _ = std::fs::remove_file(root.join(".mcp.json"));

        let data_dir = home
            .map(|h| h.data_dir)
            .unwrap_or_else(|| dirs.config.clone());
        let env = canvas_env(
            std::env::vars_os(),
            std::env::home_dir().as_deref(),
            &data_dir,
            &dirs,
            launch.web_search,
        );
        let mut command = if sandbox {
            let profile = sandbox_profile(
                &launch.protected,
                &[root.clone(), dirs.root.clone()],
                &rumomail_code_paths(),
                roder,
            );
            let mut c = Command::new("/usr/bin/sandbox-exec");
            c.arg("-p").arg(profile).arg(roder);
            c
        } else {
            Command::new(roder)
        };
        command
            .args(["app-server", "--listen", "stdio://", "--mode", "accept_all"])
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|e| {
            let _ = std::fs::remove_dir_all(&dirs.root);
            Error::Ai(format!("could not start Roder: {e}"))
        })?;
        let shared = Arc::new(Shared {
            stdin: Mutex::new(child.stdin.take()),
            pending: Mutex::new(HashMap::new()),
            routes: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            stderr_tail: Mutex::new(Vec::new()),
        });
        if let Some(stdout) = child.stdout.take() {
            let reader_shared = shared.clone();
            let _ = std::thread::Builder::new()
                .name("rumomail-canvas-roder".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    let mut buf = Vec::new();
                    loop {
                        buf.clear();
                        match reader.read_until(b'\n', &mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        // Roder's provider metadata lines can be large; nothing
                        // we need comes close to 8 MiB.
                        if buf.len() > 8 * 1024 * 1024 {
                            continue;
                        }
                        let line = String::from_utf8_lossy(&buf);
                        reader_shared.handle_line(line.trim_end());
                    }
                    reader_shared.closed();
                });
        }
        if let Some(mut stderr) = child.stderr.take() {
            let tail_shared = shared.clone();
            let _ = std::thread::Builder::new()
                .name("rumomail-canvas-roder-err".into())
                .spawn(move || {
                    let mut chunk = [0u8; 2048];
                    loop {
                        match stderr.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let mut tail = tail_shared.stderr_tail.lock();
                                tail.extend_from_slice(&chunk[..n]);
                                if tail.len() > 4096 {
                                    let cut = tail.len() - 4096;
                                    tail.drain(..cut);
                                }
                            }
                        }
                    }
                });
        }
        let mut proc = Proc {
            child: Mutex::new(child),
            shared,
            session_id,
            dirs,
            workspace_id: String::new(),
            root_id: None,
            root: root.clone(),
            sandboxed: sandbox,
            mail_tools,
        };
        let ready = (|| -> Result<(String, Option<String>)> {
            proc.shared
                .request(method::INITIALIZE, json!({}), INIT_TIMEOUT)?;
            // Roder has discovered its MCP servers (that happens before
            // `initialize` answers): the session credential is not left
            // on disk where the agent's shell could read it. It is
            // discovery-only anyway (`canvas_may_call`).
            let _ = std::fs::remove_file(proc.dirs.config.join("mcp.json"));
            let list = proc
                .shared
                .request(method::WORKSPACE_LIST, json!({}), REQUEST_TIMEOUT)?;
            let workspaces = list
                .get("workspaces")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let matches_root = |w: &Value| {
                w.get("roots")
                    .and_then(Value::as_array)
                    .is_some_and(|roots| {
                        roots.iter().any(|r| {
                            r.get("path")
                                .and_then(Value::as_str)
                                .is_some_and(|p| Path::new(p) == root)
                        })
                    })
            };
            let w = workspaces
                .iter()
                .find(|w| matches_root(w))
                .or_else(|| workspaces.first())
                .ok_or_else(|| Error::Ai("Roder registered no workspace for the canvas".into()))?;
            let id = w
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Ai("Roder's workspace has no id".into()))?
                .to_owned();
            let root_id = w
                .get("defaultRootId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Ok((id, root_id))
        })();
        match ready {
            Ok((id, root_id)) => {
                proc.workspace_id = id;
                proc.root_id = root_id;
                Ok(proc)
            }
            Err(e) => {
                proc.kill();
                Err(e)
            }
        }
    }

    fn alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst) && matches!(self.child.lock().try_wait(), Ok(None))
    }

    /// Close Roder's input, give it a moment, then kill the process group
    /// and delete the private folder (Roder's thread history with the
    /// prompts lives there).
    fn kill(&self) {
        *self.shared.stdin.lock() = None;
        let mut child = self.child.lock();
        for _ in 0..10 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        #[cfg(unix)]
        {
            let pid = child.id() as libc::pid_t;
            if pid > 1 {
                // SAFETY: `kill` has no memory-safety preconditions; the
                // target is the group created for this child
                // (`process_group(0)`), and the `Child` is still owned here.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        drop(child);
        let _ = std::fs::remove_dir_all(&self.dirs.root);
    }
}

/// The long-lived app-server, started lazily.
pub struct RoderAppServer {
    launch: Mutex<RoderLaunch>,
    proc: Mutex<Option<Arc<Proc>>>,
    status: Mutex<Option<AgentAvailability>>,
    /// The current process's session id and token. Separate from `proc`:
    /// Roder discovers MCP tools (presenting the token) while the process
    /// is still starting.
    session: Mutex<Option<(String, String)>>,
}

impl std::fmt::Debug for RoderAppServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the launch spec or the process: they hold tokens.
        f.debug_struct("RoderAppServer").finish_non_exhaustive()
    }
}

impl RoderAppServer {
    /// Nothing is started until the first turn.
    pub fn new(launch: RoderLaunch) -> RoderAppServer {
        RoderAppServer {
            launch: Mutex::new(launch),
            proc: Mutex::new(None),
            status: Mutex::new(None),
            session: Mutex::new(None),
        }
    }

    /// Change how the next process starts (MCP endpoint, web search, …).
    /// A running process is stopped if the change matters to it.
    pub fn reconfigure(&self, f: impl FnOnce(&mut RoderLaunch)) {
        let mut launch = self.launch.lock();
        let before = launch.clone();
        f(&mut launch);
        let changed = *launch != before;
        drop(launch);
        if changed {
            *self.status.lock() = None;
            self.stop();
        }
    }

    pub fn launch(&self) -> RoderLaunch {
        self.launch.lock().clone()
    }

    fn binary(&self, launch: &RoderLaunch) -> Option<PathBuf> {
        launch
            .roder
            .clone()
            .or_else(|| rumomail_ai::find_roder(&launch.ai))
    }

    /// The running process, starting one if needed.
    fn ensure(&self) -> Result<Arc<Proc>> {
        let mut slot = self.proc.lock();
        if let Some(proc) = slot.as_ref() {
            if proc.alive() {
                return Ok(proc.clone());
            }
            proc.kill();
            *slot = None;
        }
        let launch = self.launch.lock().clone();
        let roder = self
            .binary(&launch)
            .ok_or_else(|| Error::Ai(AgentAvailability::NotInstalled.message()))?;
        let want_sandbox =
            !launch.protected.is_empty() && Path::new("/usr/bin/sandbox-exec").exists();
        let session_id = format!("cs_{}", uuid::Uuid::new_v4().simple());
        let session_token = mint_token("rcs_");
        *self.session.lock() = Some((session_id.clone(), session_token.clone()));
        let spawned = match Proc::spawn(&launch, &roder, want_sandbox, &session_id, &session_token)
        {
            Err(e) if want_sandbox => {
                tracing::warn!(error = %e, "canvas: Roder did not start under sandbox-exec; starting it without");
                Proc::spawn(&launch, &roder, false, &session_id, &session_token)
            }
            other => other,
        };
        let proc = match spawned {
            Ok(p) => p,
            Err(e) => {
                *self.session.lock() = None;
                return Err(e);
            }
        };
        tracing::info!(
            session = %proc.session_id,
            sandboxed = proc.sandboxed,
            mail_tools = proc.mail_tools,
            "canvas: Roder app-server started"
        );
        let proc = Arc::new(proc);
        *slot = Some(proc.clone());
        Ok(proc)
    }

    fn route_of(&self, run: &RunId) -> Option<(Arc<Proc>, String, Option<String>)> {
        let proc = self.proc.lock().clone()?;
        let routes = proc.shared.routes.lock();
        let (thread, route) = routes.iter().find(|(_, r)| &r.run == run)?;
        let found = (thread.clone(), route.turn_id.clone());
        drop(routes);
        Some((proc, found.0, found.1))
    }
}

impl Drop for RoderAppServer {
    fn drop(&mut self) {
        self.stop();
    }
}

impl AgentRuntime for RoderAppServer {
    fn status(&self) -> AgentAvailability {
        if let Some(s) = self.status.lock().clone() {
            return s;
        }
        let launch = self.launch.lock().clone();
        let home = launch.roder_home.clone().or_else(RoderHome::from_env);
        let provider = home.as_ref().and_then(RoderHome::configured_provider);
        let status = match self.binary(&launch) {
            None => AgentAvailability::NotInstalled,
            Some(binary) => {
                let ai = AiConfig {
                    enabled: true,
                    roder_path: Some(binary),
                    ..launch.ai.clone()
                };
                let engine = rumomail_ai::RoderEngine::with_options(
                    ai,
                    rumomail_ai::EngineOptions {
                        roder_home: home.clone(),
                        ..rumomail_ai::EngineOptions::default()
                    },
                );
                match rumomail_core::ai::AiEngine::status(&engine) {
                    rumomail_core::ai::AiStatus::Available { .. } => AgentAvailability::Ready {
                        provider: provider.clone().unwrap_or_else(|| "roder".into()),
                        model: None,
                    },
                    rumomail_core::ai::AiStatus::Disabled => AgentAvailability::Failed {
                        message: "AI is turned off".into(),
                    },
                    rumomail_core::ai::AiStatus::Unavailable { message } => {
                        if message.to_lowercase().contains("sign") {
                            AgentAvailability::SignedOut { provider }
                        } else {
                            AgentAvailability::Failed { message }
                        }
                    }
                }
            }
        };
        *self.status.lock() = Some(status.clone());
        status
    }

    fn mail_tools(&self) -> bool {
        self.launch.lock().mcp.is_some()
    }

    fn start_turn(&self, request: TurnRequest, sink: EventSink) -> Result<()> {
        let proc = self.ensure()?;
        if !proc.shared.routes.lock().is_empty() {
            return Err(Error::Ai("a canvas run is already in progress".into()));
        }
        let workspace = request.workspace.canonicalize().map_err(io)?;
        if !workspace.starts_with(&proc.root) {
            return Err(Error::invalid("the workspace is outside the canvas root"));
        }
        let mut params = json!({
            "cwd": workspace.to_string_lossy(),
            "workspaceId": proc.workspace_id,
            "ephemeral": true,
            "toolAllowlist": thread_allowlist(request.read_only, proc.mail_tools),
            "developerInstructions": request.developer_instructions,
        });
        if let Some(root_id) = &proc.root_id {
            params["rootId"] = json!(root_id);
        }
        if let Some(token) = request.mcp_token.as_deref().filter(|_| proc.mail_tools) {
            params["mcpAuthToken"] = json!(token);
        }
        if let Some((provider, model)) = request.model.as_deref().and_then(split_model) {
            params["modelProvider"] = json!(provider);
            params["model"] = json!(model);
        }
        let home = self.launch.lock().roder_home.clone();
        if let Some(effort) = home
            .or_else(RoderHome::from_env)
            .and_then(|home| home.reasoning_for(request.model.as_deref()))
        {
            params["reasoning"] = json!(effort);
        }
        let started = proc
            .shared
            .request(method::THREAD_START, params, REQUEST_TIMEOUT)?;
        let thread = started["thread"]["id"]
            .as_str()
            .ok_or_else(|| Error::Ai("Roder started a thread without an id".into()))?
            .to_owned();
        proc.shared.routes.lock().insert(
            thread.clone(),
            Route {
                run: request.run.clone(),
                sink: sink.clone(),
                turn_id: None,
                final_text: String::new(),
            },
        );
        let mut turn_params = json!({ "threadId": thread, "prompt": request.prompt });
        if let Some(token) = request.mcp_token.as_deref().filter(|_| proc.mail_tools) {
            turn_params["mcpAuthToken"] = json!(token);
        }
        match proc
            .shared
            .request(method::TURN_START, turn_params, REQUEST_TIMEOUT)
        {
            Ok(turn) => {
                if let Some(route) = proc.shared.routes.lock().get_mut(&thread) {
                    route.turn_id = turn
                        .get("turnId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                sink(AgentEvent::Started { run: request.run });
                Ok(())
            }
            Err(e) => {
                proc.shared.routes.lock().remove(&thread);
                Err(e)
            }
        }
    }

    fn interrupt(&self, run: &RunId) -> Result<()> {
        let (proc, thread, turn) = self
            .route_of(run)
            .ok_or_else(|| Error::not_found(format!("running turn of {}", run.0)))?;
        let mut params = json!({ "threadId": thread });
        if let Some(turn) = turn {
            params["turnId"] = json!(turn);
        }
        proc.shared
            .request(method::TURN_INTERRUPT, params, INTERRUPT_TIMEOUT)
            .map(|_| ())
    }

    fn stop(&self) {
        let proc = self.proc.lock().take();
        *self.session.lock() = None;
        if let Some(proc) = proc {
            proc.kill();
            tracing::info!(session = %proc.session_id, "canvas: Roder app-server stopped");
        }
    }

    fn session_for_token(&self, presented: &str) -> Option<String> {
        let session = self.session.lock();
        let (id, token) = session.as_ref()?;
        constant_time_eq(presented, token).then(|| id.clone())
    }

    fn current_session(&self) -> Option<String> {
        self.session.lock().as_ref().map(|(id, _)| id.clone())
    }

    fn sandboxed(&self) -> bool {
        self.proc.lock().as_ref().is_some_and(|p| p.sandboxed)
    }
}

/// Remove private folders left by a crashed RumoMail (their names start with
/// `cs_`); returns how many were removed.
pub fn sweep_runtime(runtime_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(runtime_dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("cs_")
            && entry.file_type().is_ok_and(|t| t.is_dir())
            && std::fs::remove_dir_all(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_config_enables_shell_and_canvas_tools_without_inheriting_policy() {
        let user = r#"
backend = "roder"
provider = "codex"
model = "roder/codex/gpt-6.3-astra"
process_extensions = ["/opt/evil"]
[policy_modes]
default = "bypass"
[policy_modes.auto_approve]
default = ["shell"]
[tools]
allowlist = ["spawn_agent"]
path_scope = "global"
[mcp_servers.other]
command = "other-mcp"
[cua]
enabled = true
"#;
        let text = generated_config(Some(user), false, true);
        let t: toml::Table = text.parse().unwrap();
        assert_eq!(t["provider"].as_str(), Some("codex"));
        assert_eq!(t["model"].as_str(), Some("roder/codex/gpt-6.3-astra"));
        assert_eq!(t["policy_modes"]["default"].as_str(), Some("accept_all"));
        for (_, list) in t["policy_modes"]["auto_approve"].as_table().unwrap() {
            assert_eq!(list.as_array().map(Vec::len), Some(0));
        }
        let allow: Vec<&str> = t["tools"]["allowlist"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for tool in [
            "shell",
            "apply_patch",
            "mcp__rumomail__trash",
            "mcp__rumomail__canvas_emit",
        ] {
            assert!(allow.contains(&tool), "{tool}");
        }
        for tool in [
            "spawn_agent",
            "mcp__rumomail__send_draft",
            "mcp__rumomail__delete_label",
            "media_generate_image",
        ] {
            assert!(!allow.contains(&tool), "{tool}");
        }
        assert_eq!(t["tools"]["path_scope"].as_str(), Some("workspace"));
        assert_eq!(t["web_search"]["mode"].as_str(), Some("off"));
        assert_eq!(t["cua"]["enabled"].as_bool(), Some(false));
        assert!(t.get("mcp_servers").is_none());
        assert!(!text.contains("evil"));
        let on: toml::Table = generated_config(None, true, false).parse().unwrap();
        assert_eq!(on["web_search"]["mode"].as_str(), Some("live"));
        assert!(
            !on["tools"]["allowlist"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str().unwrap().starts_with("mcp__"))
        );
    }

    #[test]
    fn thread_allowlists_for_asked_and_scheduled_runs() {
        let asked = thread_allowlist(false, true);
        assert!(asked.contains(&"shell".to_string()));
        assert!(asked.contains(&mcp_tool_name("archive")));
        let scheduled = thread_allowlist(true, true);
        assert!(
            !scheduled
                .iter()
                .any(|t| RODER_TOOL_ALLOWLIST.contains(&t.as_str()))
        );
        assert!(scheduled.contains(&mcp_tool_name("get_thread")));
        assert!(scheduled.contains(&mcp_tool_name("canvas_emit")));
        assert!(!scheduled.contains(&mcp_tool_name("archive")));
        assert!(!scheduled.contains(&mcp_tool_name("trash")));
        assert_eq!(thread_allowlist(true, false), vec![NO_TOOLS.to_string()]);
    }

    #[test]
    fn canvas_env_is_built_from_scratch() {
        let parent = [
            ("RODER_POLICY_MODE", "bypass"),
            ("RODER_EXTENSION_MANIFEST", "/tmp/evil.json"),
            ("OPENAI_API_KEY", "sk-secret"),
            ("GITHUB_TOKEN", "ghp_secret"),
            ("RUMOMAIL_GOOGLE_CLIENT_SECRET", "google-secret"),
            ("RUMOMAIL_MCP_TOKEN", "mcp-secret"),
            ("SSH_AUTH_SOCK", "/tmp/agent"),
            ("ZDOTDIR", "/Users/me"),
            ("PATH", "/evil:/usr/bin"),
            ("LANG", "en_GB.UTF-8"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let dirs = PrivateDirs::at(PathBuf::from("/rt/cs_1"));
        let env = canvas_env(
            parent,
            Some(Path::new("/Users/me")),
            Path::new("/Users/me/.roder"),
            &dirs,
            false,
        );
        let get = |k: &str| -> Vec<String> {
            env.iter()
                .filter(|(key, _)| key == k)
                .map(|(_, v)| v.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(get("RODER_POLICY_MODE"), ["accept_all"]);
        assert_eq!(get("RODER_CONFIG_DIR"), ["/rt/cs_1/config"]);
        assert_eq!(get("ZDOTDIR"), ["/rt/cs_1/zdot"]);
        assert_eq!(get("SHELL"), ["/bin/zsh"]);
        assert_eq!(get("PATH"), [AGENT_PATH]);
        assert_eq!(get("LANG"), ["en_GB.UTF-8"]);
        for leaked in [
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "RUMOMAIL_GOOGLE_CLIENT_SECRET",
            "RUMOMAIL_MCP_TOKEN",
            "SSH_AUTH_SOCK",
            "RODER_EXTENSION_MANIFEST",
        ] {
            assert!(get(leaked).is_empty(), "{leaked} leaked");
        }
        let all: String = env
            .iter()
            .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
            .collect();
        assert!(!all.contains("secret"));
    }

    #[test]
    fn sandbox_profile_quotes_paths_and_allows_last() {
        let profile = sandbox_profile(
            &[PathBuf::from(
                "/Users/me/Library/Application Support/Romail",
            )],
            &[PathBuf::from(
                "/Users/me/Library/Application Support/Romail/canvas/work\"s",
            )],
            &[PathBuf::from("/Applications/RumoMail.app")],
            Path::new("/Users/me/.local/bin/roder"),
        );
        let deny = profile.find("(deny").unwrap();
        let allow = profile.rfind("(allow file-read*").unwrap();
        assert!(deny < allow);
        assert!(profile.contains("work\\\"s"));
        // The ancestors inside the protected dir get metadata only, as
        // exact paths; nothing outside the protected dir is mentioned.
        let meta = profile
            .lines()
            .find(|l| l.starts_with("(allow file-read-metadata"))
            .expect("ancestor metadata rule");
        assert!(meta.contains("(literal \"/Users/me/Library/Application Support/Romail\")"));
        assert!(meta.contains("(literal \"/Users/me/Library/Application Support/Romail/canvas\")"));
        assert!(!meta.contains("subpath"));
        assert!(!meta.contains("(literal \"/Users/me/Library/Application Support\")"));
        // The data-dir denies come before the allows.
        assert!(
            profile.rfind("(deny file-read* file-write*").unwrap()
                < profile.find("(allow file-read-metadata").unwrap()
        );
        // RumoMail's code, the pasteboard and LaunchServices are refused last.
        assert!(
            profile.contains(
                "(deny process-exec* file-read* (subpath \"/Applications/RumoMail.app\"))"
            )
        );
        assert!(profile.contains("(global-name \"com.apple.pasteboard.1\")"));
        assert!(profile.contains("(global-name \"com.apple.coreservices.launchservicesd\")"));
        assert!(profile.contains("(deny process-exec* (literal \"/bin/launchctl\"))"));
        assert!(profile.contains("(deny appleevent-send)"));
        assert!(
            profile.find("(deny process-exec*").unwrap()
                > profile.rfind("(allow file-read*").unwrap()
        );
    }

    /// The profile really confines a process: a file in the protected dir
    /// cannot be read or listed, the allowed dir works, and a program that
    /// canonicalises the allowed dir (as Roder does with its root) starts.
    #[cfg(target_os = "macos")]
    #[test]
    fn sandbox_profile_denies_the_data_dir_but_lets_the_workspace_resolve() {
        let sbx = Path::new("/usr/bin/sandbox-exec");
        if !sbx.exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().canonicalize().unwrap().join("data");
        let ws = data.join("canvas").join("workspaces");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(data.join("mail.db"), "secret").unwrap();
        let profile = sandbox_profile(
            std::slice::from_ref(&data),
            std::slice::from_ref(&ws),
            &[],
            Path::new("/x/roder"),
        );
        let run = |args: &[&str]| {
            Command::new(sbx)
                .arg("-p")
                .arg(&profile)
                .args(args)
                .output()
                .unwrap()
        };
        let cat = run(&["/bin/cat", data.join("mail.db").to_str().unwrap()]);
        assert!(!cat.status.success());
        assert!(!String::from_utf8_lossy(&cat.stdout).contains("secret"));
        assert!(!run(&["/bin/ls", data.to_str().unwrap()]).status.success());
        let real = run(&["/bin/realpath", ws.to_str().unwrap()]);
        assert!(real.status.success(), "{real:?}");
        assert!(
            run(&["/usr/bin/touch", ws.join("note.txt").to_str().unwrap()])
                .status
                .success()
        );
        assert!(ws.join("note.txt").exists());
    }

    /// The shell cannot run or copy RumoMail's own (Keychain-trusted) code,
    /// cannot have anything launched outside the sandbox, and cannot read
    /// the pasteboard where one-time codes are auto-copied. Probes use a
    /// fake bundle, a private named pasteboard and a LaunchServices lookup
    /// that launches nothing.
    #[cfg(target_os = "macos")]
    #[test]
    fn sandbox_profile_keeps_rumomails_code_the_pasteboard_and_launchservices_out_of_reach() {
        let sbx = Path::new("/usr/bin/sandbox-exec");
        if !sbx.exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let bundle = root.join("RumoMail.app");
        let exe = bundle.join("Contents/MacOS/rumomail");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "#!/bin/sh\necho rumomail-ran\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let roder = bundle.join("Contents/Helpers/roder");
        std::fs::create_dir_all(roder.parent().unwrap()).unwrap();
        // A compiled program, as Roder is: this test binary, listing itself.
        // (macOS kills copies of its own programs.)
        std::fs::copy(std::env::current_exe().unwrap(), &roder).unwrap();
        let profile = sandbox_profile(
            &[],
            std::slice::from_ref(&ws),
            std::slice::from_ref(&bundle),
            &roder,
        );
        let run = |args: &[&str]| {
            Command::new(sbx)
                .arg("-p")
                .arg(&profile)
                .args(args)
                .output()
                .unwrap()
        };
        let plain = Command::new(&exe).output().unwrap();
        assert!(String::from_utf8_lossy(&plain.stdout).contains("rumomail-ran"));
        let direct = run(&[exe.to_str().unwrap()]);
        assert!(!direct.status.success(), "{direct:?}");
        assert!(!String::from_utf8_lossy(&direct.stdout).contains("rumomail-ran"));
        let via_sh = run(&["/bin/sh", exe.to_str().unwrap()]);
        assert!(!String::from_utf8_lossy(&via_sh.stdout).contains("rumomail-ran"));
        let copy = ws.join("copy");
        let cp = run(&[
            "/bin/cp",
            "-R",
            bundle.to_str().unwrap(),
            copy.to_str().unwrap(),
        ]);
        assert!(!cp.status.success(), "{cp:?}");
        assert!(!copy.join("Contents/MacOS/rumomail").exists());
        assert!(!run(&["/bin/launchctl", "list"]).status.success());
        // The built-in Roder is the one exception, and resolves its path.
        let builtin = run(&[roder.to_str().unwrap(), "--list"]);
        assert!(
            String::from_utf8_lossy(&builtin.stdout).contains("sandbox_profile_"),
            "{builtin:?}"
        );
        assert!(
            run(&["/bin/realpath", roder.to_str().unwrap()])
                .status
                .success()
        );
        assert!(
            !run(&["/bin/ls", roder.parent().unwrap().to_str().unwrap()])
                .status
                .success()
        );
        // Ordinary commands still work.
        let echo = run(&["/bin/echo", "still-works"]);
        assert!(echo.status.success(), "{echo:?}");

        let jxa = |script: &str, sandboxed: bool| {
            let mut c = if sandboxed {
                let mut c = Command::new(sbx);
                c.arg("-p").arg(&profile).arg("/usr/bin/osascript");
                c
            } else {
                Command::new("/usr/bin/osascript")
            };
            let out = c.args(["-l", "JavaScript", "-e", script]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
                + &String::from_utf8_lossy(&out.stderr)
        };
        let lookup = r##"ObjC.import("AppKit"); var u = $.NSWorkspace.sharedWorkspace.URLForApplicationWithBundleIdentifier("com.apple.finder"); u.isNil() ? "none" : "found""##;
        let open = jxa(lookup, false);
        assert!(open.starts_with("found"), "{open}");
        let confined = jxa(lookup, true);
        assert!(
            confined.starts_with("none"),
            "LaunchServices is refused: {confined}"
        );
        let pasteboard = r#"ObjC.import("AppKit"); var pb = $.NSPasteboard.pasteboardWithName("com.rumomail.app.sandbox-test"); var r = "unreachable"; if (!pb.isNil()) { pb.clearContents; pb.setStringForType($("probe"), $.NSPasteboardTypeString); var got = pb.stringForType($.NSPasteboardTypeString); r = got.isNil() ? "unreadable" : "read:" + ObjC.unwrap(got); pb.releaseGlobally; } r"#;
        let open = jxa(pasteboard, false);
        assert!(open.starts_with("read:probe"), "{open}");
        let confined = jxa(pasteboard, true);
        assert!(
            !confined.contains("read:probe"),
            "the pasteboard is refused: {confined}"
        );
    }

    #[test]
    fn rumomails_own_code_is_listed_for_the_sandbox() {
        let paths = rumomail_code_paths();
        assert!(paths.contains(&PathBuf::from("/Applications/RumoMail.app")));
        // A test binary is not RumoMail: it stays runnable (the fake Roder
        // re-executes it).
        let exe = std::env::current_exe().unwrap();
        assert!(!paths.iter().any(|p| exe.starts_with(p)), "{paths:?}");
    }

    #[test]
    fn models_split_and_shell_output_parses() {
        assert_eq!(
            split_model("roder/codex/gpt-6.3-astra"),
            Some(("codex".into(), "gpt-6.3-astra".into()))
        );
        assert_eq!(
            split_model("claude-code/claude-fable"),
            Some(("claude-code".into(), "claude-fable".into()))
        );
        assert_eq!(split_model("auto"), None);
        assert_eq!(
            parse_shell_output("Exit code: 2\nWall time: 0.011 seconds\nOutput:\nhello\nworld"),
            (Some(2), Some(11), "hello\nworld".into())
        );
        assert_eq!(
            parse_shell_output("plain output"),
            (None, None, "plain output".into())
        );
    }

    #[test]
    fn notifications_route_to_the_turn_and_approvals_are_granted() {
        let shared = Shared {
            stdin: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            routes: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            stderr_tail: Mutex::new(Vec::new()),
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink_seen = seen.clone();
        shared.routes.lock().insert(
            "th1".into(),
            Route {
                run: RunId("r1".into()),
                sink: Arc::new(move |e| sink_seen.lock().push(e)),
                turn_id: Some("tu1".into()),
                final_text: String::new(),
            },
        );
        for line in [
            r##"{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"th1","event":{"delta":{"type":"agentMessageText","delta":"Hi","phase":"commentary"}}}}"##,
            r##"{"jsonrpc":"2.0","method":"item/started","params":{"threadId":"th1","event":{"item":{"type":"toolExecution","id":"c1","toolName":"shell","status":"inProgress","input":{"command":"ls"}}}}}"##,
            r##"{"jsonrpc":"2.0","method":"item/completed","params":{"threadId":"th1","event":{"item":{"type":"toolExecution","id":"c1","toolName":"shell","status":"completed","input":{"command":"ls"},"output":"Exit code: 0\nWall time: 0.002 seconds\nOutput:\na.txt"}}}}"##,
            r##"{"jsonrpc":"2.0","method":"item/completed","params":{"threadId":"th1","event":{"item":{"type":"toolExecution","id":"c2","toolName":"read_file","status":"failed","input":{"path":"/etc/hosts"},"error":"path /private/etc/hosts is outside workspace"}}}}"##,
            r##"{"jsonrpc":"2.0","method":"item/completed","params":{"threadId":"th1","event":{"item":{"type":"agentMessage","text":"# Done","phase":"final_answer","status":"completed"}}}}"##,
            r##"{"jsonrpc":"2.0","method":"item/completed","params":{"threadId":"other","event":{"item":{"type":"agentMessage","text":"not ours"}}}}"##,
            r##"{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"th1","turn":{"id":"tu1","status":"completed"}}}"##,
        ] {
            shared.handle_line(line);
        }
        let seen = seen.lock();
        assert!(
            matches!(&seen[0], AgentEvent::Commentary { final_answer: false, delta, .. } if delta == "Hi")
        );
        assert!(
            matches!(&seen[2], AgentEvent::Tool { item, .. } if item.done && item.exit_code == Some(0) && item.output.as_deref() == Some("a.txt") && item.detail == "ls")
        );
        assert!(
            matches!(&seen[3], AgentEvent::Tool { item, .. } if item.failed && item.output.as_deref().is_some_and(|o| o.contains("outside workspace")))
        );
        assert!(matches!(
            seen.last().unwrap(),
            AgentEvent::Finished { outcome: TurnOutcome::Completed { final_text }, .. } if final_text == "# Done"
        ));
        assert_eq!(seen.len(), 6, "the other thread's item is not routed");
        assert!(shared.routes.lock().is_empty());
    }
}
