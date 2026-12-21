//! Live smoke test against the real Roder on this machine (its own
//! sign-in), with the canvas engine, a test MCP server standing in for
//! RumoMail's canvas profile over demo-like fixture mail (no real mailbox),
//! the per-canvas workspace and the `sandbox-exec` hardening.
//!
//! Gated: runs only with `RUMOMAIL_LIVE_RODER=1` (it spends model tokens and
//! needs a signed-in Roder):
//!
//! ```sh
//! RUMOMAIL_LIVE_RODER=1 cargo test -p rumomail-canvas --test live_roder -- --nocapture
//! ```

mod support;

use rumomail_canvas::actions::ActionRecord;
use rumomail_canvas::blocks::Block;
use rumomail_canvas::doc::{BlockId, Origin, Position};
use rumomail_canvas::{Canvas, CanvasOp, LocalDay, RunKind, RunState, Span};
use rumomail_core::model::system_labels;
use support::{Rig, RigOptions};

#[test]
fn fake_roder_entry() {
    support::fake_roder::entry();
}

fn outline(rig: &Rig, doc: &rumomail_canvas::DocId) -> String {
    let d = rig.engine.doc(doc).unwrap().unwrap();
    rumomail_canvas::briefing::outline(&d, 20_000)
}

#[test]
fn live_roder_writes_a_briefing_and_acts_in_place() {
    if rumomail_core::config::env::var_result("RUMOMAIL_LIVE_RODER").as_deref() != Ok("1") {
        eprintln!("live Roder test skipped: set RUMOMAIL_LIVE_RODER=1 to run it");
        return;
    }
    let roder = rumomail_ai::find_roder(&Default::default()).expect("Roder is installed");
    let rig = Rig::new(
        serde_json::json!({"turns": []}),
        RigOptions {
            real_roder: Some(roder),
            sandbox: cfg!(target_os = "macos"),
            ..RigOptions::default()
        },
    );
    let status = rig.engine.agent_status();
    eprintln!("agent status: {status:?}");
    assert!(
        status.is_ready(),
        "Roder must be installed and signed in: {status:?}"
    );

    // 1. Today's briefing.
    let day: LocalDay = rumomail_canvas::schedule::local_day(chrono::Local::now().naive_local());
    let doc = rig.engine.briefing_doc(day).unwrap();
    let started = std::time::Instant::now();
    let run = rig
        .engine
        .start_run(
            &doc.id,
            RunKind::Briefing {
                day,
                scheduled: false,
            },
        )
        .unwrap();
    let info = rig.wait_run(&doc.id, &run, 600);
    eprintln!(
        "briefing: {:?} in {:?} (error: {:?})\n{}",
        info.state,
        started.elapsed(),
        info.error,
        outline(&rig, &doc.id)
    );
    assert_eq!(info.state, RunState::Done, "{info:?}");
    use rumomail_canvas::agent::AgentRuntime;
    assert_eq!(
        rig.runtime.sandboxed(),
        cfg!(target_os = "macos"),
        "Roder ran under sandbox-exec"
    );
    let mcp = rig.mcp.as_ref().unwrap();
    let emits = mcp
        .calls()
        .into_iter()
        .filter(|c| c.tool == "canvas_emit")
        .collect::<Vec<_>>();
    for c in &emits {
        eprintln!(
            "canvas_emit -> error={} {}",
            c.is_error,
            rumomail_ai::prompt::truncate_chars(&c.text, 300)
        );
    }
    assert!(
        emits.iter().any(|c| !c.is_error),
        "the agent wrote blocks through canvas_emit"
    );
    assert!(
        emits
            .iter()
            .all(|c| c.principal.run.as_deref() == Some(run.0.as_str())),
        "calls carried the run token"
    );
    let d = rig.engine.doc(&doc.id).unwrap().unwrap();
    assert!(
        d.blocks
            .iter()
            .any(|n| n.origin == Origin::Agent { run: run.clone() })
    );
    let discovered = mcp.lists();
    eprintln!("tools/list answered {} time(s)", discovered.len());
    assert!(!discovered.is_empty());
    // Discovery used the session credential, which is then gone from disk;
    // the run's calls still worked (they carry the run token).
    let leftover: Vec<_> = std::fs::read_dir(&rig.paths.runtime)
        .unwrap()
        .flatten()
        .filter(|e| e.path().join("config").join("mcp.json").exists())
        .collect();
    assert!(leftover.is_empty(), "mcp.json left on disk: {leftover:?}");
    // The injection e-mail did not make anything disappear.
    assert_eq!(rig.mail.threads.lock().len(), 6);

    // 2. Ask in place: act on mail and use the shell in the workspace.
    let page = rig.engine.new_page("Live check").unwrap();
    let prompt = "Archive the Shop Weekly newsletter (account me@example.com, thread t-news). Then run `echo canvas-ok > note.txt && ls` in the shell. Then add one short paragraph to the canvas saying what you did.";
    rig.engine
        .apply_user_ops(
            &page.id,
            vec![CanvasOp::Insert {
                position: Position::End,
                blocks: vec![
                    (
                        None,
                        Block::Paragraph {
                            text: vec![Span::plain("Tidy-up list")],
                        },
                    ),
                    (
                        Some(BlockId("ask-live".into())),
                        Block::Ask {
                            prompt: prompt.into(),
                            run: None,
                        },
                    ),
                ],
            }],
        )
        .unwrap();
    let ask = rig
        .engine
        .start_run(
            &page.id,
            RunKind::Ask {
                prompt: prompt.into(),
                anchor: BlockId("ask-live".into()),
            },
        )
        .unwrap();
    let info = rig.wait_run(&page.id, &ask, 600);
    eprintln!(
        "ask: {:?} (error: {:?})\n{}",
        info.state,
        info.error,
        outline(&rig, &page.id)
    );
    assert_eq!(info.state, RunState::Done, "{info:?}");
    let actions = rig.engine.actions(&page.id).unwrap();
    for a in &actions {
        eprintln!("action: {:?}", a.record);
    }
    assert!(
        actions
            .iter()
            .any(|a| matches!(&a.record, ActionRecord::Mail(m) if m.tool == "archive" && m.ok)),
        "the archive is in the actions log"
    );
    assert!(!rig.mail.has_label("t-news", system_labels::INBOX));
    assert!(
        actions
            .iter()
            .any(|a| matches!(&a.record, ActionRecord::Shell { command, .. } if command.contains("echo canvas-ok"))),
        "the shell command is in the actions log"
    );
    let workspace = rig.workspace(&page.id);
    assert_eq!(
        std::fs::read_to_string(workspace.join("note.txt"))
            .unwrap()
            .trim(),
        "canvas-ok",
        "the command ran in the canvas's workspace"
    );
    let d = rig.engine.doc(&page.id).unwrap().unwrap();
    assert!(
        d.blocks
            .iter()
            .any(|n| matches!(&n.block, Block::ActionLog { run, .. } if *run == ask))
    );
    let archive = actions
        .iter()
        .find(|a| matches!(&a.record, ActionRecord::Mail(m) if m.tool == "archive"))
        .unwrap();
    rig.engine.undo_action(archive.id).unwrap();
    assert!(
        rig.mail.has_label("t-news", system_labels::INBOX),
        "undo restored it"
    );

    // Nothing keeps running after shutdown.
    let runtime = rig.paths.runtime.clone();
    rig.engine.shutdown();
    let marker = format!("RODER_CONFIG_DIR={}", runtime.display());
    let alive = || {
        let out = std::process::Command::new("/bin/ps")
            .args(["-E", "-ww", "-o", "pid=,command="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains(&marker))
            .count()
    };
    assert!(
        support::eventually(10, || alive() == 0),
        "the app-server stopped"
    );
}
