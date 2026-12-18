//! `romail-mcp`: stdio bridge to the running Romail app's MCP endpoint, for
//! MCP clients that only speak the stdio transport.
//!
//! Planned behaviour (see `romail_mcp` crate docs, module `bridge`):
//! read newline-delimited JSON-RPC messages from stdin, POST each to the
//! app's Streamable HTTP endpoint with the bearer token, and write the
//! responses to stdout; stderr is for diagnostics only.
//!
//! Configuration: `ROMAIL_MCP_URL` (default `http://127.0.0.1:47800/mcp`)
//! and `ROMAIL_MCP_TOKEN`, as printed by Settings > MCP.
//!
//! **Not implemented yet**: this skeleton validates its configuration and
//! exits with a clear error instead of pretending to serve.

use romail_core::mcp::{
    DEFAULT_MCP_PORT, MCP_BIND_ADDR, MCP_ENV_TOKEN, MCP_ENV_URL, MCP_HTTP_PATH,
};
use std::process::ExitCode;

fn main() -> ExitCode {
    let url = std::env::var(MCP_ENV_URL)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| format!("http://{MCP_BIND_ADDR}:{DEFAULT_MCP_PORT}{MCP_HTTP_PATH}"));
    if std::env::args().any(|a| a == "--help" || a == "-h") {
        println!(
            "romail-mcp: stdio bridge to the Romail app's MCP server\n\n\
             Environment:\n  {MCP_ENV_URL}    endpoint (default http://{MCP_BIND_ADDR}:{DEFAULT_MCP_PORT}{MCP_HTTP_PATH})\n  \
             {MCP_ENV_TOKEN}  bearer token from Romail > Settings > MCP"
        );
        return ExitCode::SUCCESS;
    }
    let has_token = std::env::var(MCP_ENV_TOKEN).is_ok_and(|v| !v.trim().is_empty());
    if !has_token {
        eprintln!("romail-mcp: {MCP_ENV_TOKEN} is not set (copy it from Romail > Settings > MCP)");
        return ExitCode::from(2);
    }
    eprintln!("romail-mcp: the stdio bridge is not implemented yet (endpoint would be {url})");
    ExitCode::from(1)
}
