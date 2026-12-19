//! **(Round 4)** Auto-update: the Sparkle 2 facade.
//!
//! Owner: **updater** (`crates/romail-platform/src/updater/**`,
//! `scripts/release.sh`, the Sparkle steps of `scripts/bundle.sh`, the
//! Info.plist template, `docs/RELEASE.md`). Contract:
//! `romail_core::update` and ARCHITECTURE.md section 21.6.
//!
//! * [`SparkleUpdater`] drives `SPUStandardUpdaterController` from
//!   `Sparkle.framework` embedded in `Romail.app/Contents/Frameworks` (loaded
//!   with `dlopen` at runtime so `cargo run` and tests need no framework);
//!   the feed is Info.plist `SUFeedURL`, the key `SUPublicEDKey`.
//! * Outside a signed bundle with Sparkle present, the status is
//!   `Unavailable` and every call is a no-op error, never a panic.
//! * [`FakeUpdater`] records calls for the app's tests.
//!
//! STUB (updater): `SparkleUpdater` always reports `Unavailable`.

use parking_lot::Mutex;
use romail_core::update::{UpdateConfig, UpdateHooks, Updater, UpdaterStatus};
use romail_core::{Error, Result};
use std::sync::Arc;

/// The real updater. STUB (updater).
pub struct SparkleUpdater {
    _hooks: Arc<dyn UpdateHooks>,
    config: Mutex<UpdateConfig>,
}

impl SparkleUpdater {
    /// Start Sparkle if the app runs from a bundle that embeds it.
    pub fn start(hooks: Arc<dyn UpdateHooks>, config: UpdateConfig) -> SparkleUpdater {
        SparkleUpdater {
            _hooks: hooks,
            config: Mutex::new(config),
        }
    }
}

impl Updater for SparkleUpdater {
    fn status(&self) -> UpdaterStatus {
        UpdaterStatus::Unavailable {
            reason: if crate::running_from_app_bundle() {
                "Updates are not set up in this build yet".into()
            } else {
                "Updates work only in the installed app".into()
            },
        }
    }
    fn check_now(&self) -> Result<()> {
        Err(Error::unimplemented("updater: check_now"))
    }
    fn configure(&self, config: &UpdateConfig) -> Result<()> {
        *self.config.lock() = config.clone();
        Ok(())
    }
}

/// Recording fake for tests.
#[derive(Default)]
pub struct FakeUpdater {
    pub status: Mutex<Option<UpdaterStatus>>,
    pub checks: Mutex<usize>,
    pub configs: Mutex<Vec<UpdateConfig>>,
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

    #[test]
    fn outside_a_bundle_the_updater_is_unavailable_and_never_panics() {
        let updater = SparkleUpdater::start(Arc::new(Hooks), UpdateConfig::default());
        assert!(matches!(
            updater.status(),
            UpdaterStatus::Unavailable { .. }
        ));
        assert!(!updater.can_check());
        assert!(updater.check_now().is_err());
        updater.configure(&UpdateConfig::default()).unwrap();
        let fake = FakeUpdater::default();
        assert!(fake.can_check());
        fake.check_now().unwrap();
        assert_eq!(*fake.checks.lock(), 1);
        assert!(!fake.can_check(), "checking");
    }
}
