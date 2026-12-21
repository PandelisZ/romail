//! Deterministic, realistic-looking mailbox contents for tests, benchmarks
//! and demo mode. Everything is invented; domains are reserved example ones.

use super::state::{Mailbox, MockAttachment, MockLabel, MockMessage};
use crate::util::Prng;
use rumomail_core::{Address, Timestamp};

/// How to fill a mailbox.
#[derive(Clone, Debug)]
pub struct SeedOptions {
    /// Same seed, same mailbox.
    pub seed: u64,
    /// Number of threads to generate (thousands are fine).
    pub threads: usize,
    /// The newest message is dated shortly before this (default: now).
    pub now: Option<Timestamp>,
    /// Days the mail is spread over.
    pub span_days: u32,
}

impl Default for SeedOptions {
    fn default() -> Self {
        SeedOptions {
            seed: 1,
            threads: 200,
            now: None,
            span_days: 120,
        }
    }
}

const PEOPLE: &[(&str, &str)] = &[
    ("Priya Raman", "priya.raman@northwind.example"),
    ("Marcus Oyelaran", "marcus@northwind.example"),
    ("Sofia Lindqvist", "sofia.lindqvist@northwind.example"),
    ("Dmitri Volkov", "dvolkov@contoso.example"),
    ("Hannah Becker", "hannah.becker@contoso.example"),
    ("Kenji Watanabe", "kenji@fabrikam.example"),
    ("Amara Nwosu", "amara.nwosu@fabrikam.example"),
    ("Lucía Fernández", "lucia@tailspin.example"),
    ("Tom Whitfield", "tom.whitfield@example.org"),
    ("Grace Okafor", "grace.okafor@example.org"),
    ("Noah Stein", "noah@example.net"),
    ("Élodie Marchand", "elodie.marchand@example.net"),
    ("Mum", "margaret.morgan@example.org"),
    ("Jonas Weber", "jonas.weber@example.com"),
    ("Aisha Khan", "aisha.khan@example.com"),
    ("Ben Carter", "ben.carter@example.com"),
];

const WORK_SUBJECTS: &[&str] = &[
    "Q3 roadmap review",
    "Atlas launch checklist",
    "Design review: onboarding flow",
    "Incident retro: API latency on Tuesday",
    "Budget sign-off needed by Friday",
    "Hiring loop for the platform role",
    "Customer feedback from the Fabrikam pilot",
    "Proposal: move sync to the background queue",
    "Notes from today's standup",
    "Contract renewal terms",
    "Borealis migration plan",
    "Draft of the investor update",
    "Offsite agenda and travel",
    "Performance numbers for the new cache",
    "Security questionnaire from Contoso",
    "Can you review my PR before lunch?",
    "Follow-up on pricing discussion",
    "Weekly metrics digest",
];

const PERSONAL_SUBJECTS: &[&str] = &[
    "Dinner on Saturday?",
    "Photos from the hike",
    "Flat viewing next week",
    "Happy birthday!",
    "Book club: next pick",
    "Weekend plans",
    "Recipe you asked for",
    "Are you coming to the wedding?",
];

const OPENERS: &[&str] = &[
    "Hi Alex,",
    "Hey,",
    "Hello Alex,",
    "Morning!",
    "Quick one:",
    "Alex,",
];

const SENTENCES: &[&str] = &[
    "I went through the document last night and left a few comments inline.",
    "Could you take a look before Thursday so we can lock the scope?",
    "The numbers look better than last quarter, though churn is still a concern.",
    "We should loop in legal before we send anything to the customer.",
    "I think the second option is cleaner, but it does push the date by a week.",
    "Let me know if the timing works for you; I can move things around.",
    "Attaching the latest version so everyone is looking at the same thing.",
    "The staging environment is back up, so testing can resume this afternoon.",
    "Thanks for turning this around so quickly.",
    "I'm not sure we have the budget for that this quarter.",
    "Happy to jump on a call if that's easier than going back and forth here.",
    "The customer asked whether we can support single sign-on by the autumn.",
    "I've booked the large room from two to three.",
    "No rush on this, next week is fine.",
    "Can you confirm the final headcount by end of day?",
    "The latency regression came from the new index; the rollback fixed it.",
    "I'll send a summary to the wider team once we've agreed on next steps.",
    "Let's keep the first release small and learn from it.",
];

const CLOSERS: &[&str] = &["Thanks,", "Cheers,", "Best,", "Talk soon,", "Thanks a lot,"];

const REPLIES: &[&str] = &[
    "Sounds good to me. I'll have comments back by tomorrow.",
    "Thanks, this is really helpful. One question: who owns the rollout plan?",
    "I can do Thursday afternoon. Does 3pm work?",
    "Agreed. Let's go with the second option.",
    "Looping in Priya, who has more context on the contract side.",
    "Done, see the updated doc.",
    "I'd rather not rush this. Can we push to next sprint?",
    "Great news! Congratulations to the whole team.",
];

struct Bulk {
    name: &'static str,
    email: &'static str,
    category: &'static str,
    label: Option<&'static str>,
    subjects: &'static [&'static str],
}

const BULK: &[Bulk] = &[
    Bulk {
        name: "The Morning Dispatch",
        email: "newsletter@dispatch.example",
        category: "CATEGORY_PROMOTIONS",
        label: Some("Newsletters"),
        subjects: &[
            "Today: chips, tariffs and a very large telescope",
            "The week in five charts",
            "What everyone got wrong about remote work",
            "Your Sunday long reads",
        ],
    },
    Bulk {
        name: "Skyline Air",
        email: "no-reply@skyline-air.example",
        category: "CATEGORY_UPDATES",
        label: Some("Travel"),
        subjects: &[
            "Your booking confirmation: LIS to AMS",
            "Check in now for your flight tomorrow",
            "Your e-ticket receipt",
        ],
    },
    Bulk {
        name: "Parcelway",
        email: "tracking@parcelway.example",
        category: "CATEGORY_UPDATES",
        label: None,
        subjects: &[
            "Your parcel is out for delivery",
            "We missed you: rearrange delivery",
            "Delivered: your parcel has arrived",
        ],
    },
    Bulk {
        name: "Ledgerly",
        email: "receipts@ledgerly.example",
        category: "CATEGORY_UPDATES",
        label: Some("Receipts"),
        subjects: &[
            "Receipt for your payment",
            "Your invoice is ready",
            "Payment received, thank you",
        ],
    },
    Bulk {
        name: "CodeHarbor",
        email: "notifications@codeharbor.example",
        category: "CATEGORY_FORUMS",
        label: None,
        subjects: &[
            "[atlas/core] Fix race in outbox replay (#482)",
            "[atlas/core] CI failed on main",
            "[atlas/web] Bump dependencies (#97)",
            "[borealis/infra] Review requested: terraform cleanup (#211)",
        ],
    },
    Bulk {
        name: "Linkwell",
        email: "updates@linkwell.example",
        category: "CATEGORY_SOCIAL",
        label: None,
        subjects: &[
            "You have 3 new connection requests",
            "Priya Raman commented on your post",
            "People are looking at your profile",
        ],
    },
    Bulk {
        name: "Fernhill Market",
        email: "offers@fernhill.example",
        category: "CATEGORY_PROMOTIONS",
        label: None,
        subjects: &[
            "48 hours only: 20% off everything",
            "New arrivals picked for you",
            "Last chance: free delivery ends tonight",
        ],
    },
];

const USER_LABELS: &[(&str, &str, &str)] = &[
    ("Work", "#4a86e8", "#ffffff"),
    ("Receipts", "#16a766", "#ffffff"),
    ("Travel", "#ffad47", "#000000"),
    ("Newsletters", "#a479e2", "#ffffff"),
    ("Projects/Atlas", "#e66550", "#ffffff"),
    ("Projects/Borealis", "#2da2bb", "#ffffff"),
    ("Follow up", "#fad165", "#000000"),
];

fn paragraph(rng: &mut Prng, sentences: u64) -> String {
    (0..sentences)
        .map(|_| *rng.pick(SENTENCES))
        .collect::<Vec<_>>()
        .join(" ")
}

fn personal_body(rng: &mut Prng, signer: &str) -> String {
    let mut body = format!("{}\n\n", rng.pick(OPENERS));
    for _ in 0..rng.range(1, 3) {
        let n = rng.range(1, 4);
        body.push_str(&paragraph(rng, n));
        body.push_str("\n\n");
    }
    body.push_str(&format!(
        "{}\n{}",
        rng.pick(CLOSERS),
        signer.split(' ').next().unwrap_or(signer)
    ));
    body
}

fn quote(text: &str) -> String {
    text.lines()
        .map(|l| format!("> {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn bulk_html(rng: &mut Prng, sender: &Bulk, subject: &str) -> (String, String) {
    let lead = paragraph(rng, 2);
    let more = paragraph(rng, 3);
    let reference = rng.range(100_000, 999_999);
    let amount = format!("{}.{:02}", rng.range(4, 480), rng.below(100));
    let plain = format!(
        "{subject}\n\n{lead}\n\nReference: {reference}\nTotal: EUR {amount}\n\n{more}\n\nView online: https://{host}/view/{reference}\nUnsubscribe: https://{host}/unsubscribe\n",
        host = sender.email.split('@').nth(1).unwrap_or("example.com"),
    );
    let host = sender.email.split('@').nth(1).unwrap_or("example.com");
    let html = format!(
        "<!doctype html><html><head><style>body{{font-family:Arial}} .btn{{background:#1a73e8;color:#fff}}</style></head>\
         <body><table width=\"100%\"><tr><td align=\"center\">\
         <img src=\"https://{host}/logo.png\" alt=\"{name}\" width=\"120\">\
         <h1>{subject}</h1>\
         <p>{lead}</p>\
         <table><tr><td><b>Reference</b></td><td>{reference}</td></tr>\
         <tr><td><b>Total</b></td><td>EUR {amount}</td></tr></table>\
         <p>{more}</p>\
         <p><a class=\"btn\" href=\"https://{host}/view/{reference}\">View details</a></p>\
         <ul><li>Fast, tracked delivery</li><li>Free returns for 30 days</li></ul>\
         <hr><p style=\"color:#888;font-size:11px\">You are receiving this because you signed up at {name}. \
         <a href=\"https://{host}/unsubscribe\">Unsubscribe</a></p>\
         <img src=\"https://{host}/pixel.gif?id={reference}\" width=\"1\" height=\"1\">\
         </td></tr></table></body></html>",
        name = sender.name,
    );
    (plain, html)
}

fn fake_pdf(rng: &mut Prng, size: usize) -> Vec<u8> {
    // Same length as before the rename ("% romail mock attachment"): the
    // header length decides how much of the seeded random stream the
    // padding uses, so a longer one changes every mailbox generated after.
    let mut data = b"%PDF-1.4\n% rumomail mock document\n".to_vec();
    while data.len() < size {
        data.extend_from_slice(&rng.next_u64().to_le_bytes());
    }
    data.extend_from_slice(b"\n%%EOF\n");
    data
}

fn attachment(rng: &mut Prng, message_id: &str, index: usize) -> MockAttachment {
    let (filename, mime_type): (&str, &str) = *rng.pick(&[
        ("Q3-roadmap.pdf", "application/pdf"),
        ("contract-v4.pdf", "application/pdf"),
        ("invoice-2231.pdf", "application/pdf"),
        (
            "budget.xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
        ("screenshot.png", "image/png"),
        ("notes.txt", "text/plain"),
        ("boarding-pass.pdf", "application/pdf"),
    ]);
    let size = rng.range(900, 24_000) as usize;
    let data = if mime_type == "text/plain" {
        paragraph(rng, 12).into_bytes()
    } else {
        fake_pdf(rng, size)
    };
    MockAttachment {
        attachment_id: format!("ATT-{message_id}-{index}"),
        filename: filename.to_owned(),
        mime_type: mime_type.to_owned(),
        data,
        content_id: None,
        inline: false,
    }
}

fn blank(mailbox: &mut Mailbox, thread_id: Option<&str>, date: i64) -> MockMessage {
    let id = mailbox.next_id();
    MockMessage {
        thread_id: thread_id.map(str::to_owned).unwrap_or_else(|| id.clone()),
        message_id: format!("<{id}@mail.mock.invalid>"),
        id,
        label_ids: Vec::new(),
        internal_date: date,
        history_id: mailbox.history_id,
        from: Address::default(),
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: String::new(),
        in_reply_to: None,
        references: Vec::new(),
        plain: None,
        html: None,
        attachments: Vec::new(),
        list_unsubscribe: None,
        list_unsubscribe_post: None,
    }
}

fn label_id(mailbox: &Mailbox, name: &str) -> Option<String> {
    mailbox
        .labels
        .iter()
        .find(|l| l.name == name)
        .map(|l| l.id.clone())
}

/// Fill `mailbox` with `options.threads` threads. Seeded mail is not written
/// to the history log (it is "already there" when the client first syncs).
pub(crate) fn populate(mailbox: &mut Mailbox, options: &SeedOptions) {
    let mut rng = Prng::new(options.seed ^ 0x9e37_79b9_7f4a_7c15);
    let me = Address::new(mailbox.name.clone(), mailbox.email.clone());
    let now = options.now.unwrap_or_else(Timestamp::now).as_millis();
    let span_ms = i64::from(options.span_days.max(1)) * 86_400_000;

    for (index, (name, background, text)) in USER_LABELS.iter().enumerate() {
        if label_id(mailbox, name).is_none() {
            mailbox.labels.push(MockLabel {
                id: format!("Label_{}", 100 + index),
                name: (*name).to_owned(),
                system: false,
                color: Some(((*background).to_owned(), (*text).to_owned())),
                show: true,
            });
        }
    }
    let user_label = |mailbox: &Mailbox, name: &str| label_id(mailbox, name);

    let total = options.threads.max(1);
    for index in 0..options.threads {
        // Newest first; gaps grow with age so recent days are busier.
        let age_fraction = (index as f64 / total as f64).powf(1.6);
        let jitter = rng.below(40 * 60_000) as i64;
        let last_date = now - 120_000 - (age_fraction * span_ms as f64) as i64 - jitter;
        let kind = rng.below(100);

        if kind < 38 {
            // Automated mail: one HTML message.
            let sender = rng.pick(BULK);
            let subject = *rng.pick(sender.subjects);
            let (plain, html) = bulk_html(&mut rng, sender, subject);
            let mut message = blank(mailbox, None, last_date);
            message.from = Address::new(sender.name, sender.email);
            message.to = vec![me.clone()];
            message.subject = subject.to_owned();
            // Some senders only send HTML.
            message.plain = (!rng.chance(35)).then_some(plain);
            message.html = Some(html);
            message.label_ids.push(sender.category.to_owned());
            // Marketing mail offers a way out. A `mailto:` target keeps the
            // demo self-contained: unsubscribing queues a message inside the
            // mock instead of contacting a host on the real internet.
            if sender.category == "CATEGORY_PROMOTIONS"
                && let Some(domain) = sender.email.split('@').nth(1)
            {
                message.list_unsubscribe =
                    Some(format!("<mailto:unsubscribe@{domain}?subject=unsubscribe>"));
            }
            if rng.chance(62) {
                message.label_ids.push("INBOX".into());
            }
            if rng.chance(30) {
                message.label_ids.push("UNREAD".into());
            }
            if let Some(id) = sender.label.and_then(|name| user_label(mailbox, name)) {
                message.label_ids.push(id);
            }
            if sender.email.starts_with("receipts")
                || (sender.label == Some("Travel") && rng.chance(60))
            {
                let id = message.id.clone();
                message.attachments.push(attachment(&mut rng, &id, 0));
            }
            if rng.chance(2) {
                message.label_ids.retain(|l| l != "INBOX");
                message.label_ids.push("TRASH".into());
            }
            mailbox.insert(message, false);
            continue;
        }

        if kind < 42 {
            // Obvious junk in Spam.
            let mut message = blank(mailbox, None, last_date);
            message.from = Address::new("Prize Department", "winner@lottery-claims.example");
            message.to = vec![me.clone()];
            message.subject = "You have been selected: claim within 24 hours".into();
            message.html = Some(
                "<html><body><h2>Congratulations!</h2><p>Click <a href=\"http://lottery-claims.example/claim\">https://your-bank.example/secure</a> \
                 to claim.</p><script>alert(1)</script><img src=\"http://lottery-claims.example/t.gif\"></body></html>"
                    .into(),
            );
            message.label_ids = vec!["SPAM".into(), "UNREAD".into()];
            mailbox.insert(message, false);
            continue;
        }

        // Conversations with people.
        let work = kind < 84;
        let (name, email) = *rng.pick(if work { &PEOPLE[..8] } else { &PEOPLE[8..] });
        let other = Address::new(name, email);
        let subject = (*rng.pick(if work {
            WORK_SUBJECTS
        } else {
            PERSONAL_SUBJECTS
        }))
        .to_owned();
        let started_by_me = rng.chance(18);
        let count = match rng.below(100) {
            0..=57 => 1,
            58..=77 => 2,
            78..=89 => 3,
            90..=96 => rng.range(4, 7),
            _ => rng.range(8, 14),
        } as usize;
        let in_inbox = rng.chance(58);
        let unread = in_inbox && rng.chance(34);
        let starred = rng.chance(7);
        let important = work && rng.chance(45);
        let trashed = rng.chance(2);
        let mut thread_labels: Vec<String> = Vec::new();
        if work {
            thread_labels.extend(user_label(mailbox, "Work"));
            if subject.contains("Atlas") {
                thread_labels.extend(user_label(mailbox, "Projects/Atlas"));
            }
            if subject.contains("Borealis") {
                thread_labels.extend(user_label(mailbox, "Projects/Borealis"));
            }
            if rng.chance(8) {
                thread_labels.extend(user_label(mailbox, "Follow up"));
            }
        } else {
            thread_labels.push("CATEGORY_PERSONAL".into());
        }
        if important {
            thread_labels.push("IMPORTANT".into());
        }
        let cc = (work && rng.chance(30)).then(|| {
            let (n, e) = *rng.pick(&PEOPLE[..8]);
            Address::new(n, e)
        });

        let mut thread_id: Option<String> = None;
        let mut previous: Option<(String, Vec<String>, String)> = None;
        // One spacing per thread keeps its messages in chronological order.
        let step = rng.range(20, 26 * 60) as i64 * 60_000;
        for position in 0..count {
            let from_me = (position % 2 == 0) == started_by_me;
            let date = last_date - (count - 1 - position) as i64 * step;
            let mut message = blank(mailbox, thread_id.as_deref(), date);
            thread_id = Some(message.thread_id.clone());
            let body = if position == 0 {
                personal_body(&mut rng, if from_me { me.display() } else { name })
            } else {
                let reply = *rng.pick(REPLIES);
                let quoted = previous
                    .as_ref()
                    .map(|(_, _, text)| quote(text))
                    .unwrap_or_default();
                format!("{reply}\n\nOn an earlier day, someone wrote:\n{quoted}")
            };
            message.subject = if position == 0 {
                subject.clone()
            } else {
                format!("Re: {subject}")
            };
            if from_me {
                message.from = me.clone();
                message.to = vec![other.clone()];
                message.label_ids.push("SENT".into());
            } else {
                message.from = other.clone();
                message.to = vec![me.clone()];
                if in_inbox {
                    message.label_ids.push("INBOX".into());
                }
                if unread && position + 1 == count {
                    message.label_ids.push("UNREAD".into());
                }
            }
            message.cc = cc.iter().cloned().collect();
            message.label_ids.extend(thread_labels.iter().cloned());
            if let Some((parent_id, parent_refs, _)) = &previous {
                message.in_reply_to = Some(parent_id.clone());
                message.references = parent_refs.clone();
                message.references.push(parent_id.clone());
            }
            if starred && position + 1 == count {
                message.label_ids.push("STARRED".into());
            }
            if trashed {
                message.label_ids.retain(|l| l != "INBOX");
                message.label_ids.push("TRASH".into());
            }
            if rng.chance(if work { 14 } else { 5 }) {
                let id = message.id.clone();
                let n = rng.range(1, 3) as usize;
                for a in 0..n {
                    message.attachments.push(attachment(&mut rng, &id, a));
                }
            }
            // Some people's clients send both parts.
            if rng.chance(25) {
                let paragraphs: String = body
                    .split("\n\n")
                    .map(|p| {
                        format!(
                            "<p>{}</p>",
                            p.replace('&', "&amp;")
                                .replace('<', "&lt;")
                                .replace('\n', "<br>")
                        )
                    })
                    .collect();
                message.html = Some(format!("<html><body>{paragraphs}</body></html>"));
            }
            message.plain = Some(body.clone());
            previous = Some((message.message_id.clone(), message.references.clone(), body));
            mailbox.insert(message, false);
        }
    }

    // A couple of server-side drafts.
    for (to, subject, body) in [
        (
            "priya.raman@northwind.example",
            "Thoughts on the roadmap",
            "Priya,\n\nHere is where I landed after reading the doc:\n\n- ",
        ),
        (
            "tom.whitfield@example.org",
            "Re: Dinner on Saturday?",
            "Saturday works! Shall I book",
        ),
    ] {
        if options.threads < 20 {
            break;
        }
        let date = now - rng.range(1, 72) as i64 * 3_600_000;
        let mut message = blank(mailbox, None, date);
        message.from = me.clone();
        message.to = vec![Address::bare(to)];
        message.subject = subject.to_owned();
        message.plain = Some(body.to_owned());
        message.label_ids = vec!["DRAFT".into()];
        let draft_id = format!("r{}", 6_000_000_000u64 + rng.below(900_000_000));
        mailbox.drafts.insert(draft_id, message.id.clone());
        mailbox.insert(message, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded(seed: u64, threads: usize) -> Mailbox {
        let mut mailbox = Mailbox::new("alex@example.com", "Alex Morgan", 1 << 40);
        populate(
            &mut mailbox,
            &SeedOptions {
                seed,
                threads,
                now: Some(Timestamp::from_secs(1_750_000_000)),
                span_days: 90,
            },
        );
        mailbox
    }

    #[test]
    fn seeding_is_deterministic_and_varied() {
        let a = seeded(7, 400);
        let b = seeded(7, 400);
        let c = seeded(8, 400);
        let digest = |m: &Mailbox| {
            let mut rows: Vec<(String, String, Vec<String>, i64)> = m
                .messages
                .values()
                .map(|x| {
                    (
                        x.id.clone(),
                        x.subject.clone(),
                        x.label_ids.clone(),
                        x.internal_date,
                    )
                })
                .collect();
            rows.sort();
            rows
        };
        assert_eq!(digest(&a), digest(&b));
        assert_ne!(digest(&a), digest(&c));

        // 400 generated threads plus two drafts.
        assert_eq!(a.threads.len(), 402);
        assert!(
            a.messages.len() > 500,
            "multi-message threads exist: {}",
            a.messages.len()
        );
        let count = |f: &dyn Fn(&MockMessage) -> bool| a.messages.values().filter(|m| f(m)).count();
        assert!(count(&|m| m.has("INBOX")) > 100);
        assert!(count(&|m| m.has("UNREAD")) > 30);
        assert!(count(&|m| m.has("STARRED")) > 3);
        assert!(count(&|m| m.has("SENT")) > 40);
        assert!(count(&|m| m.has("SPAM")) > 3);
        assert!(count(&|m| m.has("TRASH")) > 0);
        assert!(count(&|m| !m.attachments.is_empty()) > 20);
        assert!(
            count(&|m| m.html.is_some() && m.plain.is_none()) > 10,
            "HTML-only mail exists"
        );
        assert!(count(&|m| m.label_ids.iter().any(|l| l.starts_with("Label_"))) > 100);
        assert_eq!(a.drafts.len(), 2);
        assert!(a.threads.values().any(|t| t.len() >= 4));
        assert!(
            a.history.is_empty(),
            "seeded mail is not in the history log"
        );
        // Replies reference their parents.
        let reply = a
            .messages
            .values()
            .find(|m| m.in_reply_to.is_some())
            .unwrap();
        assert!(
            a.messages
                .values()
                .any(|m| Some(&m.message_id) == reply.in_reply_to.as_ref())
        );
    }

    #[test]
    fn large_mailboxes_generate_quickly() {
        let started = std::time::Instant::now();
        let mailbox = seeded(3, 5000);
        assert!(mailbox.threads.len() >= 5000);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        // Newest first ordering has distinct, sensible dates.
        let newest = mailbox
            .messages
            .values()
            .map(|m| m.internal_date)
            .max()
            .unwrap();
        let oldest = mailbox
            .messages
            .values()
            .map(|m| m.internal_date)
            .min()
            .unwrap();
        assert!(newest <= 1_750_000_000_000 && newest > 1_750_000_000_000 - 3_600_000);
        assert!(newest - oldest > 60 * 86_400_000);
    }
}
