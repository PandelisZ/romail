//! # rumomail-core
//!
//! Domain types, the error type, and the contracts between RumoMail's crates.
//! Nothing in here does I/O apart from [`config`] (reading `config.toml` and
//! environment variables).
//!
//! ## Who implements what
//!
//! | Contract                    | Implemented by  | Consumed by                 |
//! |-----------------------------|-----------------|-----------------------------|
//! | [`store::MailStore`]        | `rumomail-store`  | `rumomail-gmail`, `rumomail-app`|
//! | [`backend::MailBackend`]    | `rumomail-gmail`  | `rumomail-gmail` sync engine  |
//! | [`backend::TokenStore`]     | `rumomail-gmail`  | `rumomail-gmail` OAuth        |
//! | [`service::MailService`]    | `rumomail-gmail`  | `rumomail-app`                |
//! | [`ai::AiEngine`]            | `rumomail-ai`     | `rumomail-app`                |
//! | [`mcp::McpHost`]            | `rumomail-app`    | `rumomail-mcp`                |
//! | [`mcp::SecretStore`]        | `rumomail-platform` | `rumomail-app` (MCP token)  |
//! | [`otp::OneTimeCodeScanner`] | `rumomail-platform` | `rumomail-app`, `rumomail-mcp`|
//! | [`platform::Notifier`], [`platform::Clipboard`], [`platform::NotchPresenter`], [`platform::WidgetWriter`] | `rumomail-platform` | `rumomail-app` |
//!
//! Pure shared logic that several crates must agree on also lives here:
//! label hierarchy ([`labels`]), shared labels ([`shared`]), colours
//! ([`color`]), notification rules ([`notify`]), MCP permissions and the
//! confirmation broker ([`mcp`]), one-time-code redaction ([`otp`]) and
//! `rumomail://` links ([`deeplink`]).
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

pub mod account;
pub mod ai;
pub mod backend;
pub mod cancel;
pub mod canvas;
pub mod channels;
pub mod color;
pub mod config;
pub mod contacts;
pub mod deeplink;
pub mod error;
pub mod event;
pub mod filters;
pub mod identity;
pub mod ids;
pub mod keychain;
pub mod keys;
pub mod labels;
pub mod learn;
pub mod links;
pub mod mcp;
pub mod model;
pub mod mutation;
pub mod notify;
pub mod otp;
pub mod platform;
pub mod query;
pub mod quote;
pub mod richtext;
pub mod search;
pub mod service;
pub mod shared;
pub mod snooze;
pub mod store;
pub mod syncpolicy;
pub mod time;
pub mod unsubscribe;
pub mod update;

pub use cancel::CancelToken;
pub use error::{Error, Result};
pub use event::{EventBus, ServiceEvent, SyncPhase, SyncStatus};
pub use ids::{
    AccountId, AttachmentId, ChannelId, DraftId, HistoryId, LabelId, MessageId, MutationId,
    SharedLabelId, ThreadId, ThreadKey,
};
pub use model::*;
pub use time::Timestamp;

/// Re-exported so every crate uses the same channel type for events/streams.
pub use async_channel;
