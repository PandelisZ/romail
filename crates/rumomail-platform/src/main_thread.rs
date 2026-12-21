//! Hopping to the main thread. AppKit and the notification-centre delegate
//! only work there; every public entry point of this crate may be called
//! from any thread and uses these helpers.

use dispatch2::{DispatchQueue, DispatchTime};
use objc2::MainThreadMarker;
use std::time::Duration;

/// Run `work` on the main thread, asynchronously (also when already on it,
/// so callers never re-enter AppKit from inside a callback).
pub(crate) fn on_main(work: impl FnOnce(MainThreadMarker) + Send + 'static) {
    DispatchQueue::main().exec_async(move || {
        // The main dispatch queue is drained on the main thread only.
        if let Some(mtm) = MainThreadMarker::new() {
            work(mtm);
        }
    });
}

/// Run `work` on the main thread after `delay`.
pub(crate) fn on_main_after(delay: Duration, work: impl FnOnce(MainThreadMarker) + Send + 'static) {
    let when = DispatchTime::try_from(delay).unwrap_or(DispatchTime::NOW);
    let _ = DispatchQueue::main().after(when, move || {
        if let Some(mtm) = MainThreadMarker::new() {
            work(mtm);
        }
    });
}
