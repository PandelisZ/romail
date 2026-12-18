//! # romail-core
//!
//! Domain types, the error type, and the contracts between Romail's crates.
//! Nothing in here does I/O apart from [`config`] (reading `config.toml` and
//! environment variables).
//!
//! ## Who implements what
//!
//! | Contract                    | Implemented by  | Consumed by                 |
//! |-----------------------------|-----------------|-----------------------------|
//! | [`store::MailStore`]        | `romail-store`  | `romail-gmail`, `romail-app`|
//! | [`backend::MailBackend`]    | `romail-gmail`  | `romail-gmail` sync engine  |
//! | [`backend::TokenStore`]     | `romail-gmail`  | `romail-gmail` OAuth        |
//! | [`service::MailService`]    | `romail-gmail`  | `romail-app`                |
//! | [`ai::AiEngine`]            | `romail-ai`     | `romail-app`                |
//!
//! ## The one rule about threads
//!
//! **Every trait method in this crate is synchronous and may block** (SQLite,
//! HTTP, child processes). Implementations are `Send + Sync`. The GPUI app
//! must never call them on the UI thread: it wraps calls in
//! `cx.background_spawn(async move { .. })` and awaits the task from a
//! foreground `cx.spawn`. Push-style results (sync progress, AI tokens) arrive
//! over [`async_channel`] receivers, which can be awaited on GPUI's foreground
//! executor and read with `recv_blocking()` in plain tests.
//! See `ARCHITECTURE.md`, "Threading model".

pub mod ai;
pub mod backend;
pub mod cancel;
pub mod config;
pub mod error;
pub mod event;
pub mod ids;
pub mod model;
pub mod mutation;
pub mod query;
pub mod search;
pub mod service;
pub mod store;
pub mod time;

pub use cancel::CancelToken;
pub use error::{Error, Result};
pub use event::{EventBus, ServiceEvent, SyncPhase, SyncStatus};
pub use ids::{
    AccountId, AttachmentId, DraftId, HistoryId, LabelId, MessageId, MutationId, ThreadId,
    ThreadKey,
};
pub use model::*;
pub use time::Timestamp;

/// Re-exported so every crate uses the same channel type for events/streams.
pub use async_channel;
