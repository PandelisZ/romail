//! # romail-mcp
//!
//! Romail's built-in [Model Context Protocol](https://modelcontextprotocol.io)
//! server. The running app exposes it on `127.0.0.1` so local agents can
//! work with the user's mail **through the same service, store and outbox the
//! UI uses** (everything an agent does shows up live in the app).
//!
//! This crate is written against [`romail_core::mcp::McpHost`] only. It never
//! sees a token store, an HTTP client for Gmail, or the UI.
//!
//! Read first: `ARCHITECTURE.md`, section "MCP server", and
//! `romail-core/src/mcp.rs` (settings, tool table, permission verdicts,
//! confirmation broker, audit entry, host trait: all already implemented and
//! tested there).
//!
//! ## Module layout
//!
//! | Module      | Status   | Contents |
//! |-------------|----------|----------|
//! | [`token`]   | done     | bearer token generation, constant-time comparison, load-or-create in a `SecretStore` |
//! | [`origin`]  | done     | `Origin` header validation and loopback peer check |
//! | `protocol`  | to write | JSON-RPC 2.0 framing, MCP lifecycle (`initialize`, `notifications/initialized`, `ping`), `tools/list`, `tools/call`, `resources/*` |
//! | `http`      | to write | Streamable HTTP transport on `tiny_http`: `POST /mcp` (JSON response), `GET /mcp` (405 unless SSE is implemented), `DELETE /mcp` (session end), `Mcp-Session-Id`, protocol-version header |
//! | `server`    | to write | `McpServer::start(host) -> McpServerHandle` (binds [`romail_core::mcp::MCP_BIND_ADDR`] only), worker threads, shutdown, `McpServerStatus` events |
//! | `tools`     | to write | one function per tool in [`romail_core::mcp::tools::ALL`], typed argument structs, JSON Schemas, pagination, compact results |
//! | `guard`     | to write | the per-call pipeline: authenticate -> rate-limit -> `McpConfig::verdict` -> confirmation -> run -> audit |
//! | `redact`    | to write | untrusted-content wrapping and one-time-code withholding for tool results |
//! | `bridge`    | to write | the stdio <-> HTTP proxy used by `src/bin/romail-mcp.rs` |
//!
//! ## SDK decision
//!
//! The workspace has no async runtime (ARCHITECTURE.md section 2), and the
//! official Rust SDK (`rmcp`) is tokio-based. The server is therefore planned
//! as a small hand-written JSON-RPC implementation on blocking `tiny_http`,
//! which also keeps the security-relevant request handling (bind address,
//! `Origin`, bearer check, body limits) in code we can read end to end.
//! `rmcp` **is** used, as a dev-dependency, as the real MCP client in the
//! protocol tests (Streamable HTTP client and child-process transport for the
//! stdio bridge). Whoever implements the server must check the current MCP
//! specification revision rather than rely on memory, and may revisit this
//! decision (an isolated tokio runtime on a dedicated thread inside this
//! crate would be acceptable; tokio in `romail-app` would not).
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
//! * Tools write only through `MailService` methods.
//! * Results containing e-mail text carry
//!   [`romail_core::mcp::UNTRUSTED_CONTENT_NOTICE`]; one-time codes are
//!   withheld unless `expose_one_time_codes`.
//! * Every call is audited (`McpHost::audit`) without message content.
//! * Never log the bearer token; never return OAuth tokens (there is no way
//!   to reach them from here, keep it that way).

pub mod origin;
pub mod token;
