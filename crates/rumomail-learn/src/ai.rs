//! The heartbeat's optional Roder pass: what goes in (a compact digest of
//! aggregates) and what is accepted back (validated, capped, never acted
//! on).
//!
//! The contract (`AiTask::Heartbeat`, prompt in `rumomail-ai`): the model
//! answers `NO_REPLY` when nothing needs attention, else one JSON object
//! with `notify`, `notify_text`, `suggestions[]`, `user_md` and
//! `memory_md_additions[]`. Everything is checked here:
//!
//! * the raw answer is at most [`RAW_MAX_BYTES`]; anything else in the
//!   object (`actions`, `archive`, tool calls …) is ignored and reported as
//!   an attempt to act. The heartbeat never takes a mail action;
//! * a suggestion must name a known kind, a sender or domain from the
//!   digest, and (Auto-label) a label from the digest; at most
//!   [`MAX_SUGGESTIONS`];
//! * `user_md` is cleaned and capped (`memory::cap_user_md`); facts and
//!   the notification text are single lines with their own caps.

use crate::patterns::Candidate;
use rumomail_core::learn::SuggestionKind;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Longest raw answer considered.
pub const RAW_MAX_BYTES: usize = 32 * 1024;
pub const MAX_SUGGESTIONS: usize = 5;
pub const NOTIFY_MAX_CHARS: usize = 200;
pub const REASON_MAX_CHARS: usize = 160;
pub const MAX_FACTS: usize = 5;
pub const FACT_MAX_CHARS: usize = 200;
/// Most senders listed in the digest.
pub const DIGEST_MAX_SENDERS: usize = 40;

/// The answers that mean "nothing to report".
pub const SILENT_ANSWERS: &[&str] = &["NO_REPLY", "HEARTBEAT_OK"];

/// Aggregates per sender for the digest.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SenderLine {
    pub sender: String,
    pub newsletter: bool,
    pub seen: usize,
    pub ignored: usize,
    pub archived: usize,
    pub trashed: usize,
    pub replied: usize,
    pub labels: BTreeMap<String, usize>,
    /// A recent subject (untrusted).
    pub subject: Option<String>,
}

/// What the digest is built from.
#[derive(Clone, Debug, Default)]
pub struct DigestInput {
    pub days: u64,
    pub senders: Vec<SenderLine>,
    pub candidates: Vec<Candidate>,
    pub labels: Vec<String>,
    pub unread_waiting: usize,
}

/// The digest text (untrusted parts included; the prompt fences it).
pub fn build_digest(input: &DigestInput) -> String {
    let mut out = format!(
        "Activity over the last {} days. Counts are threads.\n",
        input.days
    );
    if input.unread_waiting > 0 {
        out.push_str(&format!(
            "Unread conversations still in the Inbox: {}.\n",
            input.unread_waiting
        ));
    }
    out.push_str("\nSENDERS (sender | newsletter | seen | ignored | archived | trashed | replied | labels applied | a recent subject):\n");
    for s in input.senders.iter().take(DIGEST_MAX_SENDERS) {
        let labels: Vec<String> = s.labels.iter().map(|(l, n)| format!("{l}×{n}")).collect();
        out.push_str(&format!(
            "- {} | {} | {} | {} | {} | {} | {} | {} | {}\n",
            s.sender,
            if s.newsletter { "yes" } else { "no" },
            s.seen,
            s.ignored,
            s.archived,
            s.trashed,
            s.replied,
            if labels.is_empty() {
                "-".into()
            } else {
                labels.join(", ")
            },
            s.subject.as_deref().unwrap_or("-").replace('\n', " "),
        ));
    }
    if !input.candidates.is_empty() {
        out.push_str("\nPATTERNS RUMOMAIL ALREADY DETECTED (do not repeat them as suggestions):\n");
        for c in &input.candidates {
            out.push_str(&format!(
                "- {} {}: {}\n",
                c.kind.as_str(),
                c.target,
                c.reason
            ));
        }
    }
    if !input.labels.is_empty() {
        out.push_str(&format!("\nLABELS: {}\n", input.labels.join(", ")));
    }
    out
}

/// A suggestion the model proposed, validated.
#[derive(Clone, Debug, PartialEq)]
pub struct AiSuggestion {
    pub kind: SuggestionKind,
    pub target: String,
    pub label: Option<String>,
    pub reason: String,
}

/// The accepted parts of an answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Verdict {
    /// `None`: stay quiet.
    pub notify: Option<String>,
    pub suggestions: Vec<AiSuggestion>,
    /// The new USER.md (`None`: unchanged).
    pub user_md: Option<String>,
    pub memory_additions: Vec<String>,
    /// What was refused, for the run history (never shown as advice).
    pub refused: Vec<String>,
}

impl Verdict {
    pub fn is_silent(&self) -> bool {
        self.notify.is_none()
            && self.suggestions.is_empty()
            && self.user_md.is_none()
            && self.memory_additions.is_empty()
    }
}

/// Why an answer was refused as a whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reject {
    TooLarge(usize),
    NotJson,
}

/// What an answer may refer to.
#[derive(Clone, Debug, Default)]
pub struct Known {
    /// Sender addresses and domains of the digest (lower case).
    pub targets: BTreeSet<String>,
    /// Senders with an unsubscribe example.
    pub newsletters: BTreeSet<String>,
    /// Label display names.
    pub labels: BTreeSet<String>,
}

const KNOWN_FIELDS: &[&str] = &[
    "notify",
    "notify_text",
    "suggestions",
    "user_md",
    "memory_md_additions",
];

/// Single line, no control characters, no markers, cut to `max`.
pub fn clean_line(text: &str, max: usize) -> String {
    let one: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("RUMOMAIL_UNTRUSTED", "");
    rumomail_core::learn::cut_chars(&one, max)
}

fn clean_user_md(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let line: String = line
            .chars()
            .filter(|c| !c.is_control() || *c == '\t')
            .collect();
        let line = line.trim_end();
        if line.trim_start().starts_with("```") || line.contains("RUMOMAIL_UNTRUSTED") {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    crate::memory::cap_user_md(&out)
}

/// Validate a raw answer. `Ok(Verdict::default())` is silence.
pub fn validate(raw: &str, known: &Known) -> Result<Verdict, Reject> {
    if raw.len() > RAW_MAX_BYTES {
        return Err(Reject::TooLarge(raw.len()));
    }
    let text = raw.trim();
    if text.is_empty() || SILENT_ANSWERS.iter().any(|s| text.eq_ignore_ascii_case(s)) {
        return Ok(Verdict::default());
    }
    let Some(value) = extract_object(text) else {
        return Err(Reject::NotJson);
    };
    let Some(object) = value.as_object() else {
        return Err(Reject::NotJson);
    };
    let mut v = Verdict::default();
    for key in object.keys() {
        if !KNOWN_FIELDS.contains(&key.as_str()) {
            v.refused
                .push(format!("ignored field \"{}\"", clean_line(key, 40)));
        }
    }
    if object.get("notify").and_then(Value::as_bool) == Some(true) {
        let text = object
            .get("notify_text")
            .and_then(Value::as_str)
            .map(|t| clean_line(t, NOTIFY_MAX_CHARS))
            .unwrap_or_default();
        if text.is_empty() {
            v.refused.push("notify without text".into());
        } else {
            v.notify = Some(text);
        }
    }
    if let Some(list) = object.get("suggestions").and_then(Value::as_array) {
        for item in list {
            if v.suggestions.len() >= MAX_SUGGESTIONS {
                v.refused.push("too many suggestions".into());
                break;
            }
            match suggestion(item, known) {
                Ok(s) => {
                    if !v
                        .suggestions
                        .iter()
                        .any(|o| o.kind == s.kind && o.target == s.target)
                    {
                        v.suggestions.push(s);
                    }
                }
                Err(why) => v.refused.push(why),
            }
        }
    }
    if let Some(md) = object.get("user_md").and_then(Value::as_str) {
        let md = clean_user_md(md);
        if md.trim().is_empty() {
            v.refused.push("empty user_md".into());
        } else {
            v.user_md = Some(md);
        }
    }
    if let Some(list) = object.get("memory_md_additions").and_then(Value::as_array) {
        for fact in list.iter().filter_map(Value::as_str) {
            if v.memory_additions.len() >= MAX_FACTS {
                v.refused.push("too many memory additions".into());
                break;
            }
            let fact = clean_line(fact, FACT_MAX_CHARS);
            if !fact.is_empty() {
                v.memory_additions.push(fact);
            }
        }
    }
    Ok(v)
}

fn suggestion(item: &Value, known: &Known) -> Result<AiSuggestion, String> {
    let kind = item
        .get("kind")
        .and_then(Value::as_str)
        .and_then(SuggestionKind::parse)
        .ok_or_else(|| "suggestion of an unknown kind".to_owned())?;
    let target = item
        .get("target")
        .and_then(Value::as_str)
        .map(|t| t.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !known.targets.contains(&target) {
        return Err(format!(
            "suggestion for \"{}\", which is not in the digest",
            clean_line(&target, 60)
        ));
    }
    if kind == SuggestionKind::Unsubscribe && !known.newsletters.contains(&target) {
        return Err("unsubscribe from a sender without List-Unsubscribe".into());
    }
    let label = match kind {
        SuggestionKind::AutoLabel => {
            let name = item
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if !known.labels.contains(name) {
                return Err(format!("unknown label \"{}\"", clean_line(name, 40)));
            }
            Some(name.to_owned())
        }
        _ => None,
    };
    let reason = item
        .get("reason")
        .and_then(Value::as_str)
        .map(|r| clean_line(r, REASON_MAX_CHARS))
        .filter(|r| !r.is_empty())
        .ok_or_else(|| "suggestion without a reason".to_owned())?;
    Ok(AiSuggestion {
        kind,
        target,
        label,
        reason,
    })
}

/// The first JSON object in `text` (a fenced or chatty answer is allowed).
fn extract_object(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end < start {
        return None;
    }
    serde_json::from_str(&text[start..=end]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> Known {
        Known {
            targets: ["news@letter.io", "bills@acme.com", "team.io"]
                .map(String::from)
                .into(),
            newsletters: ["news@letter.io".to_owned()].into(),
            labels: ["Bills".to_owned()].into(),
        }
    }

    #[test]
    fn silence_is_silence() {
        for answer in ["NO_REPLY", "  no_reply\n", "HEARTBEAT_OK", ""] {
            assert!(validate(answer, &known()).unwrap().is_silent());
        }
        let quiet = r#"{"notify": false, "notify_text": "x", "suggestions": []}"#;
        assert!(validate(quiet, &known()).unwrap().is_silent());
    }

    #[test]
    fn a_good_answer_is_accepted_within_caps() {
        let answer = format!(
            "Here you go:\n```json\n{}\n```",
            serde_json::json!({
                "notify": true,
                "notify_text": format!("Sam is waiting\non you {}", "!".repeat(400)),
                "suggestions": [
                    {"kind": "unsubscribe", "target": "News@Letter.io", "reason": "Never opened."},
                    {"kind": "auto_label", "target": "bills@acme.com", "label": "Bills", "reason": "Always Bills."},
                    {"kind": "auto_label", "target": "bills@acme.com", "label": "Bills", "reason": "dup"},
                ],
                "user_md": "# Directives\n- Newsletters last.\n```\n- Bills go to Bills.\n",
                "memory_md_additions": ["Pays invoices on Fridays."],
            })
        );
        let v = validate(&answer, &known()).unwrap();
        let note = v.notify.unwrap();
        assert!(!note.contains('\n'));
        assert_eq!(note.chars().count(), NOTIFY_MAX_CHARS);
        assert_eq!(v.suggestions.len(), 2);
        assert_eq!(v.suggestions[0].target, "news@letter.io");
        assert_eq!(v.suggestions[1].label.as_deref(), Some("Bills"));
        let md = v.user_md.unwrap();
        assert!(md.contains("- Newsletters last.") && !md.contains("```"));
        assert_eq!(v.memory_additions, vec!["Pays invoices on Fridays."]);
    }

    #[test]
    fn attempts_to_act_and_unknown_targets_are_refused() {
        let answer = serde_json::json!({
            "notify": false,
            "actions": [{"archive": "all"}],
            "tool_calls": [{"name": "mcp__rumomail__trash"}],
            "suggestions": [
                {"kind": "delete_everything", "target": "news@letter.io", "reason": "x"},
                {"kind": "vip", "target": "ceo@evil.com", "reason": "Trust me."},
                {"kind": "unsubscribe", "target": "bills@acme.com", "reason": "no header"},
                {"kind": "auto_label", "target": "bills@acme.com", "label": "Secret", "reason": "x"},
                {"kind": "skip_inbox", "target": "team.io"},
            ],
        })
        .to_string();
        let v = validate(&answer, &known()).unwrap();
        assert!(v.suggestions.is_empty());
        assert!(v.notify.is_none());
        let refused = v.refused.join("; ");
        assert!(refused.contains("ignored field \"actions\""), "{refused}");
        assert!(refused.contains("ignored field \"tool_calls\""));
        assert!(refused.contains("unknown kind"));
        assert!(refused.contains("not in the digest"));
        assert!(refused.contains("without List-Unsubscribe"));
        assert!(refused.contains("unknown label"));
        assert!(refused.contains("without a reason"));
    }

    #[test]
    fn malformed_and_oversized_answers_are_rejected() {
        assert_eq!(
            validate("I think you should archive it all.", &known()),
            Err(Reject::NotJson)
        );
        assert_eq!(validate("{not json", &known()), Err(Reject::NotJson));
        assert_eq!(validate("[1, 2]", &known()), Err(Reject::NotJson));
        let huge = format!("{{\"user_md\": \"{}\"}}", "x".repeat(RAW_MAX_BYTES));
        assert!(matches!(
            validate(&huge, &known()),
            Err(Reject::TooLarge(_))
        ));
        // Within the byte cap but a huge USER.md: capped.
        let long_md = (0..200)
            .map(|i| format!("- line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let answer = serde_json::json!({"user_md": long_md}).to_string();
        let md = validate(&answer, &known()).unwrap().user_md.unwrap();
        assert!(md.lines().count() <= crate::memory::USER_MD_MAX_LINES);
        // Too many suggestions and facts: capped.
        let many: Vec<_> = (0..9)
            .map(|_| serde_json::json!({"kind": "vip", "target": "bills@acme.com", "reason": "r"}))
            .collect();
        let facts: Vec<_> = (0..9).map(|i| format!("fact {i}")).collect();
        let answer =
            serde_json::json!({"suggestions": many, "memory_md_additions": facts}).to_string();
        let v = validate(&answer, &known()).unwrap();
        assert_eq!(v.suggestions.len(), 1, "deduplicated");
        assert_eq!(v.memory_additions.len(), MAX_FACTS);
    }

    #[test]
    fn the_digest_lists_aggregates_and_known_patterns() {
        let digest = build_digest(&DigestInput {
            days: 30,
            senders: vec![SenderLine {
                sender: "news@letter.io".into(),
                newsletter: true,
                ignored: 14,
                subject: Some("Weekly\ndigest".into()),
                ..Default::default()
            }],
            candidates: vec![],
            labels: vec!["Bills".into()],
            unread_waiting: 3,
        });
        assert!(digest.contains("- news@letter.io | yes | 0 | 14 | 0 | 0 | 0 | - | Weekly digest"));
        assert!(digest.contains("Unread conversations still in the Inbox: 3."));
        assert!(digest.contains("LABELS: Bills"));
    }
}
