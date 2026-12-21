//! The Canvas in compact form: what Home (the reader with no conversation
//! open, `ui::reader::home`) shows of today's briefing. Pure functions over
//! a [`CanvasDoc`]; nothing here reads the store or calls the agent.
//!
//! * [`digest`]: the briefing's summary sentences, when it was prepared,
//!   the conversations of its "Needs you" section (the same ones the badge
//!   counts, [`rumomail_canvas::briefing::needs_you_items`]) with a short
//!   reason for each, and its open to-dos that point at mail.
//! * [`reason_chip`]: the one- or two-word reason a card's note boils down
//!   to ("Question", "Due soon").
//! * [`suggestions`]: three to five things to do next, built from the
//!   digest and the local Waiting list.

use rumomail_canvas::blocks::{AgentState, Block, MailRef, inline_text};
use rumomail_canvas::doc::{CanvasDoc, DocKind, Origin};
use rumomail_core::Timestamp;

/// Longest summary Home shows, in characters.
const SUMMARY_MAX: usize = 360;
/// Sentences of summary at most.
const SUMMARY_SENTENCES: usize = 3;

/// One conversation the briefing says needs the user.
#[derive(Clone, Debug, PartialEq)]
pub struct NeedItem {
    pub thread: MailRef,
    /// Who it is from (the snapshot's newest person, else the account).
    pub name: String,
    /// The short reason chip ([`reason_chip`]).
    pub reason: &'static str,
    /// The card's whole note, for the tooltip and the accessible label.
    pub note: String,
    pub subject: String,
    pub unread: bool,
    pub last_date: Option<Timestamp>,
}

/// An open to-do that points at a conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct TodoItem {
    pub text: String,
    pub thread: MailRef,
}

/// Today's briefing, compact.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Digest {
    /// Two or three sentences: what needs attention. Empty when the
    /// briefing has none to offer.
    pub summary: String,
    /// When the agent finished writing it (else when it last changed).
    pub prepared_at: Option<Timestamp>,
    /// The agent is writing it now.
    pub writing: bool,
    /// The briefing has content beyond the agent's status line.
    pub has_content: bool,
    pub needs: Vec<NeedItem>,
    pub todos: Vec<TodoItem>,
}

/// A thing to do next, as a chip under Ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Suggestion {
    /// Write a reply to this conversation.
    Reply { label: String, thread: MailRef },
    /// Open this conversation.
    Open { label: String, thread: MailRef },
    /// Ask the Canvas this question.
    Ask { label: String, prompt: String },
    /// Show the unread conversations in the Inbox.
    ShowUnread { count: u64 },
    /// Nudge the first conversation waiting on someone else (index into
    /// the Waiting rows).
    Nudge { label: String, index: usize },
}

impl Suggestion {
    pub fn label(&self) -> String {
        match self {
            Suggestion::Reply { label, .. }
            | Suggestion::Open { label, .. }
            | Suggestion::Ask { label, .. }
            | Suggestion::Nudge { label, .. } => label.clone(),
            Suggestion::ShowUnread { count } => format!("Show my {count} unread"),
        }
    }
}

/// See [`Digest`]. `None` for a document that is not a briefing.
pub fn digest(doc: &CanvasDoc) -> Option<Digest> {
    if !matches!(doc.kind, DocKind::Briefing { .. }) {
        return None;
    }
    // Answers to an ask-in-place are not the briefing.
    let ask_runs: Vec<_> = doc
        .blocks
        .iter()
        .filter_map(|n| match &n.block {
            Block::Ask { run: Some(run), .. } => Some(run.clone()),
            _ => None,
        })
        .collect();
    let owned = |origin: &Origin| match origin {
        Origin::Agent { run } => !ask_runs.contains(run),
        _ => true,
    };
    let writing = doc.blocks.iter().any(|n| {
        matches!(
            n.block,
            Block::AgentStatus {
                state: AgentState::Queued | AgentState::Thinking | AgentState::Working { .. },
                ..
            }
        )
    });
    let has_content = doc.blocks.iter().any(|n| {
        !matches!(
            n.block,
            Block::AgentStatus { .. } | Block::Ask { .. } | Block::ActionLog { .. }
        )
    });
    let mut out = Digest {
        summary: summary_text(doc),
        prepared_at: doc
            .generated_at
            .or_else(|| has_content.then_some(doc.updated_at)),
        writing,
        has_content,
        ..Digest::default()
    };
    let items = rumomail_canvas::briefing::needs_you_items(doc);
    for mail in &items.threads {
        let Some((snapshot, note)) = doc.blocks.iter().find_map(|n| match &n.block {
            Block::ThreadEmbed {
                thread,
                snapshot,
                note,
                ..
            } if owned(&n.origin)
                && thread.thread == mail.thread
                && thread.account.eq_ignore_ascii_case(&mail.account) =>
            {
                Some((snapshot, inline_text(note)))
            }
            _ => None,
        }) else {
            continue;
        };
        let name = snapshot
            .people
            .first()
            .map(|p| {
                if p.contains('@') && !p.contains(' ') {
                    super::model::name_from_email(p)
                } else {
                    p.clone()
                }
            })
            .unwrap_or_else(|| mail.account.clone());
        out.needs.push(NeedItem {
            thread: mail.clone(),
            name,
            reason: reason_chip(&note),
            note,
            subject: snapshot.subject.clone(),
            unread: snapshot.unread,
            last_date: snapshot.last_date,
        });
    }
    for node in &doc.blocks {
        if let Block::Todo {
            checked: false,
            text,
            thread: Some(thread),
            ..
        } = &node.block
            && owned(&node.origin)
        {
            out.todos.push(TodoItem {
                text: inline_text(text),
                thread: thread.clone(),
            });
        }
    }
    Some(out)
}

/// The briefing's opening sentences: its headline without the greeting
/// (Home has its own), then its first paragraph, cut to a few sentences.
pub fn summary_text(doc: &CanvasDoc) -> String {
    let mut parts: Vec<String> = Vec::new();
    for node in &doc.blocks {
        match &node.block {
            Block::Heading { level: 1, text } if parts.is_empty() => {
                let headline = strip_greeting(&inline_text(text));
                // A bare date ("Saturday, 19 December") says nothing.
                if headline.ends_with(['.', '!', '?']) {
                    parts.push(headline);
                }
            }
            Block::Paragraph { text } => {
                let text = inline_text(text);
                if !text.trim().is_empty() {
                    parts.push(text.trim().to_owned());
                    break;
                }
            }
            // The first section starts: the opening is over.
            Block::Heading { level, .. } if *level >= 2 => break,
            _ => {}
        }
    }
    clip_sentences(&parts.join(" "), SUMMARY_SENTENCES, SUMMARY_MAX)
}

/// "Good evening. Three replies need you." → "Three replies need you."
fn strip_greeting(text: &str) -> String {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    for greeting in [
        "good morning",
        "good afternoon",
        "good evening",
        "hello",
        "hi",
    ] {
        let Some(rest) = lower.strip_prefix(greeting) else {
            continue;
        };
        if rest.starts_with(|c: char| c.is_alphanumeric()) {
            continue;
        }
        // The greeting's own sentence, a name at most ("Good evening, Ada.").
        if let Some(end) = rest.find(['.', '!'])
            && end <= 32
        {
            let start = greeting.len() + end + 1;
            return trimmed[start..].trim().to_owned();
        }
        break;
    }
    trimmed.to_owned()
}

/// At most `sentences` sentences and `max` characters (cut at a word, with
/// an ellipsis).
pub fn clip_sentences(text: &str, sentences: usize, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut end = text.len();
    let mut seen = 0;
    let bytes = text.as_bytes();
    for (i, c) in text.char_indices() {
        if matches!(c, '.' | '!' | '?') && bytes.get(i + 1).is_none_or(|b| *b == b' ') {
            seen += 1;
            if seen == sentences {
                end = i + 1;
                break;
            }
        }
    }
    let text = &text[..end];
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max).collect();
    let cut = match cut.rfind(' ') {
        Some(space) => &cut[..space],
        None => &cut,
    };
    format!("{}…", cut.trim_end_matches([',', ';', ':', ' ']))
}

/// The reason a card's note boils down to, in a word or two.
pub fn reason_chip(note: &str) -> &'static str {
    let note = note.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| note.contains(w));
    if has(&[
        "deadline",
        "due ",
        "due.",
        "before ",
        "by end of",
        "today",
        "tonight",
    ]) {
        "Due soon"
    } else if has(&["decision", "decide", "approv", "sign off", "sign-off"]) {
        "Decision"
    } else if has(&["meeting", "call", "times", "schedule", "invite"]) {
        "Meeting"
    } else if has(&["question", "asks", "asked", "?"]) {
        "Question"
    } else if has(&["follow", "chase", "again"]) {
        "Follow-up"
    } else if has(&["mention"]) {
        "Mentioned you"
    } else {
        "Reply owed"
    }
}

/// The first word of a name ("Priya Shah" → "Priya"), else the name.
pub fn first_name(name: &str) -> String {
    let name = name.trim();
    let name = name.split(['(', '<']).next().unwrap_or(name).trim();
    name.split_whitespace()
        .next()
        .map(|w| w.trim_end_matches(',').to_owned())
        .unwrap_or_default()
}

/// Up to five chips: reply to the most pressing conversation, open the
/// first to-do's conversation, ask what the next person needs, nudge the
/// first person you are waiting on, and the unread count (always last when
/// there is unread mail).
pub fn suggestions(
    digest: Option<&Digest>,
    waiting_first: Option<&str>,
    unread: Option<u64>,
) -> Vec<Suggestion> {
    let mut out = Vec::new();
    if let Some(digest) = digest {
        if let Some(first) = digest.needs.first() {
            out.push(Suggestion::Reply {
                label: format!("Reply to {}", first_name(&first.name)),
                thread: first.thread.clone(),
            });
        }
        if let Some(todo) = digest.todos.first() {
            out.push(Suggestion::Open {
                label: super::digest::clip_sentences(&todo_label(&todo.text), 1, 34),
                thread: todo.thread.clone(),
            });
        }
        if let Some(second) = digest.needs.get(1).or(digest.needs.first()) {
            let name = first_name(&second.name);
            out.push(Suggestion::Ask {
                label: format!("What does {name} need?"),
                prompt: format!(
                    "What does {} need from me in \"{}\"? Summarise what they asked and suggest a reply.",
                    second.name, second.subject
                ),
            });
        }
    }
    if let Some(name) = waiting_first {
        out.push(Suggestion::Nudge {
            label: format!("Nudge {}", first_name(name)),
            index: 0,
        });
    }
    out.truncate(4);
    if let Some(count) = unread.filter(|c| *c > 0) {
        out.push(Suggestion::ShowUnread { count });
    }
    out
}

/// A to-do as a chip: its opening words.
fn todo_label(text: &str) -> String {
    let text = text.trim().trim_end_matches('.');
    let mut out = String::new();
    for word in text.split_whitespace() {
        if out.chars().count() + word.chars().count() > 30 {
            out.push('…');
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_greeting_goes_and_a_bare_date_says_nothing() {
        assert_eq!(
            strip_greeting("Good evening. 3 replies need you today."),
            "3 replies need you today."
        );
        assert_eq!(strip_greeting("Good morning!"), "");
        assert_eq!(strip_greeting("Two replies owed."), "Two replies owed.");
    }

    #[test]
    fn summaries_keep_three_sentences_and_cut_at_a_word() {
        assert_eq!(
            clip_sentences("One. Two. Three. Four.", 3, 100),
            "One. Two. Three."
        );
        assert_eq!(clip_sentences("v1.2 is out. Next.", 1, 100), "v1.2 is out.");
        assert_eq!(
            clip_sentences("alpha beta gamma delta", 3, 12),
            "alpha beta…"
        );
    }

    #[test]
    fn notes_boil_down_to_a_short_reason() {
        assert_eq!(
            reason_chip("A decision is due before Friday; you are the only approver."),
            "Due soon"
        );
        assert_eq!(
            reason_chip("Asked you a direct question two days ago."),
            "Question"
        );
        assert_eq!(reason_chip("Proposes times for a call."), "Meeting");
        assert_eq!(reason_chip(""), "Reply owed");
    }

    #[test]
    fn first_names() {
        assert_eq!(first_name("Priya Shah"), "Priya");
        assert_eq!(first_name("Alex Morgan (Northwind)"), "Alex");
        assert_eq!(first_name("ops@example.com"), "ops@example.com");
    }
}
