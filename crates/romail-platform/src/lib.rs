//! # romail-platform
//!
//! Romail's macOS integration: native notifications, the Dock badge, the
//! clipboard, the notch popup, one-time-code detection, the widget snapshot
//! and `romail://` link plumbing. The WidgetKit extension itself is Swift and
//! lives in `apple/RomailWidget` (same owner).
//!
//! Read first: `ARCHITECTURE.md`, section "macOS integration", and the
//! contracts in `romail-core`: `notify` (rules, payloads, actions), `otp`
//! (code type, settings, redaction, handling rules), `platform` (the traits
//! this crate implements, notch request, widget snapshot, events) and
//! `deeplink` (URL scheme).
//!
//! ## Module layout (to write)
//!
//! | Module          | Pure? | Contents |
//! |-----------------|-------|----------|
//! | `otp`           | yes   | `Extractor: OneTimeCodeScanner`: subject + plain + HTML-derived text; 4-10 digit and alphanumeric codes; grouped forms; multilingual keywords; sender/subject signals; rejects years, prices, phone/order/tracking numbers; large table-driven corpus in `tests/` |
//! | `notch::layout` | yes   | notch/pill geometry from screen metrics (frame, safe-area insets, auxiliary top areas), animation keyframes |
//! | `notch::panel`  | no    | `NotchPanel: NotchPresenter`: borderless non-activating `NSPanel` above the menu bar, all Spaces, never key |
//! | `clipboard`     | no    | `Pasteboard: Clipboard` with `org.nspasteboard.ConcealedType` / `TransientType`, change-count guarded clear |
//! | `notifications` | no    | `UserNotifier: Notifier` on `UNUserNotificationCenter`: categories/actions, delegate -> `PlatformEvent::NotificationActivated`, Dock badge |
//! | `widget`        | mostly| build a `WidgetSnapshot` from store data (pure), choose the container path, atomic write, `WidgetCenter` reload (`WidgetWriter`) |
//! | `keychain`      | no    | `KeychainSecretStore: SecretStore` (service `sh.roder.romail`) |
//! | `urls`          | no    | receive `romail://` opens (Apple Event / app delegate) -> `PlatformEvent::DeepLinkOpened` |
//! | `fake`          | yes   | recording fakes of every trait, for the app's end-to-end tests |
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

/// Whether the process runs from an application bundle (as opposed to
/// `cargo run`): its executable sits in `<Name>.app/Contents/MacOS/`.
/// Notifications, the widget and URL-scheme registration only work then.
pub fn running_from_app_bundle() -> bool {
    std::env::current_exe()
        .ok()
        .is_some_and(|exe| is_app_bundle_executable(&exe))
}

fn is_app_bundle_executable(exe: &std::path::Path) -> bool {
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
            "/Applications/Romail.app/Contents/MacOS/romail"
        )));
        assert!(!is_app_bundle_executable(Path::new(
            "/Users/me/w/romail/target/debug/romail"
        )));
        assert!(!is_app_bundle_executable(Path::new(
            "/Applications/Romail.app/Contents/Resources/romail"
        )));
        assert!(!is_app_bundle_executable(Path::new("romail")));
        // Tests run from target/, never from a bundle.
        assert!(!running_from_app_bundle());
    }
}
