//! Where the quick prompt sends what was typed: the local search (fast, no
//! AI) or the assistant. Pure functions, decided on every keystroke.
//!
//! The rule, fast path first:
//!
//! * **Search** when the text uses search syntax (`from:`, `subject:`,
//!   `label:` and the other operators of `rumomail_core::search`), or when it
//!   reads as a plain search: a few words with no instruction or question
//!   in them ("fernwood invoice", "hadley 2026-118").
//! * **Ask** when it is a question (a question word first, or a `?` at the
//!   end), an instruction (a verb such as "archive", "find", "summarise"
//!   first, or "please"), a natural-language description of mail
//!   ("emails from Amara about the renewal last month": a mail noun, a
//!   relative date, "from"/"about"…), or long (more than six words).
//! * **Reply** is an ask that starts with a reply verb ("reply saying I'll
//!   be there"); with one conversation in context it takes the existing
//!   draft path (a composer with the drafted reply, never sent), otherwise
//!   it is an ordinary ask.

/// What `enter` does with the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// Nothing typed.
    Empty,
    /// Run the local search; no AI.
    Search,
    /// Ask the assistant.
    Ask,
    /// Draft a reply to the conversation in context.
    Reply,
}

/// Operators the local search understands (`rumomail_core::search`).
const OPERATORS: &[&str] = &[
    "from:",
    "to:",
    "cc:",
    "bcc:",
    "subject:",
    "label:",
    "in:",
    "is:",
    "has:",
    "filename:",
    "before:",
    "after:",
    "older_than:",
    "newer_than:",
    "older:",
    "newer:",
];

/// A first word that makes the text a question.
const QUESTION_WORDS: &[&str] = &[
    "what", "whats", "what's", "who", "whom", "whose", "when", "where", "why", "how", "which",
    "is", "are", "was", "were", "do", "does", "did", "can", "could", "should", "would", "will",
    "have", "has", "had", "any", "anything",
];

/// A first word that makes the text an instruction.
const INSTRUCTION_WORDS: &[&str] = &[
    "archive",
    "delete",
    "trash",
    "remove",
    "move",
    "label",
    "tag",
    "star",
    "unstar",
    "mark",
    "snooze",
    "mute",
    "unsubscribe",
    "block",
    "find",
    "show",
    "list",
    "get",
    "search",
    "look",
    "summarise",
    "summarize",
    "summary",
    "explain",
    "tell",
    "give",
    "write",
    "draft",
    "compose",
    "forward",
    "send",
    "remind",
    "check",
    "clean",
    "tidy",
    "sort",
    "triage",
    "translate",
    "help",
    "please",
    "make",
    "create",
    "count",
    "total",
    "add",
    "file",
    "organise",
    "organize",
    "catch",
    "open",
];

/// A first word that makes the text a reply to the conversation in context.
const REPLY_WORDS: &[&str] = &["reply", "respond", "answer"];

/// Words that describe mail in natural language rather than search for a
/// term ("emails from Amara about the renewal last month").
const DESCRIBING_WORDS: &[&str] = &[
    "email",
    "emails",
    "mail",
    "mails",
    "message",
    "messages",
    "conversation",
    "conversations",
    "thread",
    "threads",
    "newsletter",
    "newsletters",
    "from",
    "about",
    "regarding",
    "since",
    "between",
    "last",
    "this",
    "these",
    "those",
    "yesterday",
    "today",
    "tomorrow",
    "week",
    "month",
    "year",
    "everything",
    "all",
    "me",
    "my",
    "i",
    "i'm",
    "i'll",
    "unread",
    "recent",
    "latest",
    "oldest",
    "newest",
];

/// Most words a plain search has before it reads as a sentence.
const MAX_SEARCH_WORDS: usize = 6;

fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
                .to_lowercase()
        })
        .filter(|word| !word.is_empty())
        .collect()
}

/// Whether the text uses search syntax (an operator with a value, or a
/// quoted phrase).
pub fn has_search_syntax(text: &str) -> bool {
    text.split_whitespace().any(|token| {
        let token = token.trim_start_matches('-').to_lowercase();
        OPERATORS
            .iter()
            .any(|op| token.starts_with(op) && token.len() > op.len())
    }) || text.matches('"').count() >= 2
}

/// Where `text` goes. `ai` is whether the assistant can be used; without it
/// everything is a search (and the command matches are offered).
pub fn route(text: &str, ai: bool) -> Route {
    let text = text.trim();
    if text.is_empty() {
        return Route::Empty;
    }
    if !ai || has_search_syntax(text) {
        return Route::Search;
    }
    let words = words(text);
    let Some(first) = words.first() else {
        return Route::Search;
    };
    if REPLY_WORDS.contains(&first.as_str()) {
        return Route::Reply;
    }
    let question = text.ends_with('?') || QUESTION_WORDS.contains(&first.as_str());
    let instruction = INSTRUCTION_WORDS.contains(&first.as_str());
    let describing = words
        .iter()
        .any(|word| DESCRIBING_WORDS.contains(&word.as_str()));
    if question || instruction || describing || words.len() > MAX_SEARCH_WORDS {
        Route::Ask
    } else {
        Route::Search
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_words_and_search_syntax_are_searches() {
        for text in [
            "fernwood invoice",
            "hadley 2026-118",
            "sync engine design",
            "from:amara renewal",
            "subject:invoice",
            "label:finance receipts",
            "is:unread from:sam please",
            "\"lease renewal\"",
            "in:inbox what",
        ] {
            assert_eq!(route(text, true), Route::Search, "{text}");
        }
    }

    #[test]
    fn questions_instructions_and_descriptions_go_to_the_assistant() {
        for text in [
            "what needs me today?",
            "who wrote about the offsite",
            "summarise this",
            "archive everything from Uber this week",
            "find the Fernhill invoice",
            "emails from Amara about the renewal last month",
            "invoices from acme",
            "anything urgent",
            "lease renewal?",
            "one two three four five six seven",
            "Please tidy my inbox",
        ] {
            assert_eq!(route(text, true), Route::Ask, "{text}");
        }
    }

    #[test]
    fn a_reply_verb_first_is_a_reply() {
        assert_eq!(route("reply saying I'll be there", true), Route::Reply);
        assert_eq!(route("Respond: thanks!", true), Route::Reply);
        // Not first: an ordinary ask.
        assert_eq!(route("draft a reply saying no", true), Route::Ask);
    }

    #[test]
    fn without_the_assistant_everything_is_a_search() {
        assert_eq!(route("what needs me today?", false), Route::Search);
        assert_eq!(route("archive", false), Route::Search);
        assert_eq!(route("   ", false), Route::Empty);
        assert_eq!(route("", true), Route::Empty);
    }

    #[test]
    fn an_operator_needs_a_value() {
        assert!(!has_search_syntax("from: nobody"));
        assert!(has_search_syntax("-from:news"));
        assert!(!has_search_syntax("a \"quote"));
    }
}
