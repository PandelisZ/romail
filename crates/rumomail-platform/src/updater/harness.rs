//! A minimal AppKit host for verifying the updater end to end, used by
//! `scripts/appcast/verify-local-update.sh` (through the
//! `updater_harness` example). It is a separate bundle with its own bundle
//! identifier, so a test never touches RumoMail's defaults, data or Keychain,
//! and Sparkle's relaunch (which drops command-line arguments) cannot open
//! the real app on the user's data.
//!
//! The bundle's Info.plist says what to do:
//!
//! * `RumoMailUpdaterHarnessLog`: absolute path of a log file (required; the
//!   harness refuses to run without it).
//! * `RumoMailUpdaterHarnessMode`:
//!   * `update`: start [`SparkleUpdater`] with automatic downloads, run a
//!     background check against the feed (`RUMOMAIL_UPDATE_FEED_URL`, else
//!     `SUFeedURL`), and when the update is `ReadyToInstall` call
//!     `install_and_relaunch` (the app's "Install and Relaunch"). Quits on
//!     `Failed` or after `RumoMailUpdaterHarnessTimeout` seconds (default 90).
//!   * `interactive`: the same, but through Sparkle's own "Check for
//!     Updates…" window (`check_now`), to be clicked through by a person or
//!     a UI driver.
//!   * `report`: log the running version and quit (the version the update
//!     installs). Like the app, a bundle running as `Romail.app` first
//!     renames itself to `RumoMail.app` and relaunches from there
//!     ([`crate::migrate`]), so `scripts/appcast/verify-rename-update.sh`
//!     can follow the update from Romail 0.2.x all the way.
//!
//! Log lines are `event key=value…`; the script greps them.

use super::SparkleUpdater;
use crate::main_thread::on_main;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::{NSBundle, NSString};
use rumomail_core::update::{UpdateConfig, UpdateHooks, Updater, UpdaterStatus};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn info(key: &str) -> Option<String> {
    NSBundle::mainBundle()
        .objectForInfoDictionaryKey(&NSString::from_str(key))
        .and_then(|o| o.downcast_ref::<NSString>().map(|s| s.to_string()))
}

#[derive(Clone)]
struct Log(Arc<std::path::PathBuf>);

impl Log {
    fn line(&self, text: &str) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&*self.0)
        {
            let _ = writeln!(f, "{text}");
        }
    }
}

struct Hooks(Log);

impl UpdateHooks for Hooks {
    fn prepare_to_install(&self) -> bool {
        self.0.line("prepare_to_install");
        true
    }
}

fn quit(log: &Log, code: i32) {
    log.line(&format!("quit code={code}"));
    on_main(move |mtm| {
        if code == 0 {
            NSApplication::sharedApplication(mtm).terminate(None);
        } else {
            std::process::exit(code);
        }
    });
}

/// Run the harness (never returns normally; the run loop ends the process).
pub fn run() {
    let Some(log_path) = info("RumoMailUpdaterHarnessLog") else {
        eprintln!("updater harness: no RumoMailUpdaterHarnessLog in Info.plist; refusing to run");
        std::process::exit(2);
    };
    let log = Log(Arc::new(log_path.into()));
    let version = info("CFBundleShortVersionString").unwrap_or_default();
    let build = info("CFBundleVersion").unwrap_or_default();
    let mode = info("RumoMailUpdaterHarnessMode").unwrap_or_else(|| "report".into());
    let timeout = info("RumoMailUpdaterHarnessTimeout")
        .and_then(|t| t.parse().ok())
        .unwrap_or(90u64);
    log.line(&format!(
        "launched version={version} build={build} mode={mode} pid={} bundle={} id={}",
        std::process::id(),
        NSBundle::mainBundle().bundlePath(),
        NSBundle::mainBundle()
            .bundleIdentifier()
            .map(|id| id.to_string())
            .unwrap_or_default()
    ));

    let Some(mtm) = objc2::MainThreadMarker::new() else {
        log.line("error not-on-main-thread");
        std::process::exit(2);
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(if mode == "interactive" {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    });

    if mode == "report" {
        // What `rumomail_platform::migrate::rename_running_bundle` does in
        // the app, step by step so the log shows each.
        let bundle = std::path::PathBuf::from(NSBundle::mainBundle().bundlePath().to_string());
        match crate::migrate::rename_bundle(&bundle) {
            crate::migrate::BundleRename::NotNeeded => {}
            crate::migrate::BundleRename::Kept { reason } => {
                log.line(&format!("rename-kept reason={reason}"));
            }
            crate::migrate::BundleRename::Renamed { from, to } => {
                let relaunch = crate::migrate::relaunch_after_exit(&to);
                log.line(&format!(
                    "renamed from={} to={} relaunch_ok={}",
                    from.display(),
                    to.display(),
                    relaunch.is_ok()
                ));
                std::process::exit(0);
            }
        }
        quit(&log, 0);
        app.run();
        return;
    }

    let config = UpdateConfig {
        automatically_check: false,
        automatically_download: mode == "update",
        feed_url_override: None,
    };
    let updater = Arc::new(SparkleUpdater::start(Arc::new(Hooks(log.clone())), config));
    log.line(&format!(
        "updater-started status={:?} feed_override={:?}",
        updater.status(),
        updater.feed_override()
    ));

    let watcher = updater.clone();
    let log2 = log.clone();
    std::thread::spawn(move || {
        let started = Instant::now();
        let mut last = None;
        let mut asked = false;
        let mut asked_at = rumomail_core::time::Timestamp::now();
        let mut installing = false;
        loop {
            let status = watcher.status();
            if last.as_ref() != Some(&status) {
                log2.line(&format!(
                    "status {}",
                    serde_json::to_string(&status).unwrap_or_default()
                ));
                last = Some(status.clone());
            }
            match &status {
                UpdaterStatus::Unavailable { .. } => return quit(&log2, 4),
                UpdaterStatus::Idle { .. } if !asked => {
                    asked = true;
                    asked_at = rumomail_core::time::Timestamp::now();
                    let result = if mode == "interactive" {
                        watcher.check_now()
                    } else {
                        watcher.check_in_background()
                    };
                    log2.line(&format!("check-requested ok={}", result.is_ok()));
                }
                UpdaterStatus::Idle {
                    last_check: Some(at),
                } if asked && mode == "update" && *at >= asked_at => {
                    log2.line("no-update");
                    return quit(&log2, 0);
                }
                UpdaterStatus::ReadyToInstall { version } if !installing => {
                    installing = true;
                    let result = watcher.install_and_relaunch();
                    log2.line(&format!(
                        "install-and-relaunch version={version} ok={}",
                        result.is_ok()
                    ));
                }
                UpdaterStatus::Failed { message } => {
                    let code = watcher
                        .last_error()
                        .map(|e| format!("{} {}", e.domain, e.code))
                        .unwrap_or_default();
                    log2.line(&format!("failed message={message} error={code}"));
                    return quit(&log2, 0);
                }
                _ => {}
            }
            if started.elapsed() > Duration::from_secs(timeout) {
                log2.line("timeout");
                return quit(&log2, 3);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    app.run();
}
