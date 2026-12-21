//! Termination signals (`SIGTERM`, `SIGINT`, `SIGHUP`).
//!
//! Without a handler these kill the process on the spot and a copied
//! one-time code stays on the clipboard. [`install`] replaces the default
//! action:
//!
//! 1. the signal handler itself only writes one byte to a pipe (the only
//!    thing it may safely do);
//! 2. a watcher thread wakes up, clears the outstanding code
//!    ([`Clipboard::clear_on_exit`], if one was registered with
//!    [`Termination::guard_clipboard`]), and publishes
//!    [`PlatformEvent::Terminating`] so the app can flush and quit;
//! 3. if the process is still alive after the grace period it exits with
//!    the conventional status `128 + signal`, so a `kill` always ends the
//!    app even when the main thread is stuck.
//!
//! `SIGKILL` and crashes cannot be caught; the clipboard watchdog
//! ([`crate::watchdog`]) covers those.

use parking_lot::Mutex;
use rumomail_core::error::{Error, Result};
use rumomail_core::event::EventBus;
use rumomail_core::platform::{Clipboard, ClipboardToken, PlatformEvent};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

/// How long the app gets to quit on its own after
/// [`PlatformEvent::Terminating`] before the process exits regardless.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(3);

/// Write end of the self-pipe; -1 until [`install`] ran.
static PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);
static INSTALLED: AtomicBool = AtomicBool::new(false);

struct State {
    events: Arc<EventBus<PlatformEvent>>,
    guard: Mutex<Option<(Arc<dyn Clipboard>, ClipboardToken)>>,
    requested: AtomicBool,
    grace: Mutex<Option<Duration>>,
}

/// Handle to the installed termination handling. Cheap to clone.
#[derive(Clone)]
pub struct Termination {
    state: Arc<State>,
}

impl std::fmt::Debug for Termination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Termination")
            .field("requested", &self.requested())
            .field("guarding_clipboard", &self.state.guard.lock().is_some())
            .finish()
    }
}

impl Termination {
    /// Remember the concealed copy that must not survive the process:
    /// call right after `copy_concealed`. Replaces an earlier guard.
    pub fn guard_clipboard(&self, clipboard: Arc<dyn Clipboard>, token: ClipboardToken) {
        *self.state.guard.lock() = Some((clipboard, token));
    }

    /// Forget the guard (the code was cleared, or auto-clear is off and the
    /// user wants the code to stay).
    pub fn release_clipboard(&self) {
        *self.state.guard.lock() = None;
    }

    /// Clear the guarded code now, if it is still on the clipboard, and
    /// disarm its watchdog. For the ordinary quit path (`cmd-q`), which is
    /// not a signal. Returns whether something was cleared.
    pub fn clear_outstanding(&self) -> bool {
        let guard = self.state.guard.lock().take();
        match guard {
            Some((clipboard, token)) => clipboard.clear_on_exit(token).unwrap_or(false),
            None => false,
        }
    }

    /// Whether a termination signal has arrived.
    pub fn requested(&self) -> bool {
        self.state.requested.load(Ordering::SeqCst)
    }

    /// Change the grace period; `None` = never force the exit (the app is
    /// then solely responsible for quitting on `Terminating`).
    pub fn set_grace(&self, grace: Option<Duration>) {
        *self.state.grace.lock() = grace;
    }

    /// What the watcher thread does for a signal: clear, publish, and
    /// (after the grace period) exit with `128 + signal`.
    fn handle(&self, signal: i32) {
        if self.state.requested.swap(true, Ordering::SeqCst) {
            return;
        }
        self.clear_outstanding();
        self.state.events.publish(PlatformEvent::Terminating);
        let grace = *self.state.grace.lock();
        if let Some(grace) = grace {
            std::thread::sleep(grace);
            // Still here: the app did not quit. A late copy may have been
            // guarded in the meantime.
            self.clear_outstanding();
            // SAFETY: `_exit` is always safe to call; it skips atexit
            // handlers, which could block on the stuck main thread.
            unsafe { libc::_exit(128 + signal) };
        }
    }
}

extern "C" fn on_signal(signal: libc::c_int) {
    let fd = PIPE_WRITE.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = signal as u8;
        // SAFETY: `write` is async-signal-safe; the fd stays open for the
        // life of the process. A full pipe (EAGAIN) means a wake-up is
        // already pending.
        unsafe { libc::write(fd, std::ptr::addr_of!(byte).cast(), 1) };
    }
}

/// Install the handlers. Once per process; a second call fails. The
/// handlers stay for the life of the process.
pub fn install(events: Arc<EventBus<PlatformEvent>>) -> Result<Termination> {
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return Err(Error::Invalid(
            "termination handling is already installed".into(),
        ));
    }
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid array of two ints.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        INSTALLED.store(false, Ordering::SeqCst);
        return Err(Error::Io(format!(
            "pipe: {}",
            std::io::Error::last_os_error()
        )));
    }
    let [read_fd, write_fd] = fds;
    // SAFETY: plain fcntl calls on fds we own. Close-on-exec keeps the pipe
    // out of child processes (the watchdog helper); the write end is
    // non-blocking so the handler can never block.
    unsafe {
        libc::fcntl(read_fd, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(write_fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let flags = libc::fcntl(write_fd, libc::F_GETFL);
        libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    PIPE_WRITE.store(write_fd, Ordering::SeqCst);

    let termination = Termination {
        state: Arc::new(State {
            events,
            guard: Mutex::new(None),
            requested: AtomicBool::new(false),
            grace: Mutex::new(Some(DEFAULT_GRACE)),
        }),
    };
    let watcher = termination.clone();
    std::thread::Builder::new()
        .name("rumomail-signals".into())
        .spawn(move || {
            loop {
                let mut byte = 0u8;
                // SAFETY: reading one byte into a valid buffer.
                let n = unsafe { libc::read(read_fd, std::ptr::addr_of_mut!(byte).cast(), 1) };
                if n == 1 {
                    watcher.handle(i32::from(byte));
                    continue;
                }
                // End of file cannot happen (the write end is never
                // closed); any error but an interrupted read ends the
                // thread.
                let interrupted = n < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted;
                if !interrupted {
                    return;
                }
            }
        })
        .map_err(|e| Error::Io(format!("could not start the signal thread: {e}")))?;

    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: a zeroed sigaction is valid; the handler is an
        // `extern "C" fn(c_int)` that only calls `write`. SA_RESTART keeps
        // interrupted system calls elsewhere in the app working.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(Error::Io(format!(
                    "sigaction({signal}): {}",
                    std::io::Error::last_os_error()
                )));
            }
        }
    }
    Ok(termination)
}
