//! OAuth token storage backends.
//!
//! Tokens are secrets: they are never logged, never written to the SQLite
//! cache, and `OAuthTokens`'s `Debug` output is redacted.

use parking_lot::Mutex;
use romail_core::Result;
use romail_core::backend::{OAuthTokens, TokenStore};
use std::collections::HashMap;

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

#[cfg(test)]
mod tests {
    use super::*;
    use romail_core::Timestamp;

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
}
