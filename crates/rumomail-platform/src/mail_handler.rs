//! **(Audit A3)** Default mail app: report which app opens `mailto:` links
//! and, only when the user asks (Settings > General, palette
//! `MakeDefaultMailApp`), ask macOS to make RumoMail that app with
//! `NSWorkspace setDefaultApplicationAtURL:toOpenURLsWithScheme:`. RumoMail
//! never claims the scheme by itself. The `mailto:` parser is
//! `rumomail_core::deeplink::DeepLink::parse_mailto`; the URL arrives through
//! [`crate::urls::dispatch`] like a `rumomail://` link and only ever opens a
//! pre-filled composer.
//!
//! Reading the current default is cheap (a Launch Services lookup) but not
//! free: call [`current_default`] off the UI thread.

use rumomail_core::{Error, Result};

/// The app macOS opens `mailto:` links with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultMailApp {
    /// Display name ("Mail", "RumoMail"), from the bundle's file name.
    pub name: String,
    /// The bundle's path.
    pub path: String,
    /// Whether it is the RumoMail bundle this process runs from.
    pub is_rumomail: bool,
}

/// "Mail" for `/System/Applications/Mail.app/`.
pub fn app_display_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    let file = trimmed.rsplit('/').next().unwrap_or(trimmed);
    file.strip_suffix(".app").unwrap_or(file).to_owned()
}

/// Whether two bundle paths name the same app (trailing slashes and case of
/// the volume aside, which APFS ignores by default).
pub fn same_bundle(a: &str, b: &str) -> bool {
    let a = a.trim_end_matches('/');
    let b = b.trim_end_matches('/');
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

/// The app that opens `mailto:` links now; `None` when none is registered
/// (or off macOS).
pub fn current_default() -> Option<DefaultMailApp> {
    let path = imp::default_handler_path()?;
    let own = imp::own_bundle_path();
    Some(DefaultMailApp {
        name: app_display_name(&path),
        is_rumomail: own.as_deref().is_some_and(|own| same_bundle(own, &path)),
        path,
    })
}

/// The bundle identifier Launch Services has recorded for `mailto:`, even
/// when no installed app has it any more (`None` off macOS or when none is
/// recorded).
pub fn default_handler_bundle_id() -> Option<String> {
    imp::default_handler_bundle_id()
}

/// Whether an app with bundle identifier `id` is installed.
pub fn bundle_installed(id: &str) -> bool {
    imp::bundle_installed(id)
}

/// Whether RumoMail is the system's `mailto:` handler.
pub fn is_default() -> bool {
    current_default().is_some_and(|app| app.is_rumomail)
}

/// Ask macOS to make this RumoMail bundle the default mail app. macOS may
/// show its own confirmation; the answer arrives later, so re-read
/// [`current_default`] afterwards. Refused when the process is not running
/// from an `.app` bundle (a `cargo run` binary cannot be a URL handler).
pub fn make_default() -> Result<()> {
    let Some(own) = imp::own_bundle_path().filter(|p| p.trim_end_matches('/').ends_with(".app"))
    else {
        return Err(Error::Invalid(
            "RumoMail can only become the default mail app when it runs from RumoMail.app.".into(),
        ));
    };
    imp::set_default_handler(&own)
}

#[cfg(target_os = "macos")]
mod imp {
    use block2::RcBlock;
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSBundle, NSError, NSString, NSURL};
    use rumomail_core::Result;

    fn mailto_url() -> Option<objc2::rc::Retained<NSURL>> {
        NSURL::URLWithString(&NSString::from_str("mailto:"))
    }

    pub fn default_handler_path() -> Option<String> {
        let url = mailto_url()?;
        let app = NSWorkspace::sharedWorkspace().URLForApplicationToOpenURL(&url)?;
        app.path().map(|p| p.to_string())
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn LSCopyDefaultHandlerForURLScheme(
            scheme: *const objc2_core_foundation::CFString,
        ) -> *mut objc2_core_foundation::CFString;
    }

    pub fn default_handler_bundle_id() -> Option<String> {
        let scheme = objc2_core_foundation::CFString::from_str("mailto");
        // SAFETY: a valid CFString in; the result follows the Copy rule
        // (owned, possibly null), so it is taken over with `from_raw`.
        let raw = unsafe { LSCopyDefaultHandlerForURLScheme(&*scheme) };
        let id = std::ptr::NonNull::new(raw)?;
        // SAFETY: `id` is an owned, non-null CFString (Copy rule).
        let id = unsafe { objc2_core_foundation::CFRetained::from_raw(id) };
        Some(id.to_string())
    }

    pub fn bundle_installed(id: &str) -> bool {
        NSWorkspace::sharedWorkspace()
            .URLForApplicationWithBundleIdentifier(&NSString::from_str(id))
            .is_some()
    }

    pub fn own_bundle_path() -> Option<String> {
        NSBundle::mainBundle()
            .bundleURL()
            .path()
            .map(|p| p.to_string())
    }

    pub fn set_default_handler(app_path: &str) -> Result<()> {
        let app = NSURL::fileURLWithPath(&NSString::from_str(app_path));
        let scheme = NSString::from_str(rumomail_core::deeplink::MAILTO_SCHEME);
        let done = RcBlock::new(|error: *mut NSError| {
            // SAFETY: the completion handler gets a valid NSError or nil.
            if let Some(error) = unsafe { error.as_ref() } {
                tracing::warn!(
                    code = error.code(),
                    "macOS refused the default mail app change"
                );
            }
        });
        NSWorkspace::sharedWorkspace()
            .setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(
                &app,
                &scheme,
                Some(&done),
            );
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use rumomail_core::{Error, Result};

    pub fn default_handler_path() -> Option<String> {
        None
    }
    pub fn default_handler_bundle_id() -> Option<String> {
        None
    }
    pub fn bundle_installed(_: &str) -> bool {
        false
    }
    pub fn own_bundle_path() -> Option<String> {
        None
    }
    pub fn set_default_handler(_: &str) -> Result<()> {
        Err(Error::unimplemented("default mail app"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_bundle_comparison() {
        assert_eq!(app_display_name("/System/Applications/Mail.app"), "Mail");
        assert_eq!(app_display_name("/Applications/RumoMail.app/"), "RumoMail");
        assert_eq!(app_display_name("Spark"), "Spark");
        assert!(same_bundle(
            "/Applications/RumoMail.app/",
            "/applications/RumoMail.app"
        ));
        assert!(!same_bundle(
            "/Applications/RumoMail.app",
            "/Applications/Mail.app"
        ));
        assert!(!same_bundle("", ""));
    }

    #[test]
    fn reading_the_default_never_panics_and_a_test_binary_is_never_the_handler() {
        // Read-only: tests must never change the system's mail handler.
        if let Some(app) = current_default() {
            assert!(!app.name.is_empty());
            assert!(!app.is_rumomail, "a test binary is not a bundle");
        }
        assert!(!is_default());
        // The test binary does not run from an .app bundle: refused before
        // anything reaches Launch Services.
        assert!(make_default().is_err());
    }
}
