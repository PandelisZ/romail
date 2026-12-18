//! The `romail-mcp` stdio bridge: a real MCP client (rmcp's child-process
//! transport) talks stdio to the binary, which proxies to the server.

mod common;

use common::*;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientInfo, Implementation};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use romail_core::mcp::{
    ActionPolicy, ConfirmationDecision, McpEvent, UNTRUSTED_CONTENT_NOTICE, tools,
};
use romail_core::time::Timestamp;
use romail_mcp::McpServer;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

const BRIDGE: &str = env!("CARGO_BIN_EXE_romail-mcp");

type Client = RunningService<RoleClient, ClientInfo>;

async fn try_connect(url: &str, token: &str) -> Result<Client, String> {
    let (url, token) = (url.to_owned(), token.to_owned());
    let transport = TokioChildProcess::new(tokio::process::Command::new(BRIDGE).configure(|c| {
        c.env_clear()
            .env("ROMAIL_MCP_URL", url)
            .env("ROMAIL_MCP_TOKEN", token)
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
    assert_eq!(info.server_info.name, "romail");
    assert_eq!(info.protocol_version.as_str(), "2025-11-25");
    let listed = client.list_all_tools().await.unwrap();
    assert_eq!(listed.len(), tools::ALL.len());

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
    assert!(message.contains("Could not connect to Romail"), "{message}");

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
        try_connect(&server.url(), "romail_mcp_wrong")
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
        .env("ROMAIL_MCP_URL", url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(token) = token {
        command.env("ROMAIL_MCP_TOKEN", token);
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
    let (out, stderr, code) = run_bridge(&url, Some("romail_mcp_wrong"), &[initialize()]);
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
        !stderr.contains("romail_mcp_wrong") && !out[0].to_string().contains("romail_mcp_wrong")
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
    assert!(stderr.contains("ROMAIL_MCP_TOKEN is not set"));
    for remote in [
        "http://example.com/mcp",
        "https://127.0.0.1:1/mcp",
        "http://192.168.0.10:47800/mcp",
    ] {
        let (out, stderr, code) = run_bridge(remote, Some(TOKEN), &[initialize()]);
        assert_eq!(code, Some(2), "{remote}");
        assert!(out.is_empty());
        assert!(stderr.contains("ROMAIL_MCP_URL is not usable"), "{stderr}");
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
    assert_eq!(out[0]["result"]["serverInfo"]["name"], "romail");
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
        .env("ROMAIL_MCP_URL", server.url())
        .env("ROMAIL_MCP_TOKEN", TOKEN)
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
