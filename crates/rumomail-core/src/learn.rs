//! Learning from what the user does: the **activity log**, the
//! **heartbeat** that learns from it, the **suggestions** it makes and the
//! **learned rules** the user accepted (or that RumoMail was sure enough
//! about to apply by itself).
//!
//! ```text
//! UI / MCP / canvas / automation ──ActivityNote──▶ ActivitySink (rumomail-learn recorder)
//!        (Mailbox::dispatch, reader dwell, …)          │ enrich off-thread (sender, list, labels),
//!                                                      │ skip one-time-code mail, batch
//!                                                      ▼
//!                                             LearningStore::append_activity  (romail.db, local only)
//!                                                      │
//!                         heartbeat (rumomail-learn) ────┘ consolidate → memory/YYYY-MM-DD.md
//!                                                        detect patterns → Suggestion rows
//!                                                        optional Roder pass → USER.md / MEMORY.md
//!                                                        nightly: promote, prune, HEARTBEAT-LOG.md
//! ```
//!
//! ## Privacy rules (binding for every crate)
//!
//! * The log stays on this Mac (`romail.db`), is never sent anywhere except
//!   as **aggregates** in the optional heartbeat prompt, and is pruned after
//!   [`ACTIVITY_RETENTION_DAYS`].
//! * It never holds message bodies, one-time codes (a message the code
//!   detector flags is not recorded at all), passwords or tokens. Subjects
//!   are cut to [`SUBJECT_MAX_CHARS`]; a clicked link is recorded as its
//!   domain only; a search as its first [`QUERY_MAX_CHARS`] characters.
//! * "Learn from what I do" ([`LearningConfig::record`]) off means nothing
//!   new is written; "Clear activity history" deletes every row.

use crate::error::{Error, Result};
use crate::filters::FilterAction;
use crate::ids::{AccountId, LabelId, MessageId, ThreadId, ThreadKey};
use crate::model::system_labels;
use crate::mutation::MailAction;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Rows older than this are deleted at heartbeat time.
pub const ACTIVITY_RETENTION_DAYS: u64 = 90;
/// Longest subject kept in a row (characters).
pub const SUBJECT_MAX_CHARS: usize = 120;
/// Longest search query kept in a row (characters).
pub const QUERY_MAX_CHARS: usize = 80;
/// Longest `value` kept in a row (characters).
pub const VALUE_MAX_CHARS: usize = 120;
/// Heartbeat runs kept in the history.
pub const RUN_HISTORY_KEEP: u32 = 200;

/// What happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    /// The reader showed the thread while the window was in front; `value`
    /// is the dwell time in milliseconds.
    Seen,
    /// The user opened the thread (enter, click, a notification).
    Opened,
    Archived,
    Trashed,
    /// Deleted for good (emptying Trash).
    Deleted,
    Spam,
    /// Back to where it came from: `value` = `inbox`, `trash`, `spam` or
    /// `snooze`.
    Restored,
    /// `value` = the label id.
    Labeled,
    /// `value` = the label id.
    Unlabeled,
    /// `value` = the destination label id.
    Moved,
    /// `value` = the wake time (milliseconds since the epoch).
    Snoozed,
    Starred,
    Unstarred,
    /// `value` = `on` / `off`.
    Muted,
    Replied,
    Forwarded,
    MarkedRead,
    MarkedUnread,
    Unsubscribed,
    /// `value` = the file extension (never the name).
    AttachmentOpened,
    /// `value` = the link's domain (never the URL).
    LinkClicked,
    /// `value` = the query, cut to [`QUERY_MAX_CHARS`].
    Searched,
    /// Derived at heartbeat time, never logged live: the mail arrived, was
    /// never seen and was archived or deleted unread, or still sits unread
    /// after [`IGNORED_AFTER_DAYS`] days.
    Ignored,
    /// The user told RumoMail what they want instead of a suggestion
    /// ("Tell RumoMail"): `sender` = its sender or domain, `value` = their
    /// own words, cut to [`VALUE_MAX_CHARS`] (never mail content).
    Instructed,
}

/// An unread Inbox message older than this, never seen, counts as ignored.
pub const IGNORED_AFTER_DAYS: u64 = 3;

impl ActivityKind {
    pub const ALL: [ActivityKind; 24] = [
        ActivityKind::Seen,
        ActivityKind::Opened,
        ActivityKind::Archived,
        ActivityKind::Trashed,
        ActivityKind::Deleted,
        ActivityKind::Spam,
        ActivityKind::Restored,
        ActivityKind::Labeled,
        ActivityKind::Unlabeled,
        ActivityKind::Moved,
        ActivityKind::Snoozed,
        ActivityKind::Starred,
        ActivityKind::Unstarred,
        ActivityKind::Muted,
        ActivityKind::Replied,
        ActivityKind::Forwarded,
        ActivityKind::MarkedRead,
        ActivityKind::MarkedUnread,
        ActivityKind::Unsubscribed,
        ActivityKind::AttachmentOpened,
        ActivityKind::LinkClicked,
        ActivityKind::Searched,
        ActivityKind::Ignored,
        ActivityKind::Instructed,
    ];

    /// The stored name (`snake_case`, as serde writes it).
    pub fn as_str(self) -> &'static str {
        match self {
            ActivityKind::Seen => "seen",
            ActivityKind::Opened => "opened",
            ActivityKind::Archived => "archived",
            ActivityKind::Trashed => "trashed",
            ActivityKind::Deleted => "deleted",
            ActivityKind::Spam => "spam",
            ActivityKind::Restored => "restored",
            ActivityKind::Labeled => "labeled",
            ActivityKind::Unlabeled => "unlabeled",
            ActivityKind::Moved => "moved",
            ActivityKind::Snoozed => "snoozed",
            ActivityKind::Starred => "starred",
            ActivityKind::Unstarred => "unstarred",
            ActivityKind::Muted => "muted",
            ActivityKind::Replied => "replied",
            ActivityKind::Forwarded => "forwarded",
            ActivityKind::MarkedRead => "marked_read",
            ActivityKind::MarkedUnread => "marked_unread",
            ActivityKind::Unsubscribed => "unsubscribed",
            ActivityKind::AttachmentOpened => "attachment_opened",
            ActivityKind::LinkClicked => "link_clicked",
            ActivityKind::Searched => "searched",
            ActivityKind::Ignored => "ignored",
            ActivityKind::Instructed => "instructed",
        }
    }

    pub fn parse(name: &str) -> Option<ActivityKind> {
        ActivityKind::ALL.into_iter().find(|k| k.as_str() == name)
    }

    /// For the activity viewer.
    pub fn label(self) -> &'static str {
        match self {
            ActivityKind::Seen => "Seen",
            ActivityKind::Opened => "Opened",
            ActivityKind::Archived => "Archived",
            ActivityKind::Trashed => "Trashed",
            ActivityKind::Deleted => "Deleted",
            ActivityKind::Spam => "Marked spam",
            ActivityKind::Restored => "Restored",
            ActivityKind::Labeled => "Labelled",
            ActivityKind::Unlabeled => "Label removed",
            ActivityKind::Moved => "Moved",
            ActivityKind::Snoozed => "Snoozed",
            ActivityKind::Starred => "Starred",
            ActivityKind::Unstarred => "Unstarred",
            ActivityKind::Muted => "Muted",
            ActivityKind::Replied => "Replied",
            ActivityKind::Forwarded => "Forwarded",
            ActivityKind::MarkedRead => "Marked read",
            ActivityKind::MarkedUnread => "Marked unread",
            ActivityKind::Unsubscribed => "Unsubscribed",
            ActivityKind::AttachmentOpened => "Opened attachment",
            ActivityKind::LinkClicked => "Clicked a link",
            ActivityKind::Searched => "Searched",
            ActivityKind::Ignored => "Ignored",
            ActivityKind::Instructed => "Told RumoMail",
        }
    }

    /// The user dealt with the mail without reading it: these, on a thread
    /// still unread and never seen, make it "ignored".
    pub fn is_dismissal(self) -> bool {
        matches!(
            self,
            ActivityKind::Archived | ActivityKind::Trashed | ActivityKind::Deleted
        )
    }

    /// A sign of interest in the thread.
    pub fn is_engagement(self) -> bool {
        matches!(
            self,
            ActivityKind::Opened
                | ActivityKind::Replied
                | ActivityKind::Forwarded
                | ActivityKind::Starred
                | ActivityKind::AttachmentOpened
                | ActivityKind::LinkClicked
        )
    }
}

/// Who did it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivitySource {
    Keyboard,
    Mouse,
    /// The Canvas agent (through its MCP profile).
    Canvas,
    /// A learned rule RumoMail applied by itself.
    Automation,
    /// An external MCP client.
    Mcp,
    /// Computed by the heartbeat (`Ignored`).
    Derived,
}

impl ActivitySource {
    pub const ALL: [ActivitySource; 6] = [
        ActivitySource::Keyboard,
        ActivitySource::Mouse,
        ActivitySource::Canvas,
        ActivitySource::Automation,
        ActivitySource::Mcp,
        ActivitySource::Derived,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ActivitySource::Keyboard => "keyboard",
            ActivitySource::Mouse => "mouse",
            ActivitySource::Canvas => "canvas",
            ActivitySource::Automation => "automation",
            ActivitySource::Mcp => "mcp",
            ActivitySource::Derived => "derived",
        }
    }

    pub fn parse(name: &str) -> Option<ActivitySource> {
        ActivitySource::ALL.into_iter().find(|s| s.as_str() == name)
    }

    pub fn label(self) -> &'static str {
        match self {
            ActivitySource::Keyboard => "Keyboard",
            ActivitySource::Mouse => "Mouse",
            ActivitySource::Canvas => "Canvas agent",
            ActivitySource::Automation => "Automation",
            ActivitySource::Mcp => "MCP",
            ActivitySource::Derived => "Heartbeat",
        }
    }

    /// The user's own hand: only these count as evidence of a habit.
    pub fn is_manual(self) -> bool {
        matches!(self, ActivitySource::Keyboard | ActivitySource::Mouse)
    }
}

/// One row of the activity log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivityRecord {
    /// Store row id (0 before it is written).
    pub id: i64,
    pub ts: Timestamp,
    pub account: Option<AccountId>,
    pub thread: Option<ThreadId>,
    pub message: Option<MessageId>,
    /// Lower-case sender address.
    pub sender: Option<String>,
    /// Lower-case sender domain.
    pub domain: Option<String>,
    /// The list's identity when the message offers `List-Unsubscribe`: the
    /// unsubscribe URL's host or the `mailto:` address.
    pub list: Option<String>,
    /// The message carries `List-Unsubscribe`.
    pub newsletter: bool,
    /// Cut to [`SUBJECT_MAX_CHARS`].
    pub subject: String,
    /// The thread's labels when it was recorded (`UNREAD` among them when
    /// it was unread).
    pub labels: Vec<LabelId>,
    pub kind: ActivityKind,
    pub value: Option<String>,
    pub source: ActivitySource,
    /// When the newest message of the thread arrived.
    pub msg_date: Option<Timestamp>,
}

impl ActivityRecord {
    /// A bare record (tests and derived rows fill in the rest).
    pub fn new(ts: Timestamp, kind: ActivityKind, source: ActivitySource) -> Self {
        Self {
            id: 0,
            ts,
            account: None,
            thread: None,
            message: None,
            sender: None,
            domain: None,
            list: None,
            newsletter: false,
            subject: String::new(),
            labels: Vec::new(),
            kind,
            value: None,
            source,
            msg_date: None,
        }
    }

    pub fn thread_key(&self) -> Option<ThreadKey> {
        Some(ThreadKey::new(self.account?, self.thread.clone()?))
    }

    pub fn was_unread(&self) -> bool {
        self.labels
            .iter()
            .any(|l| l.as_str() == system_labels::UNREAD)
    }

    /// Dwell time of a `Seen` row.
    pub fn dwell_ms(&self) -> Option<u64> {
        (self.kind == ActivityKind::Seen)
            .then(|| self.value.as_deref()?.parse().ok())
            .flatten()
    }
}

/// What the UI, the MCP server or an automation reports, before the
/// recorder looks the threads up. Cheap to build; [`ActivitySink::note`]
/// never blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityNote {
    pub ts: Timestamp,
    pub kind: ActivityKind,
    pub source: ActivitySource,
    /// Empty for `Searched`.
    pub threads: Vec<ThreadKey>,
    pub message: Option<MessageId>,
    pub value: Option<String>,
}

impl ActivityNote {
    pub fn new(kind: ActivityKind, source: ActivitySource, threads: Vec<ThreadKey>) -> Self {
        Self {
            ts: Timestamp::now(),
            kind,
            source,
            threads,
            message: None,
            value: None,
        }
    }

    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.value = Some(value.into());
        self
    }

    pub fn message(mut self, message: MessageId) -> Self {
        self.message = Some(message);
        self
    }

    pub fn at(mut self, ts: Timestamp) -> Self {
        self.ts = ts;
        self
    }
}

/// Where activity goes (the recorder in `rumomail-learn`). Implementations
/// must not block the caller: the UI thread calls this.
pub trait ActivitySink: Send + Sync {
    fn note(&self, note: ActivityNote);
}

/// The notes a mail action produces (one per kind; each carries every
/// thread of the action). Pure; shared by `Mailbox::dispatch` and the MCP
/// server so both agree on what an action means.
pub fn notes_for_action(action: &MailAction, source: ActivitySource) -> Vec<ActivityNote> {
    use ActivityKind as K;
    let threads = action.threads().to_vec();
    let one = |kind: K, value: Option<String>| ActivityNote {
        ts: Timestamp::now(),
        kind,
        source,
        threads: threads.clone(),
        message: None,
        value,
    };
    let label_note = |add: bool, id: &LabelId| -> ActivityNote {
        match (add, id.as_str()) {
            (true, system_labels::INBOX) => one(K::Restored, Some("inbox".into())),
            (false, system_labels::INBOX) => one(K::Archived, None),
            (true, system_labels::TRASH) => one(K::Trashed, None),
            (true, system_labels::SPAM) => one(K::Spam, None),
            (true, system_labels::UNREAD) => one(K::MarkedUnread, None),
            (false, system_labels::UNREAD) => one(K::MarkedRead, None),
            (true, system_labels::STARRED) => one(K::Starred, None),
            (false, system_labels::STARRED) => one(K::Unstarred, None),
            (true, _) => one(K::Labeled, Some(id.as_str().to_owned())),
            (false, _) => one(K::Unlabeled, Some(id.as_str().to_owned())),
        }
    };
    match action {
        MailAction::Archive { .. } => vec![one(K::Archived, None)],
        MailAction::Unarchive { .. } => vec![one(K::Restored, Some("inbox".into()))],
        MailAction::Trash { .. } => vec![one(K::Trashed, None)],
        MailAction::Untrash { .. } => vec![one(K::Restored, Some("trash".into()))],
        MailAction::MarkSpam { .. } => vec![one(K::Spam, None)],
        MailAction::UnmarkSpam { .. } => vec![one(K::Restored, Some("spam".into()))],
        MailAction::SetRead { read, .. } => {
            vec![one(
                if *read {
                    K::MarkedRead
                } else {
                    K::MarkedUnread
                },
                None,
            )]
        }
        MailAction::SetStarred { starred, .. } => {
            vec![one(if *starred { K::Starred } else { K::Unstarred }, None)]
        }
        MailAction::SetImportant { important, .. } => vec![one(
            if *important { K::Labeled } else { K::Unlabeled },
            Some(system_labels::IMPORTANT.into()),
        )],
        MailAction::ModifyLabels { delta, .. } => delta
            .add
            .iter()
            .map(|id| label_note(true, id))
            .chain(delta.remove.iter().map(|id| label_note(false, id)))
            .collect(),
        MailAction::Move { to, .. } => match to.as_str() {
            system_labels::TRASH => vec![one(K::Trashed, None)],
            system_labels::SPAM => vec![one(K::Spam, None)],
            system_labels::INBOX => vec![one(K::Restored, Some("inbox".into()))],
            _ => vec![one(K::Moved, Some(to.as_str().to_owned()))],
        },
        MailAction::ModifySharedLabels { add, remove, .. } => add
            .iter()
            .map(|id| one(K::Labeled, Some(format!("shared:{}", id.0))))
            .chain(
                remove
                    .iter()
                    .map(|id| one(K::Unlabeled, Some(format!("shared:{}", id.0)))),
            )
            .collect(),
        MailAction::Snooze { wake_at, .. } => {
            vec![one(K::Snoozed, Some(wake_at.0.to_string()))]
        }
        MailAction::Unsnooze { .. } => vec![one(K::Restored, Some("snooze".into()))],
        MailAction::SetMuted { muted, .. } => vec![one(
            K::Muted,
            Some(if *muted { "on" } else { "off" }.into()),
        )],
    }
}

/// The domain of a URL, for `LinkClicked` (never the URL itself).
pub fn link_domain(url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("mailto:") {
        return rest
            .split(['?', '&'])
            .next()
            .and_then(|addr| addr.rsplit_once('@'))
            .map(|(_, d)| d.to_ascii_lowercase())
            .filter(|d| !d.is_empty());
    }
    let host = crate::unsubscribe::url_host(url)?;
    let host = host.trim_start_matches("www.").to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Cut `text` to `max` characters (on a character boundary).
pub fn cut_chars(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((at, _)) => text[..at].to_owned(),
        None => text.to_owned(),
    }
}

/// Filter for [`LearningStore::list_activity`]. Newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivityFilter {
    pub kind: Option<ActivityKind>,
    pub source: Option<ActivitySource>,
    /// Sender address or domain contains this (case-insensitive).
    pub sender: Option<String>,
    pub since: Option<Timestamp>,
    /// Only rows with a larger id, oldest (by id) first: the heartbeat's
    /// "since the checkpoint" read. Without it, rows come newest (by the
    /// time they describe) first.
    pub after_id: Option<i64>,
    /// 1..=50_000.
    pub limit: u32,
}

// ---------------------------------------------------------------------------
// Suggestions and learned rules
// ---------------------------------------------------------------------------

/// What a suggestion proposes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionKind {
    /// Unsubscribe through the message's `List-Unsubscribe` (never
    /// automatic).
    Unsubscribe,
    /// New mail from the sender skips the Inbox and is marked read.
    AutoArchive,
    /// New mail from the sender (or domain) gets a label.
    AutoLabel,
    /// New mail from the sender skips the Inbox (stays unread).
    SkipInbox,
    /// Make the sender a VIP (always announced).
    Vip,
    /// New mail from the sender is marked read (stays in the Inbox). Only
    /// from a typed instruction ("Tell RumoMail"); never detected.
    MarkRead,
    /// A learned rule the user keeps reversing (moves its mail back to the
    /// Inbox, takes its label off, marks it unread): Accept removes the
    /// rule. Raised by the heartbeat, which pauses the rule until the user
    /// answers. `target` is the rule's sender or domain, `label_name` the
    /// rule's own words ("archiving mail from X as it arrives") and the
    /// id ends in `:rule<id>` ([`Suggestion::stopped_rule`]).
    StopRule,
}

impl SuggestionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SuggestionKind::Unsubscribe => "unsubscribe",
            SuggestionKind::AutoArchive => "auto_archive",
            SuggestionKind::AutoLabel => "auto_label",
            SuggestionKind::SkipInbox => "skip_inbox",
            SuggestionKind::Vip => "vip",
            SuggestionKind::MarkRead => "mark_read",
            SuggestionKind::StopRule => "stop_rule",
        }
    }

    pub fn parse(name: &str) -> Option<SuggestionKind> {
        [
            SuggestionKind::Unsubscribe,
            SuggestionKind::AutoArchive,
            SuggestionKind::AutoLabel,
            SuggestionKind::SkipInbox,
            SuggestionKind::Vip,
            SuggestionKind::MarkRead,
            SuggestionKind::StopRule,
        ]
        .into_iter()
        .find(|k| k.as_str() == name)
    }

    /// The Accept button's words.
    pub fn verb(self) -> &'static str {
        match self {
            SuggestionKind::Unsubscribe => "Unsubscribe",
            SuggestionKind::AutoArchive => "Auto-archive",
            SuggestionKind::AutoLabel => "Auto-label",
            SuggestionKind::SkipInbox => "Skip the Inbox",
            SuggestionKind::Vip => "Make VIP",
            SuggestionKind::MarkRead => "Mark read",
            SuggestionKind::StopRule => "Stop the rule",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionState {
    /// Waiting in Canvas.
    Open,
    /// The user accepted it (a rule, a VIP, an unsubscribe).
    Accepted,
    /// The user dismissed it: not suggested again for
    /// [`DISMISS_QUIET_DAYS`].
    Dismissed,
    /// RumoMail applied it by itself ("Automate what RumoMail is sure about").
    Auto,
    /// The user typed what they want instead ("Tell RumoMail") and a revised
    /// rule replaced it. Not suggested again; undoing the revision reopens
    /// it.
    Revised,
}

/// A dismissed suggestion is not made again for this long.
pub const DISMISS_QUIET_DAYS: u64 = 90;

impl SuggestionState {
    pub fn as_str(self) -> &'static str {
        match self {
            SuggestionState::Open => "open",
            SuggestionState::Accepted => "accepted",
            SuggestionState::Dismissed => "dismissed",
            SuggestionState::Auto => "auto",
            SuggestionState::Revised => "revised",
        }
    }
    pub fn parse(name: &str) -> Option<SuggestionState> {
        [
            SuggestionState::Open,
            SuggestionState::Accepted,
            SuggestionState::Dismissed,
            SuggestionState::Auto,
            SuggestionState::Revised,
        ]
        .into_iter()
        .find(|s| s.as_str() == name)
    }
}

/// Who proposed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionOrigin {
    /// The deterministic detectors.
    Patterns,
    /// The heartbeat's Roder pass (validated against the detectors'
    /// candidates and the known senders).
    Ai,
    /// The user typed it ("Tell RumoMail what you want instead"): a revised
    /// rule, applied at once and announced with Undo.
    User,
}

/// One suggestion. Its `id` is stable for the same proposal
/// ([`Suggestion::key`]), so dismissal is remembered across heartbeats.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Suggestion {
    pub id: String,
    pub kind: SuggestionKind,
    pub account: Option<AccountId>,
    /// Sender address, or a domain for a domain-wide label rule.
    pub target: String,
    /// The label of an `AutoLabel`.
    pub label: Option<LabelId>,
    /// The label's display name (for the reason line).
    pub label_name: Option<String>,
    /// One line: "You ignored 14 of 14 emails from X in the last month".
    pub reason: String,
    /// 0.0..=1.0.
    pub confidence: f64,
    /// Manual actions behind it.
    pub evidence: u32,
    pub state: SuggestionState,
    pub origin: SuggestionOrigin,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// A message offering `List-Unsubscribe` (for `Unsubscribe`).
    pub example: Option<(ThreadKey, MessageId)>,
}

impl Suggestion {
    /// `kind:account:target[:label]`.
    pub fn key(
        kind: SuggestionKind,
        account: Option<AccountId>,
        target: &str,
        label: Option<&LabelId>,
    ) -> String {
        let account = account.map_or_else(|| "*".to_owned(), |a| a.0.to_string());
        match label {
            Some(label) => format!(
                "{}:{account}:{}:{}",
                kind.as_str(),
                target.to_ascii_lowercase(),
                label.as_str()
            ),
            None => format!(
                "{}:{account}:{}",
                kind.as_str(),
                target.to_ascii_lowercase()
            ),
        }
    }

    /// The rule a [`SuggestionKind::StopRule`] is about.
    pub fn stopped_rule(&self) -> Option<i64> {
        if self.kind != SuggestionKind::StopRule {
            return None;
        }
        self.id.rsplit_once(":rule")?.1.parse().ok()
    }

    /// Whether this suggestion may be made again at `now`.
    pub fn may_resurface(&self, now: Timestamp) -> bool {
        match self.state {
            SuggestionState::Open => true,
            SuggestionState::Accepted | SuggestionState::Auto | SuggestionState::Revised => false,
            SuggestionState::Dismissed => {
                now.since(self.updated_at) >= Duration::from_secs(DISMISS_QUIET_DAYS * 24 * 3600)
            }
        }
    }
}

/// What a learned rule matches.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "match", content = "value", rename_all = "snake_case")]
pub enum RuleMatch {
    /// Exact sender address (lower case).
    Sender(String),
    /// Sender domain (lower case), including subdomains.
    Domain(String),
}

impl RuleMatch {
    pub fn matches(&self, from_email: &str) -> bool {
        let from = from_email.trim().to_ascii_lowercase();
        match self {
            RuleMatch::Sender(address) => from == *address,
            RuleMatch::Domain(domain) => from
                .rsplit_once('@')
                .is_some_and(|(_, d)| d == domain || d.ends_with(&format!(".{domain}"))),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            RuleMatch::Sender(address) => address.clone(),
            RuleMatch::Domain(domain) => format!("anyone at {domain}"),
        }
    }

    /// The address or domain, as stored.
    pub fn target(&self) -> &str {
        match self {
            RuleMatch::Sender(t) | RuleMatch::Domain(t) => t,
        }
    }
}

/// Most subject words a narrowed rule keeps.
pub const RULE_SUBJECT_WORDS_MAX: usize = 5;
/// Longest subject word (characters).
pub const RULE_SUBJECT_WORD_MAX_CHARS: usize = 40;

/// What narrows a learned rule beyond its sender or domain ("only the
/// receipts ones", "only when the subject says invoice", "only mail sent
/// to my alias"). Empty: every message from the sender. Checked on the
/// message as it arrives (subject, To and Cc are all there).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RuleConditions {
    /// The subject contains any of these (lower case, compared
    /// case-insensitively as substrings, so "receipt" covers "Receipts").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subject_any: Vec<String>,
    /// Sent to this address (To or Cc; lower case), for aliases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

impl RuleConditions {
    pub fn is_empty(&self) -> bool {
        self.subject_any.is_empty() && self.to.is_none()
    }

    /// Lower-cased, trimmed, deduplicated, capped. `Err` when a word or the
    /// address is unusable.
    pub fn normalized(&self) -> Result<RuleConditions> {
        let mut words: Vec<String> = Vec::new();
        for w in &self.subject_any {
            let w = w.trim().to_lowercase();
            if w.is_empty()
                || w.chars().count() > RULE_SUBJECT_WORD_MAX_CHARS
                || w.chars().any(char::is_control)
            {
                return Err(Error::Invalid("not a usable subject word".into()));
            }
            if !words.contains(&w) {
                words.push(w);
            }
        }
        if words.len() > RULE_SUBJECT_WORDS_MAX {
            return Err(Error::Invalid("too many subject words".into()));
        }
        let to = match &self.to {
            None => None,
            Some(to) => {
                let to = to.trim().to_ascii_lowercase();
                let ok = to.split_once('@').is_some_and(|(l, d)| {
                    !l.is_empty() && d.contains('.') && !to.contains(char::is_whitespace)
                });
                if !ok {
                    return Err(Error::Invalid("not an email address".into()));
                }
                Some(to)
            }
        };
        Ok(RuleConditions {
            subject_any: words,
            to,
        })
    }

    /// Whether a message with this subject, sent to these addresses, passes.
    pub fn matches(&self, subject: &str, recipients: &[&str]) -> bool {
        let subject_ok = self.subject_any.is_empty() || {
            let subject = subject.to_lowercase();
            self.subject_any
                .iter()
                .any(|w| subject.contains(w.as_str()))
        };
        let to_ok = self
            .to
            .as_deref()
            .is_none_or(|to| recipients.iter().any(|r| r.trim().eq_ignore_ascii_case(to)));
        subject_ok && to_ok
    }

    /// " whose subject mentions receipt or invoice", " sent to me@alias.com"
    /// (empty when there is nothing to add).
    pub fn describe(&self) -> String {
        let mut out = String::new();
        if !self.subject_any.is_empty() {
            out.push_str(" whose subject mentions ");
            out.push_str(&or_list(&self.subject_any));
        }
        if let Some(to) = &self.to {
            out.push_str(if out.is_empty() {
                " sent to "
            } else {
                " and sent to "
            });
            out.push_str(to);
        }
        out
    }
}

/// "a", "a or b", "a, b or c".
fn or_list(words: &[String]) -> String {
    match words {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleOrigin {
    /// The user accepted a suggestion.
    Accepted,
    /// RumoMail was sure enough to apply it by itself.
    Auto,
}

/// A local rule RumoMail applies to new mail as it arrives (every account
/// kind, including IMAP, which has no server filters). The action uses the
/// Gmail filter vocabulary of [`crate::filters`]; forwarding is never
/// allowed ([`LearnedRule::validate`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedRule {
    /// Store row id (0 before it is written).
    pub id: i64,
    pub account: AccountId,
    pub matcher: RuleMatch,
    /// What narrows it beyond the sender (empty for every rule written
    /// before narrowing existed).
    #[serde(default)]
    pub conditions: RuleConditions,
    pub action: FilterAction,
    pub origin: RuleOrigin,
    /// The suggestion it came from.
    pub suggestion: Option<String>,
    pub created_at: Timestamp,
}

impl LearnedRule {
    /// Whether the rule applies to `message` (its account, sender and
    /// conditions).
    pub fn matches(&self, message: &crate::model::Message) -> bool {
        if message.account_id != self.account || !self.matcher.matches(&message.from.email) {
            return false;
        }
        if self.conditions.is_empty() {
            return true;
        }
        let recipients: Vec<&str> = message
            .to
            .iter()
            .chain(&message.cc)
            .map(|a| a.email.as_str())
            .collect();
        self.conditions.matches(&message.subject, &recipients)
    }

    /// "noreply@waymo.com", "anyone at uber.com whose subject mentions
    /// receipt".
    pub fn describe_who(&self) -> String {
        format!("{}{}", self.matcher.describe(), self.conditions.describe())
    }

    /// Learned rules only file mail: never forward, never trash.
    pub fn validate(&self) -> Result<()> {
        if self.action.forward.is_some() {
            return Err(Error::Invalid("a learned rule cannot forward mail".into()));
        }
        if self.action.is_empty() {
            return Err(Error::Invalid("a learned rule needs an action".into()));
        }
        if self.conditions.normalized().ok().as_ref() != Some(&self.conditions) {
            return Err(Error::Invalid(
                "a learned rule's conditions are not usable".into(),
            ));
        }
        if self
            .action
            .add_label_ids
            .iter()
            .any(|l| matches!(l.as_str(), system_labels::TRASH | system_labels::SPAM))
        {
            return Err(Error::Invalid(
                "a learned rule never deletes or marks spam".into(),
            ));
        }
        Ok(())
    }
}

/// One heartbeat, for the run history in Settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatRun {
    pub id: i64,
    pub started_at: Timestamp,
    pub duration_ms: u64,
    /// The nightly deep pass ran.
    pub deep: bool,
    /// The Roder pass ran (and answered).
    pub ai: bool,
    /// A notification was posted.
    pub notified: bool,
    /// What changed, one line.
    pub summary: String,
}

/// The learning tables (`rumomail-store` implements it on `SqliteStore`;
/// `rumomail-learn` has an in-memory one for tests). Blocking.
pub trait LearningStore: Send + Sync + 'static {
    /// Append rows; returns how many were written.
    fn append_activity(&self, records: &[ActivityRecord]) -> Result<usize>;
    fn list_activity(&self, filter: &ActivityFilter) -> Result<Vec<ActivityRecord>>;
    /// Delete rows older than `before`.
    fn prune_activity(&self, before: Timestamp) -> Result<u64>;
    /// "Clear activity history".
    fn clear_activity(&self) -> Result<u64>;
    /// Small named values (checkpoint, last deep pass).
    fn learn_state(&self, key: &str) -> Result<Option<String>>;
    fn set_learn_state(&self, key: &str, value: &str) -> Result<()>;
    fn list_suggestions(&self) -> Result<Vec<Suggestion>>;
    fn upsert_suggestion(&self, suggestion: &Suggestion) -> Result<()>;
    fn delete_suggestion(&self, id: &str) -> Result<bool>;
    fn list_rules(&self) -> Result<Vec<LearnedRule>>;
    /// Returns the new row id.
    fn add_rule(&self, rule: &LearnedRule) -> Result<i64>;
    fn delete_rule(&self, id: i64) -> Result<bool>;
    /// Appends and keeps the newest [`RUN_HISTORY_KEEP`].
    fn append_run(&self, run: &HeartbeatRun) -> Result<i64>;
    /// Newest first.
    fn list_runs(&self, limit: u32) -> Result<Vec<HeartbeatRun>>;
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// `[heartbeat]`: the periodic learning turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeartbeatConfig {
    pub enabled: bool,
    /// `30m`, `1h`, `45m`, `2h30m`; clamped to 5 minutes .. 24 hours.
    pub every: String,
    /// `HH:MM-HH:MM` local time; the end may be earlier than the start
    /// (spans midnight); equal means all day.
    pub active_hours: String,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            every: "30m".into(),
            active_hours: "07:00-23:00".into(),
        }
    }
}

/// The interval when `every` does not parse.
pub const DEFAULT_HEARTBEAT_EVERY: Duration = Duration::from_secs(30 * 60);

impl HeartbeatConfig {
    /// `every` as a duration (clamped; the default when it does not parse).
    pub fn interval(&self) -> Duration {
        parse_duration(&self.every)
            .map(|d| d.clamp(Duration::from_secs(5 * 60), Duration::from_secs(24 * 3600)))
            .unwrap_or(DEFAULT_HEARTBEAT_EVERY)
    }

    /// `(start, end)` in minutes after local midnight; the default window
    /// when `active_hours` does not parse.
    pub fn window(&self) -> (u16, u16) {
        parse_window(&self.active_hours).unwrap_or((7 * 60, 23 * 60))
    }

    /// Whether `minute_of_day` is inside the active hours (start
    /// inclusive, end exclusive).
    pub fn is_active(&self, minute_of_day: u16) -> bool {
        let (start, end) = self.window();
        match start.cmp(&end) {
            std::cmp::Ordering::Equal => true,
            std::cmp::Ordering::Less => (start..end).contains(&minute_of_day),
            std::cmp::Ordering::Greater => minute_of_day >= start || minute_of_day < end,
        }
    }
}

/// `30m`, `1h`, `90s`, `2h30m`, `45` (minutes).
pub fn parse_duration(text: &str) -> Option<Duration> {
    let text = text.trim().to_ascii_lowercase();
    if text.is_empty() {
        return None;
    }
    if let Ok(minutes) = text.parse::<u64>() {
        return Some(Duration::from_secs(minutes * 60));
    }
    let mut total = 0u64;
    let mut number = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let n: u64 = number.parse().ok()?;
        number.clear();
        total += match c {
            'h' => n * 3600,
            'm' => n * 60,
            's' => n,
            _ => return None,
        };
    }
    (number.is_empty() && total > 0).then(|| Duration::from_secs(total))
}

/// `07:00-23:00` as minutes of the day (start, end); `None` if malformed.
pub fn parse_window(text: &str) -> Option<(u16, u16)> {
    let (a, b) = text.split_once('-')?;
    let minute = |s: &str| -> Option<u16> {
        let (h, m) = s.trim().split_once(':')?;
        let (h, m): (u16, u16) = (h.parse().ok()?, m.parse().ok()?);
        (h <= 24 && m < 60 && h * 60 + m <= 1440).then_some((h * 60 + m) % 1440)
    };
    Some((minute(a)?, minute(b)?))
}

/// `[learning]`: the activity log and what RumoMail does with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LearningConfig {
    /// "Learn from what I do": record the activity log. **On by default**
    /// (user decision, 2026-12-20).
    pub record: bool,
    /// "Automate what RumoMail is sure about": apply label rules backed by
    /// enough consistent manual labelling, announced in Canvas with Undo.
    /// **On by default** (user decision, 2026-12-20). Unsubscribing,
    /// deleting and anything outward-facing are never automatic.
    pub automate: bool,
    /// Let the heartbeat ask Roder (aggregates only) when it is available.
    pub ai_pass: bool,
}

impl Default for LearningConfig {
    fn default() -> Self {
        Self {
            record: true,
            automate: true,
            ai_pass: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutation::LabelDelta;

    fn key(id: &str) -> ThreadKey {
        ThreadKey::new(AccountId(1), id)
    }

    #[test]
    fn kind_and_source_names_round_trip() {
        for kind in ActivityKind::ALL {
            assert_eq!(ActivityKind::parse(kind.as_str()), Some(kind));
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
        }
        for source in ActivitySource::ALL {
            assert_eq!(ActivitySource::parse(source.as_str()), Some(source));
        }
        assert!(ActivitySource::Keyboard.is_manual());
        assert!(!ActivitySource::Automation.is_manual());
        assert!(!ActivitySource::Canvas.is_manual());
    }

    #[test]
    fn actions_map_to_kinds_with_their_source() {
        let threads = vec![key("a"), key("b")];
        let notes = notes_for_action(
            &MailAction::Archive {
                threads: threads.clone(),
            },
            ActivitySource::Mcp,
        );
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].kind, ActivityKind::Archived);
        assert_eq!(notes[0].source, ActivitySource::Mcp);
        assert_eq!(notes[0].threads, threads);

        let notes = notes_for_action(
            &MailAction::ModifyLabels {
                threads: threads.clone(),
                delta: LabelDelta::new(&["Label_7", "UNREAD"], &["INBOX", "Label_2"]),
            },
            ActivitySource::Keyboard,
        );
        let kinds: Vec<_> = notes.iter().map(|n| (n.kind, n.value.clone())).collect();
        assert_eq!(
            kinds,
            vec![
                (ActivityKind::Labeled, Some("Label_7".into())),
                (ActivityKind::MarkedUnread, None),
                (ActivityKind::Archived, None),
                (ActivityKind::Unlabeled, Some("Label_2".into())),
            ]
        );
        let moved = notes_for_action(
            &MailAction::Move {
                threads: threads.clone(),
                from: Some(LabelId::new("INBOX")),
                to: LabelId::new("TRASH"),
            },
            ActivitySource::Mouse,
        );
        assert_eq!(moved[0].kind, ActivityKind::Trashed);
        let snoozed = notes_for_action(
            &MailAction::Snooze {
                threads,
                wake_at: Timestamp(42),
            },
            ActivitySource::Keyboard,
        );
        assert_eq!(snoozed[0].kind, ActivityKind::Snoozed);
        assert_eq!(snoozed[0].value.as_deref(), Some("42"));
    }

    #[test]
    fn links_are_recorded_as_domains_only() {
        assert_eq!(
            link_domain("https://www.Example.com/reset?token=abc").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            link_domain("mailto:sam@Acme.io?subject=hi").as_deref(),
            Some("acme.io")
        );
        assert_eq!(link_domain("javascript:alert(1)"), None);
        assert_eq!(cut_chars("  héllo world ", 5), "héllo");
    }

    #[test]
    fn suggestion_keys_and_dismissal_quiet_period() {
        let id = Suggestion::key(
            SuggestionKind::AutoLabel,
            Some(AccountId(2)),
            "Bills@Acme.com",
            Some(&LabelId::new("Label_1")),
        );
        assert_eq!(id, "auto_label:2:bills@acme.com:Label_1");
        let now = Timestamp::from_secs(100 * 24 * 3600);
        let mut s = Suggestion {
            id,
            kind: SuggestionKind::AutoLabel,
            account: Some(AccountId(2)),
            target: "bills@acme.com".into(),
            label: Some(LabelId::new("Label_1")),
            label_name: Some("Bills".into()),
            reason: String::new(),
            confidence: 1.0,
            evidence: 6,
            state: SuggestionState::Dismissed,
            origin: SuggestionOrigin::Patterns,
            created_at: now,
            updated_at: now.minus(Duration::from_secs(89 * 24 * 3600)),
            example: None,
        };
        assert!(!s.may_resurface(now));
        s.updated_at = now.minus(Duration::from_secs(90 * 24 * 3600));
        assert!(s.may_resurface(now));
        s.state = SuggestionState::Accepted;
        assert!(!s.may_resurface(now));
    }

    #[test]
    fn rules_match_senders_and_domains_and_never_forward() {
        assert!(RuleMatch::Sender("a@x.com".into()).matches(" A@X.com"));
        assert!(!RuleMatch::Sender("a@x.com".into()).matches("b@x.com"));
        let domain = RuleMatch::Domain("acme.com".into());
        assert!(domain.matches("billing@acme.com"));
        assert!(domain.matches("no-reply@mail.acme.com"));
        assert!(!domain.matches("x@notacme.com"));
        let mut rule = LearnedRule {
            id: 0,
            account: AccountId(1),
            matcher: domain,
            conditions: RuleConditions::default(),
            action: FilterAction {
                add_label_ids: vec![LabelId::new("Label_1")],
                ..Default::default()
            },
            origin: RuleOrigin::Auto,
            suggestion: None,
            created_at: Timestamp(0),
        };
        assert!(rule.validate().is_ok());
        rule.action.forward = Some("x@evil.com".into());
        assert!(rule.validate().is_err());
        rule.action.forward = None;
        rule.action.add_label_ids = vec![LabelId::new("TRASH")];
        assert!(rule.validate().is_err());
        rule.action.add_label_ids = vec![LabelId::new("Label_1")];
        rule.conditions.subject_any = vec!["Receipt".into()];
        assert!(rule.validate().is_err(), "conditions are stored normalized");
        rule.conditions.subject_any = vec!["receipt".into()];
        assert!(rule.validate().is_ok());
    }

    #[test]
    fn conditions_narrow_a_rule_and_read_naturally() {
        let c = RuleConditions {
            subject_any: vec![" Receipt ".into(), "INVOICE".into(), "receipt".into()],
            to: Some(" Me+Rides@Example.com ".into()),
        }
        .normalized()
        .unwrap();
        assert_eq!(c.subject_any, vec!["receipt", "invoice"]);
        assert_eq!(c.to.as_deref(), Some("me+rides@example.com"));
        assert!(c.matches("Your Receipts for May", &["me+rides@example.com"]));
        assert!(!c.matches("Your Receipts for May", &["me@example.com"]));
        assert!(!c.matches("Trip summary", &["ME+rides@example.com"]));
        assert_eq!(
            c.describe(),
            " whose subject mentions receipt or invoice and sent to me+rides@example.com"
        );
        let three = RuleConditions {
            subject_any: vec!["a".into(), "b".into(), "c".into()],
            to: None,
        };
        assert_eq!(three.describe(), " whose subject mentions a, b or c");
        assert!(RuleConditions::default().matches("anything", &[]));
        assert!(
            RuleConditions {
                subject_any: vec!["x".repeat(41)],
                to: None
            }
            .normalized()
            .is_err()
        );
        assert!(
            RuleConditions {
                subject_any: Vec::new(),
                to: Some("not an address".into())
            }
            .normalized()
            .is_err()
        );
        // On a message: account, sender, subject and recipients.
        let rule = LearnedRule {
            id: 0,
            account: AccountId(1),
            matcher: RuleMatch::Domain("uber.com".into()),
            conditions: RuleConditions {
                subject_any: vec!["receipt".into()],
                to: None,
            },
            action: FilterAction {
                add_label_ids: vec![LabelId::new("Label_1")],
                ..Default::default()
            },
            origin: RuleOrigin::Accepted,
            suggestion: None,
            created_at: Timestamp(0),
        };
        assert_eq!(
            rule.describe_who(),
            "anyone at uber.com whose subject mentions receipt"
        );
        let mut m = crate::model::Message {
            account_id: AccountId(1),
            id: MessageId::new("m1"),
            thread_id: ThreadId::new("t1"),
            from: crate::model::Address::new("Uber", "noreply@uber.com"),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: "Your Tuesday trip receipt".into(),
            snippet: String::new(),
            date: Timestamp(0),
            label_ids: Vec::new(),
            size_estimate: 0,
            rfc822_message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            attachments: Vec::new(),
            history_id: None,
            unsubscribe: None,
            delivered_to: Vec::new(),
        };
        assert!(rule.matches(&m));
        m.subject = "Uber One: a new offer".into();
        assert!(!rule.matches(&m));
    }

    #[test]
    fn heartbeat_config_parses_and_defaults() {
        let c = HeartbeatConfig::default();
        assert!(c.enabled);
        assert_eq!(c.interval(), Duration::from_secs(1800));
        assert_eq!(c.window(), (420, 1380));
        assert!(c.is_active(7 * 60));
        assert!(!c.is_active(23 * 60));
        assert!(!c.is_active(3 * 60));
        let night = HeartbeatConfig {
            active_hours: "22:00-06:00".into(),
            every: "1h30m".into(),
            ..c.clone()
        };
        assert!(night.is_active(23 * 60) && night.is_active(60) && !night.is_active(12 * 60));
        assert_eq!(night.interval(), Duration::from_secs(5400));
        let odd = HeartbeatConfig {
            every: "soon".into(),
            active_hours: "always".into(),
            ..c.clone()
        };
        assert_eq!(odd.interval(), DEFAULT_HEARTBEAT_EVERY);
        assert_eq!(odd.window(), (420, 1380));
        assert_eq!(parse_duration("1m"), Some(Duration::from_secs(60)));
        let tiny = HeartbeatConfig {
            every: "1m".into(),
            ..c
        };
        assert_eq!(tiny.interval(), Duration::from_secs(300));
        assert_eq!(parse_duration("2x"), None);
        assert_eq!(parse_duration("45"), Some(Duration::from_secs(2700)));
    }
}
