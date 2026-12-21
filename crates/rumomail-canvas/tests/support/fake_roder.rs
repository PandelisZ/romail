//! A scripted stand-in for `roder app-server --listen stdio://`.
//!
//! A small shell script (the "roder" binary the engine starts) answers
//! `--version` / `auth status` like Roder, records the arguments, the
//! environment, the working directory and the generated config of every
//! app-server launch, then runs this test binary's `fake_roder_entry` test
//! with `FAKE_RODER_DIR` set; [`entry`] then speaks the app-server
//! protocol (newline-delimited JSON-RPC, as observed with Roder 0.7.6) and
//! plays `scenario.json`:
//!
//! ```json
//! {"turns": [{"steps": [
//!   {"delta": "Reading your mail"},
//!   {"tool": {"name": "shell", "command": "ls", "output": "Exit code: 0\nWall time: 0.01 seconds\nOutput:\nnotes.md"}},
//!   {"mcp": {"tool": "canvas_emit", "args": {...}}},
//!   {"mcp": {"tool": "archive", "args": {...}, "credential": "session"}},
//!   {"approval": "shell"},
//!   {"message": "# Done", "phase": "final_answer"},
//!   {"wait_interrupt": true} | {"hang": true} | {"exit": 3} | {"sleep_ms": 200},
//!   {"read_file": "/path"}, {"shell": "env"}
//! ]}]}
//! ```
//!
//! MCP steps are real HTTP calls to the server in `mcp.json` with the
//! thread's `mcpAuthToken`, like Roder's; at `initialize` the fake lists
//! the server's tools with the configured (session) token, like Roder's
//! discovery. Everything is recorded under the fake's directory.

#![allow(dead_code)]

use parking_lot::Mutex;
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::Duration;

pub struct FakeRoder {
    pub dir: PathBuf,
    pub binary: PathBuf,
}

impl FakeRoder {
    /// A fake whose `auth status` says signed in (or out).
    pub fn new(root: &Path, scenario: Value, signed_in: bool) -> FakeRoder {
        let dir = root.join("fake-roder");
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        std::fs::write(dir.join("scenario.json"), scenario.to_string()).unwrap();
        let exe = std::env::current_exe().unwrap();
        let auth = if signed_in {
            "codex: signed in"
        } else {
            "codex: signed out"
        };
        let script = format!(
            r#"#!/bin/sh
D='{dir}'
case "$1" in
  --version) echo "roder 0.7.6 (fake)"; exit 0;;
  auth) echo "{auth}"; exit 0;;
esac
echo launch >> "$D/launches"
printf '%s\n' "$@" > "$D/args"
env > "$D/env"
pwd > "$D/cwd"
[ -f "$RODER_CONFIG_DIR/config.toml" ] && cp "$RODER_CONFIG_DIR/config.toml" "$D/config.toml"
[ -f "$RODER_CONFIG_DIR/mcp.json" ] && cp "$RODER_CONFIG_DIR/mcp.json" "$D/mcp.json"
exec /usr/bin/env FAKE_RODER_DIR="$D" '{exe}' fake_roder_entry --exact --nocapture --quiet --test-threads=1
"#,
            dir = dir.display(),
            exe = exe.display(),
        );
        let binary = dir.join("roder");
        std::fs::write(&binary, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        FakeRoder { dir, binary }
    }

    pub fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    fn jsonl(&self, name: &str) -> Vec<Value> {
        self.file(name)
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Every JSON-RPC message the client sent, in order.
    pub fn requests(&self) -> Vec<Value> {
        self.jsonl("requests.jsonl")
    }

    pub fn requests_named(&self, method: &str) -> Vec<Value> {
        self.requests()
            .into_iter()
            .filter(|r| r["method"] == method)
            .collect()
    }

    /// Results of the fake's MCP calls: `{tool, is_error, text}`.
    pub fn mcp_results(&self) -> Vec<Value> {
        self.jsonl("mcp_results.jsonl")
    }

    pub fn launches(&self) -> usize {
        self.file("launches").lines().count()
    }

    /// Wait until `name` exists (the fake writes it), up to `secs`.
    pub fn wait_for(&self, name: &str, secs: u64) -> bool {
        let until = std::time::Instant::now() + Duration::from_secs(secs);
        while std::time::Instant::now() < until {
            if self.dir.join(name).exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

// ---- the fake app-server (runs inside the test binary) ---------------------

enum Signal {
    Interrupt,
    Approved(Value),
}

struct Out(Mutex<std::io::Stdout>);

impl Out {
    fn send(&self, v: Value) {
        let mut out = self.0.lock();
        let _ = writeln!(out, "{v}");
        let _ = out.flush();
    }
    fn notify(&self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }
}

fn append(dir: &Path, name: &str, line: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(name))
        .unwrap();
    let _ = writeln!(f, "{line}");
}

/// The body of the `fake_roder_entry` test: does nothing unless started by
/// the fake script.
pub fn entry() {
    let Some(dir) = std::env::var_os("FAKE_RODER_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let scenario: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("scenario.json")).unwrap()).unwrap();
    let out = Arc::new(Out(Mutex::new(std::io::stdout())));
    // The harness has printed "running 1 test" (not JSON; the client skips
    // it). Say something non-JSON too, like Roder's warnings on stdout.
    out.0.lock().write_all(b"warning: not json\n").unwrap();
    let (sig_tx, sig_rx) = mpsc::channel::<Signal>();
    let sig_rx = Arc::new(Mutex::new(sig_rx));
    let mut threads = 0u32;
    let mut tokens: std::collections::HashMap<String, Option<String>> = Default::default();
    let cwd = std::env::current_dir().unwrap();
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        append(&dir, "requests.jsonl", &msg.to_string());
        let id = msg["id"].clone();
        let method = msg["method"].as_str().unwrap_or("").to_owned();
        let params = msg["params"].clone();
        let reply = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        match method.as_str() {
            "initialize" => {
                discover(&dir);
                out.send(reply(json!({
                    "backend": "roder", "provider": "fake", "model": "fake-1",
                    "cwd": cwd.display().to_string()
                })));
            }
            "workspace/list" => out.send(reply(json!({"workspaces": [{
                "id": "ws-1", "name": "canvas",
                "roots": [{"id": "root-1", "path": cwd.display().to_string()}],
                "defaultRootId": "root-1"
            }]}))),
            "thread/start" => {
                threads += 1;
                let thread = format!("th-{threads}");
                tokens.insert(
                    thread.clone(),
                    params["mcpAuthToken"].as_str().map(str::to_owned),
                );
                out.send(reply(json!({"thread": {"id": thread, "ephemeral": true}})));
            }
            "turn/start" => {
                // Count turns across app-server processes (a restarted
                // fake continues the scenario).
                let turns: usize = std::fs::read_to_string(dir.join("turn_count"))
                    .ok()
                    .and_then(|t| t.trim().parse().ok())
                    .unwrap_or(0usize)
                    + 1;
                std::fs::write(dir.join("turn_count"), turns.to_string()).unwrap();
                let turn_id = format!("tu-{turns}");
                let thread = params["threadId"].as_str().unwrap_or("").to_owned();
                let token = params["mcpAuthToken"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| tokens.get(&thread).cloned().flatten());
                out.send(reply(json!({"turnId": turn_id})));
                let list = scenario["turns"].as_array().cloned().unwrap_or_default();
                let steps = list
                    .get(turns - 1)
                    .or(list.last())
                    .and_then(|t| t["steps"].as_array().cloned())
                    .unwrap_or_default();
                let (out, dir, sig_rx) = (out.clone(), dir.clone(), sig_rx.clone());
                // Drain stale signals.
                while sig_rx.lock().try_recv().is_ok() {}
                std::thread::spawn(move || {
                    play(&out, &dir, &sig_rx, &thread, &turn_id, token.as_deref(), &steps)
                });
            }
            "turn/interrupt" => {
                out.send(reply(json!({})));
                let _ = sig_tx.send(Signal::Interrupt);
            }
            "thread/resolve_approval" => {
                out.send(reply(json!({})));
                let _ = sig_tx.send(Signal::Approved(params));
            }
            _ => out.send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unknown method"}})),
        }
    }
    std::process::exit(0);
}

fn play(
    out: &Out,
    dir: &Path,
    signals: &Mutex<mpsc::Receiver<Signal>>,
    thread: &str,
    turn: &str,
    token: Option<&str>,
    steps: &[Value],
) {
    let item = |done: bool,
                id: &str,
                tool: &str,
                input: Value,
                output: Option<&str>,
                failed: bool| {
        let mut item = json!({
            "type": "toolExecution", "id": id, "toolCallId": id, "toolName": tool,
            "status": if !done { "inProgress" } else if failed { "failed" } else { "completed" },
            "input": input,
        });
        if let Some(o) = output {
            item[if failed { "error" } else { "output" }] = json!(o);
        }
        out.notify(
            if done {
                "item/completed"
            } else {
                "item/started"
            },
            json!({"threadId": thread, "turnId": turn, "event": {"item": item}}),
        );
    };
    for (n, step) in steps.iter().enumerate() {
        let call_id = format!("call-{n}");
        if let Some(text) = step["delta"].as_str() {
            out.notify(
                "item/agentMessage/delta",
                json!({"threadId": thread, "turnId": turn, "event": {"itemId": "m1",
                    "delta": {"type": "agentMessageText", "delta": text, "phase": "commentary"}}}),
            );
        }
        if let Some(text) = step["message"].as_str() {
            out.notify(
                "item/completed",
                json!({"threadId": thread, "turnId": turn, "event": {"item": {
                    "type": "agentMessage", "id": format!("msg-{n}"), "text": text,
                    "phase": step["phase"].as_str().unwrap_or("final_answer"), "status": "completed"}}}),
            );
        }
        if let Some(tool) = step.get("tool") {
            let name = tool["name"].as_str().unwrap_or("shell");
            let input = match tool.get("path") {
                Some(p) => json!({"path": p}),
                None => json!({"command": tool["command"]}),
            };
            item(false, &call_id, name, input.clone(), None, false);
            let failed = tool["failed"].as_bool().unwrap_or(false);
            item(true, &call_id, name, input, tool["output"].as_str(), failed);
        }
        if let Some(command) = step["shell"].as_str() {
            // What Roder's shell tool does: `$SHELL -lc <command>` in the cwd.
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
            let output = std::process::Command::new(&shell)
                .args(["-lc", command])
                .output();
            let text = match output {
                Ok(o) => format!(
                    "Exit code: {}\nWall time: 0.01 seconds\nOutput:\n{}{}",
                    o.status.code().unwrap_or(-1),
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                ),
                Err(e) => format!("Exit code: 127\nOutput:\n{e}"),
            };
            append(dir, "shell_output", &text);
            let input = json!({"command": command});
            item(false, &call_id, "shell", input.clone(), None, false);
            item(true, &call_id, "shell", input, Some(&text), false);
        }
        if let Some(path) = step["read_file"].as_str() {
            let result = match std::fs::read(path) {
                Ok(_) => "readable".to_owned(),
                Err(e) => format!("denied: {e}"),
            };
            append(dir, "read_results", &format!("{path}\t{result}"));
        }
        if let Some(call) = step.get("mcp") {
            let tool = call["tool"].as_str().unwrap_or("");
            let input = call["args"].clone();
            item(
                false,
                &call_id,
                &format!("mcp__rumomail__{tool}"),
                input.clone(),
                None,
                false,
            );
            // `"credential": "session"`: what a shell command that read
            // `mcp.json` would present (the configured session token).
            let token = if call["credential"] == "session" {
                None
            } else {
                token
            };
            let (is_error, text) = mcp_call(dir, token, tool, input.clone());
            append(
                dir,
                "mcp_results.jsonl",
                &json!({"tool": tool, "is_error": is_error, "text": text}).to_string(),
            );
            item(
                true,
                &call_id,
                &format!("mcp__rumomail__{tool}"),
                input,
                Some(&text),
                is_error,
            );
        }
        if let Some(tool) = step["approval"].as_str() {
            out.notify(
                "thread/approvalRequested",
                json!({"threadId": thread, "turnId": turn, "approvalId": "ap-1",
                       "toolId": call_id, "toolName": tool, "reason": "policy"}),
            );
            let answer = signals.lock().recv_timeout(Duration::from_secs(10));
            let approved = matches!(&answer, Ok(Signal::Approved(p)) if p["approved"] == true && p["approvalId"] == "ap-1");
            append(
                dir,
                "approvals",
                if approved { "approved" } else { "not approved" },
            );
        }
        if let Some(ms) = step["sleep_ms"].as_u64() {
            std::thread::sleep(Duration::from_millis(ms));
        }
        if step["wait_interrupt"].as_bool() == Some(true) {
            append(dir, "waiting", "1");
            let got = signals.lock().recv_timeout(Duration::from_secs(60));
            if matches!(got, Ok(Signal::Interrupt)) {
                append(dir, "interrupted", "1");
                out.notify(
                    "turn/completed",
                    json!({"threadId": thread, "turn": {"id": turn, "status": "interrupted"}}),
                );
                return;
            }
        }
        if step["hang"].as_bool() == Some(true) {
            append(dir, "waiting", "1");
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        if let Some(code) = step["exit"].as_i64() {
            std::process::exit(code as i32);
        }
        if let Some(message) = step["fail"].as_str() {
            out.notify(
                "turn/completed",
                json!({"threadId": thread, "turn": {"id": turn, "status": "failed",
                       "error": json!({"message": message}).to_string()}}),
            );
            return;
        }
    }
    out.notify(
        "turn/completed",
        json!({"threadId": thread, "turn": {"id": turn, "status": "completed",
               "usage": {"input_tokens": 10, "output_tokens": 5}}}),
    );
}

/// The MCP server from `mcp.json`, read once at the first use (discovery at
/// `initialize`, like Roder's start-up): the canvas deletes the file once
/// `initialize` has answered.
fn mcp_config() -> Option<(String, String)> {
    static CONFIG: std::sync::OnceLock<Option<(String, String)>> = std::sync::OnceLock::new();
    CONFIG.get_or_init(read_mcp_config).clone()
}

fn read_mcp_config() -> Option<(String, String)> {
    let dir = std::env::var_os("RODER_CONFIG_DIR")?;
    let text = std::fs::read_to_string(PathBuf::from(dir).join("mcp.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let server = &v["mcpServers"]["rumomail"];
    Some((
        server["url"].as_str()?.to_owned(),
        server["headers"]["Authorization"].as_str()?.to_owned(),
    ))
}

/// Roder's MCP discovery at start: initialize + tools/list with the
/// configured credential.
fn discover(dir: &Path) {
    let Some((url, auth)) = mcp_config() else {
        return;
    };
    let (init, session) = open_session(&url, &auth);
    let list = post_in(
        &url,
        &auth,
        session.as_deref(),
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    let names: Vec<String> = list
        .1
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .map(|t| {
            t.iter()
                .filter_map(|t| t["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    std::fs::write(
        dir.join("discovery.json"),
        json!({"init_status": init.0, "list_status": list.0, "tools": names}).to_string(),
    )
    .unwrap();
}

fn mcp_call(_dir: &Path, token: Option<&str>, tool: &str, args: Value) -> (bool, String) {
    let Some((url, configured)) = mcp_config() else {
        return (true, "no MCP server configured".into());
    };
    // Roder sends the thread's token when it has one, in an MCP session it
    // opens with it (RumoMail's server requires `initialize` first).
    let auth = token.map(|t| format!("Bearer {t}")).unwrap_or(configured);
    let (_, session) = open_session(&url, &auth);
    let (status, body) = post_in(
        &url,
        &auth,
        session.as_deref(),
        &json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": {"name": tool, "arguments": args}}),
    );
    if status != 200 {
        return (true, format!("HTTP {status}"));
    }
    // An unknown tool is a JSON-RPC error, not a tool result.
    if let Some(message) = body["error"]["message"].as_str() {
        return (true, message.to_owned());
    }
    let result = &body["result"];
    (
        result["isError"].as_bool().unwrap_or(false),
        result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
    )
}

/// `initialize` + `notifications/initialized`, like an MCP client: the
/// `initialize` status and the session id the server gave (if any).
fn open_session(url: &str, auth: &str) -> ((u16, Value), Option<String>) {
    let (status, body, session) = exchange(
        url,
        auth,
        None,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "roder", "version": "0.7.6"}}}),
    );
    let _ = post_in(
        url,
        auth,
        session.as_deref(),
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    ((status, body), session)
}

/// Minimal HTTP/1.1 POST (the test server closes after each response).
pub fn post(url: &str, auth: &str, body: &Value) -> (u16, Value) {
    post_in(url, auth, None, body)
}

/// [`post`] inside an MCP session.
pub fn post_in(url: &str, auth: &str, session: Option<&str>, body: &Value) -> (u16, Value) {
    let (status, json, _) = exchange(url, auth, session, body);
    (status, json)
}

/// One request: status, JSON body and the `mcp-session-id` header.
fn exchange(
    url: &str,
    auth: &str,
    session: Option<&str>,
    body: &Value,
) -> (u16, Value, Option<String>) {
    let rest = url.strip_prefix("http://").unwrap_or(url);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let Ok(mut stream) = TcpStream::connect(host) else {
        return (0, Value::Null, None);
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let body = body.to_string();
    let request = format!(
        "POST /{path} HTTP/1.1\r\nhost: {host}\r\nauthorization: {auth}\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream\r\n{}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        session
            .map(|s| format!("mcp-session-id: {s}\r\n"))
            .unwrap_or_default(),
        body.len()
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return (0, Value::Null, None);
    }
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let (head, rest) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let session = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("mcp-session-id")
            .then(|| value.trim().to_owned())
    });
    // A JSON body, or one server-sent event carrying it.
    let json = serde_json::from_str(rest).ok().or_else(|| {
        rest.lines()
            .find_map(|l| l.strip_prefix("data:"))
            .and_then(|d| serde_json::from_str(d.trim()).ok())
    });
    (status, json.unwrap_or(Value::Null), session)
}
