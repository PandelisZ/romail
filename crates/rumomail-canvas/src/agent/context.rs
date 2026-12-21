//! What context a run sends to the model, and how it is bounded.
//!
//! The prompt carries a **digest**, never whole bodies: the agent fetches a
//! body it needs with `get_thread` / `get_message` (bounded and marked
//! untrusted by the MCP server). Everything mail-derived is fenced with
//! [`super::prompt::untrusted`] and has one-time codes redacted
//! ([`redact_codes`]: the platform's `OneTimeCodeScanner` when the app has
//! one, plus a conservative built-in pass that always runs) before it is
//! fenced.
//!
//! | Run | Context |
//! |---|---|
//! | Briefing | local date/time and time zone; `since` = last seen (else 24 h); accounts (alias, address); per new / changed Inbox thread since `since`, newest first, up to `max_context_threads`: ref, sender, subject, cleaned snippet (≤ 200 chars), labels, unread/starred, date, hints; the Waiting list (A16, ≤ 20); snoozes waking today; starred unread; failed outbox count; the briefing template |
//! | Refresh | the same digest since the briefing's `generated_at`, plus the document outline |
//! | Ask | the user's prompt (trusted), the document outline (block ids, kinds, first 120 chars, ≤ 4 k chars), the anchor's neighbourhood (≤ 3 blocks before it), referenced threads' digest lines |
//!
//! Total characters are capped at `CanvasConfig::max_context_chars`
//! (default 48 k): threads are dropped oldest-first and the prompt says how
//! many were left out ("+37 more; use search_threads").
//!
//! **Hints** are cheap deterministic guesses (question asked, deadline or
//! meeting words, newsletter/notification noise) that help the model and
//! drive the briefing RumoMail writes itself when the agent is unavailable
//! ([`crate::briefing::basic_blocks`]). They are labels on data, not
//! conclusions shown to the user.

use crate::blocks::MailRef;
use rumomail_core::ids::{AccountId, ThreadKey};
use rumomail_core::model::{Account, ThreadSummary, system_labels};
use rumomail_core::mutation::MutationState;
use rumomail_core::otp::{OneTimeCodeScanner, OtpInput, REDACTED_CODE, redact_code};
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, PageStart, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::time::Timestamp;
use rumomail_core::{LabelId, Result};
use std::collections::HashMap;

/// Max characters of a snippet in a digest line.
pub const SNIPPET_CHARS: usize = 200;
/// Max characters of a subject in a digest line.
pub const SUBJECT_CHARS: usize = 200;
/// Waiting-list entries in a briefing.
pub const MAX_WAITING: usize = 20;
/// Starred-unread entries in a briefing.
pub const MAX_STARRED: usize = 20;
/// Characters of the document outline in an ask.
pub const MAX_OUTLINE_CHARS: usize = 4_000;

/// A cheap guess about a thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Hint {
    /// Someone asked the user something.
    Question,
    /// Deadline words ("due", "by Friday", "expires").
    Deadline,
    /// Meeting words ("invitation", "agenda", "call").
    Meeting,
    /// A request or task ("please review", "action required").
    Task,
    /// Newsletter, promotion or automated notification.
    Noise,
}

impl Hint {
    pub fn name(self) -> &'static str {
        match self {
            Hint::Question => "question",
            Hint::Deadline => "deadline",
            Hint::Meeting => "meeting",
            Hint::Task => "task",
            Hint::Noise => "noise",
        }
    }
}

/// One digest line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadDigest {
    pub thread: MailRef,
    /// `Name <address>` of the newest sender.
    pub from: String,
    /// The sender's address alone (grouping noise by sender).
    pub from_email: String,
    pub subject: String,
    pub snippet: String,
    pub labels: Vec<String>,
    pub unread: bool,
    pub starred: bool,
    pub date: Timestamp,
    pub messages: u32,
    pub hints: Vec<Hint>,
}

impl ThreadDigest {
    pub fn has(&self, hint: Hint) -> bool {
        self.hints.contains(&hint)
    }

    /// Needs the user (not noise, and a question, task, deadline or
    /// meeting, or unread and starred/important).
    pub fn needs_user(&self) -> bool {
        !self.has(Hint::Noise)
            && (self.has(Hint::Question)
                || self.has(Hint::Task)
                || self.has(Hint::Deadline)
                || self.has(Hint::Meeting)
                || (self.unread && (self.starred || self.labels.iter().any(|l| l == "IMPORTANT"))))
    }

    fn line(&self) -> String {
        let mut flags = Vec::new();
        if self.unread {
            flags.push("unread");
        }
        if self.starred {
            flags.push("starred");
        }
        let hints: Vec<&str> = self.hints.iter().map(|h| h.name()).collect();
        format!(
            "- account={} thread={} | from: {} | subject: {} | date: {} | messages: {}{}{}{}\n  snippet: {}\n",
            self.thread.account,
            self.thread.thread.as_str(),
            self.from,
            self.subject,
            rumomail_ai::prompt::format_date(self.date),
            self.messages,
            if self.labels.is_empty() {
                String::new()
            } else {
                format!(" | labels: {}", self.labels.join(", "))
            },
            if flags.is_empty() {
                String::new()
            } else {
                format!(" | {}", flags.join(", "))
            },
            if hints.is_empty() {
                String::new()
            } else {
                format!(" | hints: {}", hints.join(", "))
            },
            self.snippet,
        )
    }

    /// Characters this line costs in a prompt.
    pub fn cost(&self) -> usize {
        self.from.len() + self.subject.len() + self.snippet.len() + 64
    }
}

/// An account line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountLine {
    pub id: AccountId,
    pub email: String,
    pub tag: String,
}

/// Everything a briefing (or refresh) run is told about the mailbox.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BriefingDigest {
    pub since: Timestamp,
    pub accounts: Vec<AccountLine>,
    /// New or changed Inbox threads since `since`, newest first.
    pub threads: Vec<ThreadDigest>,
    /// Threads waiting on someone else (A16), when the store can answer.
    pub waiting: Vec<ThreadDigest>,
    /// Snoozed threads that come back today.
    pub snoozes_today: Vec<ThreadDigest>,
    pub starred_unread: Vec<ThreadDigest>,
    pub failed_outbox: usize,
    /// New threads left out by the caps.
    pub omitted: usize,
}

/// What [`gather_briefing`] needs.
pub struct Gather<'a> {
    pub service: &'a dyn MailService,
    pub scanner: Option<&'a dyn OneTimeCodeScanner>,
    pub since: Timestamp,
    /// End of the local day (snoozes waking before this count as today).
    pub day_end: Timestamp,
    pub max_threads: usize,
    pub max_chars: usize,
}

/// Collect the briefing digest from the store. Reads only the local cache
/// (never the network). Sections the store cannot answer yet (e.g. the
/// Waiting view before store v7) are left empty, never an error.
pub fn gather_briefing(g: &Gather<'_>) -> Result<BriefingDigest> {
    let store = g.service.store();
    let accounts = store.list_accounts()?;
    let mut labels: LabelNames = HashMap::new();
    for account in &accounts {
        if let Ok(list) = store.list_labels(account.id) {
            for label in list {
                labels.insert((account.id, label.id.clone()), label.name.clone());
            }
        }
    }
    let ctx = DigestCtx {
        accounts: &accounts,
        labels: &labels,
        scanner: g.scanner,
    };

    // New Inbox threads since `since`, newest first, paging until older.
    let mut threads = Vec::new();
    let mut scanned = 0usize;
    let hard_cap = g.max_threads.saturating_mul(4).max(50);
    let mut start = PageStart::Top;
    let mut total_new = 0usize;
    'pages: loop {
        let page = store.list_threads(
            &ThreadQuery::inbox(AccountScope::All),
            &PageRequest {
                start: start.clone(),
                limit: 200,
            },
        )?;
        for summary in &page.threads {
            if summary.sort_date() < g.since {
                break 'pages;
            }
            total_new += 1;
            scanned += 1;
            if threads.len() < hard_cap {
                threads.push(ctx.digest(summary));
            }
            if scanned >= 5_000 {
                break 'pages;
            }
        }
        match page.next {
            Some(cursor) => start = PageStart::After(cursor),
            None => break,
        }
    }
    let mut omitted = total_new.saturating_sub(threads.len());
    omitted += fit(&mut threads, g.max_threads, g.max_chars);

    let first_page = |view: MailboxView, limit: u32| -> Vec<ThreadSummary> {
        store
            .list_threads(
                &ThreadQuery::new(AccountScope::All, view),
                &PageRequest::top(limit),
            )
            .map(|p| p.threads)
            .unwrap_or_default()
    };
    let waiting: Vec<ThreadDigest> = first_page(MailboxView::waiting(), MAX_WAITING as u32)
        .iter()
        .map(|s| ctx.digest(s))
        .collect();
    let starred_unread: Vec<ThreadDigest> = first_page(
        MailboxView::Label(LabelId::new(system_labels::STARRED)),
        100,
    )
    .iter()
    .filter(|s| s.unread)
    .take(MAX_STARRED)
    .map(|s| ctx.digest(s))
    .collect();
    let snoozes_today = match store.list_snoozes(AccountScope::All) {
        Ok(list) => {
            let keys: Vec<ThreadKey> = list
                .into_iter()
                .filter(|s| s.wake_at < g.day_end)
                .map(|s| s.key)
                .take(MAX_WAITING)
                .collect();
            if keys.is_empty() {
                Vec::new()
            } else {
                store
                    .get_thread_summaries(&keys)
                    .unwrap_or_default()
                    .iter()
                    .map(|s| ctx.digest(s))
                    .collect()
            }
        }
        Err(_) => Vec::new(),
    };
    let failed_outbox = store
        .list_mutations(AccountScope::All)
        .map(|m| {
            m.iter()
                .filter(|m| m.state == MutationState::Failed)
                .count()
        })
        .unwrap_or(0);
    Ok(BriefingDigest {
        since: g.since,
        accounts: accounts
            .iter()
            .map(|a| AccountLine {
                id: a.id,
                email: a.email.clone(),
                tag: a.alias.clone().unwrap_or_else(|| a.email.clone()),
            })
            .collect(),
        threads,
        waiting,
        snoozes_today,
        starred_unread,
        failed_outbox,
        omitted,
    })
}

/// Digest lines for specific threads (the threads an ask refers to).
pub fn digest_threads(
    service: &dyn MailService,
    scanner: Option<&dyn OneTimeCodeScanner>,
    keys: &[ThreadKey],
) -> Result<Vec<ThreadDigest>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let store = service.store();
    let accounts = store.list_accounts()?;
    let labels: LabelNames = HashMap::new();
    let ctx = DigestCtx {
        accounts: &accounts,
        labels: &labels,
        scanner,
    };
    Ok(store
        .get_thread_summaries(keys)?
        .iter()
        .map(|s| ctx.digest(s))
        .collect())
}

type LabelNames = HashMap<(AccountId, LabelId), String>;

struct DigestCtx<'a> {
    accounts: &'a [Account],
    labels: &'a LabelNames,
    scanner: Option<&'a dyn OneTimeCodeScanner>,
}

impl DigestCtx<'_> {
    fn digest(&self, s: &ThreadSummary) -> ThreadDigest {
        let account = self
            .accounts
            .iter()
            .find(|a| a.id == s.key.account_id)
            .map(|a| a.email.clone())
            .unwrap_or_default();
        let sender = s.participants.last();
        let from_email = sender.map(|a| a.email.to_lowercase()).unwrap_or_default();
        let from_name = sender.and_then(|a| a.name.clone());
        let from = match (&from_name, sender) {
            (Some(name), Some(a)) if !name.trim().is_empty() => format!("{} <{}>", name, a.email),
            (_, Some(a)) => a.email.clone(),
            _ => String::new(),
        };
        let (subject, snippet) = redact_codes(
            self.scanner,
            from_name.as_deref(),
            &from_email,
            &s.subject,
            &s.snippet,
        );
        let labels: Vec<String> = s
            .label_ids
            .iter()
            .filter_map(|id| {
                let raw = id.as_str();
                match raw {
                    system_labels::INBOX | system_labels::UNREAD | system_labels::STARRED => None,
                    _ if raw.starts_with("CATEGORY_") || raw == system_labels::IMPORTANT => {
                        Some(raw.to_owned())
                    }
                    _ => self
                        .labels
                        .get(&(s.key.account_id, id.clone()))
                        .cloned()
                        .filter(|name| !name.starts_with("Romail/")),
                }
            })
            .map(|l| rumomail_ai::prompt::truncate_chars(&rumomail_ai::prompt::clean_text(&l), 40))
            .collect();
        let hints = hints(&subject, &snippet, &from_email, &s.label_ids, s.starred);
        ThreadDigest {
            thread: MailRef {
                account,
                account_id: Some(s.key.account_id),
                thread: s.key.thread_id.clone(),
                message: None,
            },
            from: rumomail_ai::prompt::truncate_chars(&rumomail_ai::prompt::clean_text(&from), 120),
            from_email,
            subject: rumomail_ai::prompt::truncate_chars(
                &rumomail_ai::prompt::clean_text(&subject),
                SUBJECT_CHARS,
            ),
            snippet: rumomail_ai::prompt::truncate_chars(
                &rumomail_ai::prompt::clean_text(&snippet),
                SNIPPET_CHARS,
            ),
            labels,
            unread: s.unread,
            starred: s.starred,
            date: s.sort_date(),
            messages: s.message_count,
            hints,
        }
    }
}

/// Remove one-time codes from a subject and snippet. The platform scanner
/// runs first when there is one; then a conservative built-in pass replaces
/// code-shaped tokens (4–10 characters, at least 4 digits) in text that
/// talks about codes, so a message is never passed on with its code even
/// when no scanner is installed.
pub fn redact_codes(
    scanner: Option<&dyn OneTimeCodeScanner>,
    from_name: Option<&str>,
    from_email: &str,
    subject: &str,
    snippet: &str,
) -> (String, String) {
    let mut subject = subject.to_owned();
    let mut snippet = snippet.to_owned();
    if let Some(scanner) = scanner
        && let Some(code) = scanner.detect(&OtpInput {
            from_name,
            from_email,
            subject: &subject,
            plain: None,
            html_text: None,
            snippet: &snippet,
        })
    {
        subject = redact_code(&subject, &code);
        snippet = redact_code(&snippet, &code);
    }
    let talks_about_codes = looks_like_code_mail(&format!("{subject} {snippet}"));
    if talks_about_codes {
        subject = redact_code_tokens(&subject);
        snippet = redact_code_tokens(&snippet);
    }
    (subject, snippet)
}

const CODE_WORDS: &[&str] = &[
    "code",
    "verif",
    "one-time",
    "one time",
    "otp",
    "2fa",
    "two-factor",
    "two factor",
    "passcode",
    " pin ",
    " pin:",
    "sign in",
    "sign-in",
    "login",
    "log in",
    "security",
    "authenticat",
    "token",
    "confirm",
];

fn looks_like_code_mail(text: &str) -> bool {
    let lower = text.to_lowercase();
    CODE_WORDS.iter().any(|w| lower.contains(w))
}

/// Replace every token of 4–10 ASCII alphanumerics (optionally grouped by
/// one space or hyphen into two halves, "123 456") that has at least 4
/// digits.
pub fn redact_code_tokens(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let boundary_left = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
        if c.is_ascii_alphanumeric() && boundary_left {
            // Longest candidate: alnum run, optionally one separator, alnum run.
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_alphanumeric() {
                j += 1;
            }
            let mut end = j;
            if j + 1 < chars.len()
                && matches!(chars[j], ' ' | '-')
                && chars[j + 1].is_ascii_alphanumeric()
            {
                let mut k = j + 1;
                while k < chars.len() && chars[k].is_ascii_alphanumeric() {
                    k += 1;
                }
                let first: String = chars[i..j].iter().collect();
                let second: String = chars[j + 1..k].iter().collect();
                let both_digits = first.chars().all(|c| c.is_ascii_digit())
                    && second.chars().all(|c| c.is_ascii_digit());
                if both_digits && (2..=5).contains(&first.len()) && (2..=5).contains(&second.len())
                {
                    end = k;
                }
            }
            let token: String = chars[i..end]
                .iter()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            let digits = token.chars().filter(|c| c.is_ascii_digit()).count();
            if (4..=10).contains(&token.len()) && digits >= 4 && !looks_like_year(&token) {
                out.push_str(REDACTED_CODE);
            } else {
                out.extend(&chars[i..end]);
            }
            i = end;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

fn looks_like_year(token: &str) -> bool {
    token.len() == 4
        && token
            .parse::<u32>()
            .is_ok_and(|y| (1990..=2099).contains(&y))
}

const DEADLINE_WORDS: &[&str] = &[
    "deadline",
    "due ",
    "due:",
    "overdue",
    "by monday",
    "by tuesday",
    "by wednesday",
    "by thursday",
    "by friday",
    "by eod",
    "by end of",
    "by tomorrow",
    "by today",
    "expires",
    "expiring",
    "last day",
    "final reminder",
    "reminder:",
    "asap",
    "urgent",
];
const MEETING_WORDS: &[&str] = &[
    "invitation:",
    "invitation",
    "meeting",
    "agenda",
    "calendar",
    "call ",
    "zoom",
    "meet.google",
    "teams.microsoft",
    "reschedul",
    "rsvp",
    "webinar",
    "appointment",
];
const TASK_WORDS: &[&str] = &[
    "please review",
    "please sign",
    "action required",
    "action needed",
    "approve",
    "approval",
    "can you",
    "could you",
    "would you",
    "please send",
    "please confirm",
    "let me know",
    "your input",
    "feedback on",
    "todo",
    "to-do",
];
const NOISE_SENDERS: &[&str] = &[
    "noreply",
    "no-reply",
    "donotreply",
    "do-not-reply",
    "notifications",
    "notification",
    "newsletter",
    "news@",
    "mailer",
    "marketing",
    "promo",
    "digest",
    "updates@",
    "hello@",
    "info@",
];

fn hints(
    subject: &str,
    snippet: &str,
    from_email: &str,
    label_ids: &[LabelId],
    starred: bool,
) -> Vec<Hint> {
    let text = format!("{} {}", subject, snippet).to_lowercase();
    let mut out = Vec::new();
    let category_noise = label_ids.iter().any(|l| {
        matches!(
            l.as_str(),
            system_labels::CATEGORY_PROMOTIONS
                | system_labels::CATEGORY_SOCIAL
                | system_labels::CATEGORY_UPDATES
                | system_labels::CATEGORY_FORUMS
        )
    });
    let important = label_ids
        .iter()
        .any(|l| l.as_str() == system_labels::IMPORTANT);
    let sender_noise = NOISE_SENDERS.iter().any(|w| from_email.contains(w));
    let noise =
        (category_noise || sender_noise || text.contains("unsubscribe")) && !starred && !important;
    if noise {
        out.push(Hint::Noise);
    }
    if !noise && text.contains('?') {
        out.push(Hint::Question);
    }
    if DEADLINE_WORDS.iter().any(|w| text.contains(w)) {
        out.push(Hint::Deadline);
    }
    if MEETING_WORDS.iter().any(|w| text.contains(w)) {
        out.push(Hint::Meeting);
    }
    if !noise && TASK_WORDS.iter().any(|w| text.contains(w)) {
        out.push(Hint::Task);
    }
    out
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
        let cost = t.cost();
        if used + cost > max_chars {
            break;
        }
        used += cost;
        keep += 1;
    }
    threads.truncate(keep);
    before - threads.len()
}

/// Render the briefing digest as prompt text. The whole digest goes into one
/// untrusted fence (it is all mail-derived).
pub fn render_digest(digest: &BriefingDigest) -> String {
    let mut out = String::new();
    out.push_str("Accounts:\n");
    for a in &digest.accounts {
        if a.tag == a.email {
            out.push_str(&format!("- {}\n", a.email));
        } else {
            out.push_str(&format!("- {} ({})\n", a.email, a.tag));
        }
    }
    out.push_str(&format!(
        "\nNew or changed Inbox conversations since {} ({}{}):\n",
        rumomail_ai::prompt::format_date(digest.since),
        digest.threads.len(),
        if digest.omitted > 0 {
            format!(
                "; {} more left out to keep this short: use search_threads / list_threads to see them",
                digest.omitted
            )
        } else {
            String::new()
        }
    ));
    if digest.threads.is_empty() {
        out.push_str("(none)\n");
    }
    for t in &digest.threads {
        out.push_str(&t.line());
    }
    let mut section = |title: &str, list: &[ThreadDigest]| {
        if !list.is_empty() {
            out.push_str(&format!("\n{title}:\n"));
            for t in list {
                out.push_str(&t.line());
            }
        }
    };
    section(
        "Waiting for someone else's reply (the user wrote last)",
        &digest.waiting,
    );
    section(
        "Snoozed conversations coming back today",
        &digest.snoozes_today,
    );
    section("Starred and unread", &digest.starred_unread);
    if digest.failed_outbox > 0 {
        out.push_str(&format!(
            "\nOutbox: {} message(s) or change(s) failed to send.\n",
            digest.failed_outbox
        ));
    }
    out
}

/// Render digest lines (an ask's referenced threads).
pub fn render_lines(list: &[ThreadDigest]) -> String {
    list.iter().map(ThreadDigest::line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::ids::ThreadId;

    fn digest(i: usize) -> ThreadDigest {
        ThreadDigest {
            thread: MailRef {
                account: "a@example.com".into(),
                account_id: None,
                thread: ThreadId::new(format!("t{i}")),
                message: None,
            },
            from: "Sam".into(),
            from_email: "sam@example.com".into(),
            subject: "s".repeat(100),
            snippet: "x".repeat(200),
            labels: vec![],
            unread: true,
            starred: false,
            date: Timestamp(i as i64),
            messages: 1,
            hints: vec![],
        }
    }

    #[test]
    fn fit_keeps_the_newest_within_both_caps() {
        let mut threads: Vec<_> = (0..500).map(digest).collect();
        let dropped = fit(&mut threads, 150, 48_000);
        assert!(threads.len() <= 150);
        assert_eq!(dropped, 500 - threads.len());
        assert_eq!(threads[0].thread.thread.as_str(), "t0", "order is kept");
        let mut few: Vec<_> = (0..3).map(digest).collect();
        assert_eq!(fit(&mut few, 150, 48_000), 0);
        let mut tight: Vec<_> = (0..10).map(digest).collect();
        let dropped = fit(&mut tight, 150, 1_000);
        assert_eq!(tight.len(), 2, "two lines of ~370 chars fit in 1000");
        assert_eq!(dropped, 8);
    }

    #[test]
    fn built_in_code_redaction_catches_codes_but_not_ordinary_numbers() {
        let (s, p) = redact_codes(
            None,
            None,
            "noreply@github.com",
            "Your GitHub verification code",
            "Use 482913 to sign in. Code expires in 10 minutes. Ref 2026.",
        );
        assert!(!p.contains("482913"), "{p}");
        assert!(p.contains(REDACTED_CODE));
        assert!(p.contains("10 minutes") && p.contains("2026"), "{p}");
        assert_eq!(s, "Your GitHub verification code");
        let (_, grouped) = redact_codes(None, None, "x@y", "Login code", "Code: 482 913");
        assert!(
            !grouped.contains("482") && !grouped.contains("913"),
            "{grouped}"
        );
        let (_, alnum) = redact_codes(None, None, "x@y", "Sign in", "Your code is G7K2M9Q4");
        assert!(!alnum.contains("G7K2M9Q4"), "{alnum}");
        // Mail that does not talk about codes is left alone.
        let (invoice_subject, invoice) = redact_codes(
            None,
            None,
            "billing@example.com",
            "Invoice 448812",
            "Total 1299 due on Friday",
        );
        assert_eq!(invoice_subject, "Invoice 448812");
        assert_eq!(invoice, "Total 1299 due on Friday");
    }

    #[test]
    fn hints_classify_questions_deadlines_meetings_tasks_and_noise() {
        let h = |subject: &str, snippet: &str, from: &str, labels: &[&str]| {
            let labels: Vec<LabelId> = labels.iter().map(|l| LabelId::new(*l)).collect();
            hints(subject, snippet, from, &labels, false)
        };
        assert_eq!(
            h(
                "Contract",
                "Can you send it by Friday?",
                "sam@acme.com",
                &[]
            ),
            vec![Hint::Question, Hint::Deadline, Hint::Task]
        );
        assert_eq!(
            h("Invitation: Q3 review @ Mon 10:00", "", "cal@acme.com", &[]),
            vec![Hint::Meeting]
        );
        assert_eq!(
            h(
                "50% off?",
                "Unsubscribe here",
                "deals@shop.com",
                &["CATEGORY_PROMOTIONS"]
            ),
            vec![Hint::Noise]
        );
        assert_eq!(
            h("Weekly digest", "", "noreply@service.com", &[]),
            vec![Hint::Noise]
        );
    }
}
