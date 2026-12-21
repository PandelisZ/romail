//! # rumomail-gmail
//!
//! Everything that talks to Google: OAuth, the Gmail REST client, MIME
//! building/parsing, the sync engine, the service facade the app uses, and a
//! mock Gmail server for tests and demo mode.
//!
//! Contracts implemented here (all defined in `rumomail-core`):
//! [`rumomail_core::backend::MailBackend`] ([`GmailClient`]),
//! [`rumomail_core::backend::TokenStore`] ([`KeychainTokenStore`],
//! [`FileTokenStore`], [`MemoryTokenStore`]),
//! [`rumomail_core::service::MailService`] ([`GmailService`]).
//!
//! ## Module layout
//!
//! * [`tokens`]  token stores (Keychain, file, memory, Keychain-with-fallback)
//! * [`oauth`]   installed-app flow: PKCE (S256), loopback listener on
//!   `127.0.0.1:<random port>`, state check, code exchange, refresh, revoke
//! * [`http`]    thin `ureq` wrapper: error mapping to `rumomail_core::Error`,
//!   never logs headers or bodies
//! * [`client`]  [`GmailClient`]: typed REST client, token refresh on 401,
//!   optional retry/backoff, bounded-concurrency batch fetches
//! * [`mime`]    RFC 5322 building for send/drafts, parsing Gmail payloads,
//!   and `render_body`: untrusted HTML/plain -> `RenderedBody`
//! * [`palette`] Gmail's fixed label colour palette (checked before queueing)
//! * [`sync`]    per-account engine and worker: initial sync, history-based
//!   incremental sync, outbox replay, backoff
//! * [`service`] [`GmailService`]: the facade the app talks to
//! * [`mock`]    (feature `mock`) in-process Gmail + OAuth HTTP server with
//!   seedable demo mailboxes, plus an in-memory `MailStore`
//!
//! Network access is blocking (`ureq`) and happens only on this crate's
//! worker threads or on the caller's background thread; see
//! `ARCHITECTURE.md`, "Threading model".

pub mod client;
pub mod http;
pub mod mime;
pub mod oauth;
pub mod palette;
pub mod service;
pub mod sync;
pub mod tokens;
pub mod unsubscribe;
pub mod util;

#[cfg(feature = "mock")]
pub mod mock;

pub use client::{ClientOptions, GmailClient, RetryPolicy};
pub use palette::{GMAIL_LABEL_COLORS, gmail_label_color, is_gmail_label_color};
pub use service::GmailService;
pub use tokens::{
    FallbackTokenStore, FileTokenStore, KeychainTokenStore, MemoryTokenStore, default_token_store,
};
