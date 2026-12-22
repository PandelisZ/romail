//! # rumomail-store
//!
//! The local SQLite cache: accounts, labels, threads, messages, bodies,
//! attachment metadata, drafts, sync state and the outbox, with FTS5 search.
//!
//! The public surface is [`SqliteStore`], which implements
//! [`rumomail_core::store::MailStore`], plus [`BlobCache`] (the on-disk cache
//! for downloaded attachment bytes). Pragmas and the performance budget are
//! specified in `ARCHITECTURE.md` ("Data model and SQLite schema"); the
//! final schema and the reasoning behind it are in [`schema`].
//!
//! ## Module layout
//!
//! * [`db`]       connection setup (pragmas, WAL), writer + reader pool,
//!   migration runner
//! * `schema`     the migrations
//! * `write`      message upserts, label deltas and all derived data (thread
//!   aggregates, label membership and counts, FTS rows, contacts)
//! * `query`      thread-list reads: label views, unified view, search
//! * `mail`       thread/message/body reads, body-cache pruning, stats
//! * `accounts`   accounts (with their tag), sync state, labels, label
//!   preferences, label edits and id rebinding
//! * `shared`     shared labels (one label per account, merged views)
//! * `audit`      the MCP audit trail
//! * `learn`      the activity log, suggestions, learned rules and heartbeat
//!   runs (`rumomail_core::learn::LearningStore`)
//! * `local`      per-thread state only this Mac knows: snooze wake times
//!   and the resurfaced sort boost
//! * `rules`      caches of Gmail filters and the vacation responder, and
//!   the local block rules
//! * `contacts`   the contacts view (aggregation and ranking)
//! * `outbox`     pending mutations, drafts, composer autocomplete
//! * `store`      the `MailStore` impl (one read or one write transaction
//!   per method)
//! * [`blob`]     attachment file cache with a size cap
//! * [`testkit`]  deterministic synthetic mail for tests and benchmarks

mod accounts;
mod audit;
pub mod blob;
mod channels;
mod codec;
mod contacts;
pub mod db;
mod identities;
mod learn;
mod local;
mod mail;
mod outbox;
mod query;
mod rules;
mod schema;
mod shared;
mod store;
pub mod testkit;
mod text;
mod write;

#[cfg(test)]
mod tests;

pub use blob::{BlobCache, sanitize_filename};
pub use db::{SCHEMA_VERSION, SqliteStore, StoreOptions};
