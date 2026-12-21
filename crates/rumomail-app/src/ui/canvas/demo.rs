//! A canvas for `--demo`, the preview and the tests: a
//! [`FakeCanvas`] whose briefing for today is written from the threads in
//! the (demo) mail cache, so every block type shows real-looking content
//! and every conversation card opens a real demo thread.
//!
//! Nothing here touches a real mailbox or the network: it reads the
//! `MailStore` it is given (the demo store under `--demo`) and writes to the
//! fake engine's in-memory store.

use gpui::AppContext as _;
use rumomail_canvas::actions::{ActionKindTag, ActionRecord};
use rumomail_canvas::blocks::{
    ActionEntry, Block, CanvasIcon, ChartKind, ChartSeries, EmbedAction, MailRef, Marks,
    SenderEntry, Span, StatItem, ThreadSnapshot, TimelineItem, TimelineKind, Tone,
};
use rumomail_canvas::doc::{BlockId, Position};
use rumomail_canvas::fake::{FakeCanvas, Responder, Script, ScriptedAction};
use rumomail_canvas::{Canvas, CanvasOp, LocalDay, RunId, RunKind};
use rumomail_core::canvas::CanvasMailAction;
use rumomail_core::mutation::MailAction;
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{Account, Result, ThreadSummary, Timestamp};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Name, conversation count and up to three conversations of a sender.
type Sender = (String, u32, Vec<MailRef>);

fn plain(text: impl Into<String>) -> Vec<Span> {
    vec![Span::plain(text)]
}

fn bold(text: impl Into<String>) -> Span {
    Span {
        text: text.into(),
        marks: Marks {
            bold: true,
            ..Marks::default()
        },
        link: None,
    }
}

fn mail_ref(thread: &ThreadSummary, accounts: &[Account]) -> MailRef {
    MailRef {
        account: accounts
            .iter()
            .find(|a| a.id == thread.key.account_id)
            .map(|a| a.email.clone())
            .unwrap_or_default(),
        account_id: Some(thread.key.account_id),
        thread: thread.key.thread_id.clone(),
        message: None,
    }
}

fn people(thread: &ThreadSummary) -> Vec<String> {
    thread
        .participants
        .iter()
        .rev()
        .map(|a| a.display().to_owned())
        .collect()
}

fn snapshot(thread: &ThreadSummary) -> ThreadSnapshot {
    ThreadSnapshot {
        subject: thread.subject.clone(),
        people: people(thread),
        snippet: thread.snippet.chars().take(240).collect(),
        unread: thread.unread,
        last_date: Some(thread.last_date),
    }
}

/// Today at `hour:minute` local time.
fn at(hour: u32, minute: u32) -> Option<Timestamp> {
    use chrono::{Local, TimeZone};
    let now = Local::now();
    let date = now.date_naive().and_hms_opt(hour, minute, 0)?;
    Local
        .from_local_datetime(&date)
        .single()
        .map(|t| Timestamp(t.timestamp_millis()))
}

/// The briefing blocks the demo agent writes for `threads` (newest first).
pub fn briefing_blocks(threads: &[ThreadSummary], accounts: &[Account]) -> Vec<Block> {
    let unread: Vec<&ThreadSummary> = threads.iter().filter(|t| t.unread).collect();
    let needs: Vec<&ThreadSummary> = unread.iter().copied().take(3).collect();
    let later: Vec<&ThreadSummary> = threads
        .iter()
        .filter(|t| !needs.iter().any(|n| n.key == t.key))
        .take(4)
        .collect();
    let mut blocks = Vec::new();
    // The headline says what the sidebar badge counts: replies owed plus
    // the open to-dos further down (two in this briefing).
    const OPEN_TODOS: usize = 2;
    let hour = chrono::Local::now()
        .format("%H")
        .to_string()
        .parse()
        .unwrap_or(8);
    blocks.push(Block::Heading {
        level: 1,
        text: plain(format!(
            "{}. {}",
            super::model::greeting(hour),
            match needs.len() {
                0 => format!("{OPEN_TODOS} to-dos and no replies owed today."),
                1 => format!("One reply and {OPEN_TODOS} to-dos need you today."),
                n => format!("{n} replies and {OPEN_TODOS} to-dos need you today."),
            }
        )),
    });
    blocks.push(Block::Paragraph {
        text: vec![
            Span::plain("Overnight "),
            bold(format!("{} new conversations", unread.len().max(1))),
            Span::plain(" arrived. Most are updates that can wait; the ones below are waiting on a reply from you."),
        ],
    });
    blocks.push(Block::Stats {
        items: vec![
            StatItem {
                label: "Replies owed".into(),
                value: needs.len().to_string(),
                delta: Some(1.),
                trend: vec![2., 4., 3., 5., 3., 2., needs.len() as f32],
                tone: Tone::Accent,
            },
            StatItem {
                label: "Unread".into(),
                value: unread.len().to_string(),
                delta: Some(-4.),
                trend: vec![18., 14., 16., 11., 12., 9., unread.len() as f32],
                tone: Tone::Success,
            },
            StatItem {
                label: "Waiting on others".into(),
                value: "3".into(),
                delta: None,
                trend: vec![1., 2., 2., 3., 4., 3., 3.],
                tone: Tone::Warning,
            },
        ],
    });
    blocks.push(Block::Heading {
        level: 2,
        text: plain("Needs you"),
    });
    for (i, thread) in needs.iter().enumerate() {
        let note = match i {
            0 => vec![
                Span::plain("Asked you a direct question "),
                bold("two days ago"),
                Span::plain(" and followed up this morning."),
            ],
            1 => plain("A decision is due before Friday; you are the only approver on the thread."),
            _ => plain("Mentions you by name and proposes times for a call."),
        };
        blocks.push(Block::ThreadEmbed {
            thread: mail_ref(thread, accounts),
            snapshot: snapshot(thread),
            note,
            actions: vec![
                EmbedAction::Reply,
                EmbedAction::Archive,
                EmbedAction::Snooze,
                EmbedAction::Star,
            ],
        });
    }
    blocks.push(Block::Callout {
        tone: Tone::Warning,
        icon: Some(CanvasIcon::Clock),
        title: plain("Your 14:00 moved to 15:30"),
        text: plain("The organiser changed it overnight; the new invite is in your inbox and your calendar already shows it."),
    });
    // A thread from `domain`, for the rows below that point at one.
    let from = |domain: &str| {
        threads
            .iter()
            .find(|t| t.participants.iter().any(|p| p.email.ends_with(domain)))
            .map(|t| mail_ref(t, accounts))
    };
    blocks.push(Block::Timeline {
        title: Some("Today and coming up".into()),
        items: vec![
            TimelineItem {
                at: at(9, 30),
                label: "9:30".into(),
                title: plain("Design review"),
                detail: plain("Room 4 · bring the canvas screenshots"),
                kind: TimelineKind::Meeting,
                thread: None,
            },
            TimelineItem {
                at: at(12, 0),
                label: "12:00".into(),
                title: plain(
                    needs
                        .first()
                        .map(|t| format!("Reply: {}", t.subject))
                        .unwrap_or_else(|| "Inbox zero, almost".into()),
                ),
                detail: plain("Suggested slot before lunch"),
                kind: TimelineKind::Mail,
                thread: needs.first().map(|t| mail_ref(t, accounts)),
            },
            TimelineItem {
                at: at(15, 30),
                label: "15:30".into(),
                title: plain("Quarterly planning (moved)"),
                detail: plain("Video call · 45 min"),
                kind: TimelineKind::Event,
                thread: None,
            },
            TimelineItem {
                at: at(18, 0),
                label: "18:00".into(),
                title: plain("Contract signature due"),
                detail: plain("Legal needs it countersigned today"),
                kind: TimelineKind::Deadline,
                thread: None,
            },
            // Agents write free-form labels too; the long ones must wrap
            // in their column without running into the next row.
            TimelineItem {
                at: None,
                label: "Within 30 days of purchase".into(),
                title: plain("Return window for your Fernwood order"),
                detail: plain("Free returns with the label in the shipping mail"),
                kind: TimelineKind::Deadline,
                thread: from("@fernwood.example"),
            },
            TimelineItem {
                at: None,
                label: "22 Jan".into(),
                title: plain("Library books due back"),
                detail: plain("Renew online if you need longer"),
                kind: TimelineKind::Event,
                thread: from("@citylibrary.example"),
            },
        ],
    });
    // People: the busiest senders of the cached threads.
    let mut by_sender: BTreeMap<String, Sender> = BTreeMap::new();
    for thread in threads {
        if let Some(sender) = thread.participants.last() {
            let entry = by_sender
                .entry(sender.email.clone())
                .or_insert_with(|| (sender.display().to_owned(), 0, Vec::new()));
            entry.1 += 1;
            if entry.2.len() < 3 {
                entry.2.push(mail_ref(thread, accounts));
            }
        }
    }
    let mut senders: Vec<_> = by_sender.into_iter().collect();
    senders.sort_by(|a: &(String, Sender), b: &(String, Sender)| {
        b.1.1.cmp(&a.1.1).then(a.0.cmp(&b.0))
    });
    let summaries = [
        "Waiting on your answer about the launch date.",
        "Sent the revised numbers; nothing to do until Monday.",
        "Asked for a quick intro to the design team.",
    ];
    let notices = [
        "A receipt and a delivery update.",
        "An invoice, due at the end of the month.",
        "The weekly digest; nothing addressed to you.",
    ];
    // Six of them: the stack shows three and "+3"; organisations (logos,
    // some on white) come first, as in a real "can wait" group.
    let organisational = |email: &str| rumomail_avatars::sources::is_organisational(email);
    senders.sort_by_key(|(email, _)| !organisational(email));
    let (mut person, mut org) = (0, 0);
    blocks.push(Block::SenderStack {
        title: Some("Can wait".into()),
        senders: senders
            .into_iter()
            .take(6)
            .map(|(email, (name, count, threads))| SenderEntry {
                summary: plain(if organisational(&email) {
                    org += 1;
                    notices[(org - 1) % notices.len()]
                } else {
                    person += 1;
                    summaries[(person - 1) % summaries.len()]
                }),
                email,
                name: Some(name),
                count,
                threads,
            })
            .collect(),
    });
    blocks.push(Block::Heading {
        level: 2,
        text: plain("To do"),
    });
    blocks.push(Block::Todo {
        depth: 0,
        checked: false,
        text: plain(
            "Answer the launch-date question so Priya can lock the press schedule before the planning call",
        ),
        due: at(17, 0),
        thread: needs.first().map(|t| mail_ref(t, accounts)),
    });
    blocks.push(Block::Todo {
        depth: 0,
        checked: true,
        text: plain("Forward the Hadley & Co. invoice to accounting"),
        due: None,
        thread: from("@hadley.example"),
    });
    blocks.push(Block::Todo {
        depth: 0,
        checked: false,
        text: vec![
            Span::plain("Book the offsite venue "),
            Span {
                text: "(shortlist in the doc)".into(),
                marks: Marks {
                    italic: true,
                    ..Marks::default()
                },
                link: None,
            },
        ],
        due: None,
        thread: from("@harbourlettings.example"),
    });
    blocks.push(Block::Heading {
        level: 2,
        text: plain("Also new"),
    });
    for thread in &later {
        blocks.push(Block::Bullet {
            depth: 0,
            text: vec![
                Span {
                    text: thread.subject.clone(),
                    marks: Marks::default(),
                    link: Some(rumomail_canvas::blocks::InlineLink::Thread {
                        thread: mail_ref(thread, accounts),
                    }),
                },
                Span::plain(format!(
                    " — {}",
                    thread
                        .participants
                        .last()
                        .map(|a| a.display().to_owned())
                        .unwrap_or_default()
                )),
            ],
        });
    }
    blocks.push(Block::Chart {
        kind: ChartKind::Bar,
        title: Some("Mail this week".into()),
        x_labels: ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        series: vec![
            ChartSeries {
                label: "Received".into(),
                points: vec![12., 34., 41., 29., 38., 44., 17.],
            },
            ChartSeries {
                label: "Answered".into(),
                points: vec![3., 18., 22., 15., 20., 26., 6.],
            },
        ],
    });
    blocks.push(Block::Quote {
        text: plain(
            "Let's keep Friday free of meetings; the launch checklist needs a clear afternoon.",
        ),
        cite: needs.get(1).map(|t| mail_ref(t, accounts)),
    });
    blocks
}

/// Write today's demo briefing into `canvas` from `store`'s inbox. Blocking
/// (call off the UI thread, or in tests).
pub fn seed(canvas: &FakeCanvas, store: &dyn MailStore, day: LocalDay) -> Result<()> {
    let accounts = store.list_accounts()?;
    let threads = store
        .list_threads(
            &ThreadQuery::inbox(AccountScope::All),
            &PageRequest::top(40),
        )?
        .threads;
    let doc = canvas.briefing_doc(day)?;
    let run = RunId::mint();
    // What the "agent" did overnight: three mail actions with undo and one
    // shell command (no undo; its output is in the audit trail).
    let mut entries = Vec::new();
    let archived: Vec<&ThreadSummary> =
        threads.iter().filter(|t| !t.unread).rev().take(3).collect();
    let archived_ids: Vec<_> = archived
        .iter()
        .map(|t| (t.key.account_id, t.key.thread_id.clone()))
        .collect();
    let mail = |tool: &str, summary: String, ids: Vec<_>| {
        ActionRecord::Mail(CanvasMailAction {
            tool: tool.into(),
            account: accounts.first().map(|a| a.id),
            summary,
            threads: ids,
            undo: vec![MailAction::SetStarred {
                threads: Vec::new(),
                starred: false,
            }],
            draft: None,
            ok: true,
            error: None,
        })
    };
    let records = [
        mail(
            "archive",
            format!(
                "Archived {} newsletters you never open",
                archived.len().max(1)
            ),
            archived_ids,
        ),
        mail(
            "create_draft",
            "Drafted a reply to the launch-date question".to_owned(),
            Vec::new(),
        ),
        mail(
            "modify_labels",
            "Labelled 4 receipts as Finance".to_owned(),
            Vec::new(),
        ),
        ActionRecord::Shell {
            command: "python3 total_receipts.py receipts/*.pdf".into(),
            cwd: "canvas/workspaces/today".into(),
            exit_code: Some(0),
            output: "receipts/fernwood-books.pdf      £18.40\n\
                     receipts/hadley-2026-118.pdf     £1,240.00\n\
                     receipts/rail-europe.pdf         £96.20\n\
                     receipts/northwind-cloud.pdf     £42.00\n\
                     total (4 receipts)               £1,396.60"
                .into(),
            output_truncated: false,
            duration_ms: 840,
        },
    ];
    for record in records {
        let (summary, kind, thread_ids, undoable) = match &record {
            ActionRecord::Mail(m) => (
                m.summary.clone(),
                if m.tool == "create_draft" {
                    ActionKindTag::Draft
                } else {
                    ActionKindTag::Mail
                },
                m.threads.clone(),
                true,
            ),
            _ => (
                "Totalled this month's receipts: £1,396.60".to_owned(),
                record.tag(),
                Vec::new(),
                false,
            ),
        };
        let id = canvas.record(&doc.id, &run, record)?;
        entries.push(ActionEntry {
            id,
            at: Timestamp::now(),
            summary,
            kind,
            threads: thread_ids
                .iter()
                .filter_map(|(account, thread)| {
                    threads
                        .iter()
                        .find(|t| t.key.account_id == *account && &t.key.thread_id == thread)
                        .map(|t| mail_ref(t, &accounts))
                })
                .collect(),
            undoable,
            undone: false,
            failed: false,
        });
    }
    canvas.set_script(Script::Answer(briefing_blocks(&threads, &accounts)));
    canvas.start_run(
        &doc.id,
        RunKind::Briefing {
            day,
            scheduled: true,
        },
    )?;
    // "Actions taken" is written by RumoMail, not the agent (as the engine
    // mirrors recorded actions); the status line that the engine puts
    // first moves to the end, where a finished briefing signs off.
    let log = BlockId::mint();
    let mut ops = vec![CanvasOp::Insert {
        position: Position::End,
        blocks: vec![(
            Some(log.clone()),
            Block::ActionLog {
                run: run.clone(),
                entries,
            },
        )],
    }];
    if let Some(doc) = canvas.doc(&doc.id)?
        && let Some(status) = doc
            .blocks
            .iter()
            .find(|n| matches!(n.block, Block::AgentStatus { .. }))
    {
        ops.push(CanvasOp::Move {
            id: status.id.clone(),
            position: Position::After { id: log },
        });
    }
    canvas.apply_user_ops(&doc.id, ops)?;
    canvas.set_script(Script::Answer(ask_answer(&threads, &accounts)));
    Ok(())
}

/// What the demo agent answers to any question.
pub fn ask_answer(threads: &[ThreadSummary], accounts: &[Account]) -> Vec<Block> {
    let mut blocks = vec![Block::Paragraph {
        text: vec![
            Span::plain("Here is what I found. "),
            bold("Two conversations"),
            Span::plain(" match; the first still needs a reply."),
        ],
    }];
    for thread in threads.iter().take(2) {
        blocks.push(Block::ThreadEmbed {
            thread: mail_ref(thread, accounts),
            snapshot: snapshot(thread),
            note: plain("Matches your question."),
            actions: vec![EmbedAction::Open, EmbedAction::Reply, EmbedAction::Archive],
        });
    }
    blocks
}

/// Words that say nothing about which mail is meant.
const DEMO_STOP_WORDS: &[&str] = &[
    "the",
    "and",
    "for",
    "from",
    "about",
    "all",
    "any",
    "everything",
    "this",
    "that",
    "these",
    "those",
    "with",
    "week",
    "month",
    "today",
    "yesterday",
    "last",
    "emails",
    "email",
    "mail",
    "messages",
    "message",
    "conversations",
    "find",
    "show",
    "what",
    "which",
    "who",
    "when",
    "where",
    "how",
    "are",
    "was",
    "were",
    "have",
    "has",
    "there",
    "please",
    "can",
    "you",
    "me",
    "my",
    "mine",
    "need",
    "needs",
    "list",
    "search",
    "get",
    "into",
    "out",
    "of",
    "to",
];

/// How the scripted demo agent answers an ask: "archive …" or "trash …"
/// finds the inbox conversations the other words name and does it, with
/// undo; any other question lists the conversations its words find; when
/// nothing matches, [`ask_answer`]. Nothing here is a model: it is the
/// demo's stand-in, on the demo mailboxes only.
pub fn responder(store: Arc<dyn MailStore>) -> Responder {
    Arc::new(move |prompt: &str| demo_script(store.as_ref(), prompt))
}

fn demo_script(store: &dyn MailStore, prompt: &str) -> Option<Script> {
    let accounts = store.list_accounts().ok()?;
    let lower = prompt.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let trash = matches!(words.first(), Some(&("trash" | "delete")));
    let act = trash || words.first() == Some(&"archive");
    let terms: Vec<&str> = words
        .iter()
        .skip(usize::from(act))
        .copied()
        .filter(|w| w.len() > 2 && !DEMO_STOP_WORDS.contains(w))
        .collect();
    let mut found: Vec<ThreadSummary> = Vec::new();
    for term in terms {
        let query = ThreadQuery::new(AccountScope::All, MailboxView::Search(term.to_owned()));
        let Ok(page) = store.list_threads(&query, &PageRequest::top(8)) else {
            continue;
        };
        for thread in page.threads {
            // Archive and Trash take what is in the inbox.
            let eligible = !act
                || thread
                    .label_ids
                    .iter()
                    .any(|label| label.as_str() == rumomail_core::system_labels::INBOX);
            if eligible && found.len() < 4 && !found.iter().any(|t| t.key == thread.key) {
                found.push(thread);
            }
        }
    }
    if found.is_empty() {
        return None;
    }
    let count = found.len();
    let noun = if count == 1 {
        "conversation"
    } else {
        "conversations"
    };
    let embeds = found.iter().map(|thread| Block::ThreadEmbed {
        thread: mail_ref(thread, &accounts),
        snapshot: snapshot(thread),
        note: Vec::new(),
        actions: vec![EmbedAction::Open, EmbedAction::Reply],
    });
    if !act {
        let mut blocks = vec![Block::Paragraph {
            text: vec![
                Span::plain("Found "),
                bold(format!("{count} {noun}")),
                Span::plain(" that match."),
            ],
        }];
        blocks.extend(embeds);
        return Some(Script::Answer(blocks));
    }
    let keys: Vec<_> = found.iter().map(|t| t.key.clone()).collect();
    let (done, tool, apply, undo) = if trash {
        (
            "Moved to Trash",
            "trash",
            MailAction::Trash {
                threads: keys.clone(),
            },
            MailAction::Untrash {
                threads: keys.clone(),
            },
        )
    } else {
        (
            "Archived",
            "archive",
            MailAction::Archive {
                threads: keys.clone(),
            },
            MailAction::Unarchive {
                threads: keys.clone(),
            },
        )
    };
    let summary = format!("{done} {count} {noun}");
    let record = ActionRecord::Mail(CanvasMailAction {
        tool: tool.into(),
        account: found.first().map(|t| t.key.account_id),
        summary: summary.clone(),
        threads: keys
            .iter()
            .map(|k| (k.account_id, k.thread_id.clone()))
            .collect(),
        undo: vec![undo],
        draft: None,
        ok: true,
        error: None,
    });
    let mut blocks = vec![Block::Paragraph {
        text: vec![Span::plain(format!("{summary}."))],
    }];
    blocks.extend(embeds);
    Some(Script::Act(
        blocks,
        vec![ScriptedAction {
            apply: vec![apply],
            record,
        }],
    ))
}

/// Make the scripted canvas answer asks from the demo mail ([`responder`])
/// and apply what it does, and its undo, through `service`.
pub fn script_asks(
    fake: &FakeCanvas,
    store: Arc<dyn MailStore>,
    service: Option<Arc<dyn MailService>>,
) {
    fake.set_responder(Some(responder(store)));
    if let Some(service) = service {
        fake.set_mail_service(service);
    }
}

/// A demo engine for `--demo`: install it, then seed today's briefing in
/// the background from the app's (demo) store. Returns the engine so the
/// caller can keep a handle for shutdown.
pub fn install_demo(cx: &mut gpui::App) -> Arc<FakeCanvas> {
    let fake = Arc::new(FakeCanvas::new());
    super::install(fake.clone(), cx);
    let store = crate::state::AppState::store(cx);
    let service = crate::state::AppState::service(cx);
    let seeding = fake.clone();
    cx.background_spawn(async move {
        if let Err(error) = seed(&seeding, store.as_ref(), super::model::today()) {
            tracing::warn!(%error, "canvas demo: seeding failed");
        }
        // After seeding: its default scripts would drop the responder.
        script_asks(&seeding, store, Some(service));
    })
    .detach();
    fake
}

/// The same, seeded before it returns (tests, the preview).
pub fn install_demo_blocking(cx: &mut gpui::App) -> Arc<FakeCanvas> {
    let fake = Arc::new(FakeCanvas::new());
    let store = crate::state::AppState::store(cx);
    if let Err(error) = seed(&fake, store.as_ref(), super::model::today()) {
        tracing::warn!(%error, "canvas demo: seeding failed");
    }
    script_asks(
        &fake,
        store.clone(),
        Some(crate::state::AppState::service(cx)),
    );
    super::install(fake.clone(), cx);
    fake
}
