//! The Objective-C side: loads `Sparkle.framework` from the bundle, owns the
//! `SPUStandardUpdaterController` and implements the `SPUUpdaterDelegate`
//! methods RumoMail needs. Main thread only; the facade in `mod.rs` hops here
//! through `main_thread::on_main`.

use super::{BundleFacts, FEED_URL_KEY, PUBLIC_KEY_KEY, Shared, SparkleError};
use crate::main_thread::on_main;
use block2::RcBlock;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{NSBundle, NSDate, NSError, NSString};
use rumomail_core::time::Timestamp;
use rumomail_core::update::{UpdateConfig, UpdaterStatus};
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::Ordering;

const FRAMEWORK: &str = "Sparkle.framework";

/// Everything that must live as long as the app (Sparkle holds its
/// delegates weakly).
struct MainState {
    controller: Retained<AnyObject>,
    updater: Retained<AnyObject>,
    delegate: Retained<Delegate>,
}

thread_local! {
    static STATE: RefCell<Option<MainState>> = const { RefCell::new(None) };
}

fn info_string(bundle: &NSBundle, key: &str) -> Option<String> {
    bundle
        .objectForInfoDictionaryKey(&NSString::from_str(key))
        .and_then(|o| o.downcast_ref::<NSString>().map(|s| s.to_string()))
}

fn framework_path(main: &NSBundle) -> Option<String> {
    main.privateFrameworksPath()
        .map(|dir| format!("{dir}/{FRAMEWORK}"))
}

pub(super) fn bundle_facts() -> BundleFacts {
    let main = NSBundle::mainBundle();
    BundleFacts {
        in_app_bundle: true,
        framework_present: framework_path(&main)
            .is_some_and(|p| std::path::Path::new(&p).join("Sparkle").exists()),
        feed_url: info_string(&main, FEED_URL_KEY),
        public_key: info_string(&main, PUBLIC_KEY_KEY),
    }
}

fn error_of(error: &NSError) -> SparkleError {
    let mut underlying = Vec::new();
    let mut next = underlying_error(error);
    // Bounded: Sparkle nests two or three deep.
    while let Some(e) = next.filter(|_| underlying.len() < 6) {
        underlying.push((e.domain().to_string(), e.code() as i64));
        next = underlying_error(&e);
    }
    SparkleError {
        domain: error.domain().to_string(),
        code: error.code() as i64,
        message: error.localizedDescription().to_string(),
        underlying,
    }
}

fn underlying_error(error: &NSError) -> Option<Retained<NSError>> {
    // SAFETY: NSUnderlyingErrorKey is an immutable NSString constant.
    let key = unsafe { objc2_foundation::NSUnderlyingErrorKey };
    error
        .userInfo()
        .objectForKey(key)
        .and_then(|o| o.downcast::<NSError>().ok())
}

fn item_version(item: &AnyObject) -> String {
    // SAFETY: `SUAppcastItem` has `displayVersionString` and
    // `versionString` (both non-null NSString per Sparkle's headers).
    let display: Option<Retained<NSString>> = unsafe { msg_send![item, displayVersionString] };
    let version: Option<Retained<NSString>> = unsafe { msg_send![item, versionString] };
    display
        .or(version)
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn last_check(updater: &AnyObject) -> Option<Timestamp> {
    // SAFETY: `lastUpdateCheckDate` is a nullable NSDate property.
    let date: Option<Retained<NSDate>> = unsafe { msg_send![updater, lastUpdateCheckDate] };
    date.map(|d| Timestamp::from_millis((d.timeIntervalSince1970() * 1000.0) as i64))
}

fn fail(shared: &Shared, message: String) {
    tracing::warn!(target: "rumomail::updater", %message, "Sparkle could not start");
    shared.set_status(UpdaterStatus::Failed { message });
}

/// Load the framework, create the controller, apply the config and start
/// the updater (on the main thread's next turn).
pub(super) fn start(shared: Arc<Shared>) {
    on_main(move |mtm| {
        if STATE.with(|s| s.borrow().is_some()) {
            return;
        }
        let main = NSBundle::mainBundle();
        let Some(path) = framework_path(&main) else {
            return fail(&shared, "Sparkle.framework is missing".into());
        };
        let Some(framework) = NSBundle::bundleWithPath(&NSString::from_str(&path)) else {
            return fail(&shared, "Sparkle.framework is missing".into());
        };
        // SAFETY: loading a framework bundle signed with the app (library
        // validation under the hardened runtime checks the team).
        if let Err(error) = unsafe { framework.loadAndReturnError() } {
            return fail(
                &shared,
                format!("Could not load Sparkle: {}", error.localizedDescription()),
            );
        }
        let Some(class) = AnyClass::get(c"SPUStandardUpdaterController") else {
            return fail(
                &shared,
                "Sparkle has no SPUStandardUpdaterController".into(),
            );
        };
        let delegate = Delegate::new(mtm, shared.clone());
        // SAFETY: the documented initialiser; the delegate is kept alive in
        // STATE (Sparkle references it weakly); no user-driver delegate.
        let controller: Option<Retained<AnyObject>> = unsafe {
            let allocated: Allocated<AnyObject> = msg_send![class, alloc];
            msg_send![
                allocated,
                initWithStartingUpdater: false,
                updaterDelegate: &*delegate,
                userDriverDelegate: Option::<&AnyObject>::None
            ]
        };
        let Some(controller) = controller else {
            return fail(&shared, "Could not create Sparkle's controller".into());
        };
        // SAFETY: `updater` is a non-null readonly property.
        let updater: Retained<AnyObject> = unsafe { msg_send![&controller, updater] };
        apply(&updater, &shared.config.lock().clone());
        // SAFETY: `-[SPUUpdater startUpdater:]` returns BOOL with an
        // NSError out-parameter.
        let started: Result<(), Retained<NSError>> =
            unsafe { msg_send![&updater, startUpdater: _] };
        if let Err(error) = started {
            let error = error_of(&error);
            return fail(
                &shared,
                format!("Updates are not available: {}", error.message),
            );
        }
        shared.set_status(UpdaterStatus::Idle {
            last_check: last_check(&updater),
        });
        tracing::info!(target: "rumomail::updater", "Sparkle started");
        STATE.with(|s| {
            *s.borrow_mut() = Some(MainState {
                controller,
                updater,
                delegate,
            })
        });
    });
}

fn apply(updater: &AnyObject, config: &UpdateConfig) {
    // SAFETY: BOOL properties of SPUUpdater.
    unsafe {
        let _: () =
            msg_send![updater, setAutomaticallyChecksForUpdates: config.automatically_check];
        let _: () =
            msg_send![updater, setAutomaticallyDownloadsUpdates: config.automatically_download];
    }
}

pub(super) fn apply_config(config: UpdateConfig) {
    on_main(move |_| {
        STATE.with(|s| {
            if let Some(state) = s.borrow().as_ref() {
                apply(&state.updater, &config);
            }
        })
    });
}

/// `interactive`: Sparkle's "Check for Updates…" with its progress window;
/// otherwise a silent background check.
pub(super) fn check(shared: Arc<Shared>, interactive: bool) {
    on_main(move |_| {
        STATE.with(|s| {
            let state = s.borrow();
            let Some(state) = state.as_ref() else {
                // Sparkle did not start (its error is already the status,
                // unless a check overwrote it): never leave `Checking`.
                if matches!(*shared.status.lock(), UpdaterStatus::Checking) {
                    shared.set_status(UpdaterStatus::Failed {
                        message: "The updater could not start".into(),
                    });
                }
                return;
            };
            // SAFETY: documented SPUStandardUpdaterController / SPUUpdater
            // methods, called on the main thread.
            unsafe {
                if interactive {
                    let _: () =
                        msg_send![&state.controller, checkForUpdates: Option::<&AnyObject>::None];
                } else {
                    let _: () = msg_send![&state.updater, checkForUpdatesInBackground];
                }
            }
        })
    });
}

/// Run the stored install block after the app's hooks agree.
pub(super) fn install_now() {
    on_main(|_| {
        let delegate = STATE.with(|s| s.borrow().as_ref().map(|st| st.delegate.clone()));
        if let Some(delegate) = delegate {
            delegate.install_if_prepared();
        }
    });
}

pub(super) struct DelegateIvars {
    shared: Arc<Shared>,
    /// The block that installs and relaunches now (Sparkle's
    /// `immediateInstallationBlock` or a postponed relaunch's handler).
    install: RefCell<Option<RcBlock<dyn Fn()>>>,
    /// `prepare_to_install` already said yes for the install in progress.
    prepared: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    // Sparkle calls its delegate on the main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RumoMailSparkleDelegate"]
    #[ivars = DelegateIvars]
    pub(super) struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    impl Delegate {
        /// A validated override (local tests) or nil for Info.plist's feed.
        #[unsafe(method_id(feedURLStringForUpdater:))]
        fn feed_url(&self, _updater: &AnyObject) -> Option<Retained<NSString>> {
            self.ivars()
                .shared
                .feed_override
                .lock()
                .as_deref()
                .map(NSString::from_str)
        }

        /// The app's `[updates]` setting decides; Sparkle never asks.
        #[unsafe(method(updaterShouldPromptForPermissionToCheckForUpdates:))]
        fn should_prompt(&self, _updater: &AnyObject) -> bool {
            false
        }

        #[unsafe(method(updater:didFindValidUpdate:))]
        fn did_find(&self, _updater: &AnyObject, item: &AnyObject) {
            let version = item_version(item);
            tracing::info!(target: "rumomail::updater", %version, "update found");
            let shared = &self.ivars().shared;
            if !matches!(*shared.status.lock(), UpdaterStatus::ReadyToInstall { .. }) {
                shared.set_status(UpdaterStatus::UpdateAvailable { version });
            }
        }

        #[unsafe(method(updaterDidNotFindUpdate:))]
        fn did_not_find(&self, _updater: &AnyObject) {
            self.ivars().shared.set_status(UpdaterStatus::Idle {
                last_check: Some(Timestamp::now()),
            });
        }

        #[unsafe(method(updater:didDownloadUpdate:))]
        fn did_download(&self, _updater: &AnyObject, item: &AnyObject) {
            tracing::info!(target: "rumomail::updater", version = %item_version(item), "update downloaded");
        }

        /// A background download finished and verified: keep the block and
        /// wait for "Install and Relaunch" (or the next quit, which Sparkle
        /// handles by itself).
        #[unsafe(method(updater:willInstallUpdateOnQuit:immediateInstallationBlock:))]
        fn will_install_on_quit(
            &self,
            _updater: &AnyObject,
            item: &AnyObject,
            block: &block2::DynBlock<dyn Fn()>,
        ) -> bool {
            let ivars = self.ivars();
            *ivars.install.borrow_mut() = Some(block.copy());
            ivars.shared.install_ready.store(true, Ordering::Release);
            ivars.shared.set_status(UpdaterStatus::ReadyToInstall {
                version: item_version(item),
            });
            true
        }

        /// Before Sparkle relaunches: flush drafts and the outbox; the app
        /// may postpone (then the update installs on quit or on
        /// `install_and_relaunch`).
        #[unsafe(method(updater:shouldPostponeRelaunchForUpdate:untilInvokingBlock:))]
        fn should_postpone(
            &self,
            _updater: &AnyObject,
            item: &AnyObject,
            block: &block2::DynBlock<dyn Fn()>,
        ) -> bool {
            self.postpone(item, block)
        }

        #[unsafe(method(updater:didAbortWithError:))]
        fn did_abort(&self, _updater: &AnyObject, error: &NSError) {
            let error = error_of(error);
            let shared = &self.ivars().shared;
            *shared.last_error.lock() = Some(error.clone());
            if !error.is_benign() {
                tracing::warn!(target: "rumomail::updater", code = error.code, message = %error.message, "update aborted");
            }
            let next = super::status_after_abort(&shared.status.lock(), &error);
            shared.set_status(next);
        }

        #[unsafe(method(updater:didFinishUpdateCycleForUpdateCheck:error:))]
        fn did_finish_cycle(&self, _updater: &AnyObject, _check: isize, error: Option<&NSError>) {
            let error = error.map(error_of);
            let shared = &self.ivars().shared;
            if let Some(error) = &error {
                *shared.last_error.lock() = Some(error.clone());
            }
            let next = super::status_after_cycle(&shared.status.lock(), error.as_ref(), Timestamp::now());
            shared.set_status(next);
        }
    }
);

impl Delegate {
    fn new(mtm: MainThreadMarker, shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DelegateIvars {
            shared,
            install: RefCell::new(None),
            prepared: Cell::new(false),
        });
        // SAFETY: plain NSObject initialisation.
        unsafe { msg_send![super(this), init] }
    }

    /// `false`: relaunch now; `true`: the app postponed it.
    fn postpone(&self, item: &AnyObject, block: &block2::DynBlock<dyn Fn()>) -> bool {
        let ivars = self.ivars();
        if ivars.prepared.replace(false) || ivars.shared.hooks.prepare_to_install() {
            return false;
        }
        tracing::info!(target: "rumomail::updater", "relaunch postponed by the app");
        *ivars.install.borrow_mut() = Some(block.copy());
        ivars.shared.install_ready.store(true, Ordering::Release);
        ivars.shared.set_status(UpdaterStatus::ReadyToInstall {
            version: item_version(item),
        });
        true
    }

    fn install_if_prepared(&self) {
        let ivars = self.ivars();
        let Some(block) = ivars.install.borrow().clone() else {
            return;
        };
        if !ivars.shared.hooks.prepare_to_install() {
            tracing::info!(target: "rumomail::updater", "install postponed by the app");
            return;
        }
        ivars.prepared.set(true);
        ivars.shared.install_ready.store(false, Ordering::Release);
        block.call(());
    }
}
