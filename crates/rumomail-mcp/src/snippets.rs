//! Ready-to-paste client configuration, shown in Settings > MCP next to the
//! token. Pure string building; the token is only ever placed where the
//! user will paste it.

use rumomail_core::mcp::{MCP_ENV_TOKEN, MCP_ENV_URL};
use serde_json::json;

/// One copyable block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snippet {
    /// Stable identifier (`claude-code-http`, `claude-code-stdio`,
    /// `codex-stdio`, `codex-http`, `mcp-json-http`, `mcp-json-stdio`,
    /// `roder`, `curl`).
    pub id: &'static str,
    pub title: &'static str,
    /// What to do with it.
    pub hint: &'static str,
    /// `shell`, `json` or `toml`.
    pub language: &'static str,
    pub text: String,
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn pretty(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// Snippets for the given endpoint and token. `bridge_path` is the absolute
/// path of the `rumomail-mcp` stdio bridge (inside the app bundle:
/// `RumoMail.app/Contents/MacOS/rumomail-mcp`).
pub fn client_snippets(url: &str, token: &str, bridge_path: &str) -> Vec<Snippet> {
    let auth = format!("Bearer {token}");
    let http_server = json!({
        "type": "http",
        "url": url,
        "headers": { "Authorization": auth },
    });
    let stdio_server = json!({
        "command": bridge_path,
        "args": [],
        "env": { MCP_ENV_URL: url, MCP_ENV_TOKEN: token },
    });
    vec![
        Snippet {
            id: "claude-code-http",
            title: "Claude Code (HTTP)",
            hint: "Run in a terminal.",
            language: "shell",
            text: format!(
                "claude mcp add --transport http rumomail {} --header {}",
                shell_quote(url),
                shell_quote(&format!("Authorization: {auth}"))
            ),
        },
        Snippet {
            id: "claude-code-stdio",
            title: "Claude Code (stdio bridge)",
            hint: "Run in a terminal.",
            language: "shell",
            text: format!(
                "claude mcp add rumomail --env {}={} --env {}={} -- {}",
                MCP_ENV_URL,
                shell_quote(url),
                MCP_ENV_TOKEN,
                shell_quote(token),
                shell_quote(bridge_path)
            ),
        },
        Snippet {
            id: "codex-stdio",
            title: "Codex (stdio bridge)",
            hint: "Run in a terminal. Codex stores it in ~/.codex/config.toml.",
            language: "shell",
            text: format!(
                "codex mcp add rumomail --env {}={} --env {}={} -- {}",
                MCP_ENV_URL,
                shell_quote(url),
                MCP_ENV_TOKEN,
                shell_quote(token),
                shell_quote(bridge_path)
            ),
        },
        Snippet {
            id: "codex-http",
            title: "Codex (HTTP)",
            hint: "Codex reads the token from the environment variable each time it starts, so the export belongs in your shell profile.",
            language: "shell",
            text: format!(
                "export {}={}\ncodex mcp add rumomail --url {} --bearer-token-env-var {}",
                MCP_ENV_TOKEN,
                shell_quote(token),
                shell_quote(url),
                MCP_ENV_TOKEN,
            ),
        },
        Snippet {
            id: "mcp-json-http",
            title: "Generic client (HTTP, mcpServers JSON)",
            hint: "For clients that read an \"mcpServers\" object (.mcp.json, Claude Desktop, Cursor and others).",
            language: "json",
            text: pretty(&json!({ "mcpServers": { "rumomail": http_server } })),
        },
        Snippet {
            id: "mcp-json-stdio",
            title: "Generic client (stdio bridge, mcpServers JSON)",
            hint: "For clients that only start local commands.",
            language: "json",
            text: pretty(&json!({ "mcpServers": { "rumomail": stdio_server } })),
        },
        Snippet {
            id: "roder",
            title: "Roder",
            hint: "Add to ~/.roder/config.toml (stdio bridge).",
            language: "toml",
            text: format!(
                "[mcp_servers.rumomail]\ncommand = {}\nargs = []\n\n[mcp_servers.rumomail.env]\n{} = {}\n{} = {}\n",
                toml_string(bridge_path),
                MCP_ENV_URL,
                toml_string(url),
                MCP_ENV_TOKEN,
                toml_string(token),
            ),
        },
        Snippet {
            id: "curl",
            title: "Test with curl",
            hint: "Should print the server's name and protocol version.",
            language: "shell",
            text: format!(
                "curl -sS {} \\\n  -H {} \\\n  -H 'Content-Type: application/json' \\\n  -H 'Accept: application/json, text/event-stream' \\\n  -d '{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":\"{}\",\"capabilities\":{{}},\"clientInfo\":{{\"name\":\"curl\",\"version\":\"1\"}}}}}}'",
                shell_quote(url),
                shell_quote(&format!("Authorization: {auth}")),
                crate::protocol::LATEST_VERSION,
            ),
        },
    ]
}

fn toml_string(text: &str) -> String {
    // A JSON string is a valid TOML basic string for the characters that
    // can occur in paths, URLs and tokens.
    serde_json::Value::String(text.to_owned()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_carry_the_endpoint_and_token() {
        let url = "http://127.0.0.1:47800/mcp";
        let token = "rumomail_mcp_abc";
        let bridge = "/Applications/RumoMail.app/Contents/MacOS/rumomail-mcp";
        let all = client_snippets(url, token, bridge);
        assert_eq!(all.len(), 8);
        let mut ids: Vec<&str> = all.iter().map(|s| s.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 8, "ids are unique");
        for s in &all {
            assert!(s.text.contains(url), "{}", s.id);
            assert!(s.text.contains(token), "{}", s.id);
        }
        let http = all.iter().find(|s| s.id == "mcp-json-http").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&http.text).unwrap();
        assert_eq!(parsed["mcpServers"]["rumomail"]["url"], url);
        assert_eq!(
            parsed["mcpServers"]["rumomail"]["headers"]["Authorization"],
            "Bearer rumomail_mcp_abc"
        );
        let stdio = all.iter().find(|s| s.id == "mcp-json-stdio").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&stdio.text).unwrap();
        assert_eq!(parsed["mcpServers"]["rumomail"]["command"], bridge);
        assert_eq!(
            parsed["mcpServers"]["rumomail"]["env"]["RUMOMAIL_MCP_TOKEN"],
            token
        );
        let codex = all.iter().find(|s| s.id == "codex-stdio").unwrap();
        assert_eq!(
            codex.text,
            "codex mcp add rumomail --env RUMOMAIL_MCP_URL='http://127.0.0.1:47800/mcp' \
             --env RUMOMAIL_MCP_TOKEN='rumomail_mcp_abc' \
             -- '/Applications/RumoMail.app/Contents/MacOS/rumomail-mcp'"
        );
        let codex = all.iter().find(|s| s.id == "codex-http").unwrap();
        assert_eq!(
            codex.text,
            "export RUMOMAIL_MCP_TOKEN='rumomail_mcp_abc'\n\
             codex mcp add rumomail --url 'http://127.0.0.1:47800/mcp' \
             --bearer-token-env-var RUMOMAIL_MCP_TOKEN"
        );
        let roder = all.iter().find(|s| s.id == "roder").unwrap();
        assert!(
            roder
                .text
                .starts_with("[mcp_servers.rumomail]\ncommand = \"/Applications/")
        );
    }

    #[test]
    fn shell_quoting_survives_awkward_paths() {
        let all = client_snippets(
            "http://127.0.0.1:1/mcp",
            "t",
            "/Users/o'neil/My Apps/rumomail-mcp",
        );
        let cc = all.iter().find(|s| s.id == "claude-code-stdio").unwrap();
        assert!(
            cc.text
                .ends_with("-- '/Users/o'\\''neil/My Apps/rumomail-mcp'")
        );
    }
}
