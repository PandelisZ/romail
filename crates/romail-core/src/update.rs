//! **(Round 4)** Auto-update contract (Sparkle 2). Implemented by
//! `romail-platform::updater` (`SparkleUpdater`, plus a recording fake);
//! consumed by the app (menu "Check for Updates…", palette, Settings >
//! General). See `docs/RELEASE.md`.
//!
//! Rules: updates are verified by Sparkle's EdDSA signature (public key
//! `SUPublicEDKey` in Info.plist) and the Developer ID signature; the
//! private key never leaves the user's login Keychain. An update never
//! interrupts the user mid-compose: it installs on quit or when the user
//! chooses "Install and Relaunch", and drafts and the outbox are flushed
//! first ([`UpdateHooks::prepare_to_install`]).

use crate::error::Result;
use serde::{Deserialize, Serialize};

/// `[updates]` in `config.toml`; mirrored into Sparkle's own defaults
/// (`SUAutomaticallyUpdate`, `SUEnableAutomaticChecks`) by the updater.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    /// Check for updates in the background (Sparkle's schedule, daily).
    pub automatically_check: bool,
    /// Download updates in the background; they still install only on quit
    /// or "Install and Relaunch".
    pub automatically_download: bool,
    /// Override of the appcast URL for testing a local appcast served from
    /// 127.0.0.1 (never written by the UI; Info.plist `SUFeedURL` is the
    /// default). `https` only, except loopback.
    pub feed_url_override: Option<String>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            automatically_check: true,
            automatically_download: false,
            feed_url_override: None,
        }
    }
}

/// What the updater can report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdaterStatus {
    /// Not running from a signed bundle with Sparkle embedded (`cargo run`,
    /// tests): "Check for Updates…" is disabled with this reason.
    Unavailable {
        reason: String,
    },
    Idle {
        last_check: Option<crate::time::Timestamp>,
    },
    Checking,
    /// An update was found; Sparkle shows its own window.
    UpdateAvailable {
        version: String,
    },
    /// Downloaded and verified; installs on quit or "Install and Relaunch".
    ReadyToInstall {
        version: String,
    },
    Failed {
        message: String,
    },
}

/// The app's side of an install: flush drafts and the outbox and say
/// whether now is a good moment (no composer with unsaved edits).
pub trait UpdateHooks: Send + Sync + 'static {
    /// Called on the main thread before Sparkle relaunches. Return `false`
    /// to postpone to the next quit.
    fn prepare_to_install(&self) -> bool;
}

/// The updater facade. Methods are cheap and non-blocking; Sparkle's UI is
/// its own.
pub trait Updater: Send + Sync + 'static {
    fn status(&self) -> UpdaterStatus;
    /// "Check for Updates…" (user-initiated: Sparkle shows the result).
    fn check_now(&self) -> Result<()>;
    /// Apply [`UpdateConfig`] changes.
    fn configure(&self, config: &UpdateConfig) -> Result<()>;
    /// Whether the menu item should be enabled.
    fn can_check(&self) -> bool {
        matches!(
            self.status(),
            UpdaterStatus::Idle { .. } | UpdaterStatus::Failed { .. }
        )
    }
}
