//! "Ignored" is derived at heartbeat time, never logged live: a message
//! that arrived, was never seen, and was then archived or deleted unread by
//! the user, or that still sits unread in the Inbox after
//! [`IGNORED_AFTER_DAYS`] days. Each thread is counted once.

use rumomail_core::Result;
use rumomail_core::ids::{AccountId, ThreadId};
use rumomail_core::learn::{
    ActivityFilter, ActivityKind, ActivityRecord, ActivitySource, IGNORED_AFTER_DAYS,
    SUBJECT_MAX_CHARS, cut_chars,
};
use rumomail_core::model::system_labels;
use rumomail_core::query::{AccountScope, PageRequest, ThreadQuery};
use rumomail_core::store::MailStore;
use rumomail_core::time::Timestamp;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// How far back unread Inbox mail is considered.
pub const LOOKBACK_DAYS: u64 = 30;
/// Most Inbox threads read per beat for the "still unread" rule.
pub const MAX_INBOX_SCAN: u32 = 500;

#[derive(Default)]
struct Seen {
    looked: bool,
    ignored: bool,
}

/// The new `Ignored` rows at `now` (not yet written). `rows` are the log's
/// rows of the last [`LOOKBACK_DAYS`] days (any order).
pub fn derive(
    rows: &[ActivityRecord],
    mail: Option<&dyn MailStore>,
    now: Timestamp,
) -> Result<Vec<ActivityRecord>> {
    let mut state: HashMap<(AccountId, ThreadId), Seen> = HashMap::new();
    for r in rows {
        let (Some(a), Some(t)) = (r.account, &r.thread) else {
            continue;
        };
        let s = state.entry((a, t.clone())).or_default();
        match r.kind {
            ActivityKind::Ignored => s.ignored = true,
            ActivityKind::Seen
            | ActivityKind::Opened
            | ActivityKind::Replied
            | ActivityKind::Forwarded => s.looked = true,
            _ => {}
        }
    }
    let mut out = Vec::new();
    let mut taken: HashSet<(AccountId, ThreadId)> = HashSet::new();
    let mut ordered: Vec<&ActivityRecord> = rows.iter().collect();
    ordered.sort_by_key(|r| (r.ts, r.id));
    // 1. Dismissed unread and never seen.
    for r in ordered {
        if !r.kind.is_dismissal() || !r.source.is_manual() || !r.was_unread() {
            continue;
        }
        let (Some(a), Some(t)) = (r.account, r.thread.clone()) else {
            continue;
        };
        let s = &state[&(a, t.clone())];
        if s.looked || s.ignored || !taken.insert((a, t)) {
            continue;
        }
        let mut row = r.clone();
        row.id = 0;
        row.kind = ActivityKind::Ignored;
        row.source = ActivitySource::Derived;
        row.value = Some(format!("{} unread", r.kind.as_str()));
        out.push(row);
    }
    // 2. Still unread in the Inbox after three days.
    let Some(mail) = mail else {
        return Ok(out);
    };
    let old = now.minus(Duration::from_secs(IGNORED_AFTER_DAYS * 24 * 3600));
    let oldest = now.minus(Duration::from_secs(LOOKBACK_DAYS * 24 * 3600));
    let page = mail.list_threads(
        &ThreadQuery::inbox(AccountScope::All),
        &PageRequest::top(MAX_INBOX_SCAN),
    )?;
    for summary in page.threads {
        if !summary.unread || summary.last_date > old || summary.last_date < oldest {
            continue;
        }
        let key = (summary.key.account_id, summary.key.thread_id.clone());
        if state.get(&key).is_some_and(|s| s.looked || s.ignored) || !taken.insert(key) {
            continue;
        }
        let Some(detail) = mail.get_thread(&summary.key)? else {
            continue;
        };
        let Some(m) = detail
            .messages
            .iter()
            .map(|m| &m.message)
            .filter(|m| !m.has_label(system_labels::SENT))
            .max_by_key(|m| m.date)
        else {
            continue;
        };
        let mut row = ActivityRecord::new(now, ActivityKind::Ignored, ActivitySource::Derived);
        let sender = m.from.email.trim().to_ascii_lowercase();
        row.account = Some(summary.key.account_id);
        row.thread = Some(summary.key.thread_id.clone());
        row.message = Some(m.id.clone());
        row.domain = sender.rsplit_once('@').map(|(_, d)| d.to_owned());
        row.sender = Some(sender);
        row.newsletter = m.unsubscribe.is_some();
        row.list = m.unsubscribe.as_ref().and_then(|u| {
            u.url
                .as_deref()
                .and_then(rumomail_core::unsubscribe::url_host)
                .map(str::to_ascii_lowercase)
        });
        row.subject = cut_chars(&summary.subject, SUBJECT_MAX_CHARS);
        row.labels = summary.label_ids.clone();
        row.value = Some(format!("unread after {IGNORED_AFTER_DAYS} days"));
        row.msg_date = Some(m.date);
        out.push(row);
    }
    Ok(out)
}

/// The log's rows of the lookback window, for [`derive`].
pub fn lookback_filter(now: Timestamp) -> ActivityFilter {
    ActivityFilter {
        since: Some(now.minus(Duration::from_secs(LOOKBACK_DAYS * 24 * 3600))),
        limit: 50_000,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{DAY_MS, Mail, now};
    use rumomail_core::ids::LabelId;

    fn row(
        a: AccountId,
        thread: &str,
        kind: ActivityKind,
        unread: bool,
        ts: i64,
    ) -> ActivityRecord {
        let mut r = ActivityRecord::new(Timestamp(ts), kind, ActivitySource::Keyboard);
        r.account = Some(a);
        r.thread = Some(ThreadId::new(thread));
        r.sender = Some("news@letter.io".into());
        r.labels = if unread {
            vec![LabelId::new("UNREAD")]
        } else {
            vec![]
        };
        r
    }

    #[test]
    fn archived_unread_and_never_seen_is_ignored_once() {
        let a = AccountId(1);
        let t = now().0 - DAY_MS;
        let rows = vec![
            row(a, "t1", ActivityKind::Archived, true, t),
            // Seen first, then archived: not ignored.
            row(a, "t2", ActivityKind::Seen, true, t),
            row(a, "t2", ActivityKind::Archived, true, t + 1),
            // Archived after being read: not ignored.
            row(a, "t3", ActivityKind::Archived, false, t),
            // Trashed unread, twice: one row.
            row(a, "t4", ActivityKind::Trashed, true, t),
            row(a, "t4", ActivityKind::Trashed, true, t + 5),
        ];
        let mut agent = row(a, "t5", ActivityKind::Archived, true, t);
        agent.source = ActivitySource::Canvas;
        let mut rows = rows;
        rows.push(agent);
        let out = derive(&rows, None, now()).unwrap();
        let threads: Vec<_> = out.iter().map(|r| r.thread.clone().unwrap().0).collect();
        assert_eq!(threads, ["t1", "t4"]);
        assert!(out.iter().all(|r| r.kind == ActivityKind::Ignored
            && r.source == ActivitySource::Derived
            && r.sender.as_deref() == Some("news@letter.io")));
        // Already derived: nothing new.
        let mut again = rows.clone();
        again.extend(out);
        assert!(derive(&again, None, now()).unwrap().is_empty());
    }

    #[test]
    fn unread_in_the_inbox_after_three_days_is_ignored() {
        let mail = Mail::new();
        let a = mail.account();
        let n = now().0;
        mail.add(
            a,
            "m-old",
            "old",
            "News <news@letter.io>",
            "Old digest",
            n - 4 * DAY_MS,
            true,
        );
        mail.add(
            a,
            "m-new",
            "new",
            "news@letter.io",
            "New digest",
            n - DAY_MS,
            true,
        );
        mail.add(
            a,
            "m-seen",
            "seen",
            "news@letter.io",
            "Seen digest",
            n - 5 * DAY_MS,
            true,
        );
        mail.add(
            a,
            "m-ancient",
            "ancient",
            "news@letter.io",
            "Ancient",
            n - 60 * DAY_MS,
            true,
        );
        mail.add_labeled(
            a,
            "m-read",
            "read",
            "pal@x.com",
            "Read",
            n - 5 * DAY_MS,
            false,
            &["INBOX"],
        );
        let seen = row(a, "seen", ActivityKind::Seen, true, n - 4 * DAY_MS);
        let store = mail.store();
        let out = derive(&[seen], Some(store.as_ref()), now()).unwrap();
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(r.thread.as_ref().unwrap().as_str(), "old");
        assert_eq!(r.sender.as_deref(), Some("news@letter.io"));
        assert!(r.newsletter);
        assert_eq!(r.value.as_deref(), Some("unread after 3 days"));
    }
}
