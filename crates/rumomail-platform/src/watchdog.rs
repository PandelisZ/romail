//! The clipboard watchdog: a tiny detached helper process that clears a
//! copied one-time code when the app can no longer do it itself (crash,
//! `SIGKILL`, power loss of the process), or when the deadline passes.
//!
//! Contract: [`rumomail_core::platform::ClipboardWatch`]. In short:
//!
//! * the app spawns the helper right after a concealed copy
//!   ([`crate::clipboard::Pasteboard`]'s `arm_watchdog`), in its own session,
//!   and writes one line of JSON to its stdin: the app's pid, the
//!   pasteboard's change count, the **SHA-256** of the copied string and the
//!   deadline. The code itself is never handed over: not in argv, not in the
//!   environment, not on stdin;
//! * the helper polls. As soon as the app is gone or the deadline passed it
//!   clears the pasteboard, but only if the change count still matches and
//!   the digest of what is on the pasteboard still equals the one it was
//!   given; then it exits;
//! * a `disarm` line on stdin while the app is alive makes it exit without
//!   touching anything.
//!
//! The helper writes nothing anywhere: no log, no file, no output.
//!
//! Two ways to run it, both ending in [`run`]:
//!
//! * the stand-alone binary `rumomail-clipboard-watchdog` (this crate's
//!   `[[bin]]`; `scripts/bundle.sh` puts it in `Contents/MacOS`);
//! * the app's own binary started with
//!   [`CLIPBOARD_WATCHDOG_FLAG`](rumomail_core::platform::CLIPBOARD_WATCHDOG_FLAG):
//!   `main` calls [`run_if_requested`] first thing.

use rumomail_core::platform::{
    CLIPBOARD_WATCHDOG_DISARM, CLIPBOARD_WATCHDOG_FLAG, ClipboardWatch, WatchdogStep,
};
use rumomail_core::time::Timestamp;
use sha2::{Digest, Sha256};
use std::io::BufRead;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// File name of the stand-alone helper, looked for next to the running
/// executable.
pub const HELPER_BINARY: &str = "rumomail-clipboard-watchdog";

/// Environment variable naming the pasteboard the helper works on. Unset
/// (always, outside tests and demos) means the general pasteboard. A
/// pasteboard name is not a secret.
pub const PASTEBOARD_ENV: &str = "RUMOMAIL_WATCHDOG_PASTEBOARD";

/// How often the helper looks at the parent and the clock.
const POLL: Duration = Duration::from_millis(250);
/// Polling interval once stdin reached end-of-file without a disarm: the
/// parent has most likely just died, so look again quickly.
const POLL_AFTER_EOF: Duration = Duration::from_millis(40);
/// Hard cap on a watch, whatever deadline the JSON carries: the helper must
/// never linger. Longer than any `auto_clear_secs` the settings offer.
const MAX_WATCH: Duration = Duration::from_secs(15 * 60);

/// Lower-case hex SHA-256 of `text`; what `ClipboardWatch::content_sha256`
/// holds.
pub fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        out.push(char::from_digit(u32::from(byte & 0xf), 16).unwrap_or('0'));
    }
    out
}

/// If the process was started with `--clipboard-watchdog`, run the helper
/// and return `true` (the caller must then return from `main` without doing
/// anything else). Call it first in `main`: before the config is read, the
/// database opened or a window created.
pub fn run_if_requested() -> bool {
    if !std::env::args().any(|arg| arg == CLIPBOARD_WATCHDOG_FLAG) {
        return false;
    }
    run();
    true
}

/// Run the helper: read the watch from stdin, wait, clear if appropriate.
/// Returns when there is nothing left to do. Never prints, never logs.
pub fn run() {
    let pasteboard = rumomail_core::config::env::var_result(PASTEBOARD_ENV)
        .ok()
        .filter(|n| !n.is_empty());
    // Nothing is inherited that could keep the app's files or pipes open:
    // the spawner gives us /dev/null for stdout and stderr.
    let stdin = std::io::stdin();
    let mut line = String::new();
    if stdin.lock().read_line(&mut line).is_err() {
        return;
    }
    let Ok(watch) = serde_json::from_str::<ClipboardWatch>(line.trim()) else {
        return;
    };
    drop(line);

    // Further lines: `disarm`. End-of-file alone means nothing (a crashing
    // app closes the pipe too), it only makes us look at the parent sooner.
    let disarmed = Arc::new(AtomicBool::new(false));
    let eof = Arc::new(AtomicBool::new(false));
    {
        let (disarmed, eof) = (disarmed.clone(), eof.clone());
        let _ = std::thread::Builder::new()
            .name("watchdog-stdin".into())
            .spawn(move || {
                let stdin = std::io::stdin();
                let mut line = String::new();
                loop {
                    line.clear();
                    match stdin.lock().read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if line.trim() == CLIPBOARD_WATCHDOG_DISARM => {
                            disarmed.store(true, Ordering::SeqCst);
                        }
                        Ok(_) => {}
                    }
                }
                eof.store(true, Ordering::SeqCst);
            });
    }

    let hard_stop = Timestamp::now().plus(MAX_WATCH);
    let watch = ClipboardWatch {
        clear_at: Timestamp(watch.clear_at.0.min(hard_stop.0)),
        ..watch
    };
    loop {
        let step = watch.step(
            Timestamp::now(),
            parent_alive(watch.parent_pid),
            disarmed.load(Ordering::SeqCst),
            imp::change_count(pasteboard.as_deref()),
        );
        match step {
            WatchdogStep::Exit => return,
            WatchdogStep::ClearAndExit => {
                imp::clear_if_matching(pasteboard.as_deref(), &watch);
                return;
            }
            WatchdogStep::Wait => {
                let nap = if eof.load(Ordering::SeqCst) {
                    POLL_AFTER_EOF
                } else {
                    POLL
                };
                let until_deadline = Duration::from_millis(
                    u64::try_from(watch.clear_at.0 - Timestamp::now().0).unwrap_or(0),
                );
                std::thread::sleep(nap.min(until_deadline.max(Duration::from_millis(1))));
            }
        }
    }
}

/// Whether the app that armed us still exists. The helper is a direct child
/// of the app, so "our parent is still that pid" is exact and immune to pid
/// reuse: once the app dies we are re-parented (to launchd, pid 1).
fn parent_alive(parent_pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: getppid has no preconditions and cannot fail.
        let ppid = unsafe { libc::getppid() };
        u32::try_from(ppid).is_ok_and(|ppid| ppid == parent_pid)
    }
    #[cfg(not(unix))]
    {
        let _ = parent_pid;
        false
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use objc2::rc::Retained;
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    use objc2_foundation::NSString;

    fn pasteboard(name: Option<&str>) -> Retained<NSPasteboard> {
        match name {
            None => NSPasteboard::generalPasteboard(),
            Some(name) => NSPasteboard::pasteboardWithName(&NSString::from_str(name)),
        }
    }

    pub fn change_count(name: Option<&str>) -> i64 {
        pasteboard(name).changeCount() as i64
    }

    /// `NSPasteboardAccessBehavior` (macOS 15.4+): 0 default, 1 ask,
    /// 2 always allow, 3 always deny. Reading a pasteboard that is not
    /// "always allow" may put a privacy alert in front of the user, which a
    /// background helper must never do.
    fn may_read_silently(pb: &NSPasteboard) -> bool {
        let responds: bool =
            unsafe { objc2::msg_send![pb, respondsToSelector: objc2::sel!(accessBehavior)] };
        if !responds {
            // Older systems have no pasteboard privacy alert.
            return true;
        }
        // SAFETY: the selector exists (checked) and returns an NSInteger.
        let behavior: isize = unsafe { objc2::msg_send![pb, accessBehavior] };
        behavior == 2
    }

    /// Clear the pasteboard if it still holds exactly what the app copied:
    /// same change count and, where the system lets a background process
    /// read the pasteboard without asking the user, the same digest. Where
    /// it does not, the change count alone decides (it changes on every
    /// write by any app, which is also all the in-process auto-clear
    /// checks).
    pub fn clear_if_matching(name: Option<&str>, watch: &ClipboardWatch) -> bool {
        let pb = pasteboard(name);
        if pb.changeCount() as i64 != watch.change_count {
            return false;
        }
        if may_read_silently(&pb) {
            // SAFETY: the constant is a valid static NSString.
            let string_type = unsafe { NSPasteboardTypeString };
            let Some(current) = pb.stringForType(string_type) else {
                // Not a string any more: not ours.
                return false;
            };
            let matches = sha256_hex(&current.to_string()) == watch.content_sha256;
            if !matches {
                return false;
            }
        }
        // Re-check right before clearing: another app may have copied
        // something while we were hashing.
        if pb.changeCount() as i64 != watch.change_count {
            return false;
        }
        pb.clearContents();
        true
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;
    pub fn change_count(_: Option<&str>) -> i64 {
        // No pasteboard: never equal to an armed count, so the helper exits.
        i64::MIN
    }
    pub fn clear_if_matching(_: Option<&str>, _: &ClipboardWatch) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_is_lower_case_hex_sha256() {
        // Test vector from FIPS 180-2.
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(sha256_hex("").len(), 64);
        assert_ne!(sha256_hex("493817"), sha256_hex("493818"));
    }

    /// The digest check: same change count, different content. Cannot
    /// happen through `NSPasteboard` writes (each bumps the count), but the
    /// count is all the helper would otherwise rely on, and the pasteboard
    /// server restarts it from zero when it is relaunched.
    #[cfg(target_os = "macos")]
    #[test]
    fn content_with_another_digest_is_never_cleared() {
        use crate::clipboard::Pasteboard;
        use rumomail_core::platform::Clipboard;

        let pb = Pasteboard::private();
        let token = pb.copy_text("the user's own text").unwrap();
        let name = pb.name().map(str::to_owned);
        let watch = |digest_of: &str, count: i64| ClipboardWatch {
            parent_pid: std::process::id(),
            change_count: count,
            content_sha256: sha256_hex(digest_of),
            clear_at: Timestamp::now(),
        };
        // Right count, wrong content: hands off.
        assert!(!imp::clear_if_matching(
            name.as_deref(),
            &watch("493817", token.0)
        ));
        assert_eq!(pb.read_text().as_deref(), Some("the user's own text"));
        // Right content, wrong count: hands off.
        assert!(!imp::clear_if_matching(
            name.as_deref(),
            &watch("the user's own text", token.0 + 1)
        ));
        assert_eq!(pb.read_text().as_deref(), Some("the user's own text"));
        // Both match: cleared.
        assert!(imp::clear_if_matching(
            name.as_deref(),
            &watch("the user's own text", token.0)
        ));
        assert_eq!(pb.read_text(), None);
        // Nothing on the pasteboard any more: nothing to clear.
        assert!(!imp::clear_if_matching(
            name.as_deref(),
            &watch("the user's own text", pb.change_count())
        ));
        pb.release();
    }

    /// What goes down the pipe to the helper holds no code.
    #[test]
    fn the_watch_handed_to_the_helper_does_not_contain_the_code() {
        let code = "493817";
        let watch = ClipboardWatch {
            parent_pid: 4242,
            change_count: 77,
            content_sha256: sha256_hex(code),
            clear_at: Timestamp(1_000),
        };
        let line = serde_json::to_string(&watch).unwrap();
        assert!(!line.contains(code), "{line}");
        assert!(!format!("{watch:?}").contains(code));
        assert_eq!(
            serde_json::from_str::<ClipboardWatch>(&line).unwrap(),
            watch
        );
    }

    #[test]
    fn the_flag_is_not_present_in_a_test_run() {
        assert!(!run_if_requested());
    }
}
