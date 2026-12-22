//! Keychain-backed [`SecretStore`] (account app passwords, the MCP bearer
//! token), as generic passwords in the login Keychain under the service
//! [`rumomail_core::config::KEYCHAIN_SERVICE`] (`com.rumomail.app`), with
//! a one-time fallback to the items Romail 0.2.x stored under
//! `sh.roder.romail` ([`rumomail_core::keychain::LayeredKeychain`]).
//!
//! Values are never logged. Note on signing: Keychain items are bound to the
//! code signature of the app that created them. An ad-hoc signed build gets a
//! new identity on every rebuild, so macOS asks the user to allow access to
//! items written by an earlier build; a Developer ID signature is stable.

use rumomail_core::error::{Error, Result};
use rumomail_core::keychain::LayeredKeychain;
use rumomail_core::mcp::SecretStore;
use std::sync::Arc;

/// The login Keychain through Security.framework.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemKeychain;

#[cfg(target_os = "macos")]
impl rumomail_core::keychain::RawKeychain for SystemKeychain {
    fn read(&self, service: &str, account: &str) -> rumomail_core::keychain::RawRead {
        use rumomail_core::keychain::RawRead;
        match security_framework::passwords::get_generic_password(service, account) {
            Ok(bytes) => RawRead::Found(bytes),
            Err(e) => RawRead::from_status(e.code()),
        }
    }
    fn write(&self, service: &str, account: &str, value: &[u8]) -> std::result::Result<(), i32> {
        security_framework::passwords::set_generic_password(service, account, value)
            .map_err(|e| e.code())
    }
    fn delete(&self, service: &str, account: &str) -> std::result::Result<(), i32> {
        match security_framework::passwords::delete_generic_password(service, account) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == rumomail_core::keychain::ERR_SEC_ITEM_NOT_FOUND => Ok(()),
            Err(e) => Err(e.code()),
        }
    }
}

/// No Keychain off macOS (`errSecUnimplemented`).
#[cfg(not(target_os = "macos"))]
impl rumomail_core::keychain::RawKeychain for SystemKeychain {
    fn read(&self, _: &str, _: &str) -> rumomail_core::keychain::RawRead {
        rumomail_core::keychain::RawRead::Failed(-4)
    }
    fn write(&self, _: &str, _: &str, _: &[u8]) -> std::result::Result<(), i32> {
        Err(-4)
    }
    fn delete(&self, _: &str, _: &str) -> std::result::Result<(), i32> {
        Err(-4)
    }
}

/// [`SecretStore`] in the user's login Keychain.
#[derive(Clone)]
pub struct KeychainSecretStore {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    keychain: Arc<LayeredKeychain<SystemKeychain>>,
}

impl std::fmt::Debug for KeychainSecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeychainSecretStore")
            .field("service", &self.keychain.service())
            .field("legacy", &self.keychain.legacy_service())
            .finish()
    }
}

impl KeychainSecretStore {
    /// Secrets of the user's own data directory: service
    /// [`rumomail_core::config::KEYCHAIN_SERVICE`], falling back to
    /// Romail 0.2.x's [`rumomail_core::config::LEGACY_KEYCHAIN_SERVICE`].
    pub fn new() -> Self {
        Self::with_services(
            rumomail_core::config::KEYCHAIN_SERVICE,
            Some(rumomail_core::config::LEGACY_KEYCHAIN_SERVICE.to_owned()),
        )
    }

    /// Secrets of one data directory ([`rumomail_core::config::Paths::keychain_service`]):
    /// the user's own directory has RumoMail's service name (and finds the
    /// items Romail 0.2.x saved); any other `--data-dir` gets a service of
    /// its own, so a RumoMail started on a folder someone else prepared
    /// never reads the user's app passwords or MCP token.
    pub fn for_paths(paths: &rumomail_core::config::Paths) -> Self {
        Self::with_services(
            paths.keychain_service(),
            Some(paths.legacy_keychain_service()),
        )
    }

    /// Secrets under another service name only (tests use a throw-away one).
    pub fn with_service(service: impl Into<String>) -> Self {
        Self::with_services(service, None)
    }

    /// `service`, falling back once per item to `legacy`.
    pub fn with_services(service: impl Into<String>, legacy: Option<String>) -> Self {
        Self {
            keychain: Arc::new(LayeredKeychain::new(SystemKeychain, service, legacy)),
        }
    }

    #[cfg(all(test, target_os = "macos"))]
    fn service(&self) -> &str {
        self.keychain.service()
    }
}

impl Default for KeychainSecretStore {
    fn default() -> Self {
        Self::new()
    }
}

/// What a secret is called in a message about it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn describe(name: &str) -> &'static str {
    if name.starts_with("imap-password:") {
        "this account's app password"
    } else if name == rumomail_core::mcp::MCP_TOKEN_SECRET {
        "the MCP access token"
    } else {
        "a secret"
    }
}

#[cfg(target_os = "macos")]
impl SecretStore for KeychainSecretStore {
    fn get(&self, name: &str) -> Result<Option<String>> {
        match self.keychain.read(name, describe(name))? {
            Some(bytes) => String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| Error::Invalid("Keychain item is not UTF-8".into())),
            None => Ok(None),
        }
    }

    fn set(&self, name: &str, value: &str) -> Result<()> {
        self.keychain.write(name, value.as_bytes())
    }

    fn delete(&self, name: &str) -> Result<()> {
        self.keychain.delete(name)
    }
}

/// The error text names the operation and the OSStatus, never the secret.
#[cfg(all(test, target_os = "macos"))]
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
        assert_ne!(scratch.service(), rumomail_core::config::KEYCHAIN_SERVICE);
        let user = rumomail_core::config::Paths::user_data_dir().unwrap();
        let own = KeychainSecretStore::for_paths(&rumomail_core::config::Paths::at(user));
        assert_eq!(own.service(), rumomail_core::config::KEYCHAIN_SERVICE);
    }

    #[test]
    fn errors_do_not_contain_values() {
        let e = keychain_error("write", &security_framework::base::Error::from_code(-25299));
        let text = e.to_string();
        assert!(text.contains("-25299") && text.contains("write"), "{text}");
    }
}
