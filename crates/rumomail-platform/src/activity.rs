//! System activity that should make mail sync at once: the Mac woke from
//! sleep, the network path changed, the app came to the front.
//!
//! [`ActivityObserver::install`] registers the observers and publishes
//! [`PlatformEvent::SystemActivity`] on the bus it is given; the app forwards
//! each one to `MailService::note_activity`. Adaptive polling (API accounts)
//! and the IDLE reconnect (IMAP accounts) hang off these.
//!
//! | Event | Source |
//! |---|---|
//! | [`ActivityEvent::Woke`] | `NSWorkspace.didWakeNotification` |
//! | [`ActivityEvent::NetworkChanged`] | `nw_path_monitor` (Network.framework), debounced, only when the new path is usable |
//! | [`ActivityEvent::Focused`] / [`ActivityEvent::Unfocused`] | `NSApplication.didBecomeActive` / `didResignActive` (optional; off when the shell reports focus itself) |
//!
//! Nothing here needs an app bundle, an entitlement or a permission.

use rumomail_core::event::EventBus;
use rumomail_core::platform::PlatformEvent;
use rumomail_core::syncpolicy::ActivityEvent;
use std::sync::Arc;
use std::time::Duration;

/// A burst of path updates (Wi-Fi joins, then DHCP, then a VPN comes up) is
/// reported once, this long after the last update of the burst.
pub const NETWORK_SETTLE: Duration = Duration::from_millis(1500);

/// What to observe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivityOptions {
    pub wake: bool,
    pub network: bool,
    /// App activation/deactivation as `Focused`/`Unfocused`. Leave off when
    /// the UI shell already reports window focus, or the service is told
    /// twice (harmless, but it syncs twice).
    pub app_focus: bool,
}

impl Default for ActivityOptions {
    fn default() -> Self {
        Self {
            wake: true,
            network: true,
            app_focus: false,
        }
    }
}

impl ActivityOptions {
    pub fn all() -> Self {
        Self {
            wake: true,
            network: true,
            app_focus: true,
        }
    }
}

/// Decides which path updates are worth an event. Pure.
///
/// * the first update is the monitor reporting the current state: no event;
/// * an update to an unusable path (offline): no event, there is nothing to
///   sync with, but pending reports are dropped;
/// * any later update to a usable path: one event after the burst settled.
///   The caller debounces with the returned generation: it reports only if
///   [`PathTracker::is_current`] still holds after [`NETWORK_SETTLE`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathTracker {
    seen_first: bool,
    online: Option<bool>,
    generation: u64,
}

impl PathTracker {
    /// Feed one path update; `Some(generation)` = schedule a report.
    pub fn observe(&mut self, usable: bool) -> Option<u64> {
        self.generation += 1;
        self.online = Some(usable);
        if !self.seen_first {
            self.seen_first = true;
            return None;
        }
        usable.then_some(self.generation)
    }

    /// Whether `generation` is still the latest update.
    pub fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    /// Whether the last reported path was usable; `None` before the first
    /// update.
    pub fn online(&self) -> Option<bool> {
        self.online
    }
}

/// The installed observers. Dropping it removes them.
pub struct ActivityObserver {
    #[cfg(target_os = "macos")]
    inner: imp::Installed,
}

impl std::fmt::Debug for ActivityObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActivityObserver")
            .field("online", &self.online())
            .finish()
    }
}

impl ActivityObserver {
    /// Register the observers. May be called from any thread; notification
    /// blocks run on the main queue, the path monitor on its own queue.
    pub fn install(events: Arc<EventBus<PlatformEvent>>, options: ActivityOptions) -> Self {
        #[cfg(target_os = "macos")]
        {
            Self {
                inner: imp::install(events, options),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (events, options);
            Self {}
        }
    }

    /// Whether the network path was usable at the last update; `None` until
    /// the monitor reported once (a few milliseconds after `install`) or
    /// when the network is not observed.
    pub fn online(&self) -> Option<bool> {
        #[cfg(target_os = "macos")]
        {
            self.inner.tracker.lock().online()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }
}

/// Publish one activity event. Also what the observers call.
pub fn publish(events: &EventBus<PlatformEvent>, activity: ActivityEvent) {
    events.publish(PlatformEvent::SystemActivity { activity });
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use block2::RcBlock;
    use dispatch2::{DispatchQueue, DispatchRetained};
    use objc2::rc::Retained;
    use objc2::runtime::{NSObjectProtocol, ProtocolObject};
    use objc2_app_kit::{
        NSApplicationDidBecomeActiveNotification, NSApplicationDidResignActiveNotification,
        NSWorkspace, NSWorkspaceDidWakeNotification,
    };
    use objc2_foundation::{
        NSNotification, NSNotificationCenter, NSNotificationName, NSOperationQueue,
    };
    use parking_lot::Mutex;
    use std::ffi::c_void;
    use std::ptr::NonNull;

    #[link(name = "Network", kind = "framework")]
    unsafe extern "C" {
        fn nw_path_monitor_create() -> *mut c_void;
        fn nw_path_monitor_set_queue(monitor: *mut c_void, queue: *const c_void);
        fn nw_path_monitor_set_update_handler(
            monitor: *mut c_void,
            handler: &block2::DynBlock<dyn Fn(*mut c_void)>,
        );
        fn nw_path_monitor_start(monitor: *mut c_void);
        fn nw_path_monitor_cancel(monitor: *mut c_void);
        fn nw_path_get_status(path: *mut c_void) -> i32;
        fn nw_release(object: *mut c_void);
    }
    /// `nw_path_status_satisfied`.
    const PATH_SATISFIED: i32 = 1;

    type Token = Retained<ProtocolObject<dyn NSObjectProtocol>>;

    struct Monitor(*mut c_void);
    // SAFETY: nw_path_monitor is a thread-safe, reference-counted object.
    unsafe impl Send for Monitor {}
    unsafe impl Sync for Monitor {}

    struct Tokens(Vec<(Retained<NSNotificationCenter>, Token)>);
    // SAFETY: NSNotificationCenter is thread-safe; the observer tokens are
    // opaque objects only ever passed back to `removeObserver:`.
    unsafe impl Send for Tokens {}
    unsafe impl Sync for Tokens {}

    pub struct Installed {
        pub tracker: Arc<Mutex<PathTracker>>,
        tokens: Tokens,
        monitor: Option<Monitor>,
        _queue: Option<DispatchRetained<DispatchQueue>>,
    }

    impl Drop for Installed {
        fn drop(&mut self) {
            for (center, token) in self.tokens.0.drain(..) {
                // SAFETY: the token came from this centre's
                // `addObserverForName:…`.
                unsafe {
                    let _: () = objc2::msg_send![&*center, removeObserver: &*token];
                }
            }
            if let Some(monitor) = self.monitor.take() {
                // SAFETY: the monitor is valid until released; cancel stops
                // further handler calls.
                unsafe {
                    nw_path_monitor_cancel(monitor.0);
                    nw_release(monitor.0);
                }
            }
        }
    }

    fn observe(
        center: &NSNotificationCenter,
        name: &NSNotificationName,
        events: &Arc<EventBus<PlatformEvent>>,
        activity: ActivityEvent,
    ) -> Token {
        let events = events.clone();
        let block = RcBlock::new(move |_: NonNull<NSNotification>| {
            publish(&events, activity);
        });
        // SAFETY: no object filter; the block is `Send` in effect (it owns
        // an `Arc<EventBus>` and a `Copy` enum) and is delivered on the main
        // operation queue.
        unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(name),
                None,
                Some(&NSOperationQueue::mainQueue()),
                &block,
            )
        }
    }

    pub fn install(events: Arc<EventBus<PlatformEvent>>, options: ActivityOptions) -> Installed {
        let mut tokens = Vec::new();
        if options.wake {
            let center = NSWorkspace::sharedWorkspace().notificationCenter();
            // SAFETY: the constant is a valid static notification name.
            let name = unsafe { NSWorkspaceDidWakeNotification };
            let token = observe(&center, name, &events, ActivityEvent::Woke);
            tokens.push((center, token));
        }
        if options.app_focus {
            let center = NSNotificationCenter::defaultCenter();
            // SAFETY: valid static notification names.
            let (active, resigned) = unsafe {
                (
                    NSApplicationDidBecomeActiveNotification,
                    NSApplicationDidResignActiveNotification,
                )
            };
            let token = observe(&center, active, &events, ActivityEvent::Focused);
            tokens.push((center.clone(), token));
            let token = observe(&center, resigned, &events, ActivityEvent::Unfocused);
            tokens.push((center, token));
        }

        let tracker = Arc::new(Mutex::new(PathTracker::default()));
        let (monitor, queue) = if options.network {
            let queue = DispatchQueue::new("com.rumomail.app.network-path", None);
            // SAFETY: plain C API. The handler block is copied by the
            // monitor; it owns only `Arc`s. `path` is valid for the call.
            let monitor = unsafe {
                let monitor = nw_path_monitor_create();
                let tracker = tracker.clone();
                let events = events.clone();
                let handler = RcBlock::new(move |path: *mut c_void| {
                    let usable = nw_path_get_status(path) == PATH_SATISFIED;
                    let Some(generation) = tracker.lock().observe(usable) else {
                        return;
                    };
                    let (tracker, events) = (tracker.clone(), events.clone());
                    let _ = std::thread::Builder::new()
                        .name("rumomail-network-settle".into())
                        .spawn(move || {
                            std::thread::sleep(NETWORK_SETTLE);
                            if tracker.lock().is_current(generation) {
                                publish(&events, ActivityEvent::NetworkChanged);
                            }
                        });
                });
                nw_path_monitor_set_update_handler(monitor, &handler);
                nw_path_monitor_set_queue(
                    monitor,
                    (&*queue as *const DispatchQueue).cast::<c_void>(),
                );
                nw_path_monitor_start(monitor);
                monitor
            };
            (Some(Monitor(monitor)), Some(queue))
        } else {
            (None, None)
        };

        Installed {
            tracker,
            tokens: Tokens(tokens),
            monitor,
            _queue: queue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_path_update_is_the_current_state_not_a_change() {
        let mut tracker = PathTracker::default();
        assert_eq!(tracker.online(), None);
        assert_eq!(tracker.observe(true), None);
        assert_eq!(tracker.online(), Some(true));
    }

    #[test]
    fn going_offline_reports_nothing_and_coming_back_reports_once_per_burst() {
        let mut tracker = PathTracker::default();
        tracker.observe(true);
        // Wi-Fi drops.
        assert_eq!(tracker.observe(false), None);
        assert_eq!(tracker.online(), Some(false));
        // It comes back in three steps: only the last generation is current.
        let a = tracker.observe(true).unwrap();
        let b = tracker.observe(true).unwrap();
        let c = tracker.observe(true).unwrap();
        assert!(!tracker.is_current(a));
        assert!(!tracker.is_current(b));
        assert!(tracker.is_current(c));
    }

    #[test]
    fn a_pending_report_is_dropped_when_the_network_goes_away_again() {
        let mut tracker = PathTracker::default();
        tracker.observe(false);
        let up = tracker.observe(true).unwrap();
        assert_eq!(tracker.observe(false), None);
        assert!(!tracker.is_current(up));
    }

    #[test]
    fn default_options_leave_focus_to_the_shell() {
        let options = ActivityOptions::default();
        assert!(options.wake && options.network && !options.app_focus);
        assert!(ActivityOptions::all().app_focus);
    }
}
