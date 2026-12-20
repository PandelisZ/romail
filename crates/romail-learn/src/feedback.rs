//! "Tell Romail what you want instead": the user's own words about a
//! suggestion, turned into **one** outcome from a closed set and applied.
//!
//! | Outcome | What happens | Undo |
//! |---|---|---|
//! | [`Outcome::Rule`] (label as X, archive on arrival, skip the Inbox, mark read) | a revised suggestion (origin `User`, accepted) and its learned rule; the original becomes `Revised` | removes the rule (and the labels it added), reopens the original |
//! | [`Outcome::Vip`] | the sender becomes a VIP | not a VIP again, original reopened |
//! | [`Outcome::Unsubscribe`] | only on an Unsubscribe suggestion: exactly what its Accept does | — |
//! | [`Outcome::Keep`] | dismissed, and a lasting [`Preference`]: the heartbeat never makes that kind of suggestion for the sender again; one line in USER.md for the briefings and the assistant | preference and line removed, original reopened |
//! | [`Outcome::Cannot`] | nothing; the suggestion stays, with one line saying why | — |
//!
//! How the words become an outcome ([`decide`]):
//!
//! * **Roder**, when it is available: `AiTask::SuggestionFeedback` with
//!   the instruction (trusted, the user's own) and the suggestion's facts
//!   (sender, label, reason: untrusted, fenced). The answer must
//!   deserialize into the closed set ([`validate`]); a label must be one
//!   of the account's, or a new one only when the user typed its name and
//!   asked for a new label; anything else is refused.
//! * Without Roder, or when it fails, times out or answers nonsense: a
//!   small deterministic [`parse`] for the common phrasings.
//! * Neither understood it: [`Outcome::Keep`], said honestly ("Noted —
//!   Romail won't suggest this again"), with the user's words kept in
//!   USER.md.
//!
//! Never automatic, whatever the words: unsubscribing (except as the
//! Accept of an Unsubscribe suggestion), deleting, sending, forwarding.
//! Learned rules match the sender only, so "only the ones about X" cannot
//! be expressed and is answered with [`Outcome::Cannot`] by Roder (the
//! parser ignores the qualifier).

use crate::ai::clean_line;
use crate::memory::{self, Memory};
use crate::rules::{self, Actions};
use romail_core::ai::{AiEngine, AiOutput, AiRequest, AiTask};
use romail_core::error::{Error, Result};
use romail_core::ids::{AccountId, LabelId};
use romail_core::learn::{
    ActivityKind, ActivityRecord, ActivitySink, ActivitySource, LearningStore, RuleOrigin,
    Suggestion, SuggestionKind, SuggestionOrigin, SuggestionState, VALUE_MAX_CHARS, cut_chars,
};
use romail_core::time::Timestamp;
use romail_core::unsubscribe::UnsubscribeOutcome;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Longest instruction considered (the field is one line).
pub const INSTRUCTION_MAX_CHARS: usize = 300;
/// How long Roder may think before the parser answers instead.
pub const RODER_TIMEOUT: Duration = Duration::from_secs(25);
/// Longest raw Roder answer considered.
pub const RAW_MAX_BYTES: usize = 4 * 1024;
/// Longest "why" shown.
pub const WHY_MAX_CHARS: usize = 160;
/// Longest new label name.
pub const LABEL_MAX_CHARS: usize = 40;
/// `learn_state` key: the user's lasting preferences (JSON).
pub const STATE_PREFERENCES: &str = "feedback_preferences";
/// `learn_state` key prefix: what a revised suggestion replaced (JSON).
pub const STATE_REVISION: &str = "revision:";

/// A rule the learned-rule engine can express.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleAction {
    Label,
    Archive,
    SkipInbox,
    MarkRead,
}

impl RuleAction {
    pub fn kind(self) -> SuggestionKind {
        match self {
            RuleAction::Label => SuggestionKind::AutoLabel,
            RuleAction::Archive => SuggestionKind::AutoArchive,
            RuleAction::SkipInbox => SuggestionKind::SkipInbox,
            RuleAction::MarkRead => SuggestionKind::MarkRead,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LabelChoice {
    Existing {
        id: LabelId,
        name: String,
    },
    /// Created first (the user typed "new label X").
    New(String),
}

impl LabelChoice {
    pub fn name(&self) -> &str {
        match self {
            LabelChoice::Existing { name, .. } | LabelChoice::New(name) => name,
        }
    }
}

/// What the user's words become: one of these, nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A revised rule for new mail from the suggestion's sender. `label`
    /// is set exactly for [`RuleAction::Label`].
    Rule {
        action: RuleAction,
        label: Option<LabelChoice>,
    },
    Vip,
    /// Only for an Unsubscribe suggestion (what Accept does).
    Unsubscribe,
    /// Don't suggest this (`everything`: anything) for the sender again.
    Keep {
        everything: bool,
    },
    /// Keep the suggestion; one line why.
    Cannot {
        why: String,
    },
}

/// Who turned the words into the outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecidedBy {
    Roder,
    Parser,
    /// Nobody understood it: noted as a preference.
    NotUnderstood,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub outcome: Outcome,
    pub by: DecidedBy,
    /// Why Roder was not used (failed, timed out, refused answer).
    pub roder_error: Option<String>,
}

// ---------------------------------------------------------------------------
// Describing a suggestion
// ---------------------------------------------------------------------------

/// "noreply@waymo.com" or "anyone at waymo.com".
pub fn who(s: &Suggestion) -> String {
    if s.target.contains('@') {
        s.target.clone()
    } else {
        format!("anyone at {}", s.target)
    }
}

/// What the suggestion proposed, as a gerund ("archiving it as it
/// arrives").
fn proposal(s: &Suggestion) -> String {
    match s.kind {
        SuggestionKind::Unsubscribe => "unsubscribing".into(),
        SuggestionKind::AutoArchive => "archiving it as it arrives".into(),
        SuggestionKind::AutoLabel => format!(
            "labelling it {}",
            s.label_name.as_deref().unwrap_or("with a label")
        ),
        SuggestionKind::SkipInbox => "keeping it out of the Inbox".into(),
        SuggestionKind::Vip => "making them a VIP".into(),
        SuggestionKind::MarkRead => "marking it read".into(),
    }
}

/// What the suggestion proposed, with whom ("archiving mail from X").
fn short(s: &Suggestion) -> String {
    let who = who(s);
    match s.kind {
        SuggestionKind::Unsubscribe => format!("unsubscribing from {who}"),
        SuggestionKind::AutoArchive => format!("archiving mail from {who}"),
        SuggestionKind::AutoLabel => format!("labelling mail from {who}"),
        SuggestionKind::SkipInbox => format!("keeping mail from {who} out of the Inbox"),
        SuggestionKind::Vip => format!("making {who} a VIP"),
        SuggestionKind::MarkRead => format!("marking mail from {who} read"),
    }
}

/// "Done: labelling mail from X as Rides".
pub fn done_line(kind: SuggestionKind, s: &Suggestion, label: Option<&str>) -> String {
    let who = who(s);
    match kind {
        SuggestionKind::AutoLabel => format!(
            "Done: labelling mail from {who} as {}",
            label.unwrap_or("its label")
        ),
        SuggestionKind::AutoArchive => format!("Done: archiving mail from {who} as it arrives"),
        SuggestionKind::SkipInbox => format!("Done: keeping mail from {who} out of the Inbox"),
        SuggestionKind::MarkRead => format!("Done: marking mail from {who} as read"),
        SuggestionKind::Vip => format!("Done: {who} is a VIP"),
        SuggestionKind::Unsubscribe => format!("Done: unsubscribing from {who}"),
    }
}

/// The suggestion's facts for Roder (untrusted: sender, label, reason).
pub fn facts(s: &Suggestion) -> String {
    let mut out = format!(
        "kind: {} ({})\nsender: {}\n",
        s.kind.as_str(),
        proposal(s),
        s.target
    );
    if let Some(label) = &s.label_name {
        out.push_str(&format!("label: {label}\n"));
    }
    out.push_str(&format!(
        "evidence: {} of the user's own actions\nreason: {}\n",
        s.evidence, s.reason
    ));
    out
}

// ---------------------------------------------------------------------------
// The deterministic parser
// ---------------------------------------------------------------------------

const NEGATORS: &[&str] = &[
    "don't",
    "dont",
    "not",
    "never",
    "no",
    "stop",
    "without",
    "doesn't",
    "shouldn't",
    "won't",
];
/// Words between a label verb and the label's name.
const LABEL_FILLER: &[&str] = &[
    "these",
    "them",
    "it",
    "this",
    "those",
    "all",
    "mail",
    "mails",
    "emails",
    "email",
    "messages",
    "everything",
    "as",
    "with",
    "under",
    "into",
    "in",
    "to",
    "the",
    "a",
    "an",
    "label",
    "labels",
    "called",
    "named",
    "new",
    "their",
    "my",
    "folder",
    "please",
];
/// Words after a label's name that are not part of it.
const LABEL_TAIL: &[&str] = &[
    "instead", "please", "thanks", "label", "folder", "then", "too",
];
const LABEL_VERBS: &[&str] = &[
    "label",
    "labels",
    "labelled",
    "labeled",
    "labelling",
    "labeling",
    "tag",
    "tagged",
    "file",
    "put",
    "move",
];

/// A clause (no punctuation inside), as words with their byte ranges in
/// the original text.
fn clauses(text: &str) -> Vec<Vec<(usize, usize)>> {
    let mut out: Vec<Vec<(usize, usize)>> = vec![Vec::new()];
    let mut start: Option<usize> = None;
    for (i, c) in text.char_indices() {
        let word_char = c.is_alphanumeric() || c == '\'' || c == '’' || c == '/' || c == '&';
        if word_char {
            start.get_or_insert(i);
            continue;
        }
        if let Some(s) = start.take() {
            out.last_mut().expect("one").push((s, i));
        }
        if matches!(c, ',' | ';' | '.' | '!' | '?' | ':' | '—' | '–' | '(' | ')') {
            out.push(Vec::new());
        }
    }
    if let Some(s) = start {
        out.last_mut().expect("one").push((s, text.len()));
    }
    // "but" and "instead" start a new clause too.
    let mut split = Vec::new();
    for clause in out {
        let mut current = Vec::new();
        for w in clause {
            let word = text[w.0..w.1].to_lowercase();
            if word == "but" && !current.is_empty() {
                split.push(std::mem::take(&mut current));
                continue;
            }
            current.push(w);
        }
        split.push(current);
    }
    split.retain(|c| !c.is_empty());
    split
}

struct Clause<'a> {
    text: &'a str,
    words: Vec<(usize, usize)>,
    lower: Vec<String>,
}

impl<'a> Clause<'a> {
    fn new(text: &'a str, words: Vec<(usize, usize)>) -> Self {
        let lower = words
            .iter()
            .map(|(a, b)| text[*a..*b].to_lowercase().replace('’', "'"))
            .collect();
        Self { text, words, lower }
    }

    /// The first word at or after `from` that is one of `words`.
    fn find(&self, words: &[&str], from: usize) -> Option<usize> {
        (from..self.lower.len()).find(|i| words.contains(&self.lower[*i].as_str()))
    }

    fn has(&self, word: &str) -> bool {
        self.lower.iter().any(|w| w == word)
    }

    /// A negator in the three words before `at`.
    fn negated(&self, at: usize) -> bool {
        self.lower[at.saturating_sub(3)..at]
            .iter()
            .any(|w| NEGATORS.contains(&w.as_str()))
    }

    /// The first un-negated occurrence of one of `words`.
    fn positive(&self, words: &[&str]) -> Option<usize> {
        let mut from = 0;
        while let Some(i) = self.find(words, from) {
            if !self.negated(i) {
                return Some(i);
            }
            from = i + 1;
        }
        None
    }

    fn any_negated(&self, words: &[&str]) -> bool {
        let mut from = 0;
        while let Some(i) = self.find(words, from) {
            if self.negated(i) {
                return true;
            }
            from = i + 1;
        }
        false
    }

    /// The words from `from` to the end, as typed.
    fn span(&self, from: usize, to: usize) -> &'a str {
        &self.text[self.words[from].0..self.words[to].1]
    }

    /// `w1 w2 …` appears in order, adjacent.
    fn phrase(&self, phrase: &[&str]) -> Option<usize> {
        (0..self.lower.len()).find(|i| {
            phrase
                .iter()
                .enumerate()
                .all(|(k, p)| self.lower.get(i + k).is_some_and(|w| w == p))
        })
    }
}

/// The label a label verb at `at` names, as typed (`None`: no name).
fn label_after(c: &Clause<'_>, at: usize) -> Option<String> {
    let verb = c.lower[at].as_str();
    let mut i = at + 1;
    if matches!(verb, "put" | "move" | "file") {
        // "put them in Rides", "file under Rides"; not "move them out".
        while i < c.lower.len() && matches!(c.lower[i].as_str(), "them" | "these" | "it" | "this") {
            i += 1;
        }
        if !c
            .lower
            .get(i)
            .is_some_and(|w| matches!(w.as_str(), "in" | "into" | "under" | "to"))
        {
            return None;
        }
    }
    while i < c.lower.len() && LABEL_FILLER.contains(&c.lower[i].as_str()) {
        i += 1;
    }
    let mut end = c.lower.len();
    while end > i && LABEL_TAIL.contains(&c.lower[end - 1].as_str()) {
        end -= 1;
    }
    // "… as Rides and archive them": the name stops at "and".
    if let Some(and) = (i..end).find(|k| c.lower[*k] == "and") {
        end = and;
    }
    if end <= i {
        return None;
    }
    let name = c
        .span(i, end - 1)
        .trim_matches(|ch: char| matches!(ch, '"' | '\'' | '“' | '”' | '‘' | '’'))
        .trim()
        .to_owned();
    let lower = name.to_lowercase();
    if name.is_empty() || matches!(lower.as_str(), "inbox" | "the inbox" | "my inbox") {
        return None;
    }
    Some(name)
}

/// The account's label with this name (case-insensitive; the last part of
/// a nested name counts too).
fn find_label<'a>(labels: &'a [(LabelId, String)], name: &str) -> Option<&'a (LabelId, String)> {
    let want = name.trim().to_lowercase();
    labels
        .iter()
        .find(|(_, n)| n.to_lowercase() == want)
        .or_else(|| {
            labels.iter().find(|(_, n)| {
                n.rsplit('/')
                    .next()
                    .is_some_and(|l| l.to_lowercase() == want)
            })
        })
}

fn asks_for_new_label(lower: &str) -> bool {
    [
        "new label",
        "create",
        "make a label",
        "a label called",
        "label named",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

/// A label the words name: an existing one, a new one the user asked
/// for, or a question back.
fn label_outcome(name: &str, instruction: &str, labels: &[(LabelId, String)]) -> Outcome {
    if let Some((id, n)) = find_label(labels, name) {
        return Outcome::Rule {
            action: RuleAction::Label,
            label: Some(LabelChoice::Existing {
                id: id.clone(),
                name: n.clone(),
            }),
        };
    }
    let name = clean_line(name, LABEL_MAX_CHARS);
    if asks_for_new_label(&instruction.to_lowercase()) && valid_new_label(&name) {
        return Outcome::Rule {
            action: RuleAction::Label,
            label: Some(LabelChoice::New(name)),
        };
    }
    Outcome::Cannot {
        why: format!("There is no label called “{name}” yet. Say “new label {name}” to create it."),
    }
}

fn valid_new_label(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    !name.trim().is_empty()
        && name.chars().count() <= LABEL_MAX_CHARS
        && !name.starts_with('/')
        && !name.ends_with('/')
        && !matches!(
            upper.as_str(),
            "INBOX"
                | "SPAM"
                | "TRASH"
                | "SENT"
                | "DRAFT"
                | "DRAFTS"
                | "STARRED"
                | "UNREAD"
                | "IMPORTANT"
        )
}

/// The common phrasings, without AI. `None`: not understood.
pub fn parse(instruction: &str, s: &Suggestion, labels: &[(LabelId, String)]) -> Option<Outcome> {
    let text = instruction.trim();
    if text.is_empty() {
        return None;
    }
    let lower_all = text.to_lowercase().replace('’', "'");
    let clauses: Vec<Clause<'_>> = clauses(text)
        .into_iter()
        .map(|w| Clause::new(text, w))
        .collect();
    let outcome = (|| {
        // 1. A label, named.
        for c in &clauses {
            if let Some(at) = c.positive(LABEL_VERBS)
                && let Some(name) = label_after(c, at)
            {
                return Some(label_outcome(&name, text, labels));
            }
        }
        for c in &clauses {
            if let Some(at) = c.positive(&["label", "labels", "tag"])
                && matches!(c.lower[at].as_str(), "label" | "tag")
                && at == 0
            {
                return Some(Outcome::Cannot {
                    why: "Which label? Say, for example, “label these Receipts”.".into(),
                });
            }
        }
        // 2. Unsubscribe.
        if clauses
            .iter()
            .any(|c| c.positive(&["unsubscribe", "unsub"]).is_some())
        {
            return Some(Outcome::Unsubscribe);
        }
        // 3. Out of the Inbox.
        for c in &clauses {
            if (c.phrase(&["out", "of"]).is_some() && c.has("inbox"))
                || c.phrase(&["skip", "the", "inbox"]).is_some()
                || c.phrase(&["skip", "inbox"]).is_some()
                || c.phrase(&["bypass", "the", "inbox"]).is_some()
            {
                let negated = c
                    .find(&["skip", "out", "bypass"], 0)
                    .is_some_and(|i| c.negated(i));
                if !negated {
                    return Some(Outcome::Rule {
                        action: RuleAction::SkipInbox,
                        label: None,
                    });
                }
            }
        }
        // 4. Mark read.
        for c in &clauses {
            if let Some(at) = c.positive(&["mark", "marked", "marking"])
                && c.find(&["read"], at + 1).is_some_and(|r| r <= at + 3)
            {
                return Some(Outcome::Rule {
                    action: RuleAction::MarkRead,
                    label: None,
                });
            }
        }
        // 5. VIP.
        if clauses
            .iter()
            .any(|c| c.positive(&["vip", "vips"]).is_some())
        {
            return Some(Outcome::Vip);
        }
        // 6. Leave things as they are.
        let everything = ["anything", "nothing", "any suggestion", "no suggestion"]
            .iter()
            .any(|p| lower_all.contains(p));
        for c in &clauses {
            let keep = c
                .positive(&["keep", "keeping", "leave", "leaving", "stay", "ignore"])
                .is_some()
                || ["as is", "no thanks", "never mind", "nevermind", "not now", "not interested"]
                    .iter()
                    .any(|p| lower_all.contains(p))
                || c.any_negated(&[
                    "archive",
                    "archiving",
                    "skip",
                    "label",
                    "labelling",
                    "labeling",
                    "unsubscribe",
                    "suggest",
                    "suggesting",
                    "vip",
                    "move",
                    "touch",
                    "do",
                    "want",
                    "need",
                ])
                // Only a refusal: "no", "nope", "stop", "never", "don't".
                || refusal(c);
            if keep {
                return Some(Outcome::Keep { everything });
            }
        }
        // 7. Archive.
        if clauses
            .iter()
            .any(|c| c.positive(&["archive", "archived", "archiving"]).is_some())
        {
            return Some(Outcome::Rule {
                action: RuleAction::Archive,
                label: None,
            });
        }
        None
    })()?;
    Some(finalize(outcome, s))
}

/// A clause that only refuses ("no", "nope, thanks", "stop it", "never").
fn refusal(c: &Clause<'_>) -> bool {
    let refuses = |w: &str| NEGATORS.contains(&w) || w == "nope";
    c.lower.iter().any(|w| refuses(w))
        && c.lower.iter().all(|w| {
            refuses(w)
                || matches!(
                    w.as_str(),
                    "thanks" | "please" | "again" | "this" | "that" | "it"
                )
        })
}

/// What may not be done whatever the words said.
fn finalize(outcome: Outcome, s: &Suggestion) -> Outcome {
    match outcome {
        Outcome::Unsubscribe if s.kind != SuggestionKind::Unsubscribe => Outcome::Cannot {
            why: format!(
                "Romail never unsubscribes by itself. Open a message from {} and use Unsubscribe there.",
                s.target
            ),
        },
        Outcome::Unsubscribe if s.example.is_none() => Outcome::Cannot {
            why: "Romail has no message from this list to unsubscribe with.".into(),
        },
        Outcome::Vip if !s.target.contains('@') => Outcome::Cannot {
            why: format!("A VIP is one person; this is about {}.", who(s)),
        },
        other => other,
    }
}

// ---------------------------------------------------------------------------
// Roder
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AnswerAction {
    Label,
    Archive,
    SkipInbox,
    MarkRead,
}

/// The closed set, exactly (`AiTask::SuggestionFeedback`'s schema).
#[derive(Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum Answer {
    Rule {
        action: AnswerAction,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        new_label: bool,
    },
    Vip {},
    Unsubscribe {},
    Keep {
        #[serde(default)]
        everything: bool,
    },
    Cannot {
        why: String,
    },
}

/// Check Roder's raw answer. `Err` says why it was refused (the parser
/// answers instead).
pub fn validate(
    raw: &str,
    s: &Suggestion,
    labels: &[(LabelId, String)],
    instruction: &str,
) -> std::result::Result<Outcome, String> {
    if raw.len() > RAW_MAX_BYTES {
        return Err(format!("answer too large ({} bytes)", raw.len()));
    }
    let text = raw.trim();
    let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) else {
        return Err("not JSON".into());
    };
    // One object: not an array of them.
    if end < start || text[..start].contains('[') {
        return Err("not one JSON object".into());
    }
    let answer: Answer = serde_json::from_str(&text[start..=end])
        .map_err(|e| format!("not one of the allowed answers ({e})"))?;
    let outcome = match answer {
        Answer::Rule {
            action,
            label,
            new_label,
        } => {
            let label = label.map(|l| l.trim().to_owned()).filter(|l| !l.is_empty());
            let action = match action {
                AnswerAction::Label => RuleAction::Label,
                AnswerAction::Archive => RuleAction::Archive,
                AnswerAction::SkipInbox => RuleAction::SkipInbox,
                AnswerAction::MarkRead => RuleAction::MarkRead,
            };
            match (action, label) {
                (RuleAction::Label, None) => return Err("a label rule without a label".into()),
                (RuleAction::Label, Some(name)) => {
                    if let Some((id, n)) = find_label(labels, &name) {
                        Outcome::Rule {
                            action,
                            label: Some(LabelChoice::Existing {
                                id: id.clone(),
                                name: n.clone(),
                            }),
                        }
                    } else if new_label {
                        // Only a name the user typed themselves, as typed.
                        let lower = instruction.to_ascii_lowercase();
                        let at = lower
                            .find(&name.to_ascii_lowercase())
                            .ok_or("a new label the user did not name")?;
                        let typed = clean_line(&instruction[at..at + name.len()], LABEL_MAX_CHARS);
                        if !valid_new_label(&typed) {
                            return Err("not a usable label name".into());
                        }
                        Outcome::Rule {
                            action,
                            label: Some(LabelChoice::New(typed)),
                        }
                    } else {
                        // Unknown, and no new label asked for: ask.
                        label_outcome(&name, "", labels)
                    }
                }
                (_, Some(_)) => return Err("a label on a rule that does not label".into()),
                (action, None) => Outcome::Rule {
                    action,
                    label: None,
                },
            }
        }
        Answer::Vip {} => Outcome::Vip,
        Answer::Unsubscribe {} => Outcome::Unsubscribe,
        Answer::Keep { everything } => Outcome::Keep { everything },
        Answer::Cannot { why } => {
            let why = clean_line(&why, WHY_MAX_CHARS);
            if why.is_empty() {
                return Err("\"cannot\" without a reason".into());
            }
            Outcome::Cannot { why }
        }
    };
    Ok(finalize(outcome, s))
}

/// Ask Roder, waiting at most `timeout`.
fn ask_roder(
    engine: &dyn AiEngine,
    s: &Suggestion,
    labels: &[(LabelId, String)],
    instruction: &str,
    timeout: Duration,
) -> std::result::Result<Outcome, String> {
    let task = AiTask::SuggestionFeedback {
        instruction: instruction.to_owned(),
        suggestion: facts(s),
        labels: labels.iter().map(|(_, n)| n.clone()).collect(),
    };
    let stream = engine
        .start(AiRequest::new(task))
        .map_err(|e| e.to_string())?;
    let cancel = stream.cancel_token();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(stream.wait());
    });
    let text = match rx.recv_timeout(timeout) {
        Ok(Ok(AiOutput::Text { text })) => text,
        Ok(Ok(_)) => return Err("unexpected answer".into()),
        Ok(Err(error)) => return Err(error.to_string()),
        Err(_) => {
            cancel.cancel();
            return Err("Roder took too long".into());
        }
    };
    validate(&text, s, labels, instruction)
}

/// Turn the words into an outcome: Roder when given, else (or when it
/// fails) the parser, else a noted preference. Blocking.
pub fn decide(
    engine: Option<&dyn AiEngine>,
    s: &Suggestion,
    labels: &[(LabelId, String)],
    instruction: &str,
    timeout: Duration,
) -> Decision {
    let instruction = cut_chars(instruction, INSTRUCTION_MAX_CHARS);
    let mut roder_error = None;
    if let Some(engine) = engine {
        match ask_roder(engine, s, labels, &instruction, timeout) {
            Ok(outcome) => {
                return Decision {
                    outcome,
                    by: DecidedBy::Roder,
                    roder_error: None,
                };
            }
            Err(why) => {
                tracing::info!(%why, "Roder could not read the instruction; parsing it");
                roder_error = Some(why);
            }
        }
    }
    match parse(&instruction, s, labels) {
        Some(outcome) => Decision {
            outcome,
            by: DecidedBy::Parser,
            roder_error,
        },
        None => Decision {
            outcome: Outcome::Keep { everything: false },
            by: DecidedBy::NotUnderstood,
            roder_error,
        },
    }
}

// ---------------------------------------------------------------------------
// Preferences
// ---------------------------------------------------------------------------

/// A lasting "don't suggest this" the user typed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preference {
    pub account: Option<AccountId>,
    /// Sender address or domain (lower case).
    pub target: String,
    /// The kinds never suggested again for it (empty: none at all).
    pub kinds: Vec<SuggestionKind>,
    /// The suggestion it answered.
    pub suggestion: String,
    /// The line written to USER.md (taken out again on Undo).
    pub line: String,
    pub at: Timestamp,
}

/// The kinds a "keep" answers: leaving the Inbox is one family.
fn family(kind: SuggestionKind) -> Vec<SuggestionKind> {
    match kind {
        SuggestionKind::AutoArchive | SuggestionKind::SkipInbox | SuggestionKind::MarkRead => vec![
            SuggestionKind::AutoArchive,
            SuggestionKind::SkipInbox,
            SuggestionKind::MarkRead,
        ],
        other => vec![other],
    }
}

pub fn preferences(learn: &dyn LearningStore) -> Vec<Preference> {
    learn
        .learn_state(STATE_PREFERENCES)
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

fn save_preferences(learn: &dyn LearningStore, prefs: &[Preference]) -> Result<()> {
    let json = serde_json::to_string(prefs).map_err(|e| Error::Invalid(e.to_string()))?;
    learn.set_learn_state(STATE_PREFERENCES, &json)
}

/// Whether the user said not to suggest `kind` for `target`.
pub fn suppresses(
    prefs: &[Preference],
    kind: SuggestionKind,
    account: Option<AccountId>,
    target: &str,
) -> bool {
    let target = target.to_ascii_lowercase();
    prefs.iter().any(|p| {
        let same_account = p.account.is_none() || account.is_none() || p.account == account;
        let covers = p.target == target
            || (!p.target.contains('@')
                && target
                    .rsplit_once('@')
                    .is_some_and(|(_, d)| d == p.target || d.ends_with(&format!(".{}", p.target))));
        same_account && covers && (p.kinds.is_empty() || p.kinds.contains(&kind))
    })
}

// ---------------------------------------------------------------------------
// Applying
// ---------------------------------------------------------------------------

/// What [`apply`] did.
#[derive(Clone, Debug, PartialEq)]
pub struct Applied {
    /// One line for the band and Settings.
    pub line: String,
    /// What Undo would take back.
    pub undo: Option<Undo>,
    /// The suggestion is resolved (gone from the open ones).
    pub resolved: bool,
    /// An Unsubscribe that wants its page opened.
    pub unsubscribed: Option<UnsubscribeOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Undo {
    /// The revised suggestion's id.
    Revision(String),
    /// The original suggestion's id.
    Preference(String),
}

/// What a revised suggestion replaced.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Revision {
    original: Suggestion,
}

/// What applying needs.
pub struct Apply<'a, A: Actions + ?Sized> {
    pub service: &'a A,
    pub learn: &'a dyn LearningStore,
    pub memory: Option<&'a Memory>,
    pub sink: Option<&'a dyn ActivitySink>,
    /// "Learn from what I do" is on: the instruction goes in the log.
    pub record: bool,
    pub source: ActivitySource,
    pub now: Timestamp,
}

impl<A: Actions + ?Sized> Apply<'_, A> {
    /// Do what the decision says to `s` (an open suggestion). Blocking.
    pub fn apply(&self, s: &Suggestion, instruction: &str, decision: &Decision) -> Result<Applied> {
        let instruction = cut_chars(instruction, INSTRUCTION_MAX_CHARS);
        let applied = match &decision.outcome {
            Outcome::Rule { action, label } => self.revise(s, &instruction, *action, label)?,
            Outcome::Vip => self.revise_vip(s, &instruction)?,
            Outcome::Unsubscribe => {
                let accepted = rules::accept(
                    self.service,
                    self.learn,
                    self.sink,
                    s,
                    self.source,
                    self.now,
                )?;
                let rules::Accepted::Unsubscribed(outcome) = accepted else {
                    return Err(Error::Invalid("not an unsubscribe".into()));
                };
                Applied {
                    line: match &outcome {
                        UnsubscribeOutcome::OpenPage { .. } => {
                            format!("Opening the unsubscribe page of {}", s.target)
                        }
                        _ => format!("Done: unsubscribed from {}", s.target),
                    },
                    undo: None,
                    resolved: true,
                    unsubscribed: Some(outcome),
                }
            }
            Outcome::Keep { everything } => self.keep(s, &instruction, *everything, decision.by)?,
            Outcome::Cannot { why } => Applied {
                line: format!("Romail can't do that: {why}"),
                undo: None,
                resolved: false,
                unsubscribed: None,
            },
        };
        if self.record {
            let mut row = ActivityRecord::new(self.now, ActivityKind::Instructed, self.source);
            row.account = s.account;
            row.sender = Some(s.target.to_ascii_lowercase());
            row.domain = s
                .target
                .rsplit_once('@')
                .map(|(_, d)| d.to_ascii_lowercase())
                .or_else(|| (!s.target.contains('@')).then(|| s.target.to_ascii_lowercase()));
            row.value = Some(cut_chars(&instruction, VALUE_MAX_CHARS));
            if let Err(error) = self.learn.append_activity(&[row]) {
                tracing::warn!(%error, "could not record the instruction");
            }
        }
        Ok(applied)
    }

    fn revised(&self, s: &Suggestion, instruction: &str, kind: SuggestionKind) -> Suggestion {
        Suggestion {
            id: Suggestion::key(kind, s.account, &s.target, None),
            kind,
            account: s.account,
            target: s.target.clone(),
            label: None,
            label_name: None,
            reason: format!("You asked: “{}”", cut_chars(instruction, 80)),
            confidence: 1.0,
            evidence: s.evidence,
            state: SuggestionState::Accepted,
            origin: SuggestionOrigin::User,
            created_at: self.now,
            updated_at: self.now,
            example: None,
        }
    }

    /// Mark the original revised, write the revision and remember what it
    /// replaced.
    fn commit(&self, s: &Suggestion, revised: &Suggestion) -> Result<()> {
        let mut original = s.clone();
        original.state = SuggestionState::Revised;
        original.updated_at = self.now;
        self.learn.upsert_suggestion(&original)?;
        self.learn.upsert_suggestion(revised)?;
        let json = serde_json::to_string(&Revision {
            original: s.clone(),
        })
        .map_err(|e| Error::Invalid(e.to_string()))?;
        self.learn
            .set_learn_state(&format!("{STATE_REVISION}{}", revised.id), &json)
    }

    fn revise(
        &self,
        s: &Suggestion,
        instruction: &str,
        action: RuleAction,
        label: &Option<LabelChoice>,
    ) -> Result<Applied> {
        let account = s
            .account
            .ok_or_else(|| Error::Invalid("this suggestion has no account".into()))?;
        let mut revised = self.revised(s, instruction, action.kind());
        if action == RuleAction::Label {
            let choice = label
                .as_ref()
                .ok_or_else(|| Error::Invalid("which label?".into()))?;
            let id = match choice {
                LabelChoice::Existing { id, .. } => id.clone(),
                LabelChoice::New(name) => self.service.create_label(account, name)?,
            };
            revised.id = Suggestion::key(revised.kind, s.account, &s.target, Some(&id));
            revised.label = Some(id);
            revised.label_name = Some(choice.name().to_owned());
        }
        let mut rule = rules::rule_for(&revised, RuleOrigin::Accepted, self.now)
            .ok_or_else(|| Error::Invalid("this cannot become a rule".into()))?;
        rule.validate()?;
        self.commit(s, &revised)?;
        rule.id = self.learn.add_rule(&rule)?;
        Ok(Applied {
            line: done_line(revised.kind, s, revised.label_name.as_deref()),
            undo: Some(Undo::Revision(revised.id)),
            resolved: true,
            unsubscribed: None,
        })
    }

    fn revise_vip(&self, s: &Suggestion, instruction: &str) -> Result<Applied> {
        let revised = self.revised(s, instruction, SuggestionKind::Vip);
        self.service.set_vip(&s.target, true)?;
        self.commit(s, &revised)?;
        Ok(Applied {
            line: done_line(SuggestionKind::Vip, s, None),
            undo: Some(Undo::Revision(revised.id)),
            resolved: true,
            unsubscribed: None,
        })
    }

    fn keep(
        &self,
        s: &Suggestion,
        instruction: &str,
        everything: bool,
        by: DecidedBy,
    ) -> Result<Applied> {
        let who = who(s);
        let day = romail_learn_day(self.now);
        let said = clean_line(instruction, 120).replace(['“', '”'], "\"");
        let line = if by == DecidedBy::NotUnderstood {
            format!(
                "{who}: when Romail suggested {}, the user said “{said}” ({day}). Don't suggest it again.",
                proposal(s)
            )
        } else if everything {
            format!("{who}: no suggestions about this sender; the user said “{said}” ({day}).")
        } else {
            format!(
                "{who}: don't suggest {}; the user said “{said}” ({day}).",
                proposal(s)
            )
        };
        let mut prefs = preferences(self.learn);
        prefs.retain(|p| p.suggestion != s.id);
        prefs.push(Preference {
            account: s.account,
            target: s.target.to_ascii_lowercase(),
            kinds: if everything {
                Vec::new()
            } else {
                family(s.kind)
            },
            suggestion: s.id.clone(),
            line: line.clone(),
            at: self.now,
        });
        save_preferences(self.learn, &prefs)?;
        rules::dismiss(self.learn, s, self.now)?;
        if let Some(memory) = self.memory {
            let text = memory::add_preference(&memory.read(memory::USER_MD), &line);
            if let Err(error) = memory.write(memory::USER_MD, &text) {
                tracing::warn!(%error, "could not write USER.md");
            }
        }
        Ok(Applied {
            line: match (by, everything) {
                (DecidedBy::NotUnderstood, _) => "Noted — Romail won't suggest this again".into(),
                (_, true) => format!("Noted — no more suggestions about {who}"),
                (_, false) => format!("Noted — Romail won't suggest {} again", short(s)),
            },
            undo: Some(Undo::Preference(s.id.clone())),
            resolved: true,
            unsubscribed: None,
        })
    }
}

fn romail_learn_day(now: Timestamp) -> String {
    crate::schedule::local(now).format("%Y-%m-%d").to_string()
}

fn revision(learn: &dyn LearningStore, revised_id: &str) -> Option<Revision> {
    learn
        .learn_state(&format!("{STATE_REVISION}{revised_id}"))
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
}

/// Undo a revision: the rule goes (with the labels it added), a VIP is
/// not one any more, the original suggestion is open again. Returns the
/// conversations changed back.
pub fn undo_revision(
    service: &(impl Actions + ?Sized),
    learn: &dyn LearningStore,
    revised: &Suggestion,
    now: Timestamp,
) -> Result<usize> {
    let changed = rules::remove_rules_and_labels(service, learn, revised)?;
    if revised.kind == SuggestionKind::Vip {
        service.set_vip(&revised.target, false)?;
    }
    learn.delete_suggestion(&revised.id)?;
    if let Some(Revision { mut original }) = revision(learn, &revised.id) {
        original.state = SuggestionState::Open;
        original.updated_at = now;
        learn.upsert_suggestion(&original)?;
    }
    learn.set_learn_state(&format!("{STATE_REVISION}{}", revised.id), "")?;
    Ok(changed)
}

/// "Stop doing this" on a revision: the rule goes, the revision is
/// dismissed; the original stays answered.
pub fn stop_revision(
    service: &(impl Actions + ?Sized),
    learn: &dyn LearningStore,
    revised: &Suggestion,
    now: Timestamp,
) -> Result<()> {
    rules::remove_rules_of(learn, revised)?;
    if revised.kind == SuggestionKind::Vip {
        service.set_vip(&revised.target, false)?;
    }
    rules::dismiss(learn, revised, now)
}

/// Undo a "keep": the preference and its USER.md line go, the suggestion
/// is open again.
pub fn undo_preference(
    learn: &dyn LearningStore,
    memory: Option<&Memory>,
    original: &Suggestion,
    now: Timestamp,
) -> Result<()> {
    let mut prefs = preferences(learn);
    let (gone, kept): (Vec<_>, Vec<_>) = prefs.drain(..).partition(|p| p.suggestion == original.id);
    save_preferences(learn, &kept)?;
    if let Some(memory) = memory {
        let mut text = memory.read(memory::USER_MD);
        for p in &gone {
            text = memory::remove_preference(&text, &p.line);
        }
        if let Err(error) = memory.write(memory::USER_MD, &text) {
            tracing::warn!(%error, "could not write USER.md");
        }
    }
    let mut back = original.clone();
    back.state = SuggestionState::Open;
    back.updated_at = now;
    learn.upsert_suggestion(&back)
}

#[cfg(test)]
mod tests;
