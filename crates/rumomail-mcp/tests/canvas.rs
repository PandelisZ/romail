//! **(Round 4)** The canvas agent's MCP profile (ARCHITECTURE 21.1), the
//! A16 `list_waiting` tool and the A12 rule that RumoMail's reserved labels
//! are not listed, over raw HTTP against the in-memory fake of the service.

mod common;

use common::*;
use rumomail_core::canvas::{CANVAS_MAIL_TOOLS, CANVAS_UNATTENDED_MAIL_TOOLS, LIST_WAITING_TOOL};
use rumomail_core::mcp::{ActionPolicy, AuditOutcome, UNTRUSTED_CONTENT_NOTICE};
use rumomail_core::mutation::MailAction;
use rumomail_core::otp::REDACTED_CODE;
use rumomail_core::time::Timestamp;
use serde_json::{Value, json};
use std::time::Duration;

/// `initialize` with `token`; returns the session id.
fn session_as(port: u16, token: &str, client: &str) -> String {
    let response = rpc_as(
        port,
        token,
        None,
        &json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": client, "version": "1.0" }
            }
        }),
    );
    assert_eq!(response.status, 200, "{}", response.body);
    response
        .header("Mcp-Session-Id")
        .expect("session header")
        .to_owned()
}

fn call_as(port: u16, token: &str, session: &str, tool: &str, arguments: Value) -> Value {
    let response = rpc_as(
        port,
        token,
        Some(session),
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        }),
    );
    assert_eq!(response.status, 200, "{}", response.body);
    let message = response.json();
    assert!(message.get("error").is_none(), "protocol error: {message}");
    message["result"].clone()
}

fn tools_as(port: u16, token: &str, session: &str) -> Vec<Value> {
    let response = rpc_as(
        port,
        token,
        Some(session),
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    assert_eq!(response.status, 200, "{}", response.body);
    response.json()["result"]["tools"]
        .as_array()
        .expect("tools")
        .clone()
}

fn names(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

fn canvas_session(port: u16) -> String {
    session_as(port, CANVAS_TOKEN, "roder")
}

fn canvas_call(port: u16, session: &str, tool: &str, arguments: Value) -> Value {
    call_as(port, CANVAS_TOKEN, session, tool, arguments)
}

/// A message the user sent in the Work account, `days` ago.
fn sent_by_me(host: &TestHost, id: &str, thread: &str, days: u64) {
    let date = Timestamp::now().minus(Duration::from_secs(days * 86_400));
    host.fake.change(|s| {
        s.add_message(NewMessage {
            account: WORK,
            id,
            thread,
            from: "Ada Lovelace <ada@work.example>",
            to: "Grace Hopper <grace@partner.example>",
            subject: &format!("Question {thread}"),
            date,
            labels: &["SENT"],
            plain: Some("Any news on this?"),
            html: None,
        });
    });
}

#[test]
fn the_canvas_agent_lists_its_mail_tools_and_the_canvas_tools() {
    let host = TestHost::new();
    host.enable_canvas(false, false);
    let server = start(&host);
    let port = server.port();

    let session = canvas_session(port);
    let listed = tools_as(port, CANVAS_TOKEN, &session);
    let listed_names = names(&listed);
    let mut expected: Vec<String> = rumomail_mcp::tools::catalog::all()
        .map(|(n, _)| n.to_owned())
        .filter(|n| CANVAS_MAIL_TOOLS.contains(&n.as_str()))
        .collect();
    expected.extend([
        "canvas_emit".to_owned(),
        "canvas_status".to_owned(),
        "canvas_context".to_owned(),
    ]);
    assert_eq!(listed_names, expected);
    // Every allowed mail tool is really offered (none is missing from the
    // server's table).
    for tool in CANVAS_MAIL_TOOLS {
        assert!(listed_names.iter().any(|n| n == tool), "{tool}");
    }
    // Nothing that sends, unsubscribes or deletes configuration; nothing
    // the engine names outside `canvas_*`; no confirmation argument.
    for absent in [
        "send_message",
        "send_draft",
        "reply",
        "schedule_send",
        "retry_mutation",
        "unsubscribe",
        "delete_label",
        "create_filter",
        "delete_filter",
        "cancel_scheduled",
        "send_everything",
    ] {
        assert!(!listed_names.iter().any(|n| n == absent), "{absent}");
    }
    let trash = listed.iter().find(|t| t["name"] == "trash").unwrap();
    assert!(
        trash["inputSchema"]["properties"]
            .get("confirmation_id")
            .is_none()
    );
    assert!(
        !trash["description"]
            .as_str()
            .unwrap()
            .contains("pending_confirmation")
    );

    // The scheduled briefing without unattended actions: reading only.
    host.enable_canvas(true, false);
    let session = canvas_session(port);
    let listed = names(&tools_as(port, CANVAS_TOKEN, &session));
    let mail: Vec<&String> = listed
        .iter()
        .filter(|n| !n.starts_with("canvas_"))
        .collect();
    assert_eq!(mail.len(), CANVAS_UNATTENDED_MAIL_TOOLS.len());
    assert!(!listed.iter().any(|n| n == "archive"));

    // External clients are unaffected, and get list_waiting too.
    let external = raw_session(port);
    let listed = names(&tools_as(port, TOKEN, &external));
    assert!(listed.iter().any(|n| n == "send_message"));
    assert!(listed.iter().any(|n| n == LIST_WAITING_TOOL));
    assert!(!listed.iter().any(|n| n.starts_with("canvas_")));
}

#[test]
fn the_canvas_agent_is_served_while_mcp_is_off_for_everyone_else() {
    let host = TestHost::new();
    host.enable_canvas(false, false);
    host.configure(|c| c.enabled = false);
    let server = start(&host);
    let port = server.port();

    let session = canvas_session(port);
    let result = canvas_call(port, &session, "list_accounts", json!({}));
    assert!(!is_error(&result), "{result}");

    // The external token is refused as before.
    let refused = rpc(
        port,
        None,
        &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": {"protocolVersion": "2025-11-25", "capabilities": {}}}),
    );
    assert_eq!(refused.status, 503);
    // So is a token nobody issued.
    let bogus = rpc_as(
        port,
        "rumomail_canvas_forged_0000000000000000000000000000",
        None,
        &json!({"jsonrpc": "2.0", "id": 0, "method": "ping"}),
    );
    assert_eq!(bogus.status, 401);

    // With the canvas off its token stops working at once.
    *host.canvas_sessions.lock() = Vec::new();
    *host.canvas.lock() = None;
    let gone = rpc_as(
        port,
        CANVAS_TOKEN,
        Some(&session),
        &json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
    );
    assert_eq!(gone.status, 401);
}

#[test]
fn a_session_belongs_to_the_caller_that_opened_it() {
    let host = TestHost::new();
    host.enable_canvas(false, false);
    let server = start(&host);
    let port = server.port();
    let canvas = canvas_session(port);
    let external = raw_session(port);
    let ping = json!({"jsonrpc": "2.0", "id": 3, "method": "ping"});
    assert_eq!(rpc_as(port, TOKEN, Some(&canvas), &ping).status, 404);
    assert_eq!(
        rpc_as(port, CANVAS_TOKEN, Some(&external), &ping).status,
        404
    );
    assert_eq!(rpc_as(port, TOKEN, Some(&external), &ping).status, 200);
    assert_eq!(rpc_as(port, CANVAS_TOKEN, Some(&canvas), &ping).status, 200);
}

#[test]
fn canvas_mail_calls_never_ask_and_are_recorded_with_their_undo() {
    let host = TestHost::new();
    let engine = host.enable_canvas(false, false);
    // The user's MCP settings ask for everything; they govern external
    // clients, not the canvas agent.
    host.configure(|c| {
        c.trash = ActionPolicy::Ask;
        c.read_only = true;
    });
    let server = start(&host);
    let port = server.port();
    let session = canvas_session(port);

    let archived = canvas_call(
        port,
        &session,
        "archive",
        json!({"account": "Work", "thread_ids": ["t-invoice", "t-apollo"]}),
    );
    assert!(!is_error(&archived), "{archived}");
    assert_eq!(data(&archived)["status"], "ok");
    let trashed = canvas_call(
        port,
        &session,
        "trash",
        json!({"account": "Work", "thread_ids": ["t-otp"], "confirmation_id": "ignored"}),
    );
    assert!(!is_error(&trashed), "{trashed}");
    assert_eq!(data(&trashed)["status"], "ok", "ran without a confirmation");
    assert!(host.broker.pending(Timestamp::now()).is_empty());
    let drafted = canvas_call(
        port,
        &session,
        "create_draft",
        json!({"account": "Work", "to": ["grace@partner.example"], "body": "Draft from the canvas"}),
    );
    assert!(!is_error(&drafted), "{drafted}");

    let actions = engine.actions.lock().clone();
    assert_eq!(actions.len(), 3);
    let archive = &actions[0];
    assert_eq!(archive.tool, "archive");
    assert!(archive.ok);
    assert_eq!(archive.threads.len(), 2);
    assert!(
        archive.summary.contains("2 conversations"),
        "{}",
        archive.summary
    );
    assert!(
        matches!(archive.undo.as_slice(), [MailAction::Unarchive { threads }] if threads.len() == 2),
        "{:?}",
        archive.undo
    );
    let trash = &actions[1];
    assert!(trash.ok && !trash.undo.is_empty(), "{trash:?}");
    let draft = &actions[2];
    assert_eq!(draft.tool, "create_draft");
    assert!(draft.undo.is_empty());
    assert_eq!(draft.draft.as_ref().map(|(a, _)| *a), Some(WORK));
    // The summaries carry no message content.
    for action in &actions {
        assert!(!action.summary.contains("Draft from the canvas"));
        assert!(!action.summary.contains(OTP));
    }

    // A failing call is reported too, as a failure.
    let bad = canvas_call(
        port,
        &session,
        "archive",
        json!({"account": "Work", "thread_ids": ["no-such-thread"]}),
    );
    assert!(is_error(&bad));
    let last = engine.actions.lock().last().cloned().unwrap();
    assert!(!last.ok && last.error.is_some());

    // Every call is audited as the canvas, whatever the client said.
    let audit = host.audit_log();
    let canvas_entries: Vec<_> = audit
        .iter()
        .filter(|e| e.client.as_deref() == Some("RumoMail Canvas"))
        .collect();
    assert!(canvas_entries.iter().any(|e| e.tool == "initialize"));
    assert!(
        canvas_entries
            .iter()
            .any(|e| e.tool == "trash" && e.outcome == AuditOutcome::Ok)
    );
    assert!(
        !audit
            .iter()
            .any(|e| e.client.as_deref() == Some("roder 1.0"))
    );
}

#[test]
fn the_canvas_profile_refuses_what_it_does_not_offer() {
    let host = TestHost::new();
    let engine = host.enable_canvas(false, false);
    let server = start(&host);
    let port = server.port();
    let session = canvas_session(port);

    let refused = canvas_call(
        port,
        &session,
        "send_message",
        json!({"account": "Work", "to": ["x@example.com"], "subject": "Hi", "body": "x"}),
    );
    assert!(error_text(&refused).contains("not available to the canvas agent"));
    assert!(host.sent().is_empty());
    assert!(host.broker.pending(Timestamp::now()).is_empty());
    let unsubscribe = canvas_call(port, &session, "unsubscribe", json!({}));
    assert!(is_error(&unsubscribe));
    assert!(
        host.audit_log()
            .iter()
            .any(|e| e.tool == "send_message" && e.outcome == AuditOutcome::PolicyDenied)
    );
    // The engine's tool with a mail-like name is neither listed nor called.
    let rogue = rpc_as(
        port,
        CANVAS_TOKEN,
        Some(&session),
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "send_everything", "arguments": {}}}),
    );
    assert!(rogue.json().get("error").is_some());
    assert!(engine.calls.lock().is_empty());
    // Canvas tools are for the canvas agent only.
    let external = raw_session(port);
    let outside = rpc(
        port,
        Some(&external),
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "canvas_emit", "arguments": {"text": "x"}}}),
    );
    assert!(outside.json().get("error").is_some());
    assert!(engine.calls.lock().is_empty());

    // A scheduled briefing reads, and is told to propose instead of acting.
    host.enable_canvas(true, false);
    let session = canvas_session(port);
    let archive = canvas_call(
        port,
        &session,
        "archive",
        json!({"account": "Work", "thread_ids": ["t-invoice"]}),
    );
    assert!(error_text(&archive).contains("present a proposal"));
    assert!(
        host.fake
            .labels_of(WORK, "t-invoice")
            .contains(&"INBOX".to_owned())
    );
    let read = canvas_call(
        port,
        &session,
        "get_thread",
        json!({"account": "Work", "thread_id": "t-apollo"}),
    );
    assert!(!is_error(&read));
    // With unattended actions on, it may act.
    host.enable_canvas(true, true);
    let session = canvas_session(port);
    let archive = canvas_call(
        port,
        &session,
        "archive",
        json!({"account": "Work", "thread_ids": ["t-invoice"]}),
    );
    assert!(!is_error(&archive), "{archive}");
}

/// What the user wrote about people (CRM company, title, tags) goes to the
/// canvas agent when the user asked for the run, never in a scheduled
/// briefing nobody asked for.
#[test]
fn a_scheduled_briefing_gets_no_crm_data() {
    let host = TestHost::new();
    host.fake.change(|s| {
        s.contact_meta.insert(
            "grace@partner.example".into(),
            rumomail_core::contacts::ContactMeta {
                email: "grace@partner.example".into(),
                company: Some("Partner Inc".into()),
                tags: vec!["late payer".into()],
                ..Default::default()
            },
        );
    });
    let server = start(&host);
    let port = server.port();

    host.enable_canvas(false, false);
    let session = canvas_session(port);
    let asked = canvas_call(port, &session, "list_contacts", json!({}));
    assert!(!is_error(&asked), "{asked}");
    assert!(asked.to_string().contains("late payer"), "{asked}");

    host.enable_canvas(true, false);
    let session = canvas_session(port);
    let scheduled = canvas_call(port, &session, "list_contacts", json!({}));
    assert!(!is_error(&scheduled), "{scheduled}");
    assert!(scheduled.to_string().contains("grace@partner.example"));
    assert!(!scheduled.to_string().contains("late payer"), "{scheduled}");
    assert!(!scheduled.to_string().contains("Partner Inc"));
}

/// The per-process session token (written to Roder's `mcp.json`, so the
/// agent's shell may be able to read it) resolves to a principal with no
/// run: it may discover tools, but every `tools/call` is refused, so no
/// mail can change outside a run's "actions taken" and undo.
#[test]
fn the_session_credential_discovers_tools_but_never_calls_them() {
    const SESSION_TOKEN: &str = "rcs_session_only_0123456789abcdef0123456789abcdef";
    let host = TestHost::new();
    let engine = host.enable_canvas(false, false);
    host.canvas_sessions.lock().push((
        SESSION_TOKEN.to_owned(),
        rumomail_core::canvas::CanvasPrincipal {
            session: "agent-1".into(),
            run: None,
            unattended: false,
            unattended_actions: false,
        },
    ));
    let server = start(&host);
    let port = server.port();
    let session = session_as(port, SESSION_TOKEN, "roder");
    let listed = names(&tools_as(port, SESSION_TOKEN, &session));
    assert!(listed.iter().any(|t| t == "archive"), "{listed:?}");
    assert!(listed.iter().any(|t| t == "canvas_emit"), "{listed:?}");

    let before = host.fake.labels_of(WORK, "t-invoice");
    assert!(before.iter().any(|l| l == "INBOX"), "{before:?}");
    for (tool, args) in [
        (
            "archive",
            json!({"account": "Work", "thread_ids": ["t-invoice"]}),
        ),
        (
            "trash",
            json!({"account": "Work", "thread_ids": ["t-invoice"]}),
        ),
        (
            "create_draft",
            json!({"account": "Work", "to": ["grace@partner.example"], "body": "x"}),
        ),
        ("search_threads", json!({"query": "invoice"})),
        ("canvas_emit", json!({"text": "Hello"})),
    ] {
        let result = call_as(port, SESSION_TOKEN, &session, tool, args);
        assert!(is_error(&result), "{tool}: {result}");
        assert!(
            error_text(&result).contains("discovery only"),
            "{tool}: {result}"
        );
    }
    assert_eq!(host.fake.labels_of(WORK, "t-invoice"), before);
    assert!(engine.actions.lock().is_empty());
    assert!(engine.calls.lock().is_empty());
    assert!(
        host.audit_log()
            .iter()
            .any(|e| e.tool == "archive" && e.outcome == AuditOutcome::PolicyDenied)
    );

    // The run's own token still works.
    let run_session = canvas_session(port);
    let archived = canvas_call(
        port,
        &run_session,
        "archive",
        json!({"account": "Work", "thread_ids": ["t-invoice"]}),
    );
    assert!(!is_error(&archived), "{archived}");
    assert_eq!(engine.actions.lock().len(), 1);
}

#[test]
fn canvas_tools_go_to_the_engine() {
    let host = TestHost::new();
    let engine = host.enable_canvas(false, false);
    let server = start(&host);
    let port = server.port();
    let session = canvas_session(port);
    let result = canvas_call(port, &session, "canvas_emit", json!({"text": "Hello"}));
    assert!(!is_error(&result), "{result}");
    assert_eq!(data(&result)["tool"], "canvas_emit");
    let calls = engine.calls.lock().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0.session, "agent-1");
    assert_eq!(calls[0].0.run.as_deref(), Some("run-1"));
    assert_eq!(calls[0].2, json!({"text": "Hello"}));
    // The engine's own results are trusted; the document outline quotes
    // mail, so `canvas_context` is fenced like a mail tool result.
    assert_ne!(result["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE);
    let context = canvas_call(port, &session, "canvas_context", json!({}));
    assert!(!is_error(&context), "{context}");
    assert_eq!(context["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE);
    assert_eq!(data(&context)["tool"], "canvas_context");
    let failed = canvas_call(port, &session, "canvas_status", json!({"text": "fail"}));
    assert!(error_text(&failed).contains("malformed"));
    // Canvas tool calls are no mail actions.
    assert!(engine.actions.lock().is_empty());
    assert!(
        host.audit_log()
            .iter()
            .any(|e| e.tool == "canvas_emit" && e.client.as_deref() == Some("RumoMail Canvas"))
    );
}

#[test]
fn the_canvas_agent_never_sees_one_time_codes() {
    let host = TestHost::new();
    host.enable_canvas(false, false);
    // Even with codes exposed to external MCP clients.
    host.configure(|c| c.expose_one_time_codes = true);
    let server = start(&host);
    let port = server.port();
    let session = canvas_session(port);
    let mut everything = String::new();
    for (tool, args) in [
        ("list_threads", json!({"account": "Work"})),
        ("search_threads", json!({"query": "verification"})),
        (
            "get_thread",
            json!({"account": "Work", "thread_id": "t-otp"}),
        ),
        (
            "get_message",
            json!({"account": "Work", "message_id": "m-otp"}),
        ),
        (
            "create_draft",
            json!({"account": "Work", "reply_to_message_id": "m-otp", "body": "thanks"}),
        ),
    ] {
        let result = canvas_call(port, &session, tool, args);
        assert!(!is_error(&result), "{tool}: {result}");
        if tool != "create_draft" {
            // Mail text is marked as untrusted data, ahead of the data.
            assert_eq!(
                result["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE,
                "{tool}"
            );
        }
        everything.push_str(&result.to_string());
    }
    let resource = rpc_as(
        port,
        CANVAS_TOKEN,
        Some(&session),
        &json!({"jsonrpc": "2.0", "id": 5, "method": "resources/read",
                "params": {"uri": "rumomail://message/1/m-otp"}}),
    );
    everything.push_str(&resource.body);
    assert!(
        !everything.contains(OTP),
        "a one-time code reached the canvas agent"
    );
    assert!(everything.contains(REDACTED_CODE));
    // An external client still gets what the user allowed.
    let external = raw_session(port);
    let shown = raw_call(
        port,
        &external,
        "get_message",
        json!({"account": "Work", "message_id": "m-otp"}),
    );
    assert!(shown.to_string().contains(OTP));
}

#[test]
fn list_waiting_lists_what_the_user_sent_and_nobody_answered() {
    let host = TestHost::new();
    let engine = host.enable_canvas(false, false);
    sent_by_me(&host, "w-old", "t-waiting", 5);
    sent_by_me(&host, "w-new", "t-recent", 1);
    // Answered: the other side wrote last.
    sent_by_me(&host, "w-answered", "t-apollo", 4);
    let server = start(&host);
    let port = server.port();
    let external = raw_session(port);

    let waiting = |args: Value| {
        let result = raw_call(port, &external, LIST_WAITING_TOOL, args);
        assert!(!is_error(&result), "{result}");
        assert_eq!(result["content"][0]["text"], UNTRUSTED_CONTENT_NOTICE);
        let rows: Vec<String> = data(&result)["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["thread_id"].as_str().unwrap().to_owned())
            .collect();
        (rows, data(&result))
    };
    let (rows, body) = waiting(json!({}));
    assert_eq!(rows, ["t-waiting"]);
    assert_eq!(body["older_than_days"], 3);
    assert_eq!(body["total"], 1);
    let (rows, _) = waiting(json!({"older_than_days": 0}));
    assert_eq!(rows, ["t-recent", "t-waiting"]);
    let (rows, _) = waiting(json!({"older_than_days": 0, "account": "ada@home.example"}));
    assert!(rows.is_empty());
    // Paging.
    let first = raw_call(
        port,
        &external,
        LIST_WAITING_TOOL,
        json!({"older_than_days": 0, "limit": 1}),
    );
    let cursor = data(&first)["next_cursor"].as_str().unwrap().to_owned();
    let second = raw_call(
        port,
        &external,
        LIST_WAITING_TOOL,
        json!({"older_than_days": 0, "limit": 1, "cursor": cursor}),
    );
    assert_eq!(data(&second)["threads"][0]["thread_id"], "t-waiting");
    // Bad arguments are refused.
    let bad = raw_call(
        port,
        &external,
        LIST_WAITING_TOOL,
        json!({"older_than_days": 9999}),
    );
    assert!(is_error(&bad));
    let bad = raw_call(port, &external, LIST_WAITING_TOOL, json!({"days": 3}));
    assert!(is_error(&bad));

    // The canvas agent has it, also in a scheduled briefing.
    host.enable_canvas(true, false);
    let session = canvas_session(port);
    let result = canvas_call(port, &session, LIST_WAITING_TOOL, json!({}));
    assert_eq!(data(&result)["threads"][0]["thread_id"], "t-waiting");
    // Reads are reported too (no undo), on the engine now in place.
    assert!(
        engine.actions.lock().is_empty(),
        "the earlier engine heard nothing"
    );
}

#[test]
fn reserved_labels_are_never_listed_or_applied() {
    let host = TestHost::new();
    let server = start(&host);
    let port = server.port();
    let external = raw_session(port);
    // Snoozing and muting create Romail/Snoozed and Romail/Muted.
    let snoozed = raw_call(
        port,
        &external,
        "snooze",
        json!({"account": "Work", "thread_ids": ["t-invoice"], "for_minutes": 60}),
    );
    assert!(!is_error(&snoozed), "{snoozed}");
    let muted = raw_call(
        port,
        &external,
        "mute",
        json!({"account": "Work", "thread_ids": ["t-apollo"]}),
    );
    assert!(!is_error(&muted), "{muted}");
    host.fake.change(|s| {
        assert!(s.labels.iter().any(|l| l.name == "Romail/Snoozed"));
        assert!(s.labels.iter().any(|l| l.name == "Romail/Muted"));
    });
    let labels = raw_call(port, &external, "list_labels", json!({"limit": 200}));
    let listed: Vec<String> = data(&labels)["labels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(listed.iter().any(|n| n == "Projects/Apollo"));
    assert!(listed.iter().any(|n| n == "Inbox"));
    assert!(
        !listed.iter().any(|n| n.starts_with("RumoMail")),
        "{listed:?}"
    );
    // Their views stay reachable.
    let view = raw_call(port, &external, "list_threads", json!({"label": "Snoozed"}));
    assert_eq!(data(&view)["threads"][0]["thread_id"], "t-invoice");
    // And they cannot be put on or taken off by hand.
    for (field, label) in [("add", "Romail/Snoozed"), ("remove", "Romail/Muted")] {
        let refused = raw_call(
            port,
            &external,
            "modify_labels",
            json!({"account": "Work", "thread_ids": ["t-otp"], field: [label]}),
        );
        assert!(
            error_text(&refused).contains("belongs to RumoMail"),
            "{refused}"
        );
    }
}
