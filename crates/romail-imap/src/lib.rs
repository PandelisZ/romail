//! # romail-imap
//!
//! The IMAP + SMTP backend: how Romail connects an account with just an
//! e-mail address and an app password (the default), or with XOAUTH2.
//!
//! Contracts implemented here (all defined in `romail-core`):
//! [`romail_core::backend::MailBackend`] ([`ImapBackend`], one per account)
//! and [`romail_core::account::BackendProvider`] ([`ImapProvider`], one per
//! app). The sync engine, the outbox and the service facade are **not**
//! here: `romail-gmail`'s engine drives this backend through the trait
//! exactly as it drives the Gmail API client. Design: `ARCHITECTURE.md`
//! section 17.
//!
//! **Status: skeleton.** The types, the credential handling and the sync
//! cursor are real; everything that talks to a server answers
//! `Error::unimplemented` until the IMAP owner fills it in.
//!
//! ## Module layout (planned; one owner, the IMAP agent)
//!
//! * [`cursor`]   [`ImapCursor`]: the opaque `SyncCursor` of an IMAP account
//!   (per mailbox: UIDVALIDITY, HIGHESTMODSEQ, UIDNEXT). *Implemented.*
//! * [`provider`] [`ImapProvider`]: credentials in the secret store, backend
//!   construction, the live connection test. *Credential handling
//!   implemented; the test is a stub.*
//! * [`backend`]  [`ImapBackend`]: `MailBackend` over a connection pool.
//!   *Stub.*
//! * `proto`      IMAP4rev1 wire format, written here: tokenizer (atoms,
//!   quoted strings, literals `{n}` / `{n+}`, lists, NIL), response parser
//!   (status + response codes, `CAPABILITY`, `LIST` with SPECIAL-USE,
//!   `FETCH` items incl. `ENVELOPE`, `BODYSTRUCTURE`, `MODSEQ`,
//!   `X-GM-MSGID` / `X-GM-THRID` / `X-GM-LABELS`, `VANISHED`, `ESEARCH`,
//!   `APPENDUID` / `COPYUID`), command encoder, modified UTF-7 mailbox
//!   names. Shared by the client and the mock server, so both directions
//!   are exercised by the same code and its tests.
//! * `tls`        `TcpStream` + rustls (implicit TLS and mandatory
//!   STARTTLS), timeouts, [`TrustRoots`].
//! * `conn`       one authenticated connection: greeting, `CAPABILITY`,
//!   `LOGIN` / `AUTHENTICATE PLAIN` / `XOAUTH2`, `ENABLE QRESYNC`,
//!   `ID`, `SELECT`/`EXAMINE` with `(QRESYNC (…))`, `COMPRESS` never.
//! * `pool`       small bounded pool per account
//!   (`SyncConfig::imap_pool_size`, one connection reserved for IDLE);
//!   reopens a connection the server closed while idle.
//! * `gmail`      Gmail mapping: work from `[Gmail]/All Mail` (found by
//!   SPECIAL-USE `\All`, not by name), ids from `X-GM-MSGID`/`X-GM-THRID`
//!   printed as the API prints them (lower-case hex), labels from
//!   `X-GM-LABELS` + flags, Trash and Spam as their own mailboxes,
//!   `X-GM-RAW` search, label changes with `UID STORE ±X-GM-LABELS`.
//! * `folders`    plain IMAP mapping: folders as labels, threading by
//!   `References` / `In-Reply-To`, `MOVE` (or `COPY` + `\Deleted` +
//!   `UID EXPUNGE`).
//! * `sync`       `current_cursor`, `changes_since` (QRESYNC, CONDSTORE-only
//!   and bare fallbacks), `list_thread_ids` paging for initial sync and
//!   backfill, BODYSTRUCTURE-driven partial fetches.
//! * `idle`       `wait_for_push`: IDLE on the Inbox, re-issued before the
//!   29-minute limit, woken by `CancelToken`.
//! * `smtp`       SMTP submission, written here: `EHLO`, `STARTTLS`,
//!   `AUTH PLAIN` / `XOAUTH2`, `MAIL FROM` / `RCPT TO` / `DATA` with
//!   dot-stuffing, reply-code mapping to the error taxonomy.
//! * `autoconfig` server settings beyond `ServerSettings::for_email`
//!   (well-known providers; no network lookups of third-party databases).
//! * `secrets`    `FileSecretStore` (0600 JSON at `Paths::secrets_file`)
//!   for tests and demo mode. Real passwords only go to the Keychain store
//!   from `romail-platform`.
//! * `mock`       (feature `mock`) in-process IMAP + SMTP servers over TLS
//!   with a throw-away CA: Gmail extensions, CONDSTORE/QRESYNC, IDLE,
//!   APPEND, UIDPLUS, MOVE, SPECIAL-USE, failure injection (bad login with
//!   Gmail's wordings, `[UNAVAILABLE]`, dropped connections, UIDVALIDITY
//!   change, no-QRESYNC and no-CONDSTORE personalities), and datasets
//!   seeded from the same demo mail as the Gmail mock.
//!
//! ## Why the protocol layer is ours
//!
//! The maintained IMAP crates on crates.io are pre-release (`imap`
//! 3.0.0-alpha, `imap-codec` 2.0.0-alpha), are either tied to an async
//! runtime or to native-tls in their stable line, and do not cover the
//! combination this product needs (`X-GM-EXT-1`, QRESYNC `VANISHED`, IDLE
//! with cancellation, and the *server* side for the mock). The subset
//! Romail speaks is small and fixed, both ends are in this crate, and the
//! app has no async runtime (ARCHITECTURE.md section 2): blocking sockets
//! on the engine's threads, rustls for TLS. The same reasoning applies to
//! SMTP submission, which is a dozen commands.
//!
//! ## Secrets
//!
//! App passwords are read from the secret store at connection time into an
//! [`romail_core::account::AppPassword`] (redacting `Debug`, zeroed on
//! drop) and written to the TLS stream; they are never formatted into a
//! log line, an error, a command echo or a trace. The protocol tracer
//! (`ROMAIL_LOG=trace`) prints `LOGIN`/`AUTHENTICATE`/`AUTH` lines as
//! `<redacted>`; a test feeds a known password through a full session
//! against the mock and greps every captured log line and error for it.

pub mod backend;
pub mod cursor;
pub mod provider;

pub use backend::ImapBackend;
pub use cursor::{ImapCursor, MailboxPosition};
pub use provider::{ImapProvider, TrustRoots};
