//! Claude Code: asked directly, through the `claude` program the user already
//! signed in to.
//!
//! Not through Roder: up to 0.7.51 its Claude provider leaves Claude Code's
//! own tools (files, shell) on when a request offers none, which is how
//! RumoMail asks, and loads the user's hooks and some 30,000 tokens of agent
//! prompt. Mail is text written by strangers, so here every tool, setting,
//! plugin, MCP server and hook of the user's is off, the run has an empty
//! folder of its own, and the first thing Claude Code reports is the list of
//! its tools: anything on it ends the run before the model has answered.

use crate::engine::RawOutcome;
use crate::process::{self, Flow, RunEnd, RunSpec};
use crate::protocol::Usage;
use rumomail_core::CancelToken;
use rumomail_core::ai::AiEvent;
use serde_json::Value;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Claude Code's id among Roder's providers, used in model references.
pub const PROVIDER: &str = "claude-code";

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the user has to finish signing in.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Used when a prompt has no part that is the same every time.
const SYSTEM: &str = "You are the writing assistant built into RumoMail, a desktop e-mail client. \
                      You have no tools. Answer with text only.";

const PASSTHROUGH_ENV: &[&str] = &[
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "CLAUDE_CONFIG_DIR",
];

/// The `claude` program: on the `PATH`, or where its installers put it (an app
/// opened from the Finder has only the system's `PATH`).
pub fn find() -> Option<PathBuf> {
    find_in(
        std::env::var_os("PATH").as_deref(),
        std::env::home_dir().as_deref(),
    )
}

pub fn find_in(path: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    crate::locate::find_program("claude", path, home)
}

/// Whether Claude Code is signed in. Blocking.
pub fn signed_in(claude: &Path) -> bool {
    let mut out = String::new();
    // The exit status says the same; the text is what is documented.
    let _ = run(
        claude,
        &["auth", "status"],
        PROBE_TIMEOUT,
        &CancelToken::new(),
        &mut out,
    );
    serde_json::from_str::<Value>(&out)
        .ok()
        .and_then(|v| v.get("loggedIn")?.as_bool())
        .unwrap_or(false)
}

/// Sign Claude Code in: it opens the browser and keeps the login itself.
/// Blocking until the user is done, cancels or five minutes pass.
pub fn sign_in(claude: &Path, cancel: &CancelToken) -> Result<(), String> {
    let mut out = String::new();
    match run(
        claude,
        &["auth", "login"],
        SIGN_IN_TIMEOUT,
        cancel,
        &mut out,
    ) {
        Err(error) => Err(error),
        Ok(()) if signed_in(claude) => Ok(()),
        Ok(()) => Err("Claude Code did not finish signing in.".into()),
    }
}

fn run(
    claude: &Path,
    args: &[&str],
    timeout: Duration,
    cancel: &CancelToken,
    out: &mut String,
) -> Result<(), String> {
    let scratch = scratch().map_err(|e| e.to_string())?;
    let spec = RunSpec {
        program: claude.to_path_buf(),
        args: args.iter().map(Into::into).collect(),
        env: env(claude, scratch.path(), false),
        cwd: scratch.path().to_path_buf(),
        stdin: String::new(),
        timeout,
    };
    let end = process::run(&spec, cancel, |line| {
        out.push_str(line);
        out.push('\n');
        Flow::Continue
    });
    match end {
        RunEnd::Exited { code: Some(0), .. } => Ok(()),
        RunEnd::Exited { stderr_tail, .. } => Err(stderr_tail
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("Claude Code stopped.")
            .chars()
            .take(200)
            .collect()),
        RunEnd::TimedOut => Err("it did not answer in time".into()),
        RunEnd::SpawnFailed(error) => Err(error),
        RunEnd::Cancelled | RunEnd::Stopped => Err("interrupted".into()),
    }
}

fn scratch() -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new().prefix("rumomail-ai-").tempdir()
}

/// Built from nothing: no API key of the user's shell is used instead of the
/// login, and no switch of theirs changes how Claude Code runs.
fn env(claude: &Path, tmp: &Path, no_thinking: bool) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(key, _)| key.to_str().is_some_and(|k| PASSTHROUGH_ENV.contains(&k)))
        .collect();
    let mut set = |key: &str, value: OsString| env.push((key.into(), value));
    if let Some(home) = std::env::home_dir() {
        set("HOME", home.into());
    }
    // Its own folder is where npm installs keep the `node` it needs.
    let mut path = OsString::from("/usr/bin:/bin:/usr/sbin:/sbin");
    if let Some(dir) = claude.parent() {
        path.push(":");
        path.push(dir);
    }
    set("PATH", path);
    set("TMPDIR", tmp.into());
    set("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1".into());
    set("CLAUDE_CODE_DISABLE_TERMINAL_TITLE", "1".into());
    set("DISABLE_AUTOUPDATER", "1".into());
    set("NO_COLOR", "1".into());
    if no_thinking {
        set("MAX_THINKING_TOKENS", "0".into());
    }
    env
}

/// The arguments of one request. The prompt goes to stdin, the instructions
/// into a file: neither shows up in `ps`.
fn args(model: &str, system: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "-p",
        "--safe-mode",
        "--restricted",
        "--tools",
        "",
        "--strict-mcp-config",
        "--setting-sources",
        "",
        "--disable-slash-commands",
        "--no-session-persistence",
        "--output-format",
        "stream-json",
        "--include-partial-messages",
        "--verbose",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    args.push(format!("--model={model}").into());
    args.push("--system-prompt-file".into());
    args.push(system.into());
    args
}

/// One request.
pub struct Ask<'a> {
    pub claude: &'a Path,
    /// `claude-haiku-5-5`, or an alias Claude Code knows (`sonnet`).
    pub model: &'a str,
    pub system: &'a str,
    pub input: &'a str,
    /// `Some("none")` turns thinking off.
    pub reasoning: Option<&'a str>,
    pub timeout: Duration,
}

/// Blocking.
pub fn ask(
    ask: &Ask<'_>,
    cancel: &CancelToken,
    mut emit: impl FnMut(AiEvent),
) -> (RawOutcome, Usage) {
    let failed = |message: String| (RawOutcome::Failed(message), Usage::default());
    let prepared = scratch().and_then(|dir| {
        let system = dir.path().join("system.txt");
        let text = match ask.system.trim() {
            "" => SYSTEM,
            text => text,
        };
        std::fs::write(&system, text)?;
        let work = dir.path().join("work");
        std::fs::create_dir(&work)?;
        Ok((dir, system, work))
    });
    let (dir, system, work) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return failed(format!("could not prepare the AI sandbox: {error}")),
    };
    let spec = RunSpec {
        program: ask.claude.to_path_buf(),
        args: args(ask.model, &system),
        env: env(ask.claude, dir.path(), ask.reasoning == Some("none")),
        cwd: work,
        stdin: ask.input.to_owned(),
        timeout: ask.timeout,
    };
    let mut reply = Reply::default();
    let end = process::run(&spec, cancel, |line| {
        match reply.feed(line) {
            Some(Heard::Started) => emit(AiEvent::Started),
            Some(Heard::Text(text)) => emit(AiEvent::Delta { text }),
            Some(Heard::Tools(_)) => return Flow::Stop,
            None => {}
        }
        Flow::Continue
    });
    let usage = reply.usage;
    (reply.outcome(end, ask.timeout), usage)
}

#[derive(Debug, PartialEq)]
enum Heard {
    Started,
    Text(String),
    Tools(String),
}

#[derive(Default)]
struct Reply {
    /// Claude Code said which tools it has: none.
    cleared: bool,
    text: String,
    tools: Option<String>,
    /// The final word: the answer, or what went wrong.
    result: Option<Result<String, String>>,
    usage: Usage,
}

impl Reply {
    fn feed(&mut self, line: &str) -> Option<Heard> {
        let event: Value = serde_json::from_str(line).ok()?;
        let kind = event.get("type").and_then(Value::as_str)?;
        let tools = match kind {
            "system" if event["subtype"] == "init" => {
                let named: Vec<&str> = ["tools", "mcp_servers"]
                    .iter()
                    .filter_map(|list| event.get(list)?.as_array())
                    .flatten()
                    .map(|t| t.as_str().or(t["name"].as_str()).unwrap_or("unknown"))
                    .collect();
                // Not saying is not the same as having none.
                if !event["tools"].is_array() {
                    Some("unknown".to_owned())
                } else if named.is_empty() {
                    self.cleared = true;
                    return Some(Heard::Started);
                } else {
                    Some(named.join(", "))
                }
            }
            "stream_event" if event["event"]["type"] == "content_block_start" => {
                tool(&event["event"]["content_block"])
            }
            "stream_event" => {
                let delta = &event["event"]["delta"];
                let text = delta["text"].as_str().filter(|_| self.cleared)?;
                self.text.push_str(text);
                return Some(Heard::Text(text.to_owned()));
            }
            "assistant" => event["message"]["content"]
                .as_array()
                .and_then(|blocks| blocks.iter().find_map(tool)),
            "result" => {
                let text = event["result"].as_str().unwrap_or_default().to_owned();
                let failed = event["is_error"].as_bool().unwrap_or(true);
                self.result = Some(if failed { Err(text) } else { Ok(text) });
                let count = |name: &str| event["usage"][name].as_u64().unwrap_or(0);
                let cached = count("cache_read_input_tokens");
                self.usage = Usage {
                    input_tokens: count("input_tokens")
                        + count("cache_creation_input_tokens")
                        + cached,
                    cached_input_tokens: cached,
                    output_tokens: count("output_tokens"),
                };
                None
            }
            _ => None,
        }?;
        self.tools = Some(tools.clone());
        Some(Heard::Tools(tools))
    }

    fn outcome(self, end: RunEnd, timeout: Duration) -> RawOutcome {
        if let Some(tools) = self.tools {
            tracing::warn!(%tools, "Claude Code had tools; request blocked");
            return RawOutcome::Failed(
                "Blocked: Claude Code did not turn its tools off, so RumoMail stopped before it \
                 could use one. Update Claude Code with `claude update`, then try again."
                    .into(),
            );
        }
        match end {
            RunEnd::Cancelled => RawOutcome::Cancelled,
            RunEnd::TimedOut => RawOutcome::Failed(format!(
                "Claude did not finish within {} seconds. Try again, or raise the AI timeout in \
                 Settings.",
                timeout.as_secs()
            )),
            RunEnd::Stopped => RawOutcome::Failed("The AI request was stopped.".into()),
            RunEnd::SpawnFailed(reason) => {
                RawOutcome::Failed(format!("Claude Code could not be started: {reason}"))
            }
            RunEnd::Exited { stderr_tail, .. } => match self.result {
                Some(Ok(text)) if text.trim().is_empty() && self.text.trim().is_empty() => {
                    RawOutcome::Failed("The AI returned an empty answer. Try again.".into())
                }
                Some(Ok(text)) if text.trim().is_empty() => RawOutcome::Answer(self.text),
                Some(Ok(text)) => RawOutcome::Answer(text),
                Some(Err(text)) if !text.trim().is_empty() => RawOutcome::Failed(friendly(&text)),
                _ => RawOutcome::Failed(friendly(&stderr_tail)),
            },
        }
    }
}

fn tool(block: &Value) -> Option<String> {
    block["type"]
        .as_str()
        .filter(|kind| kind.contains("tool"))
        .map(|kind| block["name"].as_str().unwrap_or(kind).to_owned())
}

pub(crate) const MODEL_REJECTED: &str = "Claude Code cannot use the selected model";

fn friendly(message: &str) -> String {
    let message: String = message
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    let lower = message.to_ascii_lowercase();
    if lower.contains("unknown option") {
        "This Claude Code is too old for RumoMail. Update it with `claude update`, then try again."
            .into()
    } else if ["/login", "not logged in", "authenticat", "oauth", "401"]
        .iter()
        .any(|sign| lower.contains(sign))
    {
        signed_out()
    } else if lower.contains("limit") || lower.contains("429") {
        format!("Claude is limiting requests. Wait a moment and try again. (It said: {message})")
    } else if lower.contains("issue with the selected model") {
        format!("{MODEL_REJECTED}. Check the AI model in Settings. (It said: {message})")
    } else if message.trim().is_empty() {
        "Claude Code stopped without an answer. Try again.".into()
    } else {
        format!("Claude Code reported an error: {message}")
    }
}

pub(crate) fn signed_out() -> String {
    "Claude Code is not signed in. Open “Choose your AI…” to sign in again.".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const INIT: &str = r#"{"type":"system","subtype":"init","tools":[],"mcp_servers":[]}"#;

    fn exited() -> RunEnd {
        RunEnd::Exited {
            code: Some(0),
            stderr_tail: String::new(),
        }
    }

    fn end(reply: Reply) -> RawOutcome {
        reply.outcome(exited(), Duration::from_secs(1))
    }

    #[test]
    fn an_answer_streams_and_counts_its_tokens() {
        let mut reply = Reply::default();
        assert_eq!(reply.feed(INIT), Some(Heard::Started));
        let text = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"po"}}}"#;
        assert_eq!(reply.feed(text), Some(Heard::Text("po".into())));
        assert_eq!(reply.feed("not json"), None);
        reply.feed(
            r#"{"type":"result","is_error":false,"result":"pong","usage":{"input_tokens":2,
                "cache_creation_input_tokens":600,"cache_read_input_tokens":60,"output_tokens":4}}"#,
        );
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 662,
                cached_input_tokens: 60,
                output_tokens: 4
            }
        );
        assert_eq!(end(reply), RawOutcome::Answer("pong".into()));
    }

    #[test]
    fn any_tool_ends_the_run() {
        for line in [
            r#"{"type":"system","subtype":"init","tools":["Read"],"mcp_servers":[]}"#,
            r#"{"type":"system","subtype":"init","tools":[],"mcp_servers":[{"name":"mail"}]}"#,
            r#"{"type":"system","subtype":"init"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"server_tool_use","name":"web"}}}"#,
        ] {
            let mut reply = Reply::default();
            assert!(
                matches!(reply.feed(line), Some(Heard::Tools(_))),
                "{line} was let through"
            );
            assert!(matches!(end(reply), RawOutcome::Failed(m) if m.starts_with("Blocked")));
        }
    }

    #[test]
    fn a_model_the_account_lacks_is_told_apart() {
        // As Claude Code words it.
        let said = "There's an issue with the selected model (claude-nope-9). It may not exist \
                    or you may not have access to it. Run --model to pick a different model.";
        assert!(friendly(said).starts_with(MODEL_REJECTED));
        assert!(!friendly("Something else").starts_with(MODEL_REJECTED));
    }

    #[test]
    fn what_goes_wrong_is_said_plainly() {
        for (said, expect) in [
            ("Not logged in · Please run /login", "not signed in"),
            ("error: unknown option '--restricted'", "too old"),
            ("You've hit your limit", "limiting"),
            ("", "without an answer"),
        ] {
            assert!(friendly(said).contains(expect), "{said}");
        }
    }

    #[test]
    fn every_request_turns_everything_off() {
        let args = args("claude-haiku-5-5", Path::new("/x/system.txt"));
        let args: Vec<&str> = args.iter().filter_map(|a| a.to_str()).collect();
        assert!(args.windows(2).any(|w| w == ["--tools", ""]));
        assert!(args.windows(2).any(|w| w == ["--setting-sources", ""]));
        for flag in ["--safe-mode", "--restricted", "--strict-mcp-config"] {
            assert!(args.contains(&flag), "{flag}");
        }
        let env = env(Path::new("/opt/x/bin/claude"), Path::new("/tmp/x"), true);
        let names: Vec<&str> = env.iter().filter_map(|(k, _)| k.to_str()).collect();
        assert!(names.iter().all(|n| !n.ends_with("_API_KEY")));
        let path = env.iter().find(|(k, _)| k == "PATH").unwrap();
        assert!(path.1.to_str().unwrap().ends_with(":/opt/x/bin"));
    }
}
