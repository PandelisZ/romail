//! What context a run sends to the model, and how it is bounded.
//!
//! The prompt carries a **digest**, never whole bodies: the agent fetches a
//! body it needs with `get_thread` / `get_message` (bounded and marked
//! untrusted by the MCP server). Everything mail-derived is fenced with
//! [`super::prompt::untrusted`] and has one-time codes redacted
//! (`OneTimeCodeScanner` → `otp::REDACTED_CODE`) before it is fenced.
//!
//! | Run | Context |
//! |---|---|
//! | Briefing | local date/time and time zone; `since` = last seen (else 24 h); accounts (alias, address, unread); per new / changed thread since `since`, newest first, up to `max_context_threads`: ref, sender, subject, cleaned snippet (≤ 200 chars), labels, unread/starred, date; the Waiting list (A16, ≤ 20); snoozes waking today; starred unread; failed outbox count; the briefing template |
//! | Refresh | the same digest since the briefing's `generated_at`, plus the document outline |
//! | Ask | the user's prompt (trusted), the document outline (block ids, kinds, first 120 chars, ≤ 4 k chars), the anchor's neighbourhood (≤ 3 blocks before it, full text), referenced threads' digest lines |
//!
//! Total characters are capped at `CanvasConfig::max_context_chars`
//! (default 48 k): threads are dropped oldest-first, then snippets shortened,
//! and the prompt says how many were left out ("+37 more; use
//! search_threads").

use crate::blocks::MailRef;
use romail_core::time::Timestamp;

/// One digest line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadDigest {
    pub thread: MailRef,
    pub from: String,
    pub subject: String,
    pub snippet: String,
    pub labels: Vec<String>,
    pub unread: bool,
    pub starred: bool,
    pub date: Timestamp,
}

/// The bounded context of one run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunContext {
    pub threads: Vec<ThreadDigest>,
    pub waiting: Vec<ThreadDigest>,
    /// Threads left out by the caps.
    pub omitted: usize,
    pub outline: String,
}

/// Fit `threads` (newest first) into `max_threads` and `max_chars`
/// (counting the digest line of each). Returns how many were dropped.
/// Pure; the engine renders the kept lines.
pub fn fit(threads: &mut Vec<ThreadDigest>, max_threads: usize, max_chars: usize) -> usize {
    let before = threads.len();
    threads.truncate(max_threads);
    let mut used = 0usize;
    let mut keep = 0usize;
    for t in threads.iter() {
        let cost = t.from.len() + t.subject.len() + t.snippet.len() + 64;
        if used + cost > max_chars {
            break;
        }
        used += cost;
        keep += 1;
    }
    threads.truncate(keep);
    before - threads.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use romail_core::ids::ThreadId;

    #[test]
    fn fit_keeps_the_newest_within_both_caps() {
        let digest = |i: usize| ThreadDigest {
            thread: MailRef {
                account: "a@example.com".into(),
                account_id: None,
                thread: ThreadId::new(format!("t{i}")),
                message: None,
            },
            from: "Sam".into(),
            subject: "s".repeat(100),
            snippet: "x".repeat(200),
            labels: vec![],
            unread: true,
            starred: false,
            date: Timestamp(i as i64),
        };
        let mut threads: Vec<_> = (0..500).map(digest).collect();
        let dropped = fit(&mut threads, 150, 48_000);
        assert!(threads.len() <= 150);
        assert_eq!(dropped, 500 - threads.len());
        assert_eq!(threads[0].thread.thread.as_str(), "t0", "order is kept");
        let mut few: Vec<_> = (0..3).map(digest).collect();
        assert_eq!(fit(&mut few, 150, 48_000), 0);
    }
}
