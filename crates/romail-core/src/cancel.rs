//! Cooperative cancellation for blocking work.

use crate::error::{Error, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A cheap, clonable cancellation flag.
///
/// GPUI cancels a `Task` by dropping it, but that only takes effect at an
/// `.await`; a blocking call on a background thread keeps running. Long
/// blocking operations (sync loops, attachment downloads, Roder runs)
/// therefore take a `CancelToken` and poll it between steps.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation. Idempotent; visible to every clone.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// `Err(Error::Cancelled)` once cancelled; use with `?` between steps.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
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
}
