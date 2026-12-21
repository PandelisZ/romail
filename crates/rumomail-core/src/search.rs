//! Gmail-style search query parsing.
//!
//! One parser, used by everyone: the store turns a [`SearchQuery`] into
//! FTS5 + SQL for instant local search; the AI feature "natural language to
//! search query" validates Roder's output by parsing it; the Gmail client
//! sends the *original string* to the server for remote search (Gmail's own
//! parser is authoritative there).
//!
//! Supported subset (terms are implicitly ANDed):
//!
//! ```text
//! word            "exact phrase"        -negated
//! from:ada        to:bob   cc:  bcc:    subject:"q3 plan"
//! label:work      in:inbox|sent|drafts|trash|spam|starred|anywhere
//! is:unread|read|starred|important      has:attachment   filename:pdf
//! before:2024/01/31   after:2024-01-01  older_than:7d    newer_than:2m
//! ```
//!
//! `OR`, `{}` and `()` grouping are **not** interpreted locally; such tokens
//! are treated as plain text. Dates are interpreted as midnight UTC.

use crate::model::system_labels;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub terms: Vec<SearchTerm>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchTerm {
    /// `-term`: threads must *not* match.
    pub negated: bool,
    pub filter: Filter,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Filter {
    /// A bare word. Matches subject, body, sender and recipients; the store
    /// treats it as a prefix (`inv` matches `invoice`).
    Text(String),
    /// A quoted phrase; words must be adjacent and in order.
    Phrase(String),
    /// Substring of the sender's name or address.
    From(String),
    To(String),
    Cc(String),
    Bcc(String),
    /// Words that must appear in the subject.
    Subject(String),
    /// Label by name or id; case-insensitive, `-` in the query matches a
    /// space or `-` in the name (Gmail convention).
    Label(String),
    In(Mailbox),
    Is(Flag),
    HasAttachment,
    /// Substring of an attachment filename (also matches the extension).
    Filename(String),
    /// Strictly before this instant.
    Before(Timestamp),
    /// At or after this instant.
    After(Timestamp),
    /// Older than this many days, relative to "now" at execution time.
    OlderThanDays(u32),
    /// Newer than this many days.
    NewerThanDays(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mailbox {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Spam,
    Starred,
    /// Everything, including Trash and Spam.
    Anywhere,
}

impl Mailbox {
    /// The system label this mailbox corresponds to (`None` for `Anywhere`).
    pub fn label_id(self) -> Option<&'static str> {
        Some(match self {
            Mailbox::Inbox => system_labels::INBOX,
            Mailbox::Sent => system_labels::SENT,
            Mailbox::Drafts => system_labels::DRAFT,
            Mailbox::Trash => system_labels::TRASH,
            Mailbox::Spam => system_labels::SPAM,
            Mailbox::Starred => system_labels::STARRED,
            Mailbox::Anywhere => return None,
        })
    }

    fn keyword(self) -> &'static str {
        match self {
            Mailbox::Inbox => "inbox",
            Mailbox::Sent => "sent",
            Mailbox::Drafts => "drafts",
            Mailbox::Trash => "trash",
            Mailbox::Spam => "spam",
            Mailbox::Starred => "starred",
            Mailbox::Anywhere => "anywhere",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flag {
    Unread,
    Read,
    Starred,
    Important,
}

impl SearchQuery {
    /// Parse a query string. Never fails: anything not understood becomes
    /// plain text, like Gmail does.
    pub fn parse(input: &str) -> SearchQuery {
        let mut terms = Vec::new();
        for token in tokenize(input) {
            if let Some(term) = parse_token(&token) {
                terms.push(term);
            }
        }
        SearchQuery { terms }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// Whether results may include Trash/Spam. Like Gmail, searches skip them
    /// unless the query names them (`in:trash`, `in:spam`, `in:anywhere`,
    /// `label:trash`, `label:spam`).
    pub fn includes_spam_trash(&self) -> bool {
        self.terms.iter().any(|t| {
            !t.negated
                && match &t.filter {
                    Filter::In(Mailbox::Trash | Mailbox::Spam | Mailbox::Anywhere) => true,
                    Filter::Label(l) => {
                        l.eq_ignore_ascii_case("trash") || l.eq_ignore_ascii_case("spam")
                    }
                    _ => false,
                }
        })
    }

    /// The free-text parts (words and phrases, not negated), e.g. for
    /// highlighting matches in the list and reader.
    pub fn highlight_terms(&self) -> Vec<&str> {
        self.terms
            .iter()
            .filter(|t| !t.negated)
            .filter_map(|t| match &t.filter {
                Filter::Text(s) | Filter::Phrase(s) | Filter::Subject(s) => Some(s.as_str()),
                _ => None,
            })
            .collect()
    }
}

/// Canonical string form; `SearchQuery::parse(&q.to_string()) == q`.
impl fmt::Display for SearchQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, term) in self.terms.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            if term.negated {
                f.write_str("-")?;
            }
            match &term.filter {
                Filter::Text(s) => f.write_str(s)?,
                Filter::Phrase(s) => write!(f, "\"{s}\"")?,
                Filter::From(s) => write_op(f, "from", s)?,
                Filter::To(s) => write_op(f, "to", s)?,
                Filter::Cc(s) => write_op(f, "cc", s)?,
                Filter::Bcc(s) => write_op(f, "bcc", s)?,
                Filter::Subject(s) => write_op(f, "subject", s)?,
                Filter::Label(s) => write_op(f, "label", s)?,
                Filter::In(m) => write!(f, "in:{}", m.keyword())?,
                Filter::Is(Flag::Unread) => f.write_str("is:unread")?,
                Filter::Is(Flag::Read) => f.write_str("is:read")?,
                Filter::Is(Flag::Starred) => f.write_str("is:starred")?,
                Filter::Is(Flag::Important) => f.write_str("is:important")?,
                Filter::HasAttachment => f.write_str("has:attachment")?,
                Filter::Filename(s) => write_op(f, "filename", s)?,
                Filter::Before(t) => write!(f, "before:{}", format_date(*t))?,
                Filter::After(t) => write!(f, "after:{}", format_date(*t))?,
                Filter::OlderThanDays(d) => write!(f, "older_than:{d}d")?,
                Filter::NewerThanDays(d) => write!(f, "newer_than:{d}d")?,
            }
        }
        Ok(())
    }
}

fn write_op(f: &mut fmt::Formatter<'_>, op: &str, value: &str) -> fmt::Result {
    if value.chars().any(char::is_whitespace) {
        write!(f, "{op}:\"{value}\"")
    } else {
        write!(f, "{op}:{value}")
    }
}

/// A raw token: text with quoting already resolved.
#[derive(Debug, PartialEq, Eq)]
struct Token {
    negated: bool,
    /// `Some("from")` for `from:...`.
    operator: Option<String>,
    value: String,
    /// The value was written in double quotes.
    quoted: bool,
}

fn tokenize(input: &str) -> Vec<Token> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let mut negated = false;
        if chars[i] == '-' && i + 1 < chars.len() && !chars[i + 1].is_whitespace() {
            negated = true;
            i += 1;
        }
        // Optional `operator:` prefix: ASCII letters/underscore then a colon,
        // immediately followed by a value.
        let mut operator = None;
        let mut j = i;
        while j < chars.len() && (chars[j].is_ascii_alphabetic() || chars[j] == '_') {
            j += 1;
        }
        if j > i && j < chars.len() && chars[j] == ':' && j + 1 < chars.len() {
            let name: String = chars[i..j].iter().collect::<String>().to_ascii_lowercase();
            if is_operator(&name) && !chars[j + 1].is_whitespace() {
                operator = Some(name);
                i = j + 1;
            }
        }
        // Value: quoted string or run of non-whitespace.
        let mut value = String::new();
        let mut quoted = false;
        if i < chars.len() && chars[i] == '"' {
            quoted = true;
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                value.push(chars[i]);
                i += 1;
            }
            i += 1; // closing quote (or end of input)
        } else {
            while i < chars.len() && !chars[i].is_whitespace() {
                value.push(chars[i]);
                i += 1;
            }
        }
        let value = value.trim().to_owned();
        if value.is_empty() {
            continue;
        }
        tokens.push(Token {
            negated,
            operator,
            value,
            quoted,
        });
    }
    tokens
}

fn is_operator(name: &str) -> bool {
    matches!(
        name,
        "from"
            | "to"
            | "cc"
            | "bcc"
            | "subject"
            | "label"
            | "in"
            | "is"
            | "has"
            | "filename"
            | "before"
            | "after"
            | "older"
            | "newer"
            | "older_than"
            | "newer_than"
    )
}

fn parse_token(token: &Token) -> Option<SearchTerm> {
    let v = token.value.as_str();
    let lower = v.to_ascii_lowercase();
    let text_fallback = || {
        // Operator present but value not understood: keep the user's text.
        let original = match &token.operator {
            Some(op) => format!("{op}:{v}"),
            None => v.to_owned(),
        };
        Filter::Text(original)
    };
    let filter = match token.operator.as_deref() {
        None => {
            if token.quoted {
                Filter::Phrase(v.to_owned())
            } else {
                Filter::Text(v.to_owned())
            }
        }
        Some("from") => Filter::From(v.to_owned()),
        Some("to") => Filter::To(v.to_owned()),
        Some("cc") => Filter::Cc(v.to_owned()),
        Some("bcc") => Filter::Bcc(v.to_owned()),
        Some("subject") => Filter::Subject(v.to_owned()),
        Some("label") => Filter::Label(v.to_owned()),
        Some("filename") => Filter::Filename(v.to_owned()),
        Some("in") => match lower.as_str() {
            "inbox" => Filter::In(Mailbox::Inbox),
            "sent" => Filter::In(Mailbox::Sent),
            "draft" | "drafts" => Filter::In(Mailbox::Drafts),
            "trash" => Filter::In(Mailbox::Trash),
            "spam" => Filter::In(Mailbox::Spam),
            "starred" => Filter::In(Mailbox::Starred),
            "anywhere" => Filter::In(Mailbox::Anywhere),
            _ => Filter::Label(v.to_owned()),
        },
        Some("is") => match lower.as_str() {
            "unread" => Filter::Is(Flag::Unread),
            "read" => Filter::Is(Flag::Read),
            "starred" => Filter::Is(Flag::Starred),
            "important" => Filter::Is(Flag::Important),
            _ => text_fallback(),
        },
        Some("has") => match lower.as_str() {
            "attachment" | "attachments" => Filter::HasAttachment,
            _ => text_fallback(),
        },
        Some("before" | "older") => match parse_date(v) {
            Some(t) => Filter::Before(t),
            None => text_fallback(),
        },
        Some("after" | "newer") => match parse_date(v) {
            Some(t) => Filter::After(t),
            None => text_fallback(),
        },
        Some("older_than") => match parse_relative_days(&lower) {
            Some(d) => Filter::OlderThanDays(d),
            None => text_fallback(),
        },
        Some("newer_than") => match parse_relative_days(&lower) {
            Some(d) => Filter::NewerThanDays(d),
            None => text_fallback(),
        },
        Some(_) => text_fallback(),
    };
    Some(SearchTerm {
        negated: token.negated,
        filter,
    })
}

/// `7d`, `2m` (30-day months), `1y` (365-day years) -> days.
fn parse_relative_days(s: &str) -> Option<u32> {
    let unit = s.chars().last()?;
    let n: u32 = s[..s.len() - unit.len_utf8()].parse().ok()?;
    let factor = match unit {
        'd' => 1,
        'm' => 30,
        'y' => 365,
        _ => return None,
    };
    n.checked_mul(factor)
}

/// `YYYY/MM/DD` or `YYYY-MM-DD` -> midnight UTC.
fn parse_date(s: &str) -> Option<Timestamp> {
    let mut parts = s.split(['/', '-']);
    let y: i64 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1970..=9999).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    if d < 1 || d > days_in_month(y, m) {
        return None;
    }
    Some(Timestamp::from_secs(days_from_civil(y, m, d) * 86_400))
}

fn format_date(t: Timestamp) -> String {
    let (y, m, d) = civil_from_days(t.as_secs().div_euclid(86_400));
    format!("{y:04}/{m:02}/{d:02}")
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`]: `(year, month, day)`.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(filter: Filter) -> SearchTerm {
        SearchTerm {
            negated: false,
            filter,
        }
    }
    fn not(filter: Filter) -> SearchTerm {
        SearchTerm {
            negated: true,
            filter,
        }
    }

    #[test]
    fn words_phrases_and_negation() {
        let q = SearchQuery::parse("  invoice \"q3 plan\" -draft  -\"not this\" ");
        assert_eq!(
            q.terms,
            vec![
                term(Filter::Text("invoice".into())),
                term(Filter::Phrase("q3 plan".into())),
                not(Filter::Text("draft".into())),
                not(Filter::Phrase("not this".into())),
            ]
        );
        assert_eq!(q.highlight_terms(), vec!["invoice", "q3 plan"]);
    }

    #[test]
    fn operators() {
        let q = SearchQuery::parse(
            "from:ada@x.org TO:bob subject:\"board meeting\" label:Work-Stuff has:attachment \
             filename:pdf is:unread -is:starred in:sent cc:c bcc:d",
        );
        assert_eq!(
            q.terms,
            vec![
                term(Filter::From("ada@x.org".into())),
                term(Filter::To("bob".into())),
                term(Filter::Subject("board meeting".into())),
                term(Filter::Label("Work-Stuff".into())),
                term(Filter::HasAttachment),
                term(Filter::Filename("pdf".into())),
                term(Filter::Is(Flag::Unread)),
                not(Filter::Is(Flag::Starred)),
                term(Filter::In(Mailbox::Sent)),
                term(Filter::Cc("c".into())),
                term(Filter::Bcc("d".into())),
            ]
        );
    }

    #[test]
    fn dates_absolute_and_relative() {
        let q =
            SearchQuery::parse("after:2024/01/31 before:2024-03-01 older_than:7d newer_than:2m");
        assert_eq!(
            q.terms,
            vec![
                term(Filter::After(Timestamp::from_secs(1_706_659_200))),
                term(Filter::Before(Timestamp::from_secs(1_709_251_200))),
                term(Filter::OlderThanDays(7)),
                term(Filter::NewerThanDays(60)),
            ]
        );
        // Invalid dates fall back to text instead of failing.
        let q = SearchQuery::parse("after:2024/02/30 before:soon older_than:xd");
        assert_eq!(
            q.terms,
            vec![
                term(Filter::Text("after:2024/02/30".into())),
                term(Filter::Text("before:soon".into())),
                term(Filter::Text("older_than:xd".into())),
            ]
        );
    }

    #[test]
    fn civil_date_conversions() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(2024, 2, 29), 19_782);
        for days in [-1, 0, 59, 11_016, 11_017, 19_782, 20_000, 2_932_896] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days, "{y}-{m}-{d}");
        }
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert!(parse_date("2023/02/29").is_none());
        assert!(parse_date("2024/02/29").is_some());
        assert!(parse_date("2024/13/01").is_none());
        assert!(parse_date("2024/1/2/3").is_none());
    }

    #[test]
    fn unknown_operators_and_odd_input_become_text() {
        let q = SearchQuery::parse("foo:bar http://x.org is:weird has:star in:Receipts - a:");
        assert_eq!(
            q.terms,
            vec![
                term(Filter::Text("foo:bar".into())),
                term(Filter::Text("http://x.org".into())),
                term(Filter::Text("is:weird".into())),
                term(Filter::Text("has:star".into())),
                term(Filter::Label("Receipts".into())),
                term(Filter::Text("-".into())),
                term(Filter::Text("a:".into())),
            ]
        );
        assert!(SearchQuery::parse("   ").is_empty());
        assert!(SearchQuery::parse("\"\"").is_empty());
        // Unterminated quote takes the rest of the input.
        assert_eq!(
            SearchQuery::parse("\"open ended").terms,
            vec![term(Filter::Phrase("open ended".into()))]
        );
    }

    #[test]
    fn spam_trash_scope() {
        assert!(!SearchQuery::parse("invoice").includes_spam_trash());
        assert!(SearchQuery::parse("invoice in:trash").includes_spam_trash());
        assert!(SearchQuery::parse("in:anywhere x").includes_spam_trash());
        assert!(SearchQuery::parse("label:SPAM").includes_spam_trash());
        assert!(!SearchQuery::parse("-in:trash x").includes_spam_trash());
        assert_eq!(Mailbox::Drafts.label_id(), Some("DRAFT"));
        assert_eq!(Mailbox::Anywhere.label_id(), None);
    }

    #[test]
    fn display_round_trips() {
        for input in [
            "invoice \"q3 plan\" -draft",
            "from:ada@x.org subject:\"board meeting\" has:attachment is:unread",
            "in:drafts -is:important label:work filename:pdf",
            "after:2024/01/31 before:2025/12/01 older_than:7d newer_than:60d",
            "to:bob cc:c bcc:d in:anywhere is:read is:starred",
        ] {
            let q = SearchQuery::parse(input);
            assert_eq!(q.to_string(), input);
            assert_eq!(SearchQuery::parse(&q.to_string()), q);
        }
    }
}
