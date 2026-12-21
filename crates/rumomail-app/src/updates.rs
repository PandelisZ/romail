//! Automatic updates (Sparkle 2, see docs/RELEASE.md).
//!
//! Started once at launch. Outside a bundle that embeds Sparkle (cargo run,
//! tests) and in `--demo` the updater reports `Unavailable` and "Check for
//! Updates…" explains why instead of doing nothing.

use crate::app::LaunchOptions;
use crate::keymap::CheckForUpdates;
use crate::ui::components::toast::{self, Toast};
use gpui::{App, Global};
use rumomail_core::update::{UpdateHooks, Updater, UpdaterStatus};
use rumomail_platform::updater::SparkleUpdater;
use std::sync::Arc;

/// The app's updater, as a GPUI global.
pub struct Updates(pub Arc<dyn Updater>);

impl Global for Updates {}

/// Drafts autosave locally and the outbox lives in SQLite, so nothing is
/// lost when Sparkle relaunches the app: always allow the install.
struct Hooks;

impl UpdateHooks for Hooks {
    fn prepare_to_install(&self) -> bool {
        true
    }
}

/// Whether the updater can check and install (not in the demo, not in a
/// build without Sparkle).
pub fn available(cx: &App) -> bool {
    cx.try_global::<Updates>()
        .is_some_and(|updates| !matches!(updates.0.status(), UpdaterStatus::Unavailable { .. }))
}

/// What Settings shows about the updater, if one is installed.
pub fn status_text(cx: &App) -> Option<String> {
    let status = cx.try_global::<Updates>()?.0.status();
    Some(match status {
        UpdaterStatus::Unavailable { reason } => reason,
        UpdaterStatus::Idle { last_check: None } => "Up to date".to_owned(),
        UpdaterStatus::Idle {
            last_check: Some(at),
        } => format!(
            "Up to date, checked {}",
            crate::format::list_date(at, rumomail_core::Timestamp::now())
        ),
        UpdaterStatus::Checking => "Checking…".to_owned(),
        UpdaterStatus::UpdateAvailable { version } => format!("RumoMail {version} is available"),
        UpdaterStatus::ReadyToInstall { version } => {
            format!("RumoMail {version} installs when you quit")
        }
        UpdaterStatus::Failed { message } => message,
    })
}

pub fn install(options: &LaunchOptions, cx: &mut App) {
    let hooks: Arc<dyn UpdateHooks> = Arc::new(Hooks);
    let updater: Arc<dyn Updater> = if options.demo {
        // Sparkle relaunches without arguments, which would reopen the app
        // on the user's real data.
        Arc::new(SparkleUpdater::unavailable(
            "Updates are off in the demo",
            hooks,
        ))
    } else {
        let config = crate::integration::ui::backend(cx)
            .map(|backend| backend.config().updates)
            .unwrap_or_default();
        Arc::new(SparkleUpdater::start(hooks, config))
    };
    cx.set_global(Updates(updater.clone()));
    // Settings > General > Updates.
    crate::ui::settings::prefs::on_config_changed(cx, move |config, _| {
        if let Err(error) = updater.configure(&config.updates) {
            tracing::warn!(%error, "updates: could not apply the settings");
        }
    });
    cx.on_action(|_: &CheckForUpdates, cx: &mut App| {
        let Some(updates) = cx.try_global::<Updates>() else {
            return;
        };
        let updater = updates.0.clone();
        if let UpdaterStatus::Unavailable { reason } = updater.status() {
            toast::show(Toast::error(format!("Updates unavailable: {reason}")), cx);
            return;
        }
        if let Err(error) = updater.check_now() {
            toast::show(
                Toast::error(format!("Could not check for updates: {error}")),
                cx,
            );
        }
    });
}
