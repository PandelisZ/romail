//! The integration layer: everything that connects the service crates to
//! each other and to the app. Owner: integration.
//!
//! * [`backend`]  the composition root: SQLite store + Gmail service + Roder
//!   engine + platform pipeline + MCP server, for real accounts and for
//!   `--demo` (in-process mock Gmail server).
//! * [`channels`] the thread that sorts new mail into channels.
//! * [`cloud`]    the optional rumomail.com account: signing in, and the
//!   settings that sync.
//! * [`drafts`]   continuing a Gmail draft written in another client.
//! * [`learning`] the activity log, the heartbeat, suggestions and learned
//!   rules (`rumomail-learn`) on the backend's store and service.
//! * [`pipeline`] `ServiceEvent`s to one-time-code handling, notifications,
//!   the notch popup, the Dock badge and the widget snapshot
//!   (`ARCHITECTURE.md` §16).
//! * [`mcp`]      the `McpHost` the built-in MCP server runs on, and the
//!   start/stop logic that follows the `[mcp]` configuration.
//! * [`ui`]       the GPUI side: routing platform events, deep links and MCP
//!   confirmations into the window, and applying configuration changes.
//!
//! Nothing here runs on the UI thread except [`ui`]; the rest lives on plain
//! OS threads owned by this layer or by the service crates.

pub mod avatars;
pub mod backend;
pub mod canvas;
pub mod channels;
pub mod cloud;
pub mod connect;
pub mod drafts;
pub mod learning;
pub mod mcp;
pub mod pipeline;
pub mod ui;

use parking_lot::RwLock;
use rumomail_core::config::AppConfig;
use std::sync::Arc;

/// The live configuration, shared by every long-lived service. Settings
/// writes it through [`backend::Backend::reconfigure`]; readers take a
/// snapshot per event or request, so changes apply without a restart.
pub type SharedConfig = Arc<RwLock<AppConfig>>;
