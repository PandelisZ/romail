//! Parsing the JSONL event stream of `roder exec --json`.
//!
//! The shapes below were recorded from Roder 0.7.6 (see `RODER.md` and
//! `tests/fixtures/*.jsonl`). One JSON object per line:
//!
//! ```text
//! {"type":"thread.started","thread_id":"..."}
//! {"type":"turn.started","turn_id":"..."}
//! {"type":"item.started","item":{"id":"..","type":"agentMessage","text":"","status":"inProgress","phase":"final_answer"}}
//! {"type":"item.updated","item":{"id":"..","type":"agentMessage","delta":"pong","phase":"final_answer"}}
//! {"type":"item.completed","item":{"id":"..","type":"agentMessage","text":"pong","phase":"final_answer"}}
//! {"type":"item.started","item":{"id":"call_..","type":"toolExecution","tool_name":"shell","payload":{..}}}
//! {"type":"turn.completed","usage":{..}}
//! {"type":"turn.failed","error":"{\"message\":\"...\"}","usage":{..}}
//! ```
//!
//! The parser is deliberately forgiving about things it does not know
//! (unknown event types and item types are ignored) and deliberately strict
//! about one thing: anything that looks like tool activity is surfaced as
//! [`RoderEvent::ToolActivity`], which the engine treats as a security
//! violation.

use serde_json::Value;

/// Which part of the answer an assistant message belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The answer proper (`"final_answer"`, or no phase at all: the mock
    /// provider and older versions omit it).
    Final,
    /// Progress chatter before a tool call (`"commentary"`) or any other
    /// non-answer phase. Never shown to the user.
    Other,
}

/// One meaningful event of the stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoderEvent {
    /// Roder accepted the prompt (`thread.started` / `turn.started`).
    Started,
    /// More assistant text.
    Delta { phase: Phase, text: String },
    /// An assistant message finished; `text` is the whole message.
    Message { phase: Phase, text: String },
    /// The model tried to use a tool. `name` is the tool name if known.
    ToolActivity { name: String },
    /// The turn finished normally.
    TurnCompleted { usage: Usage },
    /// The turn failed; `message` is Roder's error text.
    TurnFailed { message: String },
    /// Valid JSON that carries nothing we need.
    Ignored,
}

/// Tokens one run used, as Roder counts them (Roder's own prompt included).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    /// The part of `input_tokens` the provider had cached.
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

fn parse_usage(usage: &Value) -> Usage {
    let count = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input_tokens: count("input_tokens"),
        cached_input_tokens: count("cached_input_tokens"),
        output_tokens: count("output_tokens"),
    }
}

/// Why a line could not be used.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    #[error("not a JSON object")]
    NotJson,
    #[error("event without a type")]
    MissingType,
}

/// Parse one line of `roder exec --json` output.
pub fn parse_line(line: &str) -> Result<RoderEvent, ProtocolError> {
    let line = line.trim();
    let value: Value = serde_json::from_str(line).map_err(|_| ProtocolError::NotJson)?;
    let obj = value.as_object().ok_or(ProtocolError::NotJson)?;
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or(ProtocolError::MissingType)?;

    Ok(match kind {
        "thread.started" | "turn.started" => RoderEvent::Started,
        "turn.completed" => RoderEvent::TurnCompleted {
            usage: obj.get("usage").map(parse_usage).unwrap_or_default(),
        },
        "turn.failed" | "error" => RoderEvent::TurnFailed {
            message: error_message(obj.get("error").or_else(|| obj.get("message"))),
        },
        "item.started" | "item.updated" | "item.completed" => match obj.get("item") {
            Some(item) => parse_item(kind, item),
            None => RoderEvent::Ignored,
        },
        // Approval prompts and the like: nothing may be approved, and the
        // fact that one was requested means a tool call is pending.
        other if looks_like_tool(other) => RoderEvent::ToolActivity {
            name: other.to_string(),
        },
        _ => RoderEvent::Ignored,
    })
}

fn parse_item(kind: &str, item: &Value) -> RoderEvent {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
    match item_type {
        "agentMessage" => {
            let phase = match item.get("phase").and_then(Value::as_str) {
                None | Some("final_answer") => Phase::Final,
                Some(_) => Phase::Other,
            };
            match kind {
                "item.updated" => match item.get("delta").and_then(Value::as_str) {
                    Some(text) if !text.is_empty() => RoderEvent::Delta {
                        phase,
                        text: text.to_string(),
                    },
                    _ => RoderEvent::Ignored,
                },
                "item.completed" => RoderEvent::Message {
                    phase,
                    text: item
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                },
                _ => RoderEvent::Ignored,
            }
        }
        // Echo of our own prompt, provider metadata, model reasoning.
        "userMessage" | "raw" | "reasoning" | "agentReasoning" => RoderEvent::Ignored,
        other => {
            let tool_name = item.get("tool_name").and_then(Value::as_str);
            if tool_name.is_some() || item.get("tool_call_id").is_some() || looks_like_tool(other) {
                RoderEvent::ToolActivity {
                    name: tool_name.unwrap_or(other).to_string(),
                }
            } else {
                RoderEvent::Ignored
            }
        }
    }
}

/// Item/event type names that mean "the agent is acting", across the
/// spellings Roder uses (`toolExecution`, `commandExecution`, `fileChange`,
/// `mcpToolCall`, `webSearch`, `approval.requested`, ...).
fn looks_like_tool(kind: &str) -> bool {
    let k = kind.to_ascii_lowercase();
    [
        "tool",
        "command",
        "exec",
        "patch",
        "filechange",
        "file_change",
        "mcp",
        "websearch",
        "web_search",
        "approval",
        "subagent",
        "shell",
    ]
    .iter()
    .any(|needle| k.contains(needle))
}

/// Roder reports errors as a JSON string that itself contains JSON
/// (`"{\"message\":\"...\"}"`), as an object, or as plain text.
fn error_message(error: Option<&Value>) -> String {
    fn from_value(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => {
                let s = s.trim();
                if let Ok(inner) = serde_json::from_str::<Value>(s)
                    && inner.is_object()
                {
                    return from_value(&inner);
                }
                (!s.is_empty()).then(|| s.to_string())
            }
            Value::Object(o) => o
                .get("message")
                .or_else(|| o.get("error"))
                .and_then(from_value),
            _ => None,
        }
    }
    error
        .and_then(from_value)
        .unwrap_or_else(|| "Roder reported an error without a message".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lifecycle_and_text() {
        assert_eq!(
            parse_line(r#"{"type":"thread.started","thread_id":"t"}"#),
            Ok(RoderEvent::Started)
        );
        assert_eq!(
            parse_line(r#"{"type":"turn.started","turn_id":"t"}"#),
            Ok(RoderEvent::Started)
        );
        assert_eq!(
            parse_line(
                r#"{"type":"item.updated","item":{"id":"x","type":"agentMessage","delta":"po","status":"inProgress","phase":"final_answer"}}"#
            ),
            Ok(RoderEvent::Delta {
                phase: Phase::Final,
                text: "po".into()
            })
        );
        assert_eq!(
            parse_line(
                r#"{"type":"item.completed","item":{"id":"x","type":"agentMessage","text":"pong","status":"completed","phase":"final_answer"}}"#
            ),
            Ok(RoderEvent::Message {
                phase: Phase::Final,
                text: "pong".into()
            })
        );
        assert_eq!(
            parse_line(r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#),
            Ok(RoderEvent::TurnCompleted {
                usage: Usage {
                    input_tokens: 1,
                    ..Usage::default()
                }
            })
        );
    }

    #[test]
    fn commentary_is_not_the_answer_and_missing_phase_is() {
        assert_eq!(
            parse_line(
                r#"{"type":"item.updated","item":{"type":"agentMessage","delta":"I'll run","phase":"commentary"}}"#
            ),
            Ok(RoderEvent::Delta {
                phase: Phase::Other,
                text: "I'll run".into()
            })
        );
        // The mock provider streams deltas without a phase.
        assert_eq!(
            parse_line(r#"{"type":"item.updated","item":{"type":"agentMessage","delta":"hello"}}"#),
            Ok(RoderEvent::Delta {
                phase: Phase::Final,
                text: "hello".into()
            })
        );
    }

    #[test]
    fn tool_items_are_flagged() {
        let ev = parse_line(
            r#"{"type":"item.started","item":{"id":"call_1","type":"toolExecution","status":"inProgress","tool_name":"shell","tool_call_id":"call_1","payload":{"command":"touch pwned.txt"}}}"#,
        )
        .unwrap();
        assert_eq!(
            ev,
            RoderEvent::ToolActivity {
                name: "shell".into()
            }
        );
        // Unknown spellings still trip the wire.
        for item_type in ["commandExecution", "fileChange", "mcpToolCall", "webSearch"] {
            let line =
                format!(r#"{{"type":"item.started","item":{{"id":"1","type":"{item_type}"}}}}"#);
            assert!(
                matches!(parse_line(&line), Ok(RoderEvent::ToolActivity { .. })),
                "{item_type}"
            );
        }
        assert!(matches!(
            parse_line(r#"{"type":"approval.requested","approval_id":"a"}"#),
            Ok(RoderEvent::ToolActivity { .. })
        ));
    }

    #[test]
    fn metadata_and_unknown_events_are_ignored() {
        for line in [
            r#"{"type":"item.completed","item":{"id":"u","type":"userMessage","text":"hi"}}"#,
            r#"{"type":"item.completed","item":{"id":"r","type":"raw","payload":{"ProviderMetadata":{"type":"request_budget"}}}}"#,
            r#"{"type":"item.started","item":{"id":"a","type":"agentMessage","text":"","phase":"final_answer"}}"#,
            r#"{"type":"something.new","x":1}"#,
            r#"{"type":"item.completed","item":{"id":"z","type":"brandNewThing"}}"#,
        ] {
            assert_eq!(parse_line(line), Ok(RoderEvent::Ignored), "{line}");
        }
    }

    #[test]
    fn failure_messages_are_unwrapped() {
        assert_eq!(
            parse_line(
                r#"{"type":"turn.failed","error":"{\"message\":\"codex auth is missing; run `roder auth login codex`\"}"}"#
            ),
            Ok(RoderEvent::TurnFailed {
                message: "codex auth is missing; run `roder auth login codex`".into()
            })
        );
        assert_eq!(
            parse_line(r#"{"type":"turn.failed","error":{"message":"boom"}}"#),
            Ok(RoderEvent::TurnFailed {
                message: "boom".into()
            })
        );
        assert_eq!(
            parse_line(r#"{"type":"turn.failed","error":"plain"}"#),
            Ok(RoderEvent::TurnFailed {
                message: "plain".into()
            })
        );
        assert!(matches!(
            parse_line(r#"{"type":"turn.failed"}"#),
            Ok(RoderEvent::TurnFailed { .. })
        ));
    }

    #[test]
    fn malformed_lines_are_errors_not_panics() {
        assert_eq!(
            parse_line("warning: something"),
            Err(ProtocolError::NotJson)
        );
        assert_eq!(parse_line(""), Err(ProtocolError::NotJson));
        assert_eq!(parse_line("[1,2]"), Err(ProtocolError::NotJson));
        assert_eq!(parse_line(r#"{"type":"#), Err(ProtocolError::NotJson));
        assert_eq!(
            parse_line(r#"{"no_type":1}"#),
            Err(ProtocolError::MissingType)
        );
        assert_eq!(parse_line(r#"{"type":5}"#), Err(ProtocolError::MissingType));
    }
}
