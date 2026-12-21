//! The stdio ↔ Streamable HTTP proxy behind the `rumomail-mcp` binary.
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
//!   replays the client's `initialize` once and retries the request. Calls
//!   in flight at that moment share one new session: re-initialising is
//!   serialised, and a worker that finds the session already replaced just
//!   retries. A re-initialisation that fails (the app went away again, MCP
//!   was switched off) is attempted again by the next message, so the
//!   bridge recovers whenever the app does.
//! * A request that cannot be delivered is answered with a JSON-RPC error
//!   that says why (app not running, MCP switched off, token rejected). The
//!   bridge keeps running: MCP clients often start it before the app, and
//!   an `initialize` sent later (or again) is tried afresh.
//! * Input lines are bounded ([`MAX_LINE_BYTES`]); the app would refuse a
//!   larger request anyway.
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

/// Longest accepted input line. The app's endpoint refuses bodies over
/// 2 MiB; anything longer is answered here without being buffered whole.
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// JSON-RPC error code for "could not reach RumoMail".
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
    /// Held while a session is being (re-)established, so concurrent
    /// requests that all met a dead session create one new session, not one
    /// each.
    establishing: Mutex<()>,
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
        401 => "RumoMail rejected the access token. Copy the current token from RumoMail > Settings > MCP into RUMOMAIL_MCP_TOKEN.".into(),
        403 => "RumoMail refused the connection (request origin not allowed).".into(),
        503 => "RumoMail's MCP server is switched off. Enable it in RumoMail > Settings > MCP.".into(),
        _ => {
            // Prefer the server's own JSON-RPC error text when there is one.
            serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("RumoMail's MCP server answered HTTP {status}."))
        }
    }
}

fn explain_transport(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Timeout(_) => "Timed out waiting for RumoMail.".into(),
        ureq::Error::ConnectionFailed | ureq::Error::Io(_) => {
            "Could not connect to RumoMail. Is the app running with its MCP server enabled (Settings > MCP)?".into()
        }
        _ => "Could not reach RumoMail's MCP server.".into(),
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
        self.post_as(message, with_session).0
    }

    /// Like [`Bridge::post`], also returning the session id the request was
    /// sent under.
    fn post_as(&self, message: &Value, with_session: bool) -> (Delivery, Option<String>) {
        let mut used = None;
        let delivery = self.post_inner(message, with_session, &mut used);
        (delivery, used)
    }

    fn post_inner(
        &self,
        message: &Value,
        with_session: bool,
        used: &mut Option<String>,
    ) -> Delivery {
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
                *used = Some(id.clone());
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
                        Err(_) => Delivery::Failed("RumoMail sent an unreadable answer.".into()),
                    }
                }
            }
            404 if used.is_some() => Delivery::SessionExpired,
            other => Delivery::Failed(explain_status(other, &text)),
        }
    }

    /// Make sure there is a session other than `stale` (the id a request
    /// just failed under, or `None` when there was none), replaying the
    /// client's `initialize` if nobody else has done so meanwhile. On
    /// failure returns the reason and leaves no session, so the next
    /// message tries again.
    fn reestablish(&self, stale: Option<&str>) -> Result<(), String> {
        let _one_at_a_time = self.establishing.lock();
        let init = {
            let mut session = self.session.lock();
            if session.id.is_some() && session.id.as_deref() != stale {
                // Another worker got here first.
                return Ok(());
            }
            let Some(init) = session.initialize.clone() else {
                return Err(
                    "RumoMail has no session for this client (send initialize first).".into(),
                );
            };
            session.id = None;
            session.version = None;
            init
        };
        match self.post(&init, false) {
            Delivery::Messages(messages) => {
                let result = messages.iter().find_map(|m| m.get("result"));
                if result.is_none() || self.session.lock().id.is_none() {
                    return Err(messages
                        .iter()
                        .find_map(|m| m["error"]["message"].as_str())
                        .map_or_else(
                            || "RumoMail did not start a new session.".to_owned(),
                            str::to_owned,
                        ));
                }
                self.session.lock().version = result
                    .and_then(|r| r["protocolVersion"].as_str())
                    .map(str::to_owned);
                let _ = self.post(
                    &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                    true,
                );
                Ok(())
            }
            Delivery::Failed(reason) => Err(reason),
            Delivery::SessionExpired => Err("RumoMail did not start a new session.".into()),
        }
    }

    fn deliver(&self, message: &Value) -> Delivery {
        // The client initialised once but there is no session now (an
        // earlier attempt to re-establish it failed): try again before
        // anything else, instead of sending a request the app can only
        // refuse.
        let orphaned = {
            let session = self.session.lock();
            session.id.is_none() && session.initialize.is_some()
        };
        if orphaned && let Err(reason) = self.reestablish(None) {
            return Delivery::Failed(reason);
        }
        // Bounded: a session that keeps vanishing is reported, not chased.
        for _ in 0..3 {
            let (delivery, used) = self.post_as(message, true);
            // Another worker began replacing the session between the check
            // above and the moment this request read it, so it left without
            // a session id and the app could only refuse it. Wait for that
            // worker (or take over from it) and send the request again.
            let raced = used.is_none()
                && matches!(delivery, Delivery::Failed(_))
                && self.session.lock().initialize.is_some();
            let delivery = if raced {
                Delivery::SessionExpired
            } else {
                delivery
            };
            match delivery {
                Delivery::SessionExpired => {
                    if let Err(reason) = self.reestablish(used.as_deref()) {
                        return Delivery::Failed(format!(
                            "RumoMail was restarted and the session could not be re-established: {reason}"
                        ));
                    }
                }
                other => return other,
            }
        }
        Delivery::Failed("RumoMail's MCP session keeps expiring.".into())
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
                eprintln!("rumomail-mcp: {reason}");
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

enum Line {
    /// `buffer` holds the next line (without its terminator).
    Text,
    /// The line exceeded [`MAX_LINE_BYTES`] and was skipped.
    TooLong,
    End,
}

/// Read one line into `buffer` without ever holding more than
/// [`MAX_LINE_BYTES`] of it.
fn read_line<R: BufRead>(input: &mut R, buffer: &mut Vec<u8>) -> Line {
    buffer.clear();
    let mut too_long = false;
    loop {
        let chunk = match input.fill_buf() {
            Ok(chunk) => chunk,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Line::End,
        };
        if chunk.is_empty() {
            // End of input; a last line without a newline still counts.
            return match (too_long, buffer.is_empty()) {
                (true, _) => Line::TooLong,
                (false, true) => Line::End,
                (false, false) => Line::Text,
            };
        }
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(at) => (at, true),
            None => (chunk.len(), false),
        };
        if !too_long {
            if buffer.len() + take > MAX_LINE_BYTES {
                too_long = true;
                buffer.clear();
            } else {
                buffer.extend_from_slice(&chunk[..take]);
            }
        }
        input.consume(take + usize::from(done));
        if done {
            return if too_long { Line::TooLong } else { Line::Text };
        }
    }
}

/// Run the bridge until `input` ends. Returns the process exit code: 0
/// after a clean end of input, 1 if the last `initialize` could not be
/// delivered (the app was not running, MCP was off, the token was
/// refused).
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
        establishing: Mutex::new(()),
        out: Mutex::new(output),
    });
    let slots = Arc::new((parking_lot::Mutex::new(0usize), parking_lot::Condvar::new()));
    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut exit = 0u8;

    let mut input = input;
    let mut buffer = Vec::new();
    loop {
        let line = match read_line(&mut input, &mut buffer) {
            Line::End => break,
            Line::TooLong => {
                bridge.write(&json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": -32600,
                        "message": format!("message too large (over {MAX_LINE_BYTES} bytes)"),
                    },
                }));
                continue;
            }
            Line::Text => String::from_utf8_lossy(&buffer),
        };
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
                        exit = 0;
                    }
                    for m in &messages {
                        bridge.write(m);
                    }
                }
                Delivery::SessionExpired => unreachable!("initialize carries no session"),
                Delivery::Failed(reason) => {
                    // Tell the client why. Keep running: a client that
                    // tries again once the app is up gets a session then.
                    // The exit code reports it if this is where it ends.
                    eprintln!("rumomail-mcp: {reason}");
                    bridge.write(&json!({
                        "jsonrpc": "2.0",
                        "id": message.get("id"),
                        "error": { "code": BRIDGE_ERROR, "message": reason },
                    }));
                    // Nothing to replay: the client never got a session.
                    bridge.session.lock().initialize = None;
                    exit = 1;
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
    fn lines_are_read_one_at_a_time_and_bounded() {
        let mut text = b"one\n\r\ntwo\r\n".to_vec();
        text.extend(std::iter::repeat_n(b'x', MAX_LINE_BYTES + 10));
        text.extend_from_slice(b"\nthree");
        // A small buffer, so lines span several reads.
        let mut input = std::io::BufReader::with_capacity(7, &text[..]);
        let mut buffer = Vec::new();
        let mut seen = Vec::new();
        loop {
            match read_line(&mut input, &mut buffer) {
                Line::End => break,
                Line::TooLong => seen.push("<too long>".to_owned()),
                Line::Text => seen.push(String::from_utf8_lossy(&buffer).trim().to_owned()),
            }
        }
        assert_eq!(seen, ["one", "", "two", "<too long>", "three"]);
        assert!(buffer.len() <= MAX_LINE_BYTES);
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
        assert!(explain_status(401, "").contains("RUMOMAIL_MCP_TOKEN"));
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
