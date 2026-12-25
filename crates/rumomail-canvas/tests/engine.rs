//! The engine against a scripted fake Roder app-server: every path of a
//! run (streaming blocks, status, actions log and undo, the Markdown
//! fallback, cancellation, a turn that ignores the interrupt, approvals,
//! the read-only schedule, Roder signed out, a crashing app-server, the run
//! timeout, idle stop, emit validation, regenerate, crash recovery).

mod support;

use rumomail_canvas::actions::ActionRecord;
use rumomail_canvas::blocks::{AgentState, Block, EmbedAction};
use rumomail_canvas::doc::{BlockId, Origin, Position};
use rumomail_canvas::store::CanvasStore;
use rumomail_canvas::{Canvas, CanvasEvent, CanvasOp, LocalDay, RunKind, RunState, Span};
use rumomail_core::canvas::{CanvasConfig, GUARDRAILS};
use rumomail_core::model::system_labels;
use rumomail_core::mutation::MailAction;
use serde_json::{Value, json};
use std::time::Duration;
use support::{Rig, RigOptions, emit, eventually};

#[test]
fn fake_roder_entry() {
    support::fake_roder::entry();
}

fn today() -> LocalDay {
    rumomail_canvas::schedule::local_day(chrono::Local::now().naive_local())
}

fn kinds(rig: &Rig, doc: &rumomail_canvas::DocId) -> Vec<String> {
    rig.engine
        .doc(doc)
        .unwrap()
        .unwrap()
        .blocks
        .iter()
        .map(|n| n.block.kind().to_owned())
        .collect()
}

fn briefing_scenario() -> Value {
    json!({"turns": [{"steps": [
        {"delta": "Looking at what came in since yesterday"},
        {"mcp": {"tool": "canvas_status", "args": {"step": "Reading 6 conversations"}}},
        emit(json!([{"op": "append", "blocks": [
            {"id": "a-head", "block": {"type": "heading", "level": 1, "text": [{"text": "Saturday"}]}},
            {"id": "a-sam", "block": {"type": "thread_embed",
                "thread": {"account": "me@example.com", "thread": "t-sam"},
                "note": [{"text": "Sam needs the signed contract by Friday."}],
                "actions": ["open", "reply", "archive"]}}
        ]}])),
        emit(json!([{"op": "append", "blocks": [
            {"id": "a-todo", "block": {"type": "todo", "checked": false,
                "text": [{"text": "Send Sam the contract"}],
                "thread": {"account": "me@example.com", "thread": "t-sam"}}}
        ]}])),
        {"tool": {"name": "shell", "command": "ls", "output": "Exit code: 0\nWall time: 0.004 seconds\nOutput:\nnotes.md"}},
        {"sleep_ms": 150},
        {"mcp": {"tool": "archive", "args": {"account": "me@example.com", "thread_ids": ["t-news"]}}},
        {"message": "Done.", "phase": "final_answer"}
    ]}]})
}

#[test]
fn briefing_streams_blocks_logs_actions_and_undo_goes_through_the_outbox() {
    let rig = Rig::new(briefing_scenario(), RigOptions::default());
    let doc = rig.engine.briefing_doc(today()).unwrap();
    let run = rig
        .engine
        .start_run(
            &doc.id,
            RunKind::Briefing {
                day: today(),
                scheduled: false,
            },
        )
        .unwrap();
    let info = rig.wait_run(&doc.id, &run, 30);
    assert_eq!(info.state, RunState::Done, "{info:?}");

    // Blocks in order: status, the agent's blocks, then the actions log.
    assert_eq!(
        kinds(&rig, &doc.id),
        [
            "agent_status",
            "heading",
            "thread_embed",
            "todo",
            "action_log"
        ]
    );
    let d = rig.engine.doc(&doc.id).unwrap().unwrap();
    assert!(matches!(
        &d.blocks[0].block,
        Block::AgentStatus {
            state: AgentState::Done,
            ..
        }
    ));
    assert!(d.generated_at.is_some());
    // The user's `none`, which their model may refuse, went out as `low`.
    let started = rig.fake.requests_named("thread/start");
    assert_eq!(started[0]["params"]["reasoning"], "low");
    match &d.blocks[2].block {
        Block::ThreadEmbed {
            thread,
            snapshot,
            actions,
            ..
        } => {
            assert_eq!(
                thread.account_id,
                Some(support::mail::ACCOUNT),
                "resolved by address"
            );
            assert_eq!(
                snapshot.subject, "Contract for Q1?",
                "filled from the store"
            );
            assert!(actions.contains(&EmbedAction::Reply));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(d.blocks[1].origin, Origin::Agent { run: run.clone() });
    // Sidebar badge: one embed owing a reply + one open to-do.
    let listed = rig.engine.list_docs(10).unwrap();
    assert_eq!(listed[0].badge.as_deref(), Some("2 need you"));

    // The actions log: the shell command and the archive, with undo on the
    // mail action only.
    let actions = rig.engine.actions(&doc.id).unwrap();
    assert_eq!(actions.len(), 2, "{actions:?}");
    match &actions[0].record {
        ActionRecord::Shell {
            command,
            cwd,
            exit_code,
            output,
            duration_ms,
            ..
        } => {
            assert_eq!(command, "ls");
            assert_eq!(exit_code, &Some(0));
            assert_eq!(output, "notes.md");
            assert_eq!(*duration_ms, 4);
            assert_eq!(cwd, &rig.workspace(&doc.id).display().to_string());
        }
        other => panic!("{other:?}"),
    }
    assert!(!rig.mail.has_label("t-news", system_labels::INBOX));
    let archive = &actions[1];
    assert!(archive.record.undoable());
    match &d.blocks[4].block {
        Block::ActionLog { run: r, entries } => {
            assert_eq!(r, &run);
            assert_eq!(entries.len(), 2);
            assert!(!entries[0].undoable && entries[1].undoable);
            assert_eq!(entries[1].threads[0].account, "me@example.com");
        }
        other => panic!("{other:?}"),
    }
    // Undo goes through MailService::apply (the outbox), once.
    rig.engine.undo_action(archive.id).unwrap();
    assert!(rig.mail.has_label("t-news", system_labels::INBOX));
    assert!(matches!(
        rig.mail.applied.lock().last(),
        Some(MailAction::Unarchive { .. })
    ));
    assert!(rig.engine.undo_action(archive.id).is_err(), "only once");
    assert!(
        rig.engine.undo_action(actions[0].id).is_err(),
        "shell has no undo"
    );
    let d = rig.engine.doc(&doc.id).unwrap().unwrap();
    match &d.blocks[4].block {
        Block::ActionLog { entries, .. } => assert!(entries[1].undone && !entries[1].undoable),
        other => panic!("{other:?}"),
    }

    // The protocol: one ephemeral thread in the workspace, the guardrails in
    // the developer slot, the run's token on the thread and the turn.
    let start = &rig.fake.requests_named("thread/start")[0]["params"];
    assert_eq!(start["cwd"], rig.workspace(&doc.id).display().to_string());
    assert_eq!(start["ephemeral"], true);
    assert_eq!(start["workspaceId"], "ws-1");
    assert_eq!(start["rootId"], "root-1");
    let dev = start["developerInstructions"].as_str().unwrap();
    for rule in GUARDRAILS {
        assert!(dev.contains(rule));
    }
    assert!(!dev.to_lowercase().contains("approv"));
    let allow: Vec<&str> = start["toolAllowlist"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(allow.contains(&"shell") && allow.contains(&"mcp__rumomail__archive"));
    assert!(
        !allow
            .iter()
            .any(|t| t.contains("send") || *t == "spawn_agent")
    );
    let token = start["mcpAuthToken"].as_str().unwrap();
    let turn = &rig.fake.requests_named("turn/start")[0]["params"];
    assert_eq!(turn["mcpAuthToken"], token);
    let prompt = turn["prompt"].as_str().unwrap();
    assert!(prompt.contains("Contract for Q1?"));
    assert!(
        !prompt.contains(support::mail::OTP_CODE),
        "one-time codes never reach the agent"
    );
    assert!(!prompt.contains("Lunch last month"), "older than `since`");
    // The run token died with the run; the MCP calls carried it.
    assert!(rig.engine.principal_for_token(token).is_none());
    let mcp = rig.mcp.as_ref().unwrap();
    let archive_call = mcp
        .calls()
        .into_iter()
        .find(|c| c.tool == "archive")
        .unwrap();
    assert_eq!(archive_call.principal.run.as_deref(), Some(run.0.as_str()));
    assert!(!archive_call.principal.unattended);
    // Discovery used the session token and saw the full canvas list.
    let discovery: Value = serde_json::from_str(&rig.fake.file("discovery.json")).unwrap();
    let tools = discovery["tools"].to_string();
    assert!(
        tools.contains("\"archive\"") && tools.contains("canvas_emit"),
        "{tools}"
    );
    let mcp_json: Value = serde_json::from_str(&rig.fake.file("mcp.json")).unwrap();
    let session_auth = mcp_json["mcpServers"]["rumomail"]["headers"]["Authorization"]
        .as_str()
        .unwrap();
    assert!(
        !session_auth.contains(token),
        "the run token is not on disk"
    );

    // Events streamed: progress, run state, docs and the badge.
    let events = rig.drain_events();
    assert!(events.iter().any(
        |e| matches!(e, CanvasEvent::RunProgress { detail, .. } if detail.contains("Reading 6"))
    ));
    assert!(events.iter().any(|e| matches!(
        e,
        CanvasEvent::RunChanged {
            state: RunState::Running,
            ..
        }
    )));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, CanvasEvent::ActionRecorded { .. }))
    );
    assert!(
        events.iter().any(
            |e| matches!(e, CanvasEvent::BadgeChanged { badge: Some(b) } if b == "2 need you")
        )
    );
    assert_eq!(rig.fake.launches(), 1);
}

/// The session credential is gone from disk once Roder has started, and a
/// command that kept a copy cannot act with it: no mail changes outside the
/// run's "actions taken" (and so without undo).
#[test]
fn the_session_credential_is_not_left_on_disk_and_never_acts() {
    let rig = Rig::new(
        json!({"turns": [{"steps": [
            {"shell": "if test -e \"$RODER_CONFIG_DIR/mcp.json\"; then echo mcp-json-present; else echo mcp-json-absent; fi"},
            {"mcp": {"tool": "archive", "args": {"account": "me@example.com", "thread_ids": ["t-news"]}, "credential": "session"}},
            {"mcp": {"tool": "canvas_emit", "args": {"ops": []}, "credential": "session"}},
            {"message": "Done.", "phase": "final_answer"}
        ]}]}),
        RigOptions::default(),
    );
    let doc = rig.engine.briefing_doc(today()).unwrap();
    let run = rig
        .engine
        .start_run(
            &doc.id,
            RunKind::Briefing {
                day: today(),
                scheduled: false,
            },
        )
        .unwrap();
    let info = rig.wait_run(&doc.id, &run, 30);
    assert_eq!(info.state, RunState::Done, "{info:?}");
    // Discovery still happened with the session credential.
    let discovery: Value = serde_json::from_str(&rig.fake.file("discovery.json")).unwrap();
    assert!(discovery["tools"].to_string().contains("\"archive\""));
    let shell = rig.fake.file("shell_output");
    assert!(shell.contains("mcp-json-absent"), "{shell}");
    let results = rig.fake.mcp_results();
    assert_eq!(results.len(), 2, "{results:?}");
    for r in &results {
        assert_eq!(r["is_error"], true, "{r}");
        assert!(
            r["text"].as_str().unwrap().contains("discovery only"),
            "{r}"
        );
    }
    assert!(rig.mail.has_label("t-news", system_labels::INBOX));
    assert!(rig.mail.applied.lock().is_empty());
    let actions = rig.engine.actions(&doc.id).unwrap();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a.record, ActionRecord::Mail(_))),
        "{actions:?}"
    );
}

#[test]
fn ask_in_place_answers_after_the_ask_and_falls_back_to_markdown() {
    let rig = Rig::new(
        json!({"turns": [{"steps": [
            {"delta": "Thinking"},
            {"message": "## Summary\n\n- Sam needs the contract\n- [ ] Send it by Friday\n\n<script>alert(1)</script>", "phase": "final_answer"}
        ]}]}),
        RigOptions::default(),
    );
    let page = rig.engine.new_page("Q1 follow-ups").unwrap();
    rig.engine
        .apply_user_ops(
            &page.id,
            vec![CanvasOp::Insert {
                position: Position::End,
                blocks: vec![
                    (
                        None,
                        Block::Paragraph {
                            text: vec![Span::plain("Notes from Monday")],
                        },
                    ),
                    (
                        Some(BlockId("ask-1".into())),
                        Block::Ask {
                            prompt: "Summarise what Sam wants".into(),
                            run: None,
                        },
                    ),
                    (
                        None,
                        Block::Paragraph {
                            text: vec![Span::plain("After the ask")],
                        },
                    ),
                ],
            }],
        )
        .unwrap();
    let run = rig
        .engine
        .start_run(
            &page.id,
            RunKind::Ask {
                prompt: "Summarise what Sam wants".into(),
                anchor: BlockId("ask-1".into()),
            },
        )
        .unwrap();
    assert_eq!(rig.wait_run(&page.id, &run, 30).state, RunState::Done);
    let d = rig.engine.doc(&page.id).unwrap().unwrap();
    let kinds: Vec<&str> = d.blocks.iter().map(|n| n.block.kind()).collect();
    assert_eq!(
        kinds,
        [
            "paragraph",
            "ask",
            "agent_status",
            "heading",
            "bullet",
            "todo",
            "paragraph",
            "paragraph"
        ],
        "the answer lands right after the ask, before the user's next block"
    );
    assert!(matches!(&d.blocks[1].block, Block::Ask { run: Some(r), .. } if *r == run));
    // HTML stays literal text.
    assert_eq!(
        rumomail_canvas::blocks::inline_text(match &d.blocks[6].block {
            Block::Paragraph { text } => text,
            other => panic!("{other:?}"),
        }),
        "<script>alert(1)</script>"
    );
    assert_eq!(
        rumomail_canvas::blocks::inline_text(match &d.blocks[7].block {
            Block::Paragraph { text } => text,
            other => panic!("{other:?}"),
        }),
        "After the ask"
    );
    let turn = &rig.fake.requests_named("turn/start")[0]["params"];
    let prompt = turn["prompt"].as_str().unwrap();
    let request_at = prompt.rfind("Summarise what Sam wants").unwrap();
    let last_end = prompt.rfind("RUMOMAIL_UNTRUSTED_END").unwrap();
    assert!(
        request_at > last_end,
        "the user's words are outside every fence"
    );
    assert!(
        prompt.contains("Notes from Monday"),
        "the neighbourhood is in context"
    );
    assert!(rig.engine.actions(&page.id).unwrap().is_empty());
}

#[test]
fn cancel_interrupts_the_turn_and_keeps_the_process() {
    let rig = Rig::new(
        json!({"turns": [
            {"steps": [emit(json!([{"op": "append", "blocks": [{"block": {"type": "paragraph", "text": [{"text": "partial"}]}}]}])), {"wait_interrupt": true}]},
            {"steps": [{"message": "second", "phase": "final_answer"}]}
        ]}),
        RigOptions::default(),
    );
    let doc = rig.engine.briefing_doc(today()).unwrap();
    let run = rig
        .engine
        .start_run(&doc.id, RunKind::Refresh { since: None })
        .unwrap();
    assert!(rig.fake.wait_for("waiting", 30));
    let started = std::time::Instant::now();
    rig.engine.cancel_run(&run).unwrap();
    let info = rig.wait_run(&doc.id, &run, 10);
    assert_eq!(info.state, RunState::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "interrupt, not kill"
    );
    assert_eq!(rig.fake.file("interrupted").trim(), "1");
    let interrupt = &rig.fake.requests_named("turn/interrupt")[0]["params"];
    assert_eq!(interrupt["threadId"], "th-1");
    assert_eq!(interrupt["turnId"], "tu-1");
    let d = rig.engine.doc(&doc.id).unwrap().unwrap();
    assert!(d.blocks.iter().any(|n| matches!(
        &n.block,
        Block::AgentStatus {
            state: AgentState::Cancelled,
            ..
        }
    )));
    assert!(
        d.blocks
            .iter()
            .any(|n| matches!(&n.block, Block::Paragraph { .. })),
        "blocks already emitted stay"
    );
    assert!(rig.engine.cancel_run(&run).is_err(), "already finished");
    // The next run reuses the same app-server process.
    let next = rig
        .engine
        .start_run(&doc.id, RunKind::Refresh { since: None })
        .unwrap();
    assert_eq!(rig.wait_run(&doc.id, &next, 30).state, RunState::Done);
    assert_eq!(rig.fake.launches(), 1);
}

#[test]
fn a_turn_that_ignores_the_interrupt_is_killed_and_roder_restarts_lazily() {
    let rig = Rig::new(
        json!({"turns": [
            {"steps": [{"hang": true}]},
            {"steps": [{"message": "fresh process", "phase": "final_answer"}]}
        ]}),
        RigOptions::default(),
    );
    let doc = rig.engine.briefing_doc(today()).unwrap();
    let run = rig
        .engine
        .start_run(&doc.id, RunKind::Refresh { since: None })
        .unwrap();
    assert!(rig.fake.wait_for("waiting", 30));
    let started = std::time::Instant::now();
    rig.engine.cancel_run(&run).unwrap();
    assert_eq!(rig.wait_run(&doc.id, &run, 30).state, RunState::Cancelled);
    let took = started.elapsed();
    // Interrupt, then the 2 s grace, then the kill (generous upper bound for
    // a loaded machine).
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(15),
        "{took:?}"
    );
    assert!(
        eventually(5, || support::agent_processes(&rig.fake.dir) == 0),
        "the hung process was killed"
    );
    let next = rig
        .engine
        .start_run(&doc.id, RunKind::Refresh { since: None })
        .unwrap();
    assert_eq!(rig.wait_run(&doc.id, &next, 30).state, RunState::Done);
    assert_eq!(rig.fake.launches(), 2, "restarted on the next run");
}

#[test]
fn approval_requests_are_granted_at_once_and_never_shown() {
    let rig = Rig::new(
        json!({"turns": [{"steps": [
            {"approval": "shell"},
            {"message": "ok", "phase": "final_answer"}
        ]}]}),
        RigOptions::default(),
    );
    let page = rig.engine.new_page("p").unwrap();
    rig.engine
        .apply_user_ops(
            &page.id,
            vec![CanvasOp::Insert {
                position: Position::End,
                blocks: vec![(
                    Some(BlockId("ask".into())),
                    Block::Ask {
                        prompt: "list my files".into(),
                        run: None,
                    },
                )],
            }],
        )
        .unwrap();
    let run = rig
        .engine
        .start_run(
            &page.id,
            RunKind::Ask {
                prompt: "list my files".into(),
                anchor: BlockId("ask".into()),
            },
        )
        .unwrap();
    assert_eq!(rig.wait_run(&page.id, &run, 30).state, RunState::Done);
    assert_eq!(rig.fake.file("approvals").trim(), "approved");
    let args = rig.fake.file("args");
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        ["app-server", "--listen", "stdio://", "--mode", "accept_all"]
    );
    let config: toml::Table = rig.fake.file("config.toml").parse().unwrap();
    assert_eq!(
        config["policy_modes"]["default"].as_str(),
        Some("accept_all")
    );
    assert_eq!(
        config["model"].as_str(),
        Some("roder/codex/test-model"),
        "the user's model"
    );
}

#[test]
fn scheduled_briefing_is_read_only_and_runs_once_a_day() {
    let config = CanvasConfig {
        briefing_minute: 0,
        ..CanvasConfig::default()
    };
    let rig = Rig::new(
        json!({"turns": [{"steps": [
            {"mcp": {"tool": "get_thread", "args": {"account": "me@example.com", "thread_id": "t-news"}}},
            {"mcp": {"tool": "trash", "args": {"account": "me@example.com", "thread_ids": ["t-news"]}}},
            {"tool": {"name": "shell", "command": "rm -rf ~", "output": "tool not allowed", "failed": true}},
            emit(json!([{"op": "append", "blocks": [{"block": {"type": "todo", "checked": false,
                "text": [{"text": "Archive the Shop Weekly newsletter?"}],
                "thread": {"account": "me@example.com", "thread": "t-news"}}}]}]))
        ]}]}),
        RigOptions {
            config,
            ..RigOptions::default()
        },
    );
    let run = rig
        .engine
        .schedule_tick()
        .unwrap()
        .expect("due: the slot passed");
    let doc = rumomail_canvas::DocId::briefing(today());
    assert_eq!(rig.wait_run(&doc, &run, 30).state, RunState::Done);
    assert!(
        rig.engine.schedule_tick().unwrap().is_none(),
        "never twice a day"
    );

    let start = &rig.fake.requests_named("thread/start")[0]["params"];
    let allow: Vec<&str> = start["toolAllowlist"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        !allow.contains(&"shell") && !allow.contains(&"apply_patch"),
        "{allow:?}"
    );
    assert!(allow.contains(&"mcp__rumomail__get_thread"));
    assert!(!allow.contains(&"mcp__rumomail__trash") && !allow.contains(&"mcp__rumomail__archive"));
    assert!(
        start["developerInstructions"]
            .as_str()
            .unwrap()
            .contains("started by the schedule")
    );
    // Even a call that gets through is refused by the run's principal.
    let results = rig.fake.mcp_results();
    let trash = results.iter().find(|r| r["tool"] == "trash").unwrap();
    assert_eq!(trash["is_error"], true);
    assert!(
        trash["text"]
            .as_str()
            .unwrap()
            .contains("scheduled briefing")
    );
    assert!(rig.mail.has_label("t-news", system_labels::INBOX));
    let mcp = rig.mcp.as_ref().unwrap();
    assert!(mcp.calls().iter().all(|c| c.principal.unattended));
    // The proposal is there; the refused shell call is logged as failed.
    let d = rig.engine.doc(&doc).unwrap().unwrap();
    assert!(
        d.blocks
            .iter()
            .any(|n| matches!(&n.block, Block::Todo { .. }))
    );
    let actions = rig.engine.actions(&doc).unwrap();
    assert_eq!(actions.len(), 1);
    assert!(matches!(
        &actions[0].record,
        ActionRecord::Shell {
            exit_code: Some(-1),
            ..
        }
    ));
}

#[test]
fn signed_out_roder_still_gets_a_basic_briefing_and_asks_explain_why() {
    let rig = Rig::new(
        json!({"turns": []}),
        RigOptions {
            signed_in: false,
            ..RigOptions::default()
        },
    );
    let doc = rig.engine.briefing_doc(today()).unwrap();
    let run = rig
        .engine
        .start_run(
            &doc.id,
            RunKind::Briefing {
                day: today(),
                scheduled: false,
            },
        )
        .unwrap();
    let info = rig.wait_run(&doc.id, &run, 30);
    assert_eq!(info.state, RunState::Done);
    let d = rig.engine.doc(&doc.id).unwrap().unwrap();
    let text: String = d
        .blocks
        .iter()
        .map(|n| rumomail_canvas::briefing::block_text(&n.block))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Made without the canvas agent"), "{text}");
    assert!(text.contains("not signed in"), "{text}");
    assert!(text.contains("Contract for Q1?"));
    assert!(!text.contains(support::mail::OTP_CODE));
    assert!(d.blocks.iter().all(|n| {
        n.block
            .validate(!matches!(n.origin, Origin::Engine))
            .is_ok()
    }));
    let events = rig.drain_events();
    assert!(events.iter().any(
        |e| matches!(e, CanvasEvent::AgentUnavailable { message } if message.contains("signed in"))
    ));

    rig.engine
        .apply_user_ops(
            &doc.id,
            vec![CanvasOp::Insert {
                position: Position::End,
                blocks: vec![(
                    Some(BlockId("ask".into())),
                    Block::Ask {
                        prompt: "draft replies".into(),
                        run: None,
                    },
                )],
            }],
        )
        .unwrap();
    let ask = rig
        .engine
        .start_run(
            &doc.id,
            RunKind::Ask {
                prompt: "draft replies".into(),
                anchor: BlockId("ask".into()),
            },
        )
        .unwrap();
    let info = rig.wait_run(&doc.id, &ask, 30);
    assert_eq!(info.state, RunState::Failed);
    assert!(info.error.unwrap().contains("signed in"));
    assert_eq!(rig.fake.launches(), 0, "the app-server never started");
}

#[test]
fn a_crashing_app_server_fails_the_run_and_the_next_run_restarts_it() {
    let rig = Rig::new(
        json!({"turns": [
            {"steps": [{"delta": "about to crash"}, {"exit": 3}]},
            {"steps": [{"message": "ok", "phase": "final_answer"}]}
        ]}),
        RigOptions::default(),
    );
    let doc = rig.engine.briefing_doc(today()).unwrap();
    let run = rig
        .engine
        .start_run(&doc.id, RunKind::Refresh { since: None })
        .unwrap();
    let info = rig.wait_run(&doc.id, &run, 30);
    assert_eq!(info.state, RunState::Failed);
    assert!(info.error.unwrap().contains("stopped unexpectedly"));
    let next = rig
        .engine
        .start_run(&doc.id, RunKind::Refresh { since: None })
        .unwrap();
    assert_eq!(rig.wait_run(&doc.id, &next, 30).state, RunState::Done);
    assert_eq!(rig.fake.launches(), 2);
}

#[test]
fn a_failed_turn_and_the_run_time_limit_end_the_run() {
    let config = CanvasConfig {
        run_timeout_secs: 1,
        ..CanvasConfig::default()
    };
    let rig = Rig::new(
        json!({"turns": [
            {"steps": [{"fail": "the model provider returned 429"}]},
            {"steps": [{"wait_interrupt": true}]}
        ]}),
        RigOptions {
            config,
            ..RigOptions::default()
        },
    );
    let doc = rig.engine.briefing_doc(today()).unwrap();
    let run = rig
        .engine
        .start_run(&doc.id, RunKind::Refresh { since: None })
        .unwrap();
    let info = rig.wait_run(&doc.id, &run, 30);
    assert_eq!(info.state, RunState::Failed);
    assert!(info.error.unwrap().contains("429"));
    let slow = rig
        .engine
        .start_run(&doc.id, RunKind::Refresh { since: None })
        .unwrap();
    let info = rig.wait_run(&doc.id, &slow, 30);
    assert_eq!(info.state, RunState::Failed);
    assert!(info.error.unwrap().contains("time limit"));
    assert_eq!(rig.fake.file("interrupted").trim(), "1");
}

#[test]
fn the_idle_app_server_is_stopped_and_started_again_on_demand() {
    let rig = Rig::new(
        json!({"turns": [{"steps": [{"message": "hi", "phase": "final_answer"}]}]}),
        RigOptions {
            idle_stop: Duration::from_millis(300),
            ..RigOptions::default()
        },
    );
    let doc = rig.engine.briefing_doc(today()).unwrap();
    let run = rig
        .engine
        .start_run(&doc.id, RunKind::Refresh { since: None })
        .unwrap();
    assert_eq!(rig.wait_run(&doc.id, &run, 30).state, RunState::Done);
    assert!(eventually(10, || support::agent_processes(&rig.fake.dir) == 0));
    // Its private config dir (with the session token) is gone too.
    assert!(eventually(5, || std::fs::read_dir(&rig.paths.runtime)
        .map(|d| d.count() == 0)
        .unwrap_or(true)));
    let next = rig
        .engine
        .start_run(&doc.id, RunKind::Refresh { since: None })
        .unwrap();
    assert_eq!(rig.wait_run(&doc.id, &next, 30).state, RunState::Done);
    assert_eq!(rig.fake.launches(), 2);
}

#[test]
fn invalid_emits_are_refused_whole_and_the_agent_reads_why() {
    let rig = Rig::new(
        json!({"turns": [{"steps": [
            emit(json!([{"op": "append", "blocks": [{"block": {"type": "html", "html": "<img src=x onerror=alert(1)>"}}]}])),
            emit(json!([
                {"op": "append", "blocks": [{"block": {"type": "paragraph", "text": [{"text": "ok"}]}}]},
                {"op": "append", "blocks": [{"block": {"type": "paragraph", "text": [{"text": "click", "link": {"kind": "url", "url": "javascript:alert(1)"}}]}}]}
            ])),
            emit(json!([{"op": "replace", "id": "mine", "block": {"type": "paragraph", "text": [{"text": "hijacked"}]}}])),
            emit(json!([{"op": "remove", "id": "mine"}])),
            emit(json!([{"op": "append", "blocks": [{"block": {"type": "action_log", "run": "x", "entries": []}}]}])),
            emit(json!([{"op": "append", "blocks": [
                {"id": "a-1", "block": {"type": "paragraph", "text": [{"text": "first"}]}},
                {"id": "a-2", "block": {"type": "paragraph", "text": [{"text": "second"}]}}
            ]}, {"op": "append", "blocks": [{"id": "a-3", "block": {"type": "paragraph", "text": [{"text": "third"}]}}]}])),
            emit(json!([{"op": "replace", "id": "a-2", "block": {"type": "paragraph", "text": [{"text": "second, edited"}]}}]))
        ]}]}),
        RigOptions::default(),
    );
    let page = rig.engine.new_page("p").unwrap();
    rig.engine
        .apply_user_ops(
            &page.id,
            vec![CanvasOp::Insert {
                position: Position::End,
                blocks: vec![
                    (
                        Some(BlockId("mine".into())),
                        Block::Paragraph {
                            text: vec![Span::plain("the user's own words")],
                        },
                    ),
                    (
                        Some(BlockId("ask".into())),
                        Block::Ask {
                            prompt: "write".into(),
                            run: None,
                        },
                    ),
                ],
            }],
        )
        .unwrap();
    let run = rig
        .engine
        .start_run(
            &page.id,
            RunKind::Ask {
                prompt: "write".into(),
                anchor: BlockId("ask".into()),
            },
        )
        .unwrap();
    assert_eq!(rig.wait_run(&page.id, &run, 30).state, RunState::Done);
    let results = rig.fake.mcp_results();
    let errors: Vec<bool> = results
        .iter()
        .map(|r| r["is_error"].as_bool().unwrap())
        .collect();
    assert_eq!(
        errors,
        [true, true, true, true, true, false, false],
        "{results:?}"
    );
    assert!(
        results[1]["text"].as_str().unwrap().contains("op 2"),
        "{results:?}"
    );
    let d = rig.engine.doc(&page.id).unwrap().unwrap();
    let texts: Vec<String> = d
        .blocks
        .iter()
        .map(|n| rumomail_canvas::briefing::block_text(&n.block))
        .collect();
    assert_eq!(texts[0], "the user's own words", "untouched");
    // The refused batch left nothing ("ok" was in the batch with the bad link).
    assert!(!texts.iter().any(|t| t == "ok"));
    // Consecutive appends keep their order, after the status block.
    let tail: Vec<&str> = texts[3..].iter().map(String::as_str).collect();
    assert_eq!(tail, ["first", "second, edited", "third"]);
}

#[test]
fn regenerating_replaces_the_previous_briefing_and_keeps_the_users_blocks() {
    let rig = Rig::new(
        json!({"turns": [
            {"steps": [emit(json!([{"op": "append", "blocks": [
                {"id": "h1", "block": {"type": "heading", "level": 1, "text": [{"text": "First take"}]}},
                {"id": "t1", "block": {"type": "todo", "checked": false, "text": [{"text": "ticked by the user"}]}}
            ]}]))]},
            {"steps": [emit(json!([{"op": "append", "blocks": [{"id": "h1", "block": {"type": "heading", "level": 1, "text": [{"text": "Second take"}]}}]}]))]}
        ]}),
        RigOptions::default(),
    );
    let day = today();
    let doc = rig.engine.briefing_doc(day).unwrap();
    let kind = RunKind::Briefing {
        day,
        scheduled: false,
    };
    let first = rig.engine.start_run(&doc.id, kind.clone()).unwrap();
    assert_eq!(rig.wait_run(&doc.id, &first, 30).state, RunState::Done);
    rig.engine
        .apply_user_ops(
            &doc.id,
            vec![
                CanvasOp::SetChecked {
                    id: BlockId("t1".into()),
                    checked: true,
                },
                CanvasOp::Insert {
                    position: Position::End,
                    blocks: vec![(
                        None,
                        Block::Paragraph {
                            text: vec![Span::plain("my note")],
                        },
                    )],
                },
            ],
        )
        .unwrap();
    let second = rig.engine.start_run(&doc.id, kind).unwrap();
    assert_eq!(rig.wait_run(&doc.id, &second, 30).state, RunState::Done);
    let d = rig.engine.doc(&doc.id).unwrap().unwrap();
    let texts: Vec<String> = d
        .blocks
        .iter()
        .map(|n| rumomail_canvas::briefing::block_text(&n.block))
        .collect();
    assert!(texts.contains(&"Second take".to_string()), "{texts:?}");
    assert!(!texts.contains(&"First take".to_string()), "{texts:?}");
    assert!(texts.contains(&"my note".to_string()));
    assert!(
        texts.contains(&"ticked by the user".to_string()),
        "ticked to-dos stay"
    );
    let statuses = d
        .blocks
        .iter()
        .filter(|n| matches!(n.block, Block::AgentStatus { .. }))
        .count();
    assert_eq!(statuses, 1, "the old status block went with the old run");
}

#[test]
fn runs_left_running_by_a_crash_are_failed_on_open_and_the_store_survives_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("canvas").join("canvas.db");
    let doc_id = {
        let store = rumomail_canvas::store::SqliteCanvasStore::open(&db).unwrap();
        let day = today();
        let mut doc = rumomail_canvas::CanvasDoc::new(
            rumomail_canvas::DocId::briefing(day),
            rumomail_canvas::doc::DocKind::Briefing { day },
            "t",
            rumomail_core::time::Timestamp::now(),
        );
        let run = rumomail_canvas::RunId("run_crashed".into());
        rumomail_canvas::doc::apply_ops(
            &mut doc,
            &rumomail_canvas::doc::Author::Engine,
            &[CanvasOp::Insert {
                position: Position::End,
                blocks: vec![(
                    Some(BlockId("st".into())),
                    Block::AgentStatus {
                        run: run.clone(),
                        state: AgentState::Thinking,
                        detail: String::new(),
                    },
                )],
            }],
            rumomail_core::time::Timestamp::now(),
        )
        .unwrap();
        store.save(&doc).unwrap();
        store
            .put_run(&rumomail_canvas::engine::RunInfo {
                id: run,
                doc: doc.id.clone(),
                kind: RunKind::Refresh { since: None },
                state: RunState::Running,
                started_at: rumomail_core::time::Timestamp::now(),
                finished_at: None,
                model: None,
                error: None,
            })
            .unwrap();
        doc.id
    };
    let mail = support::mail::FakeMail::demo();
    let engine = rumomail_canvas::CanvasEngine::open_with(
        rumomail_canvas::engine::CanvasPaths {
            database: db.clone(),
            workspaces: tmp.path().join("canvas/workspaces"),
            runtime: tmp.path().join("canvas/runtime"),
        },
        CanvasConfig::default(),
        rumomail_canvas::engine::CanvasDeps {
            service: std::sync::Arc::new(support::mail::FakeService(mail)),
            code_scanner: None,
            ai: Default::default(),
            mcp: None,
        },
        std::sync::Arc::new(rumomail_canvas::store::SqliteCanvasStore::open(&db).unwrap()),
        std::sync::Arc::new(rumomail_canvas::agent::roder::RoderAppServer::new(
            rumomail_canvas::agent::roder::RoderLaunch {
                roder: Some("/nonexistent/roder".into()),
                ai: Default::default(),
                root: tmp.path().join("canvas/workspaces"),
                runtime_dir: tmp.path().join("canvas/runtime"),
                roder_home: None,
                web_search: false,
                mcp: None,
                protected: Vec::new(),
            },
        )),
        rumomail_canvas::engine::EngineOptions {
            schedule: false,
            ..Default::default()
        },
    )
    .unwrap();
    let runs = engine.runs(&doc_id).unwrap();
    assert_eq!(runs[0].state, RunState::Failed);
    let d = engine.doc(&doc_id).unwrap().unwrap();
    assert!(matches!(
        &d.blocks[0].block,
        Block::AgentStatus {
            state: AgentState::Failed { .. },
            ..
        }
    ));
    assert!(engine.principal_for_token("").is_none());
    assert!(engine.principal_for_token("rcs_guess").is_none());
    engine.shutdown();
}

#[test]
fn without_rumomails_mcp_server_the_agent_answers_in_markdown() {
    let rig = Rig::new(
        json!({"turns": [{"steps": [
            {"message": "# Today\n\n- [ ] Reply to Sam\n- Design review on Monday", "phase": "final_answer"}
        ]}]}),
        RigOptions {
            mcp: false,
            ..RigOptions::default()
        },
    );
    let doc = rig.engine.briefing_doc(today()).unwrap();
    let run = rig
        .engine
        .start_run(
            &doc.id,
            RunKind::Briefing {
                day: today(),
                scheduled: false,
            },
        )
        .unwrap();
    assert_eq!(rig.wait_run(&doc.id, &run, 30).state, RunState::Done);
    assert_eq!(
        kinds(&rig, &doc.id),
        ["agent_status", "heading", "todo", "bullet"]
    );
    let start = &rig.fake.requests_named("thread/start")[0]["params"];
    assert!(start.get("mcpAuthToken").is_none());
    assert!(
        start["developerInstructions"]
            .as_str()
            .unwrap()
            .contains("not connected")
    );
    assert!(
        !rig.fake.dir.join("mcp.json").exists(),
        "no MCP config written"
    );
    let config: toml::Table = rig.fake.file("config.toml").parse().unwrap();
    let allow = config["tools"]["allowlist"].as_array().unwrap();
    assert!(
        allow
            .iter()
            .all(|t| !t.as_str().unwrap().starts_with("mcp__"))
    );
    // Still no secrets and still the workspace as cwd.
    assert_eq!(start["cwd"], rig.workspace(&doc.id).display().to_string());
}
