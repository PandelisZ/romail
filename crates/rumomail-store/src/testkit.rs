//! Deterministic synthetic mail for tests and benchmarks (this crate's and
//! other crates'). Nothing here touches the network or real accounts.

use rumomail_core::backend::{RemoteMessage, RemoteThread};
use rumomail_core::ids::{AccountId, AttachmentId, LabelId, MessageId, ThreadId};
use rumomail_core::model::{Address, Attachment, Message, MessageBody};
use rumomail_core::store::{MailStore, RemoteBatch};
use rumomail_core::time::Timestamp;
use rumomail_core::{Result, model::system_labels};

/// A metadata-only message as the sync engine would produce it.
pub fn message(
    account: AccountId,
    id: &str,
    thread: &str,
    from: &str,
    subject: &str,
    date_ms: i64,
    labels: &[&str],
) -> RemoteMessage {
    RemoteMessage {
        message: Message {
            account_id: account,
            id: MessageId::new(id),
            thread_id: ThreadId::new(thread),
            from: Address::parse(from).unwrap_or_else(|| Address::bare(from)),
            to: vec![Address::bare("me@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: subject.to_owned(),
            snippet: format!("snippet of {id}"),
            date: Timestamp(date_ms),
            label_ids: labels.iter().map(|l| LabelId::new(*l)).collect(),
            size_estimate: 1024,
            rfc822_message_id: Some(format!("<{id}@mail.example>")),
            in_reply_to: None,
            references: Vec::new(),
            attachments: Vec::new(),
            history_id: None,
            unsubscribe: None,
            delivered_to: Vec::new(),
        },
        body: None,
        attachments_known: false,
    }
}

/// A non-inline attachment.
pub fn attachment(part_id: &str, filename: &str, size: u64) -> Attachment {
    Attachment {
        id: AttachmentId::new(format!("att-{part_id}")),
        part_id: part_id.to_owned(),
        filename: filename.to_owned(),
        mime_type: "application/octet-stream".to_owned(),
        size,
        content_id: None,
        inline: false,
    }
}

/// Small xorshift generator: deterministic across platforms and runs.
#[derive(Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    /// Uniform in `0..n` (`n > 0`).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// Words the generator draws from; skewed so a few are common and most are
/// rare, like real mail. [`COMMON_WORD`], [`TYPICAL_WORD`] and [`RARE_WORD`]
/// are stable handles for benchmarks.
const BASE_WORDS: &[&str] = &[
    "the",
    "meeting",
    "update",
    "project",
    "invoice",
    "report",
    "please",
    "review",
    "schedule",
    "tomorrow",
    "budget",
    "quarter",
    "team",
    "launch",
    "design",
    "feedback",
    "contract",
    "deadline",
    "customer",
    "release",
    "travel",
    "flight",
    "hotel",
    "receipt",
    "order",
    "shipping",
    "account",
    "security",
    "password",
    "welcome",
    "newsletter",
    "offer",
    "discount",
    "payment",
    "renewal",
    "support",
    "ticket",
    "issue",
    "deploy",
    "server",
    "database",
    "migration",
    "performance",
    "latency",
    "roadmap",
    "planning",
    "interview",
    "candidate",
    "onboarding",
    "holiday",
    "lunch",
    "dinner",
    "birthday",
    "photos",
    "family",
    "weekend",
    "reminder",
    "confirm",
    "cancel",
    "attached",
    "document",
    "draft",
    "final",
    "version",
    "approve",
    "signature",
    "legal",
    "policy",
    "insurance",
    "claim",
    "bank",
    "statement",
    "transfer",
    "tax",
    "salary",
    "bonus",
    "expense",
    "conference",
    "workshop",
    "webinar",
];

/// Appears in most messages (the worst case for search).
pub const COMMON_WORD: &str = "the";
/// Appears in a few percent of messages.
pub const TYPICAL_WORD: &str = "document";
/// Appears in a handful of messages.
pub const RARE_WORD: &str = "zyxquartz";

fn word(rng: &mut Rng) -> String {
    // Cubing a uniform draw skews towards low indices (the common words).
    let u = rng.below(1_000_000) as f64 / 1_000_000.0;
    let index = (u * u * u * 6_000.0) as usize;
    match BASE_WORDS.get(index) {
        Some(w) => (*w).to_owned(),
        None => format!("w{index}x"),
    }
}

fn words(rng: &mut Rng, count: u64) -> String {
    let mut out = String::new();
    for i in 0..count {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&word(rng));
    }
    out
}

/// Shape of a synthetic mailbox.
#[derive(Clone, Debug)]
pub struct MailboxSpec {
    pub seed: u64,
    /// Messages to generate (threads average ~2.5 messages).
    pub messages: usize,
    /// Timestamp of the newest message; older mail is spread backwards.
    pub newest_ms: i64,
    /// Percentage of messages that get a cached body.
    pub body_percent: u64,
    /// Number of distinct correspondents.
    pub correspondents: u64,
    /// User labels `Label_1..=Label_n` to spread over threads.
    pub user_labels: u64,
}

impl MailboxSpec {
    pub fn new(seed: u64, messages: usize) -> MailboxSpec {
        MailboxSpec {
            seed,
            messages,
            newest_ms: 1_780_000_000_000,
            body_percent: 30,
            correspondents: 800,
            user_labels: 12,
        }
    }
}

/// Generate the threads of a synthetic mailbox, newest first. Thread and
/// message ids are unique per `(account, seed)`.
pub fn synthetic_threads(account: AccountId, spec: &MailboxSpec) -> Vec<RemoteThread> {
    let mut rng = Rng::new(spec.seed ^ (account.0 as u64).wrapping_mul(0xA24B_AED4_963E_E407));
    let mut threads = Vec::new();
    let mut produced = 0usize;
    let mut date = spec.newest_ms;
    let mut thread_no = 0u64;
    while produced < spec.messages {
        thread_no += 1;
        // 1..=8 messages, mostly short threads.
        let len = match rng.below(100) {
            0..=44 => 1,
            45..=69 => 2,
            70..=84 => 3,
            85..=92 => 4,
            93..=96 => 6,
            _ => 8,
        }
        .min(spec.messages - produced);
        let thread_id = format!("t{:x}-{thread_no:08x}", spec.seed);
        let subject_len = 3 + rng.below(5);
        let subject = words(&mut rng, subject_len);
        let archived = rng.chance(65);
        let trashed = rng.chance(1);
        let spam = !trashed && rng.chance(1);
        let user_label = (spec.user_labels > 0 && rng.chance(25))
            .then(|| format!("Label_{}", 1 + rng.below(spec.user_labels)));
        let category = match rng.below(10) {
            0 => Some(system_labels::CATEGORY_PROMOTIONS),
            1 => Some(system_labels::CATEGORY_UPDATES),
            2 => Some(system_labels::CATEGORY_SOCIAL),
            _ => None,
        };
        // Messages of a thread are a few hours apart; the thread ends at
        // `date` and the next (older) thread ends a little earlier.
        let mut messages = Vec::with_capacity(len);
        for i in 0..len {
            produced += 1;
            let age_in_thread = (len - 1 - i) as i64 * (600_000 + rng.below(7_200_000) as i64);
            let person = rng.below(spec.correspondents);
            let sent = rng.chance(12);
            let from = if sent {
                Address::new("Me Myself", "me@example.com")
            } else {
                Address::new(
                    format!("Person{person} Surname{}", person % 97),
                    format!("person{person}@corp{}.example", person % 40),
                )
            };
            let mut labels: Vec<LabelId> = Vec::new();
            if trashed {
                labels.push(LabelId::new(system_labels::TRASH));
            } else if spam {
                labels.push(LabelId::new(system_labels::SPAM));
            } else if sent {
                labels.push(LabelId::new(system_labels::SENT));
            } else if !archived {
                labels.push(LabelId::new(system_labels::INBOX));
            }
            if !sent && i + 1 == len && rng.chance(20) {
                labels.push(LabelId::new(system_labels::UNREAD));
            }
            if rng.chance(3) {
                labels.push(LabelId::new(system_labels::STARRED));
            }
            if rng.chance(12) {
                labels.push(LabelId::new(system_labels::IMPORTANT));
            }
            if let Some(label) = &user_label {
                labels.push(LabelId::new(label.as_str()));
            }
            if let Some(category) = category {
                labels.push(LabelId::new(category));
            }
            let has_attachment = rng.chance(8);
            let snippet_len = 14 + rng.below(10);
            let mut snippet = words(&mut rng, snippet_len);
            if rng.below(20_000) == 0 {
                snippet.push(' ');
                snippet.push_str(RARE_WORD);
            }
            let body = if rng.chance(spec.body_percent) {
                let body_len = 60 + rng.below(140);
                Some(MessageBody {
                    plain: Some(format!("{snippet}\n\n{}", words(&mut rng, body_len))),
                    html: None,
                })
            } else {
                None
            };
            let id = format!("m{:x}-{thread_no:08x}-{i}", spec.seed);
            messages.push(RemoteMessage {
                message: Message {
                    account_id: account,
                    id: MessageId::new(id.as_str()),
                    thread_id: ThreadId::new(thread_id.as_str()),
                    to: if sent {
                        vec![Address::new(
                            format!("Person{person} Surname{}", person % 97),
                            format!("person{person}@corp{}.example", person % 40),
                        )]
                    } else {
                        vec![Address::new("Me Myself", "me@example.com")]
                    },
                    from,
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: Vec::new(),
                    subject: if i == 0 {
                        subject.clone()
                    } else {
                        format!("Re: {subject}")
                    },
                    snippet,
                    date: Timestamp(date - age_in_thread),
                    label_ids: labels,
                    size_estimate: 2_000 + rng.below(60_000),
                    rfc822_message_id: Some(format!("<{id}@mail.example>")),
                    in_reply_to: None,
                    references: Vec::new(),
                    attachments: if has_attachment {
                        vec![attachment("2", &format!("{}.pdf", word(&mut rng)), 48_000)]
                    } else {
                        Vec::new()
                    },
                    history_id: None,
                    unsubscribe: None,
                    delivered_to: Vec::new(),
                },
                attachments_known: has_attachment || body.is_some(),
                body,
            });
        }
        threads.push(RemoteThread {
            id: ThreadId::new(thread_id.as_str()),
            history_id: None,
            messages,
        });
        date -= 60_000 + rng.below(1_800_000) as i64;
    }
    threads
}

/// Generate a mailbox and write it through `apply_remote_batch` in batches
/// of 200 threads, the way the initial sync does. Returns the thread count.
pub fn seed_mailbox(
    store: &dyn MailStore,
    account: AccountId,
    spec: &MailboxSpec,
) -> Result<usize> {
    let threads = synthetic_threads(account, spec);
    let count = threads.len();
    let mut iter = threads.into_iter().peekable();
    while iter.peek().is_some() {
        let batch = RemoteBatch {
            threads: iter.by_ref().take(200).collect(),
            ..RemoteBatch::default()
        };
        store.apply_remote_batch(account, &batch)?;
    }
    Ok(count)
}
