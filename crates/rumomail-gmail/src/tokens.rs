//! OAuth token storage backends.
//!
//! Tokens are secrets: they are never logged, never written to the SQLite
//! cache, and `OAuthTokens`'s `Debug` output is redacted.

use parking_lot::Mutex;
use rumomail_core::backend::{OAuthTokens, TokenStore};
use rumomail_core::config::{KEYCHAIN_SERVICE, LEGACY_KEYCHAIN_SERVICE, Paths};
use rumomail_core::keychain::LayeredKeychain;
use rumomail_core::{Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Normalise the lookup key: token stores are keyed by lower-case e-mail.
pub fn token_key(email: &str) -> String {
    email.trim().to_ascii_lowercase()
}

/// Volatile token store for tests.
#[derive(Default)]
pub struct MemoryTokenStore {
    tokens: Mutex<HashMap<String, OAuthTokens>>,
}

impl MemoryTokenStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl TokenStore for MemoryTokenStore {
    fn load(&self, email: &str) -> Result<Option<OAuthTokens>> {
        Ok(self.tokens.lock().get(&token_key(email)).cloned())
    }

    fn save(&self, email: &str, tokens: &OAuthTokens) -> Result<()> {
        self.tokens.lock().insert(token_key(email), tokens.clone());
        Ok(())
    }

    fn delete(&self, email: &str) -> Result<()> {
        self.tokens.lock().remove(&token_key(email));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// File-backed store (tests, demo mode, and the fallback when the Keychain is
// unavailable)
// ---------------------------------------------------------------------------

/// Tokens in one JSON file with mode 0600, rewritten atomically.
pub struct FileTokenStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FileTokenStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_all(&self) -> Result<BTreeMap<String, OAuthTokens>> {
        match std::fs::read(&self.path) {
            Ok(bytes) if bytes.is_empty() => Ok(BTreeMap::new()),
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| Error::Invalid("token file is corrupt".into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e.into()),
        }
    }

    fn write_all(&self, all: &BTreeMap<String, OAuthTokens>) -> Result<()> {
        use std::io::Write;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(all).map_err(Error::internal)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

impl TokenStore for FileTokenStore {
    fn load(&self, email: &str) -> Result<Option<OAuthTokens>> {
        let _guard = self.lock.lock();
        Ok(self.read_all()?.remove(&token_key(email)))
    }

    fn save(&self, email: &str, tokens: &OAuthTokens) -> Result<()> {
        let _guard = self.lock.lock();
        let mut all = self.read_all()?;
        all.insert(token_key(email), tokens.clone());
        self.write_all(&all)
    }

    fn delete(&self, email: &str) -> Result<()> {
        let _guard = self.lock.lock();
        let mut all = self.read_all()?;
        if all.remove(&token_key(email)).is_some() {
            self.write_all(&all)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// macOS Keychain
// ---------------------------------------------------------------------------

/// Tokens as generic-password items in the user's login Keychain: service
/// [`KEYCHAIN_SERVICE`], account = lower-case e-mail, secret = JSON. A
/// sign-in Romail 0.2.x saved under [`LEGACY_KEYCHAIN_SERVICE`] is read
/// once and copied ([`rumomail_core::keychain::LayeredKeychain`]).
pub struct KeychainTokenStore {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    keychain: LayeredKeychain<SystemKeychain>,
}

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

impl Default for KeychainTokenStore {
    fn default() -> Self {
        Self::new()
    }
}

impl KeychainTokenStore {
    /// The user's own sign-ins: [`KEYCHAIN_SERVICE`], falling back to
    /// [`LEGACY_KEYCHAIN_SERVICE`].
    pub fn new() -> Self {
        Self::with_services(KEYCHAIN_SERVICE, Some(LEGACY_KEYCHAIN_SERVICE.to_owned()))
    }

    /// A different service name only (tests use a throw-away one).
    pub fn with_service(service: impl Into<String>) -> Self {
        Self::with_services(service, None)
    }

    /// `service`, falling back once per sign-in to `legacy`.
    pub fn with_services(service: impl Into<String>, legacy: Option<String>) -> Self {
        Self {
            keychain: LayeredKeychain::new(SystemKeychain, service, legacy),
        }
    }

    /// Whether the Keychain can be written and read back right now (it can
    /// be locked or unavailable in headless sessions).
    pub fn is_available(&self) -> bool {
        let probe = format!("rumomail-probe-{}", crate::util::random_token(6));
        let tokens = OAuthTokens {
            access_token: "probe".into(),
            refresh_token: None,
            expires_at: rumomail_core::Timestamp::ZERO,
            scope: String::new(),
        };
        let ok = self.save(&probe, &tokens).is_ok()
            && matches!(self.load(&probe), Ok(Some(ref t)) if t == &tokens);
        let _ = self.delete(&probe);
        ok
    }
}

#[cfg(target_os = "macos")]
mod keychain_impl {
    use super::*;

    impl TokenStore for KeychainTokenStore {
        fn holds_user_secrets(&self) -> bool {
            true
        }

        fn load(&self, email: &str) -> Result<Option<OAuthTokens>> {
            match self.keychain.read(&token_key(email), "the sign-in")? {
                Some(bytes) => serde_json::from_slice(&bytes)
                    .map(Some)
                    .map_err(|_| Error::Invalid("Keychain item is not valid token data".into())),
                None => Ok(None),
            }
        }

        fn save(&self, email: &str, tokens: &OAuthTokens) -> Result<()> {
            let bytes = serde_json::to_vec(tokens).map_err(Error::internal)?;
            self.keychain.write(&token_key(email), &bytes)
        }

        fn delete(&self, email: &str) -> Result<()> {
            self.keychain.delete(&token_key(email))
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl TokenStore for KeychainTokenStore {
    fn holds_user_secrets(&self) -> bool {
        true
    }
    fn load(&self, _email: &str) -> Result<Option<OAuthTokens>> {
        Err(Error::Io("the Keychain is only available on macOS".into()))
    }
    fn save(&self, _email: &str, _tokens: &OAuthTokens) -> Result<()> {
        Err(Error::Io("the Keychain is only available on macOS".into()))
    }
    fn delete(&self, _email: &str) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Keychain with file fallback
// ---------------------------------------------------------------------------

/// Tries `primary` first and falls back to `fallback` when the primary store
/// fails (locked or unavailable Keychain). Reads consult both, so tokens
/// saved to the fallback during an outage are still found later.
pub struct FallbackTokenStore {
    primary: Arc<dyn TokenStore>,
    fallback: Arc<dyn TokenStore>,
}

impl FallbackTokenStore {
    pub fn new(primary: Arc<dyn TokenStore>, fallback: Arc<dyn TokenStore>) -> Self {
        Self { primary, fallback }
    }
}

impl TokenStore for FallbackTokenStore {
    fn holds_user_secrets(&self) -> bool {
        self.primary.holds_user_secrets() || self.fallback.holds_user_secrets()
    }

    fn load(&self, email: &str) -> Result<Option<OAuthTokens>> {
        match self.primary.load(email) {
            Ok(Some(tokens)) => Ok(Some(tokens)),
            Ok(None) => self.fallback.load(email),
            Err(primary_err) => match self.fallback.load(email) {
                Ok(Some(tokens)) => Ok(Some(tokens)),
                _ => Err(primary_err),
            },
        }
    }

    fn save(&self, email: &str, tokens: &OAuthTokens) -> Result<()> {
        match self.primary.save(email, tokens) {
            Ok(()) => {
                // Do not leave a stale copy behind.
                let _ = self.fallback.delete(email);
                Ok(())
            }
            Err(e) => {
                tracing::warn!(error = %e, "primary token store unavailable; using the fallback");
                self.fallback.save(email, tokens)
            }
        }
    }

    fn delete(&self, email: &str) -> Result<()> {
        let primary = self.primary.delete(email);
        let fallback = self.fallback.delete(email);
        primary.or(fallback)
    }
}

/// The token store a normal (non-demo) run should use: the macOS Keychain,
/// falling back to a 0600 file in the data directory if the Keychain cannot
/// be used. Keychain items are scoped to the data directory
/// ([`Paths::keychain_service`]): only the user's own directory reaches the
/// existing sign-ins.
pub fn default_token_store(paths: &Paths) -> Arc<dyn TokenStore> {
    Arc::new(FallbackTokenStore::new(
        Arc::new(KeychainTokenStore::with_services(
            paths.keychain_service(),
            Some(paths.legacy_keychain_service()),
        )),
        Arc::new(FileTokenStore::new(paths.tokens_file())),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::Timestamp;

    fn tokens(access: &str) -> OAuthTokens {
        OAuthTokens {
            access_token: access.into(),
            refresh_token: Some("refresh".into()),
            expires_at: Timestamp::from_secs(100),
            scope: "s".into(),
        }
    }

    #[test]
    fn memory_store_is_case_insensitive_and_idempotent() {
        let store = MemoryTokenStore::new();
        assert_eq!(store.load("a@x.org").unwrap(), None);
        store.save("A@X.org ", &tokens("one")).unwrap();
        assert_eq!(store.load("a@x.org").unwrap(), Some(tokens("one")));
        store.save("a@x.org", &tokens("two")).unwrap();
        assert_eq!(store.load("A@x.ORG").unwrap(), Some(tokens("two")));
        store.delete("a@X.org").unwrap();
        store.delete("a@x.org").unwrap();
        assert_eq!(store.load("a@x.org").unwrap(), None);
    }

    #[test]
    fn usable_as_trait_object_across_threads() {
        let store: std::sync::Arc<dyn TokenStore> = std::sync::Arc::new(MemoryTokenStore::new());
        let writer = store.clone();
        std::thread::spawn(move || writer.save("t@x.org", &tokens("thread")).unwrap())
            .join()
            .unwrap();
        assert_eq!(
            store.load("t@x.org").unwrap().unwrap().access_token,
            "thread"
        );
    }

    #[test]
    fn file_store_round_trips_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("tokens.json");
        let store = FileTokenStore::new(&path);
        assert_eq!(store.load("a@x.org").unwrap(), None);
        store.delete("a@x.org").unwrap();
        assert!(!path.exists(), "deleting nothing must not create the file");

        store.save("A@x.org", &tokens("one")).unwrap();
        store.save("b@x.org", &tokens("two")).unwrap();
        assert_eq!(store.load("a@X.org").unwrap(), Some(tokens("one")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A second instance sees what the first one wrote.
        let reopened = FileTokenStore::new(&path);
        assert_eq!(reopened.load("b@x.org").unwrap(), Some(tokens("two")));
        reopened.delete("a@x.org").unwrap();
        assert_eq!(store.load("a@x.org").unwrap(), None);
        assert_eq!(store.load("b@x.org").unwrap(), Some(tokens("two")));
    }

    #[test]
    fn corrupt_token_file_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tokens.json");
        std::fs::write(&path, b"{not json").unwrap();
        let store = FileTokenStore::new(&path);
        let err = store.load("a@x.org").unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        // The error text must not echo file contents.
        assert!(!err.to_string().contains("not json"));
    }

    struct BrokenStore;
    impl TokenStore for BrokenStore {
        fn load(&self, _: &str) -> Result<Option<OAuthTokens>> {
            Err(Error::Io("keychain locked".into()))
        }
        fn save(&self, _: &str, _: &OAuthTokens) -> Result<()> {
            Err(Error::Io("keychain locked".into()))
        }
        fn delete(&self, _: &str) -> Result<()> {
            Err(Error::Io("keychain locked".into()))
        }
    }

    #[test]
    fn fallback_store_uses_the_file_when_the_primary_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file: Arc<dyn TokenStore> =
            Arc::new(FileTokenStore::new(dir.path().join("tokens.json")));
        let store = FallbackTokenStore::new(Arc::new(BrokenStore), file.clone());
        store.save("a@x.org", &tokens("one")).unwrap();
        assert_eq!(file.load("a@x.org").unwrap(), Some(tokens("one")));
        assert_eq!(store.load("a@x.org").unwrap(), Some(tokens("one")));
        // Unknown account with a broken primary surfaces the primary error.
        assert!(store.load("nobody@x.org").is_err());
        store.delete("a@x.org").unwrap();
        assert_eq!(file.load("a@x.org").unwrap(), None);
    }

    #[test]
    fn fallback_store_prefers_a_working_primary() {
        let primary: Arc<dyn TokenStore> = Arc::new(MemoryTokenStore::new());
        let fallback: Arc<dyn TokenStore> = Arc::new(MemoryTokenStore::new());
        fallback.save("a@x.org", &tokens("stale")).unwrap();
        let store = FallbackTokenStore::new(primary.clone(), fallback.clone());
        // Found in the fallback while the primary has nothing.
        assert_eq!(store.load("a@x.org").unwrap(), Some(tokens("stale")));
        store.save("a@x.org", &tokens("fresh")).unwrap();
        assert_eq!(primary.load("a@x.org").unwrap(), Some(tokens("fresh")));
        assert_eq!(fallback.load("a@x.org").unwrap(), None);
        assert_eq!(store.load("a@x.org").unwrap(), Some(tokens("fresh")));
    }

    /// Talks to the real login Keychain under a throw-away service name.
    /// When the Keychain cannot be used in this session (locked, headless),
    /// the store must report that through `is_available` and plain errors,
    /// which is what makes the file fallback kick in.
    #[cfg(target_os = "macos")]
    #[test]
    fn keychain_store_round_trips_or_reports_unavailable() {
        let store = KeychainTokenStore::with_service("com.rumomail.app.tests");
        let email = format!("test-{}@rumomail.invalid", crate::util::random_token(6));
        if store.is_available() {
            assert_eq!(store.load(&email).unwrap(), None);
            store.save(&email, &tokens("kc-one")).unwrap();
            assert_eq!(
                store.load(&email.to_uppercase()).unwrap(),
                Some(tokens("kc-one"))
            );
            store.save(&email, &tokens("kc-two")).unwrap();
            assert_eq!(store.load(&email).unwrap(), Some(tokens("kc-two")));
            store.delete(&email).unwrap();
            store.delete(&email).unwrap();
            assert_eq!(store.load(&email).unwrap(), None);
            eprintln!("keychain: available, round trip verified");
        } else {
            assert!(store.save(&email, &tokens("x")).is_err());
            eprintln!("keychain: NOT available in this session; fallback path applies");
        }
    }
}
