//! Briefing helpers that need no model:
//!
//! * [`badge`]: the sidebar badge of a briefing ("3 need you"): thread
//!   embeds that carry the reply action plus open to-dos.
//! * [`outline`]: the document outline the agent sees (block ids, kinds,
//!   first 120 characters), capped.
//! * [`basic_blocks`]: the briefing RumoMail writes from the digest alone when
//!   the canvas agent cannot run (Roder missing or signed out). It uses the
//!   same blocks the agent would, so the canvas still opens on something
//!   useful, and says plainly that no AI was involved.

use crate::agent::context::{BriefingDigest, Hint, ThreadDigest};
use crate::blocks::{
    Block, CanvasIcon, EmbedAction, Inline, InlineLink, MailRef, Marks, SenderEntry, Span,
    StatItem, ThreadSnapshot, TimelineItem, TimelineKind, Tone, inline_text, limits,
};
use crate::doc::{CanvasDoc, DocKind};
use std::collections::BTreeMap;

/// "3 need you" for a briefing with three conversations owing a reply or
/// open to-dos; `None` for pages and for a briefing with nothing open.
pub fn badge(doc: &CanvasDoc) -> Option<String> {
    if !matches!(doc.kind, DocKind::Briefing { .. }) {
        return None;
    }
    let count = needs_you(doc);
    (count > 0).then(|| format!("{count} need you"))
}

/// The number behind [`badge`]: the conversations the briefing offers a
/// reply for, each counted once, plus its open to-dos.
///
/// * Only the briefing's own blocks count: the answers to an ask-in-place
///   (blocks written by the run an [`Block::Ask`] names) do not, so asking
///   "what did Sam send?" never raises the badge.
/// * When the briefing has a "Needs you" section (a heading of level 2 or
///   deeper whose text starts with "Need"), only the reply-owed thread
///   embeds inside it count; a thread shown again further down ("Waiting
///   on", a timeline) is the same conversation, not another one.
pub fn needs_you(doc: &CanvasDoc) -> usize {
    let items = needs_you_items(doc);
    items.threads.len() + items.todos
}

/// What [`needs_you`] counts, before the state of the mail is known: the
/// conversations (each once, in page order) and the number of open to-dos.
/// The app drops conversations that have since been read, archived,
/// deleted or snoozed, so the badge falls as the user deals with them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NeedsYou {
    pub threads: Vec<MailRef>,
    pub todos: usize,
}

/// See [`NeedsYou`].
pub fn needs_you_items(doc: &CanvasDoc) -> NeedsYou {
    use crate::doc::Origin;
    use std::collections::HashSet;
    let ask_runs: HashSet<&crate::engine::RunId> = doc
        .blocks
        .iter()
        .filter_map(|n| match &n.block {
            Block::Ask { run: Some(run), .. } => Some(run),
            _ => None,
        })
        .collect();
    let briefing_owned = |n: &crate::doc::BlockNode| match &n.origin {
        Origin::Agent { run } => !ask_runs.contains(run),
        _ => true,
    };
    let section = needs_you_section(doc);
    let mut seen = HashSet::new();
    let mut out = NeedsYou::default();
    for (ix, node) in doc.blocks.iter().enumerate() {
        if !briefing_owned(node) {
            continue;
        }
        match &node.block {
            Block::ThreadEmbed {
                thread, actions, ..
            } if actions.contains(&EmbedAction::Reply)
                && section.as_ref().is_none_or(|r| r.contains(&ix)) =>
            {
                if seen.insert((thread.account.to_lowercase(), thread.thread.clone())) {
                    out.threads.push(thread.clone());
                }
            }
            Block::Todo { checked: false, .. } => out.todos += 1,
            _ => {}
        }
    }
    out
}

/// The block range of the briefing's "Needs you" section: from its heading
/// to the next heading of the same or a higher level (or an ask).
fn needs_you_section(doc: &CanvasDoc) -> Option<std::ops::Range<usize>> {
    let (start, level) = doc
        .blocks
        .iter()
        .enumerate()
        .find_map(|(ix, n)| match &n.block {
            Block::Heading { level, text } if *level >= 2 => {
                let text = inline_text(text).to_lowercase();
                text.trim_start_matches(|c: char| !c.is_alphanumeric())
                    .starts_with("need")
                    .then_some((ix, *level))
            }
            _ => None,
        })?;
    let end = doc.blocks[start + 1..]
        .iter()
        .position(|n| match &n.block {
            Block::Heading { level: l, .. } => *l <= level,
            Block::Ask { .. } => true,
            _ => false,
        })
        .map_or(doc.blocks.len(), |offset| start + 1 + offset);
    Some(start + 1..end)
}

/// One line per block: `- <id> <kind>: <text>`, at most `max_chars`.
pub fn outline(doc: &CanvasDoc, max_chars: usize) -> String {
    let mut out = String::new();
    let mut left = 0usize;
    for node in &doc.blocks {
        let text = block_text(&node.block);
        let text: String = text.chars().take(120).collect();
        let line = format!(
            "- {} {}: {}\n",
            node.id.0,
            node.block.kind(),
            text.replace('\n', " ")
        );
        if out.len() + line.len() > max_chars {
            left += 1;
            continue;
        }
        out.push_str(&line);
    }
    if left > 0 {
        out.push_str(&format!("(+{left} more blocks)\n"));
    }
    out
}

/// The readable text of a block (outline, neighbourhood).
pub fn block_text(block: &Block) -> String {
    match block {
        Block::Heading { text, .. }
        | Block::Paragraph { text }
        | Block::Bullet { text, .. }
        | Block::Numbered { text, .. }
        | Block::Todo { text, .. }
        | Block::Quote { text, .. } => inline_text(text),
        Block::Code { text, .. } => text.clone(),
        Block::Callout { title, text, .. } => {
            format!("{} {}", inline_text(title), inline_text(text))
        }
        Block::Divider => String::new(),
        Block::ThreadEmbed {
            thread,
            snapshot,
            note,
            ..
        } => format!(
            "[{} {}] {} {}",
            thread.account,
            thread.thread.as_str(),
            snapshot.subject,
            inline_text(note)
        ),
        Block::SenderStack { title, senders } => format!(
            "{} {}",
            title.clone().unwrap_or_default(),
            senders
                .iter()
                .map(|s| s.email.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Block::Timeline { title, items } => format!(
            "{} {}",
            title.clone().unwrap_or_default(),
            items
                .iter()
                .map(|i| format!("{} {}", i.label, inline_text(&i.title)))
                .collect::<Vec<_>>()
                .join("; ")
        ),
        Block::Stats { items } => items
            .iter()
            .map(|i| format!("{} {}", i.label, i.value))
            .collect::<Vec<_>>()
            .join(", "),
        Block::Chart { title, .. } => title.clone().unwrap_or_default(),
        Block::ActionLog { entries, .. } => entries
            .iter()
            .map(|e| e.summary.as_str())
            .collect::<Vec<_>>()
            .join("; "),
        Block::AgentStatus { detail, .. } => detail.clone(),
        Block::Ask { prompt, .. } => prompt.clone(),
    }
}

fn plain(text: impl Into<String>) -> Inline {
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

fn cap(text: &str, max: usize) -> String {
    rumomail_ai::prompt::truncate_chars(text, max)
}

fn embed(t: &ThreadDigest, why: &str, reply: bool) -> Block {
    let mut actions = vec![EmbedAction::Open];
    if reply {
        actions.push(EmbedAction::Reply);
    }
    actions.extend([EmbedAction::Archive, EmbedAction::Snooze]);
    Block::ThreadEmbed {
        thread: t.thread.clone(),
        snapshot: ThreadSnapshot {
            subject: cap(&t.subject, 200),
            people: vec![cap(&t.from, 120)],
            snippet: cap(&t.snippet, 200),
            unread: t.unread,
            last_date: Some(t.date),
        },
        note: plain(why),
        actions,
    }
}

fn why(t: &ThreadDigest) -> &'static str {
    if t.has(Hint::Deadline) {
        "Mentions a deadline."
    } else if t.has(Hint::Meeting) {
        "About a meeting."
    } else if t.has(Hint::Task) {
        "Asks you to do something."
    } else if t.has(Hint::Question) {
        "Asks you a question."
    } else {
        "Starred or important, and unread."
    }
}

/// The briefing RumoMail writes without the agent. `title` is the day's
/// heading ("Saturday, 19 December"), `since_label` how the "since" time is
/// shown, `reason` why the agent did not run (shown in a callout).
pub fn basic_blocks(
    digest: &BriefingDigest,
    title: &str,
    since_label: &str,
    reason: &str,
) -> Vec<Block> {
    let needs: Vec<&ThreadDigest> = digest
        .threads
        .iter()
        .filter(|t| t.needs_user())
        .take(8)
        .collect();
    let noise: Vec<&ThreadDigest> = digest
        .threads
        .iter()
        .filter(|t| t.has(Hint::Noise))
        .collect();
    let mut out = vec![
        Block::Heading {
            level: 1,
            text: plain(cap(title, 200)),
        },
        Block::Callout {
            tone: Tone::Neutral,
            icon: Some(CanvasIcon::Info),
            title: plain("Made without the canvas agent"),
            text: plain(cap(
                &format!("{reason} This briefing lists what RumoMail found on its own."),
                600,
            )),
        },
        Block::Stats {
            items: vec![
                stat(
                    &format!("New since {since_label}"),
                    digest.threads.len() + digest.omitted,
                ),
                stat("Need you", needs.len()),
                stat("Waiting on others", digest.waiting.len()),
                stat("Can wait", noise.len()),
            ],
        },
    ];
    if !needs.is_empty() {
        out.push(Block::Heading {
            level: 2,
            text: plain("Needs you"),
        });
        for t in &needs {
            let reply = t.has(Hint::Question) || t.has(Hint::Task);
            out.push(embed(t, why(t), reply));
        }
    }
    let dated: Vec<&ThreadDigest> = digest
        .threads
        .iter()
        .chain(&digest.snoozes_today)
        .filter(|t| !t.has(Hint::Noise) && (t.has(Hint::Deadline) || t.has(Hint::Meeting)))
        .take(limits::MAX_ITEMS)
        .collect();
    if !dated.is_empty() {
        out.push(Block::Timeline {
            title: Some("Meetings and deadlines in mail".into()),
            items: dated
                .iter()
                .map(|t| TimelineItem {
                    at: Some(t.date),
                    label: if t.has(Hint::Meeting) {
                        "Meeting".into()
                    } else {
                        "Deadline".into()
                    },
                    title: plain(cap(&t.subject, 300)),
                    detail: plain(cap(&t.from, 120)),
                    kind: if t.has(Hint::Meeting) {
                        TimelineKind::Meeting
                    } else {
                        TimelineKind::Deadline
                    },
                    thread: Some(t.thread.clone()),
                })
                .collect(),
        });
    }
    if !digest.snoozes_today.is_empty() {
        out.push(Block::Heading {
            level: 2,
            text: plain("Back from snooze today"),
        });
        for t in digest.snoozes_today.iter().take(8) {
            out.push(embed(t, "Snoozed until today.", false));
        }
    }
    if !digest.waiting.is_empty() {
        out.push(Block::Heading {
            level: 2,
            text: plain("Waiting on others"),
        });
        for t in digest.waiting.iter().take(10) {
            out.push(Block::Bullet {
                depth: 0,
                text: vec![
                    bold(cap(&t.from, 120)),
                    Span::plain(": "),
                    Span {
                        text: cap(&t.subject, 300),
                        marks: Marks::default(),
                        link: Some(InlineLink::Thread {
                            thread: t.thread.clone(),
                        }),
                    },
                ],
            });
        }
    }
    if !noise.is_empty() {
        let mut by_sender: BTreeMap<String, Vec<&ThreadDigest>> = BTreeMap::new();
        for t in &noise {
            by_sender.entry(t.from_email.clone()).or_default().push(t);
        }
        let mut senders: Vec<(String, Vec<&ThreadDigest>)> = by_sender.into_iter().collect();
        senders.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
        out.push(Block::SenderStack {
            title: Some("Can wait".into()),
            senders: senders
                .into_iter()
                .take(limits::MAX_ITEMS)
                .map(|(email, list)| SenderEntry {
                    name: list.first().map(|t| cap(&t.from, 120)),
                    count: list.len() as u32,
                    threads: list
                        .iter()
                        .take(limits::MAX_THREAD_REFS)
                        .map(|t| t.thread.clone())
                        .collect(),
                    summary: plain(cap(&list[0].subject, 300)),
                    email,
                })
                .collect(),
        });
    }
    if digest.failed_outbox > 0 {
        out.push(Block::Callout {
            tone: Tone::Warning,
            icon: Some(CanvasIcon::Warning),
            title: plain("Outbox"),
            text: plain(format!(
                "{} change(s) failed to send. Open the Outbox to try again.",
                digest.failed_outbox
            )),
        });
    }
    if needs.is_empty() && dated.is_empty() && digest.threads.is_empty() {
        out.push(Block::Paragraph {
            text: plain("Nothing new needs you."),
        });
    }
    out
}

fn stat(label: &str, value: usize) -> StatItem {
    StatItem {
        label: label.into(),
        value: value.to_string(),
        delta: None,
        trend: Vec::new(),
        tone: Tone::Neutral,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::MailRef;
    use crate::doc::{DocId, LocalDay};
    use rumomail_core::ids::ThreadId;
    use rumomail_core::time::Timestamp;

    fn t(id: &str, subject: &str, from: &str, hints: Vec<Hint>) -> ThreadDigest {
        ThreadDigest {
            thread: MailRef {
                account: "me@example.com".into(),
                account_id: None,
                thread: ThreadId::new(id),
                message: None,
            },
            from: from.into(),
            from_email: from.to_lowercase(),
            subject: subject.into(),
            snippet: String::new(),
            labels: vec![],
            unread: true,
            starred: false,
            date: Timestamp(1),
            messages: 1,
            hints,
        }
    }

    #[test]
    fn basic_briefing_validates_and_counts_what_needs_the_user() {
        let digest = BriefingDigest {
            threads: vec![
                t(
                    "1",
                    "Contract?",
                    "sam@acme.com",
                    vec![Hint::Question, Hint::Task],
                ),
                t(
                    "2",
                    "Invitation: review",
                    "cal@acme.com",
                    vec![Hint::Meeting],
                ),
                t("3", "Sale", "deals@shop.com", vec![Hint::Noise]),
                t("4", "Sale 2", "deals@shop.com", vec![Hint::Noise]),
            ],
            failed_outbox: 1,
            ..BriefingDigest::default()
        };
        let blocks = basic_blocks(
            &digest,
            "Saturday, 19 December",
            "yesterday 18:00",
            "Roder is not installed.",
        );
        for b in &blocks {
            b.validate(true).unwrap();
        }
        let kinds: Vec<&str> = blocks.iter().map(Block::kind).collect();
        assert_eq!(
            kinds,
            [
                "heading",
                "callout",
                "stats",
                "heading",
                "thread_embed",
                "thread_embed",
                "timeline",
                "sender_stack",
                "callout"
            ]
        );
        let day = LocalDay::parse("2026-12-19").unwrap();
        let mut doc = CanvasDoc::new(
            DocId::briefing(day),
            DocKind::Briefing { day },
            "x",
            Timestamp(0),
        );
        doc.blocks = blocks
            .into_iter()
            .map(|block| crate::doc::BlockNode {
                id: crate::doc::BlockId::mint(),
                block,
                origin: crate::doc::Origin::Engine,
                updated_at: Timestamp(0),
            })
            .collect();
        assert_eq!(
            badge(&doc).as_deref(),
            Some("1 need you"),
            "only the reply-owed embed"
        );
        let outline = outline(&doc, 4_000);
        assert!(outline.contains("thread_embed: [me@example.com 1] Contract?"));
        assert!(super::outline(&doc, 80).contains("more blocks"));
    }

    /// The badge agrees with the briefing: an ask-in-place answer that shows
    /// threads with a reply button does not raise it, a conversation shown
    /// twice counts once, and only the "Needs you" section's reply-owed
    /// embeds count when the briefing has one.
    #[test]
    fn the_badge_counts_the_briefing_once_and_not_ask_answers() {
        use crate::doc::{BlockId, BlockNode, Origin};
        use crate::engine::RunId;
        let day = LocalDay::parse("2026-12-19").unwrap();
        let mut doc = CanvasDoc::new(
            DocId::briefing(day),
            DocKind::Briefing { day },
            "x",
            Timestamp(0),
        );
        let briefing = RunId("briefing".into());
        let ask = RunId("ask".into());
        let reply = |id: &str| embed(&t(id, "Subject", "Sam", vec![]), "why", true);
        let todo = |checked| Block::Todo {
            depth: 0,
            checked,
            text: plain("Do it"),
            due: None,
            thread: None,
        };
        let heading = |level, text: &str| Block::Heading {
            level,
            text: plain(text),
        };
        let push = |doc: &mut CanvasDoc, block, run: &RunId| {
            doc.blocks.push(BlockNode {
                id: BlockId::mint(),
                block,
                origin: Origin::Agent { run: run.clone() },
                updated_at: Timestamp(0),
            })
        };
        push(
            &mut doc,
            heading(1, "Good morning. 2 replies and 1 to-do need you today."),
            &briefing,
        );
        push(&mut doc, heading(2, "Needs you"), &briefing);
        push(&mut doc, reply("a"), &briefing);
        push(&mut doc, reply("b"), &briefing);
        push(&mut doc, reply("a"), &briefing);
        push(&mut doc, heading(2, "Waiting on"), &briefing);
        push(&mut doc, reply("c"), &briefing);
        push(&mut doc, heading(2, "To do"), &briefing);
        push(&mut doc, todo(false), &briefing);
        push(&mut doc, todo(true), &briefing);
        assert_eq!(needs_you(&doc), 3, "a and b once each, plus the open to-do");

        // An ask-in-place answer with two threads (one new) and a to-do.
        push(
            &mut doc,
            Block::Ask {
                prompt: "What did Sam send?".into(),
                run: Some(ask.clone()),
            },
            &briefing,
        );
        push(&mut doc, reply("a"), &ask);
        push(&mut doc, reply("d"), &ask);
        push(&mut doc, todo(false), &ask);
        assert_eq!(needs_you(&doc), 3, "the answer leaves the badge alone");
        assert_eq!(badge(&doc).as_deref(), Some("3 need you"));

        // Without a "Needs you" heading every reply-owed embed counts, once.
        doc.blocks
            .retain(|n| !matches!(&n.block, Block::Heading { level: 2, .. }));
        assert_eq!(needs_you(&doc), 4, "a, b, c and the to-do");
    }
}
