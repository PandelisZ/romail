//! Cooperative cancellation for blocking work.

use crate::error::{Error, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

/// A cheap, clonable cancellation flag.
///
/// GPUI cancels a `Task` by dropping it, but that only takes effect at an
/// `.await`; a blocking call on a background thread keeps running. Long
/// blocking operations (sync loops, attachment downloads, Roder runs)
/// therefore take a `CancelToken` and poll it between steps.
///
/// Work that sleeps in the kernel (a socket waiting for the server) does not
/// poll: it registers a hook with [`CancelToken::on_cancel`] that wakes it
/// (round 4, engine-items: IMAP IDLE without periodic wake-ups).
#[derive(Clone, Default)]
pub struct CancelToken(Arc<Inner>);

type Hook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Inner {
    flag: AtomicBool,
    next_hook: AtomicU64,
    hooks: parking_lot::Mutex<Vec<(u64, Hook)>>,
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CancelToken")
            .field(&self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation. Idempotent; visible to every clone. Hooks
    /// registered with [`CancelToken::on_cancel`] run once, on the calling
    /// thread, after the flag is set.
    pub fn cancel(&self) {
        if self.0.flag.swap(true, Ordering::SeqCst) {
            return;
        }
        let hooks: Vec<Hook> = self.0.hooks.lock().iter().map(|(_, h)| h.clone()).collect();
        for hook in hooks {
            hook();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.flag.load(Ordering::SeqCst)
    }

    /// `Err(Error::Cancelled)` once cancelled; use with `?` between steps.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Run `hook` when the token is cancelled (at once if it already is),
    /// until the returned guard is dropped. The hook must be quick and must
    /// not block: it typically writes one byte to a wake-up pipe.
    pub fn on_cancel(&self, hook: impl Fn() + Send + Sync + 'static) -> CancelHook {
        let hook: Hook = Arc::new(hook);
        let id = self.0.next_hook.fetch_add(1, Ordering::Relaxed);
        self.0.hooks.lock().push((id, hook.clone()));
        // Cancelled before (or while) registering: the hook may have been
        // missed by `cancel`; running it twice is harmless for a wake-up.
        if self.is_cancelled() {
            hook();
        }
        CancelHook {
            token: Arc::downgrade(&self.0),
            id,
        }
    }
}

/// Keeps a hook registered by [`CancelToken::on_cancel`]; dropping it
/// removes the hook.
#[must_use = "the hook is removed when the guard is dropped"]
pub struct CancelHook {
    token: Weak<Inner>,
    id: u64,
}

impl std::fmt::Debug for CancelHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelHook").field("id", &self.id).finish()
    }
}

impl Drop for CancelHook {
    fn drop(&mut self) {
        if let Some(inner) = self.token.upgrade() {
            inner.hooks.lock().retain(|(id, _)| *id != self.id);
        }
    }
}

/// "Only the latest request matters": each [`Supersede::begin`] cancels the
/// token handed out by the previous call and returns a fresh one, tagged
/// with a generation number.
///
/// This is the cancellation contract for search-as-you-type: the search view
/// keeps one `Supersede`, calls `begin()` on every keystroke, passes the
/// token to `MailStore::list_threads_cancellable` on a background task, and
/// applies a result only if its generation [`Supersede::is_current`]. The
/// query of the previous keystroke is interrupted inside SQLite instead of
/// running to completion on a reader connection.
#[derive(Debug, Default)]
pub struct Supersede {
    current: parking_lot::Mutex<(u64, CancelToken)>,
}

/// A token from [`Supersede::begin`] with the generation it belongs to.
#[derive(Clone, Debug)]
pub struct Generation {
    pub id: u64,
    pub cancel: CancelToken,
}

impl Supersede {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a new request: the previous one is cancelled.
    pub fn begin(&self) -> Generation {
        let mut current = self.current.lock();
        current.1.cancel();
        current.0 += 1;
        current.1 = CancelToken::new();
        Generation {
            id: current.0,
            cancel: current.1.clone(),
        }
    }

    /// Cancel the request in flight without starting another (the search
    /// overlay closed).
    pub fn cancel(&self) {
        self.current.lock().1.cancel();
    }

    /// Whether `generation` is still the latest and not cancelled.
    pub fn is_current(&self, generation: &Generation) -> bool {
        let current = self.current.lock();
        current.0 == generation.id && !generation.cancel.is_cancelled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_generation_cancels_the_previous_one() {
        let s = Supersede::new();
        let first = s.begin();
        assert!(s.is_current(&first));
        assert!(first.cancel.check().is_ok());
        let second = s.begin();
        assert!(first.cancel.is_cancelled(), "typing the next key cancels");
        assert!(!s.is_current(&first));
        assert!(s.is_current(&second));
        assert!(second.id > first.id);
        s.cancel();
        assert!(second.cancel.is_cancelled());
        assert!(!s.is_current(&second));
        // A later request works normally after an explicit cancel.
        let third = s.begin();
        assert!(s.is_current(&third) && !third.cancel.is_cancelled());
    }

    #[test]
    fn clones_share_state() {
        let a = CancelToken::new();
        let b = a.clone();
        assert!(b.check().is_ok());
        a.cancel();
        assert!(b.is_cancelled());
        assert!(matches!(b.check(), Err(Error::Cancelled)));
    }

    #[test]
    fn hooks_run_once_on_cancel_and_not_after_their_guard_is_dropped() {
        use std::sync::atomic::AtomicUsize;
        let token = CancelToken::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let f = fired.clone();
        let _kept = token.on_cancel(move || {
            f.fetch_add(1, Ordering::SeqCst);
        });
        let d = dropped.clone();
        drop(token.on_cancel(move || {
            d.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(fired.load(Ordering::SeqCst), 0);
        token.clone().cancel();
        token.cancel();
        assert_eq!(
            fired.load(Ordering::SeqCst),
            1,
            "once, however often cancelled"
        );
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        // Registering on a cancelled token runs the hook at once.
        let late = Arc::new(AtomicUsize::new(0));
        let l = late.clone();
        let _g = token.on_cancel(move || {
            l.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(late.load(Ordering::SeqCst), 1);
    }
}
