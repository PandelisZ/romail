//! Cold-start instrumentation (P1): how long each stage from process start
//! to the first painted page of cached mail took.
//!
//! Recording is a few atomic operations per mark; the report is printed to
//! stderr only for `rumomail --startup-trace` (or `RUMOMAIL_STARTUP_TRACE=1`).
//! The clock starts at the process's creation time as the kernel recorded
//! it, so time spent in the dynamic loader before `main` is included.
//!
//! Budget: 300 ms to `first_page_presented` on a release build with a
//! populated cache (`ARCHITECTURE.md` section 11).

use parking_lot::Mutex;
use rumomail_core::event::SyncStatus;
use rumomail_core::query::{AccountScope, PageRequest, ThreadPage, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::shared::SharedLabel;
use rumomail_core::store::MailStore;
use rumomail_core::{Account, AccountId, Label};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

struct Trace {
    /// Process creation, expressed on the `Instant` clock.
    origin: Instant,
    marks: Vec<(&'static str, Duration)>,
}

static TRACE: Mutex<Option<Trace>> = Mutex::new(None);
static ENABLED: AtomicBool = AtomicBool::new(false);
static REPORTED: AtomicBool = AtomicBool::new(false);
static QUIT_WHEN_DONE: AtomicBool = AtomicBool::new(false);

/// The marks, in the order a normal launch passes them.
pub const MAIN: &str = "main";
pub const BACKEND_OPEN: &str = "backend_open";
pub const APP_READY: &str = "gpui_ready";
pub const APP_INIT: &str = "app_init";
pub const WINDOW_REQUESTED: &str = "window_requested";
pub const WINDOW_OPENED: &str = "window_opened";
pub const FIRST_FRAME: &str = "first_frame_presented";
pub const FIRST_PAGE: &str = "first_page_rendered";
pub const FIRST_PAGE_PRESENTED: &str = "first_page_presented";

/// What the first frame needs from the cache, read on a background thread
/// while the window server and GPUI are still starting: the accounts with
/// their labels, and the first page of the list the app opens with. The
/// views take it when they are built ([`take_accounts`], [`take_page`]) and
/// read nothing themselves, so the first frame already shows mail.
pub struct FirstAccounts {
    pub accounts: Vec<Account>,
    pub labels: HashMap<AccountId, Vec<Label>>,
    pub sync: HashMap<AccountId, SyncStatus>,
    pub shared: Vec<SharedLabel>,
    pub channels: Vec<rumomail_core::channels::Channel>,
    pub identities: Vec<rumomail_core::identity::Identity>,
}

pub struct FirstPage {
    pub query: ThreadQuery,
    pub total: u64,
    pub page: ThreadPage,
    /// Whom the rows the user alone wrote went to (what the list reads
    /// with every page, `MailStore::thread_recipients`).
    pub recipients: Vec<(rumomail_core::ThreadKey, rumomail_core::Address)>,
}

pub struct FirstPrefs {
    pub density: Option<String>,
    pub send_later: Option<String>,
}

#[derive(Default)]
struct FirstLoad {
    accounts: Option<FirstAccounts>,
    page: Option<FirstPage>,
    prefs: Option<FirstPrefs>,
}

static FIRST_LOAD: Mutex<Option<FirstLoad>> = Mutex::new(None);
static FIRST_FRAME_WAITERS: Mutex<Vec<async_channel::Sender<()>>> = Mutex::new(Vec::new());

static LAUNCHING: AtomicBool = AtomicBool::new(false);

/// Mark that we are in the startup critical path (until the first page or
/// first frame is presented).
pub fn set_launching() {
    LAUNCHING.store(true, Ordering::Relaxed);
}

/// Whether the app is between process start and its first painted page:
/// work the first frame does not need (the menu bar, looking for Roder)
/// waits while this is true. Always false in tests and before `prefetch`.
pub fn launching() -> bool {
    LAUNCHING.load(Ordering::Relaxed) && !reached(FIRST_PAGE_PRESENTED) && !reached(FIRST_FRAME)
}

/// Signal anyone waiting for the first frame to finish painting.
pub fn notify_first_frame() {
    let waiters = std::mem::take(&mut *FIRST_FRAME_WAITERS.lock());
    for tx in waiters {
        let _ = tx.try_send(());
    }
}

/// A receiver that resolves once `FIRST_FRAME` has been presented (immediately
/// if it already happened).
pub fn on_first_frame() -> async_channel::Receiver<()> {
    let (tx, rx) = async_channel::bounded(1);
    if reached(FIRST_FRAME) {
        let _ = tx.try_send(());
        return rx;
    }
    FIRST_FRAME_WAITERS.lock().push(tx);
    if reached(FIRST_FRAME) {
        notify_first_frame();
    }
    rx
}

/// Read what the first frame shows on the calling (background) thread.
pub fn prefetch_now(store: Arc<dyn MailStore>, service: Arc<dyn MailService>, rows: u32) {
    LAUNCHING.store(true, Ordering::Relaxed);
    let accounts = (|| {
        let accounts = store.list_accounts()?;
        let mut labels = HashMap::new();
        let mut sync = HashMap::new();
        for account in &accounts {
            labels.insert(account.id, store.list_labels(account.id)?);
            sync.insert(account.id, service.sync_status(account.id));
        }
        let shared = store.list_shared_labels().unwrap_or_default();
        let channels = store.list_channels(AccountScope::All).unwrap_or_default();
        let identities = store.list_identities(AccountScope::All).unwrap_or_default();
        Ok::<_, rumomail_core::Error>(FirstAccounts {
            accounts,
            labels,
            sync,
            shared,
            channels,
            identities,
        })
    })();
    let query = ThreadQuery::inbox(AccountScope::All);
    let page = (|| {
        let page = store.list_threads(&query, &PageRequest::offset(0, rows))?;
        let total = store.count_threads(&query)?;
        // The rows the user alone wrote show whom they wrote to: read it
        // now too, so the first frame shows it without a second read.
        let alone: Vec<_> = match &accounts {
            Ok(first) => {
                let (_, me) = crate::state::me_of(&first.accounts, first.identities.clone());
                page.threads
                    .iter()
                    .filter(|thread| crate::ui::thread_list::only_sender_is_me(thread, &me))
                    .map(|thread| thread.key.clone())
                    .collect()
            }
            Err(_) => Vec::new(),
        };
        let recipients = if alone.is_empty() {
            Vec::new()
        } else {
            store.thread_recipients(&alone).unwrap_or_default()
        };
        Ok::<_, rumomail_core::Error>(FirstPage {
            query: query.clone(),
            total,
            page,
            recipients,
        })
    })();
    let prefs = FirstPrefs {
        density: store
            .get_setting(crate::ui::settings::prefs::DENSITY_KEY)
            .ok()
            .flatten(),
        send_later: store
            .get_setting(crate::ui::settings::prefs::SEND_LATER_KEY)
            .ok()
            .flatten(),
    };
    // A failed read is simply not offered: the views read again and
    // report the error their usual way.
    *FIRST_LOAD.lock() = Some(FirstLoad {
        accounts: accounts.ok(),
        page: page.ok(),
        prefs: Some(prefs),
    });
    mark("first_load_read");
}

/// Start reading what the first frame shows. Returns at once.
pub fn prefetch(store: Arc<dyn MailStore>, service: Arc<dyn MailService>, rows: u32) {
    LAUNCHING.store(true, Ordering::Relaxed);
    let spawned = std::thread::Builder::new()
        .name("rumomail-first-load".into())
        .spawn(move || prefetch_now(store, service, rows));
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not start the first-load thread");
    }
}

/// The prefetched preferences (`ui.density`, `compose.send_later`), once.
pub fn take_prefs() -> Option<FirstPrefs> {
    FIRST_LOAD.lock().as_mut()?.prefs.take()
}

/// The prefetched accounts, once (and only when the read has finished).
///
/// None at all is an answer too: the first run then starts with its own
/// screen. Only a demo, whose accounts are on their way (`coming`), takes the
/// ordinary path with its loading state.
pub fn take_accounts(coming: bool) -> Option<FirstAccounts> {
    FIRST_LOAD
        .lock()
        .as_mut()?
        .accounts
        .take()
        .filter(|first| !coming || !first.accounts.is_empty())
}

/// The prefetched first page, once, if it is for `query`.
pub fn take_page(query: &ThreadQuery) -> Option<FirstPage> {
    let mut slot = FIRST_LOAD.lock();
    let load = slot.as_mut()?;
    if load.page.as_ref()?.query != *query {
        return None;
    }
    load.page.take().filter(|first| first.total > 0)
}

/// When the kernel created this process, if it can be told.
#[cfg(target_os = "macos")]
fn process_started() -> Option<SystemTime> {
    // SAFETY: `info` is a properly sized, writable `proc_bsdinfo`; the call
    // only writes into it and reports how many bytes it wrote.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let written = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        );
        if written != size {
            return None;
        }
        Some(
            SystemTime::UNIX_EPOCH
                + Duration::from_secs(info.pbi_start_tvsec)
                + Duration::from_micros(info.pbi_start_tvusec),
        )
    }
}

#[cfg(not(target_os = "macos"))]
fn process_started() -> Option<SystemTime> {
    None
}

/// Call first thing in `main`.
pub fn begin() {
    let now = Instant::now();
    let before_main = process_started()
        .and_then(|started| SystemTime::now().duration_since(started).ok())
        // A clock step would give nonsense; anything over 10 s is not a
        // loader delay.
        .filter(|elapsed| *elapsed < Duration::from_secs(10))
        .unwrap_or_default();
    let origin = now.checked_sub(before_main).unwrap_or(now);
    *TRACE.lock() = Some(Trace {
        origin,
        marks: vec![(MAIN, before_main)],
    });
    if rumomail_core::config::env::var_os("RUMOMAIL_STARTUP_TRACE")
        .is_some_and(|v| !v.is_empty() && v != "0")
    {
        ENABLED.store(true, Ordering::Relaxed);
    }
}

/// Print the report once the first page is on screen; with `quit`, the
/// caller ends the app then (`should_quit`).
pub fn enable(quit: bool) {
    ENABLED.store(true, Ordering::Relaxed);
    QUIT_WHEN_DONE.store(quit, Ordering::Relaxed);
    if quit {
        // A measuring run must end even when no page is ever painted (an
        // empty mailbox, a window the system never shows): report what was
        // reached and leave.
        let _ = std::thread::Builder::new()
            .name("rumomail-startup-trace".into())
            .spawn(|| {
                std::thread::sleep(GIVE_UP);
                if !REPORTED.swap(true, Ordering::Relaxed) {
                    let mut marks = marks();
                    marks.sort_by_key(|(_, at)| *at);
                    eprint!("{}", format_report(&marks));
                    eprintln!("  (no page of mail was painted within {GIVE_UP:?})");
                    std::process::exit(3);
                }
            });
    }
}

/// How long `--startup-trace=exit` waits for the first page.
const GIVE_UP: Duration = Duration::from_secs(8);

/// Record that `stage` was reached now. Each stage is recorded once.
pub fn mark(stage: &'static str) {
    let mut trace = TRACE.lock();
    let Some(trace) = trace.as_mut() else {
        return;
    };
    if trace.marks.iter().any(|(name, _)| *name == stage) {
        return;
    }
    trace.marks.push((stage, trace.origin.elapsed()));
}

/// Whether `stage` was reached.
pub fn reached(stage: &'static str) -> bool {
    TRACE
        .lock()
        .as_ref()
        .is_some_and(|trace| trace.marks.iter().any(|(name, _)| *name == stage))
}

/// The marks so far: `(stage, time since process start)`.
pub fn marks() -> Vec<(&'static str, Duration)> {
    TRACE
        .lock()
        .as_ref()
        .map(|trace| trace.marks.clone())
        .unwrap_or_default()
}

/// One line per stage with the time since process start and since the
/// previous stage.
pub fn format_report(marks: &[(&'static str, Duration)]) -> String {
    let mut out = String::from("startup trace (ms since process start, +ms since previous)\n");
    let mut previous = Duration::ZERO;
    for (stage, at) in marks {
        let step = at.saturating_sub(previous);
        out.push_str(&format!(
            "  {stage:<24} {:>8.1}  +{:.1}\n",
            at.as_secs_f64() * 1000.,
            step.as_secs_f64() * 1000.
        ));
        previous = *at;
    }
    out
}

/// Print the report (once) if tracing was asked for. Returns whether the
/// app should now quit (`--startup-trace-exit`).
pub fn finish() -> bool {
    if !ENABLED.load(Ordering::Relaxed) || REPORTED.swap(true, Ordering::Relaxed) {
        return false;
    }
    let mut marks = marks();
    marks.sort_by_key(|(_, at)| *at);
    eprint!("{}", format_report(&marks));
    QUIT_WHEN_DONE.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_lists_stages_with_their_steps() {
        let report = format_report(&[
            (MAIN, Duration::from_millis(12)),
            (WINDOW_REQUESTED, Duration::from_millis(80)),
            (FIRST_PAGE_PRESENTED, Duration::from_millis(210)),
        ]);
        let lines: Vec<&str> = report.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[1].contains("main") && lines[1].contains("12.0"));
        assert!(lines[2].contains("+68.0"));
        assert!(lines[3].contains("210.0") && lines[3].contains("+130.0"));
    }

    #[test]
    fn a_stage_is_recorded_once_and_only_after_begin() {
        begin();
        mark("test_stage");
        let first = marks()
            .into_iter()
            .find(|(name, _)| *name == "test_stage")
            .unwrap()
            .1;
        std::thread::sleep(Duration::from_millis(2));
        mark("test_stage");
        let again = marks()
            .into_iter()
            .find(|(name, _)| *name == "test_stage")
            .unwrap()
            .1;
        assert_eq!(first, again);
        assert!(reached("test_stage") && !reached("never"));
    }
}
