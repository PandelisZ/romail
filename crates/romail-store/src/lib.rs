//! # romail-store
//!
//! The local SQLite cache: accounts, labels, threads, messages, bodies,
//! attachment metadata, drafts, sync state and the outbox, with FTS5 search.
//!
//! The public surface is [`SqliteStore`], which implements
//! [`romail_core::store::MailStore`]. Schema, pragmas and the performance
//! budget are specified in `ARCHITECTURE.md` ("Data model and SQLite schema").
//!
//! ## Module layout (owner: store agent)
//!
//! * [`db`]      connection setup (pragmas, WAL), writer + reader pool
//! * `schema`    migrations (`PRAGMA user_version`)
//! * `accounts`, `labels`, `threads`, `messages`, `search`, `drafts`,
//!   `outbox`, `contacts`, `settings`: one module per area of the trait
//!
//! What exists today is the foundation only: opening a database with the
//! agreed pragmas, the migration runner with the bootstrap migration, and
//! the settings key/value table.

pub mod db;

pub use db::SqliteStore;
