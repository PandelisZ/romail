//! JSON-RPC 2.0 framing and the MCP protocol constants the server speaks.
//!
//! Written against the MCP specification revision **2025-11-25** (lifecycle,
//! Streamable HTTP transport, tools, resources). The two previous revisions
//! that share the same Streamable HTTP transport are accepted as well; a
//! client asking for anything else is answered with the latest revision we
//! support, as the lifecycle section prescribes.

use serde_json::{Value, json};

/// Revisions this server can speak, newest first.
pub const SUPPORTED_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

/// The revision offered to clients that ask for one we do not know.
pub const LATEST_VERSION: &str = SUPPORTED_VERSIONS[0];

/// Assumed when a request carries no `MCP-Protocol-Version` header and the
/// session does not tell us either (transport section, "Protocol Version
/// Header").
pub const FALLBACK_VERSION: &str = "2025-03-26";

/// The version to answer `initialize` with.
pub fn negotiate(requested: &str) -> &'static str {
    SUPPORTED_VERSIONS
        .iter()
        .copied()
        .find(|v| *v == requested)
        .unwrap_or(LATEST_VERSION)
}

/// Whether a `MCP-Protocol-Version` header value is one we accept.
pub fn version_supported(version: &str) -> bool {
    SUPPORTED_VERSIONS.contains(&version)
}

/// JSON-RPC error codes used by the server.
pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    /// MCP: `resources/read` for a resource that does not exist.
    pub const RESOURCE_NOT_FOUND: i64 = -32002;
}

/// A protocol-level failure (as opposed to a tool result with `isError`).
#[derive(Clone, Debug, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(codes::INVALID_PARAMS, message)
    }
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(codes::INVALID_REQUEST, message)
    }
}

/// One message received from the client.
#[derive(Clone, Debug, PartialEq)]
pub enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
    },
    /// A response to a request of ours. We never send requests, so these are
    /// acknowledged and dropped.
    Response,
}

/// Classify a decoded JSON body. JSON-RPC batches (arrays) were removed from
/// MCP in 2025-06-18 and are rejected.
pub fn classify(value: Value) -> Result<Incoming, RpcError> {
    let Value::Object(mut obj) = value else {
        return Err(RpcError::invalid_request(
            "expected a single JSON-RPC message object (batches are not supported)",
        ));
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(RpcError::invalid_request("\"jsonrpc\" must be \"2.0\""));
    }
    let id = obj.remove("id");
    let method = match obj.remove("method") {
        Some(Value::String(m)) => Some(m),
        Some(_) => return Err(RpcError::invalid_request("\"method\" must be a string")),
        None => None,
    };
    match (method, id) {
        (Some(method), Some(id)) => {
            // MCP: ids are strings or integers and never null.
            if !(id.is_string() || id.is_i64() || id.is_u64()) {
                return Err(RpcError::invalid_request(
                    "\"id\" must be a string or an integer",
                ));
            }
            let params = match obj.remove("params") {
                None | Some(Value::Null) => Value::Object(Default::default()),
                Some(p @ Value::Object(_)) => p,
                Some(_) => return Err(RpcError::invalid_params("\"params\" must be an object")),
            };
            Ok(Incoming::Request { id, method, params })
        }
        (Some(method), None) => Ok(Incoming::Notification { method }),
        (None, Some(_)) if obj.contains_key("result") || obj.contains_key("error") => {
            Ok(Incoming::Response)
        }
        _ => Err(RpcError::invalid_request("not a JSON-RPC message")),
    }
}

pub fn result_message(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn error_message(id: Option<&Value>, error: &RpcError) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.cloned().unwrap_or(Value::Null),
        "error": { "code": error.code, "message": error.message },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation() {
        assert_eq!(negotiate("2025-06-18"), "2025-06-18");
        assert_eq!(negotiate("2025-11-25"), "2025-11-25");
        // Unknown (older or newer) revisions get our latest.
        assert_eq!(negotiate("2024-11-05"), LATEST_VERSION);
        assert_eq!(negotiate("2099-01-01"), LATEST_VERSION);
        assert!(version_supported(FALLBACK_VERSION));
        assert!(!version_supported("2024-11-05"));
    }

    #[test]
    fn classifies_messages() {
        let req = classify(json!({"jsonrpc":"2.0","id":1,"method":"ping"})).unwrap();
        assert_eq!(
            req,
            Incoming::Request {
                id: json!(1),
                method: "ping".into(),
                params: json!({})
            }
        );
        assert_eq!(
            classify(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).unwrap(),
            Incoming::Notification {
                method: "notifications/initialized".into()
            }
        );
        assert_eq!(
            classify(json!({"jsonrpc":"2.0","id":"a","result":{}})).unwrap(),
            Incoming::Response
        );
    }

    #[test]
    fn rejects_malformed_messages() {
        for bad in [
            json!([{"jsonrpc":"2.0","id":1,"method":"ping"}]),
            json!({"id":1,"method":"ping"}),
            json!({"jsonrpc":"1.0","id":1,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":null,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":1.5,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":1,"method":7}),
            json!({"jsonrpc":"2.0","id":1}),
            json!({"jsonrpc":"2.0"}),
            json!("ping"),
        ] {
            let err = classify(bad.clone()).unwrap_err();
            assert_eq!(err.code, codes::INVALID_REQUEST, "{bad}");
        }
        let err = classify(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":[1]}))
            .unwrap_err();
        assert_eq!(err.code, codes::INVALID_PARAMS);
    }

    #[test]
    fn error_shape() {
        let e = error_message(None, &RpcError::new(codes::PARSE_ERROR, "bad json"));
        assert_eq!(e["id"], Value::Null);
        assert_eq!(e["error"]["code"], -32700);
        let r = result_message(&json!("x"), json!({}));
        assert_eq!(r["id"], "x");
    }
}
