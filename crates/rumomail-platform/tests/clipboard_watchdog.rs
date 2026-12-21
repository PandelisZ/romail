//! The clipboard must not keep a one-time code when RumoMail dies (C1).
//!
//! These tests run a real "holder" process (this test binary re-executed in
//! a child role) that copies a code to a pasteboard and arms the real
//! watchdog helper (`rumomail-clipboard-watchdog`), then kill the holder in
//! various ways and look at the pasteboard from here.
//!
//! The pasteboards are privately named ones, never the user's clipboard;
//! the code path in the helper and in `Pasteboard` is the same for both.
#![cfg(target_os = "macos")]

use rumomail_core::event::EventBus;
use rumomail_core::platform::{Clipboard, PlatformEvent};
use rumomail_core::time::Timestamp;
use rumomail_platform::clipboard::{Pasteboard, WatchdogHelper};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A made-up code. It appears in this file only; the tests check that it
/// never reaches the helper's argv or environment.
const CODE: &str = "493817";
const ROLE_ENV: &str = "RUMOMAIL_TEST_ROLE";
const NAME_ENV: &str = "RUMOMAIL_TEST_PASTEBOARD";
const SECS_ENV: &str = "RUMOMAIL_TEST_CLEAR_AFTER_MS";
const HELPER: &str = env!("CARGO_BIN_EXE_rumomail-clipboard-watchdog");

// ---------------------------------------------------------------------------
// Child roles
// ---------------------------------------------------------------------------

/// Not a test of its own: the entry point of the child processes. Without
/// the role variable (an ordinary test run) it does nothing.
#[test]
fn child_role() {
    let Ok(role) = std::env::var(ROLE_ENV) else {
        return;
    };
    let name = std::env::var(NAME_ENV).expect("pasteboard name");
    let after = Duration::from_millis(
        std::env::var(SECS_ENV)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60_000),
    );
    let pasteboard =
        Pasteboard::named(name).with_watchdog_helper(WatchdogHelper::standalone(HELPER));
    let token = pasteboard.copy_concealed(CODE).expect("copy");
    match role.as_str() {
        // Copies, arms, then just sits there until it is killed.
        "holder" => {
            pasteboard
                .arm_watchdog(token, Timestamp::now().plus(after))
                .expect("arm");
            println!("\nready {}", pasteboard.watchdog_pid().unwrap_or(0));
            park();
        }
        // Arms and disarms again (what the app does once its own timer
        // cleared the code or the user turned auto-clear off).
        "holder-disarm" => {
            pasteboard
                .arm_watchdog(token, Timestamp::now().plus(after))
                .expect("arm");
            let pid = pasteboard.watchdog_pid().unwrap_or(0);
            pasteboard.disarm_watchdog();
            println!("\nready {pid}");
            park();
        }
        // Installs the termination handling like the app does and quits
        // when told to.
        "signals-cooperative" | "signals-stuck" => {
            let events = Arc::new(EventBus::new());
            let rx = events.subscribe();
            let termination = rumomail_platform::signals::install(events).expect("install");
            termination.set_grace(Some(Duration::from_millis(400)));
            termination.guard_clipboard(Arc::new(pasteboard.clone()), token);
            pasteboard
                .arm_watchdog(token, Timestamp::now().plus(after))
                .expect("arm");
            println!("\nready {}", pasteboard.watchdog_pid().unwrap_or(0));
            if role == "signals-cooperative" {
                loop {
                    if rx.recv_blocking().ok() == Some(PlatformEvent::Terminating) {
                        // The code is already gone when the app hears of it.
                        assert_eq!(pasteboard.read_text(), None);
                        std::process::exit(0);
                    }
                }
            }
            park();
        }
        other => panic!("unknown role {other}"),
    }
}

fn park() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A holder process and the pasteboard it writes to. Dropping it kills the
/// holder and releases the pasteboard, also when an assertion failed.
struct Holder {
    child: Child,
    pasteboard: Pasteboard,
    /// Pid of the watchdog helper the holder started.
    helper_pid: i32,
}

impl Holder {
    fn start(role: &str, clear_after: Duration) -> Self {
        let name = format!(
            "com.rumomail.app.test.{}.{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "child_role",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env(ROLE_ENV, role)
            .env(NAME_ENV, &name)
            .env(SECS_ENV, clear_after.as_millis().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the holder");
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(pid) = line.strip_prefix("ready ") {
                    let _ = tx.send(pid.trim().parse::<i32>().unwrap_or(0));
                }
            }
        });
        let pasteboard = Pasteboard::named(name);
        let mut holder = Self {
            child,
            pasteboard,
            helper_pid: 0,
        };
        holder.helper_pid = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the holder did not become ready");
        assert!(holder.helper_pid > 0, "the holder started no watchdog");
        holder
    }

    fn text(&self) -> Option<String> {
        self.pasteboard.read_text()
    }

    fn signal(&self, signal: i32) {
        // SAFETY: sending a signal to our own child.
        let rc = unsafe { libc::kill(self.child.id() as i32, signal) };
        assert_eq!(rc, 0, "kill failed");
    }

    /// Wait for the holder to exit; its exit code, or `None` if a signal
    /// killed it.
    fn wait_exit(&mut self, within: Duration) -> Option<i32> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "the holder did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn helper_running(&self) -> bool {
        process_exists(self.helper_pid)
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // The helper exits on its own once its parent is gone; make sure
        // nothing is left behind even if it would not.
        let gone = wait_until(Duration::from_secs(5), || !process_exists(self.helper_pid));
        if !gone {
            // SAFETY: the pid is the helper this test started.
            unsafe { libc::kill(self.helper_pid, libc::SIGKILL) };
        }
        self.pasteboard.release();
    }
}

fn process_exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn wait_until(within: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The helper's command line and environment as `ps` shows them.
fn ps(pid: i32, format: &str) -> String {
    let out = Command::new("/bin/ps")
        .args(["-E", "-ww", "-o", format, "-p", &pid.to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn kill_dash_nine_clears_the_code() {
    // Deadline far away: only the death of the holder can trigger the clear.
    let mut holder = Holder::start("holder", Duration::from_secs(120));
    assert_eq!(holder.text().as_deref(), Some(CODE));
    assert!(holder.helper_running());

    // The code is not on the helper's command line or in its environment.
    let args = ps(holder.helper_pid, "command=");
    assert!(args.contains("rumomail-clipboard-watchdog"), "{args}");
    assert!(!args.contains(CODE), "the code leaked into ps output");

    let killed_at = Instant::now();
    holder.signal(libc::SIGKILL);
    assert_eq!(holder.wait_exit(Duration::from_secs(5)), None);

    assert!(
        wait_until(Duration::from_secs(5), || holder.text().is_none()),
        "the code is still on the pasteboard after the holder was killed"
    );
    let took = killed_at.elapsed();
    assert!(took < Duration::from_secs(3), "clearing took {took:?}");
    assert!(holder.pasteboard.types().is_empty());
    // Having done its job the helper is gone.
    assert!(wait_until(Duration::from_secs(3), || !holder.helper_running()));
}

#[test]
fn something_copied_after_the_code_survives_the_crash() {
    let mut holder = Holder::start("holder", Duration::from_secs(120));
    assert_eq!(holder.text().as_deref(), Some(CODE));
    // The user copies something else (from any app) before RumoMail dies.
    holder.pasteboard.copy_text("the user's own text").unwrap();

    // The helper notices the new change count and gives up at once, even
    // though the holder is still alive.
    assert!(wait_until(Duration::from_secs(3), || !holder.helper_running()));

    holder.signal(libc::SIGKILL);
    holder.wait_exit(Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(holder.text().as_deref(), Some("the user's own text"));
}

#[test]
fn the_deadline_clears_the_code_while_the_app_is_alive_but_stuck() {
    // The holder never clears anything itself: a frozen app.
    let mut holder = Holder::start("holder", Duration::from_millis(900));
    assert_eq!(holder.text().as_deref(), Some(CODE));
    assert!(
        wait_until(Duration::from_secs(4), || holder.text().is_none()),
        "the code outlived its deadline"
    );
    assert!(holder.child.try_wait().unwrap().is_none(), "holder died");
    assert!(wait_until(Duration::from_secs(3), || !holder.helper_running()));
}

#[test]
fn a_disarmed_watchdog_exits_and_leaves_the_clipboard_alone() {
    let mut holder = Holder::start("holder-disarm", Duration::from_millis(600));
    assert!(wait_until(Duration::from_secs(3), || !holder.helper_running()));
    // Past the deadline, and past the holder's death: untouched.
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(holder.text().as_deref(), Some(CODE));
    holder.signal(libc::SIGKILL);
    holder.wait_exit(Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(holder.text().as_deref(), Some(CODE));
}

#[test]
fn sigterm_clears_the_code_before_the_app_quits() {
    let mut holder = Holder::start("signals-cooperative", Duration::from_secs(120));
    assert_eq!(holder.text().as_deref(), Some(CODE));
    holder.signal(libc::SIGTERM);
    // The app saw `Terminating` and exited by itself, with status 0.
    assert_eq!(holder.wait_exit(Duration::from_secs(5)), Some(0));
    assert_eq!(holder.text(), None);
    // The watchdog was disarmed, not left to time out.
    assert!(wait_until(Duration::from_secs(3), || !holder.helper_running()));
}

#[test]
fn sigint_ends_an_app_that_does_not_quit_and_still_clears() {
    let mut holder = Holder::start("signals-stuck", Duration::from_secs(120));
    assert_eq!(holder.text().as_deref(), Some(CODE));
    let sent = Instant::now();
    holder.signal(libc::SIGINT);
    // Cleared at once, without waiting for the grace period...
    assert!(wait_until(Duration::from_millis(300), || holder
        .text()
        .is_none()));
    // ...and after it the process exits with the conventional status.
    assert_eq!(
        holder.wait_exit(Duration::from_secs(5)),
        Some(128 + libc::SIGINT)
    );
    assert!(sent.elapsed() >= Duration::from_millis(350));
    assert!(wait_until(Duration::from_secs(3), || !holder.helper_running()));
}

#[test]
fn a_second_copy_replaces_the_watch() {
    let pasteboard = Pasteboard::private().with_watchdog_helper(WatchdogHelper::standalone(HELPER));
    let first = pasteboard.copy_concealed(CODE).unwrap();
    pasteboard
        .arm_watchdog(first, Timestamp::now().plus(Duration::from_secs(60)))
        .unwrap();
    let first_helper = pasteboard.watchdog_pid().unwrap() as i32;
    assert!(pasteboard.watchdog_armed());

    // A stale token cannot be armed: only the latest concealed copy.
    let second = pasteboard.copy_concealed("111222").unwrap();
    assert!(
        !pasteboard.watchdog_armed(),
        "a new copy disarms the old watch"
    );
    assert!(
        pasteboard
            .arm_watchdog(first, Timestamp::now().plus(Duration::from_secs(60)))
            .is_err()
    );
    pasteboard
        .arm_watchdog(second, Timestamp::now().plus(Duration::from_secs(60)))
        .unwrap();
    let second_helper = pasteboard.watchdog_pid().unwrap() as i32;
    assert_ne!(first_helper, second_helper);
    assert!(wait_until(Duration::from_secs(3), || !process_exists(
        first_helper
    )));
    assert!(process_exists(second_helper));

    // Quitting normally: cleared now, helper told to go.
    assert!(pasteboard.clear_on_exit(second).unwrap());
    assert_eq!(pasteboard.read_text(), None);
    assert!(!pasteboard.watchdog_armed());
    assert!(wait_until(Duration::from_secs(3), || !process_exists(
        second_helper
    )));

    // A plain copy cannot be watched.
    let plain = pasteboard.copy_text("https://example.com").unwrap();
    assert!(
        pasteboard
            .arm_watchdog(plain, Timestamp::now().plus(Duration::from_secs(60)))
            .is_err()
    );
    pasteboard.release();
}
