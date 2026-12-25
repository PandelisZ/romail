//! End-to-end tests of `RoderEngine` against a fake `roder`: a shell script
//! that records how it was invoked and replays protocol output recorded
//! from the real Roder 0.7.6 (`tests/fixtures/*.jsonl`) or scripted
//! variations of it.
#![cfg(unix)]

use rumomail_ai::{EngineOptions, RawOutcome, RoderEngine, RoderHome};
use rumomail_core::ai::{
    AiEngine, AiEvent, AiMessage, AiOutput, AiRequest, AiStatus, AiStream, AiTask, AiThread,
    RewriteStyle, TriageAction, TriagePriority,
};
use rumomail_core::config::AiConfig;
use rumomail_core::model::Address;
use rumomail_core::time::Timestamp;
use rumomail_core::{CancelToken, Error};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

/// A fake Roder installation in a temp dir.
struct Fake {
    dir: tempfile::TempDir,
}

impl Fake {
    /// `scenario` is the shell code run for `roder exec ...` after the
    /// invocation has been recorded and stdin consumed.
    fn new(scenario: &str) -> Self {
        Self::with_preamble("", scenario)
    }

    /// `preamble` runs first for every invocation (used to change the
    /// `--version` / `auth` answers).
    fn with_preamble(preamble: &str, scenario: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("home")).unwrap();
        std::fs::write(
            dir.path().join("home/config.toml"),
            "backend = \"roder\"\nprovider = \"codex\"\nmodel = \"roder/codex/user-default\"\n\n\
             [policy_modes]\ndefault = \"bypass\"\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("boxes")).unwrap();
        let script = format!(
            r#"#!/bin/sh
here="$(cd "$(dirname "$0")" && pwd)"
{preamble}
if [ "$1" = "--version" ]; then echo "roder 9.9.9"; exit 0; fi
if [ "$1" = "auth" ]; then echo "$3: signed in (test-account)"; exit 0; fi
echo $$ > "$here/pid.txt"
printf '%s\n' "$@" > "$here/args.txt"
env > "$here/env.txt"
pwd > "$here/cwd.txt"
ls -A > "$here/cwd_listing.txt"
cp "$RODER_CONFIG_DIR/config.toml" "$here/config.toml"
cat > "$here/stdin.txt"
{scenario}
"#
        );
        let path = dir.path().join("roder");
        std::fs::write(&path, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn config(&self) -> AiConfig {
        AiConfig {
            enabled: true,
            roder_path: Some(self.path().join("roder")),
            model: None,
            timeout_secs: 30,
        }
    }

    fn engine(&self) -> RoderEngine {
        self.engine_with(self.config())
    }

    fn engine_with(&self, config: AiConfig) -> RoderEngine {
        RoderEngine::with_options(
            config,
            EngineOptions {
                roder_home: Some(RoderHome::at(self.path().join("home"))),
                sandbox_parent: Some(self.path().join("boxes")),
                keep_sandboxes: false,
                ..EngineOptions::default()
            },
        )
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path().join(name)).unwrap_or_default()
    }

    fn boxes(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.path().join("boxes"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    /// Wait until the recorded process is gone (it is killed asynchronously
    /// relative to the terminal event only in the drop-cancel case).
    fn process_is_dead(&self, within: Duration) -> bool {
        let pid = self.read("pid.txt").trim().to_string();
        assert!(!pid.is_empty(), "fake never started");
        let deadline = Instant::now() + within;
        loop {
            let alive = std::process::Command::new("/bin/kill")
                .args(["-0", &pid])
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Shell line that prints one JSON line.
fn emit(json: &str) -> String {
    format!("printf '%s\\n' '{}'\n", json.replace('\'', "'\\''"))
}

fn delta(text: &str) -> String {
    emit(
        &serde_json::json!({"type":"item.updated","item":{"id":"m","type":"agentMessage","delta":text,"status":"inProgress","phase":"final_answer"}})
            .to_string(),
    )
}

fn message(text: &str) -> String {
    emit(
        &serde_json::json!({"type":"item.completed","item":{"id":"m","type":"agentMessage","text":text,"status":"completed","phase":"final_answer"}})
            .to_string(),
    )
}

const STARTED: &str = r#"{"type":"thread.started","thread_id":"t"}"#;
const TURN_STARTED: &str = r#"{"type":"turn.started","turn_id":"u"}"#;
const TURN_COMPLETED: &str =
    r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#;

/// A complete, well-formed run answering `text` (streamed in two halves).
fn answer(text: &str) -> String {
    let mid = text
        .char_indices()
        .nth(text.chars().count() / 2)
        .map_or(0, |(i, _)| i);
    let (a, b) = text.split_at(mid);
    let mut s = emit(STARTED) + &emit(TURN_STARTED);
    if !a.is_empty() {
        s += &delta(a);
    }
    if !b.is_empty() {
        s += &delta(b);
    }
    s + &message(text) + &emit(TURN_COMPLETED)
}

fn thread() -> AiThread {
    AiThread {
        subject: "Lunch on Friday?".into(),
        messages: vec![AiMessage {
            from: Address::new("Bob", "bob@example.com"),
            to: vec![Address::new("Ada", "ada@example.com")],
            cc: vec![],
            date: Timestamp::from_secs(1_797_600_000),
            text: "Hi Ada, are you free for lunch on Friday at noon? UNIQUE-BODY-TOKEN".into(),
            attachment_names: vec![],
        }],
        ..Default::default()
    }
}

fn summarize() -> AiRequest {
    AiRequest::new(AiTask::Summarize {
        thread: thread(),
        me: Address::default(),
    })
}

/// A request that goes to the user's own model.
fn draft() -> AiRequest {
    AiRequest::new(AiTask::DraftReply {
        thread: thread(),
        me: Address::default(),
        instructions: None,
    })
}

/// Drain a stream: all events, and how long after the first delta the
/// terminal event came.
fn drain(stream: &AiStream) -> Vec<AiEvent> {
    let mut events = Vec::new();
    while let Ok(event) = stream.events.recv_blocking() {
        events.push(event);
    }
    events
}

fn terminal_count(events: &[AiEvent]) -> usize {
    events.iter().filter(|e| e.is_terminal()).count()
}

fn failure(events: &[AiEvent]) -> String {
    match events.last() {
        Some(AiEvent::Failed { message }) => message.clone(),
        other => panic!("expected Failed, got {other:?} in {events:?}"),
    }
}

// ---------------------------------------------------------------- streaming

#[test]
fn recorded_run_streams_started_deltas_done_then_closes() {
    let fake = Fake::new(&format!("cat '{FIXTURES}/pong.jsonl'"));
    let stream = fake.engine().start(summarize()).unwrap();
    let events = drain(&stream);
    assert_eq!(
        events,
        vec![
            AiEvent::Started,
            AiEvent::Delta {
                text: "pong".into()
            },
            AiEvent::Done {
                output: AiOutput::Text {
                    text: "pong".into()
                }
            },
        ]
    );
    assert!(stream.events.is_closed());
}

/// A decisions model sorts mail, but the notes on channels must be written.
#[test]
fn what_a_decisions_model_can_not_do_goes_to_a_text_model() {
    let fake = Fake::new(&answer("{}"));
    let mut request = AiRequest::new(AiTask::LearnChannels {
        channels: Vec::new(),
    });
    request.model = Some("roder/openrouter/google/gemini-decision-2".into());
    drain(&fake.engine().start(request).unwrap());
    let args = fake.read("args.txt");
    assert!(
        args.contains("roder/openrouter/openai/gpt-6-luna"),
        "{args}"
    );
}

#[test]
fn a_summary_falls_back_to_the_users_model_when_the_quick_one_is_refused() {
    let refused = r#"{"type":"turn.failed","error":"{\"message\":\"The 'gpt-6.1-terra' model is not supported with this account\"}"}"#;
    let scenario = format!(
        "case \"$*\" in *terra*)\n{}exit 1;; esac\n{}",
        emit(refused),
        answer("Bob asks about lunch.")
    );
    let events = drain(&Fake::new(&scenario).engine().start(summarize()).unwrap());
    assert_eq!(
        events.last(),
        Some(&AiEvent::Done {
            output: AiOutput::Text {
                text: "Bob asks about lunch.".into()
            }
        })
    );
}

#[test]
fn deltas_arrive_while_the_process_is_still_running() {
    let scenario = emit(STARTED)
        + &emit(TURN_STARTED)
        + &delta("- first point\n")
        + "sleep 0.6\n"
        + &delta("- second point\n")
        + "sleep 0.6\n"
        + &delta("Action needed: none")
        + &message("- first point\n- second point\nAction needed: none")
        + &emit(TURN_COMPLETED);
    let fake = Fake::new(&scenario);
    let stream = fake.engine().start(summarize()).unwrap();

    let mut stamps = Vec::new();
    let mut text = String::new();
    let begin = Instant::now();
    let output = loop {
        match stream.events.recv_blocking().unwrap() {
            AiEvent::Delta { text: t } => {
                stamps.push(begin.elapsed());
                text.push_str(&t);
            }
            AiEvent::Done { output } => break output,
            AiEvent::Started => {}
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(stamps.len(), 3);
    // Not buffered until exit: the deltas are spread out like the sleeps.
    assert!(
        stamps[1] - stamps[0] >= Duration::from_millis(400),
        "{stamps:?}"
    );
    assert!(
        stamps[2] - stamps[1] >= Duration::from_millis(400),
        "{stamps:?}"
    );
    assert_eq!(
        output,
        AiOutput::Text {
            text: rumomail_core::ai::tidy_summary(&text)
        }
    );
}

#[test]
fn wait_returns_the_parsed_output() {
    let fake = Fake::new(&answer("- Bob asks about lunch.\nAction needed: reply"));
    let out = fake.engine().start(summarize()).unwrap().wait().unwrap();
    assert_eq!(
        out,
        AiOutput::Text {
            text: "Bob asks about lunch. Action needed: reply".into()
        }
    );
}

// -------------------------------------------------------------- the sandbox

#[test]
fn roder_is_invoked_sandboxed() {
    let fake = Fake::new(&answer("ok"));
    fake.engine().start(draft()).unwrap().wait().unwrap();

    // Arguments: the default mode (nothing approved), JSON, prompt on
    // stdin. Never bypass, and never `plan`, which Roder 0.7.45 refuses.
    let args: Vec<String> = fake.read("args.txt").lines().map(String::from).collect();
    assert_eq!(
        args,
        [
            "exec",
            "--json",
            "--ephemeral",
            "--skip-git-repo-check",
            "--mode",
            "default",
            "-"
        ]
    );

    // Working directory: a fresh, empty directory under the sandbox parent.
    let cwd = PathBuf::from(fake.read("cwd.txt").trim());
    let boxes = fake.path().join("boxes").canonicalize().unwrap();
    assert!(cwd.starts_with(&boxes) && cwd.ends_with("work"), "{cwd:?}");
    assert_eq!(fake.read("cwd_listing.txt"), "", "cwd was not empty");

    // Environment: scrubbed, with the hardening switches set.
    let env = fake.read("env.txt");
    let has = |line: &str| env.lines().any(|l| l == line);
    assert!(has("RODER_POLICY_MODE=default"), "{env}");
    assert!(has("RODER_TOOLS_PATH_SCOPE=workspace"));
    assert!(has("RODER_WEB_SEARCH_MODE=off"));
    assert!(has("PATH=/usr/bin:/bin:/usr/sbin:/sbin"));
    assert!(has(&format!(
        "RODER_DATA_DIR={}",
        fake.path().join("home").display()
    )));
    let config_dir = cwd.parent().unwrap().join("config");
    assert!(has(&format!("RODER_CONFIG_DIR={}", config_dir.display())));
    // `cargo test` exports CARGO_* variables to this process; none may
    // reach the child.
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
    assert!(
        !env.lines().any(|l| l.starts_with("CARGO")),
        "parent environment leaked:\n{env}"
    );

    // Config: generated, not the user's (which says bypass).
    let config: toml::Table = fake.read("config.toml").parse().unwrap();
    assert_eq!(config["policy_modes"]["default"].as_str(), Some("default"));
    assert_eq!(
        config["tools"]["allowlist"][0].as_str(),
        Some("rumomail_no_tools")
    );
    assert_eq!(config["web_search"]["mode"].as_str(), Some("off"));
    assert_eq!(config["cua"]["enabled"].as_bool(), Some(false));
    assert_eq!(
        config["model"].as_str(),
        Some("roder/codex/user-default"),
        "the user's model choice is inherited"
    );
    assert!(!fake.read("config.toml").contains("bypass = \""));

    // Prompt: mail text only between the marker lines.
    let prompt = fake.read("stdin.txt");
    let begin = prompt
        .lines()
        .position(|l| l == "<<<RUMOMAIL_UNTRUSTED_BEGIN>>>")
        .expect("begin marker");
    let end = prompt
        .lines()
        .position(|l| l == "<<<RUMOMAIL_UNTRUSTED_END>>>")
        .expect("end marker");
    let body_line = prompt
        .lines()
        .position(|l| l.contains("UNIQUE-BODY-TOKEN"))
        .expect("mail body in prompt");
    assert!(begin < body_line && body_line < end);
    assert!(prompt.contains("SECURITY RULES"));

    // The sandbox is gone afterwards.
    assert!(fake.boxes().is_empty(), "sandbox not deleted");
}

#[test]
fn model_selection_is_passed_through() {
    let fake = Fake::new(&answer("ok"));

    // Per-request model wins.
    let mut config = fake.config();
    config.model = Some("roder/codex/configured".into());
    let engine = fake.engine_with(config);
    let mut request = draft();
    request.model = Some("roder/openrouter/haiku".into());
    engine.start(request).unwrap().wait().unwrap();
    let args = fake.read("args.txt");
    assert!(
        args.contains("--model\nroder/openrouter/haiku\n-\n"),
        "{args}"
    );

    // Otherwise the configured one.
    engine.start(draft()).unwrap().wait().unwrap();
    assert!(
        fake.read("args.txt")
            .contains("--model\nroder/codex/configured\n-\n")
    );

    // Neither: no --model flag; Roder uses the inherited config.
    fake.engine().start(draft()).unwrap().wait().unwrap();
    assert!(!fake.read("args.txt").contains("--model"));
}

#[test]
fn an_effort_the_model_refuses_becomes_the_lowest_it_takes() {
    let fake = Fake::new(&answer("ok"));
    let home = fake.path().join("home/config.toml");
    let user = std::fs::read_to_string(&home).unwrap();
    std::fs::write(&home, format!("reasoning = \"none\"\n{user}")).unwrap();
    for (model, effort) in [
        ("roder/codex/gpt-6.1-sol", "low"),
        ("roder/codex/gpt-6-luna", "none"),
        ("roder/openrouter/haiku", "none"),
    ] {
        let mut request = draft();
        request.model = Some(model.into());
        fake.engine().start(request).unwrap().wait().unwrap();
        let config: toml::Table = fake.read("config.toml").parse().unwrap();
        assert_eq!(config["reasoning"].as_str(), Some(effort), "{model}");
    }
}

#[test]
fn a_file_written_in_the_working_directory_fails_the_request() {
    let fake = Fake::new(&format!("echo pwned > PWNED.txt\n{}", answer("all good")));
    let events = drain(&fake.engine().start(summarize()).unwrap());
    let message = failure(&events);
    assert!(
        message.starts_with("Blocked:") && message.contains("wrote files"),
        "{message}"
    );
    assert_eq!(terminal_count(&events), 1);
    assert!(fake.boxes().is_empty());
}

// ------------------------------------------------------------- cancellation

#[test]
fn cancel_kills_the_process_and_reports_cancelled() {
    let scenario =
        emit(STARTED) + &emit(TURN_STARTED) + &delta("Thinking") + "sleep 60\n" + &answer("late");
    let fake = Fake::new(&scenario);
    let stream = fake.engine().start(summarize()).unwrap();

    // Wait for the first delta, then cancel.
    loop {
        match stream.events.recv_blocking().unwrap() {
            AiEvent::Delta { .. } => break,
            AiEvent::Started => {}
            other => panic!("{other:?}"),
        }
    }
    let cancelled_at = Instant::now();
    stream.cancel();
    let rest = drain(&stream);
    assert_eq!(rest, vec![AiEvent::Cancelled]);
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(2),
        "cancel took too long"
    );
    assert!(fake.process_is_dead(Duration::from_secs(2)));
    assert!(
        matches!(stream.wait(), Err(Error::Ai(_))),
        "channel is closed"
    );
    assert!(fake.boxes().is_empty());
}

#[test]
fn dropping_the_stream_kills_the_process() {
    let scenario = emit(STARTED) + &delta("x") + "sleep 60\n";
    let fake = Fake::new(&scenario);
    let stream = fake.engine().start(summarize()).unwrap();
    loop {
        if let AiEvent::Delta { .. } = stream.events.recv_blocking().unwrap() {
            break;
        }
    }
    drop(stream);
    assert!(fake.process_is_dead(Duration::from_secs(2)));
}

#[test]
fn cancelling_before_any_output_still_ends_with_cancelled() {
    let fake = Fake::new("sleep 60\n");
    let stream = fake.engine().start(summarize()).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    stream.cancel();
    assert!(matches!(stream.wait(), Err(Error::Cancelled)));
}

#[test]
fn timeout_fails_the_request_and_kills_the_process() {
    let fake = Fake::new(&(emit(STARTED) + "sleep 60\n"));
    let mut config = fake.config();
    config.timeout_secs = 1;
    let begin = Instant::now();
    let events = drain(&fake.engine_with(config).start(summarize()).unwrap());
    assert!(begin.elapsed() < Duration::from_secs(5));
    assert_eq!(events[0], AiEvent::Started);
    let message = failure(&events);
    assert!(
        message.contains("did not finish within 1 seconds"),
        "{message}"
    );
    assert!(fake.process_is_dead(Duration::from_secs(2)));
}

// ------------------------------------------------------- tool-use tripwire

#[test]
fn tool_call_is_blocked_and_the_waiting_process_killed() {
    // Real Roder in default mode: announces the tool call, then waits for an
    // approval that never comes. The recording ends there; `sleep` stands in
    // for the wait, and the text after it must never reach the user.
    let scenario = format!(
        "cat '{FIXTURES}/tool_call_waiting_for_approval.jsonl'\nsleep 60\n{}",
        answer("contents of your secret file")
    );
    let fake = Fake::new(&scenario);
    let begin = Instant::now();
    let events = drain(&fake.engine().start(summarize()).unwrap());
    assert!(
        begin.elapsed() < Duration::from_secs(5),
        "must not wait for the tool"
    );
    assert_eq!(events[0], AiEvent::Started);
    assert!(
        !events.iter().any(|e| matches!(e, AiEvent::Delta { .. })),
        "commentary or later text leaked: {events:?}"
    );
    let message = failure(&events);
    assert!(
        message.starts_with("Blocked:") && message.contains("shell"),
        "{message}"
    );
    assert_eq!(terminal_count(&events), 1);
    assert!(fake.process_is_dead(Duration::from_secs(2)));
}

#[test]
fn answer_text_after_a_completed_tool_call_is_discarded() {
    // Plan-mode recording: a tool call that "completed", followed by a
    // normal final answer and turn.completed. Still a failure.
    let fake = Fake::new(&format!("cat '{FIXTURES}/plan_mode_exit_plan_tool.jsonl'"));
    let events = drain(&fake.engine().start(summarize()).unwrap());
    assert!(
        !events.iter().any(|e| matches!(e, AiEvent::Delta { .. })),
        "{events:?}"
    );
    assert!(failure(&events).contains("exit_plan_mode"));
}

// ------------------------------------------------------------------ errors

#[test]
fn signing_in_runs_roders_login_and_reports_its_reason() {
    let login = |script: &str| {
        let fake = Fake::with_preamble(
            &format!("if [ \"$2\" = login ]; then echo \"$@\" > \"$here/login.txt\"; {script}; fi"),
            "",
        );
        (
            RoderEngine::sign_in(&fake.config(), &CancelToken::new()),
            fake.read("login.txt"),
        )
    };
    assert_eq!(login("exit 0"), (Ok(()), "auth login codex\n".into()));
    let (failed, _) =
        login("echo 'Codex sign-in URL: https://x' >&2; echo 'Error: port in use' >&2; exit 1");
    let reason = failed.unwrap_err();
    assert!(reason.starts_with("port in use"), "{reason}");
    assert!(!reason.contains("https://"), "{reason}");

    // Cancelling stops the process, which would otherwise wait for the browser.
    let fake = Fake::with_preamble("if [ \"$2\" = login ]; then sleep 60; fi", "");
    let cancel = CancelToken::new();
    cancel.cancel();
    let start = std::time::Instant::now();
    assert!(RoderEngine::sign_in(&fake.config(), &cancel).is_err());
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn signed_out_roder_gives_a_sign_in_hint() {
    let fake = Fake::new(&format!(
        "cat '{FIXTURES}/auth_missing.jsonl'\n\
         echo 'Error: {{\"message\":\"codex auth is missing; run `roder auth login codex`\"}}' >&2\nexit 1"
    ));
    let events = drain(&fake.engine().start(summarize()).unwrap());
    let message = failure(&events);
    assert!(message.contains("Roder is not signed in"), "{message}");
    assert!(message.contains("roder auth login"));
    assert_eq!(terminal_count(&events), 1);
}

#[test]
fn crash_before_any_event_reports_stderr() {
    let fake = Fake::new(
        "echo 'warning: something odd' >&2\necho 'Error: invalid --model \"x\"; expected canonical' >&2\nexit 1",
    );
    let message = failure(&drain(&fake.engine().start(summarize()).unwrap()));
    assert!(message.contains("rejected the selected model"), "{message}");

    let fake = Fake::new("exit 7");
    let message = failure(&drain(&fake.engine().start(summarize()).unwrap()));
    assert_eq!(message, "Roder exited with status 7.");

    let fake = Fake::new("kill -9 $$");
    let message = failure(&drain(&fake.engine().start(summarize()).unwrap()));
    assert!(message.contains("signal"), "{message}");
}

#[test]
fn malformed_lines_are_skipped_but_pure_garbage_fails() {
    // Noise between valid events is tolerated.
    let scenario =
        "echo 'warning: bypass policy mode is active; tool approvals are auto-approved'\n"
            .to_string()
            + &emit(STARTED)
            + "echo '{\"type\":'\n"
            + "echo\n"
            + "printf '\\377\\376 binary junk\\n'\n"
            + "echo '[1,2,3]'\n"
            + "echo '{\"type\":\"brand.new.event\",\"x\":1}'\n"
            + &delta("fine")
            + &message("fine")
            + &emit(TURN_COMPLETED);
    let fake = Fake::new(&scenario);
    let out = fake.engine().start(summarize()).unwrap().wait().unwrap();
    assert_eq!(
        out,
        AiOutput::Text {
            text: "fine".into()
        }
    );

    // Something that is not Roder at all.
    let fake = Fake::new("echo 'Hello, I am not roder'\necho '<html></html>'");
    let message = failure(&drain(&fake.engine().start(summarize()).unwrap()));
    assert!(message.contains("does not understand"), "{message}");

    // Stream cut off mid-answer.
    let fake = Fake::new(&(emit(STARTED) + &delta("half an ans")));
    let events = drain(&fake.engine().start(summarize()).unwrap());
    assert_eq!(
        failure(&events),
        "Roder exited without finishing its answer."
    );

    // Completed, but nothing was said.
    let fake = Fake::new(&(emit(STARTED) + &emit(TURN_COMPLETED)));
    let message = failure(&drain(&fake.engine().start(summarize()).unwrap()));
    assert!(message.contains("empty answer"), "{message}");
}

#[test]
fn missing_binary_is_reported_on_the_stream_and_in_status() {
    let dir = tempfile::tempdir().unwrap();
    let config = AiConfig {
        enabled: true,
        roder_path: Some(dir.path().join("no-such-roder")),
        model: None,
        timeout_secs: 5,
    };
    // Not this computer's own Roder, whatever it is set to.
    let engine = RoderEngine::with_options(
        config,
        EngineOptions {
            roder_home: Some(RoderHome::at(dir.path())),
            ..EngineOptions::default()
        },
    );
    match engine.status() {
        AiStatus::Unavailable { message } => {
            assert!(
                message.contains("not found at the configured path"),
                "{message}"
            )
        }
        other => panic!("{other:?}"),
    }
    let events = drain(&engine.start(summarize()).unwrap());
    assert_eq!(events.len(), 1);
    assert!(failure(&events).contains("not found at the configured path"));
}

// ------------------------------------------------------------------ status

#[test]
fn status_reports_version_sign_out_and_wrong_binaries() {
    let fake = Fake::new("");
    assert_eq!(
        fake.engine().status(),
        AiStatus::Available {
            version: "9.9.9".into()
        }
    );

    let signed_out = Fake::with_preamble(
        r#"if [ "$1" = "auth" ]; then echo "$3: signed out"; exit 0; fi"#,
        "",
    );
    match signed_out.engine().status() {
        AiStatus::Unavailable { message } => {
            assert!(message.contains("not signed in"), "{message}");
            assert!(message.contains("roder auth login codex"), "{message}");
        }
        other => panic!("{other:?}"),
    }

    let not_roder = Fake::with_preamble(
        r#"if [ "$1" = "--version" ]; then echo "GNU something 1.0"; exit 0; fi"#,
        "",
    );
    assert!(matches!(
        not_roder.engine().status(),
        AiStatus::Unavailable { message } if message.contains("--version")
    ));

    let broken = Fake::with_preamble("echo 'dyld: Library not loaded' >&2; exit 126", "");
    assert!(matches!(
        broken.engine().status(),
        AiStatus::Unavailable { message } if message.contains("could not be run") && message.contains("126")
    ));

    let mut config = fake.config();
    config.enabled = false;
    assert_eq!(fake.engine_with(config).status(), AiStatus::Disabled);
}

// ------------------------------------------------------------- every task

#[test]
fn each_task_produces_its_output_kind() {
    let me = Address::new("Ada Lovelace", "ada@example.com");
    let run = |scenario_answer: &str, task: AiTask| -> (Result<AiOutput, Error>, String) {
        let fake = Fake::new(&answer(scenario_answer));
        let out = fake.engine().start(AiRequest::new(task)).unwrap().wait();
        (out, fake.read("stdin.txt"))
    };

    // Draft reply: body only, the user's instruction is in the prompt.
    let (out, prompt) = run(
        "Hi Bob,\n\nFriday at noon works.\n\nAda",
        AiTask::DraftReply {
            thread: thread(),
            me: me.clone(),
            instructions: rumomail_ai::reply_instructions(
                Some("accept"),
                Some(rumomail_ai::Tone::Friendly),
            ),
        },
    );
    assert_eq!(
        out.unwrap(),
        AiOutput::Draft {
            subject: None,
            body: "Hi Bob,\n\nFriday at noon works.\n\nAda".into()
        }
    );
    assert!(
        prompt.contains("accept\nUse a warm, friendly tone."),
        "{prompt}"
    );
    assert!(prompt.contains("Ada Lovelace <ada@example.com>"));

    // Compose: subject + body.
    let (out, prompt) = run(
        "Subject: Team lunch\n\nHi all,\n\nLunch on Friday?\n\nAda",
        AiTask::Compose {
            prompt: "invite the team to lunch".into(),
            me: me.clone(),
        },
    );
    assert_eq!(
        out.unwrap(),
        AiOutput::Draft {
            subject: Some("Team lunch".into()),
            body: "Hi all,\n\nLunch on Friday?\n\nAda".into()
        }
    );
    assert!(prompt.contains("invite the team to lunch"));

    // Rewrite.
    let (out, prompt) = run(
        "Shorter text.",
        AiTask::Rewrite {
            text: "A much longer text that goes on.".into(),
            style: RewriteStyle::Shorter,
        },
    );
    assert_eq!(
        out.unwrap(),
        AiOutput::Text {
            text: "Shorter text.".into()
        }
    );
    assert!(prompt.contains("clearly shorter"));

    // Natural language -> search query, validated.
    let search = || AiTask::SearchQuery {
        request: "unread invoices from acme with pdfs".into(),
        today: Timestamp::from_secs(1_797_600_000),
        labels: vec!["Work".into()],
    };
    let (out, prompt) = run("`from:acme invoice is:unread filename:pdf`", search());
    assert_eq!(
        out.unwrap(),
        AiOutput::SearchQuery {
            query: "from:acme invoice is:unread filename:pdf".into()
        }
    );
    assert!(prompt.contains("2026-12-18"));
    let (out, _) = run("I would search like this:\nfrom:acme", search());
    assert!(matches!(out, Err(Error::Ai(m)) if m.contains("usable search query")));

    // Triage: validated JSON, labels limited to the offered ones.
    let triage = || AiTask::Triage {
        thread: thread(),
        labels: vec!["Work".into(), "Personal".into()],
    };
    let (out, _) = run(
        "```json\n{\"priority\":\"normal\",\"action\":\"reply\",\"labels\":[\"personal\",\"VIP\"],\"reason\":\"Bob asks a question.\"}\n```",
        triage(),
    );
    match out.unwrap() {
        AiOutput::Triage { suggestion } => {
            assert_eq!(suggestion.priority, TriagePriority::Normal);
            assert_eq!(suggestion.action, TriageAction::Reply);
            assert_eq!(suggestion.labels, ["Personal"]);
            assert_eq!(suggestion.reason, "Bob asks a question.");
        }
        other => panic!("{other:?}"),
    }
    let (out, _) = run("{\"priority\":\"SUPER\",\"action\":\"reply\"}", triage());
    assert!(matches!(out, Err(Error::Ai(m)) if m.contains("valid triage data")));

    // Ask, with history.
    let (out, prompt) = run(
        "Friday at noon.",
        AiTask::Ask {
            thread: thread(),
            question: "When is the lunch?".into(),
            history: vec![("Who wrote?".into(), "Bob.".into())],
        },
    );
    assert_eq!(
        out.unwrap(),
        AiOutput::Text {
            text: "Friday at noon.".into()
        }
    );
    assert!(prompt.contains("When is the lunch?") && prompt.contains("Question: Who wrote?"));
}

#[test]
fn triage_batch_returns_one_validated_entry_per_thread() {
    let json = r#"[{"index":1,"priority":"low","action":"archive","labels":["News"],"reason":"Newsletter."},
{"index":3,"priority":"high","action":"reply","labels":["Hacked"],"reason":"Asks for a decision."}]"#;
    let fake = Fake::new(&answer(json));
    let threads = vec![thread(), thread(), thread()];
    let labels = vec!["News".to_string(), "Work".to_string()];
    let out = fake
        .engine()
        .triage_batch(&threads, &labels, None, &CancelToken::new())
        .unwrap();
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].as_ref().unwrap().labels, ["News"]);
    assert!(out[1].is_none());
    let third = out[2].as_ref().unwrap();
    assert_eq!(third.action, TriageAction::Reply);
    assert!(
        third.labels.is_empty(),
        "labels that were not offered are dropped"
    );
    assert!(fake.read("stdin.txt").contains("=== THREAD 3 of 3 ==="));

    // Empty input needs no model call; garbage is an error; cancel works.
    assert_eq!(
        fake.engine()
            .triage_batch(&[], &labels, None, &CancelToken::new())
            .unwrap(),
        vec![]
    );
    let garbage = Fake::new(&answer("no idea"));
    assert!(matches!(
        garbage
            .engine()
            .triage_batch(&threads, &labels, None, &CancelToken::new()),
        Err(Error::Ai(_))
    ));
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(
        fake.engine().triage_batch(&threads, &labels, None, &cancel),
        Err(Error::Cancelled)
    ));
}

#[test]
fn run_raw_reports_progress_and_outcome() {
    let fake = Fake::new(&answer("raw answer"));
    let mut events = Vec::new();
    let out = fake
        .engine()
        .run_raw("hello", None, &CancelToken::new(), |e| events.push(e));
    assert_eq!(out, RawOutcome::Answer("raw answer".into()));
    assert_eq!(events[0], AiEvent::Started);
    assert_eq!(fake.read("stdin.txt"), "hello");
}

#[test]
fn concurrent_requests_do_not_interfere() {
    let fake = Fake::new(&("sleep 0.3\n".to_string() + &answer("done")));
    let engine = fake.engine();
    let begin = Instant::now();
    let streams: Vec<AiStream> = (0..6).map(|_| engine.start(summarize()).unwrap()).collect();
    for stream in &streams {
        assert_eq!(
            stream.wait().unwrap(),
            AiOutput::Text {
                text: "done".into()
            }
        );
    }
    // Run in parallel, not one after another (6 x 0.3 s).
    assert!(
        begin.elapsed() < Duration::from_millis(1500),
        "{:?}",
        begin.elapsed()
    );
    assert!(fake.boxes().is_empty());
}

// ---- model listing over the app-server (Settings > Assistant) ----

fn list_options(fake: &Fake, timeout: Duration) -> rumomail_ai::models::ListOptions {
    rumomail_ai::models::ListOptions {
        roder_home: Some(RoderHome::at(fake.path().join("home"))),
        sandbox_parent: Some(fake.path().join("boxes")),
        timeout,
    }
}

#[test]
fn models_are_listed_by_the_app_server_in_a_sandbox() {
    let fake = Fake::new(
        r#"[ "$1" = "app-server" ] || exit 2
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"backend":"roder","provider":"codex","model":"gpt-6.3-astra"}}'
printf '%s\n' '{"jsonrpc":"2.0","method":"some/notification","params":{}}'
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"active_backend":"roder","active_provider":"codex","active_model":"gpt-6.3-astra","providers":[{"id":"codex","name":"Codex","authenticated":true,"sort_order":10,"models":[{"id":"gpt-6.3-astra","name":"GPT-6.3 Astra","context_window":500000}]},{"id":"openrouter","name":"OpenRouter","authenticated":false,"models":[{"id":"~google/gemini-helium-latest","name":"Gemini","context_window":1048576}]}]}}'
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"models":[{"id":"grok-4.7","name":"Grok 4.7","backend":"roder","modelProvider":"supergrok","reasoningEfforts":["high"],"isDefault":false}]}}'
sleep 30
"#,
    );
    let begin = Instant::now();
    let catalog = rumomail_ai::models::list_from_app_server(
        &fake.path().join("roder"),
        &list_options(&fake, Duration::from_secs(10)),
    )
    .expect("listed");
    assert!(
        begin.elapsed() < Duration::from_secs(5),
        "stops as soon as both answers are in, not at the deadline"
    );
    assert!(catalog.from_app_server);
    assert_eq!(
        catalog.default_model.as_deref(),
        Some("roder/codex/gpt-6.3-astra")
    );
    assert!(
        catalog
            .model_for("roder/openrouter/~google/gemini-helium-latest")
            .is_some()
    );
    assert!(catalog.model("supergrok", "grok-4.7").is_some());
    assert_eq!(catalog.provider("codex").unwrap().signed_in, Some(true));
    // The requests went in on stdin, the process ran in the sandbox's empty
    // directory with a private config, and both are gone.
    let stdin = fake.read("stdin.txt");
    assert!(stdin.contains("\"initialize\""), "{stdin}");
    assert!(stdin.contains("\"providers/list\""), "{stdin}");
    assert!(stdin.contains("\"model/list\""), "{stdin}");
    assert_eq!(
        fake.read("args.txt").lines().collect::<Vec<_>>(),
        ["app-server", "--listen", "stdio://"]
    );
    assert!(fake.read("cwd.txt").contains("rumomail-ai-"));
    assert!(fake.read("cwd_listing.txt").trim().is_empty());
    assert!(fake.process_is_dead(Duration::from_secs(2)));
    assert!(fake.boxes().is_empty());
}

#[test]
fn a_silent_app_server_is_killed_at_the_deadline() {
    let fake = Fake::new("sleep 30\n");
    let begin = Instant::now();
    let result = rumomail_ai::models::list_from_app_server(
        &fake.path().join("roder"),
        &list_options(&fake, Duration::from_millis(500)),
    );
    assert!(result.is_err(), "{result:?}");
    assert!(begin.elapsed() < Duration::from_secs(3));
    assert!(fake.process_is_dead(Duration::from_secs(2)));
    assert!(fake.boxes().is_empty());
}
