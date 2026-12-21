//! **(Round 4, audit A2)** "Open at login" via `SMAppService.mainApp`
//! (macOS 13+). Owner: **engine-items**. Contract: ARCHITECTURE.md
//! section 21.7.
//!
//! Off by default: nothing here runs unless the user turns the setting on
//! (palette `ToggleOpenAtLogin`, Settings). The state lives with macOS, not
//! in RumoMail's config: [`status`] asks the system every time, so a change
//! the user makes in System Settings > General > Login Items is reflected.
//!
//! * Only an installed `.app` bundle can be a login item. A `cargo run`
//!   binary or a test binary reports [`LoginItemStatus::Unavailable`] and
//!   [`set_enabled`] refuses before anything reaches the system, so tests
//!   can never change the user's login items.
//! * `SMAppService` talks to a system daemon: call [`status`] and
//!   [`set_enabled`] off the UI thread (a background executor), and cache
//!   the answer for rendering.
//! * macOS may require the user's approval after registering
//!   ([`LoginItemStatus::RequiresApproval`]); [`open_login_items_settings`]
//!   opens the right System Settings page.
//!
//! The framework is reached through the Objective-C runtime (the class is
//! looked up by name), so no new crate is needed and an older macOS without
//! `SMAppService` simply reports `Unavailable`.

use rumomail_core::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginItemStatus {
    Enabled,
    Disabled,
    /// macOS wants the user to approve it in System Settings > General >
    /// Login Items.
    RequiresApproval,
    /// Not running from an installed bundle, or the API is missing.
    Unavailable {
        reason: String,
    },
}

impl LoginItemStatus {
    /// Whether RumoMail will open at login (for a checkbox: approval pending
    /// counts as on, with a hint).
    pub fn is_on(&self) -> bool {
        matches!(
            self,
            LoginItemStatus::Enabled | LoginItemStatus::RequiresApproval
        )
    }
}

/// `SMAppServiceStatus` (NSInteger).
const SM_NOT_REGISTERED: isize = 0;
const SM_ENABLED: isize = 1;
const SM_REQUIRES_APPROVAL: isize = 2;
const SM_NOT_FOUND: isize = 3;

const NOT_A_BUNDLE: &str = "Open at login is available when RumoMail runs from RumoMail.app.";

/// The status for an `SMAppServiceStatus` value.
fn from_raw(raw: isize) -> LoginItemStatus {
    match raw {
        SM_ENABLED => LoginItemStatus::Enabled,
        SM_REQUIRES_APPROVAL => LoginItemStatus::RequiresApproval,
        SM_NOT_REGISTERED => LoginItemStatus::Disabled,
        SM_NOT_FOUND => LoginItemStatus::Unavailable {
            reason: "macOS cannot find RumoMail.app as a login item.".into(),
        },
        other => LoginItemStatus::Unavailable {
            reason: format!("macOS reported an unknown login item state ({other})."),
        },
    }
}

/// Whether this process runs from an `.app` bundle with an identifier.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn in_app_bundle(bundle_path: Option<&str>, bundle_id: Option<&str>) -> bool {
    bundle_path.is_some_and(|p| p.trim_end_matches('/').ends_with(".app"))
        && bundle_id.is_some_and(|id| !id.trim().is_empty())
}

/// RumoMail's login item state, as macOS has it now.
pub fn status() -> LoginItemStatus {
    if !imp::in_bundle() {
        return LoginItemStatus::Unavailable {
            reason: NOT_A_BUNDLE.into(),
        };
    }
    match imp::raw_status() {
        Ok(raw) => from_raw(raw),
        Err(reason) => LoginItemStatus::Unavailable { reason },
    }
}

/// Register (`true`) or unregister (`false`) RumoMail as a login item and
/// return the resulting state. Idempotent: asking for the current state
/// changes nothing.
pub fn set_enabled(enabled: bool) -> Result<LoginItemStatus> {
    if !imp::in_bundle() {
        return Err(Error::Invalid(NOT_A_BUNDLE.into()));
    }
    let current = imp::raw_status().map_err(Error::Unsupported)?;
    let already = if enabled {
        matches!(current, SM_ENABLED | SM_REQUIRES_APPROVAL)
    } else {
        matches!(current, SM_NOT_REGISTERED | SM_NOT_FOUND)
    };
    if !already {
        imp::register(enabled).map_err(|message| {
            Error::Invalid(format!(
                "macOS did not {} the login item: {message}",
                if enabled { "add" } else { "remove" }
            ))
        })?;
    }
    Ok(status())
}

/// Open System Settings > General > Login Items (for
/// [`LoginItemStatus::RequiresApproval`]).
pub fn open_login_items_settings() {
    imp::open_settings();
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2::msg_send;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::{NSBundle, NSError};

    #[link(name = "ServiceManagement", kind = "framework")]
    unsafe extern "C" {}

    pub fn in_bundle() -> bool {
        let bundle = NSBundle::mainBundle();
        let path = bundle.bundleURL().path().map(|p| p.to_string());
        let id = bundle.bundleIdentifier().map(|s| s.to_string());
        super::in_app_bundle(path.as_deref(), id.as_deref())
    }

    fn class() -> Option<&'static AnyClass> {
        AnyClass::get(c"SMAppService")
    }

    /// `SMAppService.mainAppService`.
    fn main_app() -> Result<Retained<AnyObject>, String> {
        let class = class().ok_or_else(|| "Open at login needs macOS 13 or later.".to_owned())?;
        // SAFETY: `+[SMAppService mainAppService]` takes no arguments and
        // returns an object (never nil per the SDK; checked anyway).
        let service: Option<Retained<AnyObject>> = unsafe { msg_send![class, mainAppService] };
        service.ok_or_else(|| "macOS returned no login item service.".to_owned())
    }

    pub fn raw_status() -> Result<isize, String> {
        autoreleasepool(|_| {
            let service = main_app()?;
            // SAFETY: `status` is a readonly NSInteger property.
            Ok(unsafe { msg_send![&*service, status] })
        })
    }

    pub fn register(enabled: bool) -> Result<(), String> {
        autoreleasepool(|_| {
            let service = main_app()?;
            let mut error: *mut NSError = std::ptr::null_mut();
            // SAFETY: both methods take an `NSError **` out-parameter and
            // return BOOL; `error` is valid for writing and starts as nil.
            let ok: bool = unsafe {
                if enabled {
                    msg_send![&*service, registerAndReturnError: &mut error]
                } else {
                    msg_send![&*service, unregisterAndReturnError: &mut error]
                }
            };
            if ok {
                return Ok(());
            }
            // SAFETY: on failure the out-parameter is nil or an autoreleased
            // NSError, alive for this pool.
            Err(match unsafe { error.as_ref() } {
                Some(error) => format!("{} (code {})", error.localizedDescription(), error.code()),
                None => "unknown error".to_owned(),
            })
        })
    }

    pub fn open_settings() {
        if let Some(class) = class() {
            // SAFETY: class method without arguments or result.
            let _: () = unsafe { msg_send![class, openSystemSettingsLoginItems] };
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn in_bundle() -> bool {
        false
    }
    pub fn raw_status() -> Result<isize, String> {
        Err("Open at login is only available on macOS.".into())
    }
    pub fn register(_: bool) -> Result<(), String> {
        Err("Open at login is only available on macOS.".into())
    }
    pub fn open_settings() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_states_map_to_statuses() {
        assert_eq!(from_raw(0), LoginItemStatus::Disabled);
        assert_eq!(from_raw(1), LoginItemStatus::Enabled);
        assert_eq!(from_raw(2), LoginItemStatus::RequiresApproval);
        assert!(matches!(from_raw(3), LoginItemStatus::Unavailable { .. }));
        assert!(matches!(from_raw(42), LoginItemStatus::Unavailable { .. }));
        assert!(LoginItemStatus::Enabled.is_on());
        assert!(LoginItemStatus::RequiresApproval.is_on());
        assert!(!LoginItemStatus::Disabled.is_on());
    }

    #[test]
    fn only_an_app_bundle_with_an_identifier_qualifies() {
        assert!(in_app_bundle(
            Some("/Applications/RumoMail.app"),
            Some("app.rumomail.RumoMail")
        ));
        assert!(in_app_bundle(Some("/tmp/x/RumoMail.app/"), Some("a.b")));
        assert!(!in_app_bundle(Some("/Users/x/target/debug"), Some("a.b")));
        assert!(!in_app_bundle(Some("/Applications/RumoMail.app"), None));
        assert!(!in_app_bundle(
            Some("/Applications/RumoMail.app"),
            Some(" ")
        ));
        assert!(!in_app_bundle(None, Some("a.b")));
    }

    /// A test binary is not a bundle: nothing reaches the system, so tests
    /// can never add or remove the user's login items.
    #[test]
    fn a_test_binary_is_never_registered() {
        assert!(matches!(status(), LoginItemStatus::Unavailable { .. }));
        assert!(matches!(set_enabled(true), Err(Error::Invalid(_))));
        assert!(matches!(set_enabled(false), Err(Error::Invalid(_))));
    }

    /// The framework is linked and the class resolves on this Mac (macOS
    /// 13+), read-only: the status query does not change anything.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_service_is_reachable_read_only() {
        let raw = imp::raw_status().expect("SMAppService is available");
        assert!((0..=3).contains(&raw), "{raw}");
    }
}
