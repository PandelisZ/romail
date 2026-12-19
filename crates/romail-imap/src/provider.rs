//! [`ImapProvider`]: the [`BackendProvider`] for
//! [`ConnectionKind::ImapSmtp`]. Owns the credentials (through a
//! [`SecretStore`]) and builds one [`ImapBackend`] per account.

use crate::backend::ImapBackend;
use parking_lot::Mutex;
use romail_core::account::{
    AccessTokenSource, AppPassword, AuthMethod, BackendProvider, Capabilities, ConnectionErrorKind,
    ConnectionFailure, ConnectionKind, ConnectionReport, ConnectionRequest, ConnectionStage,
    password_secret_name,
};
use romail_core::backend::MailBackend;
use romail_core::config::SyncConfig;
use romail_core::mcp::SecretStore;
use romail_core::model::Account;
use romail_core::{AccountId, CancelToken, Error, Result};
use std::collections::HashMap;
use std::sync::Arc;

/// Which certificate authorities a TLS connection trusts. Verification is
/// always on; this only chooses the roots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TrustRoots {
    /// The public web PKI roots (`webpki-roots`), as for every other
    /// connection Romail makes.
    #[default]
    Public,
    /// The public roots **plus** these DER certificates. For the mock
    /// servers' throw-away CA in tests and demo mode; never read from user
    /// configuration.
    PublicAnd(Vec<Vec<u8>>),
}

/// See the module docs.
pub struct ImapProvider {
    secrets: Arc<dyn SecretStore>,
    oauth: Option<Arc<dyn AccessTokenSource>>,
    sync: SyncConfig,
    roots: TrustRoots,
    backends: Mutex<HashMap<AccountId, Arc<ImapBackend>>>,
}

impl ImapProvider {
    /// `secrets` is the Keychain store in the app, a file or memory store in
    /// tests and demo mode.
    pub fn new(secrets: Arc<dyn SecretStore>, sync: SyncConfig) -> Self {
        Self {
            secrets,
            oauth: None,
            sync,
            roots: TrustRoots::Public,
            backends: Mutex::new(HashMap::new()),
        }
    }

    /// Enable `AuthMethod::XOAuth2` accounts (tokens come from the Gmail
    /// crate's OAuth client).
    pub fn with_oauth(mut self, tokens: Arc<dyn AccessTokenSource>) -> Self {
        self.oauth = Some(tokens);
        self
    }

    /// Additionally trust a test CA (mock servers).
    pub fn with_trust_roots(mut self, roots: TrustRoots) -> Self {
        self.roots = roots;
        self
    }

    /// The stored password of `email`, if any.
    fn password(&self, email: &str) -> Result<Option<AppPassword>> {
        Ok(self
            .secrets
            .get(&password_secret_name(email))?
            .map(AppPassword::new))
    }
}

impl BackendProvider for ImapProvider {
    fn kind(&self) -> ConnectionKind {
        ConnectionKind::ImapSmtp
    }

    fn capabilities(&self, account: &Account) -> Capabilities {
        match self.backends.lock().get(&account.id) {
            Some(backend) => backend.capabilities(),
            None => Capabilities::of(&account.connection),
        }
    }

    fn open(&self, account: &Account) -> Result<Arc<dyn MailBackend>> {
        let settings =
            account.connection.settings().cloned().ok_or_else(|| {
                Error::Invalid(format!("{} is not an IMAP account", account.email))
            })?;
        let needs_password = settings.auth == AuthMethod::Password;
        let password = self.password(&account.email)?;
        if needs_password && password.is_none() {
            return Err(Error::AuthRequired {
                account_id: Some(account.id),
                message: "The app password for this account is not in the Keychain. \
                          Enter it again."
                    .into(),
            });
        }
        if !needs_password && self.oauth.is_none() {
            return Err(Error::Config(
                "Sign in with Google is not set up, so this account cannot use XOAUTH2.".into(),
            ));
        }
        let backend = Arc::new(ImapBackend::new(
            account.id,
            account.email.clone(),
            settings,
            password,
            self.oauth.clone(),
            self.roots.clone(),
            self.sync.imap_pool_size(),
        ));
        if let Some(old) = self.backends.lock().insert(account.id, backend.clone()) {
            old.close();
        }
        Ok(backend)
    }

    fn test_connection(
        &self,
        request: &ConnectionRequest,
        cancel: &CancelToken,
        on_stage: &mut dyn FnMut(ConnectionStage),
    ) -> ConnectionReport {
        // STUB (IMAP owner): connect, validate the certificate, sign in to
        // IMAP, inspect the mailbox, sign in to SMTP; report each stage.
        let _ = on_stage;
        let failure = if cancel.is_cancelled() {
            ConnectionFailure::new(
                ConnectionStage::ImapConnect,
                ConnectionErrorKind::Cancelled,
                "",
            )
        } else if let Err(e) = request.validate() {
            ConnectionFailure::new(
                ConnectionStage::ImapConnect,
                ConnectionErrorKind::Other,
                &e.to_string(),
            )
        } else {
            ConnectionFailure::new(
                ConnectionStage::ImapConnect,
                ConnectionErrorKind::Other,
                "IMAP connections are not implemented yet in this build.",
            )
        };
        ConnectionReport::failed(Vec::new(), failure)
    }

    fn store_credentials(&self, request: &ConnectionRequest) -> Result<()> {
        request.validate()?;
        match (&request.settings.auth, &request.password) {
            (AuthMethod::Password, Some(password)) => self
                .secrets
                .set(&password_secret_name(&request.email), password.expose()),
            (AuthMethod::Password, None) => Err(Error::Invalid("Enter the app password.".into())),
            // XOAUTH2: the tokens are the Gmail crate's business; make sure
            // no stale password stays behind.
            (AuthMethod::XOAuth2, _) => self.secrets.delete(&password_secret_name(&request.email)),
        }
    }

    fn forget(&self, account: &Account) -> Result<()> {
        if let Some(backend) = self.backends.lock().remove(&account.id) {
            backend.close();
        }
        self.secrets.delete(&password_secret_name(&account.email))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use romail_core::account::{Connection, ServerSettings};
    use romail_core::mcp::MemorySecretStore;
    use romail_core::notify::NotifyRule;
    use romail_core::time::Timestamp;

    fn account(email: &str) -> Account {
        Account {
            id: AccountId(7),
            email: email.into(),
            display_name: "Ada".into(),
            position: 0,
            color_index: 0,
            alias: None,
            color: None,
            notify: NotifyRule::default(),
            signature: String::new(),
            authenticated: true,
            created_at: Timestamp(0),
            connection: Connection::ImapSmtp {
                settings: ServerSettings::gmail(email),
            },
        }
    }

    #[test]
    fn credentials_live_only_in_the_secret_store() {
        let secrets = Arc::new(MemorySecretStore::new());
        let provider = ImapProvider::new(secrets.clone(), SyncConfig::default());
        let account = account("ada@gmail.com");
        assert_eq!(provider.kind(), ConnectionKind::ImapSmtp);
        assert!(provider.capabilities(&account).push);

        // No password stored: the account must sign in again.
        let err = provider.open(&account).err().expect("no credential yet");
        assert!(err.needs_reauth(), "{err}");

        let request =
            ConnectionRequest::with_password("Ada@Gmail.com", "abcd efgh ijkl mnop").unwrap();
        provider.store_credentials(&request).unwrap();
        assert_eq!(
            secrets
                .get("imap-password:ada@gmail.com")
                .unwrap()
                .as_deref(),
            Some("abcdefghijklmnop")
        );
        let backend = provider.open(&account).unwrap();
        assert_eq!(backend.account_id(), AccountId(7));
        assert_eq!(backend.capabilities().kind, ConnectionKind::ImapSmtp);

        provider.forget(&account).unwrap();
        assert_eq!(secrets.get("imap-password:ada@gmail.com").unwrap(), None);
        provider.forget(&account).unwrap(); // idempotent
    }

    #[test]
    fn the_stub_test_reports_a_failure_instead_of_pretending() {
        let provider = ImapProvider::new(Arc::new(MemorySecretStore::new()), SyncConfig::default());
        let request =
            ConnectionRequest::with_password("ada@gmail.com", "abcdefghijklmnop").unwrap();
        let mut stages = Vec::new();
        let report =
            provider.test_connection(&request, &CancelToken::new(), &mut |s| stages.push(s));
        assert!(!report.ok());
        assert!(stages.is_empty());
        let text = format!("{report:?}");
        assert!(!text.contains("abcdefghijklmnop"), "{text}");

        let cancelled = CancelToken::new();
        cancelled.cancel();
        let report = provider.test_connection(&request, &cancelled, &mut |_| {});
        assert_eq!(
            report.failure.map(|f| f.kind),
            Some(ConnectionErrorKind::Cancelled)
        );
    }
}
