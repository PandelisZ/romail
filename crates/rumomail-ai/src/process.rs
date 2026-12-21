//! Running one child process to completion with line streaming,
//! cancellation and a hard timeout.
//!
//! The caller's thread drives the loop; stdout and stderr are drained by two
//! helper threads so a chatty child can never dead-lock on a full pipe, and
//! the prompt is written to stdin by a third so a child that does not read
//! cannot block us. The loop wakes every [`POLL`] to look at the cancel
//! token and the deadline, which bounds how long a cancel takes.
//!
//! The child gets its own process group and the whole group is killed, so
//! nothing it may have started survives a cancel, a timeout or a tripwire.

use rumomail_core::CancelToken;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How often the loop checks for cancellation and the deadline.
const POLL: Duration = Duration::from_millis(20);
/// Lines longer than this are dropped (Roder's metadata lines reach ~100 KB;
/// nothing we need comes close to this).
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// How much of stderr is kept for error messages.
const STDERR_TAIL_BYTES: usize = 4096;
/// After stdout closes, how long the child may take to exit.
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// After the child exited, how long a still-open stdout may stay silent
/// before we stop listening.
const EXIT_QUIET: Duration = Duration::from_millis(200);

/// What to run.
#[derive(Clone, Debug)]
pub struct RunSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// The complete environment (the parent's is not inherited).
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    /// Written to the child's stdin, which is then closed.
    pub stdin: String,
    pub timeout: Duration,
}

/// Returned by the line handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    /// Kill the child now.
    Stop,
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEnd {
    /// The child exited by itself. `code` is `None` if a signal killed it.
    Exited {
        code: Option<i32>,
        stderr_tail: String,
    },
    /// The cancel token fired; the child was killed.
    Cancelled,
    /// The deadline passed; the child was killed.
    TimedOut,
    /// The line handler returned [`Flow::Stop`]; the child was killed.
    Stopped,
    /// The process could not be started.
    SpawnFailed(String),
}

/// Run `spec`, calling `on_line` for every stdout line (without the line
/// terminator), until the child exits, `cancel` fires, the timeout passes or
/// the handler asks to stop. Blocking; call from a worker thread.
pub fn run(spec: &RunSpec, cancel: &CancelToken, mut on_line: impl FnMut(&str) -> Flow) -> RunEnd {
    if cancel.is_cancelled() {
        return RunEnd::Cancelled;
    }
    let deadline = Instant::now() + spec.timeout;

    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .env_clear()
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .current_dir(&spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return RunEnd::SpawnFailed(err.to_string()),
    };

    // stdin: write the prompt and close, off-thread.
    if let Some(mut stdin) = child.stdin.take() {
        let input = spec.stdin.clone();
        spawn_helper("rumomail-ai-stdin", move || {
            // A child that exits early closes the pipe; that is its problem
            // to report, not ours.
            let _ = stdin.write_all(input.as_bytes());
        });
    }

    // stdout: lines over a channel; the channel closing means EOF.
    let (line_tx, line_rx) = mpsc::channel::<String>();
    if let Some(stdout) = child.stdout.take() {
        spawn_helper("rumomail-ai-stdout", move || {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if buf.len() > MAX_LINE_BYTES {
                    continue;
                }
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim_end_matches(['\n', '\r']);
                if line_tx.send(line.to_string()).is_err() {
                    break;
                }
            }
        });
    }

    // stderr: keep the tail for diagnostics.
    let stderr_tail = Arc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
    if let Some(mut stderr) = child.stderr.take() {
        let tail = stderr_tail.clone();
        spawn_helper("rumomail-ai-stderr", move || {
            let mut chunk = [0u8; 2048];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut tail = tail.lock();
                        tail.extend_from_slice(&chunk[..n]);
                        if tail.len() > STDERR_TAIL_BYTES {
                            let cut = tail.len() - STDERR_TAIL_BYTES;
                            tail.drain(..cut);
                        }
                    }
                }
            }
        });
    }

    let mut exited_at: Option<Instant> = None;
    loop {
        if cancel.is_cancelled() {
            kill_group(&mut child);
            return RunEnd::Cancelled;
        }
        if Instant::now() >= deadline {
            kill_group(&mut child);
            return RunEnd::TimedOut;
        }
        match line_rx.recv_timeout(POLL) {
            Ok(line) => {
                if on_line(&line) == Flow::Stop {
                    kill_group(&mut child);
                    return RunEnd::Stopped;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // Normally stdout closes when the child exits. If something
                // the child started still holds the pipe open, do not wait
                // for it: once the child is gone and the pipe has been quiet
                // for a moment, treat that as the end of output.
                match exited_at {
                    None => {
                        if matches!(child.try_wait(), Ok(Some(_))) {
                            exited_at = Some(Instant::now());
                        }
                    }
                    Some(at) if at.elapsed() >= EXIT_QUIET => break,
                    Some(_) => {}
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // stdout is closed; give the child a moment to exit.
    let exit_deadline = deadline.min(Instant::now() + EXIT_GRACE);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if cancel.is_cancelled() {
            kill_group(&mut child);
            return RunEnd::Cancelled;
        }
        if Instant::now() >= exit_deadline {
            kill_group(&mut child);
            return RunEnd::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // The child is reaped, but anything it left in its group must not
    // linger. (`try_wait` succeeded, so only signal the group, which is
    // identified by the pid we still own until `child` is dropped.)
    signal_group(&child);

    // Let the stderr thread finish its last read.
    std::thread::sleep(Duration::from_millis(5));
    let tail = String::from_utf8_lossy(&stderr_tail.lock())
        .trim()
        .to_string();
    RunEnd::Exited {
        code: status.and_then(|s| s.code()),
        stderr_tail: tail,
    }
}

fn spawn_helper(name: &str, f: impl FnOnce() + Send + 'static) {
    // Thread creation only fails when the process is out of resources; the
    // run then sees EOF / a missing prompt and fails cleanly.
    let _ = std::thread::Builder::new().name(name.to_string()).spawn(f);
}

/// SIGKILL the child's process group.
fn signal_group(child: &Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 1 {
            // SAFETY: `kill` has no memory-safety preconditions. The target
            // is the process group created for this child (`process_group(0)`
            // makes pgid == pid), and the `Child` has not been dropped, so
            // the id still refers to our child's group.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child;
}

/// Kill the child and everything in its process group, then reap it.
fn kill_group(child: &mut Child) {
    signal_group(child);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str, stdin: &str, timeout: Duration) -> RunSpec {
        RunSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            cwd: std::env::temp_dir(),
            stdin: stdin.to_string(),
            timeout,
        }
    }

    fn collect(spec: &RunSpec, cancel: &CancelToken) -> (Vec<String>, RunEnd) {
        let mut lines = Vec::new();
        let end = run(spec, cancel, |l| {
            lines.push(l.to_string());
            Flow::Continue
        });
        (lines, end)
    }

    #[test]
    fn streams_lines_stdin_and_exit_code() {
        let spec = sh(
            "cat; echo second; echo oops >&2; exit 3",
            "first\n",
            Duration::from_secs(10),
        );
        let (lines, end) = collect(&spec, &CancelToken::new());
        assert_eq!(lines, ["first", "second"]);
        assert_eq!(
            end,
            RunEnd::Exited {
                code: Some(3),
                stderr_tail: "oops".into()
            }
        );
    }

    #[test]
    fn environment_is_not_inherited() {
        // SAFETY: test-only; the variable name is unique to this test.
        unsafe { std::env::set_var("RUMOMAIL_AI_PROCESS_TEST_SECRET", "leak") };
        let spec = sh(
            "echo \"[${RUMOMAIL_AI_PROCESS_TEST_SECRET:-unset}]\"",
            "",
            Duration::from_secs(10),
        );
        let (lines, _) = collect(&spec, &CancelToken::new());
        assert_eq!(lines, ["[unset]"]);
    }

    #[test]
    fn cancel_kills_the_whole_group_quickly() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("survived");
        // A grandchild that would create the marker after 2 s if it survived.
        let script = format!(
            "(sleep 2; touch '{}') & echo ready; sleep 30",
            marker.display()
        );
        let spec = sh(&script, "", Duration::from_secs(60));
        let cancel = CancelToken::new();
        let started = Instant::now();
        let end = run(&spec, &cancel, |line| {
            assert_eq!(line, "ready");
            cancel.cancel();
            Flow::Continue
        });
        assert_eq!(end, RunEnd::Cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancel was slow"
        );
        std::thread::sleep(Duration::from_millis(2600));
        assert!(!marker.exists(), "grandchild outlived the cancel");
    }

    #[test]
    fn already_cancelled_never_spawns() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let spec = sh(
            &format!("touch '{}'", marker.display()),
            "",
            Duration::from_secs(10),
        );
        let cancel = CancelToken::new();
        cancel.cancel();
        assert_eq!(collect(&spec, &cancel).1, RunEnd::Cancelled);
        assert!(!marker.exists());
    }

    #[test]
    fn timeout_kills() {
        let spec = sh("echo a; sleep 30", "", Duration::from_millis(300));
        let started = Instant::now();
        let (lines, end) = collect(&spec, &CancelToken::new());
        assert_eq!(lines, ["a"]);
        assert_eq!(end, RunEnd::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn handler_can_stop_the_child() {
        let spec = sh("echo a; echo b; sleep 30", "", Duration::from_secs(60));
        let mut seen = Vec::new();
        let started = Instant::now();
        let end = run(&spec, &CancelToken::new(), |l| {
            seen.push(l.to_string());
            if l == "b" { Flow::Stop } else { Flow::Continue }
        });
        assert_eq!(end, RunEnd::Stopped);
        assert_eq!(seen, ["a", "b"]);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn missing_program_is_a_spawn_failure() {
        let mut spec = sh("true", "", Duration::from_secs(1));
        spec.program = "/nonexistent/rumomail-ai-test-binary".into();
        assert!(matches!(
            collect(&spec, &CancelToken::new()).1,
            RunEnd::SpawnFailed(_)
        ));
    }

    #[test]
    fn large_stdin_and_a_child_that_ignores_it_do_not_block() {
        let big = "x".repeat(4 * 1024 * 1024);
        let spec = sh("echo done", &big, Duration::from_secs(10));
        let started = Instant::now();
        let (lines, end) = collect(&spec, &CancelToken::new());
        assert_eq!(lines, ["done"]);
        assert!(matches!(end, RunEnd::Exited { code: Some(0), .. }));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn invalid_utf8_and_long_output_are_tolerated() {
        let spec = sh(
            "printf 'ok\\377\\n'; head -c 200000 /dev/zero | tr '\\0' 'a'; echo; echo end",
            "",
            Duration::from_secs(10),
        );
        let (lines, end) = collect(&spec, &CancelToken::new());
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("ok"));
        assert_eq!(lines[1].len(), 200_000);
        assert_eq!(lines[2], "end");
        assert!(matches!(end, RunEnd::Exited { code: Some(0), .. }));
    }
}
