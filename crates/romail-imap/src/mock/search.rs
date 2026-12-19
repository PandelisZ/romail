//! `SEARCH` for the mock IMAP server: the keys the client uses and the
//! usual ones around them, plus a small part of Gmail's search language
//! for `X-GM-RAW`.

use super::store::{Msg, Slot, Store};
use crate::proto::{Value, parse_search_date, parse_seqset, ranges_contain, utf7_decode};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Key {
    All,
    Uid(Vec<(u32, u32)>),
    Seq(Vec<(u32, u32)>),
    /// A system flag is (not) set.
    Flag(String, bool),
    Deleted(bool),
    GmRaw(String),
    GmThrid(u64),
    GmMsgid(u64),
    GmLabel(String),
    Header(String, String),
    Text(String),
    Body(String),
    Before(i64),
    Since(i64),
    Larger(u64),
    Smaller(u64),
    Modseq(u64),
    Or(Box<Key>, Box<Key>),
    Not(Box<Key>),
    And(Vec<Key>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Spec {
    pub keys: Vec<Key>,
    /// `RETURN (…)` options, upper-cased; `None` for a plain search.
    pub ret: Option<Vec<String>>,
}

fn text(v: &Value) -> Result<String, String> {
    v.text().ok_or_else(|| "expected a string".to_owned())
}

fn number(v: &Value) -> Result<u64, String> {
    v.number().ok_or_else(|| "expected a number".to_owned())
}

fn one(values: &[Value], i: &mut usize) -> Result<Key, String> {
    let v = values.get(*i).ok_or("missing search key")?;
    *i += 1;
    if let Value::List(list) = v {
        return Ok(Key::And(all(list)?));
    }
    let word = text(v)?;
    let upper = word.to_ascii_uppercase();
    let mut arg = || -> Result<&Value, String> {
        let v = values
            .get(*i)
            .ok_or_else(|| format!("{upper} needs an argument"))?;
        *i += 1;
        Ok(v)
    };
    let flag = |name: &str, set: bool| Key::Flag(name.to_owned(), set);
    Ok(match upper.as_str() {
        "ALL" => Key::All,
        "UID" => Key::Uid(parse_seqset(&text(arg()?)?)),
        "SEEN" => flag("\\Seen", true),
        "UNSEEN" => flag("\\Seen", false),
        "FLAGGED" => flag("\\Flagged", true),
        "UNFLAGGED" => flag("\\Flagged", false),
        "ANSWERED" => flag("\\Answered", true),
        "UNANSWERED" => flag("\\Answered", false),
        "DRAFT" => flag("\\Draft", true),
        "UNDRAFT" => flag("\\Draft", false),
        "DELETED" => Key::Deleted(true),
        "UNDELETED" => Key::Deleted(false),
        "X-GM-RAW" => Key::GmRaw(text(arg()?)?),
        "X-GM-THRID" => Key::GmThrid(number(arg()?)?),
        "X-GM-MSGID" => Key::GmMsgid(number(arg()?)?),
        "X-GM-LABELS" => Key::GmLabel(utf7_decode(&text(arg()?)?)),
        "HEADER" => {
            let name = text(arg()?)?;
            Key::Header(name, text(arg()?)?)
        }
        "FROM" | "TO" | "CC" | "BCC" | "SUBJECT" => Key::Header(upper.clone(), text(arg()?)?),
        "TEXT" => Key::Text(text(arg()?)?),
        "BODY" => Key::Body(text(arg()?)?),
        "BEFORE" | "SENTBEFORE" => {
            Key::Before(parse_search_date(&text(arg()?)?).ok_or("bad date")?)
        }
        "SINCE" | "SENTSINCE" => Key::Since(parse_search_date(&text(arg()?)?).ok_or("bad date")?),
        "LARGER" => Key::Larger(number(arg()?)?),
        "SMALLER" => Key::Smaller(number(arg()?)?),
        "MODSEQ" => Key::Modseq(number(arg()?)?),
        "NOT" => Key::Not(Box::new(one(values, i)?)),
        "OR" => {
            let a = one(values, i)?;
            let b = one(values, i)?;
            Key::Or(Box::new(a), Box::new(b))
        }
        _ if upper
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b':' | b',' | b'*')) =>
        {
            Key::Seq(parse_seqset(&upper))
        }
        _ => return Err(format!("unknown search key {upper}")),
    })
}

fn all(values: &[Value]) -> Result<Vec<Key>, String> {
    let mut keys = Vec::new();
    let mut i = 0;
    while i < values.len() {
        keys.push(one(values, &mut i)?);
    }
    Ok(keys)
}

/// Parse the arguments of `SEARCH` / `UID SEARCH`.
pub(crate) fn parse(values: &[Value]) -> Result<Spec, String> {
    let mut start = 0;
    let mut ret = None;
    loop {
        match values.get(start) {
            Some(v) if v.is_atom("RETURN") => {
                let options = values
                    .get(start + 1)
                    .and_then(Value::list)
                    .ok_or("RETURN needs a list")?;
                let mut names: Vec<String> = options
                    .iter()
                    .filter_map(Value::text)
                    .map(|o| o.to_ascii_uppercase())
                    .collect();
                if names.is_empty() {
                    names.push("ALL".into());
                }
                ret = Some(names);
                start += 2;
            }
            Some(v) if v.is_atom("CHARSET") => {
                let charset = values
                    .get(start + 1)
                    .and_then(Value::text)
                    .unwrap_or_default();
                if !charset.eq_ignore_ascii_case("UTF-8")
                    && !charset.eq_ignore_ascii_case("US-ASCII")
                {
                    return Err("[BADCHARSET (UTF-8)] unsupported charset".into());
                }
                start += 2;
            }
            _ => break,
        }
    }
    let keys = all(&values[start..])?;
    if keys.is_empty() {
        return Err("missing search key".into());
    }
    Ok(Spec { keys, ret })
}

/// One message as a search sees it.
pub(crate) struct Candidate<'a> {
    pub store: &'a Store,
    pub id: u64,
    pub uid: u32,
    pub seq: u32,
    pub max_uid: u32,
    pub max_seq: u32,
    pub slot: &'a Slot,
    pub msg: &'a Msg,
}

fn contains(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// The unfolded, decoded values of the header fields called `name`.
fn header_values(raw: &[u8], name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    for line in raw.split_inclusive(|b| *b == b'\n') {
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        let line = String::from_utf8_lossy(line);
        if line.starts_with([' ', '\t']) {
            if let Some(value) = &mut current {
                value.push(' ');
                value.push_str(line.trim());
            }
            continue;
        }
        out.extend(current.take());
        if let Some((field, value)) = line.split_once(':')
            && field.trim().eq_ignore_ascii_case(name)
        {
            current = Some(value.trim().to_owned());
        }
    }
    out.extend(current);
    out.iter().map(|v| crate::mime::decode_rfc2047(v)).collect()
}

fn body_text(raw: &[u8]) -> String {
    let parsed = mail_parser::MessageParser::new().parse(raw);
    let mut out = String::new();
    if let Some(message) = &parsed {
        for i in 0..8 {
            match message.body_text(i) {
                Some(text) => {
                    out.push_str(&text);
                    out.push('\n');
                }
                None => break,
            }
        }
    }
    if out.is_empty() {
        out = String::from_utf8_lossy(raw).into_owned();
    }
    out
}

fn star(ranges: &[(u32, u32)], n: u32, max: u32) -> bool {
    ranges.iter().any(|(a, b)| {
        if *b == u32::MAX {
            // `n:*` reaches the last message from either side.
            let low = (*a).min(max);
            let high = if *a == u32::MAX { max } else { (*a).max(max) };
            low <= n && n <= high
        } else {
            ranges_contain(&[(*a, *b)], n)
        }
    })
}

/// A word of Gmail's search language.
fn gmail_word(c: &Candidate<'_>, word: &str) -> bool {
    let (negated, word) = match word.strip_prefix('-') {
        Some(rest) if !rest.is_empty() => (true, rest),
        _ => (false, word),
    };
    let raw = c.msg.raw.as_slice();
    let label = |name: &str| c.msg.labels.contains(name);
    let header =
        |name: &str, value: &str| header_values(raw, name).iter().any(|v| contains(v, value));
    let matched = match word.split_once(':') {
        Some((op, value)) if !value.is_empty() => {
            let value = value.trim_matches('"');
            match op.to_ascii_lowercase().as_str() {
                "rfc822msgid" => {
                    let wanted = value.trim_matches(['<', '>']);
                    c.msg
                        .message_id
                        .as_deref()
                        .is_some_and(|id| id.trim_matches(['<', '>']) == wanted)
                }
                "from" => header("From", value),
                "to" => header("To", value) || header("Cc", value),
                "cc" => header("Cc", value),
                "subject" => header("Subject", value),
                "in" => match value.to_ascii_lowercase().as_str() {
                    "inbox" => label("\\Inbox"),
                    "sent" => label("\\Sent"),
                    "draft" | "drafts" => label("\\Draft"),
                    "anywhere" => true,
                    _ => label(value),
                },
                "is" => match value.to_ascii_lowercase().as_str() {
                    "unread" => !c.msg.flags.contains("\\Seen"),
                    "read" => c.msg.flags.contains("\\Seen"),
                    "starred" => c.msg.flags.contains("\\Flagged"),
                    "important" => label("\\Important"),
                    _ => false,
                },
                "label" => c.msg.labels.iter().any(|l| {
                    l.replace(' ', "-").eq_ignore_ascii_case(value) || l.eq_ignore_ascii_case(value)
                }),
                "has" => {
                    value.eq_ignore_ascii_case("attachment")
                        && String::from_utf8_lossy(raw)
                            .to_ascii_lowercase()
                            .contains("content-disposition: attachment")
                }
                "before" | "after" | "older" | "newer" => {
                    match crate::proto::parse_query_date(value) {
                        Some(date) if matches!(op, "before" | "older") => {
                            c.msg.internal_date < date
                        }
                        Some(date) => c.msg.internal_date >= date,
                        None => false,
                    }
                }
                // Categories are not visible over IMAP; nothing here
                // carries one.
                "category" => false,
                _ => contains(&String::from_utf8_lossy(raw), word),
            }
        }
        _ => {
            let word = word.trim_matches('"');
            header("Subject", word)
                || header("From", word)
                || header("To", word)
                || contains(&body_text(raw), word)
        }
    };
    matched != negated
}

/// Split Gmail search text into words, keeping quoted phrases together.
fn gmail_words(query: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in query.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                current.push(c);
            }
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

pub(crate) fn matches(c: &Candidate<'_>, key: &Key) -> bool {
    let raw = c.msg.raw.as_slice();
    match key {
        Key::All => true,
        Key::Uid(ranges) => star(ranges, c.uid, c.max_uid),
        Key::Seq(ranges) => star(ranges, c.seq, c.max_seq),
        Key::Flag(flag, set) => c.msg.flags.iter().any(|f| f.eq_ignore_ascii_case(flag)) == *set,
        Key::Deleted(set) => c.slot.deleted == *set,
        Key::GmRaw(query) => gmail_words(query).iter().all(|w| gmail_word(c, w)),
        Key::GmThrid(n) => c.msg.thrid == *n,
        Key::GmMsgid(n) => c.id == *n,
        Key::GmLabel(label) => {
            // The mailbox's own label is implied; `\Starred` is the flag.
            c.store
                .gm_labels(c.msg, "")
                .iter()
                .any(|l| l.eq_ignore_ascii_case(label))
        }
        Key::Header(name, value) => {
            let values = header_values(raw, name);
            if value.is_empty() {
                !values.is_empty()
            } else {
                values.iter().any(|v| contains(v, value))
            }
        }
        Key::Text(text) => {
            contains(&body_text(raw), text)
                || ["Subject", "From", "To", "Cc"]
                    .iter()
                    .any(|h| header_values(raw, h).iter().any(|v| contains(v, text)))
        }
        Key::Body(text) => contains(&body_text(raw), text),
        Key::Before(date) => c.msg.internal_date < *date,
        Key::Since(date) => c.msg.internal_date >= *date,
        Key::Larger(n) => c.msg.raw.len() as u64 > *n,
        Key::Smaller(n) => (c.msg.raw.len() as u64) < *n,
        Key::Modseq(n) => c.slot.modseq >= *n,
        Key::Or(a, b) => matches(c, a) || matches(c, b),
        Key::Not(k) => !matches(c, k),
        Key::And(keys) => keys.iter().all(|k| matches(c, k)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::mail::MockMail;
    use crate::proto::Parser;

    fn spec(text: &str) -> Spec {
        parse(&Parser::new(text.as_bytes()).all().unwrap()).unwrap()
    }

    fn hits(store: &Store, mailbox: &str, text: &str) -> Vec<u32> {
        let spec = spec(text);
        let mbox = &store.boxes[mailbox];
        let max_uid = mbox.entries.keys().next_back().copied().unwrap_or(0);
        mbox.entries
            .iter()
            .enumerate()
            .filter(|(i, (uid, slot))| {
                let c = Candidate {
                    store,
                    id: slot.id,
                    uid: **uid,
                    seq: *i as u32 + 1,
                    max_uid,
                    max_seq: mbox.entries.len() as u32,
                    slot,
                    msg: &store.msgs[&slot.id],
                };
                spec.keys.iter().all(|k| matches(&c, k))
            })
            .map(|(_, (uid, _))| *uid)
            .collect()
    }

    #[test]
    fn search_keys_and_gmail_queries() {
        let mut store = Store::new(true, '/');
        let all = super::super::store::ALL;
        let a = MockMail::new(
            ("Ada", "ada@example.com"),
            "me@example.com",
            "Quarterly plan",
            "numbers attached",
        )
        .with_id("<a@example.com>")
        .with_attachment("plan.pdf", "application/pdf", b"%PDF");
        let b = MockMail::new(
            ("Grace", "grace@example.com"),
            "me@example.com",
            "Lunch?",
            "tomorrow at noon",
        )
        .with_id("<b@example.com>");
        let c = MockMail::new(
            ("Élodie", "elodie@example.net"),
            "me@example.com",
            "Café menu",
            "voilà",
        )
        .with_id("<c@example.com>");
        let ia = store.insert_gmail(a.to_rfc822(), &["\\Inbox", "Work"], &[], 100);
        store.insert_gmail(b.to_rfc822(), &["\\Inbox"], &["\\Seen", "\\Flagged"], 200);
        store.insert_gmail(c.to_rfc822(), &[], &["\\Seen"], 300);

        assert_eq!(hits(&store, all, "ALL"), vec![1, 2, 3]);
        assert_eq!(hits(&store, all, "UID 2:*"), vec![2, 3]);
        assert_eq!(
            hits(&store, all, "UID 9:*"),
            vec![3],
            "n:* reaches the last message"
        );
        assert_eq!(hits(&store, all, "UNSEEN"), vec![1]);
        assert_eq!(hits(&store, all, "FLAGGED"), vec![2]);
        assert_eq!(hits(&store, all, "X-GM-LABELS \"\\\\Inbox\""), vec![1, 2]);
        assert_eq!(hits(&store, all, "X-GM-LABELS Work UNSEEN"), vec![1]);
        assert_eq!(hits(&store, all, "X-GM-LABELS \"\\\\Starred\""), vec![2]);
        assert_eq!(hits(&store, all, &format!("X-GM-MSGID {ia}")), vec![1]);
        assert_eq!(
            hits(&store, all, &format!("OR X-GM-THRID {ia} X-GM-THRID 5")),
            vec![1]
        );
        assert_eq!(
            hits(&store, all, "X-GM-RAW \"rfc822msgid:<b@example.com>\""),
            vec![2]
        );
        assert_eq!(
            hits(&store, all, "X-GM-RAW \"in:inbox is:unread\""),
            vec![1]
        );
        assert_eq!(hits(&store, all, "X-GM-RAW \"has:attachment\""), vec![1]);
        assert_eq!(
            hits(&store, all, "X-GM-RAW \"from:grace -is:unread\""),
            vec![2]
        );
        assert_eq!(hits(&store, all, "X-GM-RAW noon"), vec![2]);
        assert_eq!(
            hits(&store, all, "HEADER Message-ID \"<c@example.com>\""),
            vec![3]
        );
        assert_eq!(
            hits(&store, all, "SUBJECT \"café\""),
            vec![3],
            "encoded words are decoded"
        );
        assert_eq!(hits(&store, all, "NOT SEEN"), vec![1]);
        assert_eq!(
            hits(&store, all, "SINCE 1-Jan-1970 BEFORE 2-Jan-1970"),
            vec![1, 2, 3]
        );
        assert_eq!(hits(&store, "INBOX", "ALL"), vec![1, 2]);

        let with_return = spec("RETURN (ALL) CHARSET UTF-8 UID 1:5");
        assert_eq!(with_return.ret, Some(vec!["ALL".to_owned()]));
        assert_eq!(with_return.keys, vec![Key::Uid(vec![(1, 5)])]);
        assert!(parse(&Parser::new(b"FROBNICATE").all().unwrap()).is_err());
        assert!(parse(&Parser::new(b"CHARSET KOI8-R ALL").all().unwrap()).is_err());
    }
}
