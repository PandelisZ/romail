//! **(Round 4)** Auto-update: the Sparkle 2 facade.
//!
//! Owner: **updater** (`crates/rumomail-platform/src/updater/**`,
//! `scripts/release.sh`, the Sparkle steps of `scripts/bundle.sh`, the
//! Info.plist template, `docs/RELEASE.md`). Contract:
//! `rumomail_core::update` and ARCHITECTURE.md section 21.6.
//!
//! * [`SparkleUpdater`] drives `SPUStandardUpdaterController` from
//!   `Sparkle.framework` embedded in `RumoMail.app/Contents/Frameworks`. The
//!   framework is loaded with `NSBundle -load` at runtime (the binary does
//!   not link it), so `cargo run`, tests and bundles without Sparkle need
//!   no framework; the feed is Info.plist `SUFeedURL` (or a validated
//!   override, [`rumomail_core::update::effective_feed_override`]), the key
//!   `SUPublicEDKey`.
//! * Outside a bundle that embeds Sparkle and carries both keys, the status
//!   is `Unavailable` with a reason and every call is an error, never a
//!   panic.
//! * Every public method may be called from any thread; Sparkle itself is
//!   only touched on the main thread (`main_thread::on_main`). The status
//!   is kept in a mutex that Sparkle's delegate callbacks update.
//! * Installing never interrupts the user: Sparkle's own window offers
//!   "Install and Relaunch" / "Install on Quit"; before any relaunch the
//!   app's [`UpdateHooks::prepare_to_install`] runs (flush drafts and the
//!   outbox) and may postpone the relaunch to the next quit. With
//!   `automatically_download` on, a downloaded update waits as
//!   `ReadyToInstall` for [`Updater::install_and_relaunch`] or the next
//!   quit.
//! * Do not start it in `--demo`: Sparkle relaunches the bundle without the
//!   original arguments, which would reopen the app on the user's real data.
//!   Use [`SparkleUpdater::unavailable`] there.
//! * [`FakeUpdater`] records calls for the app's tests.
//!
//! The end-to-end check (a real bundle that finds, verifies, installs and
//! relaunches into a newer version from an appcast on 127.0.0.1, and
//! rejects a tampered archive) is `scripts/appcast/verify-local-update.sh`,
//! which drives [`harness`].

use parking_lot::Mutex;
use rumomail_core::time::Timestamp;
use rumomail_core::update::{
    FEED_URL_ENV, UpdateConfig, UpdateHooks, Updater, UpdaterStatus, effective_feed_override,
};
use rumomail_core::{Error, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_os = "macos")]
pub mod harness;
#[cfg(target_os = "macos")]
mod sparkle;

/// Info.plist key of the appcast URL.
pub const FEED_URL_KEY: &str = "SUFeedURL";
/// Info.plist key of the EdDSA public key.
pub const PUBLIC_KEY_KEY: &str = "SUPublicEDKey";
/// Sparkle's error domain.
pub const SPARKLE_ERROR_DOMAIN: &str = "SUSparkleErrorDomain";

/// What the running bundle offers Sparkle (read from `NSBundle`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BundleFacts {
    pub in_app_bundle: bool,
    pub framework_present: bool,
    pub feed_url: Option<String>,
    pub public_key: Option<String>,
}

/// Whether Sparkle can run in a bundle with these facts, and if not, the
/// reason shown next to the disabled "Check for Updates…" item.
pub fn availability(facts: &BundleFacts) -> std::result::Result<(), String> {
    if !facts.in_app_bundle {
        return Err("Updates work only in the installed app".into());
    }
    if !facts.framework_present {
        return Err("This build does not include the updater".into());
    }
    let present = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    if !present(&facts.public_key) {
        return Err("This build has no update signing key".into());
    }
    if !present(&facts.feed_url) {
        return Err("This build has no update feed".into());
    }
    Ok(())
}

/// An `NSError` from Sparkle, reduced to what the status needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SparkleError {
    pub domain: String,
    pub code: i64,
    pub message: String,
    /// `(domain, code)` of the `NSUnderlyingErrorKey` chain, outermost
    /// first (Sparkle wraps a failed EdDSA/code-signing validation in
    /// `SUInstallationError`).
    pub underlying: Vec<(String, i64)>,
}

impl SparkleError {
    /// `SUNoUpdateError`: the check found nothing newer.
    pub const NO_UPDATE: i64 = 1001;
    /// `SUSignatureError`: the archive does not match its EdDSA signature.
    pub const SIGNATURE: i64 = 3001;
    /// `SUValidationError`: the update failed code-signing validation.
    pub const VALIDATION: i64 = 3002;
    /// `SUInstallationCanceledError`: the user cancelled authorisation.
    pub const INSTALLATION_CANCELED: i64 = 4007;
    /// `SUInstallationAuthorizeLaterError`.
    pub const AUTHORIZE_LATER: i64 = 4008;

    fn is_sparkle(&self) -> bool {
        self.domain == SPARKLE_ERROR_DOMAIN
    }

    /// The archive or the app inside failed EdDSA or code-signing
    /// validation (here or anywhere down the underlying-error chain).
    pub fn is_signature_rejection(&self) -> bool {
        std::iter::once((self.domain.as_str(), self.code))
            .chain(self.underlying.iter().map(|(d, c)| (d.as_str(), *c)))
            .any(|(domain, code)| {
                domain == SPARKLE_ERROR_DOMAIN && matches!(code, Self::SIGNATURE | Self::VALIDATION)
            })
    }

    /// Outcomes that are not failures: nothing new, or the user said later.
    pub fn is_benign(&self) -> bool {
        self.is_sparkle()
            && matches!(
                self.code,
                Self::NO_UPDATE | Self::INSTALLATION_CANCELED | Self::AUTHORIZE_LATER
            )
    }

    /// The text for `UpdaterStatus::Failed`: Sparkle's localised
    /// description, with a fixed sentence for a rejected archive so the
    /// user (and the tests) can tell tampering from a network error.
    pub fn status_message(&self) -> String {
        if self.is_signature_rejection() {
            return "The update was rejected because its signature is not valid".into();
        }
        if self.message.is_empty() {
            format!("Update failed ({} {})", self.domain, self.code)
        } else {
            self.message.clone()
        }
    }
}

/// The status after Sparkle finished an update cycle (`error` is the
/// cycle's error, if any).
pub fn status_after_cycle(
    previous: &UpdaterStatus,
    error: Option<&SparkleError>,
    now: Timestamp,
) -> UpdaterStatus {
    match error {
        Some(e) if !e.is_benign() => UpdaterStatus::Failed {
            message: e.status_message(),
        },
        // A downloaded update keeps waiting for install (or quit).
        _ if matches!(previous, UpdaterStatus::ReadyToInstall { .. }) => previous.clone(),
        _ => UpdaterStatus::Idle {
            last_check: Some(now),
        },
    }
}

/// The status after Sparkle aborted with `error`.
pub fn status_after_abort(previous: &UpdaterStatus, error: &SparkleError) -> UpdaterStatus {
    if error.is_benign() {
        previous.clone()
    } else {
        UpdaterStatus::Failed {
            message: error.status_message(),
        }
    }
}

/// State shared between the facade (any thread) and Sparkle's delegate
/// (main thread).
pub(crate) struct Shared {
    pub(crate) status: Mutex<UpdaterStatus>,
    pub(crate) config: Mutex<UpdateConfig>,
    /// The validated feed override in effect (env var, then config).
    pub(crate) feed_override: Mutex<Option<String>>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) hooks: Arc<dyn UpdateHooks>,
    /// Sparkle handed over a block that installs now (a background
    /// download, or a relaunch the hooks postponed).
    pub(crate) install_ready: AtomicBool,
    /// The last error Sparkle reported (diagnostics; not shown as is).
    pub(crate) last_error: Mutex<Option<SparkleError>>,
}

impl Shared {
    pub(crate) fn set_status(&self, status: UpdaterStatus) {
        let mut current = self.status.lock();
        if *current != status {
            tracing::debug!(target: "rumomail::updater", ?status, "updater status");
            *current = status;
        }
    }

    fn refresh_feed_override(&self) {
        let env = rumomail_core::config::env::var_result(FEED_URL_ENV).ok();
        let (url, error) = effective_feed_override(&self.config.lock(), env.as_deref());
        if let Some(error) = error {
            tracing::warn!(target: "rumomail::updater", %error, "ignoring the update feed override");
        }
        *self.feed_override.lock() = url;
    }
}

/// The real updater: Sparkle 2 when the bundle embeds it, otherwise a
/// facade that reports `Unavailable`.
pub struct SparkleUpdater {
    shared: Arc<Shared>,
    available: bool,
}

impl SparkleUpdater {
    /// Start Sparkle if the app runs from a bundle that embeds it (call
    /// once, at startup, from any thread; Sparkle starts on the main
    /// thread's next turn). Not in `--demo` (see the module notes).
    pub fn start(hooks: Arc<dyn UpdateHooks>, config: UpdateConfig) -> SparkleUpdater {
        let facts = bundle_facts();
        let shared = Arc::new(Shared {
            status: Mutex::new(UpdaterStatus::Idle { last_check: None }),
            config: Mutex::new(config),
            feed_override: Mutex::new(None),
            hooks,
            install_ready: AtomicBool::new(false),
            last_error: Mutex::new(None),
        });
        shared.refresh_feed_override();
        match availability(&facts) {
            Ok(()) => {
                #[cfg(target_os = "macos")]
                sparkle::start(shared.clone());
                SparkleUpdater {
                    shared,
                    available: cfg!(target_os = "macos"),
                }
            }
            Err(reason) => {
                *shared.status.lock() = UpdaterStatus::Unavailable { reason };
                SparkleUpdater {
                    shared,
                    available: false,
                }
            }
        }
    }

    /// A facade that never starts Sparkle (for `--demo`, tests, or when the
    /// user's build should not update itself).
    pub fn unavailable(reason: impl Into<String>, hooks: Arc<dyn UpdateHooks>) -> SparkleUpdater {
        SparkleUpdater {
            shared: Arc::new(Shared {
                status: Mutex::new(UpdaterStatus::Unavailable {
                    reason: reason.into(),
                }),
                config: Mutex::new(UpdateConfig::default()),
                feed_override: Mutex::new(None),
                hooks,
                install_ready: AtomicBool::new(false),
                last_error: Mutex::new(None),
            }),
            available: false,
        }
    }

    /// A silent background check (Sparkle shows UI only if it finds an
    /// update and automatic downloads are off). The schedule does this by
    /// itself when `automatically_check` is on; this is for tests and the
    /// harness.
    pub fn check_in_background(&self) -> Result<()> {
        self.ensure_available()?;
        #[cfg(target_os = "macos")]
        sparkle::check(self.shared.clone(), false);
        Ok(())
    }

    /// The last error Sparkle reported, with its domain and code (for
    /// diagnostics and the end-to-end harness).
    pub fn last_error(&self) -> Option<SparkleError> {
        self.shared.last_error.lock().clone()
    }

    /// The feed override in effect, if any (for Settings > About and logs).
    pub fn feed_override(&self) -> Option<String> {
        self.shared.feed_override.lock().clone()
    }

    fn ensure_available(&self) -> Result<()> {
        match self.status() {
            UpdaterStatus::Unavailable { reason } => Err(Error::unsupported(&reason)),
            _ if !self.available => Err(Error::unsupported("updates")),
            _ => Ok(()),
        }
    }
}

impl Updater for SparkleUpdater {
    fn status(&self) -> UpdaterStatus {
        self.shared.status.lock().clone()
    }

    fn check_now(&self) -> Result<()> {
        self.ensure_available()?;
        if !self.can_check() {
            return Err(Error::invalid("an update check is already running"));
        }
        self.shared.set_status(UpdaterStatus::Checking);
        #[cfg(target_os = "macos")]
        sparkle::check(self.shared.clone(), true);
        Ok(())
    }

    fn configure(&self, config: &UpdateConfig) -> Result<()> {
        *self.shared.config.lock() = config.clone();
        self.shared.refresh_feed_override();
        if self.available {
            #[cfg(target_os = "macos")]
            sparkle::apply_config(config.clone());
        }
        Ok(())
    }

    fn install_and_relaunch(&self) -> Result<()> {
        self.ensure_available()?;
        if !self.shared.install_ready.load(Ordering::Acquire) {
            return Err(Error::invalid("no update is ready to install"));
        }
        #[cfg(target_os = "macos")]
        sparkle::install_now();
        Ok(())
    }
}

/// Facts about the running bundle.
fn bundle_facts() -> BundleFacts {
    #[cfg(target_os = "macos")]
    {
        if crate::running_from_app_bundle() {
            return sparkle::bundle_facts();
        }
    }
    BundleFacts::default()
}

/// Recording fake for tests.
#[derive(Default)]
pub struct FakeUpdater {
    pub status: Mutex<Option<UpdaterStatus>>,
    pub checks: Mutex<usize>,
    pub configs: Mutex<Vec<UpdateConfig>>,
    pub installs: Mutex<usize>,
}

impl Updater for FakeUpdater {
    fn status(&self) -> UpdaterStatus {
        self.status
            .lock()
            .clone()
            .unwrap_or(UpdaterStatus::Idle { last_check: None })
    }
    fn check_now(&self) -> Result<()> {
        *self.checks.lock() += 1;
        *self.status.lock() = Some(UpdaterStatus::Checking);
        Ok(())
    }
    fn configure(&self, config: &UpdateConfig) -> Result<()> {
        self.configs.lock().push(config.clone());
        Ok(())
    }
    fn install_and_relaunch(&self) -> Result<()> {
        if !matches!(self.status(), UpdaterStatus::ReadyToInstall { .. }) {
            return Err(Error::invalid("no update is ready to install"));
        }
        *self.installs.lock() += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Hooks;
    impl UpdateHooks for Hooks {
        fn prepare_to_install(&self) -> bool {
            true
        }
    }

    fn sparkle_error(code: i64) -> SparkleError {
        SparkleError {
            domain: SPARKLE_ERROR_DOMAIN.into(),
            code,
            message: "msg".into(),
            underlying: Vec::new(),
        }
    }

    #[test]
    fn outside_a_bundle_the_updater_is_unavailable_and_never_panics() {
        let updater = SparkleUpdater::start(Arc::new(Hooks), UpdateConfig::default());
        assert!(matches!(
            updater.status(),
            UpdaterStatus::Unavailable { .. }
        ));
        assert!(!updater.can_check());
        assert!(updater.check_now().is_err());
        assert!(updater.check_in_background().is_err());
        assert!(updater.install_and_relaunch().is_err());
        updater.configure(&UpdateConfig::default()).unwrap();
        let demo = SparkleUpdater::unavailable("Updates are off in the demo", Arc::new(Hooks));
        assert_eq!(
            demo.status(),
            UpdaterStatus::Unavailable {
                reason: "Updates are off in the demo".into()
            }
        );
        assert!(demo.check_now().is_err());
        let fake = FakeUpdater::default();
        assert!(fake.can_check());
        fake.check_now().unwrap();
        assert_eq!(*fake.checks.lock(), 1);
        assert!(!fake.can_check(), "checking");
        assert!(fake.install_and_relaunch().is_err(), "nothing ready");
        *fake.status.lock() = Some(UpdaterStatus::ReadyToInstall {
            version: "0.2.1".into(),
        });
        fake.install_and_relaunch().unwrap();
        assert_eq!(*fake.installs.lock(), 1);
    }

    #[test]
    fn availability_needs_a_bundle_the_framework_a_key_and_a_feed() {
        let full = BundleFacts {
            in_app_bundle: true,
            framework_present: true,
            feed_url: Some("https://example.org/appcast.xml".into()),
            public_key: Some("pk".into()),
        };
        assert_eq!(availability(&full), Ok(()));
        assert!(availability(&BundleFacts::default()).is_err());
        for broken in [
            BundleFacts {
                framework_present: false,
                ..full.clone()
            },
            BundleFacts {
                public_key: None,
                ..full.clone()
            },
            BundleFacts {
                public_key: Some("  ".into()),
                ..full.clone()
            },
            BundleFacts {
                feed_url: None,
                ..full.clone()
            },
        ] {
            let reason = availability(&broken).unwrap_err();
            assert!(!reason.is_empty());
        }
    }

    #[test]
    fn cycle_outcomes_map_to_statuses() {
        let now = Timestamp::from_secs(1_800_000_000);
        let idle = UpdaterStatus::Idle { last_check: None };
        assert_eq!(
            status_after_cycle(&UpdaterStatus::Checking, None, now),
            UpdaterStatus::Idle {
                last_check: Some(now)
            }
        );
        assert_eq!(
            status_after_cycle(
                &UpdaterStatus::Checking,
                Some(&sparkle_error(SparkleError::NO_UPDATE)),
                now
            ),
            UpdaterStatus::Idle {
                last_check: Some(now)
            },
            "nothing new is not a failure"
        );
        let ready = UpdaterStatus::ReadyToInstall {
            version: "0.2.1".into(),
        };
        assert_eq!(status_after_cycle(&ready, None, now), ready);
        match status_after_cycle(&idle, Some(&sparkle_error(SparkleError::SIGNATURE)), now) {
            UpdaterStatus::Failed { message } => {
                assert!(message.contains("signature is not valid"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        let network = SparkleError {
            domain: "NSURLErrorDomain".into(),
            code: -1004,
            message: "Could not connect to the server.".into(),
            underlying: Vec::new(),
        };
        assert_eq!(
            status_after_abort(&UpdaterStatus::Checking, &network),
            UpdaterStatus::Failed {
                message: "Could not connect to the server.".into()
            }
        );
        assert_eq!(
            status_after_abort(&ready, &sparkle_error(SparkleError::INSTALLATION_CANCELED)),
            ready,
            "cancelling authorisation keeps the update waiting"
        );
        let foreign_same_code = SparkleError {
            domain: "Other".into(),
            code: SparkleError::NO_UPDATE,
            message: String::new(),
            underlying: Vec::new(),
        };
        assert!(!foreign_same_code.is_benign());
        // What Sparkle 2.11 reports for a tampered archive (seen in
        // verify-local-update.sh): SUInstallationError wrapping the
        // installer's error wrapping SUValidationError.
        let tampered = SparkleError {
            domain: SPARKLE_ERROR_DOMAIN.into(),
            code: 4005,
            message: "The update is improperly signed and could not be validated.".into(),
            underlying: vec![
                (SPARKLE_ERROR_DOMAIN.into(), 4005),
                (SPARKLE_ERROR_DOMAIN.into(), SparkleError::VALIDATION),
            ],
        };
        assert!(tampered.is_signature_rejection());
        assert!(
            tampered
                .status_message()
                .starts_with("The update was rejected because its signature is not valid")
        );
        assert!(!network.is_signature_rejection());
        assert_eq!(
            foreign_same_code.status_message(),
            "Update failed (Other 1001)"
        );
    }
}
