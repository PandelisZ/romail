//! A hard time limit for window-level tests.
//!
//! GPUI's test executor is deterministic and single-threaded:
//! `run_until_parked` returns only when no task is runnable. A view that
//! keeps scheduling work (draw → load → notify → draw …) therefore never
//! returns, and neither `cargo test` nor libtest has a time limit of its
//! own: such a test spins until somebody kills it (T1: a `thread_list`
//! test process was found still running many hours after a round).
//!
//! [`arm`] gives every test a deadline. A watchdog thread (one per test
//! binary) checks the armed tests once a second and, when one is over its
//! limit, prints which and ends the whole process with exit code 124, the
//! code `timeout(1)` uses. Call it first thing in a test, or in the helper
//! every test of a file opens its window with:
//!
//! ```ignore
//! mod hang_guard;
//! fn open_shell(cx: &mut TestAppContext) -> … {
//!     hang_guard::arm();
//!     …
//! }
//! ```
//!
//! The limit is [`DEFAULT_LIMIT`]; `RUMOMAIL_TEST_TIMEOUT_SECS` overrides it
//! (a debugger session, a very slow machine). Calling [`arm`] again on the
//! same thread restarts the clock; the entry goes away when the test's
//! thread ends.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// Far above what any window test needs (the slowest take a few seconds in
/// a debug build on a loaded machine), far below "hours".
pub const DEFAULT_LIMIT: Duration = Duration::from_secs(180);

struct Armed {
    name: String,
    since: Instant,
    limit: Duration,
}

fn registry() -> &'static Mutex<HashMap<ThreadId, Armed>> {
    static REGISTRY: OnceLock<Mutex<HashMap<ThreadId, Armed>>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        std::thread::Builder::new()
            .name("test-hang-guard".into())
            .spawn(watch)
            .expect("the hang guard thread starts");
        Mutex::new(HashMap::new())
    })
}

fn watch() {
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let Some(registry) = REGISTRY_REF.get() else {
            continue;
        };
        let overdue = registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .find(|armed| armed.since.elapsed() > armed.limit)
            .map(|armed| (armed.name.clone(), armed.limit));
        if let Some((name, limit)) = overdue {
            eprintln!(
                "\nhang guard: test `{name}` is still running after {} s; \
                 ending the test process (exit code 124).\n\
                 A window test that never returns is usually a view that keeps \
                 scheduling work, so `run_until_parked` cannot finish.",
                limit.as_secs()
            );
            std::process::exit(124);
        }
    }
}

/// The registry as the watchdog sees it (set once the map exists, so the
/// watchdog never races its own initialisation).
static REGISTRY_REF: OnceLock<&'static Mutex<HashMap<ThreadId, Armed>>> = OnceLock::new();

/// Removes this thread's entry when the test's thread ends.
struct Disarm;

impl Drop for Disarm {
    fn drop(&mut self) {
        if let Some(registry) = REGISTRY_REF.get() {
            registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&std::thread::current().id());
        }
    }
}

thread_local! {
    static DISARM: Disarm = const { Disarm };
}

fn limit_from_env() -> Duration {
    rumomail_core::config::env::var_result("RUMOMAIL_TEST_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or(DEFAULT_LIMIT, Duration::from_secs)
}

/// Give the calling test [`DEFAULT_LIMIT`] (or `RUMOMAIL_TEST_TIMEOUT_SECS`)
/// from now.
pub fn arm() {
    arm_for(limit_from_env());
}

/// Give the calling test `limit` from now.
pub fn arm_for(limit: Duration) {
    let registry = registry();
    REGISTRY_REF.get_or_init(|| registry);
    DISARM.with(|_| {});
    let thread = std::thread::current();
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            thread.id(),
            Armed {
                name: thread.name().unwrap_or("<unnamed>").to_owned(),
                since: Instant::now(),
                limit,
            },
        );
}

/// How many tests are armed right now (the guard's own test).
pub fn armed() -> usize {
    REGISTRY_REF.get().map_or(0, |registry| {
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    })
}

/// Whether `thread` has a deadline right now.
pub fn is_armed(thread: ThreadId) -> bool {
    REGISTRY_REF.get().is_some_and(|registry| {
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&thread)
    })
}
