//! Keychain-backed [`SecretStore`] (the MCP bearer token and similar small
//! secrets), as generic passwords under the service `sh.roder.romail`
//! ([`rumomail_core::config::KEYCHAIN_SERVICE`], kept from Romail 0.2.x).
//!
//! Values are never logged. Note on signing: Keychain items are bound to the
//! code signature of the app that created them. An ad-hoc signed build gets a
//! new identity on every rebuild, so macOS asks the user to allow access to
//! items written by an earlier build; a Developer ID signature is stable.

use rumomail_core::error::{Error, Result};
use rumomail_core::mcp::SecretStore;

/// [`SecretStore`] in the user's login Keychain.
#[derive(Clone, Debug)]
pub struct KeychainSecretStore {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    service: String,
}

impl KeychainSecretStore {
    /// Secrets under the service name [`rumomail_core::config::KEYCHAIN_SERVICE`].
    pub fn new() -> Self {
        Self::with_service(rumomail_core::config::KEYCHAIN_SERVICE)
    }

    /// Secrets of one data directory ([`rumomail_core::config::Paths::keychain_service`]):
    /// the user's own directory keeps RumoMail's service name and its existing
    /// items; any other `--data-dir` gets a service of its own, so a RumoMail
    /// started on a folder someone else prepared never reads the user's
    /// app passwords or MCP token.
    pub fn for_paths(paths: &rumomail_core::config::Paths) -> Self {
        Self::with_service(paths.keychain_service())
    }

    /// Secrets under another service name (tests use a throw-away one).
    pub fn with_service(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }
}

impl Default for KeychainSecretStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "macos")]
impl SecretStore for KeychainSecretStore {
    fn get(&self, name: &str) -> Result<Option<String>> {
        match security_framework::passwords::get_generic_password(&self.service, name) {
            Ok(bytes) => String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| Error::Invalid("Keychain item is not UTF-8".into())),
            Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(e) => Err(keychain_error("read", &e)),
        }
    }

    fn set(&self, name: &str, value: &str) -> Result<()> {
        security_framework::passwords::set_generic_password(&self.service, name, value.as_bytes())
            .map_err(|e| keychain_error("write", &e))
    }

    fn delete(&self, name: &str) -> Result<()> {
        match security_framework::passwords::delete_generic_password(&self.service, name) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
            Err(e) => Err(keychain_error("delete", &e)),
        }
    }
}

#[cfg(target_os = "macos")]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

/// The error text names the operation and the OSStatus, never the secret.
#[cfg(target_os = "macos")]
fn keychain_error(operation: &str, error: &security_framework::base::Error) -> Error {
    Error::Io(format!(
        "Keychain {operation} failed (OSStatus {})",
        error.code()
    ))
}

#[cfg(not(target_os = "macos"))]
impl SecretStore for KeychainSecretStore {
    fn get(&self, _: &str) -> Result<Option<String>> {
        Err(Error::Io("the Keychain is only available on macOS".into()))
    }
    fn set(&self, _: &str, _: &str) -> Result<()> {
        Err(Error::Io("the Keychain is only available on macOS".into()))
    }
    fn delete(&self, _: &str) -> Result<()> {
        Err(Error::Io("the Keychain is only available on macOS".into()))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// Round trip against the real login Keychain under a throw-away
    /// service name, cleaned up afterwards.
    #[test]
    fn round_trip_in_the_login_keychain() {
        let store = KeychainSecretStore::with_service(format!(
            "com.rumomail.app.test.{}",
            std::process::id()
        ));
        let name = "unit-test-secret";
        assert_eq!(store.get(name).unwrap(), None);
        store.set(name, "one").unwrap();
        assert_eq!(store.get(name).unwrap().as_deref(), Some("one"));
        // Overwrite, not duplicate.
        store.set(name, "two").unwrap();
        assert_eq!(store.get(name).unwrap().as_deref(), Some("two"));
        store.delete(name).unwrap();
        assert_eq!(store.get(name).unwrap(), None);
        // Deleting a missing secret is fine.
        store.delete(name).unwrap();
    }

    /// A scratch `--data-dir` never names the user's Keychain items.
    #[test]
    fn another_data_dir_has_its_own_service() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = KeychainSecretStore::for_paths(&rumomail_core::config::Paths::at(dir.path()));
        assert_ne!(scratch.service, rumomail_core::config::KEYCHAIN_SERVICE);
        let user = rumomail_core::config::Paths::user_data_dir().unwrap();
        let own = KeychainSecretStore::for_paths(&rumomail_core::config::Paths::at(user));
        assert_eq!(own.service, rumomail_core::config::KEYCHAIN_SERVICE);
    }

    #[test]
    fn errors_do_not_contain_values() {
        let e = keychain_error("write", &security_framework::base::Error::from_code(-25299));
        let text = e.to_string();
        assert!(text.contains("-25299") && text.contains("write"), "{text}");
    }
}
