//! The system clipboard (`NSPasteboard`).
//!
//! One-time codes are written **concealed**: besides the plain-text type the
//! pasteboard item carries the `org.nspasteboard.ConcealedType` and
//! `org.nspasteboard.TransientType` markers (<http://nspasteboard.org>), which
//! clipboard managers honour by not recording the item. The optional
//! auto-clear only clears what RumoMail itself wrote: it compares
//! `NSPasteboard.changeCount` and never reads the clipboard's contents (which
//! would trigger the pasteboard privacy alert on recent macOS versions).

use rumomail_core::error::{Error, Result};
use rumomail_core::event::EventBus;
use rumomail_core::platform::{Clipboard, ClipboardToken, ClipboardWatch, PlatformEvent};
use rumomail_core::time::Timestamp;
use std::sync::Arc;
use std::time::Duration;

/// Marker type: the item is a secret; clipboard managers must not store it.
pub const CONCEALED_TYPE: &str = "org.nspasteboard.ConcealedType";
/// Marker type: the item is short-lived; clipboard managers must not store it.
pub const TRANSIENT_TYPE: &str = "org.nspasteboard.TransientType";

/// [`Clipboard`] on an `NSPasteboard`. Cheap to clone; clones share the
/// watchdog state.
#[derive(Clone)]
pub struct Pasteboard {
    /// `None` = the general (system) pasteboard.
    name: Option<String>,
    /// Where the watchdog helper is; `None` = look it up (see
    /// [`Pasteboard::watchdog_helper`]).
    helper: Option<WatchdogHelper>,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    /// Token and SHA-256 of the latest concealed copy. The digest, not the
    /// text: this struct must never hold a code.
    concealed: parking_lot::Mutex<Option<(ClipboardToken, String)>>,
    /// The running helper: the token it watches, its pid, its stdin.
    watch: parking_lot::Mutex<Option<(ClipboardToken, u32, std::process::ChildStdin)>>,
}

impl std::fmt::Debug for Pasteboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pasteboard")
            .field("name", &self.name)
            .field("watching", &self.shared.watch.lock().is_some())
            .finish()
    }
}

/// How to start the clipboard watchdog helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchdogHelper {
    pub program: std::path::PathBuf,
    /// Arguments. Never anything secret: argv is world-readable.
    pub args: Vec<String>,
}

impl WatchdogHelper {
    /// The stand-alone helper binary at `program` (no arguments).
    pub fn standalone(program: impl Into<std::path::PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
        }
    }

    /// The app's own binary, run with `--clipboard-watchdog`.
    pub fn app_binary(program: impl Into<std::path::PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: vec![rumomail_core::platform::CLIPBOARD_WATCHDOG_FLAG.to_owned()],
        }
    }

    /// The helper for the running executable `exe`:
    ///
    /// 1. `rumomail-clipboard-watchdog` in the same directory (the bundle's
    ///    `Contents/MacOS`, or `target/<profile>` under `cargo run`);
    /// 2. else `exe` itself with `--clipboard-watchdog`, but only when it is
    ///    the app (`rumomail`): a test binary or another host would not
    ///    understand the flag;
    /// 3. else none: nothing is armed and the in-process timer is all there
    ///    is.
    pub fn locate(exe: &std::path::Path) -> Option<Self> {
        let sibling = exe.with_file_name(crate::watchdog::HELPER_BINARY);
        if sibling.is_file() {
            return Some(Self::standalone(sibling));
        }
        (exe.file_name().is_some_and(|name| name == "rumomail")).then(|| Self::app_binary(exe))
    }
}

impl Pasteboard {
    /// The system clipboard.
    pub fn general() -> Self {
        Self {
            name: None,
            helper: None,
            shared: Arc::default(),
        }
    }

    /// A private, uniquely named pasteboard: behaves like the clipboard but
    /// is invisible to the user and other apps. For tests and demos that
    /// must not clobber the real clipboard.
    pub fn private() -> Self {
        Self::named(imp::unique_name())
    }

    /// The pasteboard called `name` (shared between processes that use the
    /// same name). For tests: a second process inspects what the first
    /// wrote.
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            helper: None,
            shared: Arc::default(),
        }
    }

    /// The pasteboard's name; `None` for the general pasteboard.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Use this helper for [`Clipboard::arm_watchdog`] instead of looking
    /// one up.
    pub fn with_watchdog_helper(mut self, helper: WatchdogHelper) -> Self {
        self.helper = Some(helper);
        self
    }

    /// The helper `arm_watchdog` would start, if any.
    pub fn watchdog_helper(&self) -> Option<WatchdogHelper> {
        self.helper.clone().or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| WatchdogHelper::locate(&exe))
        })
    }

    /// Whether a watchdog is currently armed by this handle (or a clone).
    pub fn watchdog_armed(&self) -> bool {
        self.shared.watch.lock().is_some()
    }

    /// Process id of the armed watchdog helper, if one is running.
    pub fn watchdog_pid(&self) -> Option<u32> {
        self.shared.watch.lock().as_ref().map(|(_, pid, _)| *pid)
    }

    /// The plain-text content, if any. **Only for private pasteboards in
    /// tests**: reading the general pasteboard prompts the user on recent
    /// macOS versions and RumoMail never needs to.
    pub fn read_text(&self) -> Option<String> {
        imp::read_text(self.name.as_deref())
    }

    /// `NSPasteboard.changeCount`. Does not read the content.
    pub fn change_count(&self) -> i64 {
        imp::change_count(self.name.as_deref())
    }

    /// The type identifiers currently on the pasteboard.
    pub fn types(&self) -> Vec<String> {
        imp::types(self.name.as_deref())
    }

    /// Release a private pasteboard's resources in the pasteboard server.
    pub fn release(&self) {
        if let Some(name) = &self.name {
            imp::release(name);
        }
    }

    fn disarm(&self) {
        use std::io::Write;
        if let Some((_, _, mut stdin)) = self.shared.watch.lock().take() {
            // The helper exits on this line; a helper that is already gone
            // gives a broken pipe, which is just as good.
            let _ = writeln!(
                stdin,
                "{}",
                rumomail_core::platform::CLIPBOARD_WATCHDOG_DISARM
            );
            let _ = stdin.flush();
        }
    }
}

impl Clipboard for Pasteboard {
    fn copy_concealed(&self, text: &str) -> Result<ClipboardToken> {
        // A new copy supersedes the watched one: its helper would find a
        // different change count and exit on its own, but tell it now.
        self.disarm();
        let token = imp::write(self.name.as_deref(), text, true)?;
        *self.shared.concealed.lock() = Some((token, crate::watchdog::sha256_hex(text)));
        Ok(token)
    }

    fn copy_text(&self, text: &str) -> Result<ClipboardToken> {
        self.disarm();
        *self.shared.concealed.lock() = None;
        imp::write(self.name.as_deref(), text, false)
    }

    fn clear_if_unchanged(&self, token: ClipboardToken) -> Result<bool> {
        imp::clear_if_unchanged(self.name.as_deref(), token)
    }

    fn arm_watchdog(&self, token: ClipboardToken, clear_at: Timestamp) -> Result<()> {
        let digest = match &*self.shared.concealed.lock() {
            Some((copied, digest)) if *copied == token => digest.clone(),
            _ => {
                return Err(Error::Invalid(
                    "the clipboard watchdog can only watch the latest concealed copy".into(),
                ));
            }
        };
        self.disarm();
        let Some(helper) = self.watchdog_helper() else {
            // Not the app and no helper next to the executable (a test
            // binary, an example): the in-process timer is all there is.
            tracing::debug!("no clipboard watchdog helper; nothing armed");
            return Ok(());
        };
        let watch = ClipboardWatch {
            parent_pid: std::process::id(),
            change_count: token.0,
            content_sha256: digest,
            clear_at,
        };
        let (pid, stdin) = spawn_watchdog(&helper, self.name.as_deref(), &watch)?;
        *self.shared.watch.lock() = Some((token, pid, stdin));
        Ok(())
    }

    fn disarm_watchdog(&self) {
        self.disarm();
    }

    fn clear_on_exit(&self, token: ClipboardToken) -> Result<bool> {
        // Clear first: if the process is killed between the two steps the
        // watchdog is still armed and finishes the job.
        let cleared = imp::clear_if_unchanged(self.name.as_deref(), token);
        self.disarm();
        cleared
    }
}

/// Start the helper detached (own session, no inherited terminal, stdout and
/// stderr to `/dev/null`) and hand it the watch on stdin. Returns the pipe
/// that disarms it. The child is reaped by a small thread so it never stays
/// behind as a zombie while the app runs.
fn spawn_watchdog(
    helper: &WatchdogHelper,
    pasteboard: Option<&str>,
    watch: &ClipboardWatch,
) -> Result<(u32, std::process::ChildStdin)> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut command = Command::new(&helper.program);
    command
        .args(&helper.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir("/");
    match pasteboard {
        Some(name) => command.env(crate::watchdog::PASTEBOARD_ENV, name),
        None => command.env_remove(crate::watchdog::PASTEBOARD_ENV),
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the closure runs between fork and exec and only calls
        // `setsid`, which is async-signal-safe. A new session detaches the
        // helper from the app's process group and terminal, so a signal
        // sent to the group (ctrl-c in a terminal, `kill -TERM -<pgid>`)
        // does not take the helper down with the app.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = command
        .spawn()
        .map_err(|e| Error::Io(format!("could not start the clipboard watchdog: {e}")))?;
    let pid = child.id();
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| Error::Io("the clipboard watchdog has no stdin".into()))?;
    let line = serde_json::to_string(watch)
        .map_err(|e| Error::Io(format!("could not encode the clipboard watch: {e}")))?;
    let written = writeln!(stdin, "{line}").and_then(|()| stdin.flush());
    let reaper = std::thread::Builder::new()
        .name("rumomail-watchdog-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    if let Err(error) = reaper {
        tracing::debug!(%error, "could not start the watchdog reaper thread");
    }
    written.map_err(|e| Error::Io(format!("could not arm the clipboard watchdog: {e}")))?;
    Ok((pid, stdin))
}

/// Clear the clipboard after `delay` if it still holds what `token` wrote,
/// then publish [`PlatformEvent::ClipboardAutoClear`]. Returns immediately;
/// the wait happens on a short-lived background thread.
///
/// Dropping the returned [`AutoClear`] does not cancel it; call
/// [`AutoClear::cancel`] to do so (e.g. when the app quits or the user turns
/// the setting off).
pub fn auto_clear(
    clipboard: Arc<dyn Clipboard>,
    token: ClipboardToken,
    delay: Duration,
    events: Option<Arc<EventBus<PlatformEvent>>>,
) -> AutoClear {
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = cancelled.clone();
    let spawned = std::thread::Builder::new()
        .name("rumomail-clipboard-clear".into())
        .spawn(move || {
            // Sleep in slices so a cancel does not keep the thread around
            // for the whole delay.
            let deadline = std::time::Instant::now() + delay;
            loop {
                if flag.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    break;
                }
                std::thread::sleep((deadline - now).min(Duration::from_millis(200)));
            }
            let cleared = clipboard.clear_if_unchanged(token).unwrap_or(false);
            // The in-process timer got there first (or the user copied
            // something else): the watchdog has nothing left to do.
            clipboard.disarm_watchdog();
            if let Some(events) = events {
                events.publish(PlatformEvent::ClipboardAutoClear { cleared });
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not start the clipboard auto-clear timer");
    }
    AutoClear { cancelled }
}

/// Handle to a pending auto-clear.
#[derive(Clone, Debug)]
pub struct AutoClear {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl AutoClear {
    /// Leave the clipboard alone after all.
    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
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

    pub fn unique_name() -> String {
        NSPasteboard::pasteboardWithUniqueName().name().to_string()
    }

    pub fn release(name: &str) {
        // SAFETY: `-[NSPasteboard releaseGlobally]` takes no arguments and
        // returns nothing.
        let _: () = unsafe { objc2::msg_send![&*pasteboard(Some(name)), releaseGlobally] };
    }

    pub fn write(name: Option<&str>, text: &str, concealed: bool) -> Result<ClipboardToken> {
        let pb = pasteboard(name);
        pb.clearContents();
        // SAFETY: the constant is a valid static NSString.
        let string_type = unsafe { NSPasteboardTypeString };
        if !pb.setString_forType(&NSString::from_str(text), string_type) {
            return Err(Error::Io("the pasteboard refused the text".into()));
        }
        if concealed {
            // The markers carry no data; their presence is the signal.
            let empty = NSString::new();
            for marker in [CONCEALED_TYPE, TRANSIENT_TYPE] {
                if !pb.setString_forType(&empty, &NSString::from_str(marker)) {
                    // Without the markers the secret would be recorded by
                    // clipboard managers: take it back rather than leave it.
                    pb.clearContents();
                    return Err(Error::Io(
                        "the pasteboard refused the concealed marker".into(),
                    ));
                }
            }
        }
        Ok(ClipboardToken(pb.changeCount() as i64))
    }

    pub fn clear_if_unchanged(name: Option<&str>, token: ClipboardToken) -> Result<bool> {
        let pb = pasteboard(name);
        if pb.changeCount() as i64 != token.0 {
            return Ok(false);
        }
        pb.clearContents();
        Ok(true)
    }

    pub fn change_count(name: Option<&str>) -> i64 {
        pasteboard(name).changeCount() as i64
    }

    pub fn read_text(name: Option<&str>) -> Option<String> {
        // SAFETY: the constant is a valid static NSString.
        let string_type = unsafe { NSPasteboardTypeString };
        pasteboard(name)
            .stringForType(string_type)
            .map(|s| s.to_string())
    }

    pub fn types(name: Option<&str>) -> Vec<String> {
        pasteboard(name)
            .types()
            .map(|types| types.iter().map(|t| t.to_string()).collect())
            .unwrap_or_default()
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;

    fn unsupported<T>() -> Result<T> {
        Err(Error::Io(
            "the clipboard is only implemented on macOS".into(),
        ))
    }
    pub fn unique_name() -> String {
        String::new()
    }
    pub fn release(_: &str) {}
    pub fn write(_: Option<&str>, _: &str, _: bool) -> Result<ClipboardToken> {
        unsupported()
    }
    pub fn clear_if_unchanged(_: Option<&str>, _: ClipboardToken) -> Result<bool> {
        unsupported()
    }
    pub fn read_text(_: Option<&str>) -> Option<String> {
        None
    }
    pub fn change_count(_: Option<&str>) -> i64 {
        0
    }
    pub fn types(_: Option<&str>) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// Runs against a private pasteboard so the user's clipboard is left
    /// alone; the code path is the same as for the general pasteboard.
    #[test]
    fn concealed_copy_carries_the_marker_types() {
        let pb = Pasteboard::private();
        let token = pb.copy_concealed("493817").unwrap();
        assert_eq!(pb.read_text().as_deref(), Some("493817"));
        let types = pb.types();
        assert!(types.iter().any(|t| t == CONCEALED_TYPE), "{types:?}");
        assert!(types.iter().any(|t| t == TRANSIENT_TYPE), "{types:?}");
        assert!(
            types.iter().any(|t| t == "public.utf8-plain-text"),
            "{types:?}"
        );
        // Nothing else was copied since: the clear goes through.
        assert!(pb.clear_if_unchanged(token).unwrap());
        assert_eq!(pb.read_text(), None);
        pb.release();
    }

    #[test]
    fn plain_copy_has_no_markers() {
        let pb = Pasteboard::private();
        pb.copy_text("https://example.com").unwrap();
        assert_eq!(pb.read_text().as_deref(), Some("https://example.com"));
        let types = pb.types();
        assert!(!types.iter().any(|t| t == CONCEALED_TYPE), "{types:?}");
        assert!(!types.iter().any(|t| t == TRANSIENT_TYPE), "{types:?}");
        pb.release();
    }

    #[test]
    fn clear_is_skipped_when_something_else_was_copied() {
        let pb = Pasteboard::private();
        let code = pb.copy_concealed("493817").unwrap();
        let other = pb.copy_text("something the user copied").unwrap();
        assert_ne!(code, other);
        assert!(!pb.clear_if_unchanged(code).unwrap());
        assert_eq!(pb.read_text().as_deref(), Some("something the user copied"));
        // A second concealed copy replaces the first one entirely.
        let again = pb.copy_concealed("111222").unwrap();
        assert!(!pb.clear_if_unchanged(other).unwrap());
        assert!(pb.clear_if_unchanged(again).unwrap());
        assert!(pb.types().is_empty(), "{:?}", pb.types());
        pb.release();
    }

    #[test]
    fn auto_clear_clears_and_reports() {
        let pb = Pasteboard::private();
        let events = Arc::new(EventBus::new());
        let rx = events.subscribe();
        let token = pb.copy_concealed("493817").unwrap();
        auto_clear(
            Arc::new(pb.clone()),
            token,
            Duration::from_millis(50),
            Some(events.clone()),
        );
        assert_eq!(
            rx.recv_blocking().unwrap(),
            PlatformEvent::ClipboardAutoClear { cleared: true }
        );
        assert_eq!(pb.read_text(), None);

        // The user copied something else in the meantime: left alone.
        let token = pb.copy_concealed("493817").unwrap();
        pb.copy_text("mine").unwrap();
        auto_clear(
            Arc::new(pb.clone()),
            token,
            Duration::from_millis(50),
            Some(events.clone()),
        );
        assert_eq!(
            rx.recv_blocking().unwrap(),
            PlatformEvent::ClipboardAutoClear { cleared: false }
        );
        assert_eq!(pb.read_text().as_deref(), Some("mine"));

        // Cancelled: nothing happens, nothing is reported.
        let token = pb.copy_concealed("777888").unwrap();
        let pending = auto_clear(
            Arc::new(pb.clone()),
            token,
            Duration::from_millis(100),
            Some(events),
        );
        pending.cancel();
        std::thread::sleep(Duration::from_millis(400));
        assert!(rx.try_recv().is_err());
        assert_eq!(pb.read_text().as_deref(), Some("777888"));
        pb.release();
    }
}
