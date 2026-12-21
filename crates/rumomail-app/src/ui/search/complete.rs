//! Completion of Gmail-style search operators and their values
//! (`fr` → `from:`, `is:un` → `is:unread`, `label:tr` → `label:travel`).
//! Pure text logic; the search bar applies the result with `tab`.

use std::ops::Range;

/// One way to finish the token under the caret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    /// What replaces the token (including a leading `-` if it had one).
    pub replacement: String,
    /// Short explanation shown next to it.
    pub hint: &'static str,
}

impl Completion {
    /// Operators that still need a value keep the caret right after the
    /// colon; finished terms are followed by a space.
    pub fn is_finished(&self) -> bool {
        !self.replacement.ends_with(':')
    }
}

/// Operator, what it means, and whether it is complete without a value.
const OPERATORS: [(&str, &str); 14] = [
    ("from:", "sender"),
    ("to:", "recipient"),
    ("cc:", "copied recipient"),
    ("bcc:", "blind-copied recipient"),
    ("subject:", "words in the subject"),
    ("label:", "has this label"),
    ("in:", "mailbox"),
    ("is:", "unread, starred, important"),
    ("has:attachment", "has an attachment"),
    ("filename:", "attachment name"),
    ("before:", "date, YYYY-MM-DD"),
    ("after:", "date, YYYY-MM-DD"),
    ("older_than:", "age: 7d, 2m, 1y"),
    ("newer_than:", "age: 7d, 2m, 1y"),
];

const IS_VALUES: [(&str, &str); 4] = [
    ("unread", "not read yet"),
    ("read", "already read"),
    ("starred", "starred"),
    ("important", "marked important"),
];

const IN_VALUES: [(&str, &str); 7] = [
    ("inbox", "Inbox"),
    ("sent", "Sent"),
    ("drafts", "Drafts"),
    ("starred", "Starred"),
    ("trash", "Trash"),
    ("spam", "Spam"),
    ("anywhere", "everything, with Trash and Spam"),
];

const AGE_VALUES: [(&str, &str); 4] = [
    ("1d", "one day"),
    ("7d", "one week"),
    ("1m", "one month"),
    ("1y", "one year"),
];

/// How many completions are offered at once.
pub const MAX_COMPLETIONS: usize = 6;

/// The whitespace-delimited token that contains (or ends at) `cursor`, as a
/// byte range of `text`. Empty when the caret follows a space. A token that
/// opens a quote extends to the caret.
pub fn current_token(text: &str, cursor: usize) -> Range<usize> {
    let cursor = cursor.min(text.len());
    let before = &text[..cursor];
    let mut start = 0;
    let mut in_quotes = false;
    for (index, c) in before.char_indices() {
        if c == '"' {
            in_quotes = !in_quotes;
        } else if c.is_whitespace() && !in_quotes {
            start = index + c.len_utf8();
        }
    }
    let end = if in_quotes {
        cursor
    } else {
        text[cursor..]
            .find(char::is_whitespace)
            .map_or(text.len(), |offset| cursor + offset)
    };
    start..end
}

/// The form a label name takes after `label:` (lower case, `-` for spaces;
/// the store resolves it back case-insensitively with `-` matching space).
pub fn label_value(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

/// Completions for `token`. `labels` are the label names available in the
/// current scope. Nothing is offered for plain words of one letter, for
/// quoted text, or when the token is already complete.
pub fn completions(token: &str, labels: &[String]) -> Vec<Completion> {
    let (negation, body) = match token.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", token),
    };
    if body.is_empty() || body.contains('"') {
        return Vec::new();
    }
    let lower = body.to_lowercase();
    let make = |text: String, hint: &'static str| Completion {
        replacement: format!("{negation}{text}"),
        hint,
    };
    let mut out: Vec<Completion> = Vec::new();
    match lower.split_once(':') {
        None => {
            if lower.chars().count() < 2 {
                return out;
            }
            for (operator, hint) in OPERATORS {
                if operator.starts_with(&lower) && operator != lower {
                    out.push(make(operator.to_owned(), hint));
                }
            }
        }
        Some((operator, value)) => {
            let values: &[(&str, &'static str)] = match operator {
                "is" => &IS_VALUES,
                "in" => &IN_VALUES,
                "has" => &[("attachment", "has an attachment")],
                "older_than" | "newer_than" => &AGE_VALUES,
                "label" => {
                    let mut seen: Vec<String> = Vec::new();
                    for name in labels {
                        let candidate = label_value(name);
                        if candidate.is_empty()
                            || candidate == value
                            || !candidate.contains(value)
                            || seen.contains(&candidate)
                        {
                            continue;
                        }
                        seen.push(candidate);
                    }
                    // Names starting with what was typed come first.
                    seen.sort_by_key(|candidate| (!candidate.starts_with(value), candidate.len()));
                    for candidate in seen {
                        out.push(make(format!("label:{candidate}"), "label"));
                    }
                    &[]
                }
                _ => &[],
            };
            for (candidate, hint) in values {
                if candidate.starts_with(value) && *candidate != value {
                    out.push(make(format!("{operator}:{candidate}"), hint));
                }
            }
        }
    }
    out.truncate(MAX_COMPLETIONS);
    out
}

/// Replace the token at `cursor` with `completion`. Returns the new text and
/// the new caret position.
pub fn apply(text: &str, cursor: usize, completion: &Completion) -> (String, usize) {
    let token = current_token(text, cursor);
    let mut out = String::with_capacity(text.len() + completion.replacement.len() + 1);
    out.push_str(&text[..token.start]);
    out.push_str(&completion.replacement);
    let mut caret = out.len();
    let rest = &text[token.end..];
    if completion.is_finished() {
        if rest.starts_with(char::is_whitespace) {
            caret += rest.chars().next().map_or(0, char::len_utf8);
        } else {
            out.push(' ');
            caret += 1;
        }
    }
    out.push_str(rest);
    (out, caret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::search::{Filter, Flag, SearchQuery};

    fn offered(token: &str) -> Vec<String> {
        let labels = vec![
            "Travel".to_owned(),
            "Finance".to_owned(),
            "Team Updates".to_owned(),
            "Travel/2026".to_owned(),
        ];
        completions(token, &labels)
            .into_iter()
            .map(|c| c.replacement)
            .collect()
    }

    #[test]
    fn token_under_the_caret() {
        let text = "from:sam invoices is:un";
        assert_eq!(current_token(text, text.len()), 18..23);
        assert_eq!(current_token(text, 3), 0..8, "caret inside a token");
        assert_eq!(current_token(text, 9), 9..17, "caret at a token start");
        assert_eq!(current_token("budget ", 7), 7..7, "after a space");
        assert_eq!(current_token("", 0), 0..0);
        // An open quote keeps the spaces inside the token.
        let quoted = "subject:\"q3 pla";
        assert_eq!(current_token(quoted, quoted.len()), 0..quoted.len());
        // Out-of-range carets are clamped.
        assert_eq!(current_token("abc", 99), 0..3);
    }

    #[test]
    fn operator_names_complete_from_two_letters() {
        assert_eq!(offered("fr"), vec!["from:"]);
        assert_eq!(offered("ha"), vec!["has:attachment"]);
        assert_eq!(offered("la"), vec!["label:"]);
        assert_eq!(offered("be"), vec!["before:"]);
        assert_eq!(offered("ol"), vec!["older_than:"]);
        assert!(offered("f").is_empty(), "one letter is just a word");
        assert!(offered("zebra").is_empty());
        assert!(offered("").is_empty());
        // `i` words: both operators, in table order.
        assert_eq!(offered("i"), Vec::<String>::new());
        assert_eq!(offered("in"), vec!["in:"]);
    }

    #[test]
    fn values_complete_after_the_colon() {
        assert_eq!(
            offered("is:"),
            vec!["is:unread", "is:read", "is:starred", "is:important"]
        );
        assert_eq!(offered("is:un"), vec!["is:unread"]);
        assert_eq!(
            offered("is:unread"),
            Vec::<String>::new(),
            "already complete"
        );
        assert_eq!(offered("in:s"), vec!["in:sent", "in:starred", "in:spam"]);
        assert_eq!(offered("has:"), vec!["has:attachment"]);
        assert_eq!(
            offered("newer_than:"),
            vec![
                "newer_than:1d",
                "newer_than:7d",
                "newer_than:1m",
                "newer_than:1y"
            ]
        );
        assert!(offered("from:sa").is_empty(), "free-form values");
    }

    #[test]
    fn label_values_come_from_the_mailbox() {
        assert_eq!(
            offered("label:tr"),
            vec!["label:travel", "label:travel/2026"]
        );
        assert_eq!(offered("label:up"), vec!["label:team-updates"]);
        assert_eq!(offered("label:").len(), 4);
        assert_eq!(offered("LABEL:FIN"), vec!["label:finance"]);
        assert!(offered("label:zzz").is_empty());
    }

    #[test]
    fn negation_is_kept() {
        assert_eq!(offered("-is:st"), vec!["-is:starred"]);
        assert_eq!(offered("-la"), vec!["-label:"]);
    }

    #[test]
    fn applying_replaces_the_token_and_places_the_caret() {
        let complete = |text: &str, cursor: usize| {
            let token = current_token(text, cursor);
            let options = completions(&text[token], &["Travel".to_owned()]);
            apply(text, cursor, &options[0])
        };
        // An operator that needs a value: caret right after the colon.
        assert_eq!(complete("fr", 2), ("from:".to_owned(), 5));
        // A finished term gets a trailing space.
        assert_eq!(
            complete("budget is:un", 12),
            ("budget is:unread ".to_owned(), 17)
        );
        // In the middle: the existing space is reused, the rest is kept.
        assert_eq!(
            complete("label:tr budget", 8),
            ("label:travel budget".to_owned(), 13)
        );
    }

    /// Whatever is offered must mean what its hint says to the parser.
    #[test]
    fn every_offered_term_parses_as_an_operator() {
        for (operator, _) in OPERATORS {
            let sample = if operator.ends_with(':') {
                match operator {
                    "before:" | "after:" => format!("{operator}2026-01-31"),
                    "older_than:" | "newer_than:" => format!("{operator}7d"),
                    "in:" => "in:inbox".to_owned(),
                    "is:" => "is:unread".to_owned(),
                    _ => format!("{operator}value"),
                }
            } else {
                operator.to_owned()
            };
            let parsed = SearchQuery::parse(&sample);
            assert_eq!(parsed.terms.len(), 1, "{sample}");
            assert!(
                !matches!(parsed.terms[0].filter, Filter::Text(_) | Filter::Phrase(_)),
                "`{sample}` was read as plain text"
            );
        }
        for (value, _) in IS_VALUES {
            let parsed = SearchQuery::parse(&format!("is:{value}"));
            assert!(matches!(parsed.terms[0].filter, Filter::Is(_)), "{value}");
        }
        assert!(matches!(
            SearchQuery::parse("is:unread").terms[0].filter,
            Filter::Is(Flag::Unread)
        ));
        for (value, _) in IN_VALUES {
            let parsed = SearchQuery::parse(&format!("in:{value}"));
            assert!(matches!(parsed.terms[0].filter, Filter::In(_)), "{value}");
        }
        for (value, _) in AGE_VALUES {
            let parsed = SearchQuery::parse(&format!("older_than:{value}"));
            assert!(
                matches!(parsed.terms[0].filter, Filter::OlderThanDays(_)),
                "{value}"
            );
        }
    }
}
