//! # rumomail-platform
//!
//! RumoMail's macOS integration: native notifications, the Dock badge, the
//! clipboard, the notch popup, one-time-code detection, the widget snapshot
//! and `rumomail://` link plumbing. The WidgetKit extension itself is Swift and
//! lives in `apple/RumoMailWidget` (same owner).
//!
//! Read first: `ARCHITECTURE.md`, section "macOS integration", and the
//! contracts in `rumomail-core`: `notify` (rules, payloads, actions), `otp`
//! (code type, settings, redaction, handling rules), `platform` (the traits
//! this crate implements, notch request, widget snapshot, events) and
//! `deeplink` (URL scheme).
//!
//! ## Modules
//!
//! | Module          | Pure? | Contents |
//! |-----------------|-------|----------|
//! | [`otp`]           | yes   | [`otp::Extractor`]`: OneTimeCodeScanner`, [`otp::redact`], [`otp::service_name`]; corpus in `tests/otp_corpus.rs` |
//! | [`notch::layout`] | yes   | notch/pill geometry from screen metrics, timings |
//! | [`notch`]         | mixed | [`notch::presentation`] (pure) and `notch::NotchPanel: NotchPresenter` (AppKit) |
//! | [`clipboard`]     | no    | [`clipboard::Pasteboard`]`: Clipboard` (concealed + transient), [`clipboard::auto_clear`] |
//! | [`notifications`] | mixed | content + response mapping (pure), `notifications::UserNotifier: Notifier`, Dock badge |
//! | [`widget`]        | mostly| [`widget::build_snapshot`] (pure), [`widget::SnapshotWriter`]`: WidgetWriter`, WidgetKit reload bridge |
//! | [`keychain`]      | no    | [`keychain::KeychainSecretStore`]`: SecretStore` |
//! | [`urls`]          | mostly| [`urls::dispatch`] for `rumomail://` opens, optional Apple Event handler |
//! | [`watchdog`]      | no    | the clipboard watchdog helper ([`watchdog::run_if_requested`]); binary `rumomail-clipboard-watchdog` |
//! | `signals`         | no    | `SIGTERM`/`SIGINT`/`SIGHUP`: clear the outstanding code, publish `Terminating`, exit |
//! | [`activity`]      | mostly| [`activity::ActivityObserver`]: wake, network change, app focus as `SystemActivity` |
//! | [`appearance`]    | mostly| [`appearance::SystemAppearanceSource`]`: AppearanceSource`, `AppearanceChanged` |
//! | [`print`]         | mixed | [`print::layout`] (pure), [`print::AppKitPrinter`]`: Printer` (print panel, PDF) |
//! | [`fake`]          | yes   | recording fakes of every trait, for the app's end-to-end tests |
//! | [`updater`]       | no    | **(Round 4)** Sparkle 2 facade `SparkleUpdater: rumomail_core::update::Updater` + `FakeUpdater` (owner updater) |
//! | [`effects`]       | no    | **(Round 4)** Metal / vibrancy effects behind GPUI (owner motion) |
//! | [`login_item`]    | no    | **(Round 4, A2)** open at login, `SMAppService` (owner engine-items) |
//! | [`mail_handler`]  | no    | **(Round 4, A3)** default `mailto:` handler (owner app-items) |
//! | [`migrate`]       | mostly| the update from Romail 0.2.x: bundle rename + relaunch, preferences, MCP client paths |
//!
//! Signing, entitlements and what `scripts/bundle.sh` must do: see
//! `PLATFORM.md` next to this crate's manifest.
//!
//! ## Who emits which [`PlatformEvent`](rumomail_core::platform::PlatformEvent)
//!
//! This crate emits only what originates at the platform boundary:
//! `NotificationActivated`, `AuthorizationChanged`, `NotchInteracted`,
//! `DeepLinkOpened`, (from [`clipboard::auto_clear`]) `ClipboardAutoClear`,
//! `SystemActivity` (wake, network, optionally app focus), `AppearanceChanged`
//! and `Terminating`.
//! `CodeDetected`, `CodeCopied`, `NotchShown`, `*NotificationPosted`,
//! `BadgeChanged` and `WidgetSnapshotWritten` describe what the integration
//! pipeline did and are emitted there.
//!
//! ## Rules
//!
//! * Everything marked pure compiles and is tested on any thread without a
//!   window server; AppKit/UserNotifications calls are confined to the other
//!   modules and hop to the main thread themselves.
//! * One-time codes: never logged, never serialised, never in the widget
//!   snapshot; the OS notification shows the code only if
//!   `OtpConfig::show_code_in_notification`.
//! * Notifications, WidgetKit and the URL scheme need a real `.app` bundle
//!   with a bundle identifier and at least ad-hoc signing
//!   (`scripts/bundle.sh`); running from `cargo run` must degrade gracefully
//!   (`NotificationAuthorization::Unavailable`), never crash.

pub mod activity;
pub mod appearance;
pub mod clipboard;
#[cfg(windows)]
pub mod credentials;
pub mod effects;
pub mod fake;
pub mod keychain;
pub mod login_item;
pub mod mail_handler;
#[cfg(target_os = "macos")]
mod main_thread;
pub mod migrate;
pub mod notch;
pub mod notifications;
pub mod otp;
pub mod print;
#[cfg(unix)]
pub mod signals;
pub mod updater;
pub mod urls;
pub mod watchdog;
pub mod widget;

/// Whether the process runs from an application bundle (as opposed to
/// `cargo run`): its executable sits in `<Name>.app/Contents/MacOS/`.
/// Notifications, the widget and URL-scheme registration only work then.
pub fn running_from_app_bundle() -> bool {
    std::env::current_exe()
        .ok()
        .is_some_and(|exe| is_app_bundle_executable(&exe))
}

pub(crate) fn is_app_bundle_executable(exe: &std::path::Path) -> bool {
    let mut parts = exe.components().rev().map(|c| c.as_os_str());
    let (_binary, macos, contents, app) = (parts.next(), parts.next(), parts.next(), parts.next());
    macos.is_some_and(|p| p == "MacOS")
        && contents.is_some_and(|p| p == "Contents")
        && app.is_some_and(|p| p.to_string_lossy().ends_with(".app"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn bundle_detection() {
        assert!(is_app_bundle_executable(Path::new(
            "/Applications/RumoMail.app/Contents/MacOS/rumomail"
        )));
        assert!(!is_app_bundle_executable(Path::new(
            "/Users/me/w/rumomail/target/debug/rumomail"
        )));
        assert!(!is_app_bundle_executable(Path::new(
            "/Applications/RumoMail.app/Contents/Resources/rumomail"
        )));
        assert!(!is_app_bundle_executable(Path::new("rumomail")));
        // Tests run from target/, never from a bundle.
        assert!(!running_from_app_bundle());
    }
}
