//! "Tell RumoMail what you want": the user's own words, about a suggestion
//! or on their own ("always label mail from uber.com as Rides"), turned
//! into **one** outcome from a closed set and applied.
//!
//! | Outcome | What happens | Undo |
//! |---|---|---|
//! | [`Outcome::Rule`] (any of: label as X, skip the Inbox, mark read; "archive" and "mute" are both of the last two; optionally narrowed to a subject or an alias) | a revised suggestion (origin `User`, accepted) and **one** learned rule; the original becomes `Revised` | removes the rule (and the labels it added, and whatever it did to existing mail), reopens the original |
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
//!   asked for a new label; subject words and an alias must be words the
//!   user typed; anything else is refused.
//! * Without Roder, or when it fails, times out or answers nonsense: a
//!   small deterministic [`parse`] for the common phrasings.
//! * Neither understood it: [`Outcome::Keep`], said honestly ("Noted —
//!   RumoMail won't suggest this again"), with the user's words kept in
//!   USER.md.
//!
//! An instruction not tied to a suggestion ([`free_subject`]) names its
//! sender itself: an address or a domain in the words, or a word that is a
//! known sender's domain ("substack"). The sender always comes from the
//! words, never from Roder; without one RumoMail asks back
//! ([`ASK_SENDER`]).
//!
//! "label **these**…", "archive **them**", "the **existing** ones": the
//! rule is also applied to the matching mail the user already has
//! ([`RulePlan::existing`], `crate::existing`); otherwise the app offers
//! it in one tap.
//!
//! Never automatic, whatever the words: unsubscribing (except as the
//! Accept of an Unsubscribe suggestion), deleting, sending, forwarding.

use crate::ai::clean_line;
use crate::memory::{self, Memory};
use crate::rules::{self, Actions};
use crate::stats;
use rumomail_core::ai::{AiEngine, AiOutput, AiRequest, AiTask};
use rumomail_core::error::{Error, Result};
use rumomail_core::filters::FilterAction;
use rumomail_core::ids::{AccountId, LabelId};
use rumomail_core::learn::{
    ActivityKind, ActivityRecord, ActivitySink, ActivitySource, LearnedRule, LearningStore,
    RULE_SUBJECT_WORD_MAX_CHARS, RULE_SUBJECT_WORDS_MAX, RuleConditions, RuleMatch, RuleOrigin,
    Suggestion, SuggestionKind, SuggestionOrigin, SuggestionState, VALUE_MAX_CHARS, cut_chars,
};
use rumomail_core::model::system_labels;
use rumomail_core::time::Timestamp;
use rumomail_core::unsubscribe::UnsubscribeOutcome;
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
/// The id prefix of an instruction not tied to a suggestion.
pub const FREE_PREFIX: &str = "told:";
/// What RumoMail asks when a free instruction names no sender.
pub const ASK_SENDER: &str = "Which sender? Type an address or a domain.";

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

/// What one rule does to new mail: one or several of these at once, as one
/// `FilterAction` ("label them Rides and mark them read").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RulePlan {
    pub label: Option<LabelChoice>,
    pub skip_inbox: bool,
    pub mark_read: bool,
    /// Narrowing beyond the sender (normalized).
    pub conditions: RuleConditions,
    /// The words were about the mail the user already has too ("label
    /// these…"): apply it to that now as well.
    pub existing: bool,
    /// The words only narrowed what was suggested ("only the receipts
    /// ones"): do what the suggestion (or the rule it is about) does.
    pub inherit: bool,
}

impl RulePlan {
    pub fn label(choice: LabelChoice) -> Self {
        Self {
            label: Some(choice),
            ..Default::default()
        }
    }
    pub fn archive() -> Self {
        Self {
            skip_inbox: true,
            mark_read: true,
            ..Default::default()
        }
    }
    pub fn skip_inbox() -> Self {
        Self {
            skip_inbox: true,
            ..Default::default()
        }
    }
    pub fn mark_read() -> Self {
        Self {
            mark_read: true,
            ..Default::default()
        }
    }

    pub fn does_something(&self) -> bool {
        self.label.is_some() || self.skip_inbox || self.mark_read
    }

    /// The suggestion kind that names it best (a label first).
    pub fn kind(&self) -> SuggestionKind {
        match (self.label.is_some(), self.skip_inbox, self.mark_read) {
            (true, _, _) => SuggestionKind::AutoLabel,
            (false, true, true) => SuggestionKind::AutoArchive,
            (false, true, false) => SuggestionKind::SkipInbox,
            _ => SuggestionKind::MarkRead,
        }
    }

    /// The rule's action, with the label's id.
    pub fn action(&self, label: Option<LabelId>) -> FilterAction {
        let mut remove = Vec::new();
        if self.skip_inbox {
            remove.push(LabelId::new(system_labels::INBOX));
        }
        if self.mark_read {
            remove.push(LabelId::new(system_labels::UNREAD));
        }
        FilterAction {
            add_label_ids: label.into_iter().collect(),
            remove_label_ids: remove,
            ..Default::default()
        }
    }
}

/// What the user's words become: one of these, nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A revised rule for new mail from the suggestion's sender.
    Rule(RulePlan),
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
// Describing a suggestion and a rule
// ---------------------------------------------------------------------------

/// "noreply@waymo.com" or "anyone at waymo.com".
pub fn who(s: &Suggestion) -> String {
    if s.target.contains('@') {
        s.target.clone()
    } else {
        format!("anyone at {}", s.target)
    }
}

/// Whether `s` stands in for an instruction not tied to a suggestion.
pub fn is_free(s: &Suggestion) -> bool {
    s.id.starts_with(FREE_PREFIX)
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
        SuggestionKind::StopRule => {
            format!("stopping {}", s.label_name.as_deref().unwrap_or("its rule"))
        }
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
        SuggestionKind::StopRule => format!(
            "stopping {}",
            s.label_name.as_deref().unwrap_or("this rule")
        ),
    }
}

/// What a rule does, as a gerund phrase: "labelling mail from X as Rides
/// and marking it read", "archiving mail from anyone at uber.com whose
/// subject mentions receipt as it arrives".
pub fn phrase(
    who: &str,
    conditions: &RuleConditions,
    label: Option<&str>,
    skip_inbox: bool,
    mark_read: bool,
) -> String {
    let mail = format!("mail from {who}{}", conditions.describe());
    match label {
        Some(label) => {
            let then = match (skip_inbox, mark_read) {
                (true, true) => " and archiving it",
                (true, false) => " and keeping it out of the Inbox",
                (false, true) => " and marking it read",
                (false, false) => "",
            };
            format!("labelling {mail} as {label}{then}")
        }
        None => match (skip_inbox, mark_read) {
            (true, true) => format!("archiving {mail} as it arrives"),
            (true, false) => format!("keeping {mail} out of the Inbox"),
            _ => format!("marking {mail} as read"),
        },
    }
}

/// [`phrase`] for a stored rule (`label`: the name of the label it adds).
pub fn rule_phrase(rule: &LearnedRule, label: Option<&str>) -> String {
    let removes = |id: &str| {
        rule.action
            .remove_label_ids
            .iter()
            .any(|l| l.as_str() == id)
    };
    let label = (!rule.action.add_label_ids.is_empty()).then(|| label.unwrap_or("its label"));
    phrase(
        &rule.matcher.describe(),
        &rule.conditions,
        label,
        removes(system_labels::INBOX),
        removes(system_labels::UNREAD),
    )
}

/// "Done: labelling mail from X as Rides" (a single-action rule, a VIP, an
/// unsubscribe; a rule made from words says [`rule_phrase`]).
pub fn done_line(kind: SuggestionKind, s: &Suggestion, label: Option<&str>) -> String {
    let who = who(s);
    let none = RuleConditions::default();
    match kind {
        SuggestionKind::AutoLabel => format!(
            "Done: {}",
            phrase(
                &who,
                &none,
                Some(label.unwrap_or("its label")),
                false,
                false
            )
        ),
        SuggestionKind::AutoArchive => format!("Done: {}", phrase(&who, &none, None, true, true)),
        SuggestionKind::SkipInbox => format!("Done: {}", phrase(&who, &none, None, true, false)),
        SuggestionKind::MarkRead => format!("Done: {}", phrase(&who, &none, None, false, true)),
        SuggestionKind::Vip => format!("Done: {who} is a VIP"),
        SuggestionKind::Unsubscribe => format!("Done: unsubscribing from {who}"),
        SuggestionKind::StopRule => format!("Done: {}", short(s)),
    }
}

/// The suggestion's facts for Roder (untrusted: sender, label, reason).
pub fn facts(s: &Suggestion) -> String {
    if is_free(s) {
        return format!(
            "kind: none (no suggestion: the user is telling RumoMail a rule of their own)\n\
             sender: {}\n",
            s.target
        );
    }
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
// Addresses and domains in the words
// ---------------------------------------------------------------------------

/// An address or a domain the user typed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Found {
    /// Lower case.
    text: String,
    start: usize,
    end: usize,
}

impl Found {
    fn is_address(&self) -> bool {
        self.text.contains('@')
    }
}

/// The placeholder a [`Found`] is replaced by before the words are read.
const MASK: &str = "addrzq";

fn looks_like_domain(text: &str) -> bool {
    let labels: Vec<&str> = text.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                && !l.starts_with('-')
                && !l.ends_with('-')
        })
        && labels
            .last()
            .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
}

fn looks_like_address(text: &str) -> bool {
    text.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty()
            && local
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._%+-".contains(c))
            && looks_like_domain(domain)
    })
}

/// The addresses and domains in `text`, in order.
fn find_addresses(text: &str) -> Vec<Found> {
    let mut out = Vec::new();
    let mut at = 0;
    for token in text.split_inclusive(char::is_whitespace) {
        let start_of_token = at;
        at += token.len();
        let trimmed_start = token.len() - token.trim_start_matches(is_wrapper).len();
        let core = token.trim_matches(|c: char| c.is_whitespace() || is_wrapper(c));
        if core.is_empty() {
            continue;
        }
        let lower = core.to_ascii_lowercase();
        if looks_like_address(&lower) || looks_like_domain(&lower) {
            let start = start_of_token + trimmed_start;
            out.push(Found {
                text: lower,
                start,
                end: start + core.len(),
            });
        }
    }
    out
}

fn is_wrapper(c: char) -> bool {
    matches!(
        c,
        '"' | '\''
            | '“'
            | '”'
            | '‘'
            | '’'
            | '('
            | ')'
            | '<'
            | '>'
            | ','
            | ';'
            | ':'
            | '!'
            | '?'
            | '.'
            | '['
            | ']'
    )
}

/// `text` with every address and domain replaced by a placeholder word
/// (`addrzq0`, `addrzq1`, …), and what they were.
fn mask(text: &str) -> (String, Vec<Found>) {
    let found = find_addresses(text);
    let mut out = String::new();
    let mut last = 0;
    for (i, f) in found.iter().enumerate() {
        out.push_str(&text[last..f.start]);
        out.push_str(&format!("{MASK}{i}"));
        last = f.end;
    }
    out.push_str(&text[last..]);
    (out, found)
}

fn masked_index(word: &str) -> Option<usize> {
    word.strip_prefix(MASK)?.parse().ok()
}

/// The sender a free instruction is about: an address or a domain in the
/// words (one after "from" first; never the one it is "sent to"), else a
/// word that is the first part of a known sender domain ("substack" for
/// `substack.com`).
pub fn find_target(instruction: &str, known_domains: &[String]) -> Option<String> {
    let (masked, found) = mask(instruction);
    let clauses: Vec<Clause<'_>> = clauses(&masked)
        .into_iter()
        .map(|w| Clause::new(&masked, w))
        .collect();
    let mut recipients = Vec::new();
    let mut after_from = None;
    for c in &clauses {
        for (i, w) in c.lower.iter().enumerate() {
            let Some(n) = masked_index(w) else {
                continue;
            };
            // The nearest of "to" / "from" in the three words before.
            let nearest = c.lower[i.saturating_sub(3)..i]
                .iter()
                .rev()
                .find(|b| matches!(b.as_str(), "to" | "from" | "at"));
            match nearest.map(String::as_str) {
                Some("to") => recipients.push(n),
                Some(_) if after_from.is_none() => after_from = Some(n),
                _ => {}
            }
        }
    }
    if let Some(n) = after_from {
        return Some(found[n].text.clone());
    }
    if let Some(f) = found
        .iter()
        .enumerate()
        .find(|(i, _)| !recipients.contains(i))
    {
        return Some(f.1.text.clone());
    }
    // A word that names a known sender domain.
    let words: Vec<String> = instruction
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_lowercase)
        .collect();
    // Its name: the part before the top-level domain ("substack" in
    // `mail.substack.com`); the shortest such domain wins.
    let mut best: Option<&String> = None;
    for domain in known_domains {
        let parts: Vec<&str> = domain.split('.').collect();
        let Some(name) = parts.len().checked_sub(2).map(|i| parts[i]) else {
            continue;
        };
        if name.len() >= 3
            && words.iter().any(|w| w == name)
            && best.is_none_or(|b| domain.len() < b.len())
        {
            best = Some(domain);
        }
    }
    best.cloned()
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
    "always",
];
/// Words after a label's name that are not part of it.
const LABEL_TAIL: &[&str] = &[
    "instead", "please", "thanks", "label", "folder", "then", "too",
];
/// Words that end a label's name when it is not an existing label
/// ("label them Rides only when the subject says receipt").
const LABEL_STOP: &[&str] = &[
    "only", "when", "if", "whose", "where", "sent", "from", "unless", "except", "that",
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
/// Words saying the instruction covers the mail the user already has.
const EXISTING_WORDS: &[&str] = &[
    "these", "them", "those", "existing", "already", "old", "past", "previous",
];
/// Words after "subject" that introduce what it must contain.
const SUBJECT_VERBS: &[&str] = &[
    "says", "say", "contains", "contain", "has", "have", "mentions", "mention", "includes",
    "include", "is", "matches", "reads", "with", "like",
];
/// Words that end a subject phrase.
const PHRASE_STOP: &[&str] = &[
    "and", "then", "as", "please", "instead", "from", "sent", "label", "archive", "mark", "skip",
    "keep", "move", "put", "tag", "file", "mute", "them", "these", "it", "only", "when", "if",
    "ones", "emails", "email", "mails", "mail", "messages", "in", "to", "too",
];
/// Words after "only" that do not start a subject phrase.
const ONLY_SKIP: &[&str] = &[
    "label", "labels", "archive", "mark", "skip", "keep", "move", "put", "tag", "file", "mute",
    "for", "from", "to", "them", "these", "it", "this", "that", "when", "if", "where", "whose",
    "sent", "once", "one", "suggest", "do", "if", "after",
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

    /// The words from `from` to `to` (inclusive), as typed.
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

fn unquote(text: &str) -> String {
    text.trim_matches(|ch: char| matches!(ch, '"' | '\'' | '“' | '”' | '‘' | '’'))
        .trim()
        .to_owned()
}

/// The label a label verb at `at` names, as typed: the longest reading
/// first (everything up to "and"), then one cut at a condition word.
fn label_after(c: &Clause<'_>, at: usize) -> Vec<String> {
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
            return Vec::new();
        }
    }
    // "label mail from X as Rides": skip to the name after "as".
    if let Some(from) = (i..c.lower.len()).find(|k| c.lower[*k] == "from")
        && let Some(as_at) = (from..c.lower.len()).find(|k| c.lower[*k] == "as")
    {
        i = as_at + 1;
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
    let mut out = Vec::new();
    let mut push = |end: usize| {
        if end <= i {
            return;
        }
        let name = unquote(c.span(i, end - 1));
        let lower = name.to_lowercase();
        if name.is_empty()
            || matches!(lower.as_str(), "inbox" | "the inbox" | "my inbox")
            || name.contains(MASK)
        {
            return;
        }
        if !out.contains(&name) {
            out.push(name);
        }
    };
    push(end);
    if let Some(stop) = (i..end).find(|k| {
        LABEL_STOP.contains(&c.lower[*k].as_str()) || masked_index(&c.lower[*k]).is_some()
    }) {
        push(stop);
    }
    out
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

/// The label the words name (the longest reading that is an existing
/// label, else the shortest as a new one the user asked for), or why not.
fn label_choice(
    names: &[String],
    instruction: &str,
    labels: &[(LabelId, String)],
) -> std::result::Result<LabelChoice, String> {
    for name in names {
        if let Some((id, n)) = find_label(labels, name) {
            return Ok(LabelChoice::Existing {
                id: id.clone(),
                name: n.clone(),
            });
        }
    }
    let name = clean_line(names.last().map_or("", String::as_str), LABEL_MAX_CHARS);
    if asks_for_new_label(&instruction.to_lowercase()) && valid_new_label(&name) {
        return Ok(LabelChoice::New(name));
    }
    Err(format!(
        "There is no label called “{name}” yet. Say “new label {name}” to create it."
    ))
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

/// "receipts" → "receipt" (so the subject "Your receipt" matches too).
fn singular(word: &str) -> String {
    let w = word.to_lowercase();
    if w.chars().count() > 3
        && w.ends_with('s')
        && !w.ends_with("ss")
        && !w.ends_with("us")
        && !w.ends_with("is")
        && w != "news"
    {
        w[..w.len() - 1].to_owned()
    } else {
        w
    }
}

/// Words from `from` until a stop word, split on "or", as typed.
fn phrases_from(c: &Clause<'_>, from: usize, singularize: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = from;
    let mut k = from;
    let flush = |out: &mut Vec<String>, a: usize, b: usize| {
        if b > a {
            let words: Vec<String> = (a..b)
                .map(|j| {
                    let w = unquote(c.span(j, j));
                    if singularize {
                        singular(&w)
                    } else {
                        w.to_lowercase()
                    }
                })
                .filter(|w| !w.is_empty())
                .collect();
            if !words.is_empty() {
                out.push(words.join(" "));
            }
        }
    };
    while k < c.lower.len() {
        let w = c.lower[k].as_str();
        if w == "or" {
            flush(&mut out, start, k);
            start = k + 1;
        } else if PHRASE_STOP.contains(&w) || masked_index(w).is_some() || w == "the" && k == start
        {
            if w == "the" {
                start = k + 1;
            } else {
                break;
            }
        }
        k += 1;
    }
    flush(&mut out, start, k);
    out
}

/// What the subject must mention: "when the subject says X", "subject
/// contains X or Y", "with X in the subject", "only (the) X (ones)".
fn subject_words(clauses: &[Clause<'_>]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in clauses {
        for (i, w) in c.lower.iter().enumerate() {
            if matches!(w.as_str(), "subject" | "subjects" | "subject's" | "title")
                && let Some(next) = c.lower.get(i + 1)
                && SUBJECT_VERBS.contains(&next.as_str())
            {
                out.extend(phrases_from(c, i + 2, false));
            }
        }
        if let Some(j) = c.phrase(&["in", "the", "subject"])
            && let Some(k) = (0..j)
                .rev()
                .find(|k| matches!(c.lower[*k].as_str(), "with" | "has" | "have" | "mentioning"))
        {
            out.extend(phrases_from(c, k + 1, false));
        }
        if let Some(i) = c.find(&["only"], 0) {
            let mut k = i + 1;
            while c
                .lower
                .get(k)
                .is_some_and(|w| matches!(w.as_str(), "the" | "those" | "for"))
            {
                k += 1;
            }
            match c.lower.get(k).map(String::as_str) {
                Some("ones" | "emails" | "mails" | "messages" | "mail") => {
                    if let Some(a) = c.find(&["about", "mentioning", "with", "for", "on"], k + 1)
                        && a <= k + 1
                    {
                        out.extend(phrases_from(c, a + 1, true));
                    }
                }
                Some(w) if !ONLY_SKIP.contains(&w) && masked_index(w).is_none() => {
                    out.extend(phrases_from(c, k, true));
                }
                _ => {}
            }
        }
    }
    let mut words: Vec<String> = Vec::new();
    for w in out {
        let w = clean_line(&w, RULE_SUBJECT_WORD_MAX_CHARS).to_lowercase();
        if !w.is_empty() && !words.contains(&w) {
            words.push(w);
        }
    }
    words.truncate(RULE_SUBJECT_WORDS_MAX);
    words
}

/// The alias the mail must be sent to: an address after "to" ("sent to
/// me+rides@example.com", "to my alias x@y.com").
fn sent_to(clauses: &[Clause<'_>], found: &[Found]) -> Option<String> {
    for c in clauses {
        for (i, w) in c.lower.iter().enumerate() {
            if let Some(n) = masked_index(w)
                && found.get(n).is_some_and(Found::is_address)
                && c.lower[i.saturating_sub(3)..i]
                    .iter()
                    .rev()
                    .find(|b| matches!(b.as_str(), "to" | "from" | "at"))
                    .is_some_and(|b| b == "to")
            {
                return Some(found[n].text.clone());
            }
        }
    }
    None
}

/// The common phrasings, without AI. `None`: not understood.
pub fn parse(instruction: &str, s: &Suggestion, labels: &[(LabelId, String)]) -> Option<Outcome> {
    let text = instruction.trim();
    if text.is_empty() {
        return None;
    }
    let (masked, found) = mask(text);
    let lower_all = masked.to_lowercase().replace('’', "'");
    let clauses: Vec<Clause<'_>> = clauses(&masked)
        .into_iter()
        .map(|w| Clause::new(&masked, w))
        .collect();
    let outcome = (|| {
        let mut plan = RulePlan::default();
        // 1. A label, named.
        for c in &clauses {
            if let Some(at) = c.positive(LABEL_VERBS) {
                let names = label_after(c, at);
                if !names.is_empty() {
                    match label_choice(&names, text, labels) {
                        Ok(choice) => plan.label = Some(choice),
                        Err(why) => return Some(Outcome::Cannot { why }),
                    }
                    break;
                }
            }
        }
        if plan.label.is_none() {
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
        }
        // 3. Out of the Inbox; kept in it.
        let mut keeps_in_inbox = false;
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
                    plan.skip_inbox = true;
                }
            } else if c.has("inbox")
                && c.positive(&["keep", "leave", "stay", "leaving", "keeping"])
                    .is_some()
            {
                keeps_in_inbox = true;
            }
        }
        // 4. Mark read.
        for c in &clauses {
            if let Some(at) = c.positive(&["mark", "marked", "marking"])
                && c.find(&["read"], at + 1).is_some_and(|r| r <= at + 6)
            {
                plan.mark_read = true;
            }
        }
        // 5. Archive; mute (= archive: out of the Inbox, read).
        if clauses.iter().any(|c| {
            c.positive(&[
                "archive",
                "archived",
                "archiving",
                "mute",
                "muted",
                "silence",
            ])
            .is_some()
        }) {
            plan.skip_inbox = true;
            plan.mark_read = true;
        }
        let conditions = RuleConditions {
            subject_any: subject_words(&clauses),
            to: sent_to(&clauses, &found),
        }
        .normalized()
        .unwrap_or_default();
        // Only narrowing what was suggested: "only the receipts ones".
        if !plan.does_something()
            && !conditions.is_empty()
            && !is_free(s)
            && matches!(
                s.kind,
                SuggestionKind::AutoArchive
                    | SuggestionKind::AutoLabel
                    | SuggestionKind::SkipInbox
                    | SuggestionKind::MarkRead
                    | SuggestionKind::StopRule
            )
        {
            plan.inherit = true;
        }
        if plan.does_something() || plan.inherit {
            if plan.skip_inbox && keeps_in_inbox {
                return Some(Outcome::Cannot {
                    why: "That both keeps them in the Inbox and takes them out of it. Which one?"
                        .into(),
                });
            }
            plan.conditions = conditions;
            plan.existing = clauses.iter().any(|c| c.positive(EXISTING_WORDS).is_some());
            return Some(Outcome::Rule(plan));
        }
        // 6. VIP.
        if clauses
            .iter()
            .any(|c| c.positive(&["vip", "vips"]).is_some())
        {
            return Some(Outcome::Vip);
        }
        // 7. Leave things as they are.
        let everything = ["anything", "nothing", "any suggestion", "no suggestion"]
            .iter()
            .any(|p| lower_all.contains(p));
        for c in &clauses {
            let keep = c
                .positive(&["keep", "keeping", "leave", "leaving", "stay", "ignore"])
                .is_some()
                || [
                    "as is",
                    "no thanks",
                    "never mind",
                    "nevermind",
                    "not now",
                    "not interested",
                ]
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
                    "mute",
                ])
                // Only a refusal: "no", "nope", "stop", "never", "don't".
                || refusal(c);
            if keep && s.kind == SuggestionKind::StopRule && refusal(c) {
                // "stop", "no": ambiguous about a rule that is already
                // in question.
                return Some(Outcome::Cannot {
                    why: "Press Accept to stop the rule, or say what it should do instead.".into(),
                });
            }
            if keep {
                return Some(Outcome::Keep { everything });
            }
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
        Outcome::Unsubscribe if s.kind != SuggestionKind::Unsubscribe || is_free(s) => {
            Outcome::Cannot {
                why: format!(
                    "RumoMail never unsubscribes by itself. Open a message from {} and use Unsubscribe there.",
                    s.target
                ),
            }
        }
        Outcome::Unsubscribe if s.example.is_none() => Outcome::Cannot {
            why: "RumoMail has no message from this list to unsubscribe with.".into(),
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

#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum AnswerAction {
    Label,
    Archive,
    SkipInbox,
    MarkRead,
    Mute,
}

/// The closed set, exactly (`AiTask::SuggestionFeedback`'s schema).
#[derive(Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum Answer {
    Rule {
        actions: Vec<AnswerAction>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        new_label: bool,
        #[serde(default)]
        subject_contains: Vec<String>,
        #[serde(default)]
        sent_to: Option<String>,
        #[serde(default)]
        existing: bool,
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

/// The actions, as one plan's effects; `Err` on a repeat or an overlap
/// ("archive" with "skip_inbox": archiving already skips the Inbox).
fn effects(actions: &[AnswerAction]) -> std::result::Result<(bool, bool, bool), String> {
    if actions.is_empty() {
        return Err("a rule without an action".into());
    }
    let (mut label, mut skip, mut read) = (false, false, false);
    for (i, a) in actions.iter().enumerate() {
        if actions[..i].contains(a) {
            return Err("the same action twice".into());
        }
        let (l, s, r) = match a {
            AnswerAction::Label => (true, false, false),
            AnswerAction::SkipInbox => (false, true, false),
            AnswerAction::MarkRead => (false, false, true),
            AnswerAction::Archive | AnswerAction::Mute => (false, true, true),
        };
        if (l && label) || (s && skip) || (r && read) {
            return Err("actions that overlap or contradict each other".into());
        }
        label |= l;
        skip |= s;
        read |= r;
    }
    Ok((label, skip, read))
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
    let typed = instruction.to_lowercase();
    let outcome = match answer {
        Answer::Rule {
            actions,
            label,
            new_label,
            subject_contains,
            sent_to,
            existing,
        } => {
            let (labels_it, skip_inbox, mark_read) = effects(&actions)?;
            let label = label.map(|l| l.trim().to_owned()).filter(|l| !l.is_empty());
            // Narrowing: only words the user typed.
            if subject_contains.len() > RULE_SUBJECT_WORDS_MAX {
                return Err("too many subject words".into());
            }
            let mut subject_any = Vec::new();
            for w in &subject_contains {
                let w = clean_line(w, RULE_SUBJECT_WORD_MAX_CHARS + 1).to_lowercase();
                if w.is_empty() || !typed.contains(&w) {
                    return Err("a subject word the user did not type".into());
                }
                subject_any.push(w);
            }
            let to = sent_to
                .map(|t| t.trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty());
            if let Some(to) = &to
                && (!typed.contains(to.as_str()) || !looks_like_address(to))
            {
                return Err("an alias the user did not type".into());
            }
            let conditions = RuleConditions { subject_any, to }
                .normalized()
                .map_err(|e| e.to_string())?;
            let mut plan = RulePlan {
                label: None,
                skip_inbox,
                mark_read,
                conditions,
                existing,
                inherit: false,
            };
            match (labels_it, label) {
                (true, None) => return Err("a label rule without a label".into()),
                (true, Some(name)) => {
                    if let Some((id, n)) = find_label(labels, &name) {
                        plan.label = Some(LabelChoice::Existing {
                            id: id.clone(),
                            name: n.clone(),
                        });
                    } else if new_label {
                        // Only a name the user typed themselves, as typed.
                        let at = typed
                            .find(&name.to_lowercase())
                            .filter(|at| instruction.is_char_boundary(*at))
                            .ok_or("a new label the user did not name")?;
                        let end = (at + name.len()).min(instruction.len());
                        if !instruction.is_char_boundary(end) {
                            return Err("a new label the user did not name".into());
                        }
                        let typed_name = clean_line(&instruction[at..end], LABEL_MAX_CHARS);
                        if !valid_new_label(&typed_name) {
                            return Err("not a usable label name".into());
                        }
                        plan.label = Some(LabelChoice::New(typed_name));
                    } else {
                        // Unknown, and no new label asked for: ask.
                        return Ok(Outcome::Cannot {
                            why: label_choice(&[name], "", labels).err().unwrap_or_default(),
                        });
                    }
                }
                (false, Some(_)) => return Err("a label on a rule that does not label".into()),
                (false, None) => {}
            }
            Outcome::Rule(plan)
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
        None if is_free(s) => Decision {
            outcome: Outcome::Cannot {
                why: "RumoMail didn't understand that. Try “label mail from uber.com as Rides” \
                      or “stop suggesting anything about substack.com”."
                    .into(),
            },
            by: DecidedBy::NotUnderstood,
            roder_error,
        },
        None => Decision {
            outcome: Outcome::Keep { everything: false },
            by: DecidedBy::NotUnderstood,
            roder_error,
        },
    }
}

/// The stand-in suggestion for an instruction not tied to one: its sender
/// and account. Never stored; [`Apply::apply`] treats it as such.
pub fn free_subject(account: AccountId, target: &str, now: Timestamp) -> Suggestion {
    let target = target.trim().to_ascii_lowercase();
    Suggestion {
        id: format!("{FREE_PREFIX}{}:{target}:{}", account.0, now.0),
        kind: SuggestionKind::AutoLabel,
        account: Some(account),
        target,
        label: None,
        label_name: None,
        reason: String::new(),
        confidence: 1.0,
        evidence: 0,
        state: SuggestionState::Open,
        origin: SuggestionOrigin::User,
        created_at: now,
        updated_at: now,
        example: None,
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
    /// The suggestion it answered (or the free instruction's id).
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

/// The kinds a free "stop suggesting …" covers, from its words (empty:
/// every kind).
fn kinds_named(instruction: &str) -> Vec<SuggestionKind> {
    let lower = instruction.to_lowercase();
    let mut kinds = Vec::new();
    if lower.contains("unsubscrib") || lower.contains("newsletter") {
        kinds.push(SuggestionKind::Unsubscribe);
    }
    if lower.contains("archiv") || lower.contains("inbox") || lower.contains("read") {
        kinds.extend(family(SuggestionKind::AutoArchive));
    }
    if lower.contains("label") || lower.contains("tag") {
        kinds.push(SuggestionKind::AutoLabel);
    }
    if lower.contains("vip") {
        kinds.push(SuggestionKind::Vip);
    }
    kinds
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
    let domain = target.rsplit_once('@').map_or(target.as_str(), |(_, d)| d);
    prefs.iter().any(|p| {
        let same_account = p.account.is_none() || account.is_none() || p.account == account;
        let covers = p.target == target
            || (!p.target.contains('@')
                && (domain == p.target || domain.ends_with(&format!(".{}", p.target))));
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
    /// The rule made, for applying it to the mail the user already has.
    pub rule: Option<LearnedRule>,
    /// The words asked for that too ("label these…").
    pub existing: bool,
    /// A free instruction named no sender: the line asks for one.
    pub needs_sender: bool,
}

impl Applied {
    fn line(line: impl Into<String>) -> Self {
        Self {
            line: line.into(),
            undo: None,
            resolved: false,
            unsubscribed: None,
            rule: None,
            existing: false,
            needs_sender: false,
        }
    }

    /// RumoMail asks which sender a free instruction is about.
    pub fn ask_sender() -> Self {
        Self {
            needs_sender: true,
            ..Self::line(ASK_SENDER)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Undo {
    /// The revised suggestion's id.
    Revision(String),
    /// The original suggestion's id (or the free instruction's).
    Preference(String),
    /// An accepted suggestion's id (its rule goes, it is open again).
    Accept(String),
}

/// What a revised suggestion replaced.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Revision {
    /// `None` for a free instruction.
    original: Option<Suggestion>,
    /// The rule a "stop this rule?" suggestion was about, replaced by the
    /// revised one.
    #[serde(default)]
    replaced: Option<LearnedRule>,
}

/// What applying needs.
pub struct Apply<'a, A: Actions + ?Sized> {
    pub service: &'a A,
    pub learn: &'a dyn LearningStore,
    /// The account's user labels (to name a rule's label).
    pub labels: &'a [(LabelId, String)],
    pub memory: Option<&'a Memory>,
    pub sink: Option<&'a dyn ActivitySink>,
    /// "Learn from what I do" is on: the instruction goes in the log.
    pub record: bool,
    pub source: ActivitySource,
    pub now: Timestamp,
}

fn matcher_for(target: &str) -> RuleMatch {
    let target = target.to_ascii_lowercase();
    if target.contains('@') {
        RuleMatch::Sender(target)
    } else {
        RuleMatch::Domain(target)
    }
}

/// A short, stable tag for a narrowed rule's suggestion id.
fn conditions_tag(c: &RuleConditions) -> String {
    let mut tag = String::new();
    if !c.subject_any.is_empty() {
        tag.push_str(&format!("subject={}", c.subject_any.join("+")));
    }
    if let Some(to) = &c.to {
        if !tag.is_empty() {
            tag.push(';');
        }
        tag.push_str(&format!("to={to}"));
    }
    tag
}

impl<A: Actions + ?Sized> Apply<'_, A> {
    /// Do what the decision says to `s` (an open suggestion, or a
    /// [`free_subject`]). Blocking.
    pub fn apply(&self, s: &Suggestion, instruction: &str, decision: &Decision) -> Result<Applied> {
        let instruction = cut_chars(instruction, INSTRUCTION_MAX_CHARS);
        let applied = match &decision.outcome {
            Outcome::Rule(plan) => self.revise(s, &instruction, plan)?,
            Outcome::Vip => self.revise_vip(s, &instruction)?,
            Outcome::Unsubscribe => {
                if is_free(s) {
                    return Err(Error::Invalid(
                        "RumoMail never unsubscribes by itself".into(),
                    ));
                }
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
                    resolved: true,
                    unsubscribed: Some(outcome.clone()),
                    ..Applied::line(match &outcome {
                        UnsubscribeOutcome::OpenPage { .. } => {
                            format!("Opening the unsubscribe page of {}", s.target)
                        }
                        _ => format!("Done: unsubscribed from {}", s.target),
                    })
                }
            }
            Outcome::Keep { everything } => self.keep(s, &instruction, *everything, decision.by)?,
            Outcome::Cannot { why } => {
                if is_free(s) && decision.by == DecidedBy::NotUnderstood {
                    Applied::line(why.clone())
                } else {
                    Applied::line(format!("RumoMail can't do that: {why}"))
                }
            }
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
    fn commit(
        &self,
        s: &Suggestion,
        revised: &Suggestion,
        replaced: Option<LearnedRule>,
    ) -> Result<()> {
        let original = (!is_free(s)).then(|| s.clone());
        if let Some(original) = &original {
            let mut answered = original.clone();
            answered.state = SuggestionState::Revised;
            answered.updated_at = self.now;
            self.learn.upsert_suggestion(&answered)?;
        }
        self.learn.upsert_suggestion(revised)?;
        let json = serde_json::to_string(&Revision { original, replaced })
            .map_err(|e| Error::Invalid(e.to_string()))?;
        self.learn
            .set_learn_state(&format!("{STATE_REVISION}{}", revised.id), &json)
    }

    /// The rule a "stop this rule?" suggestion is about: removed, to be
    /// replaced by the revised one.
    fn take_stopped_rule(&self, s: &Suggestion) -> Result<Option<LearnedRule>> {
        let Some(id) = s.stopped_rule() else {
            return Ok(None);
        };
        let Some(rule) = self.learn.list_rules()?.into_iter().find(|r| r.id == id) else {
            return Ok(None);
        };
        self.learn.delete_rule(id)?;
        stats::forget(self.learn, id)?;
        Ok(Some(rule))
    }

    /// A plan that only narrows: what the suggestion (or the rule a "stop
    /// this rule?" is about) does, narrowed.
    fn inherited(&self, s: &Suggestion, plan: &RulePlan) -> Result<RulePlan> {
        if !plan.inherit {
            return Ok(plan.clone());
        }
        let mut p = RulePlan {
            inherit: false,
            ..plan.clone()
        };
        match s.kind {
            SuggestionKind::AutoArchive => (p.skip_inbox, p.mark_read) = (true, true),
            SuggestionKind::SkipInbox => p.skip_inbox = true,
            SuggestionKind::MarkRead => p.mark_read = true,
            SuggestionKind::AutoLabel => {
                let id = s
                    .label
                    .clone()
                    .ok_or_else(|| Error::Invalid("which label?".into()))?;
                p.label = Some(LabelChoice::Existing {
                    name: s
                        .label_name
                        .clone()
                        .or_else(|| self.label_name(&id))
                        .unwrap_or_else(|| id.as_str().to_owned()),
                    id,
                });
            }
            SuggestionKind::StopRule => {
                let rule = s
                    .stopped_rule()
                    .and_then(|id| {
                        self.learn
                            .list_rules()
                            .ok()?
                            .into_iter()
                            .find(|r| r.id == id)
                    })
                    .ok_or_else(|| Error::NotFound("that rule is gone".into()))?;
                let removes = |id: &str| {
                    rule.action
                        .remove_label_ids
                        .iter()
                        .any(|l| l.as_str() == id)
                };
                p.skip_inbox = removes(system_labels::INBOX);
                p.mark_read = removes(system_labels::UNREAD);
                if let Some(id) = rule.action.add_label_ids.first() {
                    p.label = Some(LabelChoice::Existing {
                        name: self
                            .label_name(id)
                            .unwrap_or_else(|| id.as_str().to_owned()),
                        id: id.clone(),
                    });
                }
            }
            _ => return Err(Error::Invalid("this cannot become a rule".into())),
        }
        Ok(p)
    }

    fn label_name(&self, id: &LabelId) -> Option<String> {
        self.labels
            .iter()
            .find(|(l, _)| l == id)
            .map(|(_, n)| n.clone())
    }

    fn revise(&self, s: &Suggestion, instruction: &str, plan: &RulePlan) -> Result<Applied> {
        let account = s
            .account
            .ok_or_else(|| Error::Invalid("this suggestion has no account".into()))?;
        let plan = &self.inherited(s, plan)?;
        if !plan.does_something() {
            return Err(Error::Invalid("this cannot become a rule".into()));
        }
        let conditions = plan.conditions.normalized()?;
        let mut revised = self.revised(s, instruction, plan.kind());
        let label_id = match &plan.label {
            None => None,
            Some(LabelChoice::Existing { id, .. }) => Some(id.clone()),
            Some(LabelChoice::New(name)) => Some(self.service.create_label(account, name)?),
        };
        let key = Suggestion::key(revised.kind, s.account, &s.target, label_id.as_ref());
        revised.id = if conditions.is_empty() {
            key
        } else {
            format!("{key}~{}", conditions_tag(&conditions))
        };
        revised.label = label_id.clone();
        revised.label_name = plan.label.as_ref().map(|l| l.name().to_owned());
        let mut rule = LearnedRule {
            id: 0,
            account,
            matcher: matcher_for(&s.target),
            conditions,
            action: plan.action(label_id),
            origin: RuleOrigin::Accepted,
            suggestion: Some(revised.id.clone()),
            created_at: self.now,
        };
        rule.validate()?;
        let replaced = self.take_stopped_rule(s)?;
        self.commit(s, &revised, replaced)?;
        rule.id = self.learn.add_rule(&rule)?;
        Ok(Applied {
            undo: Some(Undo::Revision(revised.id.clone())),
            resolved: true,
            existing: plan.existing,
            rule: Some(rule.clone()),
            ..Applied::line(format!(
                "Done: {}",
                rule_phrase(&rule, revised.label_name.as_deref())
            ))
        })
    }

    fn revise_vip(&self, s: &Suggestion, instruction: &str) -> Result<Applied> {
        let revised = self.revised(s, instruction, SuggestionKind::Vip);
        self.service.set_vip(&s.target, true)?;
        self.commit(s, &revised, None)?;
        Ok(Applied {
            undo: Some(Undo::Revision(revised.id)),
            resolved: true,
            ..Applied::line(done_line(SuggestionKind::Vip, s, None))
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
        let day = rumomail_learn_day(self.now);
        let said = clean_line(instruction, 120).replace(['“', '”'], "\"");
        let free = is_free(s);
        let kinds = if free {
            if everything {
                Vec::new()
            } else {
                kinds_named(instruction)
            }
        } else if everything {
            Vec::new()
        } else {
            family(s.kind)
        };
        let line = if free {
            if kinds.is_empty() {
                format!("{who}: no suggestions about this sender; the user said “{said}” ({day}).")
            } else {
                format!("{who}: the user said “{said}” ({day}). Don't suggest that.")
            }
        } else if by == DecidedBy::NotUnderstood {
            format!(
                "{who}: when RumoMail suggested {}, the user said “{said}” ({day}). Don't suggest it again.",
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
            kinds: kinds.clone(),
            suggestion: s.id.clone(),
            line: line.clone(),
            at: self.now,
        });
        save_preferences(self.learn, &prefs)?;
        if !free {
            // "Keep" on "stop this rule?": the rule stays, running again.
            rules::dismiss(self.learn, s, self.now)?;
        }
        if let Some(memory) = self.memory {
            let text = memory::add_preference(&memory.read(memory::USER_MD), &line);
            if let Err(error) = memory.write(memory::USER_MD, &text) {
                tracing::warn!(%error, "could not write USER.md");
            }
        }
        Ok(Applied {
            undo: Some(Undo::Preference(s.id.clone())),
            resolved: true,
            ..Applied::line(match (free, by, everything || kinds.is_empty()) {
                (true, _, true) => format!("Noted — no more suggestions about {who}"),
                (true, _, false) => format!("Noted — RumoMail won't suggest that about {who}"),
                (false, DecidedBy::NotUnderstood, _) => {
                    "Noted — RumoMail won't suggest this again".into()
                }
                (false, _, _) if everything => format!("Noted — no more suggestions about {who}"),
                (false, _, _) if s.kind == SuggestionKind::StopRule => {
                    "Noted — the rule keeps running".into()
                }
                (false, _, _) => format!("Noted — RumoMail won't suggest {} again", short(s)),
            })
        })
    }
}

fn rumomail_learn_day(now: Timestamp) -> String {
    crate::schedule::local(now).format("%Y-%m-%d").to_string()
}

fn revision(learn: &dyn LearningStore, revised_id: &str) -> Option<Revision> {
    learn
        .learn_state(&format!("{STATE_REVISION}{revised_id}"))
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
}

/// Undo a revision: the rule goes (with the labels it added and what it
/// did to existing mail), a VIP is not one any more, the original
/// suggestion is open again (and a rule it replaced is back, paused).
/// Returns the conversations changed back.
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
    if let Some(Revision {
        original: Some(mut original),
        replaced,
    }) = revision(learn, &revised.id)
    {
        if let Some(mut rule) = replaced {
            // The rule "stop this rule?" was about, back as it was and
            // still waiting for an answer.
            rule.id = 0;
            rule.id = learn.add_rule(&rule)?;
            stats::set_paused(learn, rule.id, true)?;
            learn.delete_suggestion(&original.id)?;
            original.id = crate::fights::suggestion_id(&rule);
        }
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

/// Take back a preference: the line goes from USER.md and the heartbeat
/// may suggest it again. Returns the preference removed.
pub fn remove_preference(
    learn: &dyn LearningStore,
    memory: Option<&Memory>,
    suggestion: &str,
) -> Result<Vec<Preference>> {
    let mut prefs = preferences(learn);
    let (gone, kept): (Vec<_>, Vec<_>) = prefs.drain(..).partition(|p| p.suggestion == suggestion);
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
    Ok(gone)
}

/// Undo a "keep": the preference and its USER.md line go, the suggestion
/// is open again (a free instruction has no suggestion to reopen).
pub fn undo_preference(
    learn: &dyn LearningStore,
    memory: Option<&Memory>,
    original: &Suggestion,
    now: Timestamp,
) -> Result<()> {
    remove_preference(learn, memory, &original.id)?;
    if is_free(original) {
        return Ok(());
    }
    let mut back = original.clone();
    back.state = SuggestionState::Open;
    back.updated_at = now;
    learn.upsert_suggestion(&back)?;
    if let Some(rule) = back.stopped_rule() {
        // Waiting for an answer again.
        stats::set_paused(learn, rule, true)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
