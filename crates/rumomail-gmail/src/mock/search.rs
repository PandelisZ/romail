//! A small evaluator for [`SearchQuery`] over in-memory messages, shared by
//! the mock server (`q=` on `threads.list`) and the in-memory store.
//!
//! Terms are ANDed at thread level: a positive term must match at least one
//! message of the thread, a negated term must match none.

use rumomail_core::search::{Filter, Flag, Mailbox, SearchQuery};
use rumomail_core::{Address, Timestamp, system_labels};

/// What the evaluator needs to know about one message.
pub struct SearchDoc<'a> {
    pub from: &'a Address,
    pub to: &'a [Address],
    pub cc: &'a [Address],
    pub bcc: &'a [Address],
    pub subject: &'a str,
    /// Snippet and/or body text.
    pub text: &'a str,
    pub label_ids: Vec<&'a str>,
    /// Display names of the labels (for `label:name`).
    pub label_names: Vec<String>,
    pub filenames: Vec<&'a str>,
    pub date: Timestamp,
}

fn contains(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Every word of `needle` starts a word of `haystack` (prefix match).
fn words_match(haystack: &str, needle: &str) -> bool {
    let hay = haystack.to_lowercase();
    needle.to_lowercase().split_whitespace().all(|word| {
        hay.split(|c: char| !c.is_alphanumeric())
            .any(|token| token.starts_with(word))
            || hay.contains(word)
    })
}

fn address_matches(addresses: &[Address], needle: &str) -> bool {
    addresses.iter().any(|a| {
        contains(&a.email, needle) || a.name.as_deref().is_some_and(|n| contains(n, needle))
    })
}

fn label_matches(doc: &SearchDoc<'_>, wanted: &str) -> bool {
    let normalise = |s: &str| s.to_lowercase().replace([' ', '_'], "-");
    let wanted = normalise(wanted);
    doc.label_ids.iter().any(|id| normalise(id) == wanted)
        || doc.label_names.iter().any(|name| normalise(name) == wanted)
}

fn filter_matches(filter: &Filter, doc: &SearchDoc<'_>, now: Timestamp) -> bool {
    let has = |label: &str| doc.label_ids.contains(&label);
    match filter {
        Filter::Text(word) => {
            words_match(doc.subject, word)
                || words_match(doc.text, word)
                || address_matches(std::slice::from_ref(doc.from), word)
                || address_matches(doc.to, word)
                || address_matches(doc.cc, word)
        }
        Filter::Phrase(phrase) => contains(doc.subject, phrase) || contains(doc.text, phrase),
        Filter::From(v) => address_matches(std::slice::from_ref(doc.from), v),
        Filter::To(v) => address_matches(doc.to, v),
        Filter::Cc(v) => address_matches(doc.cc, v),
        Filter::Bcc(v) => address_matches(doc.bcc, v),
        Filter::Subject(v) => words_match(doc.subject, v),
        Filter::Label(v) => label_matches(doc, v),
        Filter::In(Mailbox::Anywhere) => true,
        Filter::In(mailbox) => mailbox.label_id().is_some_and(has),
        Filter::Is(Flag::Unread) => has(system_labels::UNREAD),
        Filter::Is(Flag::Read) => !has(system_labels::UNREAD),
        Filter::Is(Flag::Starred) => has(system_labels::STARRED),
        Filter::Is(Flag::Important) => has(system_labels::IMPORTANT),
        Filter::HasAttachment => !doc.filenames.is_empty(),
        Filter::Filename(v) => doc.filenames.iter().any(|f| contains(f, v)),
        Filter::Before(t) => doc.date < *t,
        Filter::After(t) => doc.date >= *t,
        Filter::OlderThanDays(days) => {
            doc.date < now.minus(std::time::Duration::from_secs(*days as u64 * 86_400))
        }
        Filter::NewerThanDays(days) => {
            doc.date >= now.minus(std::time::Duration::from_secs(*days as u64 * 86_400))
        }
    }
}

/// Whether a thread (its messages as docs) matches `query`. Messages in
/// Trash/Spam are ignored unless the query names those places.
pub fn thread_matches(query: &SearchQuery, docs: &[SearchDoc<'_>], now: Timestamp) -> bool {
    if query.is_empty() {
        return false;
    }
    let include_hidden = query.includes_spam_trash();
    let visible: Vec<&SearchDoc<'_>> = docs
        .iter()
        .filter(|d| {
            include_hidden
                || !(d.label_ids.contains(&system_labels::TRASH)
                    || d.label_ids.contains(&system_labels::SPAM))
        })
        .collect();
    if visible.is_empty() {
        return false;
    }
    query.terms.iter().all(|term| {
        let any = visible
            .iter()
            .any(|doc| filter_matches(&term.filter, doc, now));
        any != term.negated
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc<'a>(
        from: &'a Address,
        subject: &'a str,
        text: &'a str,
        labels: &[&'a str],
    ) -> SearchDoc<'a> {
        SearchDoc {
            from,
            to: &[],
            cc: &[],
            bcc: &[],
            subject,
            text,
            label_ids: labels.to_vec(),
            label_names: labels.iter().map(|l| l.to_string()).collect(),
            filenames: vec![],
            date: Timestamp::from_secs(1_700_000_000),
        }
    }

    #[test]
    fn terms_combine_at_thread_level() {
        let ada = Address::new("Ada Lovelace", "ada@example.org");
        let bob = Address::bare("bob@example.org");
        let docs = vec![
            doc(
                &ada,
                "Quarterly invoice",
                "Please find the invoice attached",
                &["INBOX", "UNREAD"],
            ),
            doc(&bob, "Re: Quarterly invoice", "Paid, thanks", &["SENT"]),
        ];
        let now = Timestamp::from_secs(1_700_100_000);
        let m = |q: &str| thread_matches(&SearchQuery::parse(q), &docs, now);
        assert!(m("invoice"));
        assert!(m("inv"), "prefix match");
        assert!(m("from:ada is:unread"));
        assert!(m("from:lovelace \"find the invoice\""));
        assert!(m("subject:quarterly in:sent"));
        assert!(!m("from:carol"));
        assert!(!m("invoice -from:bob"));
        assert!(m("invoice -from:carol"));
        assert!(m("newer_than:2d"));
        assert!(!m("older_than:2d"));
        assert!(!m("has:attachment"));
        assert!(!m(""));
    }

    #[test]
    fn trash_is_hidden_unless_named() {
        let ada = Address::bare("ada@example.org");
        let docs = vec![doc(&ada, "Deleted thing", "bye", &["TRASH"])];
        let now = Timestamp::now();
        assert!(!thread_matches(&SearchQuery::parse("deleted"), &docs, now));
        assert!(thread_matches(
            &SearchQuery::parse("deleted in:trash"),
            &docs,
            now
        ));
        assert!(thread_matches(
            &SearchQuery::parse("deleted in:anywhere"),
            &docs,
            now
        ));
    }
}
