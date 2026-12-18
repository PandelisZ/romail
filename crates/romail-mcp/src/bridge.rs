//! The stdio ↔ Streamable HTTP proxy behind the `romail-mcp` binary.
//!
//! MCP's stdio transport is newline-delimited JSON-RPC on stdin/stdout. The
//! bridge forwards every message to the running app's loopback endpoint with
//! the bearer token and writes the answers back. It contains no mail logic
//! and holds no state besides the HTTP session id.
//!
//! * `initialize` and notifications are forwarded in order; other requests
//!   each get a worker thread, so a tool call that waits for the user's
//!   confirmation does not hold up pings or other calls.
//! * If the app was restarted (HTTP 404 for our session id) the bridge
//!   replays the client's `initialize` once and retries the request.
//! * A request that cannot be delivered is answered with a JSON-RPC error
//!   that says why (app not running, MCP switched off, token rejected).
//! * Only loopback `http://` endpoints are accepted and proxies are never
//!   used: the token must not leave the machine.

use parking_lot::Mutex;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::sync::Arc;
use std::time::Duration;

/// Requests in flight at once; further ones wait their turn.
const MAX_WORKERS: usize = 16;
/// Longer than any confirmation wait the app allows by default.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

/// JSON-RPC error code for "could not reach Romail".
const BRIDGE_ERROR: i64 = -32000;

#[derive(Clone, Debug)]
pub struct BridgeConfig {
    pub url: String,
    pub token: String,
}

/// Check that `url` is `http://<loopback>[:port]/…`.
pub fn validate_endpoint(url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|_| "it is not a valid URL".to_owned())?;
    if parsed.scheme() != "http" {
        return Err("only http:// on the loopback interface is supported".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("credentials in the URL are not supported".into());
    }
    let loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if !loopback {
        return Err(
            "the endpoint must be on this machine (127.0.0.1 / localhost): the token is never sent elsewhere"
                .into(),
        );
    }
    Ok(())
}

#[derive(Default)]
struct SessionState {
    id: Option<String>,
    version: Option<String>,
    /// The client's `initialize` request, kept for re-initialising after the
    /// app restarted.
    initialize: Option<Value>,
}

struct Bridge<W: Write + Send> {
    agent: ureq::Agent,
    config: BridgeConfig,
    session: Mutex<SessionState>,
    out: Mutex<W>,
}

enum Delivery {
    /// Messages to hand to the client (possibly none).
    Messages(Vec<Value>),
    /// The session is gone (HTTP 404).
    SessionExpired,
    /// Could not deliver; user-presentable reason.
    Failed(String),
}

fn explain_status(status: u16, body: &str) -> String {
    match status {
        401 => "Romail rejected the access token. Copy the current token from Romail > Settings > MCP into ROMAIL_MCP_TOKEN.".into(),
        403 => "Romail refused the connection (request origin not allowed).".into(),
        503 => "Romail's MCP server is switched off. Enable it in Romail > Settings > MCP.".into(),
        _ => {
            // Prefer the server's own JSON-RPC error text when there is one.
            serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("Romail's MCP server answered HTTP {status}."))
        }
    }
}

fn explain_transport(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Timeout(_) => "Timed out waiting for Romail.".into(),
        ureq::Error::ConnectionFailed | ureq::Error::Io(_) => {
            "Could not connect to Romail. Is the app running with its MCP server enabled (Settings > MCP)?".into()
        }
        _ => "Could not reach Romail's MCP server.".into(),
    }
}

/// Messages carried by an SSE body (`data:` lines of each event).
fn sse_messages(body: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut data = String::new();
    let mut flush = |data: &mut String| {
        if !data.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                out.push(v);
            }
            data.clear();
        }
    };
    for line in body.lines() {
        if line.is_empty() {
            flush(&mut data);
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    flush(&mut data);
    out
}

impl<W: Write + Send> Bridge<W> {
    fn write(&self, message: &Value) {
        // serde_json never emits raw newlines, so one message is one line.
        let Ok(line) = serde_json::to_string(message) else {
            return;
        };
        let mut out = self.out.lock();
        let _ = out.write_all(line.as_bytes());
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }

    fn post(&self, message: &Value, with_session: bool) -> Delivery {
        let body = match serde_json::to_string(message) {
            Ok(b) => b,
            Err(_) => return Delivery::Failed("could not encode the message".into()),
        };
        let mut request = self
            .agent
            .post(&self.config.url)
            .header("Authorization", format!("Bearer {}", self.config.token))
            .header("Content-Type", "application/json")
            .header("Connection", "close")
            .header("Accept", "application/json, text/event-stream");
        if with_session {
            let session = self.session.lock();
            if let Some(id) = &session.id {
                request = request.header("Mcp-Session-Id", id.as_str());
            }
            if let Some(version) = &session.version {
                request = request.header("MCP-Protocol-Version", version.as_str());
            }
        }
        let mut response = match request.send(body) {
            Ok(r) => r,
            Err(e) => return Delivery::Failed(explain_transport(&e)),
        };
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let content_type = header("content-type").unwrap_or_default();
        let session_id = header("mcp-session-id");
        let text = response.body_mut().read_to_string().unwrap_or_default();
        match status {
            202 => Delivery::Messages(Vec::new()),
            200 => {
                if let Some(id) = session_id {
                    self.session.lock().id = Some(id);
                }
                if content_type.starts_with("text/event-stream") {
                    Delivery::Messages(sse_messages(&text))
                } else {
                    match serde_json::from_str::<Value>(&text) {
                        Ok(v) => Delivery::Messages(vec![v]),
                        Err(_) => Delivery::Failed("Romail sent an unreadable answer.".into()),
                    }
                }
            }
            404 if with_session && self.session.lock().id.is_some() => Delivery::SessionExpired,
            other => Delivery::Failed(explain_status(other, &text)),
        }
    }

    /// Start a fresh session by replaying the client's `initialize`.
    fn reinitialize(&self) -> bool {
        let Some(init) = self.session.lock().initialize.clone() else {
            return false;
        };
        {
            let mut session = self.session.lock();
            session.id = None;
            session.version = None;
        }
        match self.post(&init, false) {
            Delivery::Messages(messages) => {
                let Some(result) = messages.iter().find_map(|m| m.get("result")) else {
                    return false;
                };
                self.session.lock().version = result["protocolVersion"].as_str().map(str::to_owned);
                let _ = self.post(
                    &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                    true,
                );
                true
            }
            _ => false,
        }
    }

    fn deliver(&self, message: &Value) -> Delivery {
        match self.post(message, true) {
            Delivery::SessionExpired => {
                if self.reinitialize() {
                    match self.post(message, true) {
                        Delivery::SessionExpired => {
                            Delivery::Failed("Romail's MCP session expired.".into())
                        }
                        other => other,
                    }
                } else {
                    Delivery::Failed(
                        "Romail was restarted and the session could not be re-established.".into(),
                    )
                }
            }
            other => other,
        }
    }

    /// Forward one client message and write whatever comes back. Returns
    /// false if the message was a request that could not be delivered.
    fn forward(&self, message: &Value) -> bool {
        let id = message.get("id").filter(|id| !id.is_null());
        let is_request = id.is_some() && message.get("method").is_some();
        match self.deliver(message) {
            Delivery::Messages(messages) => {
                for m in &messages {
                    self.write(m);
                }
                true
            }
            Delivery::SessionExpired => unreachable!("deliver resolves expiry"),
            Delivery::Failed(reason) => {
                eprintln!("romail-mcp: {reason}");
                if is_request {
                    self.write(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": BRIDGE_ERROR, "message": reason },
                    }));
                }
                !is_request
            }
        }
    }

    fn end_session(&self) {
        let Some(id) = self.session.lock().id.take() else {
            return;
        };
        let _ = self
            .agent
            .delete(&self.config.url)
            .header("Authorization", format!("Bearer {}", self.config.token))
            .header("Mcp-Session-Id", id)
            .call();
    }
}

/// Run the bridge until `input` ends. Returns the process exit code: 0
/// after a clean end of input, 1 if the app could not be reached for
/// `initialize`.
pub fn run<R: BufRead, W: Write + Send + 'static>(config: BridgeConfig, input: R, output: W) -> u8 {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .timeout_connect(Some(Duration::from_secs(5)))
        // Loopback only: never route the token through a proxy.
        .proxy(None)
        .max_redirects(0)
        .build()
        .into();
    let bridge = Arc::new(Bridge {
        agent,
        config,
        session: Mutex::new(SessionState::default()),
        out: Mutex::new(output),
    });
    let slots = Arc::new((parking_lot::Mutex::new(0usize), parking_lot::Condvar::new()));
    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut exit = 0u8;

    for line in input.lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                bridge.write(&json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": "parse error" },
                }));
                continue;
            }
        };
        let method = message.get("method").and_then(Value::as_str);
        let has_id = message.get("id").is_some_and(|id| !id.is_null());
        if method == Some("initialize") {
            {
                let mut session = bridge.session.lock();
                *session = SessionState {
                    initialize: Some(message.clone()),
                    ..SessionState::default()
                };
            }
            match bridge.post(&message, false) {
                Delivery::Messages(messages) => {
                    if let Some(result) = messages.iter().find_map(|m| m.get("result")) {
                        bridge.session.lock().version =
                            result["protocolVersion"].as_str().map(str::to_owned);
                    }
                    for m in &messages {
                        bridge.write(m);
                    }
                }
                Delivery::SessionExpired => unreachable!("initialize carries no session"),
                Delivery::Failed(reason) => {
                    // Tell the client why, then give up: nothing can work
                    // without the app.
                    eprintln!("romail-mcp: {reason}");
                    bridge.write(&json!({
                        "jsonrpc": "2.0",
                        "id": message.get("id"),
                        "error": { "code": BRIDGE_ERROR, "message": reason },
                    }));
                    exit = 1;
                    break;
                }
            }
        } else if method.is_some() && has_id {
            // A request: its own thread, bounded.
            {
                let (count, freed) = &*slots;
                let mut count = count.lock();
                while *count >= MAX_WORKERS {
                    freed.wait(&mut count);
                }
                *count += 1;
            }
            let bridge = bridge.clone();
            let slots = slots.clone();
            workers.retain(|w| !w.is_finished());
            workers.push(std::thread::spawn(move || {
                bridge.forward(&message);
                let (count, freed) = &*slots;
                *count.lock() -= 1;
                freed.notify_one();
            }));
        } else {
            // Notifications and responses: in order, on this thread.
            bridge.forward(&message);
        }
    }

    for worker in workers {
        let _ = worker.join();
    }
    bridge.end_session();
    exit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_http_endpoints() {
        for ok in [
            "http://127.0.0.1:47800/mcp",
            "http://localhost:47800/mcp",
            "http://[::1]:47800/mcp",
            "http://127.0.0.1/mcp",
        ] {
            assert_eq!(validate_endpoint(ok), Ok(()), "{ok}");
        }
        for bad in [
            "https://127.0.0.1:47800/mcp",
            "http://example.com/mcp",
            "http://192.168.1.2:47800/mcp",
            "http://localhost.evil.example/mcp",
            "http://user:pw@127.0.0.1:47800/mcp",
            "http://127.0.0.1@evil.example/mcp",
            "file:///etc/passwd",
            "not a url",
            "",
        ] {
            assert!(validate_endpoint(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sse_bodies_are_split_into_messages() {
        let body = "id: 1\ndata: \n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"method\":\"x\"}\n\n";
        let messages = sse_messages(body);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["id"], 1);
        assert_eq!(messages[1]["method"], "x");
    }

    #[test]
    fn status_explanations_point_at_the_fix() {
        assert!(explain_status(401, "").contains("ROMAIL_MCP_TOKEN"));
        assert!(explain_status(503, "").contains("Settings > MCP"));
        assert_eq!(
            explain_status(
                400,
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"bad"}}"#
            ),
            "bad"
        );
        assert!(explain_status(500, "oops").contains("500"));
    }
}
