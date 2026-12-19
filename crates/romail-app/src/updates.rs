//! Automatic updates (Sparkle 2, see docs/RELEASE.md).
//!
//! Started once at launch. Outside a bundle that embeds Sparkle (cargo run,
//! tests) and in `--demo` the updater reports `Unavailable` and "Check for
//! Updates…" explains why instead of doing nothing.

use crate::app::LaunchOptions;
use crate::keymap::CheckForUpdates;
use crate::ui::components::toast::{self, Toast};
use gpui::{App, Global};
use romail_core::update::{UpdateHooks, Updater, UpdaterStatus};
use romail_platform::updater::SparkleUpdater;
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
    cx.set_global(Updates(updater));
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
