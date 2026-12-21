//! The tools for snooze, mute, send later, the outbox, filters, contacts and
//! unsubscribe, driven by a real MCP client (rmcp) over Streamable HTTP
//! against the in-memory fake of the service facade.

mod common;

use common::*;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientInfo, Implementation};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rumomail_core::account::{
    Connection, ConnectionKind, MailProvider, ServerEndpoint, ServerSettings,
};
use rumomail_core::filters::{Filter, FilterSpec};
use rumomail_core::ids::{DraftId, FilterId, MessageId, ThreadId, ThreadKey};
use rumomail_core::mcp::{
    ActionPolicy, AuditOutcome, ConfirmationDecision, ConfirmationRequest, GuardedAction, McpEvent,
    UNTRUSTED_CONTENT_NOTICE,
};
use rumomail_core::mutation::{LabelDelta, MailAction, Mutation};
use rumomail_core::otp::REDACTED_CODE;
use rumomail_core::time::Timestamp;
use rumomail_core::unsubscribe::UnsubscribeInfo;
use rumomail_mcp::McpServer;
use rumomail_mcp::tools::catalog;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

type Client = RunningService<RoleClient, ClientInfo>;

async fn connect(server: &McpServer) -> Client {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(server.url()).auth_header(TOKEN),
    );
    let info = ClientInfo::new(
        ClientCapabilities::default(),
        Implementation::new("feature-tests", "3.0"),
    );
    info.serve(transport).await.expect("client connects")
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

async fn ok(client: &Client, tool: &str, arguments: Value) -> Value {
    let result = call(client, tool, arguments).await;
    assert!(!is_error(&result), "{tool} failed: {result}");
    data(&result)
}

async fn err(client: &Client, tool: &str, arguments: Value) -> String {
    error_text(&call(client, tool, arguments).await)
}

fn is_untrusted(result: &Value) -> bool {
    result["content"][0]["text"] == UNTRUSTED_CONTENT_NOTICE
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

/// The defaults a user starts with: every guarded action asks.
fn ask_everything(host: &TestHost) {
    host.configure(|c| {
        c.send = ActionPolicy::Ask;
        c.trash = ActionPolicy::Ask;
        c.delete_label = ActionPolicy::Ask;
        c.confirmation_wait_secs = 20;
    });
}

fn detail_of<'a>(request: &'a ConfirmationRequest, label: &str) -> &'a str {
    request
        .request
        .details
        .iter()
        .find(|d| d.label == label)
        .map(|d| d.value.as_str())
        .unwrap_or_else(|| panic!("no \"{label}\" row in {:?}", request.request.details))
}

fn rfc3339(at: Timestamp) -> String {
    // The server's own format: UTC, to the second.
    let secs = at.as_secs();
    let (y, m, d) = rumomail_core::search::civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn in_hours(hours: u64) -> Timestamp {
    Timestamp::from_secs(Timestamp::now().as_secs()).plus(Duration::from_secs(hours * 3600))
}

/// A newsletter that offers RFC 8058 one-click unsubscribe, one that only
/// has a web page, and one with a `mailto:` target.
fn seed_lists(host: &TestHost) {
    host.fake.change(|s| {
        for (id, header, post) in [
            (
                "list-oneclick",
                "<https://lists.shop.example/u/abc123>, <mailto:leave@shop.example?subject=unsubscribe>",
                Some("List-Unsubscribe=One-Click"),
            ),
            ("list-page", "<https://pages.shop.example/prefs?id=9>", None),
            ("list-mail", "<mailto:leave@club.example>", None),
        ] {
            s.add_message(NewMessage {
                account: WORK,
                id: &format!("m-{id}"),
                thread: &format!("t-{id}"),
                from: "The Shop <offers@shop.example>",
                to: "ada@work.example",
                subject: "Winter offers",
                date: Timestamp::now().minus(Duration::from_secs(4000)),
                labels: &["INBOX"],
                plain: Some("Everything must go."),
                html: None,
            });
            s.messages.last_mut().unwrap().message.unsubscribe =
                UnsubscribeInfo::parse(header, post);
        }
    });
}

// ---------------------------------------------------------------------------
// The table
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_new_tools_are_listed_with_strict_schemas() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    let listed = client.list_all_tools().await.unwrap();
    let names: Vec<&str> = listed.iter().map(|t| t.name.as_ref()).collect();
    for (name, _) in catalog::EXTRA {
        assert!(names.contains(&name), "{name} is not listed");
    }
    assert_eq!(names.len(), catalog::all().count());
    for tool in listed
        .iter()
        .filter(|t| catalog::EXTRA.iter().any(|(n, _)| *n == t.name))
    {
        let schema = serde_json::to_value(&*tool.input_schema).unwrap();
        assert_eq!(schema["additionalProperties"], false, "{}", tool.name);
        // A misspelt argument is an error, not silently ignored.
        let message = err(&client, &tool.name, json!({"no_such_argument": 1})).await;
        assert!(
            message.contains("invalid arguments"),
            "{}: {message}",
            tool.name
        );
    }
}

// ---------------------------------------------------------------------------
// Snooze, mute
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn snooze_unsnooze_and_mute_go_through_the_service() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    let wake = in_hours(20);

    let snoozed = call(
        &client,
        "snooze",
        json!({"account": "Work", "thread_ids": ["t-invoice", "t-apollo"], "until": rfc3339(wake)}),
    )
    .await;
    assert!(!is_error(&snoozed), "{snoozed}");
    assert!(!is_untrusted(&snoozed));
    let body = data(&snoozed);
    assert_eq!(body["threads"], 2);
    assert_eq!(body["changed"], 2);
    assert_eq!(body["wakes_at"], rfc3339(wake));
    // It went through `MailService::apply`, with the time that was asked.
    {
        let state = host.fake.state.lock();
        let Some(MailAction::Snooze { threads, wake_at }) = state.actions.last() else {
            panic!("not a snooze: {:?}", state.actions.last());
        };
        assert_eq!(threads.len(), 2);
        assert_eq!(*wake_at, wake);
    }
    let labels = host.fake.labels_of(WORK, "t-invoice");
    assert!(!labels.contains(&"INBOX".to_owned()));

    // Rows say so, and the Snoozed view lists them.
    let listed = ok(
        &client,
        "list_threads",
        json!({"account": "Work", "label": "Snoozed"}),
    )
    .await;
    let rows = listed["threads"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row["snoozed_until"], rfc3339(wake));
        assert!(
            row["labels"]
                .as_array()
                .unwrap()
                .contains(&json!("Romail/Snoozed"))
        );
    }
    // Across accounts too (the label has a different id in each).
    let everywhere = ok(&client, "list_threads", json!({"label": "snoozed"})).await;
    assert_eq!(everywhere["threads"].as_array().unwrap().len(), 2);
    let inbox = ok(
        &client,
        "list_threads",
        json!({"account": "Work", "limit": 50}),
    )
    .await;
    assert!(
        inbox["threads"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["thread_id"] != "t-invoice" && r.get("snoozed_until").is_none())
    );

    // A relative time.
    let before = Timestamp::now();
    let relative = ok(
        &client,
        "snooze",
        json!({"account": "Work", "thread_ids": ["t-otp"], "for_minutes": 90}),
    )
    .await;
    let wakes = host.fake.state.lock().snoozes[&ThreadKey::new(WORK, ThreadId::new("t-otp"))];
    assert!(wakes >= before.plus(Duration::from_secs(90 * 60)));
    assert!(wakes <= Timestamp::now().plus(Duration::from_secs(90 * 60)));
    assert_eq!(relative["changed"], 1);

    // Unsnooze: back in the Inbox, no wake time.
    let back = ok(
        &client,
        "unsnooze",
        json!({"account": "Work", "thread_ids": ["t-invoice"]}),
    )
    .await;
    assert_eq!(back["changed"], 1);
    let labels = host.fake.labels_of(WORK, "t-invoice");
    assert!(labels.contains(&"INBOX".to_owned()));
    let row = ok(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "t-invoice", "include_bodies": false}),
    )
    .await;
    assert!(row["thread"].get("snoozed_until").is_none());

    // Mute and unmute.
    let muted = ok(
        &client,
        "mute",
        json!({"account": "ada@home.example", "thread_ids": ["h-family"]}),
    )
    .await;
    assert_eq!(muted["result"], "Muted");
    let listed = ok(&client, "list_threads", json!({"label": "Muted"})).await;
    assert_eq!(listed["threads"][0]["thread_id"], "h-family");
    assert_eq!(listed["threads"][0]["muted"], true);
    let unmuted = ok(
        &client,
        "mute",
        json!({"account": "ada@home.example", "thread_ids": ["h-family"], "muted": false}),
    )
    .await;
    assert_eq!(unmuted["result"], "Unmuted");
    assert!(matches!(
        host.fake.state.lock().actions.last(),
        Some(MailAction::SetMuted { muted: false, .. })
    ));

    // Audited by ids and times only.
    let audit = host.audit_log();
    let entry = audit.iter().find(|e| e.tool == "snooze").unwrap();
    assert_eq!(entry.outcome, AuditOutcome::Ok);
    assert_eq!(entry.summary, format!("threads=2 until={}", rfc3339(wake)));
    assert!(!entry.summary.contains("Invoice"));
}

#[tokio::test(flavor = "multi_thread")]
async fn snooze_refuses_bad_times_without_touching_anything() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    let threads = json!(["t-invoice"]);
    for (args, expected) in [
        (
            json!({"thread_ids": threads, "account": "Work"}),
            "exactly one of",
        ),
        (
            json!({"thread_ids": threads, "account": "Work", "until": rfc3339(in_hours(2)), "for_minutes": 5}),
            "exactly one of",
        ),
        (
            json!({"thread_ids": threads, "account": "Work", "until": "tomorrow morning"}),
            "RFC 3339",
        ),
        // No offset: the server will not guess the zone.
        (
            json!({"thread_ids": threads, "account": "Work", "until": "2099-01-01T08:00:00"}),
            "UTC offset",
        ),
        (
            json!({"thread_ids": threads, "account": "Work", "until": "2020-01-01T08:00:00Z"}),
            "in the future",
        ),
        (
            json!({"thread_ids": threads, "account": "Work", "until": "2199-01-01T08:00:00Z"}),
            "two years",
        ),
        (
            json!({"thread_ids": threads, "account": "Work", "for_minutes": 0}),
            "for_minutes",
        ),
        (
            json!({"thread_ids": ["nope"], "account": "Work", "for_minutes": 5}),
            "unknown thread",
        ),
        (
            json!({"thread_ids": threads, "for_minutes": 5}),
            "\"account\" is required",
        ),
    ] {
        let message = err(&client, "snooze", args.clone()).await;
        assert!(message.contains(expected), "{args}: {message}");
    }
    assert!(host.fake.state.lock().actions.is_empty());
    assert!(
        host.audit_log()
            .iter()
            .filter(|e| e.tool == "snooze")
            .all(|e| e.outcome == AuditOutcome::InvalidArguments)
    );
}

// ---------------------------------------------------------------------------
// Send later
// ---------------------------------------------------------------------------

async fn draft_to_grace(client: &Client) -> String {
    let draft = ok(
        client,
        "create_draft",
        json!({"account": "Work", "to": ["grace@partner.example"], "subject": "Launch notes", "body": "See you Friday."}),
    )
    .await;
    draft["draft"]["draft_id"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn schedule_send_asks_first_then_queues_and_can_be_cancelled() {
    let host = TestHost::new();
    ask_everything(&host);
    let server = start(&host);
    let client = connect(&server).await;
    let draft_id = draft_to_grace(&client).await;
    let send_at = in_hours(30);
    let args = json!({"account": "Work", "draft_id": draft_id, "send_at": rfc3339(send_at)});

    // The user is shown everything that would leave, and when.
    let answering = answer_next(&host, ConfirmationDecision::Approved);
    let scheduled = call(&client, "schedule_send", args.clone()).await;
    let request = answering.join().unwrap();
    assert_eq!(request.request.action, GuardedAction::Send);
    assert_eq!(request.request.tool, "schedule_send");
    assert!(request.request.summary.starts_with("Schedule for "));
    assert!(request.request.summary.contains("Launch notes"));
    assert_eq!(detail_of(&request, "To"), "grace@partner.example");
    assert_eq!(detail_of(&request, "Send at"), rfc3339(send_at));
    assert!(detail_of(&request, "Body").contains("See you Friday."));
    assert!(!is_error(&scheduled), "{scheduled}");
    let body = data(&scheduled);
    assert_eq!(body["status"], "scheduled");
    assert_eq!(body["send_at"], rfc3339(send_at));
    assert_eq!(body["subject"], "Launch notes");

    // Nothing was sent; the outbox holds it for the time asked.
    assert!(host.sent().is_empty());
    {
        let state = host.fake.state.lock();
        assert_eq!(state.mutations.len(), 1);
        assert_eq!(
            state.mutations[0].mutation,
            Mutation::SendScheduled {
                draft_id: DraftId::new(draft_id.clone()),
                send_at,
            }
        );
        assert_eq!(body["mutation_id"], state.mutations[0].id.0);
    }
    let outbox = call(&client, "list_outbox", json!({})).await;
    assert!(is_untrusted(&outbox));
    let outbox = data(&outbox);
    assert_eq!(outbox["total"], 1);
    assert_eq!(outbox["failed"], 0);
    let entry = &outbox["entries"][0];
    assert_eq!(entry["state"], "scheduled");
    assert_eq!(entry["kind"], "scheduled_send");
    assert_eq!(entry["sends_at"], rfc3339(send_at));
    assert_eq!(entry["to"], json!(["grace@partner.example"]));
    assert_eq!(entry["subject"], "Launch notes");
    assert!(entry.get("can_retry").is_none());
    // The body of outgoing mail is not part of the listing.
    assert!(!outbox.to_string().contains("See you Friday"));

    // Taking it back needs no approval and keeps the draft.
    let cancelled = ok(
        &client,
        "cancel_scheduled",
        json!({"account": "Work", "draft_id": draft_id}),
    )
    .await;
    assert_eq!(cancelled["status"], "cancelled");
    assert!(host.fake.state.lock().mutations.is_empty());
    assert_eq!(host.fake.state.lock().drafts.len(), 1);
    let again = ok(
        &client,
        "cancel_scheduled",
        json!({"account": "Work", "draft_id": draft_id}),
    )
    .await;
    assert_eq!(again["status"], "not_scheduled");

    // Declined: nothing is queued.
    let answering = answer_next(&host, ConfirmationDecision::Denied);
    let message = err(&client, "schedule_send", args.clone()).await;
    answering.join().unwrap();
    assert!(message.contains("denied"), "{message}");
    assert!(host.fake.state.lock().mutations.is_empty());

    // The policy for sending governs it: Deny refuses without asking,
    // read-only refuses everything.
    host.configure(|c| c.send = ActionPolicy::Deny);
    let message = err(&client, "schedule_send", args.clone()).await;
    assert!(message.contains("not allowed over MCP"), "{message}");
    host.configure(|c| {
        c.send = ActionPolicy::Allow;
        c.read_only = true;
    });
    assert!(
        err(&client, "schedule_send", args.clone())
            .await
            .contains("read-only")
    );
    assert!(
        err(
            &client,
            "cancel_scheduled",
            json!({"account": "Work", "draft_id": draft_id})
        )
        .await
        .contains("read-only")
    );
    assert!(host.broker.pending(Timestamp::now()).is_empty());
    assert!(host.fake.state.lock().mutations.is_empty());
    assert!(host.sent().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn schedule_send_validates_the_time_and_binds_the_approval_to_the_draft() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    let draft_id = draft_to_grace(&client).await;
    for (send_at, expected) in [
        ("in an hour".to_owned(), "RFC 3339"),
        ("2099-01-01T08:00:00".to_owned(), "UTC offset"),
        (rfc3339(Timestamp::now()), "at least a minute"),
        ("2199-01-01T08:00:00Z".to_owned(), "two years"),
    ] {
        let message = err(
            &client,
            "schedule_send",
            json!({"account": "Work", "draft_id": draft_id, "send_at": send_at}),
        )
        .await;
        assert!(message.contains(expected), "{send_at}: {message}");
    }
    assert!(
        err(
            &client,
            "schedule_send",
            json!({"account": "Work", "draft_id": "local:nope", "send_at": rfc3339(in_hours(3))}),
        )
        .await
        .contains("unknown draft")
    );
    // A draft nobody could receive is refused before the user is asked.
    let empty = ok(
        &client,
        "create_draft",
        json!({"account": "Work", "body": "x"}),
    )
    .await;
    assert!(
        err(
            &client,
            "schedule_send",
            json!({"account": "Work", "draft_id": empty["draft"]["draft_id"], "send_at": rfc3339(in_hours(3))}),
        )
        .await
        .contains("recipient")
    );
    assert!(host.fake.state.lock().mutations.is_empty());

    // Pending, then the draft is edited, then the user approves the text
    // they were shown: the approval does not fit the new content.
    ask_everything(&host);
    host.configure(|c| c.confirmation_wait_secs = 0);
    let args = json!({"account": "Work", "draft_id": draft_id, "send_at": rfc3339(in_hours(3))});
    let pending = ok(&client, "schedule_send", args.clone()).await;
    assert_eq!(pending["status"], "pending_confirmation");
    let confirmation_id = pending["confirmation_id"].as_str().unwrap().to_owned();
    ok(
        &client,
        "update_draft",
        json!({"account": "Work", "draft_id": draft_id, "body": "Wire the money to account 12345."}),
    )
    .await;
    assert!(host.broker.resolve(
        &confirmation_id,
        ConfirmationDecision::Approved,
        Timestamp::now()
    ));
    let mut retry = args.clone();
    retry["confirmation_id"] = json!(confirmation_id);
    let message = err(&client, "schedule_send", retry).await;
    assert!(message.contains("different request"), "{message}");
    // Nor does it fit another time.
    assert!(host.fake.state.lock().mutations.is_empty());
    assert!(host.sent().is_empty());
}

// ---------------------------------------------------------------------------
// Outbox: failures and retry
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_outbox_lists_failures_and_retry_of_a_send_is_confirmed_like_a_send() {
    let host = TestHost::new();
    ask_everything(&host);
    let server = start(&host);
    let client = connect(&server).await;
    let draft_id = draft_to_grace(&client).await;
    let (failed_labels, failed_send, pending) = host.fake.change(|s| {
        let failed_labels = s.add_mutation(
            WORK,
            Mutation::ModifyThreads {
                thread_ids: vec![ThreadId::new("t-invoice")],
                delta: LabelDelta::new(&["Label_1"], &[]),
            },
            Some("HTTP 400: Invalid label: Label_1\nsecond line of server text"),
        );
        let failed_send = s.add_mutation(
            WORK,
            Mutation::SendDraft {
                draft_id: DraftId::new(draft_id.clone()),
                not_before: Timestamp::now(),
            },
            Some("HTTP 400: Recipient address rejected"),
        );
        let pending = s.add_mutation(
            HOME,
            Mutation::TrashThreads {
                thread_ids: vec![ThreadId::new("h-receipt")],
            },
            None,
        );
        (failed_labels, failed_send, pending)
    });

    let all = ok(&client, "list_outbox", json!({})).await;
    assert_eq!(all["total"], 3);
    assert_eq!(all["failed"], 2);
    let entries = all["entries"].as_array().unwrap();
    let by_id = |id: i64| {
        entries
            .iter()
            .find(|e| e["mutation_id"] == id)
            .unwrap_or_else(|| panic!("no entry {id} in {all}"))
    };
    let labels = by_id(failed_labels.0);
    assert_eq!(labels["state"], "failed");
    assert_eq!(labels["kind"], "labels");
    assert_eq!(labels["what"], "Update 1 conversation");
    assert_eq!(labels["thread_ids"], json!(["t-invoice"]));
    assert_eq!(labels["can_retry"], true);
    assert!(labels["error"].as_str().unwrap().starts_with("HTTP 400"));
    let send = by_id(failed_send.0);
    assert_eq!(send["state"], "failed");
    assert_eq!(send["subject"], "Launch notes");
    assert_eq!(send["to"], json!(["grace@partner.example"]));
    assert!(send.get("sends_at").is_none());
    let waiting = by_id(pending.0);
    assert_eq!(waiting["state"], "pending");
    assert_eq!(waiting["account"], "ada@home.example");
    assert!(waiting.get("can_retry").is_none());

    // Scoped and filtered; paged.
    let home = ok(
        &client,
        "list_outbox",
        json!({"account": "ada@home.example"}),
    )
    .await;
    assert_eq!(home["total"], 1);
    let failed = ok(
        &client,
        "list_outbox",
        json!({"failed_only": true, "limit": 1}),
    )
    .await;
    assert_eq!(failed["total"], 2);
    assert_eq!(failed["entries"].as_array().unwrap().len(), 1);
    let rest = ok(
        &client,
        "list_outbox",
        json!({"failed_only": true, "limit": 1, "cursor": failed["next_cursor"]}),
    )
    .await;
    assert_eq!(rest["entries"].as_array().unwrap().len(), 1);
    assert!(rest.get("next_cursor").is_none());
    assert_ne!(
        failed["entries"][0]["mutation_id"],
        rest["entries"][0]["mutation_id"]
    );

    // Only failed entries can be retried.
    assert!(
        err(&client, "retry_mutation", json!({"mutation_id": pending.0}))
            .await
            .contains("has not failed")
    );
    assert!(
        err(&client, "retry_mutation", json!({"mutation_id": 424242}))
            .await
            .contains("unknown outbox entry")
    );
    assert!(host.fake.state.lock().retried.is_empty());

    // A failed label change is retried without asking, even though sending
    // asks: it is an ordinary write.
    let retried = ok(
        &client,
        "retry_mutation",
        json!({"mutation_id": failed_labels.0}),
    )
    .await;
    assert_eq!(retried["status"], "retried");
    assert_eq!(host.fake.state.lock().retried, vec![failed_labels]);
    assert!(host.broker.pending(Timestamp::now()).is_empty());
    assert!(
        err(
            &client,
            "retry_mutation",
            json!({"mutation_id": failed_labels.0})
        )
        .await
        .contains("unknown outbox entry")
    );

    // A failed send would leave at once: the user sees the whole message.
    let answering = answer_next(&host, ConfirmationDecision::Denied);
    let message = err(
        &client,
        "retry_mutation",
        json!({"mutation_id": failed_send.0}),
    )
    .await;
    let request = answering.join().unwrap();
    assert!(message.contains("denied"), "{message}");
    assert_eq!(request.request.action, GuardedAction::Send);
    assert_eq!(request.request.tool, "retry_mutation");
    assert!(
        request
            .request
            .summary
            .starts_with("Retry: Send \"Launch notes\"")
    );
    assert_eq!(detail_of(&request, "To"), "grace@partner.example");
    assert!(detail_of(&request, "Body").contains("See you Friday."));
    assert!(detail_of(&request, "When").contains("no undo window"));
    assert!(host.sent().is_empty());

    // "Never send" covers it; read-only covers everything.
    host.configure(|c| c.send = ActionPolicy::Deny);
    let message = err(
        &client,
        "retry_mutation",
        json!({"mutation_id": failed_send.0}),
    )
    .await;
    assert!(
        message.contains("\"Send mail\" is not allowed"),
        "{message}"
    );
    assert!(host.sent().is_empty());
    let denied = host.audit_log();
    let denied = denied.last().unwrap();
    assert_eq!(denied.outcome, AuditOutcome::PolicyDenied);
    assert_eq!(denied.account_id, Some(WORK));

    host.configure(|c| c.send = ActionPolicy::Ask);
    let answering = answer_next(&host, ConfirmationDecision::Approved);
    let retried = ok(
        &client,
        "retry_mutation",
        json!({"mutation_id": failed_send.0}),
    )
    .await;
    answering.join().unwrap();
    assert_eq!(retried["status"], "retried");
    assert_eq!(host.sent().len(), 1);
    assert_eq!(host.sent()[0].subject, "Launch notes");
    assert_eq!(
        host.fake.state.lock().retried,
        vec![failed_labels, failed_send]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn retrying_a_send_runs_directly_only_when_sending_is_allowed() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    let draft_id = draft_to_grace(&client).await;
    let failed = host.fake.change(|s| {
        s.add_mutation(
            WORK,
            Mutation::SendDraft {
                draft_id: DraftId::new(draft_id.clone()),
                not_before: Timestamp::now(),
            },
            Some("HTTP 500"),
        )
    });
    // `TestHost::new` allows sending.
    host.configure(|c| c.read_only = true);
    assert!(
        err(&client, "retry_mutation", json!({"mutation_id": failed.0}))
            .await
            .contains("read-only")
    );
    assert!(host.sent().is_empty());
    host.configure(|c| c.read_only = false);
    let retried = ok(&client, "retry_mutation", json!({"mutation_id": failed.0})).await;
    assert_eq!(retried["status"], "retried");
    assert_eq!(host.sent().len(), 1);
    assert!(host.broker.pending(Timestamp::now()).is_empty());
}

// ---------------------------------------------------------------------------
// Filters
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn filters_are_listed_created_and_deleted_with_the_users_approval() {
    let host = TestHost::new();
    ask_everything(&host);
    let server = start(&host);
    let client = connect(&server).await;
    host.fake.change(|s| {
        s.filters.push(Filter {
            account_id: WORK,
            id: FilterId::new("ANe1Bmj5"),
            spec: FilterSpec::block_sender("Spammer@Junk.example").unwrap(),
        });
    });

    let listed = call(&client, "list_filters", json!({"account": "Work"})).await;
    assert!(!is_error(&listed), "{listed}");
    let listed = data(&listed);
    let existing = &listed["filters"][0];
    assert_eq!(existing["filter_id"], "ANe1Bmj5");
    assert_eq!(existing["criteria"]["from"], "spammer@junk.example");
    assert_eq!(existing["blocks_sender"], "spammer@junk.example");
    assert_eq!(existing["does"], json!(["delete it (move to Trash)"]));

    // Creating one: a standing rule, so the user sees exactly what it
    // matches and what it does.
    let args = json!({
        "account": "Work",
        "from": "billing@vendor.example",
        "subject": "Invoice",
        "has_attachment": true,
        "add_labels": ["Receipts"],
        "archive": true,
        "mark_read": true,
    });
    let answering = answer_next(&host, ConfirmationDecision::Approved);
    let created = call(&client, "create_filter", args.clone()).await;
    let request = answering.join().unwrap();
    assert_eq!(request.request.action, GuardedAction::Trash);
    assert_eq!(request.request.tool, "create_filter");
    assert!(
        request
            .request
            .summary
            .contains("from: billing@vendor.example")
    );
    assert_eq!(
        detail_of(&request, "Mail that matches"),
        "from: billing@vendor.example\nsubject contains: Invoice\nhas an attachment"
    );
    assert_eq!(
        detail_of(&request, "Will"),
        "apply the label \"Receipts\"\nskip the Inbox (archive it)\nmark it as read"
    );
    assert!(detail_of(&request, "Applies to").contains("from now on"));
    assert!(!is_error(&created), "{created}");
    let created = data(&created);
    assert_eq!(created["status"], "created");
    assert_eq!(created["filter"]["pending"], true);
    assert_eq!(
        created["filter"]["action"],
        json!({"add_labels": ["Receipts"], "remove_labels": ["INBOX", "UNREAD"]})
    );
    {
        let state = host.fake.state.lock();
        assert_eq!(state.filters.len(), 2);
        let spec = &state.filters[1].spec;
        assert_eq!(
            spec.criteria.from.as_deref(),
            Some("billing@vendor.example")
        );
        // The label went in by id.
        assert_eq!(spec.action.add_label_ids[0].as_str(), "Label_3");
    }

    // A deleting filter says so in plain words.
    let answering = answer_next(&host, ConfirmationDecision::Denied);
    let message = err(
        &client,
        "create_filter",
        json!({"account": "Work", "from": "grace@partner.example", "trash": true}),
    )
    .await;
    let request = answering.join().unwrap();
    assert!(message.contains("denied"));
    assert_eq!(detail_of(&request, "Will"), "delete it (move to Trash)");
    assert_eq!(host.fake.state.lock().filters.len(), 2);

    // Deleting one.
    let new_id = created["filter"]["filter_id"].as_str().unwrap().to_owned();
    let answering = answer_next(&host, ConfirmationDecision::Approved);
    let deleted = ok(
        &client,
        "delete_filter",
        json!({"account": "Work", "filter_id": new_id}),
    )
    .await;
    let request = answering.join().unwrap();
    assert_eq!(request.request.action, GuardedAction::DeleteLabel);
    assert!(
        request
            .request
            .summary
            .starts_with("Delete the Gmail filter")
    );
    assert!(detail_of(&request, "Mail that matches").contains("billing@vendor.example"));
    assert_eq!(deleted["status"], "deleted");
    assert_eq!(host.fake.state.lock().filters.len(), 1);
    assert!(
        err(
            &client,
            "delete_filter",
            json!({"account": "Work", "filter_id": new_id})
        )
        .await
        .contains("unknown filter")
    );

    // The policies apply.
    host.configure(|c| {
        c.trash = ActionPolicy::Deny;
        c.delete_label = ActionPolicy::Deny;
    });
    assert!(
        err(&client, "create_filter", args.clone())
            .await
            .contains("not allowed over MCP")
    );
    assert!(
        err(
            &client,
            "delete_filter",
            json!({"account": "Work", "filter_id": "ANe1Bmj5"})
        )
        .await
        .contains("not allowed over MCP")
    );
    assert_eq!(host.fake.state.lock().filters.len(), 1);
    assert!(host.broker.pending(Timestamp::now()).is_empty());

    // Audit: what it matches and does, by name.
    let audit = host.audit_log();
    let entry = audit
        .iter()
        .find(|e| e.tool == "create_filter" && e.outcome == AuditOutcome::Ok)
        .unwrap();
    assert!(entry.summary.contains("from: billing@vendor.example"));
    assert!(entry.summary.contains("skip the Inbox"));
}

#[tokio::test(flavor = "multi_thread")]
async fn filters_are_refused_plainly_where_the_account_has_none() {
    let host = TestHost::new();
    ask_everything(&host);
    let server = start(&host);
    let client = connect(&server).await;

    // An IMAP account: said in the app's own words, and nobody is asked to
    // approve something that cannot happen.
    host.fake.change(|s| s.imap_accounts.push(HOME));
    let accounts = ok(&client, "list_accounts", json!({})).await;
    assert_eq!(accounts["accounts"][0]["connection"], "gmail_api");
    assert!(accounts["accounts"][0].get("unavailable").is_none());
    assert_eq!(accounts["accounts"][1]["connection"], "imap");
    assert_eq!(
        accounts["accounts"][1]["unavailable"],
        json!(["filters", "gmail_label_colors"])
    );
    for (tool, args) in [
        ("list_filters", json!({"account": "ada@home.example"})),
        (
            "create_filter",
            json!({"account": "ada@home.example", "from": "a@b.example", "archive": true}),
        ),
        (
            "delete_filter",
            json!({"account": "ada@home.example", "filter_id": "x"}),
        ),
    ] {
        let message = err(&client, tool, args).await;
        assert!(
            message.starts_with("Not available for ada@home.example: "),
            "{tool}: {message}"
        );
        assert!(message.contains("IMAP"), "{tool}: {message}");
    }
    // Snooze and mute work there (they are labels).
    ok(
        &client,
        "snooze",
        json!({"account": "ada@home.example", "thread_ids": ["h-family"], "for_minutes": 60}),
    )
    .await;

    // A Gmail API account authorised before the settings scope existed.
    host.fake.change(|s| s.unscoped_accounts.push(WORK));
    let message = err(&client, "list_filters", json!({"account": "Work"})).await;
    assert!(message.contains("re-authorised in RumoMail"), "{message}");
    assert!(host.broker.pending(Timestamp::now()).is_empty());
    assert!(host.fake.state.lock().filters.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn create_filter_rejects_filters_that_make_no_sense() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    for (args, expected) in [
        (
            json!({"account": "Work", "archive": true}),
            "at least one condition",
        ),
        (
            json!({"account": "Work", "from": "a@b.example"}),
            "at least one action",
        ),
        (
            json!({"account": "Work", "from": "   ", "archive": true}),
            "at least one condition",
        ),
        (
            json!({"account": "Work", "from": "a@b.example", "larger_than_bytes": 1, "smaller_than_bytes": 2, "star": true}),
            "at most one of",
        ),
        (
            json!({"account": "Work", "from": "a@b.example", "add_labels": ["No such label"]}),
            "unknown label",
        ),
        // Trash, Inbox and the like have their own switches; Sent cannot be
        // filed into at all.
        (
            json!({"account": "Work", "from": "a@b.example", "add_labels": ["TRASH"]}),
            "cannot be given in add_labels",
        ),
        (
            json!({"account": "Work", "from": "a@b.example", "add_labels": ["Sent"]}),
            "cannot be given in add_labels",
        ),
        (
            json!({"account": "Work", "from": "a@b.example\r\nx", "archive": true}),
            "line breaks",
        ),
        // There is no way to create a forwarding filter.
        (
            json!({"account": "Work", "from": "a@b.example", "forward": "evil@example.com"}),
            "unknown field",
        ),
    ] {
        let message = err(&client, "create_filter", args.clone()).await;
        assert!(message.contains(expected), "{args}: {message}");
    }
    assert!(host.fake.state.lock().filters.is_empty());
}

// ---------------------------------------------------------------------------
// Contacts
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn contacts_are_listed_ranked_filtered_and_paged() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    // Mail the user sent: Grace is someone they write to.
    host.fake.change(|s| {
        for i in 0..2u64 {
            s.add_message(NewMessage {
                account: WORK,
                id: &format!("m-sent-{i}"),
                thread: "t-apollo",
                from: "Ada Lovelace <ada@work.example>",
                to: "Grace Hopper <grace@partner.example>",
                subject: "Re: Apollo launch plan",
                date: Timestamp::now().minus(Duration::from_secs(600 + i)),
                labels: &["SENT"],
                plain: Some("Will do."),
                html: None,
            });
        }
    });

    let result = call(&client, "list_contacts", json!({})).await;
    assert!(!is_error(&result), "{result}");
    // Display names are the senders' own words.
    assert!(is_untrusted(&result));
    let contacts = data(&result);
    let rows = contacts["contacts"].as_array().unwrap();
    let emails: Vec<&str> = rows.iter().map(|r| r["email"].as_str().unwrap()).collect();
    // Most frequent first (someone the user writes to outranks someone who
    // only wrote once); the user's own addresses and machine senders are not
    // contacts.
    let position = |email: &str| {
        emails
            .iter()
            .position(|e| *e == email)
            .unwrap_or_else(|| panic!("{email} is not listed in {emails:?}"))
    };
    assert!(position("grace@partner.example") < position("charles@work.example"));
    assert!(position("grace@partner.example") < position("mum@family.example"));
    assert!(!emails.contains(&"ada@work.example"));
    assert!(!emails.contains(&"noreply@github.example"));
    assert!(!emails.contains(&"billing@vendor.example"));
    let grace = &rows[position("grace@partner.example")];
    assert_eq!(grace["name"], "Grace Hopper");
    assert_eq!(grace["sent"], 2);
    assert_eq!(grace["received"], 2);
    assert_eq!(grace["accounts"], json!(["ada@work.example"]));
    assert!(grace["last_seen"].as_str().unwrap().ends_with('Z'));

    let with_bots = ok(&client, "list_contacts", json!({"include_automated": true})).await;
    let bot = with_bots["contacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["email"] == "noreply@github.example")
        .expect("listed on request");
    assert_eq!(bot["automated"], true);

    // Filter, scope, order.
    let found = ok(&client, "list_contacts", json!({"query": "hop"})).await;
    assert_eq!(found["contacts"].as_array().unwrap().len(), 1);
    assert_eq!(found["contacts"][0]["email"], "grace@partner.example");
    let home = ok(
        &client,
        "list_contacts",
        json!({"account": "ada@home.example", "order": "name"}),
    )
    .await;
    let names: Vec<&str> = home["contacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Bookshop", "Mum"]);
    assert!(
        err(&client, "list_contacts", json!({"order": "shoe size"}))
            .await
            .contains("invalid arguments")
    );

    // Paging: every contact exactly once.
    let total = with_bots["contacts"].as_array().unwrap().len();
    assert!(total >= 5);
    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..total + 1 {
        let mut args = json!({"include_automated": true, "limit": 2});
        if let Some(c) = &cursor {
            args["cursor"] = json!(c);
        }
        let page = ok(&client, "list_contacts", args).await;
        let rows = page["contacts"].as_array().unwrap();
        assert!(rows.len() <= 2);
        seen.extend(rows.iter().map(|r| r["email"].as_str().unwrap().to_owned()));
        match page.get("next_cursor").and_then(Value::as_str) {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!(seen.len(), total);
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), total);

    // The conversations with one of them.
    let threads = call(
        &client,
        "list_threads",
        json!({"contact": "Grace Hopper <GRACE@partner.example>"}),
    )
    .await;
    assert!(is_untrusted(&threads));
    let threads = data(&threads);
    assert_eq!(threads["threads"].as_array().unwrap().len(), 1);
    assert_eq!(threads["threads"][0]["thread_id"], "t-apollo");
    assert!(
        err(
            &client,
            "list_threads",
            json!({"contact": "not an address"})
        )
        .await
        .contains("not an e-mail address")
    );
    assert!(
        err(
            &client,
            "list_threads",
            json!({"contact": "grace@partner.example", "label": "INBOX"})
        )
        .await
        .contains("cannot be combined")
    );
}

fn grace_meta() -> rumomail_core::contacts::ContactMeta {
    rumomail_core::contacts::ContactMeta {
        email: "grace@partner.example".into(),
        company: Some("Partner Inc".into()),
        title: Some("Rear Admiral".into()),
        tags: vec!["partner".into(), "vip-ish".into()],
        notes: format!("Prefers calls. {}", "n".repeat(3_000)),
        fields: vec![rumomail_core::contacts::ContactField {
            key: "Timezone".into(),
            value: "ET".into(),
        }],
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn list_contacts_includes_crm_fields() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    host.fake.change(|s| {
        s.contact_meta
            .insert("grace@partner.example".into(), grace_meta());
    });
    let listed = ok(&client, "list_contacts", json!({})).await;
    let rows = listed["contacts"].as_array().unwrap();
    let grace = rows
        .iter()
        .find(|r| r["email"] == "grace@partner.example")
        .expect("grace listed");
    assert_eq!(
        grace["crm"],
        json!({
            "company": "Partner Inc",
            "title": "Rear Admiral",
            "tags": ["partner", "vip-ish"],
            "has_notes": true
        })
    );
    // Only people with a record carry one, and notes themselves are not
    // listed.
    assert!(rows.iter().filter(|r| r.get("crm").is_some()).count() == 1);
    assert!(!listed.to_string().contains("Prefers calls"));
}

#[tokio::test(flavor = "multi_thread")]
async fn list_contacts_orders_by_the_company_the_user_noted() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    let everyone = ok(&client, "list_contacts", json!({"order": "name"})).await;
    let emails: Vec<String> = everyone["contacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["email"].as_str().unwrap().to_owned())
        .collect();
    assert!(emails.len() >= 2, "{emails:?}");
    // The last by name gets a company: it moves to the front.
    let last = emails.last().unwrap().clone();
    host.fake.change(|s| {
        s.contact_meta.insert(
            last.clone(),
            rumomail_core::contacts::ContactMeta {
                email: last.clone(),
                company: Some("Aardvark Ltd".into()),
                ..Default::default()
            },
        );
    });
    let by_company = ok(&client, "list_contacts", json!({"order": "company"})).await;
    let rows = by_company["contacts"].as_array().unwrap();
    assert_eq!(rows[0]["email"], json!(last));
    assert_eq!(rows[0]["crm"]["company"], json!("Aardvark Ltd"));
    // People without a company follow, by name.
    let rest: Vec<&str> = rows[1..]
        .iter()
        .map(|r| r["email"].as_str().unwrap())
        .collect();
    assert_eq!(rest, emails[..emails.len() - 1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contact_tool_returns_meta_and_stats() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    host.fake.change(|s| {
        s.contact_meta
            .insert("grace@partner.example".into(), grace_meta());
    });
    let result = call(
        &client,
        "get_contact",
        json!({"email": "Grace Hopper <GRACE@partner.example>"}),
    )
    .await;
    assert!(!is_error(&result), "{result}");
    assert!(is_untrusted(&result));
    let grace = data(&result);
    assert_eq!(grace["email"], "grace@partner.example");
    assert_eq!(grace["name"], "Grace Hopper");
    assert_eq!(grace["crm"]["company"], "Partner Inc");
    assert_eq!(
        grace["crm"]["fields"],
        json!([{"key": "Timezone", "value": "ET"}])
    );
    let notes = grace["crm"]["notes"].as_str().unwrap();
    assert!(notes.starts_with("Prefers calls."));
    assert!(notes.chars().count() < 2_100, "notes are capped");
    assert_eq!(grace["stats"]["received"], 2);
    assert!(
        grace["stats"]["last_received"]
            .as_str()
            .unwrap()
            .ends_with('Z')
    );

    // Someone with no record and no mail: just the address and empty stats.
    let nobody = ok(&client, "get_contact", json!({"email": "nobody@x.example"})).await;
    assert_eq!(nobody["email"], "nobody@x.example");
    assert!(nobody.get("crm").is_none());
    assert_eq!(nobody["stats"]["received"], 0);
    assert!(
        err(&client, "get_contact", json!({"email": "not an address"}))
            .await
            .contains("not an e-mail address")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contact_requires_read_permission() {
    use rumomail_core::mcp::ToolAccess;
    assert_eq!(
        catalog::access(catalog::GET_CONTACT),
        Some(ToolAccess::Read)
    );
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    // A read: allowed in read-only mode…
    host.configure(|c| c.read_only = true);
    ok(
        &client,
        "get_contact",
        json!({"email": "grace@partner.example"}),
    )
    .await;
    // …and audited like every other tool.
    assert!(
        host.audit_log()
            .iter()
            .any(|e| e.tool == catalog::GET_CONTACT)
    );
    // The policy refuses it like any read once the server is off.
    let off = rumomail_core::mcp::McpConfig {
        enabled: false,
        ..Default::default()
    };
    assert!(matches!(
        off.verdict(ToolAccess::Read),
        rumomail_core::mcp::PolicyVerdict::Deny(_)
    ));
}

// ---------------------------------------------------------------------------
// Unsubscribe
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn unsubscribe_always_asks_in_the_app_whatever_the_policy() {
    let host = TestHost::new();
    seed_lists(&host);
    let server = start(&host);
    let client = connect(&server).await;
    // `TestHost::new` allows sending without asking. Unsubscribing still
    // asks: the service contract makes it an explicit user action.
    assert_eq!(host.config.lock().send, ActionPolicy::Allow);
    host.configure(|c| c.confirmation_wait_secs = 20);

    // The read tools say that (and how) a message can be unsubscribed from,
    // without handing out the sender's link.
    let message = call(
        &client,
        "get_message",
        json!({"account": "Work", "message_id": "m-list-oneclick"}),
    )
    .await;
    assert_eq!(data(&message)["message"]["unsubscribe"], "one_click");
    assert!(!message.to_string().contains("lists.shop.example"));

    let args = json!({"account": "Work", "message_id": "m-list-oneclick"});
    let answering = answer_next(&host, ConfirmationDecision::Denied);
    let refused = err(&client, "unsubscribe", args.clone()).await;
    let request = answering.join().unwrap();
    assert!(refused.contains("denied"), "{refused}");
    assert_eq!(request.request.action, GuardedAction::Send);
    assert_eq!(request.request.tool, "unsubscribe");
    assert_eq!(
        request.request.summary,
        "Unsubscribe ada@work.example from mail sent by The Shop <offers@shop.example>"
    );
    // Where the request goes comes from the stored headers.
    assert!(detail_of(&request, "This sends").contains("one request to lists.shop.example"));
    assert_eq!(detail_of(&request, "Message"), "Winter offers");
    assert!(host.fake.state.lock().unsubscribed.is_empty());

    let answering = answer_next(&host, ConfirmationDecision::Approved);
    let done = call(&client, "unsubscribe", args.clone()).await;
    answering.join().unwrap();
    assert!(!is_error(&done), "{done}");
    assert_eq!(data(&done)["status"], "unsubscribed");
    assert_eq!(
        host.fake.state.lock().unsubscribed,
        vec![MessageId::new("m-list-oneclick")]
    );

    // A mailto target: an e-mail leaves, and the user is told to whom.
    let answering = answer_next(&host, ConfirmationDecision::Approved);
    let mailed = ok(
        &client,
        "unsubscribe",
        json!({"account": "Work", "message_id": "m-list-mail"}),
    )
    .await;
    let request = answering.join().unwrap();
    assert_eq!(mailed["status"], "mail_queued");
    assert_eq!(
        detail_of(&request, "This sends"),
        "an unsubscribe e-mail from ada@work.example to leave@club.example"
    );

    // A web page only: nothing an agent can do, and the user is not asked
    // to approve a call that would do nothing.
    let page = err(
        &client,
        "unsubscribe",
        json!({"account": "Work", "message_id": "m-list-page"}),
    )
    .await;
    assert!(
        page.contains("only offers an unsubscribe web page"),
        "{page}"
    );
    assert!(!page.contains("prefs?id=9"));
    // Ordinary mail offers nothing.
    let nothing = err(
        &client,
        "unsubscribe",
        json!({"account": "Work", "message_id": "m-apollo-1"}),
    )
    .await;
    assert!(
        nothing.contains("offers no way to unsubscribe"),
        "{nothing}"
    );
    assert!(host.broker.pending(Timestamp::now()).is_empty());
    assert_eq!(host.fake.state.lock().unsubscribed.len(), 2);

    // An unanswered request is pending, never performed.
    host.fake.state.lock().unsubscribed.clear();
    host.configure(|c| c.confirmation_wait_secs = 0);
    let pending = ok(&client, "unsubscribe", args.clone()).await;
    assert_eq!(pending["status"], "pending_confirmation");
    assert!(host.fake.state.lock().unsubscribed.is_empty());
    host.broker.deny_all(Timestamp::now());

    // "Never send" and read-only refuse it outright.
    host.configure(|c| c.send = ActionPolicy::Deny);
    assert!(
        err(&client, "unsubscribe", args.clone())
            .await
            .contains("not allowed over MCP")
    );
    host.configure(|c| {
        c.send = ActionPolicy::Allow;
        c.read_only = true;
    });
    assert!(
        err(&client, "unsubscribe", args.clone())
            .await
            .contains("read-only")
    );
    assert!(host.fake.state.lock().unsubscribed.is_empty());
    assert!(host.broker.pending(Timestamp::now()).is_empty());

    // The audit trail names the method and the destination host, not the
    // link.
    let audit = host.audit_log();
    let entry = audit
        .iter()
        .find(|e| e.tool == "unsubscribe" && e.outcome == AuditOutcome::Ok)
        .unwrap();
    assert_eq!(
        entry.summary,
        "message=m-list-oneclick method=one_click to=lists.shop.example"
    );
    assert!(!serde_json::to_string(&audit).unwrap().contains("abc123"));
}

// ---------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------

/// A sign-in code mail whose code is in the subject as well, a reply draft
/// to it, that draft scheduled, and a failed send of another reply: every
/// place a new tool could echo mail text from.
async fn seed_code_everywhere(host: &TestHost, client: &Client) {
    host.fake.change(|s| {
        s.add_message(NewMessage {
            account: WORK,
            id: "m-otp-subject",
            thread: "t-otp-subject",
            from: "Bank <login@bank.example>",
            to: "ada@work.example",
            subject: &format!("{OTP} is your login code"),
            date: Timestamp::now().minus(Duration::from_secs(30)),
            labels: &["INBOX", "UNREAD"],
            plain: Some(&format!("Use login code {OTP} to sign in.")),
            html: None,
        });
        s.messages.last_mut().unwrap().message.unsubscribe = UnsubscribeInfo::parse(
            "<https://bank.example/unsubscribe>",
            Some("List-Unsubscribe=One-Click"),
        );
    });
    let reply = call(
        client,
        "create_draft",
        json!({"account": "Work", "reply_to_message_id": "m-otp-subject", "body": "Thanks."}),
    )
    .await;
    assert!(!is_error(&reply), "{reply}");
    assert!(!reply.to_string().contains(OTP), "create_draft: {reply}");
    let scheduled_id = data(&reply)["draft"]["draft_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let other = data(
        &call(
            client,
            "create_draft",
            json!({"account": "Work", "reply_to_message_id": "m-otp-subject", "body": "Again."}),
        )
        .await,
    )["draft"]["draft_id"]
        .as_str()
        .unwrap()
        .to_owned();
    host.fake.change(|s| {
        s.add_mutation(
            WORK,
            Mutation::SendScheduled {
                draft_id: DraftId::new(scheduled_id),
                send_at: in_hours(5),
            },
            None,
        );
        s.add_mutation(
            WORK,
            Mutation::SendDraft {
                draft_id: DraftId::new(other),
                not_before: Timestamp::now(),
            },
            Some("HTTP 400: rejected"),
        );
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn no_tool_surfaces_a_one_time_code_by_default() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    seed_code_everywhere(&host, &client).await;
    let drafts: Vec<String> = host
        .fake
        .state
        .lock()
        .drafts
        .iter()
        .map(|d| d.id.to_string())
        .collect();
    let failed_send = host.fake.state.lock().mutations[1].id.0;
    // The drafts really do carry the code (their subject is the mail's).
    assert!(
        host.fake
            .state
            .lock()
            .drafts
            .iter()
            .all(|d| d.subject.contains(OTP))
    );

    // Every tool in the table, aimed at the mail with the code. Nothing is
    // approved in the "app": tools that ask return pending or run under the
    // permissive test policy, and none of it may show the code.
    host.configure(|c| c.confirmation_wait_secs = 0);
    let calls: Vec<(&str, Value)> = vec![
        ("list_accounts", json!({})),
        ("list_labels", json!({})),
        ("list_threads", json!({"limit": 50})),
        ("list_threads", json!({"contact": "login@bank.example"})),
        ("get_contact", json!({"email": "login@bank.example"})),
        ("search_threads", json!({"query": "login"})),
        (
            "search_threads",
            json!({"query": "login", "remote": true, "account": "Work"}),
        ),
        (
            "get_thread",
            json!({"account": "Work", "thread_id": "t-otp-subject"}),
        ),
        (
            "get_message",
            json!({"account": "Work", "message_id": "m-otp-subject"}),
        ),
        (
            "get_attachment",
            json!({"account": "Work", "message_id": "m-invoice", "part_id": "3"}),
        ),
        ("sync_now", json!({})),
        ("list_contacts", json!({"include_automated": true})),
        ("list_outbox", json!({})),
        ("list_filters", json!({"account": "Work"})),
        (
            "create_draft",
            json!({"account": "Work", "reply_to_message_id": "m-otp-subject", "body": "x", "reply_all": true}),
        ),
        (
            "update_draft",
            json!({"account": "Work", "draft_id": drafts[0], "body": "Thanks again."}),
        ),
        (
            "modify_labels",
            json!({"account": "Work", "thread_ids": ["t-otp-subject"], "add": ["Projects"]}),
        ),
        (
            "mark_read",
            json!({"account": "Work", "thread_ids": ["t-otp-subject"]}),
        ),
        (
            "mark_unread",
            json!({"account": "Work", "thread_ids": ["t-otp-subject"]}),
        ),
        (
            "star",
            json!({"account": "Work", "thread_ids": ["t-otp-subject"]}),
        ),
        ("create_label", json!({"account": "Work", "name": "Codes"})),
        (
            "set_label_color",
            json!({"account": "Work", "label": "Codes", "color": "#112233"}),
        ),
        (
            "mute",
            json!({"account": "Work", "thread_ids": ["t-otp-subject"]}),
        ),
        (
            "snooze",
            json!({"account": "Work", "thread_ids": ["t-otp-subject"], "for_minutes": 30}),
        ),
        ("list_threads", json!({"label": "Snoozed"})),
        ("list_threads", json!({"label": "Muted"})),
        (
            "unsnooze",
            json!({"account": "Work", "thread_ids": ["t-otp-subject"]}),
        ),
        (
            "schedule_send",
            json!({"account": "Work", "draft_id": drafts[0], "send_at": rfc3339(in_hours(8))}),
        ),
        ("list_outbox", json!({"account": "Work"})),
        ("list_waiting", json!({"older_than_days": 0})),
        (
            "cancel_scheduled",
            json!({"account": "Work", "draft_id": drafts[0]}),
        ),
        ("retry_mutation", json!({"mutation_id": failed_send})),
        (
            "send_draft",
            json!({"account": "Work", "draft_id": drafts[0]}),
        ),
        (
            "reply",
            json!({"account": "Work", "message_id": "m-otp-subject", "body": "ok"}),
        ),
        (
            "send_message",
            json!({"account": "Work", "to": ["a@b.example"], "subject": "s", "body": "b"}),
        ),
        (
            "unsubscribe",
            json!({"account": "Work", "message_id": "m-otp-subject"}),
        ),
        (
            "create_filter",
            json!({"account": "Work", "from": "login@bank.example", "archive": true}),
        ),
        (
            "delete_filter",
            json!({"account": "Work", "filter_id": "local:filter-1"}),
        ),
        (
            "archive",
            json!({"account": "Work", "thread_ids": ["t-otp-subject"]}),
        ),
        (
            "trash",
            json!({"account": "Work", "thread_ids": ["t-otp-subject"]}),
        ),
        ("delete_label", json!({"account": "Work", "label": "Codes"})),
    ];
    // Every tool in the table is exercised.
    for (name, _) in catalog::all() {
        assert!(
            calls.iter().any(|(tool, _)| *tool == name),
            "{name} is not covered"
        );
    }
    let mut everything = String::new();
    for (tool, args) in &calls {
        let result = call(&client, tool, args.clone()).await;
        let text = result.to_string();
        assert!(
            !text.contains(OTP),
            "{tool} {args} surfaced a one-time code: {text}"
        );
        everything.push_str(&text);
    }
    // The mail was readable, with the code replaced.
    assert!(everything.contains(REDACTED_CODE));
    assert!(everything.contains("is your login code"));
    assert!(everything.contains("one_time_code_hidden"));
    // The tools did run (this is not a wall of errors).
    assert_eq!(
        host.sent().len(),
        4,
        "send_draft, retry, reply, send_message"
    );
    // And the audit trail holds no code either, although it records the
    // subject of outgoing mail.
    let audit = serde_json::to_string(&host.audit_log()).unwrap();
    for entry in host.audit_log() {
        assert!(
            !entry.summary.contains(OTP),
            "the audit trail holds a code: {} {}",
            entry.tool,
            entry.summary.replace(OTP, "<CODE>")
        );
    }
    assert!(!audit.contains(OTP), "the audit trail holds a code");
    assert!(audit.contains("is your login code"));

    // A client that guesses a code can search for it (that query is its own
    // text, and is audited as such) but is not shown it.
    let guessed = call(&client, "search_threads", json!({"query": OTP})).await;
    assert!(!is_error(&guessed), "{guessed}");
    assert!(!guessed.to_string().contains(OTP));

    // Only the user's explicit setting exposes codes.
    host.configure(|c| c.expose_one_time_codes = true);
    let shown = call(
        &client,
        "get_thread",
        json!({"account": "Work", "thread_id": "t-otp-subject"}),
    )
    .await;
    assert!(shown.to_string().contains(OTP));
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_details_and_credentials_are_not_reachable() {
    let host = TestHost::new();
    let server = start(&host);
    let client = connect(&server).await;
    // An IMAP account, as the store holds it: server settings and the login
    // name are in the account row, the app password is in the Keychain.
    host.fake.change(|s| {
        s.accounts[1].connection = Connection::ImapSmtp {
            settings: ServerSettings {
                provider: MailProvider::Other,
                imap: ServerEndpoint::tls("imap.secret-host.example", 993),
                smtp: ServerEndpoint::tls("smtp.secret-host.example", 465),
                username: "login-name-7731".into(),
                auth: Default::default(),
            },
        };
        s.imap_accounts.push(HOME);
    });
    assert_eq!(
        host.fake.state.lock().accounts[1].connection.kind(),
        ConnectionKind::ImapSmtp
    );

    let mut everything = serde_json::to_string(&client.list_all_tools().await.unwrap()).unwrap();
    for (tool, args) in [
        ("list_accounts", json!({})),
        ("list_labels", json!({})),
        ("sync_now", json!({})),
        ("list_outbox", json!({})),
        ("list_contacts", json!({})),
        ("list_filters", json!({"account": "ada@home.example"})),
    ] {
        everything.push_str(&call(&client, tool, args).await.to_string());
    }
    let accounts = ok(&client, "list_accounts", json!({})).await;
    let home = &accounts["accounts"][1];
    assert_eq!(home["connection"], "imap");
    // Exactly these keys: nothing about servers, logins or secrets.
    let mut keys: Vec<&str> = home
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "color",
            "connection",
            "email",
            "id",
            "identities",
            "inbox_unread",
            "name",
            "signed_in",
            "sync",
            "unavailable"
        ]
    );
    let lower = everything.to_lowercase();
    for secret in [
        "secret-host",
        "login-name-7731",
        "app password",
        "app_password",
        "refresh_token",
        "access_token",
        "rumomail_mcp_",
    ] {
        assert!(!lower.contains(secret), "{secret} appears in a result");
    }
    assert!(!everything.contains(TOKEN));
}

// ---------------------------------------------------------------------------
// Permissions, for the whole table
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn with_default_settings_every_outbound_or_destructive_addition_asks_first() {
    let host = TestHost::new();
    // The settings a user starts with (plus "enabled").
    host.configure(|c| {
        *c = rumomail_core::mcp::McpConfig {
            enabled: true,
            rate_limit_per_minute: 0,
            confirmation_wait_secs: 0,
            ..Default::default()
        };
    });
    seed_lists(&host);
    let server = start(&host);
    let client = connect(&server).await;
    let draft_id = draft_to_grace(&client).await;
    let failed_send = host.fake.change(|s| {
        s.filters.push(Filter {
            account_id: WORK,
            id: FilterId::new("f-1"),
            spec: FilterSpec::block_sender("x@y.example").unwrap(),
        });
        s.add_mutation(
            WORK,
            Mutation::SendDraft {
                draft_id: DraftId::new(draft_id.clone()),
                not_before: Timestamp::now(),
            },
            Some("HTTP 400"),
        )
    });
    for (tool, args) in [
        (
            "schedule_send",
            json!({"account": "Work", "draft_id": draft_id, "send_at": rfc3339(in_hours(4))}),
        ),
        ("retry_mutation", json!({"mutation_id": failed_send.0})),
        (
            "unsubscribe",
            json!({"account": "Work", "message_id": "m-list-oneclick"}),
        ),
        (
            "create_filter",
            json!({"account": "Work", "from": "a@b.example", "trash": true}),
        ),
        (
            "delete_filter",
            json!({"account": "Work", "filter_id": "f-1"}),
        ),
    ] {
        let result = ok(&client, tool, args).await;
        assert_eq!(result["status"], "pending_confirmation", "{tool}: {result}");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("Nothing has been done yet")
        );
    }
    {
        let state = host.fake.state.lock();
        assert!(state.sent.is_empty());
        assert!(state.retried.is_empty());
        assert!(state.unsubscribed.is_empty());
        assert_eq!(state.filters.len(), 1);
        assert_eq!(state.mutations.len(), 1, "nothing was scheduled");
    }
    let pending = host.broker.pending(Timestamp::now());
    assert_eq!(pending.len(), 5);
    assert!(
        host.audit_log()
            .iter()
            .filter(|e| e.outcome == AuditOutcome::ConfirmationPending)
            .count()
            == 5
    );
    // A made-up confirmation id opens nothing.
    let message = err(
        &client,
        "unsubscribe",
        json!({"account": "Work", "message_id": "m-list-oneclick", "confirmation_id": "cnf_made_up"}),
    )
    .await;
    assert!(message.contains("Unknown or expired confirmation_id"));
    // Nor does another call's approval.
    let other = pending
        .iter()
        .find(|r| r.request.tool == "create_filter")
        .unwrap();
    assert!(
        host.broker
            .resolve(&other.id, ConfirmationDecision::Approved, Timestamp::now())
    );
    let message = err(
        &client,
        "unsubscribe",
        json!({"account": "Work", "message_id": "m-list-oneclick", "confirmation_id": other.id}),
    )
    .await;
    assert!(message.contains("different request"), "{message}");
    assert!(host.fake.state.lock().unsubscribed.is_empty());
}

/// On a plain IMAP account a label is a folder and the folder is the only
/// place its mail is: the approval says where that mail goes instead of
/// "they only lose the label".
#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_label_says_what_happens_to_the_mail_on_each_kind_of_account() {
    let host = TestHost::new();
    ask_everything(&host);
    let server = start(&host);
    let client = connect(&server).await;

    // Gmail (API or IMAP): labels are labels.
    let approver = answer_next(&host, ConfirmationDecision::Denied);
    call(
        &client,
        "delete_label",
        json!({"account": "ada@home.example", "label": "Family"}),
    )
    .await;
    let shown = approver.join().unwrap();
    let kept = detail_of(&shown, "Conversations");
    assert!(kept.contains("only lose the label"), "{kept}");

    host.fake.change(|s| {
        s.imap_accounts.push(HOME);
        s.plain_imap_accounts.push(HOME);
    });
    let approver = answer_next(&host, ConfirmationDecision::Denied);
    call(
        &client,
        "delete_label",
        json!({"account": "ada@home.example", "label": "Family"}),
    )
    .await;
    let shown = approver.join().unwrap();
    let kept = detail_of(&shown, "Conversations");
    assert!(
        kept.contains("moved to the Archive folder") && !kept.contains("only lose the label"),
        "{kept}"
    );
}
