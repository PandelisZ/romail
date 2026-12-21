//! [`ImapProvider`]: the [`BackendProvider`] for
//! [`ConnectionKind::ImapSmtp`]. Owns the credentials (through a
//! [`SecretStore`]) and builds one [`ImapBackend`] per account.

use crate::backend::{ImapBackend, Tuning, profile_of};
use crate::conn::{Conn, Secret, StageFail, as_fail};
use crate::folders::{Folders, Role};
use crate::net::{Fail, IoOptions, tls_config};
use crate::proto::Cmd;
use crate::smtp::Smtp;
use parking_lot::Mutex;
use rumomail_core::account::{
    AccessTokenSource, AppPassword, AuthMethod, BackendProvider, Capabilities, ConnectionErrorKind,
    ConnectionFailure, ConnectionKind, ConnectionReport, ConnectionRequest, ConnectionStage,
    ServerProfile, password_secret_name,
};
use rumomail_core::backend::MailBackend;
use rumomail_core::config::SyncConfig;
use rumomail_core::mcp::SecretStore;
use rumomail_core::model::Account;
use rumomail_core::{AccountId, CancelToken, Error, Result};
use std::collections::HashMap;
use std::sync::Arc;

/// Which certificate authorities a TLS connection trusts. Verification is
/// always on; this only chooses the roots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TrustRoots {
    /// The public web PKI roots (`webpki-roots`), as for every other
    /// connection RumoMail makes.
    #[default]
    Public,
    /// The public roots **plus** these DER certificates. For the mock
    /// servers' throw-away CA in tests and demo mode; never read from user
    /// configuration.
    PublicAnd(Vec<Vec<u8>>),
}

/// An error's text without the variant prefix, for the test report.
fn user_text(e: &Error) -> String {
    match e {
        Error::Invalid(m) | Error::Config(m) | Error::Auth(m) | Error::Network(m) => m.clone(),
        Error::AuthRequired { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// See the module docs.
pub struct ImapProvider {
    secrets: Arc<dyn SecretStore>,
    oauth: Option<Arc<dyn AccessTokenSource>>,
    sync: SyncConfig,
    roots: TrustRoots,
    tuning: Tuning,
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
            tuning: Tuning::default(),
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

    /// Persist each account's UID index under `dir`
    /// (`imap-index-<account>.bin`), so that mail removed while the app was
    /// not running can be told apart without a full resync. Holds ids
    /// only: no addresses, subjects, bodies or credentials.
    pub fn with_state_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.tuning.state_dir = Some(dir.into());
        self
    }

    /// Replace the timing knobs (tests).
    pub fn with_tuning(mut self, tuning: Tuning) -> Self {
        self.tuning = tuning;
        self
    }

    /// The backend opened for `account`, if any.
    pub fn backend(&self, account: AccountId) -> Option<Arc<ImapBackend>> {
        self.backends.lock().get(&account).cloned()
    }

    /// The staged test behind [`BackendProvider::test_connection`].
    fn run_test(
        &self,
        request: &ConnectionRequest,
        cancel: &CancelToken,
        on_stage: &mut dyn FnMut(ConnectionStage),
    ) -> std::result::Result<ServerProfile, StageFail> {
        use ConnectionErrorKind as K;
        let fail_at = |stage: ConnectionStage| move |fail: Fail| StageFail { stage, fail };
        let connect = fail_at(ConnectionStage::ImapConnect);
        if cancel.is_cancelled() {
            return Err(connect(Fail::new(K::Cancelled, "")));
        }
        request
            .validate()
            .map_err(|e| connect(Fail::new(K::Other, user_text(&e))))?;
        let settings = &request.settings;
        let secret = match settings.auth {
            AuthMethod::Password => match &request.password {
                Some(password) => Secret::Password(password.clone()),
                None => return Err(connect(Fail::new(K::Other, "Enter the app password."))),
            },
            AuthMethod::XOAuth2 => {
                let login = fail_at(ConnectionStage::ImapLogin);
                let source = self.oauth.as_ref().ok_or_else(|| {
                    login(Fail::new(
                        K::OAuthRejected,
                        "Sign in with Google is not set up.",
                    ))
                })?;
                Secret::Bearer(
                    source
                        .access_token(&request.email)
                        .map_err(|e| login(Fail::new(K::OAuthRejected, user_text(&e))))?,
                )
            }
        };
        let tls = tls_config(&self.roots).map_err(connect)?;
        let options = IoOptions {
            connect_timeout: self.tuning.connect_timeout,
            // A test should not sit through the long idle timeout.
            io_timeout: self
                .tuning
                .io_timeout
                .min(std::time::Duration::from_secs(20)),
            cancel: Some(cancel.clone()),
        };

        let mut conn = Conn::open(
            &settings.imap,
            &settings.username,
            &secret,
            &tls,
            &options,
            on_stage,
        )?;
        let mailbox = fail_at(ConnectionStage::ImapMailbox);
        let listing = conn
            .run(Cmd::new("LIST").string("").string("*"))
            .map_err(|e| mailbox(as_fail(e)))?;
        let folders = Folders::from_list(&listing.untagged, conn.has("X-GM-EXT-1"));
        let main = match folders.by_role(Role::All) {
            Some(all) if folders.gmail => all.name.clone(),
            _ if folders.gmail => {
                // Gmail lets the user hide folders from IMAP; without All
                // Mail there is nothing to sync from.
                return Err(mailbox(Fail::new(
                    K::MissingServerFeature,
                    "The \"All Mail\" folder is hidden from IMAP. In Gmail's settings, \
                     under Labels, tick \"Show in IMAP\" for All Mail.",
                )));
            }
            _ => "INBOX".to_owned(),
        };
        let (selected, _) = conn.select(&main, None).map_err(|e| mailbox(as_fail(e)))?;
        let profile = profile_of(&conn.caps, u64::from(selected.exists));
        on_stage(ConnectionStage::ImapMailbox);
        let _ = conn.run(Cmd::new("LOGOUT"));
        conn.shutdown();

        let smtp = Smtp::open(
            &settings.smtp,
            &settings.username,
            &secret,
            &tls,
            &options,
            on_stage,
        )?;
        smtp.quit();
        Ok(profile)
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
            self.tuning.clone(),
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
        let mut passed: Vec<ConnectionStage> = Vec::new();
        let result = self.run_test(request, cancel, &mut |stage| {
            passed.push(stage);
            on_stage(stage);
        });
        match result {
            Ok(server) => ConnectionReport {
                passed,
                failure: None,
                server: Some(server),
            },
            Err(StageFail { stage, fail }) => {
                // A cancelled read surfaces as whatever the socket said;
                // the user's intent is what counts.
                let kind = if cancel.is_cancelled() {
                    ConnectionErrorKind::Cancelled
                } else {
                    fail.kind
                };
                tracing::debug!(?stage, ?kind, "connection test failed");
                ConnectionReport::failed(passed, ConnectionFailure::new(stage, kind, &fail.detail))
            }
        }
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
    use rumomail_core::account::{Connection, ServerSettings};
    use rumomail_core::mcp::MemorySecretStore;
    use rumomail_core::notify::NotifyRule;
    use rumomail_core::time::Timestamp;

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
    fn a_test_that_cannot_start_reports_why_without_the_password() {
        let provider = ImapProvider::new(Arc::new(MemorySecretStore::new()), SyncConfig::default())
            .with_tuning(Tuning {
                connect_timeout: std::time::Duration::from_secs(3),
                ..Default::default()
            });
        let mut request =
            ConnectionRequest::with_password("ada@gmail.com", "abcdefghijklmnop").unwrap();
        // Nothing listens here, and nothing leaves this machine.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        request.settings.imap = rumomail_core::account::ServerEndpoint::tls("127.0.0.1", port);
        let mut stages = Vec::new();
        let report =
            provider.test_connection(&request, &CancelToken::new(), &mut |s| stages.push(s));
        assert!(!report.ok());
        assert!(stages.is_empty());
        let failure = report.failure.clone().unwrap();
        assert_eq!(failure.stage, ConnectionStage::ImapConnect);
        assert_eq!(failure.kind, ConnectionErrorKind::Unreachable);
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
