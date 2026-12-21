//! `rumomail-mcp`: stdio bridge to the running RumoMail app's MCP endpoint, for
//! MCP clients that only speak the stdio transport.
//!
//! Reads newline-delimited JSON-RPC messages from stdin, POSTs each to the
//! app's Streamable HTTP endpoint with the bearer token, and writes the
//! responses to stdout; stderr is for diagnostics only. See
//! [`rumomail_mcp::bridge`].
//!
//! Configuration: `RUMOMAIL_MCP_URL` (default `http://127.0.0.1:47800/mcp`)
//! and `RUMOMAIL_MCP_TOKEN`, as shown in RumoMail > Settings > MCP.

use rumomail_core::mcp::{
    DEFAULT_MCP_PORT, MCP_BIND_ADDR, MCP_ENV_TOKEN, MCP_ENV_URL, MCP_HTTP_PATH,
};
use rumomail_mcp::bridge::{self, BridgeConfig};
use std::process::ExitCode;

fn main() -> ExitCode {
    let default_url = format!("http://{MCP_BIND_ADDR}:{DEFAULT_MCP_PORT}{MCP_HTTP_PATH}");
    if std::env::args().any(|a| a == "--help" || a == "-h") {
        println!(
            "rumomail-mcp: stdio bridge to the RumoMail app's MCP server\n\n\
             Speaks MCP over stdin/stdout and forwards to the running app.\n\n\
             Environment:\n  {MCP_ENV_URL}    endpoint (default {default_url})\n  \
             {MCP_ENV_TOKEN}  bearer token from RumoMail > Settings > MCP"
        );
        return ExitCode::SUCCESS;
    }
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("rumomail-mcp {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let url = rumomail_core::config::env::var_result(MCP_ENV_URL)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or(default_url);
    if let Err(why) = bridge::validate_endpoint(&url) {
        eprintln!("rumomail-mcp: {MCP_ENV_URL} is not usable: {why}");
        return ExitCode::from(2);
    }
    let token = rumomail_core::config::env::var_result(MCP_ENV_TOKEN)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let Some(token) = token else {
        eprintln!(
            "rumomail-mcp: {MCP_ENV_TOKEN} is not set (copy it from RumoMail > Settings > MCP)"
        );
        return ExitCode::from(2);
    };
    let code = bridge::run(
        BridgeConfig { url, token },
        std::io::stdin().lock(),
        std::io::stdout(),
    );
    ExitCode::from(code)
}
