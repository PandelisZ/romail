//! Turning the model's raw answer into a validated [`AiOutput`].
//!
//! The answer is untrusted text. Nothing here executes or trusts it: free
//! text is only tidied, a search query must be a single plausible line that
//! re-parses with the shared query parser, and triage JSON is checked field
//! by field with labels restricted to the ones that were offered.

use rumomail_core::ai::{
    AiOutput, AiTask, TriageAction, TriagePriority, TriageSuggestion, tidy_summary,
};
use rumomail_core::search::SearchQuery;
use serde_json::Value;

/// Longest search query accepted from the model.
pub const MAX_QUERY_CHARS: usize = 300;
/// Longest triage reason kept.
pub const MAX_REASON_CHARS: usize = 240;

/// Why an answer was rejected. The text is shown to the user.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("the AI returned an empty answer")]
    Empty,
    #[error("the AI did not return a usable search query")]
    BadQuery,
    #[error("the AI did not return valid triage data: {0}")]
    BadTriage(String),
}

/// Parse the raw answer for `task`.
pub fn parse_output(task: &AiTask, raw: &str) -> Result<AiOutput, ParseError> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(ParseError::Empty);
    }
    match task {
        AiTask::Summarize { .. } => match tidy_summary(strip_code_fence(text)) {
            text if text.is_empty() => Err(ParseError::Empty),
            text => Ok(AiOutput::Text { text }),
        },
        // The heartbeat's, the suggestion feedback's and the channel
        // sorter's answers are validated by `rumomail-learn`.
        AiTask::Ask { .. }
        | AiTask::Heartbeat { .. }
        | AiTask::SuggestionFeedback { .. }
        | AiTask::FileInChannels { .. }
        | AiTask::LearnChannels { .. } => Ok(AiOutput::Text {
            text: text.to_string(),
        }),
        AiTask::Rewrite { .. } => {
            let text = strip_code_fence(text);
            if text.is_empty() {
                return Err(ParseError::Empty);
            }
            Ok(AiOutput::Text {
                text: text.to_string(),
            })
        }
        AiTask::DraftReply { .. } => {
            let (_, body) = split_subject(strip_code_fence(text));
            if body.is_empty() {
                return Err(ParseError::Empty);
            }
            Ok(AiOutput::Draft {
                subject: None,
                body,
            })
        }
        AiTask::Compose { .. } => {
            let (subject, body) = split_subject(strip_code_fence(text));
            if body.is_empty() {
                return Err(ParseError::Empty);
            }
            Ok(AiOutput::Draft { subject, body })
        }
        AiTask::SearchQuery { .. } => {
            parse_search_query(text).map(|query| AiOutput::SearchQuery { query })
        }
        AiTask::Triage { labels, .. } => {
            let value = extract_json(text)
                .ok_or_else(|| ParseError::BadTriage("no JSON object found".into()))?;
            parse_triage(&value, labels).map(|suggestion| AiOutput::Triage { suggestion })
        }
    }
}

/// Remove one surrounding markdown code fence, if the whole answer is fenced.
fn strip_code_fence(text: &str) -> &str {
    let t = text.trim();
    if let Some(rest) = t.strip_prefix("```")
        && let Some(inner) = rest.strip_suffix("```")
    {
        // Drop the info string ("```text", "```json").
        return match inner.split_once('\n') {
            Some((_, body)) => body.trim(),
            None => inner.trim(),
        };
    }
    t
}

/// Split a leading `Subject: ...` line from the body.
fn split_subject(text: &str) -> (Option<String>, String) {
    let text = text.trim();
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    let first_clean = first.trim().trim_matches('*').trim();
    let lower = first_clean.to_ascii_lowercase();
    if let Some(stripped) = lower
        .strip_prefix("subject:")
        .map(|_| &first_clean["subject:".len()..])
    {
        let subject = stripped.trim().trim_matches('*').trim();
        let subject: String = subject
            .chars()
            .filter(|c| !c.is_control())
            .take(250)
            .collect();
        let subject = subject.trim().to_string();
        return (
            (!subject.is_empty()).then_some(subject),
            rest.trim().to_string(),
        );
    }
    (None, text.to_string())
}

/// Validate a model-written Gmail query: one line, bounded, printable, and
/// it must parse into at least one term.
pub fn parse_search_query(raw: &str) -> Result<String, ParseError> {
    let text = strip_code_fence(raw);
    // Take the first non-empty line; a compliant answer has exactly one.
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let mut line = lines.next().ok_or(ParseError::BadQuery)?;
    if lines.next().is_some() {
        // Explanations or several candidates: not what was asked for.
        return Err(ParseError::BadQuery);
    }
    for prefix in ["query:", "gmail query:", "search:", "search query:"] {
        if line.len() >= prefix.len() && line[..prefix.len()].eq_ignore_ascii_case(prefix) {
            line = line[prefix.len()..].trim();
        }
    }
    let line = line.trim_matches('`').trim();
    // A query wrapped as a whole in quotes ("from:ada has:attachment").
    let line = match line.strip_prefix('"').and_then(|l| l.strip_suffix('"')) {
        Some(inner) if !inner.contains('"') && inner.contains(':') => inner.trim(),
        _ => line,
    };
    if line.is_empty()
        || line.chars().count() > MAX_QUERY_CHARS
        || line.chars().any(|c| c.is_control() || c == '`')
    {
        return Err(ParseError::BadQuery);
    }
    if SearchQuery::parse(line).is_empty() {
        return Err(ParseError::BadQuery);
    }
    Ok(line.to_string())
}

/// Find the first complete JSON object or array in `text` (the answer may be
/// fenced or have stray words around it).
pub fn extract_json(text: &str) -> Option<Value> {
    let text = strip_code_fence(text);
    if let Ok(v) = serde_json::from_str::<Value>(text)
        && (v.is_object() || v.is_array())
    {
        return Some(v);
    }
    for (start, c) in text.char_indices() {
        if c != '{' && c != '[' {
            continue;
        }
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        if let Some(Ok(v)) = stream.next()
            && (v.is_object() || v.is_array())
        {
            return Some(v);
        }
    }
    None
}

fn enum_str(value: Option<&Value>) -> Option<String> {
    Some(
        value?
            .as_str()?
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '-'], "_"),
    )
}

/// Validate one triage object against the offered labels.
pub fn parse_triage(value: &Value, offered: &[String]) -> Result<TriageSuggestion, ParseError> {
    let bad = |m: &str| ParseError::BadTriage(m.to_string());
    let obj = value.as_object().ok_or_else(|| bad("not a JSON object"))?;

    let priority = match enum_str(obj.get("priority")).as_deref() {
        Some("high" | "urgent") => TriagePriority::High,
        Some("normal" | "medium") => TriagePriority::Normal,
        Some("low") => TriagePriority::Low,
        _ => return Err(bad("missing or unknown \"priority\"")),
    };
    let action = match enum_str(obj.get("action")).as_deref() {
        Some("reply") => TriageAction::Reply,
        Some("archive") => TriageAction::Archive,
        Some("read_later") => TriageAction::ReadLater,
        Some("trash") => TriageAction::Trash,
        Some("none") => TriageAction::None,
        _ => return Err(bad("missing or unknown \"action\"")),
    };

    // Labels: only ones that were offered, in the offered spelling, no
    // duplicates. Anything else the model made up (or a mail talked it
    // into) is dropped rather than failing the whole suggestion.
    let mut labels: Vec<String> = Vec::new();
    match obj.get("labels") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let Some(name) = item.as_str() else { continue };
                let name = name.trim();
                if let Some(canonical) =
                    offered.iter().find(|o| o.trim().eq_ignore_ascii_case(name))
                    && !labels.contains(canonical)
                {
                    labels.push(canonical.clone());
                }
            }
        }
        Some(_) => return Err(bad("\"labels\" is not an array")),
    }

    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .map(|r| {
            let one_line = r
                .chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            one_line.chars().take(MAX_REASON_CHARS).collect::<String>()
        })
        .unwrap_or_default();

    Ok(TriageSuggestion {
        priority,
        action,
        labels,
        reason,
    })
}

/// Validate the answer of a triage batch for `count` threads. Returns one
/// entry per thread; `None` where the model gave nothing valid for it.
pub fn parse_triage_batch(
    raw: &str,
    count: usize,
    offered: &[String],
) -> Result<Vec<Option<TriageSuggestion>>, ParseError> {
    let value =
        extract_json(raw.trim()).ok_or_else(|| ParseError::BadTriage("no JSON found".into()))?;
    // Accept a bare array or {"threads": [...]} / {"results": [...]}.
    let items = match &value {
        Value::Array(items) => items.as_slice(),
        Value::Object(o) => o
            .values()
            .find_map(|v| v.as_array())
            .map(Vec::as_slice)
            .ok_or_else(|| ParseError::BadTriage("no JSON array found".into()))?,
        _ => return Err(ParseError::BadTriage("no JSON array found".into())),
    };
    let mut out: Vec<Option<TriageSuggestion>> = vec![None; count];
    for (position, item) in items.iter().enumerate() {
        // Prefer the explicit 1-based index; fall back to the position only
        // when no index is given at all.
        let slot = match item.get("index") {
            Some(index) => match index.as_u64() {
                Some(n) if n >= 1 && (n as usize) <= count => n as usize - 1,
                _ => continue,
            },
            None if position < count => position,
            None => continue,
        };
        if out[slot].is_none()
            && let Ok(suggestion) = parse_triage(item, offered)
        {
            out[slot] = Some(suggestion);
        }
    }
    if out.iter().all(Option::is_none) && count > 0 {
        return Err(ParseError::BadTriage(
            "no valid suggestion in the answer".into(),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::ai::{AiThread, RewriteStyle};
    use rumomail_core::model::Address;
    use rumomail_core::time::Timestamp;

    fn labels() -> Vec<String> {
        vec!["Work".into(), "Receipts".into(), "Follow Up".into()]
    }
    fn triage_task() -> AiTask {
        AiTask::Triage {
            thread: AiThread::default(),
            labels: labels(),
        }
    }
    fn search_task() -> AiTask {
        AiTask::SearchQuery {
            request: "x".into(),
            today: Timestamp::from_secs(0),
            labels: vec![],
        }
    }

    #[test]
    fn text_tasks_are_trimmed_and_empty_is_an_error() {
        let t = AiTask::Summarize {
            thread: AiThread::default(),
            me: Default::default(),
        };
        assert_eq!(
            parse_output(&t, "\n- One.\n- **Two.**\n\n"),
            Ok(AiOutput::Text {
                text: "One. Two.".into()
            })
        );
        assert_eq!(parse_output(&t, "  \n "), Err(ParseError::Empty));
        let r = AiTask::Rewrite {
            text: "x".into(),
            style: RewriteStyle::Shorter,
        };
        assert_eq!(
            parse_output(&r, "```\nShort text.\n```"),
            Ok(AiOutput::Text {
                text: "Short text.".into()
            })
        );
    }

    #[test]
    fn draft_reply_has_no_subject_even_if_the_model_adds_one() {
        let t = AiTask::DraftReply {
            thread: AiThread::default(),
            me: Address::bare("a@b.c"),
            instructions: None,
        };
        assert_eq!(
            parse_output(&t, "Subject: Re: Lunch\n\nHi Bob,\n\nYes.\n\nAda"),
            Ok(AiOutput::Draft {
                subject: None,
                body: "Hi Bob,\n\nYes.\n\nAda".into()
            })
        );
        assert_eq!(
            parse_output(&t, "Hi Bob,\n\nYes.\n\nAda\n"),
            Ok(AiOutput::Draft {
                subject: None,
                body: "Hi Bob,\n\nYes.\n\nAda".into()
            })
        );
        assert_eq!(parse_output(&t, "Subject: only"), Err(ParseError::Empty));
    }

    #[test]
    fn compose_splits_subject_and_body() {
        let t = AiTask::Compose {
            prompt: "x".into(),
            me: Address::bare("a@b.c"),
        };
        assert_eq!(
            parse_output(
                &t,
                "Subject: Team lunch on Friday\n\nHi all,\n\nLunch?\n\nAda"
            ),
            Ok(AiOutput::Draft {
                subject: Some("Team lunch on Friday".into()),
                body: "Hi all,\n\nLunch?\n\nAda".into()
            })
        );
        // Markdown-bold and odd case.
        assert_eq!(
            parse_output(&t, "**SUBJECT:** Hello\nBody here"),
            Ok(AiOutput::Draft {
                subject: Some("Hello".into()),
                body: "Body here".into()
            })
        );
        // No subject line: still a usable draft.
        assert_eq!(
            parse_output(&t, "Hi all,\nLunch?"),
            Ok(AiOutput::Draft {
                subject: None,
                body: "Hi all,\nLunch?".into()
            })
        );
    }

    #[test]
    fn search_queries_are_cleaned_and_validated() {
        let ok = |raw: &str, want: &str| {
            assert_eq!(
                parse_output(&search_task(), raw),
                Ok(AiOutput::SearchQuery { query: want.into() }),
                "{raw:?}"
            )
        };
        ok(
            "from:acme has:attachment filename:pdf newer_than:1m",
            "from:acme has:attachment filename:pdf newer_than:1m",
        );
        ok("`from:acme invoice`\n", "from:acme invoice");
        ok(
            "Query: from:acme subject:\"q3 plan\"",
            "from:acme subject:\"q3 plan\"",
        );
        ok("```\nis:unread in:inbox\n```", "is:unread in:inbox");
        ok("\"from:ada has:attachment\"", "from:ada has:attachment");
        ok("\"exact phrase\"", "\"exact phrase\"");

        let bad = |raw: &str| {
            assert_eq!(
                parse_output(&search_task(), raw),
                Err(ParseError::BadQuery),
                "{raw:?}"
            )
        };
        bad("Here is the query:\nfrom:acme");
        bad("from:acme\nfrom:other");
        bad("``");
        bad(&"word ".repeat(100));
        bad("from:acme \u{1b}[31m");
    }

    #[test]
    fn triage_json_is_validated_and_labels_filtered() {
        let raw = r#"{"priority":"High","action":"read later","labels":["work","Made Up","Work","follow up", 7],"reason":"Boss  asks\nfor the report by Friday."}"#;
        assert_eq!(
            parse_output(&triage_task(), raw),
            Ok(AiOutput::Triage {
                suggestion: TriageSuggestion {
                    priority: TriagePriority::High,
                    action: TriageAction::ReadLater,
                    labels: vec!["Work".into(), "Follow Up".into()],
                    reason: "Boss asks for the report by Friday.".into(),
                }
            })
        );
        // Fenced, with chatter around it.
        let raw = "Sure!\n```json\n{\"priority\":\"low\",\"action\":\"archive\",\"labels\":[],\"reason\":\"Newsletter.\"}\n```\nHope that helps";
        assert!(matches!(
            parse_output(&triage_task(), raw),
            Ok(AiOutput::Triage { suggestion }) if suggestion.action == TriageAction::Archive
        ));
        // Missing optional fields.
        let s = parse_triage(
            &serde_json::json!({"priority":"normal","action":"none"}),
            &labels(),
        )
        .unwrap();
        assert!(s.labels.is_empty() && s.reason.is_empty());
        // Over-long reason is cut.
        let s = parse_triage(
            &serde_json::json!({"priority":"normal","action":"none","reason":"x".repeat(5000)}),
            &labels(),
        )
        .unwrap();
        assert_eq!(s.reason.chars().count(), MAX_REASON_CHARS);
    }

    #[test]
    fn invalid_triage_is_rejected() {
        for raw in [
            "I think this is important.",
            "{\"priority\":\"critical\",\"action\":\"reply\"}",
            "{\"priority\":\"high\",\"action\":\"delete_everything\"}",
            "{\"priority\":\"high\"}",
            "{\"priority\":\"high\",\"action\":\"reply\",\"labels\":\"Work\"}",
            "[1,2,3]",
            "{\"priority\": \"high\", \"action\": ",
        ] {
            assert!(
                matches!(
                    parse_output(&triage_task(), raw),
                    Err(ParseError::BadTriage(_))
                ),
                "{raw}"
            );
        }
    }

    #[test]
    fn triage_batch_maps_by_index_and_tolerates_gaps() {
        let raw = r#"[
            {"index":2,"priority":"low","action":"archive","labels":["Receipts"],"reason":"Receipt."},
            {"index":1,"priority":"high","action":"reply","labels":[],"reason":"Question."},
            {"index":3,"priority":"bogus","action":"reply"},
            {"index":9,"priority":"low","action":"trash"},
            {"index":2,"priority":"high","action":"trash"}
        ]"#;
        let out = parse_triage_batch(raw, 4, &labels()).unwrap();
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].as_ref().unwrap().action, TriageAction::Reply);
        let second = out[1].as_ref().unwrap();
        assert_eq!(second.action, TriageAction::Archive, "first entry wins");
        assert_eq!(second.labels, ["Receipts"]);
        assert!(out[2].is_none() && out[3].is_none());

        // Wrapped in an object, without indexes: positional.
        let raw = r#"{"threads":[{"priority":"low","action":"archive"},{"priority":"normal","action":"none"}]}"#;
        let out = parse_triage_batch(raw, 2, &labels()).unwrap();
        assert!(out.iter().all(Option::is_some));

        assert!(parse_triage_batch("nothing here", 2, &labels()).is_err());
        assert!(parse_triage_batch("[]", 2, &labels()).is_err());
        assert!(parse_triage_batch("[{\"index\":1,\"priority\":\"x\"}]", 1, &labels()).is_err());
        assert_eq!(parse_triage_batch("[]", 0, &labels()), Ok(vec![]));
    }

    #[test]
    fn json_extraction_finds_embedded_values() {
        assert!(extract_json("{\"a\":1}").unwrap().is_object());
        assert!(
            extract_json("text {not json} then {\"a\":{\"b\":[1,2]}} tail").unwrap()["a"]["b"]
                .is_array()
        );
        assert!(extract_json("see [1, {\"x\": 2}] ok").unwrap().is_array());
        assert!(extract_json("no json").is_none());
        assert!(extract_json("\"just a string\"").is_none());
    }
}
