//! # romail-gmail
//!
//! Everything that talks to Google: OAuth, the Gmail REST client, MIME
//! building/parsing, the sync engine, the service facade the app uses, and a
//! mock Gmail server for tests and demo mode.
//!
//! Contracts implemented here (all defined in `romail-core`):
//! [`romail_core::backend::MailBackend`], [`romail_core::backend::TokenStore`],
//! [`romail_core::service::MailService`].
//!
//! ## Module layout (owner: gmail agent)
//!
//! * [`tokens`]  token stores: `MemoryTokenStore` (here), `FileTokenStore`,
//!   `KeychainTokenStore` (macOS Keychain via `security-framework`)
//! * `oauth`     installed-app flow: PKCE (S256), loopback listener on
//!   `127.0.0.1:<random port>`, state check, code exchange, refresh, revoke
//! * `http`      thin `ureq` wrapper: auth header, error mapping to
//!   `romail_core::Error`, never logs headers or bodies with tokens
//! * `client`    `GmailClient: MailBackend` (REST + JSON shapes)
//! * `mime`      RFC 5322 building for send/drafts (`mail-builder`), parsing
//!   Gmail payloads, and `render_body`: untrusted HTML/plain -> `RenderedBody`
//! * `sync`      per-account worker: initial sync, history-based incremental
//!   sync, outbox replay, backoff
//! * `service`   `GmailService: MailService`
//! * `mock`      (feature `mock`) in-process Gmail + OAuth HTTP server with
//!   seedable demo mailboxes
//!
//! Network access is blocking (`ureq`) and happens only on this crate's
//! worker threads or on the caller's background thread; see
//! `ARCHITECTURE.md`, "Threading model".

pub mod tokens;

pub use tokens::MemoryTokenStore;
