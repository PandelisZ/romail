//! The error type shared across crates.
//!
//! Implementation crates keep their own rich internal errors if they like, but
//! everything that crosses a trait in this crate is an [`Error`]. Variants are
//! chosen by *what the caller should do about it* (retry, re-authenticate,
//! resync, tell the user), not by which library failed.

use crate::ids::AccountId;
use std::time::Duration;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Local database failure (I/O, corruption, constraint, migration).
    #[error("storage error: {0}")]
    Storage(String),

    /// The requested entity is not in the local cache / not on the server.
    #[error("not found: {0}")]
    NotFound(String),

    /// Transport-level failure (DNS, TLS, connection reset, timeout). Retry
    /// with backoff; the device may simply be offline.
    #[error("network error: {0}")]
    Network(String),

    /// The server answered with a non-success status that is not covered by a
    /// more specific variant. `message` is the server's error text, never a
    /// request header or token.
    #[error("server returned HTTP {status}: {message}")]
    Http { status: u16, message: String },

    /// HTTP 429 / 403 `rateLimitExceeded` / `userRateLimitExceeded`. Retry
    /// after `retry_after` if the server gave one, otherwise back off.
    #[error("rate limited by server")]
    RateLimited { retry_after: Option<Duration> },

    /// The refresh token is missing, revoked or expired: the user must sign in
    /// again. Sync for this account stops until they do.
    #[error("account {account_id:?} needs to sign in again: {message}")]
    AuthRequired {
        account_id: Option<AccountId>,
        message: String,
    },

    /// OAuth flow failure that is not "sign in again" (user denied consent,
    /// state mismatch, loopback listener could not bind, bad client id...).
    #[error("authentication failed: {0}")]
    Auth(String),

    /// `history.list` returned 404: our `startHistoryId` is too old. The sync
    /// engine must fall back to a full resync.
    #[error("history id expired; full resync required")]
    HistoryExpired,

    /// Required configuration is missing or malformed (e.g. no Google OAuth
    /// client id). The message is user-presentable.
    #[error("configuration error: {0}")]
    Config(String),

    /// Malformed data from outside: bad JSON, bad MIME, bad base64.
    #[error("invalid data: {0}")]
    Invalid(String),

    /// The Roder binary is missing, not signed in, crashed, or spoke a
    /// protocol we do not understand.
    #[error("AI error: {0}")]
    Ai(String),

    /// The account's backend cannot do this at all (e.g. server-side filters
    /// on an IMAP account). The payload names the feature ("server-side
    /// filters"); callers normally avoid the call by checking
    /// `Capabilities` first, so this is the safety net. Never retried.
    #[error("{0} is not available for this account")]
    Unsupported(String),

    /// The account's OAuth grant lacks a scope the call needs (an account
    /// authorised before `gmail.settings.basic` was requested). The user
    /// must re-authorise (`MailService::begin_reauthorize`); the payload is
    /// the missing scope.
    #[error("this account must be re-authorised to grant {0}")]
    MissingScope(String),

    /// The operation was cancelled via a [`crate::CancelToken`].
    #[error("cancelled")]
    Cancelled,

    /// **(Round 4)** Plain SMTP: the message was transmitted but the
    /// server's final answer never arrived (the connection dropped after
    /// `DATA`). It may or may not have been sent; the outbox never retries
    /// it on its own (`FailureKind::MaybeSent`). The payload is
    /// user-presentable.
    #[error("{0}")]
    MaybeSent(String),

    /// **(Round 4)** IMAP: the change names messages by UIDs of a mailbox
    /// whose UIDVALIDITY has changed since, so they mean nothing any more.
    /// The outbox remaps them by `Message-ID` or marks the entry
    /// `FailureKind::StaleTarget`. The payload names the mailbox.
    #[error("the server renumbered {0}")]
    StaleTarget(String),

    /// Local file/process I/O outside the database.
    #[error("I/O error: {0}")]
    Io(String),

    /// A bug or an unexpected state. Should be rare; always logged.
    #[error("internal error: {0}")]
    Internal(String),
}

impl Error {
    /// Whether retrying the same operation later can succeed without user
    /// involvement. The outbox and the sync loop use this to decide between
    /// "back off and retry" and "give up and surface to the user".
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Network(_) | Error::RateLimited { .. } => true,
            Error::Http { status, .. } => *status >= 500 || *status == 408,
            _ => false,
        }
    }

    /// Whether the user must re-authenticate before anything will work.
    pub fn needs_reauth(&self) -> bool {
        matches!(self, Error::AuthRequired { .. })
    }

    pub fn storage(e: impl std::fmt::Display) -> Self {
        Error::Storage(e.to_string())
    }
    pub fn network(e: impl std::fmt::Display) -> Self {
        Error::Network(e.to_string())
    }
    pub fn invalid(e: impl std::fmt::Display) -> Self {
        Error::Invalid(e.to_string())
    }
    pub fn internal(e: impl std::fmt::Display) -> Self {
        Error::Internal(e.to_string())
    }
    pub fn not_found(what: impl std::fmt::Display) -> Self {
        Error::NotFound(what.to_string())
    }
    /// For contract methods an implementation does not provide yet (the
    /// default bodies of trait methods added after the foundation). Never
    /// the right answer in a finished implementation.
    pub fn unimplemented(method: &str) -> Self {
        Error::Internal(format!("not implemented: {method}"))
    }
    /// `feature` reads naturally before "is not available for this account".
    pub fn unsupported(feature: &str) -> Self {
        Error::Unsupported(feature.to_owned())
    }
    /// Whether the feature is simply absent for this account (hide/disable
    /// it) as opposed to having failed.
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Error::Unsupported(_) | Error::MissingScope(_))
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_classification() {
        assert!(Error::Network("reset".into()).is_transient());
        assert!(Error::RateLimited { retry_after: None }.is_transient());
        assert!(
            Error::Http {
                status: 503,
                message: String::new()
            }
            .is_transient()
        );
        assert!(
            !Error::Http {
                status: 400,
                message: String::new()
            }
            .is_transient()
        );
        assert!(!Error::HistoryExpired.is_transient());
        let auth = Error::AuthRequired {
            account_id: Some(AccountId(1)),
            message: "x".into(),
        };
        assert!(!auth.is_transient());
        assert!(auth.needs_reauth());
        let unsupported = Error::unsupported("server-side filters");
        assert!(!unsupported.is_transient() && unsupported.is_unavailable());
        assert_eq!(
            unsupported.to_string(),
            "server-side filters is not available for this account"
        );
        assert!(Error::MissingScope("x".into()).is_unavailable());
        assert!(!Error::HistoryExpired.is_unavailable());
        // Neither may ever be retried automatically.
        assert!(!Error::MaybeSent("x".into()).is_transient());
        assert!(!Error::StaleTarget("INBOX".into()).is_transient());
    }

    #[test]
    fn io_errors_convert() {
        let e: Error = std::io::Error::other("boom").into();
        assert!(matches!(e, Error::Io(ref m) if m.contains("boom")));
    }
}
