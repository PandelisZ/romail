//! # rumomail-mcp
//!
//! RumoMail's built-in [Model Context Protocol](https://modelcontextprotocol.io)
//! server. The running app exposes it on `127.0.0.1` so local agents can
//! work with the user's mail **through the same service, store and outbox the
//! UI uses** (everything an agent does shows up live in the app).
//!
//! This crate is written against [`rumomail_core::mcp::McpHost`] only. It never
//! sees a token store, an HTTP client for Gmail, or the UI.
//!
//! Read first: `ARCHITECTURE.md`, section "MCP server", and
//! `rumomail-core/src/mcp.rs` (settings, tool table, permission verdicts,
//! confirmation broker, audit entry, host trait: all already implemented and
//! tested there).
//!
//! ## Module layout
//!
//! | Module       | Contents |
//! |--------------|----------|
//! | [`server`]   | [`McpServer`]: the Streamable HTTP endpoint on `tiny_http` (bound to `127.0.0.1` only), request checks ([`server::precheck`]), sessions (`Mcp-Session-Id`), JSON-RPC dispatch (`initialize`, `ping`, `tools/*`, `resources/*`) |
//! | [`protocol`] | JSON-RPC 2.0 framing, supported MCP revisions, error codes |
//! | `guard`      | the per-call pipeline: rate limit -> `McpConfig::verdict` -> validate/resolve -> confirmation -> run -> audit |
//! | [`tools`]    | one planner per tool in [`tools::catalog`] (core's table plus snooze, mute, send later, outbox, filters, contacts, unsubscribe), typed argument structs, JSON Schemas ([`tools::schema`]), pagination, compact results |
//! | `redact`     | one-time-code withholding for tool results |
//! | [`limit`]    | token bucket |
//! | [`token`]    | bearer token generation, constant-time comparison, load-or-create in a `SecretStore` |
//! | [`origin`]   | `Origin`/`Host` header validation and loopback peer check |
//! | [`bridge`]   | the stdio <-> HTTP proxy used by `src/bin/rumomail-mcp.rs` |
//! | [`snippets`] | ready-to-paste client configuration for Settings |
//!
//! ## Using it from the app
//!
//! ```text
//! let server = rumomail_mcp::McpServer::start(host)?;   // host: Arc<dyn McpHost>
//! // ... later, when MCP is switched off or the app quits:
//! drop(server);                                        // or server.stop()
//! ```
//!
//! Start it when `McpConfig::enabled` is (or becomes) true, stop it when it
//! is switched off, restart it when the port changes. Every other setting is
//! re-read from `McpHost::config()` for each request. The confirmation
//! dialog and the audit view are driven by
//! `host.confirmations().subscribe()` ([`rumomail_core::mcp::McpEvent`]).
//!
//! ## Protocol
//!
//! MCP revision **2025-11-25** (also accepts 2025-06-18 and 2025-03-26),
//! Streamable HTTP transport: `POST /mcp` answered with `application/json`
//! (no SSE), `GET /mcp` -> 405, `DELETE /mcp` ends the session. Sessions are
//! required after `initialize`; an unknown session id gets 404 so clients
//! re-initialise.
//!
//! ## SDK decision
//!
//! The workspace has no async runtime (ARCHITECTURE.md section 2), and the
//! official Rust SDK (`rmcp`) is tokio-based. The server is therefore a
//! small hand-written JSON-RPC implementation on blocking `tiny_http`,
//! which also keeps the security-relevant request handling (bind address,
//! `Origin`, bearer check, body limits) in code we can read end to end.
//! `rmcp` **is** used, as a dev-dependency, as the real MCP client in the
//! protocol tests (Streamable HTTP client and child-process transport for
//! the stdio bridge).
//!
//! ## Non-negotiables
//!
//! * Bind `127.0.0.1` only; reject peers that are not loopback
//!   ([`origin::is_loopback_peer`]) and disallowed `Origin`s
//!   ([`origin::origin_allowed`]) before reading the body.
//! * Require `Authorization: Bearer <token>` on every request
//!   ([`token::tokens_match`]); answer 401 without detail otherwise.
//! * Evaluate `McpConfig::verdict` for every `tools/call`, re-reading the
//!   config each time. "Ask" goes through the `ConfirmationBroker`; the
//!   confirmation text is built by the server from the real arguments.
//!   `unsubscribe` is confirmed even under an `Allow` policy, and retrying
//!   a failed send counts as sending.
//! * Tools write only through `MailService` methods.
//! * Results containing e-mail text carry
//!   [`rumomail_core::mcp::UNTRUSTED_CONTENT_NOTICE`]; one-time codes are
//!   withheld unless `expose_one_time_codes`. App passwords and server
//!   settings are never part of a result (`list_accounts` reports only the
//!   connection kind).
//! * Every call is audited (`McpHost::audit`) without message content.
//! * Never log the bearer token; never return OAuth tokens (there is no way
//!   to reach them from here, keep it that way).

pub mod bridge;
mod guard;
pub mod limit;
pub mod origin;
pub mod protocol;
mod redact;
pub mod server;
pub mod snippets;
pub mod token;
pub mod tools;

pub use server::McpServer;
pub use snippets::{Snippet, client_snippets};
