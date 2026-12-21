//! # rumomail-imap
//!
//! The IMAP + SMTP backend: how RumoMail connects an account with just an
//! e-mail address and an app password (the default), or with XOAUTH2.
//!
//! Contracts implemented here (all defined in `rumomail-core`):
//! [`rumomail_core::backend::MailBackend`] ([`ImapBackend`], one per account)
//! and [`rumomail_core::account::BackendProvider`] ([`ImapProvider`], one per
//! app). The sync engine, the outbox and the service facade are **not**
//! here: `rumomail-gmail`'s engine drives this backend through the trait
//! exactly as it drives the Gmail API client. Design: `ARCHITECTURE.md`
//! section 17.
//!
//! ## Module layout
//!
//! * [`proto`]    IMAP4rev1 wire format: tokenizer (atoms, quoted strings,
//!   literals `{n}` / `{n+}`, lists, NIL), response parser (status +
//!   response codes, `CAPABILITY`, `LIST` with SPECIAL-USE, `FETCH` items
//!   incl. `BODYSTRUCTURE`, `MODSEQ`, `X-GM-MSGID` / `X-GM-THRID` /
//!   `X-GM-LABELS`, `VANISHED`, `ESEARCH`), command encoder, sequence
//!   sets, modified UTF-7 mailbox names. Shared by the client and the mock
//!   server, so both directions are exercised by the same code.
//! * [`net`]      `TcpStream` + rustls (implicit TLS and mandatory
//!   STARTTLS), inactivity timeout, cancellation, and the mapping of
//!   transport failures to the connection-error taxonomy.
//! * [`conn`]     one signed-in connection: greeting, `CAPABILITY`,
//!   `AUTHENTICATE PLAIN` / `LOGIN` / `XOAUTH2`, `ENABLE QRESYNC`,
//!   `SELECT` with `(QRESYNC (…))`, `STATUS`, `IDLE`.
//! * [`pool`]     small bounded pool per account
//!   (`SyncConfig::imap_pool_size`, one connection of it reserved for
//!   IDLE); a connection the server closed while idle is reopened.
//! * [`folders`]  the server's mailboxes by SPECIAL-USE role, and the
//!   folder <-> label mapping of plain servers.
//! * [`mime`]     header fields, transfer encodings and charsets,
//!   attachments and text parts from `BODYSTRUCTURE`, snippets, the
//!   envelope of outgoing mail.
//! * [`index`]    the UID index: which messages were reported to the
//!   engine, so removals (which IMAP reports by UID only) can be named,
//!   surviving restarts and a crash between report and commit.
//! * [`cursor`]   [`ImapCursor`]: the opaque `SyncCursor` of an IMAP account
//!   (per mailbox: UIDVALIDITY, HIGHESTMODSEQ, UIDNEXT, message count).
//! * [`backend`]  [`ImapBackend`]: `MailBackend`. Gmail mapping (work from
//!   the `\All` mailbox found by SPECIAL-USE, ids from `X-GM-MSGID` /
//!   `X-GM-THRID` printed as the API prints them, labels from
//!   `X-GM-LABELS` + flags, `X-GM-RAW` search) and the plain mapping
//!   (folders as labels, ids from folder + UIDVALIDITY + UID, threads from
//!   `References`); fetching, every mutation, drafts, sending.
//!   `sync.rs`: cursor, `changes_since` (QRESYNC, CONDSTORE-only and bare
//!   fallbacks), listing for initial sync / backfill / search.
//!   `idle.rs`: `wait_for_push`.
//! * [`smtp`]     SMTP submission: `EHLO`, `STARTTLS`, `AUTH PLAIN` /
//!   `LOGIN` / `XOAUTH2`, `MAIL FROM` / `RCPT TO` / `DATA` with
//!   dot-stuffing, reply-code mapping.
//! * [`provider`] [`ImapProvider`]: credentials in the secret store,
//!   backend construction, the staged live connection test.
//! * [`autoconfig`] server settings for more well-known providers (a
//!   built-in table; no network lookups).
//! * [`secrets`]  [`FileSecretStore`] (0600 JSON) for tests and demo mode.
//! * `mock`       (feature `mock`) in-process IMAP + SMTP servers over TLS
//!   with a throw-away CA: Gmail extensions, CONDSTORE/QRESYNC, IDLE,
//!   APPEND, UIDPLUS, MOVE, SPECIAL-USE, ESEARCH, failure injection, and
//!   seeded demo mail.
//!
//! ## What a real Gmail server does differently from the textbook
//!
//! Gmail announces `CONDSTORE` but **not `QRESYNC`**, so removals are never
//! reported by the server there. They are found by comparing the message
//! count with what the cursor recorded and, on a mismatch, comparing the
//! existing UIDs (`UID SEARCH RETURN (ALL)`, an `ESEARCH` sequence set)
//! with the UID index. The mock's Gmail personality behaves the same way;
//! QRESYNC is exercised with the plain personality. Nothing in this crate
//! has been run against a real Gmail or any other real server.
//!
//! ## Why the protocol layer is ours
//!
//! The maintained IMAP crates on crates.io are pre-release (`imap`
//! 3.0.0-alpha, `imap-codec` 2.0.0-alpha), are either tied to an async
//! runtime or to native-tls in their stable line, and do not cover the
//! combination this product needs (`X-GM-EXT-1`, QRESYNC `VANISHED`, IDLE
//! with cancellation, and the *server* side for the mock). The subset
//! RumoMail speaks is small and fixed, both ends are in this crate, and the
//! app has no async runtime (ARCHITECTURE.md section 2): blocking sockets
//! on the engine's threads, rustls for TLS. The same reasoning applies to
//! SMTP submission, which is a dozen commands.
//!
//! ## Secrets
//!
//! App passwords are read from the secret store at connection time into an
//! [`rumomail_core::account::AppPassword`] (redacting `Debug`, zeroed on
//! drop) and written to the TLS stream; they are never formatted into a
//! log line, an error, a command echo or a trace. The protocol tracer
//! (`RUMOMAIL_LOG=trace`) prints `LOGIN`/`AUTHENTICATE`/`AUTH` lines as
//! `<redacted>`; a test feeds a known password through a full session
//! against the mock and greps every captured log line and error for it.

pub mod autoconfig;
pub mod backend;
pub mod conn;
pub mod cursor;
pub mod folders;
mod idle;
pub mod index;
pub mod mime;
#[cfg(feature = "mock")]
pub mod mock;
pub mod net;
pub mod pool;
pub mod proto;
pub mod provider;
pub mod secrets;
pub mod smtp;
mod sync;

pub use backend::{ImapBackend, Tuning};
pub use cursor::{ImapCursor, MailboxPosition};
pub use provider::{ImapProvider, TrustRoots};
pub use secrets::FileSecretStore;
