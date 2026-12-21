//! The `rumomail-mcp` stdio bridge: a real MCP client (rmcp's child-process
//! transport) talks stdio to the binary, which proxies to the server.

mod common;

use common::*;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientInfo, Implementation};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use rumomail_core::mcp::{ActionPolicy, ConfirmationDecision, McpEvent, UNTRUSTED_CONTENT_NOTICE};
use rumomail_core::time::Timestamp;
use rumomail_mcp::McpServer;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const BRIDGE: &str = env!("CARGO_BIN_EXE_rumomail-mcp");

type Client = RunningService<RoleClient, ClientInfo>;

async fn try_connect(url: &str, token: &str) -> Result<Client, String> {
    let (url, token) = (url.to_owned(), token.to_owned());
    let transport = TokioChildProcess::new(tokio::process::Command::new(BRIDGE).configure(|c| {
        c.env_clear()
            .env("RUMOMAIL_MCP_URL", url)
            .env("RUMOMAIL_MCP_TOKEN", token)
            .stderr(Stdio::null());
    }))
    .map_err(|e| e.to_string())?;
    let info = ClientInfo::new(
        ClientCapabilities::default(),
        Implementation::new("stdio-tests", "0.9"),
    );
    info.serve(transport).await.map_err(|e| format!("{e:?}"))
}

async fn call(client: &Client, tool: &str, arguments: Value) -> Value {
    let Value::Object(arguments) = arguments else {
        panic!("arguments must be an object");
    };
    let result = client
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments))
        .await
        .unwrap_or_else(|e| panic!("{tool}: protocol error {e:?}"));
    serde_json::to_value(result).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stdio_client_works_through_the_bridge() {
    let host = TestHost::new();
    let server = start(&host);
    let client = try_connect(&server.url(), TOKEN)
        .await
        .expect("bridge connects");

    let info = client.peer_info().expect("server info");
    assert_eq!(info.server_info.name, "rumomail");
    assert_eq!(info.protocol_version.as_str(), "2025-11-25");
    let listed = client.list_all_tools().await.unwrap();
    assert_eq!(listed.len(), rumomail_mcp::tools::catalog::all().count());

    // Reads.
    let accounts = data(&call(&client, "list_accounts", json!({})).await);
    assert_eq!(accounts["accounts"][0]["email"], "ada@work.example");
    let thread = call(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "t-apollo"}),
    )
    .await;
    assert_eq!(thread["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE);
    assert_eq!(data(&thread)["messages"].as_array().unwrap().len(), 3);
    // Tool errors and protocol errors come through unchanged.
    let failed = call(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "nope"}),
    )
    .await;
    assert!(error_text(&failed).contains("unknown thread"));
    assert!(
        client
            .call_tool(CallToolRequestParams::new("get_oauth_token"))
            .await
            .is_err()
    );
    // Writes reach the same service.
    let archived = data(
        &call(
            &client,
            "archive",
            json!({"account": "Work", "thread_ids": ["t-invoice"]}),
        )
        .await,
    );
    assert_eq!(archived["status"], "ok");
    assert!(
        !host
            .fake
            .labels_of(WORK, "t-invoice")
            .contains(&"INBOX".to_owned())
    );
    // The claimed client name travels through the bridge to the audit trail.
    assert!(
        host.audit_log()
            .iter()
            .any(|e| e.tool == "archive" && e.client.as_deref() == Some("stdio-tests 0.9"))
    );
    assert_eq!(server.session_count(), 1);

    // Closing stdin ends the bridge, which ends its HTTP session.
    client.cancel().await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while server.session_count() != 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(server.session_count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn confirmations_work_through_the_bridge_without_blocking_other_calls() {
    let host = TestHost::new();
    host.configure(|c| {
        c.send = ActionPolicy::Ask;
        c.confirmation_wait_secs = 30;
    });
    let server = start(&host);
    let client = try_connect(&server.url(), TOKEN)
        .await
        .expect("bridge connects");
    let events = host.broker.subscribe();

    let send = call(
        &client,
        "send_message",
        json!({"account": "Work", "to": ["grace@partner.example"], "subject": "Via stdio", "body": "Hello."}),
    );
    let answer = async {
        // Wait until the request is showing in the "app"...
        let request = loop {
            match events.recv().await.expect("broker alive") {
                McpEvent::ConfirmationRequested { request } => break request,
                _ => continue,
            }
        };
        // ...while it waits, the same client can still make other calls.
        let accounts = call(&client, "list_accounts", json!({})).await;
        assert!(!is_error(&accounts));
        assert!(host.sent().is_empty());
        assert!(host.broker.resolve(
            &request.id,
            ConfirmationDecision::Approved,
            Timestamp::now()
        ));
        request
    };
    let (sent, request) = tokio::join!(send, answer);
    assert_eq!(data(&sent)["status"], "queued");
    assert_eq!(request.request.client.as_deref(), Some("stdio-tests 0.9"));
    assert_eq!(host.sent().len(), 1);
    assert_eq!(host.sent()[0].subject, "Via stdio");
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bridge_survives_an_app_restart() {
    let host = TestHost::new();
    let mut server = start(&host);
    let port = server.port();
    let client = try_connect(&server.url(), TOKEN)
        .await
        .expect("bridge connects");
    assert!(!is_error(&call(&client, "list_accounts", json!({})).await));

    // The app goes away...
    server.stop();
    let down = client
        .call_tool(CallToolRequestParams::new("list_accounts"))
        .await;
    let message = format!("{:?}", down.expect_err("no app, no answer"));
    assert!(
        message.contains("Could not connect to RumoMail"),
        "{message}"
    );

    // ...and comes back with no memory of the session: the bridge
    // re-initialises by itself and the client just carries on.
    let server = McpServer::start_on_port(host.clone(), port).expect("restart");
    let again = call(&client, "list_accounts", json!({})).await;
    assert!(!is_error(&again), "{again}");
    assert_eq!(server.session_count(), 1);
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bridge_with_the_wrong_token_or_no_app_cannot_initialise() {
    let host = TestHost::new();
    let server = start(&host);
    assert!(
        try_connect(&server.url(), "rumomail_mcp_wrong")
            .await
            .is_err()
    );
    assert_eq!(server.session_count(), 0);

    // Nothing listens here.
    let free_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    assert!(
        try_connect(&format!("http://127.0.0.1:{free_port}/mcp"), TOKEN)
            .await
            .is_err()
    );
}

/// Run the bridge by hand: write lines, read lines.
fn run_bridge(
    url: &str,
    token: Option<&str>,
    input: &[Value],
) -> (Vec<Value>, String, Option<i32>) {
    let mut command = Command::new(BRIDGE);
    command
        .env_clear()
        .env("RUMOMAIL_MCP_URL", url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(token) = token {
        command.env("RUMOMAIL_MCP_TOKEN", token);
    }
    let mut child = command.spawn().expect("bridge starts");
    {
        let mut stdin = child.stdin.take().unwrap();
        for message in input {
            // The bridge may exit early (bad configuration).
            let _ = writeln!(stdin, "{message}");
        }
    }
    let output = child.wait_with_output().expect("bridge exits");
    let lines: Vec<Value> = BufReader::new(&output.stdout[..])
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).expect("stdout carries only JSON-RPC messages"))
        .collect();
    (
        lines,
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.code(),
    )
}

fn initialize() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"manual","version":"1"}}})
}

#[test]
fn bridge_error_messages_say_what_to_fix() {
    let host = TestHost::new();
    let server = start(&host);
    let url = server.url();

    // Wrong token: a JSON-RPC error for the initialize request, exit 1, and
    // neither stream echoes any token.
    let (out, stderr, code) = run_bridge(&url, Some("rumomail_mcp_wrong"), &[initialize()]);
    assert_eq!(code, Some(1));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["id"], 1);
    assert!(
        out[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("rejected the access token")
    );
    assert!(stderr.contains("rejected the access token"));
    assert!(
        !stderr.contains("rumomail_mcp_wrong")
            && !out[0].to_string().contains("rumomail_mcp_wrong")
    );

    // MCP switched off in the app.
    host.configure(|c| c.enabled = false);
    let (out, _, code) = run_bridge(&url, Some(TOKEN), &[initialize()]);
    assert_eq!(code, Some(1));
    assert!(
        out[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("switched off")
    );
    host.configure(|c| c.enabled = true);

    // App not running.
    let free_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let (out, _, code) = run_bridge(
        &format!("http://127.0.0.1:{free_port}/mcp"),
        Some(TOKEN),
        &[initialize()],
    );
    assert_eq!(code, Some(1));
    assert!(
        out[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Is the app running")
    );

    // Misconfiguration is caught before anything is sent.
    let (out, stderr, code) = run_bridge(&url, None, &[initialize()]);
    assert_eq!(code, Some(2));
    assert!(out.is_empty());
    assert!(stderr.contains("RUMOMAIL_MCP_TOKEN is not set"));
    for remote in [
        "http://example.com/mcp",
        "https://127.0.0.1:1/mcp",
        "http://192.168.0.10:47800/mcp",
    ] {
        let (out, stderr, code) = run_bridge(remote, Some(TOKEN), &[initialize()]);
        assert_eq!(code, Some(2), "{remote}");
        assert!(out.is_empty());
        assert!(
            stderr.contains("RUMOMAIL_MCP_URL is not usable"),
            "{stderr}"
        );
        assert!(!stderr.contains(TOKEN));
    }
}

#[test]
fn bridge_speaks_line_delimited_json_rpc() {
    let host = TestHost::new();
    let server = start(&host);
    let (out, _, code) = run_bridge(
        &server.url(),
        Some(TOKEN),
        &[
            initialize(),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":"three","method":"tools/call","params":{"name":"list_accounts","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"no/such/method"}),
        ],
    );
    assert_eq!(code, Some(0));
    // One line per response, none for the notification; ids are preserved.
    assert_eq!(out.len(), 4);
    assert_eq!(out[0]["id"], 1);
    assert_eq!(out[0]["result"]["serverInfo"]["name"], "rumomail");
    let by_id = |id: Value| {
        out.iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("no answer for {id}"))
    };
    assert_eq!(by_id(json!(2))["result"], json!({}));
    assert_eq!(by_id(json!("three"))["result"]["isError"], false);
    assert_eq!(by_id(json!(4))["error"]["code"], -32601);
    // The session was closed on exit.
    assert_eq!(server.session_count(), 0);

    // Garbage on stdin gets a parse error, not a crash.
    let mut child = Command::new(BRIDGE)
        .env_clear()
        .env("RUMOMAIL_MCP_URL", server.url())
        .env("RUMOMAIL_MCP_TOKEN", TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"this is not json\n\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let line: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(line["error"]["code"], -32700);
}

// ---------------------------------------------------------------------------
// End to end, by hand: the real binary, a real server, one line at a time
// ---------------------------------------------------------------------------

/// A running bridge process driven line by line, the way an MCP client's
/// stdio transport drives it.
struct Bridge {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<Value>,
    /// Answers that arrived while waiting for another one.
    backlog: Vec<Value>,
    next_id: i64,
}

impl Bridge {
    fn spawn(url: &str, token: &str) -> Bridge {
        let mut child = Command::new(BRIDGE)
            .env_clear()
            .env("RUMOMAIL_MCP_URL", url)
            .env("RUMOMAIL_MCP_TOKEN", token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("bridge starts");
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let message: Value =
                    serde_json::from_str(&line).expect("stdout carries only JSON-RPC messages");
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        Bridge {
            stdin: child.stdin.take(),
            child,
            lines,
            backlog: Vec::new(),
            next_id: 100,
        }
    }

    fn write(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{message}").expect("bridge reads");
        stdin.flush().unwrap();
    }

    /// Send a request without waiting; returns its id.
    fn send(&mut self, method: &str, params: Value) -> i64 {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    /// The answer to request `id` (result or error), whatever else arrives
    /// first.
    fn answer(&mut self, id: i64) -> Value {
        if let Some(at) = self.backlog.iter().position(|m| m["id"] == id) {
            return self.backlog.remove(at);
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no answer to request {id} from the bridge"));
            if message["id"] == id {
                return message;
            }
            self.backlog.push(message);
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.answer(id)
    }

    fn initialize(&mut self) -> Value {
        let answer = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "by-hand", "version": "7"},
            }),
        );
        if answer.get("result").is_some() {
            self.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        }
        answer
    }

    /// Call a tool; the `CallToolResult`. Panics on a JSON-RPC error.
    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let answer = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        assert!(answer.get("error").is_none(), "{name}: {answer}");
        answer["result"].clone()
    }

    /// Call a tool that cannot be delivered; the JSON-RPC error message.
    fn tool_error(&mut self, name: &str, arguments: Value) -> String {
        let answer = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        answer["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("expected a JSON-RPC error: {answer}"))
            .to_owned()
    }

    /// Close stdin and wait for the process; its exit code.
    fn finish(mut self) -> Option<i32> {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                return status.code();
            }
            assert!(Instant::now() < deadline, "the bridge did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Never leave a bridge process behind, also when a test fails.
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// The whole life of a stdio client against the real binary and a real
/// HTTP server: handshake, tool list, a read, a write the user confirms in
/// the app, a rejected token, the app going away and coming back.
#[test]
fn the_bridge_end_to_end() {
    let host = TestHost::new();
    // The settings a user starts with: sending asks in the app.
    host.configure(|c| {
        c.send = ActionPolicy::Ask;
        c.confirmation_wait_secs = 30;
    });
    let mut server = start(&host);
    let port = server.port();
    let mut bridge = Bridge::spawn(&server.url(), TOKEN);

    // initialize
    let init = bridge.initialize();
    assert_eq!(init["result"]["serverInfo"]["name"], "rumomail");
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert_eq!(server.session_count(), 1);

    // tools/list: the whole table, schemas included.
    let listed = bridge.request("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().expect("tools");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    let expected: Vec<&str> = rumomail_mcp::tools::catalog::all()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(names, expected);
    assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));

    // A read: mail content arrives behind the untrusted-content notice, and
    // the one-time code in the mailbox does not arrive at all.
    let thread = bridge.tool(
        "get_thread",
        json!({"account": "Work", "thread_id": "t-otp"}),
    );
    assert_eq!(thread["isError"], false);
    assert_eq!(thread["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE);
    assert!(
        data(&thread)["messages"][0]["body"]
            .as_str()
            .unwrap()
            .contains("It expires in 10 minutes")
    );
    assert!(!thread.to_string().contains(OTP));

    // A write that needs the user: the call waits while the confirmation is
    // showing in the app, other calls keep working, and it runs once the
    // user approves.
    let events = host.broker.subscribe();
    let sending = bridge.send(
        "tools/call",
        json!({"name": "send_message", "arguments": {
            "account": "Work", "to": ["grace@partner.example"],
            "subject": "By hand", "body": "Hello from the bridge."
        }}),
    );
    let request = loop {
        match events.recv_blocking().expect("broker alive") {
            McpEvent::ConfirmationRequested { request } => break request,
            _ => continue,
        }
    };
    assert_eq!(request.request.tool, "send_message");
    assert_eq!(request.request.client.as_deref(), Some("by-hand 7"));
    assert!(
        request
            .request
            .details
            .iter()
            .any(|d| d.label == "Body" && d.value.contains("Hello from the bridge."))
    );
    let meanwhile = bridge.tool("list_accounts", json!({}));
    assert_eq!(meanwhile["isError"], false);
    assert!(host.sent().is_empty(), "nothing leaves before the approval");
    assert!(host.broker.resolve(
        &request.id,
        ConfirmationDecision::Approved,
        Timestamp::now()
    ));
    let sent = bridge.answer(sending);
    assert_eq!(data(&sent["result"])["status"], "queued");
    assert_eq!(host.sent().len(), 1);
    assert_eq!(host.sent()[0].subject, "By hand");
    // And one the user declines.
    let events = host.broker.subscribe();
    let sending = bridge.send(
        "tools/call",
        json!({"name": "send_message", "arguments": {
            "account": "Work", "to": ["grace@partner.example"], "subject": "No", "body": "No."
        }}),
    );
    let request = loop {
        match events.recv_blocking().expect("broker alive") {
            McpEvent::ConfirmationRequested { request } => break request,
            _ => continue,
        }
    };
    host.broker
        .resolve(&request.id, ConfirmationDecision::Denied, Timestamp::now());
    let refused = bridge.answer(sending);
    assert!(error_text(&refused["result"]).contains("denied"));
    assert_eq!(host.sent().len(), 1);

    // Auth failure: the user regenerated the token in Settings. The bridge
    // says what to do and echoes no token; with the old token back it works
    // again, in the same process.
    *host.token.lock() = "rumomail_mcp_regenerated".to_owned();
    let message = bridge.tool_error("list_accounts", json!({}));
    assert!(message.contains("rejected the access token"), "{message}");
    assert!(message.contains("RUMOMAIL_MCP_TOKEN"), "{message}");
    assert!(!message.contains(TOKEN) && !message.contains("rumomail_mcp_regenerated"));
    *host.token.lock() = TOKEN.to_owned();
    assert_eq!(bridge.tool("list_accounts", json!({}))["isError"], false);

    // MCP switched off in the app, then on again.
    host.configure(|c| c.enabled = false);
    let message = bridge.tool_error("list_accounts", json!({}));
    assert!(message.contains("switched off"), "{message}");
    host.configure(|c| c.enabled = true);
    assert_eq!(bridge.tool("list_accounts", json!({}))["isError"], false);

    // Server not running: a clear error for each request, and the bridge
    // stays up.
    server.stop();
    for _ in 0..2 {
        let message = bridge.tool_error("list_accounts", json!({}));
        assert!(
            message.contains("Could not connect to RumoMail")
                && message.contains("Is the app running"),
            "{message}"
        );
    }
    let answer = bridge.request("ping", json!({}));
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Could not connect")
    );

    // The app is back, with no memory of the session: the next call simply
    // works (the bridge replays the handshake), as the same claimed client.
    let server = McpServer::start_on_port(host.clone(), port).expect("restart");
    let again = bridge.tool(
        "archive",
        json!({"account": "Work", "thread_ids": ["t-invoice"]}),
    );
    assert_eq!(data(&again)["status"], "ok");
    assert_eq!(server.session_count(), 1);
    assert!(
        host.audit_log()
            .iter()
            .any(|e| e.tool == "archive" && e.client.as_deref() == Some("by-hand 7"))
    );
    assert_eq!(bridge.request("ping", json!({}))["result"], json!({}));

    // Closing stdin ends the bridge cleanly and ends its session.
    assert_eq!(bridge.finish(), Some(0));
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.session_count() != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(server.session_count(), 0);
}

/// Many calls in flight when the app restarts all meet a dead session at
/// once. They must share one new session, and every one must be answered.
#[test]
fn concurrent_calls_after_a_restart_share_one_new_session() {
    let host = TestHost::new();
    let mut server = start(&host);
    let port = server.port();
    let mut bridge = Bridge::spawn(&server.url(), TOKEN);
    assert!(bridge.initialize().get("result").is_some());
    assert_eq!(bridge.tool("list_accounts", json!({}))["isError"], false);

    for round in 0..3 {
        server.stop();
        server = McpServer::start_on_port(host.clone(), port).expect("restart");
        assert_eq!(server.session_count(), 0);
        let ids: Vec<i64> = (0..12)
            .map(|_| {
                bridge.send(
                    "tools/call",
                    json!({"name": "list_labels", "arguments": {"account": "Work"}}),
                )
            })
            .collect();
        for id in ids {
            let answer = bridge.answer(id);
            assert_eq!(
                answer["result"]["isError"], false,
                "round {round}: {answer}"
            );
        }
        assert_eq!(server.session_count(), 1, "round {round}");
    }
    assert_eq!(bridge.finish(), Some(0));
}

/// MCP clients often start their servers before the app is running. The
/// bridge says so, stays up, and works as soon as the client tries again.
#[test]
fn a_bridge_started_before_the_app_recovers_when_the_app_starts() {
    let host = TestHost::new();
    let port = free_port();
    let mut bridge = Bridge::spawn(&format!("http://127.0.0.1:{port}/mcp"), TOKEN);

    let refused = bridge.initialize();
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Is the app running"),
        "{refused}"
    );
    // Anything sent anyway gets the same clear answer, not silence.
    let message = bridge.tool_error("list_accounts", json!({}));
    assert!(
        message.contains("Could not connect to RumoMail"),
        "{message}"
    );

    let server = McpServer::start_on_port(host.clone(), port).expect("the app starts");
    // A request without a handshake is refused by the app, with its reason.
    let message = bridge.tool_error("list_accounts", json!({}));
    assert!(message.contains("initialize first"), "{message}");
    assert_eq!(server.session_count(), 0);

    let init = bridge.initialize();
    assert_eq!(init["result"]["serverInfo"]["name"], "rumomail", "{init}");
    assert_eq!(bridge.tool("list_accounts", json!({}))["isError"], false);
    assert_eq!(server.session_count(), 1);
    // It ended well: exit code 0, although the first handshake failed.
    assert_eq!(bridge.finish(), Some(0));
}

#[test]
fn an_oversized_line_is_refused_without_ending_the_bridge() {
    let host = TestHost::new();
    let server = start(&host);
    let mut bridge = Bridge::spawn(&server.url(), TOKEN);
    assert!(bridge.initialize().get("result").is_some());

    let huge = "x".repeat(rumomail_mcp::bridge::MAX_LINE_BYTES + 1);
    let line = json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {
        "name": "create_draft", "arguments": {"account": "Work", "body": huge}
    }});
    // Written from another thread: the bridge skips the line as it reads.
    let stdin = bridge.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        let mut stdin = stdin;
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        stdin
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let refusal = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let message = bridge.lines.recv_timeout(left).expect("an answer");
        if message["error"]["code"] == -32600 {
            break message;
        }
    };
    assert!(
        refusal["error"]["message"]
            .as_str()
            .unwrap()
            .contains("too large")
    );
    bridge.stdin = Some(writer.join().unwrap());
    assert!(host.fake.state.lock().drafts.is_empty());
    // Still serving.
    assert_eq!(bridge.tool("list_accounts", json!({}))["isError"], false);
    assert_eq!(bridge.finish(), Some(0));
}
