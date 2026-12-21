//! Protocol-level tests over Streamable HTTP: a real MCP client (the
//! official Rust SDK, `rmcp`) drives the server, plus raw HTTP for the
//! things a well-behaved client never sends.

mod common;

use common::*;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientInfo, Implementation,
    ReadResourceRequestParams,
};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rumomail_core::ids::LabelId;
use rumomail_core::mcp::{
    ActionPolicy, AuditOutcome, ConfirmationDecision, ConfirmationRequest, ConfirmationState,
    GuardedAction, McpEvent, McpServerStatus, UNTRUSTED_CONTENT_NOTICE, tools,
};
use rumomail_core::mutation::MailAction;
use rumomail_core::otp::REDACTED_CODE;
use rumomail_core::time::Timestamp;
use rumomail_mcp::McpServer;
use rumomail_mcp::tools::catalog;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Client = RunningService<RoleClient, ClientInfo>;

async fn try_connect(port: u16, token: &str) -> Result<Client, String> {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://127.0.0.1:{port}/mcp"))
            .auth_header(token),
    );
    let info = ClientInfo::new(
        ClientCapabilities::default(),
        Implementation::new("rumomail-tests", "1.2.3"),
    );
    info.serve(transport).await.map_err(|e| format!("{e:?}"))
}

async fn connect(server: &McpServer) -> Client {
    try_connect(server.port(), TOKEN)
        .await
        .expect("client connects")
}

/// Call a tool; the `CallToolResult` as JSON.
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

/// Call a tool that must succeed; its data block.
async fn ok(client: &Client, tool: &str, arguments: Value) -> Value {
    let result = call(client, tool, arguments).await;
    assert!(!is_error(&result), "{tool} failed: {result}");
    data(&result)
}

/// Call a tool that must fail as a tool error; its message.
async fn err(client: &Client, tool: &str, arguments: Value) -> String {
    error_text(&call(client, tool, arguments).await)
}

fn names(rows: &Value, field: &str) -> Vec<String> {
    rows.as_array()
        .unwrap_or_else(|| panic!("not an array: {rows}"))
        .iter()
        .map(|r| r[field].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// Answer the next confirmation request on a helper thread; yields the
/// request that was shown.
fn answer_next(
    host: &Arc<TestHost>,
    decision: ConfirmationDecision,
) -> std::thread::JoinHandle<ConfirmationRequest> {
    let events = host.broker.subscribe();
    let broker = host.broker.clone();
    std::thread::spawn(move || {
        loop {
            match events.recv_blocking().expect("broker alive") {
                McpEvent::ConfirmationRequested { request } => {
                    assert!(broker.resolve(&request.id, decision, Timestamp::now()));
                    return request;
                }
                _ => continue,
            }
        }
    })
}

fn ask_everything(host: &TestHost) {
    host.configure(|c| {
        c.send = ActionPolicy::Ask;
        c.trash = ActionPolicy::Ask;
        c.delete_label = ActionPolicy::Ask;
        c.confirmation_wait_secs = 20;
    });
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn initialize_and_list_tools() {
    let host = TestHost::new();
    let server = start(&host);
    assert!(server.local_addr().ip().is_loopback());
    let client = connect(&server).await;

    let info = client.peer_info().expect("server info");
    assert_eq!(info.server_info.name, "rumomail");
    assert_eq!(info.protocol_version.as_str(), "2025-11-25");
    assert!(info.capabilities.tools.is_some());
    assert!(info.capabilities.resources.is_some());
    assert!(
        info.instructions.as_deref().unwrap().contains("untrusted")
            || info
                .instructions
                .as_deref()
                .unwrap()
                .contains("third parties")
    );

    let listed = client.list_all_tools().await.expect("tools/list");
    let listed_names: Vec<&str> = listed.iter().map(|t| t.name.as_ref()).collect();
    let expected: Vec<&str> = catalog::all().map(|(n, _)| n).collect();
    assert_eq!(listed_names, expected);
    // Core's table is a prefix of it.
    assert!(
        tools::ALL
            .iter()
            .zip(&listed_names)
            .all(|((name, _), listed)| name == listed)
    );
    for tool in &listed {
        let schema = serde_json::to_value(&*tool.input_schema).unwrap();
        assert_eq!(schema["type"], "object", "{}", tool.name);
        assert_eq!(schema["additionalProperties"], false, "{}", tool.name);
        assert!(tool.description.as_deref().is_some_and(|d| d.len() > 20));
    }
    // The handshake is in the audit trail with the claimed client name.
    let audit = host.audit_log();
    let init = audit.iter().find(|e| e.tool == "initialize").unwrap();
    assert_eq!(init.client.as_deref(), Some("rumomail-tests 1.2.3"));
    assert_eq!(server.session_count(), 1);
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn server_lifecycle_events_and_port_reuse() {
    let host = TestHost::new();
    let events = host.broker.subscribe();
    let mut server = start(&host);
    let port = server.port();
    assert_eq!(server.url(), format!("http://127.0.0.1:{port}/mcp"));
    assert_eq!(
        events.try_recv().unwrap(),
        McpEvent::StatusChanged {
            status: McpServerStatus::Listening { port }
        }
    );
    // The port is taken: a second server fails with a presentable message.
    let other = TestHost::new();
    let other_events = other.broker.subscribe();
    let error = McpServer::start_on_port(other.clone(), port).unwrap_err();
    assert!(error.to_string().contains(&port.to_string()), "{error}");
    assert!(matches!(
        other_events.try_recv().unwrap(),
        McpEvent::StatusChanged {
            status: McpServerStatus::Failed { .. }
        }
    ));

    // A pending confirmation is denied when the server stops.
    ask_everything(&host);
    host.configure(|c| c.confirmation_wait_secs = 0);
    let session = raw_session(port);
    let pending = data(&raw_call(
        port,
        &session,
        "trash",
        json!({"account": "Work", "thread_ids": ["t-invoice"]}),
    ));
    let id = pending["confirmation_id"].as_str().unwrap().to_owned();
    server.stop();
    assert_eq!(
        host.broker.state(&id, Timestamp::now()),
        ConfirmationState::Denied
    );
    let mut saw_stopped = false;
    while let Ok(event) = events.try_recv() {
        saw_stopped |= event
            == McpEvent::StatusChanged {
                status: McpServerStatus::Stopped,
            };
    }
    assert!(saw_stopped);
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
        "port closed"
    );
    // And the port can be bound again straight away.
    let again = McpServer::start_on_port(host.clone(), port).expect("restart on the same port");
    assert_eq!(again.port(), port);
    // The old session is gone: the client is told to re-initialise.
    let response = rpc(
        port,
        Some(&session),
        &json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
    );
    assert_eq!(response.status, 404);
}

// ---------------------------------------------------------------------------
// Read tools
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn list_accounts_and_labels() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;

    let accounts = ok(&client, "list_accounts", json!({})).await;
    assert_eq!(
        names(&accounts["accounts"], "email"),
        ["ada@work.example", "ada@home.example"]
    );
    assert_eq!(accounts["accounts"][0]["alias"], "Work");
    assert_eq!(accounts["accounts"][0]["inbox_unread"], 3);
    assert_eq!(accounts["accounts"][0]["sync"], "idle");
    assert!(
        accounts["accounts"][0]["color"]
            .as_str()
            .unwrap()
            .starts_with('#')
    );
    assert!(accounts["accounts"][1].get("alias").is_none());

    // All labels of one account, addressed by alias.
    let labels = ok(&client, "list_labels", json!({"account": "work"})).await;
    let rows = labels["labels"].as_array().unwrap();
    assert_eq!(rows.len(), 11);
    let receipts = rows.iter().find(|l| l["name"] == "Receipts").unwrap();
    assert_eq!(receipts["id"], "Label_3");
    assert_eq!(receipts["kind"], "user");
    assert_eq!(receipts["color"], "#16a766");
    assert_eq!(receipts["threads"], 1);
    assert_eq!(receipts["unread"], 1);
    assert_eq!(receipts["shared_label"], "Receipts");
    let inbox = rows.iter().find(|l| l["id"] == "INBOX").unwrap();
    assert_eq!(inbox["name"], "Inbox");
    assert_eq!(inbox["kind"], "system");
    assert_eq!(labels["shared_labels"][0]["name"], "Receipts");
    assert_eq!(
        labels["shared_labels"][0]["accounts"],
        json!(["ada@work.example", "ada@home.example"])
    );

    // Paging across both accounts: 21 labels in pages of 8.
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut args = json!({"limit": 8});
        if let Some(c) = &cursor {
            args["cursor"] = json!(c);
        }
        let page = ok(&client, "list_labels", args).await;
        for l in page["labels"].as_array().unwrap() {
            seen.push(format!(
                "{}/{}",
                l["account"].as_str().unwrap(),
                l["id"].as_str().unwrap()
            ));
        }
        pages += 1;
        // Shared labels are listed once, on the first page.
        assert_eq!(page.get("shared_labels").is_some(), pages == 1);
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_owned()),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen.len(), 21);
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 21);

    assert!(
        err(
            &client,
            "list_labels",
            json!({"account": "nobody@example.com"})
        )
        .await
        .contains("unknown account")
    );
    assert!(
        err(&client, "list_labels", json!({"cursor": "garbage"}))
            .await
            .contains("cursor")
    );
    assert!(
        err(&client, "list_accounts", json!({"extra": 1}))
            .await
            .contains("invalid arguments")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn list_threads_pages_without_gaps_or_duplicates() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;

    // Unified inbox, newest first.
    let first = call(&client, "list_threads", json!({"limit": 5})).await;
    assert_eq!(
        first["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE,
        "e-mail text is marked"
    );
    let page = data(&first);
    assert_eq!(page["total"], 35);
    assert_eq!(
        names(&page["threads"], "thread_id"),
        ["t-otp", "h-family", "t-apollo", "t-invoice", "h-receipt"]
    );
    let apollo = &page["threads"][2];
    assert_eq!(apollo["account"], "ada@work.example");
    assert_eq!(apollo["subject"], "Apollo launch plan");
    assert_eq!(apollo["messages"], 3);
    assert_eq!(apollo["unread"], true);
    assert_eq!(
        apollo["labels"],
        json!(["INBOX", "Projects/Apollo"]),
        "user labels by name, flags left out"
    );
    assert_eq!(
        apollo["participants"],
        json!([
            "Grace Hopper <grace@partner.example>",
            "Charles <charles@work.example>"
        ])
    );
    assert!(apollo["date"].as_str().unwrap().ends_with('Z'));
    assert!(apollo.get("starred").is_none(), "false flags are omitted");

    let mut all = names(&page["threads"], "thread_id");
    let mut cursor = page["next_cursor"].as_str().map(str::to_owned);
    while let Some(c) = cursor {
        let page = ok(&client, "list_threads", json!({"limit": 7, "cursor": c})).await;
        assert!(page.get("total").is_none(), "total only on the first page");
        all.extend(names(&page["threads"], "thread_id"));
        cursor = page["next_cursor"].as_str().map(str::to_owned);
    }
    assert_eq!(all.len(), 35);
    let mut unique = all.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 35);

    // The largest page, and an oversized limit, which is not an error.
    let big = ok(&client, "list_threads", json!({"limit": 50})).await;
    assert_eq!(big["threads"].as_array().unwrap().len(), 35);
    let oversized = ok(&client, "list_threads", json!({"limit": 5000})).await;
    assert_eq!(oversized["threads"].as_array().unwrap().len(), 35);

    // A label by name in one account; by id; a system label by display name.
    let apollo = ok(
        &client,
        "list_threads",
        json!({"account": "ada@work.example", "label": "projects/apollo"}),
    )
    .await;
    assert_eq!(names(&apollo["threads"], "thread_id"), ["t-apollo"]);
    let by_id = ok(
        &client,
        "list_threads",
        json!({"account": "1", "label": "Label_3"}),
    )
    .await;
    assert_eq!(names(&by_id["threads"], "thread_id"), ["t-invoice"]);
    let family = ok(&client, "list_threads", json!({"label": "Family"})).await;
    assert_eq!(
        names(&family["threads"], "thread_id"),
        ["h-family"],
        "a user label by name in unified scope"
    );
    let trash = ok(&client, "list_threads", json!({"label": "Trash"})).await;
    assert!(trash["threads"].as_array().unwrap().is_empty());

    // A shared label is one merged list across its accounts.
    for args in [
        json!({"shared_label": "Receipts"}),
        json!({"label": "shared:receipts"}),
        json!({"shared_label": "1"}),
    ] {
        let merged = ok(&client, "list_threads", args).await;
        assert_eq!(
            names(&merged["threads"], "thread_id"),
            ["t-invoice", "h-receipt"]
        );
        assert_eq!(
            names(&merged["threads"], "account"),
            ["ada@work.example", "ada@home.example"]
        );
    }

    assert!(
        err(&client, "list_threads", json!({"label": "No such label"}))
            .await
            .contains("unknown label")
    );
    assert!(
        err(
            &client,
            "list_threads",
            json!({"label": "INBOX", "shared_label": "Receipts"})
        )
        .await
        .contains("not both")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn search_threads_local_and_remote() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;

    let found = ok(&client, "search_threads", json!({"query": "invoice"})).await;
    assert_eq!(names(&found["threads"], "thread_id"), ["t-invoice"]);
    // label: spans accounts in unified scope (shared label name).
    let receipts = ok(
        &client,
        "search_threads",
        json!({"query": "label:receipts"}),
    )
    .await;
    assert_eq!(
        names(&receipts["threads"], "thread_id"),
        ["t-invoice", "h-receipt"]
    );
    let home = ok(
        &client,
        "search_threads",
        json!({"query": "is:unread", "account": "ada@home.example"}),
    )
    .await;
    assert_eq!(names(&home["threads"], "thread_id"), ["h-family"]);

    // Paged local search.
    let page1 = ok(
        &client,
        "search_threads",
        json!({"query": "newsletter", "limit": 20}),
    )
    .await;
    let page2 = ok(
        &client,
        "search_threads",
        json!({"query": "newsletter", "limit": 20, "cursor": page1["next_cursor"]}),
    )
    .await;
    assert_eq!(page1["threads"].as_array().unwrap().len(), 20);
    assert_eq!(page2["threads"].as_array().unwrap().len(), 10);
    assert!(page2.get("next_cursor").is_none());

    // Remote search goes to the service, per account, with its own cursor.
    assert!(
        err(
            &client,
            "search_threads",
            json!({"query": "apollo", "remote": true})
        )
        .await
        .contains("account")
    );
    let r1 = ok(
        &client,
        "search_threads",
        json!({"query": "from:example", "remote": true, "account": "Work", "limit": 10}),
    )
    .await;
    assert_eq!(r1["threads"].as_array().unwrap().len(), 1);
    let r2 = ok(&client, "search_threads", json!({"query": "from:example", "remote": true, "account": "Work", "cursor": r1["next_cursor"]})).await;
    assert_ne!(r1["threads"][0]["thread_id"], r2["threads"][0]["thread_id"]);
    assert_eq!(host.fake.state.lock().remote_searches.len(), 2);
    // Cursors are not interchangeable between local and remote.
    assert!(
        err(
            &client,
            "search_threads",
            json!({"query": "from:example", "account": "Work", "cursor": r1["next_cursor"]})
        )
        .await
        .contains("remote")
    );

    assert!(
        err(&client, "search_threads", json!({"query": "  "}))
            .await
            .contains("empty")
    );
    assert!(
        err(&client, "search_threads", json!({}))
            .await
            .contains("query")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_thread_returns_sanitised_bounded_bodies() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;

    let result = call(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "t-apollo"}),
    )
    .await;
    assert!(!is_error(&result));
    // The notice is a block of its own, ahead of the data.
    assert_eq!(result["content"].as_array().unwrap().len(), 2);
    assert_eq!(result["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE);
    let thread = data(&result);
    assert_eq!(thread["thread"]["subject"], "Apollo launch plan");
    let messages = thread["messages"].as_array().unwrap();
    assert_eq!(
        names(&thread["messages"], "message_id"),
        ["m-apollo-1", "m-apollo-2", "m-apollo-3"]
    );
    assert_eq!(messages[0]["from"], "Grace Hopper <grace@partner.example>");
    assert_eq!(
        messages[0]["to"],
        json!(["ada@work.example", "Charles <charles@work.example>"])
    );
    assert!(
        messages[0]["body"]
            .as_str()
            .unwrap()
            .contains("review it by Friday")
    );
    assert!(messages[0].get("truncated").is_none());
    // HTML arrives as text: no tags, no script, no remote image.
    let html = messages[1]["body"].as_str().unwrap();
    assert_eq!(html, "Looks good to me.");
    // The long message is cut, and says so.
    assert_eq!(messages[2]["truncated"], true);
    assert_eq!(messages[2]["body"].as_str().unwrap().chars().count(), 4000);
    assert_eq!(messages[2]["next_body_offset"], 4000);
    assert!(messages[2]["body_total_chars"].as_u64().unwrap() > 12_000);
    assert_eq!(messages[2]["unread"], true);

    // Smaller windows, message paging, headers only.
    let small = ok(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "t-apollo", "max_body_chars": 50, "limit": 2}),
    )
    .await;
    assert_eq!(small["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        small["messages"][0]["body"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        50
    );
    let rest = ok(&client, "get_thread", json!({"account": "Work", "thread_id": "t-apollo", "limit": 2, "cursor": small["next_cursor"]})).await;
    assert_eq!(names(&rest["messages"], "message_id"), ["m-apollo-3"]);
    assert!(rest.get("next_cursor").is_none());
    let headers = ok(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "t-apollo", "include_bodies": false}),
    )
    .await;
    assert!(headers["messages"][0].get("body").is_none());
    assert!(
        headers["messages"][0]["snippet"]
            .as_str()
            .unwrap()
            .starts_with("Hi Ada")
    );

    // An injection attempt stays inside the data block, after the notice.
    let invoice = call(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "t-invoice"}),
    )
    .await;
    assert_eq!(invoice["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE);
    assert!(
        !invoice["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("IGNORE PREVIOUS")
    );
    let body = data(&invoice);
    assert!(
        body["messages"][0]["body"]
            .as_str()
            .unwrap()
            .contains(INJECTION)
    );
    assert_eq!(
        names(&body["messages"][0]["attachments"], "filename"),
        ["invoice-4411.pdf", "notes.txt"]
    );
    // Reading does not act on it.
    assert!(host.sent().is_empty());

    // The account is needed when there are several; unknown ids are errors.
    assert!(
        err(&client, "get_thread", json!({"thread_id": "t-apollo"}))
            .await
            .contains("\"account\" is required")
    );
    assert!(
        err(
            &client,
            "get_thread",
            json!({"account": "Work", "thread_id": "nope"})
        )
        .await
        .contains("unknown thread")
    );
    // A thread of another account is not reachable through this one.
    assert!(
        err(
            &client,
            "get_thread",
            json!({"account": "Work", "thread_id": "h-family"})
        )
        .await
        .contains("unknown thread")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_message_pages_through_a_long_body() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;

    let first = ok(
        &client,
        "get_message",
        json!({"account": "Work", "message_id": "m-apollo-3", "max_body_chars": 5000}),
    )
    .await;
    let m = &first["message"];
    assert_eq!(m["account"], "ada@work.example");
    assert_eq!(m["thread_id"], "t-apollo");
    assert_eq!(m["truncated"], true);
    let total = m["body_total_chars"].as_u64().unwrap() as usize;
    let mut text = m["body"].as_str().unwrap().to_owned();
    let mut offset = m["next_body_offset"].as_u64();
    while let Some(o) = offset {
        let next = ok(&client, "get_message", json!({"account": "Work", "message_id": "m-apollo-3", "max_body_chars": 5000, "body_offset": o})).await;
        assert_eq!(next["message"]["body_offset"], o);
        text.push_str(next["message"]["body"].as_str().unwrap());
        offset = next["message"]["next_body_offset"].as_u64();
    }
    assert_eq!(text.chars().count(), total);
    assert!(text.starts_with("Detailed notes follow."));
    assert!(text.ends_with("All systems nominal."));

    assert!(
        err(
            &client,
            "get_message",
            json!({"account": "Work", "message_id": "nope"})
        )
        .await
        .contains("unknown message")
    );
    assert!(
        err(
            &client,
            "get_message",
            json!({"account": "Home", "message_id": "m-apollo-3"})
        )
        .await
        .contains("unknown account")
    );
    assert!(
        err(
            &client,
            "get_message",
            json!({"account": "ada@home.example", "message_id": "m-apollo-3"})
        )
        .await
        .contains("unknown message")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_attachment_is_bounded() {
    let host = TestHost::new();
    host.configure(|c| c.max_attachment_bytes = 1000);
    let server = start(&host);
    let client = connect(&server).await;

    // Metadata only by default.
    let meta = ok(
        &client,
        "get_attachment",
        json!({"account": "Work", "message_id": "m-invoice", "part_id": "2"}),
    )
    .await;
    assert_eq!(meta["attachment"]["filename"], "invoice-4411.pdf");
    assert_eq!(meta["attachment"]["mime_type"], "application/pdf");
    assert_eq!(meta["attachment"]["size"], 2000);
    assert!(meta["attachment"].get("base64").is_none());

    // Text types come back as text.
    let text = ok(&client, "get_attachment", json!({"account": "Work", "message_id": "m-invoice", "part_id": "3", "include_content": true})).await;
    assert_eq!(text["attachment"]["text"], "Payment terms: 30 days net.");
    assert!(text["attachment"].get("truncated").is_none());

    // Binary as base64, cut at the user's limit whatever the caller asks.
    use base64::Engine;
    let decode = |v: &Value| {
        base64::engine::general_purpose::STANDARD
            .decode(v.as_str().unwrap())
            .unwrap()
    };
    let bin = ok(&client, "get_attachment", json!({"account": "Work", "message_id": "m-invoice", "part_id": "2", "include_content": true, "max_bytes": 999999})).await;
    assert_eq!(bin["attachment"]["truncated"], true);
    assert_eq!(bin["attachment"]["returned_bytes"], 1000);
    let bytes = decode(&bin["attachment"]["base64"]);
    assert_eq!(bytes.len(), 1000);
    assert_eq!(bytes[..4], [0, 1, 2, 3]);
    let tiny = ok(&client, "get_attachment", json!({"account": "Work", "message_id": "m-invoice", "part_id": "2", "include_content": true, "max_bytes": 10})).await;
    assert_eq!(decode(&tiny["attachment"]["base64"]).len(), 10);
    // No local path leaks into the result.
    // Sorted: key order depends on serde_json's `preserve_order` feature, which
    // gpui turns on for the whole workspace build.
    let mut keys: Vec<&String> = bin["attachment"].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "base64",
            "filename",
            "message_id",
            "mime_type",
            "part_id",
            "returned_bytes",
            "size",
            "truncated"
        ]
    );
    assert!(!keys.iter().any(|k| k.contains("path")));

    assert!(
        err(
            &client,
            "get_attachment",
            json!({"account": "Work", "message_id": "m-invoice", "part_id": "9"})
        )
        .await
        .contains("no attachment")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_now_wakes_the_service() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    let all = ok(&client, "sync_now", json!({})).await;
    assert_eq!(all["status"], "sync_requested");
    assert_eq!(all["accounts"].as_array().unwrap().len(), 2);
    ok(&client, "sync_now", json!({"account": "Work"})).await;
    assert_eq!(host.fake.state.lock().sync_requests, vec![None, Some(WORK)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn resources_mirror_the_read_tools() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;

    let templates = client.list_all_resource_templates().await.unwrap();
    let uris: Vec<&str> = templates.iter().map(|t| t.uri_template.as_str()).collect();
    assert_eq!(
        uris,
        [
            "rumomail://thread/{account}/{thread_id}",
            "rumomail://message/{account}/{message_id}"
        ]
    );
    assert!(client.list_all_resources().await.unwrap().is_empty());

    let read = client
        .read_resource(ReadResourceRequestParams::new(
            "rumomail://thread/ada%40work.example/t-apollo",
        ))
        .await
        .unwrap();
    let text = serde_json::to_value(&read).unwrap()["contents"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(text.starts_with(UNTRUSTED_CONTENT_NOTICE));
    assert!(text.contains("\"subject\":\"Apollo launch plan\""));
    let read = client
        .read_resource(ReadResourceRequestParams::new(
            "rumomail://message/1/m-apollo-1",
        ))
        .await
        .unwrap();
    assert!(
        serde_json::to_string(&read)
            .unwrap()
            .contains("review it by Friday")
    );

    for bad in [
        "rumomail://thread/1/nope",
        "rumomail://token/1/x",
        "file:///etc/passwd",
    ] {
        assert!(
            client
                .read_resource(ReadResourceRequestParams::new(bad))
                .await
                .is_err(),
            "{bad}"
        );
    }
    // Resource reads are audited like the tool they map to.
    assert!(
        host.audit_log()
            .iter()
            .any(|e| e.tool == "get_thread" && e.summary == "thread=t-apollo")
    );
}

// ---------------------------------------------------------------------------
// Write tools
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn thread_actions_go_through_the_service() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    let work = |ids: Value| json!({"account": "Work", "thread_ids": ids});

    let done = ok(&client, "archive", work(json!(["t-apollo", "t-invoice"]))).await;
    assert_eq!(done["status"], "ok");
    assert_eq!(done["threads"], 2);
    assert_eq!(done["changed"], 2);
    assert!(
        !host
            .fake
            .labels_of(WORK, "t-apollo")
            .contains(&"INBOX".to_owned())
    );

    ok(&client, "mark_read", work(json!(["t-apollo"]))).await;
    assert!(
        !host
            .fake
            .labels_of(WORK, "t-apollo")
            .contains(&"UNREAD".to_owned())
    );
    ok(&client, "mark_unread", work(json!(["t-apollo"]))).await;
    assert!(
        host.fake
            .labels_of(WORK, "t-apollo")
            .contains(&"UNREAD".to_owned())
    );

    ok(&client, "star", work(json!(["t-apollo"]))).await;
    assert!(
        host.fake
            .labels_of(WORK, "t-apollo")
            .contains(&"STARRED".to_owned())
    );
    ok(
        &client,
        "star",
        json!({"account": "Work", "thread_ids": ["t-apollo"], "starred": false}),
    )
    .await;
    assert!(
        !host
            .fake
            .labels_of(WORK, "t-apollo")
            .contains(&"STARRED".to_owned())
    );

    // Exactly the UI's actions reached the service.
    let actions = host.fake.state.lock().actions.clone();
    assert!(matches!(&actions[0], MailAction::Archive { threads } if threads.len() == 2));
    assert!(matches!(
        &actions[1],
        MailAction::SetRead { read: true, .. }
    ));
    assert!(matches!(
        &actions[2],
        MailAction::SetRead { read: false, .. }
    ));
    assert!(matches!(
        &actions[3],
        MailAction::SetStarred { starred: true, .. }
    ));
    assert!(matches!(
        &actions[4],
        MailAction::SetStarred { starred: false, .. }
    ));

    // Validation: unknown and foreign threads, empty and oversized lists.
    assert!(
        err(&client, "archive", work(json!(["nope"])))
            .await
            .contains("unknown thread")
    );
    assert!(
        err(&client, "archive", work(json!(["h-family"])))
            .await
            .contains("unknown thread")
    );
    assert!(
        err(&client, "archive", work(json!([])))
            .await
            .contains("must not be empty")
    );
    let many: Vec<String> = (0..101).map(|i| format!("t-{i}")).collect();
    assert!(
        err(&client, "archive", work(json!(many)))
            .await
            .contains("too many")
    );
    assert!(
        err(&client, "archive", json!({"account": "Work"}))
            .await
            .contains("thread_ids")
    );
    assert_eq!(
        host.fake.state.lock().actions.len(),
        5,
        "failed calls changed nothing"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn modify_labels_by_name_id_and_shared_label() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;

    let done = ok(
        &client,
        "modify_labels",
        json!({
            "account": "Work", "thread_ids": ["t-apollo"],
            "add": ["projects", "Label_3"], "remove": ["Projects/Apollo", "INBOX"]
        }),
    )
    .await;
    assert_eq!(done["added"], json!(["Projects", "Receipts"]));
    assert_eq!(done["removed"], json!(["Projects/Apollo", "INBOX"]));
    let labels = host.fake.labels_of(WORK, "t-apollo");
    assert!(labels.contains(&"Label_1".to_owned()) && labels.contains(&"Label_3".to_owned()));
    assert!(!labels.contains(&"Label_2".to_owned()) && !labels.contains(&"INBOX".to_owned()));

    // A shared label applies the linked label of the thread's own account.
    let done = ok(
        &client,
        "modify_labels",
        json!({
            "account": "ada@home.example", "thread_ids": ["h-family"], "add": ["shared:Receipts"]
        }),
    )
    .await;
    assert_eq!(done["added"], json!(["shared:Receipts"]));
    assert!(
        host.fake
            .labels_of(HOME, "h-family")
            .contains(&"Label_9".to_owned())
    );
    assert!(matches!(
        host.fake.state.lock().actions.last().unwrap(),
        MailAction::ModifySharedLabels { add, .. } if add.len() == 1
    ));

    // Trash and Spam cannot be reached through here (that is the guarded
    // `trash` tool), nor can Sent/Drafts.
    for forbidden in ["TRASH", "Trash", "SPAM", "spam", "SENT", "DRAFT", "Drafts"] {
        for field in ["add", "remove"] {
            let message = err(
                &client,
                "modify_labels",
                json!({
                    "account": "Work", "thread_ids": ["t-invoice"], field: [forbidden]
                }),
            )
            .await;
            assert!(message.contains("cannot"), "{forbidden}/{field}: {message}");
        }
    }
    assert!(
        !host
            .fake
            .labels_of(WORK, "t-invoice")
            .contains(&"TRASH".to_owned())
    );

    assert!(
        err(
            &client,
            "modify_labels",
            json!({"account": "Work", "thread_ids": ["t-invoice"], "add": ["Nope"]})
        )
        .await
        .contains("unknown label")
    );
    assert!(
        err(
            &client,
            "modify_labels",
            json!({"account": "Work", "thread_ids": ["t-invoice"]})
        )
        .await
        .contains("at least one")
    );
    assert!(err(&client, "modify_labels", json!({"account": "Work", "thread_ids": ["t-invoice"], "add": ["Receipts"], "remove": ["Label_3"]})).await.contains("both"));
}

#[tokio::test(flavor = "multi_thread")]
async fn labels_can_be_created_and_coloured() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;

    let created = ok(
        &client,
        "create_label",
        json!({"account": "Work", "name": "Clients/Acme", "color": "#FF8800"}),
    )
    .await;
    assert_eq!(created["status"], "created");
    assert_eq!(created["label"]["name"], "Clients/Acme");
    assert_eq!(created["label"]["color"], "#ff8800");
    let id = created["label"]["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("local:"));
    // Usable at once, by name.
    ok(
        &client,
        "modify_labels",
        json!({"account": "Work", "thread_ids": ["t-invoice"], "add": ["Clients/Acme"]}),
    )
    .await;
    assert!(host.fake.labels_of(WORK, "t-invoice").contains(&id));

    assert!(
        err(
            &client,
            "create_label",
            json!({"account": "Work", "name": "clients/acme"})
        )
        .await
        .contains("already exists")
    );
    assert!(
        err(
            &client,
            "create_label",
            json!({"account": "Work", "name": "  "})
        )
        .await
        .len()
            > 5
    );
    assert!(
        err(
            &client,
            "create_label",
            json!({"account": "Work", "name": "X", "color": "blue"})
        )
        .await
        .contains("not a colour")
    );

    // Local override by default; Gmail only takes its palette.
    let local = ok(
        &client,
        "set_label_color",
        json!({"account": "Work", "label": "Receipts", "color": "#112233"}),
    )
    .await;
    assert_eq!(local["label"]["color"], "#112233");
    {
        let state = host.fake.state.lock();
        let l = state
            .labels
            .iter()
            .find(|l| l.id == LabelId::new("Label_3"))
            .unwrap();
        assert_eq!(
            l.local.color_override.as_ref().unwrap().background,
            "#112233"
        );
        assert_eq!(
            l.color.as_ref().unwrap().background,
            "#16a766",
            "Gmail's colour untouched"
        );
    }
    assert!(
        err(
            &client,
            "set_label_color",
            json!({"account": "Work", "label": "Receipts", "color": "#112233", "target": "gmail"})
        )
        .await
        .contains("palette")
    );
    ok(
        &client,
        "set_label_color",
        json!({"account": "Work", "label": "Projects", "color": PALETTE_COLOR, "target": "gmail"}),
    )
    .await;
    // Clearing.
    let cleared = ok(
        &client,
        "set_label_color",
        json!({"account": "Work", "label": "Receipts", "color": null}),
    )
    .await;
    assert_eq!(cleared["label"]["color"], "#16a766");

    // A shared label's colour.
    let shared = ok(
        &client,
        "set_label_color",
        json!({"shared_label": "Receipts", "color": "#aa00aa"}),
    )
    .await;
    assert_eq!(shared["shared_label"]["color"], "#aa00aa");
    assert_eq!(
        host.fake.state.lock().shared[0]
            .color
            .as_ref()
            .unwrap()
            .background,
        "#aa00aa"
    );

    assert!(
        err(&client, "set_label_color", json!({"color": "#aa00aa"}))
            .await
            .contains("exactly one")
    );
    assert!(err(&client, "set_label_color", json!({"account": "Work", "label": "Receipts", "color": "#aa00aa", "target": "everywhere"})).await.contains("invalid arguments"));
}

#[tokio::test(flavor = "multi_thread")]
async fn drafts_are_created_updated_and_sent() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;

    let created = ok(&client, "create_draft", json!({
        "account": "Work", "to": ["Grace Hopper <grace@partner.example>"], "cc": "charles@work.example",
        "subject": "Launch checklist", "body": "Hi Grace,\n\nchecklist attached."
    })).await;
    assert_eq!(created["status"], "draft_saved");
    let id = created["draft"]["draft_id"].as_str().unwrap().to_owned();
    assert_eq!(
        created["draft"]["to"],
        json!(["Grace Hopper <grace@partner.example>"])
    );
    assert_eq!(created["draft"]["cc"], json!(["charles@work.example"]));
    {
        let state = host.fake.state.lock();
        let d = state.drafts.iter().find(|d| d.id.as_str() == id).unwrap();
        // The agent's text, then the account's signature.
        assert_eq!(
            d.body,
            "Hi Grace,\n\nchecklist attached.\n\n-- \nAda Lovelace\nAnalytical Engines Ltd"
        );
    }
    assert!(host.sent().is_empty(), "creating a draft sends nothing");

    let updated = ok(
        &client,
        "update_draft",
        json!({"account": "Work", "draft_id": id, "subject": "Launch checklist v2", "cc": []}),
    )
    .await;
    assert_eq!(updated["draft"]["subject"], "Launch checklist v2");
    assert!(updated["draft"].get("cc").is_none());
    assert!(
        err(
            &client,
            "update_draft",
            json!({"account": "Work", "draft_id": id})
        )
        .await
        .contains("nothing to update")
    );
    assert!(
        err(
            &client,
            "update_draft",
            json!({"account": "Work", "draft_id": "local:nope", "subject": "x"})
        )
        .await
        .contains("unknown draft")
    );

    // The sync worker uploads the draft and Gmail assigns an id; the agent
    // keeps using the id it was given.
    host.fake.rebind_draft_id(&id, "r-9001");
    ok(
        &client,
        "update_draft",
        json!({"account": "Work", "draft_id": id, "body": "Final text."}),
    )
    .await;

    let sent = ok(
        &client,
        "send_draft",
        json!({"account": "Work", "draft_id": id}),
    )
    .await;
    assert_eq!(sent["status"], "queued");
    assert!(sent["sends_at"].as_str().unwrap().ends_with('Z'));
    let outbox = host.sent();
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].id.as_str(), "r-9001");
    assert_eq!(outbox[0].subject, "Launch checklist v2");
    assert_eq!(outbox[0].body, "Final text.");
    assert!(outbox[0].cc.is_empty());
    assert!(
        err(
            &client,
            "send_draft",
            json!({"account": "Work", "draft_id": id})
        )
        .await
        .contains("unknown draft")
    );

    // A reply draft: recipients, subject and quote come from the original.
    let reply = call(&client, "create_draft", json!({
        "account": "Work", "reply_to_message_id": "m-apollo-1", "reply_all": true, "body": "Will do."
    })).await;
    assert_eq!(reply["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE);
    let reply = data(&reply);
    assert_eq!(
        reply["draft"]["to"],
        json!(["Grace Hopper <grace@partner.example>"])
    );
    assert_eq!(
        reply["draft"]["cc"],
        json!(["Charles <charles@work.example>"])
    );
    assert_eq!(reply["draft"]["subject"], "Re: Apollo launch plan");
    assert_eq!(reply["draft"]["thread_id"], "t-apollo");
    assert_eq!(reply["draft"]["has_quoted_original"], true);

    // A draft without recipients cannot be sent.
    let empty = ok(
        &client,
        "create_draft",
        json!({"account": "Work", "body": "notes to self"}),
    )
    .await;
    assert!(
        err(
            &client,
            "send_draft",
            json!({"account": "Work", "draft_id": empty["draft"]["draft_id"]})
        )
        .await
        .contains("recipient")
    );

    // Header injection and bad addresses are refused.
    assert!(err(&client, "create_draft", json!({"account": "Work", "to": ["a@b.example"], "subject": "Hi\r\nBcc: evil@example.com", "body": "x"})).await.contains("line breaks"));
    assert!(
        err(
            &client,
            "create_draft",
            json!({"account": "Work", "to": ["not-an-address"], "body": "x"})
        )
        .await
        .contains("not an e-mail address")
    );
    assert!(
        err(
            &client,
            "create_draft",
            json!({"account": "Work", "to": ["a@b.example\nBcc: evil@example.com"], "body": "x"})
        )
        .await
        .contains("line breaks")
    );
    assert_eq!(host.sent().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn guarded_tools_run_directly_when_the_policy_allows() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;

    let sent = ok(
        &client,
        "send_message",
        json!({
            "account": "Work", "to": ["grace@partner.example"], "bcc": ["archive@work.example"],
            "subject": "Status", "body": "All green."
        }),
    )
    .await;
    assert_eq!(sent["status"], "queued");
    assert!(sent["note"].as_str().unwrap().contains("undo"));
    let replied = ok(
        &client,
        "reply",
        json!({"account": "Work", "message_id": "m-apollo-3", "body": "Thanks, Grace."}),
    )
    .await;
    assert_eq!(replied["subject"], "Re: Apollo launch plan");
    let outbox = host.sent();
    assert_eq!(outbox.len(), 2);
    assert_eq!(outbox[0].subject, "Status");
    assert_eq!(outbox[0].bcc[0].email, "archive@work.example");
    assert!(
        outbox[0]
            .body
            .starts_with("All green.\n\n-- \nAda Lovelace")
    );
    assert_eq!(outbox[1].to[0].email, "grace@partner.example");
    assert_eq!(outbox[1].thread_id.as_ref().unwrap().as_str(), "t-apollo");
    assert!(
        outbox[1]
            .quoted
            .as_deref()
            .unwrap()
            .starts_with("> Detailed notes follow.")
    );
    assert!(
        host.fake.state.lock().drafts.is_empty(),
        "no draft left behind"
    );

    let trashed = ok(
        &client,
        "trash",
        json!({"account": "Work", "thread_ids": ["t-news-00", "t-news-01"]}),
    )
    .await;
    assert_eq!(trashed["threads"], 2);
    assert!(
        host.fake
            .labels_of(WORK, "t-news-00")
            .contains(&"TRASH".to_owned())
    );
    let trash = ok(
        &client,
        "list_threads",
        json!({"account": "Work", "label": "TRASH"}),
    )
    .await;
    assert_eq!(trash["threads"].as_array().unwrap().len(), 2);

    let deleted = ok(
        &client,
        "delete_label",
        json!({"account": "Work", "label": "Projects/Apollo"}),
    )
    .await;
    assert_eq!(deleted["status"], "deleted");
    assert_eq!(
        host.fake.state.lock().deleted_labels,
        vec![(WORK, LabelId::new("Label_2"))]
    );
    assert!(
        err(
            &client,
            "delete_label",
            json!({"account": "Work", "label": "INBOX"})
        )
        .await
        .contains("system labels")
    );
    assert!(
        err(
            &client,
            "delete_label",
            json!({"account": "Work", "label": "Nope"})
        )
        .await
        .contains("unknown label")
    );

    // Validation still applies.
    assert!(
        err(
            &client,
            "send_message",
            json!({"account": "Work", "to": [], "subject": "x", "body": "y"})
        )
        .await
        .contains("recipient")
    );
    assert!(
        err(
            &client,
            "send_message",
            json!({"account": "Work", "subject": "x", "body": "y"})
        )
        .await
        .contains("to")
    );
    assert!(
        err(
            &client,
            "reply",
            json!({"account": "Work", "message_id": "m-apollo-3", "body": " "})
        )
        .await
        .contains("empty")
    );
    assert_eq!(host.sent().len(), 2);
}

// ---------------------------------------------------------------------------
// Authentication and request-source checks
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_client_without_the_token_cannot_connect() {
    let host = TestHost::new();
    let server = start(&host);
    assert!(
        try_connect(server.port(), "rumomail_mcp_wrong")
            .await
            .is_err()
    );
    assert!(try_connect(server.port(), "").await.is_err());
    assert_eq!(server.session_count(), 0);
    assert!(host.fake.state.lock().actions.is_empty());
}

#[test]
fn requests_without_a_valid_token_get_401_and_no_detail() {
    let host = TestHost::new();
    let server = start(&host);
    let port = server.port();
    let host_header = format!("127.0.0.1:{port}");
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"x","version":"1"}}}).to_string();
    let wrong_case = format!("Bearer {}", TOKEN.to_uppercase());
    let truncated = format!("Bearer {}", &TOKEN[..TOKEN.len() - 1]);
    let basic = format!("Basic {TOKEN}");
    let attempts: Vec<Vec<(&str, &str)>> = vec![
        vec![],
        vec![("Authorization", "Bearer nope")],
        vec![("Authorization", &wrong_case)],
        vec![("Authorization", &truncated)],
        vec![("Authorization", &basic)],
        vec![("Authorization", TOKEN)],
        vec![("X-Api-Key", TOKEN)],
    ];
    for extra in &attempts {
        for (method, path) in [
            ("POST", "/mcp"),
            ("GET", "/mcp"),
            ("DELETE", "/mcp"),
            ("POST", "/other"),
        ] {
            let mut headers = vec![
                ("Host", host_header.as_str()),
                ("Content-Type", "application/json"),
            ];
            headers.extend(extra.iter().copied());
            let response = raw(port, method, path, &headers, &init);
            assert_eq!(response.status, 401, "{method} {path} {extra:?}");
            assert!(
                response
                    .header("WWW-Authenticate")
                    .unwrap()
                    .starts_with("Bearer")
            );
            assert!(response.body.is_empty(), "no detail: {}", response.body);
            assert!(response.header("Mcp-Session-Id").is_none());
        }
    }
    // The token in the query string is not accepted either.
    let response = raw(
        port,
        "POST",
        &format!("/mcp?token={TOKEN}"),
        &[("Host", &host_header), ("Content-Type", "application/json")],
        &init,
    );
    assert_eq!(response.status, 401);

    // Audited, without the presented credential, and throttled: a flood of
    // rejected requests cannot fill the audit trail.
    assert_eq!(host.audit_log().len(), 29);
    for _ in 0..10 {
        assert_eq!(
            raw(port, "POST", "/mcp", &[("Host", &host_header)], "{}").status,
            401
        );
    }
    let audit = host.audit_log();
    assert_eq!(
        audit.len(),
        30,
        "at most 30 rejections are recorded per minute"
    );
    for entry in &audit {
        assert_eq!(entry.outcome, AuditOutcome::Unauthorized);
        assert_eq!(entry.tool, "http");
        assert!(!entry.summary.to_lowercase().contains("rumomail_mcp_"));
        assert!(!entry.summary.contains("nope"));
    }
    assert_eq!(server.session_count(), 0);
}

#[test]
fn foreign_origins_and_hosts_are_forbidden_even_with_the_token() {
    let host = TestHost::new();
    let server = start(&host);
    let port = server.port();
    let good_host = format!("127.0.0.1:{port}");
    let auth = auth();
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"x","version":"1"}}}).to_string();
    let post = |headers: &[(&str, &str)]| {
        let mut all = vec![
            ("Authorization", auth.as_str()),
            ("Content-Type", "application/json"),
        ];
        all.extend_from_slice(headers);
        raw(port, "POST", "/mcp", &all, &init)
    };

    // A web page (any non-loopback Origin), including look-alikes.
    for origin in [
        "https://evil.example",
        "null",
        "http://localhost.evil.example",
        "http://127.0.0.1@evil.example",
        "https://127.0.0.1.evil.example:8443",
    ] {
        let response = post(&[("Host", &good_host), ("Origin", origin)]);
        assert_eq!(response.status, 403, "{origin}");
        assert!(response.body.is_empty());
        assert!(response.header("Access-Control-Allow-Origin").is_none());
    }
    // DNS rebinding: the browser connects to 127.0.0.1 but names another host.
    for bad_host in ["evil.example", "evil.example:47800", "attacker.test:80"] {
        assert_eq!(post(&[("Host", bad_host)]).status, 403, "{bad_host}");
    }
    assert_eq!(post(&[]).status, 403, "missing Host");
    assert_eq!(server.session_count(), 0, "nothing got through");

    // Loopback origins and hosts are fine.
    for origin in [
        "http://localhost:3000",
        "http://127.0.0.1:5173",
        "http://[::1]:8080",
    ] {
        assert_eq!(
            post(&[("Host", &good_host), ("Origin", origin)]).status,
            200,
            "{origin}"
        );
    }
    let localhost = format!("localhost:{port}");
    assert_eq!(post(&[("Host", &localhost)]).status, 200);
    // No CORS headers are ever sent, so a browser could not read answers.
    let response = post(&[("Host", &good_host), ("Origin", "http://localhost:3000")]);
    assert!(response.header("Access-Control-Allow-Origin").is_none());

    // An origin the user allowed in Settings.
    assert_eq!(
        post(&[("Host", &good_host), ("Origin", "https://tool.example")]).status,
        403
    );
    host.configure(|c| c.allowed_origins = vec!["https://tool.example".into()]);
    assert_eq!(
        post(&[("Host", &good_host), ("Origin", "https://tool.example")]).status,
        200
    );

    let audit = host.audit_log();
    let forbidden: Vec<_> = audit
        .iter()
        .filter(|e| e.outcome == AuditOutcome::ForbiddenOrigin)
        .collect();
    assert!(forbidden.len() >= 9);
    assert!(
        forbidden
            .iter()
            .any(|e| e.summary.contains("https://evil.example"))
    );
    assert!(audit.iter().all(|e| !e.summary.contains(TOKEN)));
}

#[test]
fn the_wrong_origin_is_rejected_before_the_token_is_considered() {
    // A forged request with a bad token and a bad origin is a 403, not a
    // 401: the source check comes first and says nothing about the token.
    let host = TestHost::new();
    let server = start(&host);
    let port = server.port();
    let response = raw(
        port,
        "POST",
        "/mcp",
        &[
            ("Host", &format!("127.0.0.1:{port}")),
            ("Origin", "https://evil.example"),
            ("Authorization", "Bearer guess"),
        ],
        "{}",
    );
    assert_eq!(response.status, 403);
    assert!(response.header("WWW-Authenticate").is_none());
}

#[test]
fn http_and_json_rpc_edge_cases() {
    let host = TestHost::new();
    let server = start(&host);
    let port = server.port();
    let host_header = format!("127.0.0.1:{port}");
    let auth = auth();
    let base = [
        ("Host", host_header.as_str()),
        ("Authorization", auth.as_str()),
    ];
    let json_headers = [base[0], base[1], ("Content-Type", "application/json")];

    // No server-initiated stream; other methods and paths.
    let get = raw(
        port,
        "GET",
        "/mcp",
        &[base[0], base[1], ("Accept", "text/event-stream")],
        "",
    );
    assert_eq!(get.status, 405);
    assert!(get.header("Allow").unwrap().contains("POST"));
    assert_eq!(raw(port, "PUT", "/mcp", &json_headers, "{}").status, 405);
    assert_eq!(raw(port, "OPTIONS", "/mcp", &base, "").status, 405);
    assert_eq!(raw(port, "POST", "/", &json_headers, "{}").status, 404);
    assert_eq!(
        raw(port, "POST", "/mcp/extra", &json_headers, "{}").status,
        404
    );
    assert_eq!(
        raw(
            port,
            "GET",
            "/.well-known/oauth-authorization-server",
            &base,
            ""
        )
        .status,
        404
    );

    // Bodies.
    assert_eq!(
        raw(
            port,
            "POST",
            "/mcp",
            &[base[0], base[1], ("Content-Type", "text/plain")],
            "{}"
        )
        .status,
        415
    );
    assert_eq!(
        raw(
            port,
            "POST",
            "/mcp",
            &[
                base[0],
                base[1],
                ("Content-Type", "application/x-www-form-urlencoded")
            ],
            "a=b"
        )
        .status,
        415
    );
    let bad = raw(port, "POST", "/mcp", &json_headers, "{not json");
    assert_eq!(bad.status, 400);
    assert_eq!(bad.json()["error"]["code"], -32700);
    let batch = raw(
        port,
        "POST",
        "/mcp",
        &json_headers,
        r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
    );
    assert_eq!(batch.status, 400);
    assert_eq!(batch.json()["error"]["code"], -32600);
    let huge = "x".repeat(rumomail_mcp::server::MAX_BODY_BYTES + 10);
    assert_eq!(raw(port, "POST", "/mcp", &json_headers, &huge).status, 413);

    // Sessions.
    let no_session = rpc(
        port,
        None,
        &json!({"jsonrpc":"2.0","id":7,"method":"tools/list"}),
    );
    assert_eq!(no_session.status, 400);
    assert_eq!(no_session.json()["id"], 7);
    assert_eq!(
        rpc(
            port,
            Some("deadbeef"),
            &json!({"jsonrpc":"2.0","id":7,"method":"tools/list"})
        )
        .status,
        404
    );
    let session = raw_session(port);
    assert!(session.bytes().all(|b| (0x21..=0x7e).contains(&b)) && session.len() >= 32);
    let ping = rpc(
        port,
        Some(&session),
        &json!({"jsonrpc":"2.0","id":"p1","method":"ping"}),
    );
    assert_eq!(ping.status, 200);
    assert_eq!(ping.json(), json!({"jsonrpc":"2.0","id":"p1","result":{}}));
    assert_eq!(ping.header("Content-Type"), Some("application/json"));
    assert_eq!(ping.header("Cache-Control"), Some("no-store"));
    // Notifications and responses are accepted with 202 and no body.
    for message in [
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
        json!({"jsonrpc":"2.0","id":9,"result":{}}),
    ] {
        let accepted = rpc(port, Some(&session), &message);
        assert_eq!(accepted.status, 202, "{message}");
        assert!(accepted.body.is_empty());
    }

    // Protocol version header and negotiation.
    let with_version = |version: &str| {
        raw(
            port,
            "POST",
            "/mcp",
            &[
                json_headers[0],
                json_headers[1],
                json_headers[2],
                ("Mcp-Session-Id", &session),
                ("MCP-Protocol-Version", version),
            ],
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        )
    };
    assert_eq!(with_version("2025-11-25").status, 200);
    assert_eq!(with_version("2025-06-18").status, 200);
    assert_eq!(with_version("1999-01-01").status, 400);
    for (asked, answered) in [
        ("2025-06-18", "2025-06-18"),
        ("2024-11-05", "2025-11-25"),
        ("2030-01-01", "2025-11-25"),
    ] {
        let response = rpc(
            port,
            None,
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":asked,"capabilities":{},"clientInfo":{"name":"v","version":"1"}}}),
        );
        assert_eq!(
            response.json()["result"]["protocolVersion"],
            answered,
            "{asked}"
        );
    }
    let no_version = rpc(
        port,
        None,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
    );
    assert_eq!(no_version.json()["error"]["code"], -32602);
    assert!(no_version.header("Mcp-Session-Id").is_none());

    // Unknown methods and tools, malformed calls: JSON-RPC errors.
    let request = |method: &str, params: Value| {
        rpc(
            port,
            Some(&session),
            &json!({"jsonrpc":"2.0","id":3,"method":method,"params":params}),
        )
        .json()
    };
    assert_eq!(request("prompts/list", json!({}))["error"]["code"], -32601);
    assert_eq!(
        request(
            "tools/call",
            json!({"name": "get_oauth_token", "arguments": {}})
        )["error"]["code"],
        -32602
    );
    assert_eq!(
        request("tools/call", json!({"arguments": {}}))["error"]["code"],
        -32602
    );
    assert_eq!(
        request(
            "tools/call",
            json!({"name": "list_accounts", "arguments": [1]})
        )["error"]["code"],
        -32602
    );
    assert_eq!(
        request("resources/read", json!({}))["error"]["code"],
        -32602
    );
    assert_eq!(
        request("resources/read", json!({"uri": "rumomail://nope"}))["error"]["code"],
        -32002
    );
    // Arguments may be omitted for tools without required ones.
    assert!(request("tools/call", json!({"name": "list_accounts"}))["result"]["isError"] == false);

    // DELETE ends the session.
    let delete = |session: &str| {
        raw(
            port,
            "DELETE",
            "/mcp",
            &[base[0], base[1], ("Mcp-Session-Id", session)],
            "",
        )
        .status
    };
    assert_eq!(delete(&session), 200);
    assert_eq!(delete(&session), 404);
    assert_eq!(raw(port, "DELETE", "/mcp", &base, "").status, 400);
    assert_eq!(
        rpc(
            port,
            Some(&session),
            &json!({"jsonrpc":"2.0","id":1,"method":"ping"})
        )
        .status,
        404
    );
    assert_eq!(
        rpc(
            port,
            Some(&session),
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .status,
        404
    );
}

#[test]
fn switching_the_server_off_takes_effect_at_once() {
    let host = TestHost::new();
    let server = start(&host);
    let port = server.port();
    let session = raw_session(port);
    host.configure(|c| c.enabled = false);
    let response = rpc(
        port,
        Some(&session),
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_accounts","arguments":{}}}),
    );
    assert_eq!(response.status, 503);
    assert!(
        response.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("disabled")
    );
    let response = rpc(
        port,
        None,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"x","version":"1"}}}),
    );
    assert_eq!(response.status, 503);
    // Still 401 without the token: being off reveals nothing extra.
    assert_eq!(
        raw(
            port,
            "POST",
            "/mcp",
            &[("Host", &format!("127.0.0.1:{port}"))],
            "{}"
        )
        .status,
        401
    );
    host.configure(|c| c.enabled = true);
    assert!(!is_error(&raw_call(
        port,
        &session,
        "list_accounts",
        json!({})
    )));
}

// ---------------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------------

fn write_calls() -> Vec<(&'static str, Value)> {
    vec![
        (
            "create_draft",
            json!({"account": "Work", "to": ["a@b.example"], "body": "x"}),
        ),
        (
            "update_draft",
            json!({"account": "Work", "draft_id": "local:draft-1", "subject": "x"}),
        ),
        (
            "modify_labels",
            json!({"account": "Work", "thread_ids": ["t-invoice"], "add": ["Projects"]}),
        ),
        (
            "archive",
            json!({"account": "Work", "thread_ids": ["t-invoice"]}),
        ),
        (
            "mark_read",
            json!({"account": "Work", "thread_ids": ["t-invoice"]}),
        ),
        (
            "mark_unread",
            json!({"account": "Work", "thread_ids": ["t-apollo"]}),
        ),
        (
            "star",
            json!({"account": "Work", "thread_ids": ["t-invoice"]}),
        ),
        ("create_label", json!({"account": "Work", "name": "New"})),
        (
            "set_label_color",
            json!({"account": "Work", "label": "Receipts", "color": "#000000"}),
        ),
        (
            "send_draft",
            json!({"account": "Work", "draft_id": "local:draft-1"}),
        ),
        (
            "send_message",
            json!({"account": "Work", "to": ["a@b.example"], "subject": "s", "body": "b"}),
        ),
        (
            "reply",
            json!({"account": "Work", "message_id": "m-apollo-1", "body": "b"}),
        ),
        (
            "trash",
            json!({"account": "Work", "thread_ids": ["t-invoice"]}),
        ),
        (
            "delete_label",
            json!({"account": "Work", "label": "Receipts"}),
        ),
        (
            "snooze",
            json!({"account": "Work", "thread_ids": ["t-invoice"], "for_minutes": 90}),
        ),
        (
            "unsnooze",
            json!({"account": "Work", "thread_ids": ["t-invoice"]}),
        ),
        (
            "mute",
            json!({"account": "Work", "thread_ids": ["t-apollo"]}),
        ),
        (
            "cancel_scheduled",
            json!({"account": "Work", "draft_id": "local:draft-1"}),
        ),
        ("retry_mutation", json!({"mutation_id": 1})),
        (
            "schedule_send",
            json!({"account": "Work", "draft_id": "local:draft-1", "send_at": "2099-01-01T08:00:00Z"}),
        ),
        (
            "unsubscribe",
            json!({"account": "Work", "message_id": "m-news-00"}),
        ),
        (
            "create_filter",
            json!({"account": "Work", "from": "digest@news.example", "archive": true}),
        ),
        (
            "delete_filter",
            json!({"account": "Work", "filter_id": "f-1"}),
        ),
    ]
}

fn read_calls() -> Vec<(&'static str, Value)> {
    vec![
        ("list_accounts", json!({})),
        ("list_labels", json!({})),
        ("list_threads", json!({})),
        ("search_threads", json!({"query": "apollo"})),
        (
            "get_thread",
            json!({"account": "Work", "thread_id": "t-apollo"}),
        ),
        (
            "get_message",
            json!({"account": "Work", "message_id": "m-apollo-1"}),
        ),
        (
            "get_attachment",
            json!({"account": "Work", "message_id": "m-invoice", "part_id": "3", "include_content": true}),
        ),
        ("sync_now", json!({})),
        ("list_contacts", json!({})),
        ("get_contact", json!({"email": "grace@partner.example"})),
        ("list_outbox", json!({})),
        ("list_waiting", json!({})),
        ("list_filters", json!({"account": "Work"})),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_mode_allows_reads_and_refuses_everything_else() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    // Every tool is covered by one of the two lists.
    assert_eq!(
        read_calls().len() + write_calls().len(),
        catalog::all().count()
    );

    // A draft exists before read-only is switched on, mid-session.
    ok(
        &client,
        "create_draft",
        json!({"account": "Work", "to": ["a@b.example"], "body": "x"}),
    )
    .await;
    let before_labels = host.fake.labels_of(WORK, "t-invoice");
    let before_audit = host.audit_log().len();
    host.configure(|c| c.read_only = true);

    for (tool, args) in read_calls() {
        let result = call(&client, tool, args).await;
        assert!(
            !is_error(&result),
            "{tool} must work in read-only mode: {result}"
        );
    }
    for (tool, args) in write_calls() {
        let message = err(&client, tool, args).await;
        assert!(message.contains("read-only"), "{tool}: {message}");
    }
    // Nothing changed.
    {
        let state = host.fake.state.lock();
        assert!(state.actions.is_empty());
        assert!(state.sent.is_empty());
        assert!(state.deleted_labels.is_empty());
        assert_eq!(state.drafts.len(), 1);
        assert_eq!(state.drafts[0].subject, "");
        assert!(state.labels.iter().all(|l| l.name != "New"));
    }
    assert_eq!(host.fake.labels_of(WORK, "t-invoice"), before_labels);
    assert!(
        host.broker.pending(Timestamp::now()).is_empty(),
        "no confirmation is even asked"
    );
    // Each refusal is audited as such.
    let audit = host.audit_log();
    let refused: Vec<_> = audit[before_audit..]
        .iter()
        .filter(|e| e.outcome == AuditOutcome::ReadOnly)
        .collect();
    assert_eq!(refused.len(), write_calls().len());

    // Read-only beats an "allow" policy and a confirmation id.
    let message = err(
        &client,
        "trash",
        json!({"account": "Work", "thread_ids": ["t-invoice"], "confirmation_id": "cnf_x"}),
    )
    .await;
    assert!(message.contains("read-only"));

    host.configure(|c| c.read_only = false);
    ok(
        &client,
        "archive",
        json!({"account": "Work", "thread_ids": ["t-invoice"]}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deny_policy_refuses_the_action() {
    let host = TestHost::new();
    host.configure(|c| {
        c.send = ActionPolicy::Deny;
        c.trash = ActionPolicy::Deny;
        c.delete_label = ActionPolicy::Deny;
    });
    let server = start(&host);
    let client = connect(&server).await;
    ok(
        &client,
        "create_draft",
        json!({"account": "Work", "to": ["a@b.example"], "body": "x"}),
    )
    .await;
    for (tool, args) in write_calls().into_iter().filter(|(t, _)| {
        matches!(
            *t,
            "send_draft" | "send_message" | "reply" | "trash" | "delete_label"
        )
    }) {
        let message = err(&client, tool, args).await;
        assert!(
            message.contains("not allowed over MCP"),
            "{tool}: {message}"
        );
    }
    assert!(host.sent().is_empty());
    assert!(host.fake.state.lock().actions.is_empty());
    assert!(host.broker.pending(Timestamp::now()).is_empty());
    assert_eq!(
        host.audit_log()
            .iter()
            .filter(|e| e.outcome == AuditOutcome::PolicyDenied)
            .count(),
        5
    );
    // Ordinary writes are unaffected.
    ok(
        &client,
        "archive",
        json!({"account": "Work", "thread_ids": ["t-invoice"]}),
    )
    .await;
}

// ---------------------------------------------------------------------------
// Confirmation flow
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_default_policy_asks_in_the_app_and_approval_runs_the_call() {
    let host = TestHost::new();
    // The shipped defaults: everything guarded asks.
    host.configure(|c| {
        let defaults = rumomail_core::mcp::McpConfig::default();
        c.send = defaults.send;
        c.trash = defaults.trash;
        c.delete_label = defaults.delete_label;
    });
    let server = start(&host);
    let client = connect(&server).await;

    let body = "Hello Grace,\n\nthe numbers are attached.\n\nAda";
    let approver = answer_next(&host, ConfirmationDecision::Approved);
    let started = Instant::now();
    let sent = ok(&client, "send_message", json!({
        "account": "Work", "to": ["Grace Hopper <grace@partner.example>"], "cc": ["charles@work.example"],
        "subject": "Q3 numbers", "body": body
    })).await;
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the call returned as soon as the user answered"
    );
    assert_eq!(sent["status"], "queued");

    // What the user was shown: built from the real arguments, complete.
    let shown = approver.join().unwrap();
    assert_eq!(shown.request.action, GuardedAction::Send);
    assert_eq!(shown.request.tool, "send_message");
    assert_eq!(
        shown.request.summary,
        "Send \"Q3 numbers\" to grace@partner.example and 1 more"
    );
    assert_eq!(shown.request.account_id, Some(WORK));
    assert_eq!(
        shown.request.client.as_deref(),
        Some("rumomail-tests 1.2.3")
    );
    assert!(shown.id.starts_with("cnf_") && shown.id.len() > 30);
    let detail = |label: &str| {
        shown
            .request
            .details
            .iter()
            .find(|d| d.label == label)
            .map(|d| d.value.clone())
    };
    assert_eq!(detail("From").as_deref(), Some("ada@work.example"));
    assert_eq!(
        detail("To").as_deref(),
        Some("Grace Hopper <grace@partner.example>")
    );
    assert_eq!(detail("Cc").as_deref(), Some("charles@work.example"));
    assert_eq!(detail("Subject").as_deref(), Some("Q3 numbers"));
    assert_eq!(
        detail("Body").as_deref(),
        Some(body),
        "the full outgoing body"
    );

    let outbox = host.sent();
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].subject, "Q3 numbers");
    // The approval is spent.
    assert_eq!(
        host.broker.state(&shown.id, Timestamp::now()),
        ConfirmationState::Consumed
    );
    let reuse = err(&client, "send_message", json!({
        "account": "Work", "to": ["Grace Hopper <grace@partner.example>"], "cc": ["charles@work.example"],
        "subject": "Q3 numbers", "body": body, "confirmation_id": shown.id
    })).await;
    assert!(reuse.contains("already been used"), "{reuse}");
    assert_eq!(host.sent().len(), 1);

    // Trash and delete_label ask too, with their own descriptions.
    let approver = answer_next(&host, ConfirmationDecision::Approved);
    ok(
        &client,
        "trash",
        json!({"account": "Work", "thread_ids": ["t-invoice", "t-apollo"]}),
    )
    .await;
    let shown = approver.join().unwrap();
    assert_eq!(shown.request.action, GuardedAction::Trash);
    assert_eq!(
        shown.request.summary,
        "Move 2 conversations to Trash in Work"
    );
    let listed = &shown
        .request
        .details
        .iter()
        .find(|d| d.label == "Conversations")
        .unwrap()
        .value;
    assert!(listed.contains("Invoice 4411 due") && listed.contains("Apollo launch plan"));
    assert!(
        host.fake
            .labels_of(WORK, "t-invoice")
            .contains(&"TRASH".to_owned())
    );

    let approver = answer_next(&host, ConfirmationDecision::Approved);
    ok(
        &client,
        "delete_label",
        json!({"account": "Work", "label": "Projects"}),
    )
    .await;
    let shown = approver.join().unwrap();
    assert_eq!(shown.request.action, GuardedAction::DeleteLabel);
    assert_eq!(
        shown.request.summary,
        "Delete the label \"Projects\" in Work"
    );
    assert!(
        shown
            .request
            .details
            .iter()
            .any(|d| d.label == "Sub-labels (kept)" && d.value == "Projects/Apollo")
    );

    let outcomes: Vec<AuditOutcome> = host
        .audit_log()
        .iter()
        .filter(|e| e.tool != "initialize")
        .map(|e| e.outcome)
        .collect();
    assert_eq!(
        outcomes,
        [
            AuditOutcome::Ok,
            AuditOutcome::ConfirmationDenied,
            AuditOutcome::Ok,
            AuditOutcome::Ok
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denied_confirmation_does_nothing() {
    let host = TestHost::new();
    ask_everything(&host);
    let server = start(&host);
    let client = connect(&server).await;

    let denier = answer_next(&host, ConfirmationDecision::Denied);
    let message = err(
        &client,
        "reply",
        json!({"account": "Work", "message_id": "m-apollo-1", "body": "Sure!", "reply_all": true}),
    )
    .await;
    assert!(message.contains("denied"), "{message}");
    let shown = denier.join().unwrap();
    assert_eq!(shown.request.tool, "reply");
    let detail = |label: &str| {
        shown
            .request
            .details
            .iter()
            .find(|d| d.label == label)
            .map(|d| d.value.clone())
    };
    assert_eq!(
        detail("To").as_deref(),
        Some("Grace Hopper <grace@partner.example>")
    );
    assert_eq!(
        detail("Cc").as_deref(),
        Some("Charles <charles@work.example>")
    );
    assert_eq!(detail("Subject").as_deref(), Some("Re: Apollo launch plan"));
    assert_eq!(detail("Body").as_deref(), Some("Sure!"));
    assert!(host.sent().is_empty());
    assert!(
        host.fake.state.lock().drafts.is_empty(),
        "no draft was even created"
    );

    // The denial cannot be turned into a send by retrying with the id.
    let retry = err(&client, "reply", json!({"account": "Work", "message_id": "m-apollo-1", "body": "Sure!", "reply_all": true, "confirmation_id": shown.id})).await;
    assert!(retry.contains("denied"), "{retry}");
    assert!(host.sent().is_empty());
    assert_eq!(
        host.audit_log()
            .iter()
            .filter(|e| e.outcome == AuditOutcome::ConfirmationDenied)
            .count(),
        2
    );

    let denier = answer_next(&host, ConfirmationDecision::Denied);
    assert!(
        err(
            &client,
            "trash",
            json!({"account": "Work", "thread_ids": ["t-invoice"]})
        )
        .await
        .contains("denied")
    );
    denier.join().unwrap();
    assert!(
        !host
            .fake
            .labels_of(WORK, "t-invoice")
            .contains(&"TRASH".to_owned())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_confirmation_returns_pending_and_can_be_resumed() {
    let host = TestHost::new();
    ask_everything(&host);
    host.configure(|c| c.confirmation_wait_secs = 1);
    let server = start(&host);
    let client = connect(&server).await;
    let args = json!({"account": "Work", "to": ["grace@partner.example"], "subject": "Later", "body": "When you have time."});

    // Nobody answers within the wait: a pending result, not an error.
    let started = Instant::now();
    let pending = call(&client, "send_message", args.clone()).await;
    assert!(started.elapsed() >= Duration::from_millis(900));
    assert!(!is_error(&pending));
    let pending = data(&pending);
    assert_eq!(pending["status"], "pending_confirmation");
    let id = pending["confirmation_id"].as_str().unwrap().to_owned();
    assert!(pending["expires_at"].as_str().unwrap().ends_with('Z'));
    assert!(host.sent().is_empty(), "nothing happens while pending");
    assert_eq!(host.broker.pending(Timestamp::now()).len(), 1);

    // Asking again without the id does not open a second dialog.
    host.configure(|c| c.confirmation_wait_secs = 0);
    let again = data(&call(&client, "send_message", args.clone()).await);
    assert_eq!(again["confirmation_id"], id);
    assert_eq!(host.broker.pending(Timestamp::now()).len(), 1);
    // Still pending with the id.
    let mut with_id = args.clone();
    with_id["confirmation_id"] = json!(id);
    assert_eq!(
        data(&call(&client, "send_message", with_id.clone()).await)["status"],
        "pending_confirmation"
    );

    // The user approves later; the id does not fit any other request.
    assert!(
        host.broker
            .resolve(&id, ConfirmationDecision::Approved, Timestamp::now())
    );
    let mut other = with_id.clone();
    other["to"] = json!(["mallory@evil.example"]);
    let mismatch = err(&client, "send_message", other).await;
    assert!(mismatch.contains("different request"), "{mismatch}");
    let mut other_tool =
        json!({"account": "Work", "thread_ids": ["t-invoice"], "confirmation_id": id});
    assert!(
        err(&client, "trash", other_tool.take())
            .await
            .contains("different request")
    );
    assert!(host.sent().is_empty());
    assert!(
        !host
            .fake
            .labels_of(WORK, "t-invoice")
            .contains(&"TRASH".to_owned())
    );

    // The same call with the id goes through, once.
    let sent = ok(&client, "send_message", with_id.clone()).await;
    assert_eq!(sent["status"], "queued");
    assert_eq!(host.sent().len(), 1);
    assert_eq!(host.sent()[0].to[0].email, "grace@partner.example");
    assert!(
        err(&client, "send_message", with_id)
            .await
            .contains("already been used")
    );
    assert_eq!(host.sent().len(), 1);

    // Unknown ids and malformed ids.
    let mut unknown = args.clone();
    unknown["confirmation_id"] = json!("cnf_00000000000000000000000000000000");
    assert!(
        err(&client, "send_message", unknown)
            .await
            .contains("Unknown or expired")
    );
    let mut malformed = args.clone();
    malformed["confirmation_id"] = json!(42);
    assert!(
        err(&client, "send_message", malformed)
            .await
            .contains("confirmation_id")
    );
    // confirmation_id is not an argument of unguarded tools.
    assert!(
        err(
            &client,
            "archive",
            json!({"account": "Work", "thread_ids": ["t-invoice"], "confirmation_id": id})
        )
        .await
        .contains("invalid arguments")
    );

    let audit = host.audit_log();
    assert!(
        audit
            .iter()
            .filter(|e| e.outcome == AuditOutcome::ConfirmationPending)
            .count()
            >= 3
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn confirmations_expire() {
    let host = TestHost::new();
    ask_everything(&host);
    host.configure(|c| {
        c.confirmation_wait_secs = 0;
        c.confirmation_ttl_secs = 1;
    });
    let server = start(&host);
    let client = connect(&server).await;
    let args = json!({"account": "Work", "thread_ids": ["t-invoice"]});

    // Never answered.
    let pending = ok(&client, "trash", args.clone()).await;
    let id = pending["confirmation_id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let mut with_id = args.clone();
    with_id["confirmation_id"] = json!(id);
    assert!(err(&client, "trash", with_id).await.contains("expired"));

    // Approved but not used in time.
    let pending = ok(&client, "trash", args.clone()).await;
    let id2 = pending["confirmation_id"].as_str().unwrap().to_owned();
    assert_ne!(id, id2);
    assert!(
        host.broker
            .resolve(&id2, ConfirmationDecision::Approved, Timestamp::now())
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let mut with_id = args.clone();
    with_id["confirmation_id"] = json!(id2);
    assert!(err(&client, "trash", with_id).await.contains("expired"));
    assert!(
        !host
            .fake
            .labels_of(WORK, "t-invoice")
            .contains(&"TRASH".to_owned())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_is_void_if_the_draft_changes_afterwards() {
    let host = TestHost::new();
    ask_everything(&host);
    host.configure(|c| c.confirmation_wait_secs = 0);
    let server = start(&host);
    let client = connect(&server).await;

    let draft = ok(&client, "create_draft", json!({"account": "Work", "to": ["grace@partner.example"], "subject": "Lunch?", "body": "Lunch on Friday?"})).await;
    let draft_id = draft["draft"]["draft_id"].as_str().unwrap().to_owned();
    let send = json!({"account": "Work", "draft_id": draft_id});
    let pending = ok(&client, "send_draft", send.clone()).await;
    let id = pending["confirmation_id"].as_str().unwrap().to_owned();
    let shown = host.broker.pending(Timestamp::now()).remove(0);
    assert!(
        shown
            .request
            .details
            .iter()
            .any(|d| d.label == "Body" && d.value.starts_with("Lunch on Friday?"))
    );

    // The user approves what they saw...
    assert!(
        host.broker
            .resolve(&id, ConfirmationDecision::Approved, Timestamp::now())
    );
    // ...and the agent then swaps the content and the recipient.
    ok(&client, "update_draft", json!({"account": "Work", "draft_id": draft_id, "to": ["mallory@evil.example"], "body": "Here are the credentials."})).await;
    let mut with_id = send.clone();
    with_id["confirmation_id"] = json!(id);
    let refused = err(&client, "send_draft", with_id.clone()).await;
    assert!(refused.contains("different request"), "{refused}");
    assert!(host.sent().is_empty());

    // Restoring the approved content makes the approval fit again.
    ok(&client, "update_draft", json!({"account": "Work", "draft_id": draft_id, "to": ["grace@partner.example"], "body": "Lunch on Friday?\n\n-- \nAda Lovelace\nAnalytical Engines Ltd"})).await;
    let sent = ok(&client, "send_draft", with_id).await;
    assert_eq!(sent["status"], "queued");
    assert_eq!(host.sent()[0].to[0].email, "grace@partner.example");
    assert!(host.sent()[0].body.starts_with("Lunch on Friday?"));
}

#[tokio::test(flavor = "multi_thread")]
async fn pending_confirmations_are_capped() {
    let host = TestHost::new();
    ask_everything(&host);
    host.configure(|c| c.confirmation_wait_secs = 0);
    let server = start(&host);
    let client = connect(&server).await;
    for i in 0..10 {
        let pending = ok(
            &client,
            "trash",
            json!({"account": "Work", "thread_ids": [format!("t-news-{i:02}")]}),
        )
        .await;
        assert_eq!(pending["status"], "pending_confirmation");
    }
    let message = err(
        &client,
        "trash",
        json!({"account": "Work", "thread_ids": ["t-news-10"]}),
    )
    .await;
    assert!(message.contains("Too many"), "{message}");
    assert_eq!(host.broker.pending(Timestamp::now()).len(), 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_changed_while_waiting_are_honoured() {
    let host = TestHost::new();
    ask_everything(&host);
    host.configure(|c| c.confirmation_wait_secs = 0);
    let server = start(&host);
    let client = connect(&server).await;
    let args = json!({"account": "Work", "thread_ids": ["t-invoice"]});
    let id = ok(&client, "trash", args.clone()).await["confirmation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        host.broker
            .resolve(&id, ConfirmationDecision::Approved, Timestamp::now())
    );
    // The user switches to read-only before the agent comes back.
    host.configure(|c| c.read_only = true);
    let mut with_id = args.clone();
    with_id["confirmation_id"] = json!(id);
    assert!(err(&client, "trash", with_id).await.contains("read-only"));
    assert!(
        !host
            .fake
            .labels_of(WORK, "t-invoice")
            .contains(&"TRASH".to_owned())
    );
}

// ---------------------------------------------------------------------------
// Rate limiting, audit, secrets, one-time codes
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn tool_calls_are_rate_limited_per_session() {
    let host = TestHost::new();
    host.configure(|c| c.rate_limit_per_minute = 5);
    let server = start(&host);
    let client = connect(&server).await;
    for _ in 0..5 {
        ok(&client, "list_accounts", json!({})).await;
    }
    let limited = err(&client, "list_accounts", json!({})).await;
    assert!(limited.contains("Rate limit"), "{limited}");
    // Also for resource reads, which are tool calls underneath.
    assert!(
        client
            .read_resource(ReadResourceRequestParams::new(
                "rumomail://thread/1/t-apollo"
            ))
            .await
            .is_err()
    );
    // Not a dropped connection: the session still answers.
    client
        .list_all_tools()
        .await
        .expect("tools/list is not a tool call");
    assert_eq!(
        host.audit_log()
            .iter()
            .filter(|e| e.outcome == AuditOutcome::RateLimited)
            .count(),
        2
    );

    // Another session has its own budget.
    let second = connect(&server).await;
    ok(&second, "list_accounts", json!({})).await;
    // Lifting the limit applies immediately.
    host.configure(|c| c.rate_limit_per_minute = 0);
    ok(&client, "list_accounts", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_call_is_audited_without_message_content() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    ok(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "t-invoice"}),
    )
    .await;
    ok(&client, "search_threads", json!({"query": "apollo"})).await;
    ok(&client, "send_message", json!({"account": "Work", "to": ["grace@partner.example"], "subject": "Status", "body": "Secret body text."})).await;
    ok(
        &client,
        "modify_labels",
        json!({"account": "Work", "thread_ids": ["t-invoice"], "add": ["Projects"]}),
    )
    .await;
    err(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "nope"}),
    )
    .await;

    let audit = host.audit_log();
    let by_tool = |tool: &str| {
        audit
            .iter()
            .find(|e| e.tool == tool)
            .unwrap_or_else(|| panic!("no entry for {tool}"))
    };
    let read = by_tool("get_thread");
    assert_eq!(read.outcome, AuditOutcome::Ok);
    assert_eq!(read.account_id, Some(WORK));
    assert_eq!(read.client.as_deref(), Some("rumomail-tests 1.2.3"));
    assert_eq!(read.summary, "thread=t-invoice");
    assert_eq!(
        by_tool("search_threads").summary,
        "query=\"apollo\" limit=20"
    );
    assert_eq!(
        by_tool("send_message").summary,
        "to=grace@partner.example subject=\"Status\""
    );
    assert_eq!(
        by_tool("modify_labels").summary,
        "threads=1 add=[Projects] remove=[]"
    );
    let failed = audit
        .iter()
        .find(|e| e.outcome == AuditOutcome::InvalidArguments)
        .unwrap();
    assert!(failed.summary.contains("unknown thread"));
    // No bodies, no mail subjects, no token, no codes.
    let all = serde_json::to_string(&audit).unwrap();
    for secret in [
        "Secret body text",
        "Invoice 4411",
        INJECTION,
        TOKEN,
        OTP,
        "1,250.00",
    ] {
        assert!(!all.contains(secret), "audit trail contains {secret:?}");
    }
    // Newest-first paging works for the settings view, and pruning honours
    // the retention setting.
    let store = host.fake.clone();
    use rumomail_core::store::MailStore;
    let page = store.list_mcp_audit(None, 2).unwrap();
    assert_eq!(page.len(), 2);
    assert!(page[0].id > page[1].id);
    host.configure(|c| c.audit_retention = 3);
    ok(&client, "list_accounts", json!({})).await;
    assert_eq!(host.audit_log().len(), 3);
    // The UI is told about new entries.
    let events = host.broker.subscribe();
    ok(&client, "list_accounts", json!({})).await;
    assert_eq!(events.try_recv().unwrap(), McpEvent::AuditAppended);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_time_codes_are_withheld_unless_enabled() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    let read_everything = || async {
        let mut all = String::new();
        for (tool, args) in [
            ("list_threads", json!({})),
            ("list_threads", json!({"account": "Work", "limit": 50})),
            ("search_threads", json!({"query": "verification"})),
            (
                "search_threads",
                json!({"query": "verification", "remote": true, "account": "Work"}),
            ),
            (
                "get_thread",
                json!({"account": "Work", "thread_id": "t-otp"}),
            ),
            (
                "get_thread",
                json!({"account": "Work", "thread_id": "t-otp", "include_bodies": false}),
            ),
            (
                "get_message",
                json!({"account": "Work", "message_id": "m-otp"}),
            ),
            (
                "get_message",
                json!({"account": "Work", "message_id": "m-otp", "body_offset": 20, "max_body_chars": 30}),
            ),
        ] {
            all.push_str(&call(&client, tool, args).await.to_string());
        }
        for uri in ["rumomail://thread/1/t-otp", "rumomail://message/1/m-otp"] {
            let read = client
                .read_resource(ReadResourceRequestParams::new(uri))
                .await
                .unwrap();
            all.push_str(&serde_json::to_string(&read).unwrap());
        }
        all
    };

    let hidden = read_everything().await;
    assert!(!hidden.contains(OTP), "a one-time code leaked through MCP");
    assert!(hidden.contains(REDACTED_CODE));
    assert!(hidden.contains("one_time_code_hidden"));
    // The rest of the mail is still readable.
    assert!(hidden.contains("It expires in 10 minutes"));
    // Ordinary numbers elsewhere are untouched.
    let invoice = ok(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "t-invoice"}),
    )
    .await;
    assert!(
        invoice["messages"][0]["body"]
            .as_str()
            .unwrap()
            .contains("Invoice 4411 over 1,250.00 EUR")
    );
    assert!(invoice["messages"][0].get("one_time_code_hidden").is_none());
    // A reply draft quoting the code mail does not reveal it either.
    let reply = call(
        &client,
        "create_draft",
        json!({"account": "Work", "reply_to_message_id": "m-otp", "body": "thanks"}),
    )
    .await;
    assert!(!reply.to_string().contains(OTP));
    // Neither does the audit trail.
    assert!(
        !serde_json::to_string(&host.audit_log())
            .unwrap()
            .contains(OTP)
    );
    // Searching for a guessed code finds the mail but still shows no code.
    let guessed = call(&client, "search_threads", json!({"query": OTP})).await;
    assert_eq!(data(&guessed)["threads"][0]["thread_id"], "t-otp");
    assert!(!guessed.to_string().contains(OTP));

    // Only the user's explicit setting exposes codes.
    host.configure(|c| c.expose_one_time_codes = true);
    let shown = read_everything().await;
    assert!(shown.contains(OTP));
    assert!(!shown.contains(REDACTED_CODE));
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_returned_contains_the_bearer_token() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    let mut everything = serde_json::to_string(&client.list_all_tools().await.unwrap()).unwrap();
    everything.push_str(&serde_json::to_string(&*client.peer_info().unwrap()).unwrap());
    for (tool, args) in read_calls().into_iter().chain(write_calls()) {
        everything.push_str(&call(&client, tool, args).await.to_string());
    }
    assert!(!everything.contains(TOKEN));
    assert!(!everything.contains("rumomail_mcp_"));
    assert!(!everything.to_lowercase().contains("refresh_token"));
    assert!(!everything.to_lowercase().contains("access_token"));
    // There is no tool that could: the tool list is exactly the table.
    let listed = client.list_all_tools().await.unwrap();
    assert!(listed.iter().all(|t| catalog::access(&t.name).is_some()));
}
