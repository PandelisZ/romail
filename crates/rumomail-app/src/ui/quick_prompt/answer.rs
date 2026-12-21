//! What one agent run wrote, read back from the canvas document it wrote
//! into: the answer as Markdown text for the bar, the conversations it
//! named (in order, once each) and where the run is.
//!
//! The quick prompt asks the Canvas agent (`rumomail_canvas::Canvas`), which
//! answers with typed blocks; the bar shows them compactly. A thread embed
//! is a result row; every other block becomes a line of text, and the
//! conversations it links to become rows too. "Actions taken" are read
//! from the engine's actions log, not from here.

use rumomail_canvas::blocks::{AgentState, Block, MailRef, ThreadSnapshot, inline_text};
use rumomail_canvas::doc::{CanvasDoc, Origin};
use rumomail_canvas::{BlockId, RunId};

/// A conversation the agent pointed to.
#[derive(Clone, Debug, PartialEq)]
pub struct FoundThread {
    pub mail: MailRef,
    /// What a thread embed carried (shown until the store answers).
    pub snapshot: Option<ThreadSnapshot>,
    /// The agent's note on it ("needs a reply by Friday").
    pub note: String,
}

/// One run's answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Answer {
    pub markdown: String,
    pub threads: Vec<FoundThread>,
    /// The run's status block, once the engine has written it.
    pub state: Option<AgentState>,
    /// The latest progress line of the status block.
    pub detail: String,
}

impl Answer {
    pub fn is_finished(&self) -> bool {
        matches!(
            self.state,
            Some(AgentState::Done | AgentState::Cancelled | AgentState::Failed { .. })
        )
    }
}

/// The run that answers the ask block `anchor`, once the engine named it.
pub fn run_of(doc: &CanvasDoc, anchor: &BlockId) -> Option<RunId> {
    match &doc.block(anchor)?.block {
        Block::Ask { run, .. } => run.clone(),
        _ => None,
    }
}

/// Read what `run` wrote into `doc`.
pub fn extract(doc: &CanvasDoc, run: &RunId) -> Answer {
    let mut answer = Answer::default();
    let mut lines: Vec<String> = Vec::new();
    let mut number = 0usize;
    for node in &doc.blocks {
        match (&node.block, &node.origin) {
            (
                Block::AgentStatus {
                    run: r,
                    state,
                    detail,
                },
                _,
            ) if r == run => {
                answer.state = Some(state.clone());
                answer.detail = match state {
                    AgentState::Working { step } if detail.trim().is_empty() => step.clone(),
                    _ => detail.clone(),
                };
            }
            (block, Origin::Agent { run: r }) if r == run => {
                if let Block::ThreadEmbed {
                    thread,
                    snapshot,
                    note,
                    ..
                } = block
                {
                    push_thread(
                        &mut answer.threads,
                        thread,
                        Some(snapshot.clone()),
                        inline_text(note),
                    );
                    continue;
                }
                number = match block {
                    Block::Numbered { .. } => number + 1,
                    _ => 0,
                };
                if let Some(line) = markdown_line(block, number) {
                    lines.push(line);
                }
                for mail in block.thread_refs() {
                    push_thread(&mut answer.threads, mail, None, String::new());
                }
            }
            _ => {}
        }
    }
    answer.markdown = lines.join("\n").trim().to_owned();
    answer
}

fn push_thread(
    threads: &mut Vec<FoundThread>,
    mail: &MailRef,
    snapshot: Option<ThreadSnapshot>,
    note: String,
) {
    let same = |found: &FoundThread| {
        found.mail.thread == mail.thread
            && (found.mail.account_id == mail.account_id
                || found.mail.account.eq_ignore_ascii_case(&mail.account))
    };
    match threads.iter_mut().find(|found| same(found)) {
        // A later embed of a conversation first linked in text brings
        // its snapshot and note.
        Some(found) => {
            if found.snapshot.is_none() {
                found.snapshot = snapshot;
            }
            if found.note.is_empty() {
                found.note = note;
            }
        }
        None => threads.push(FoundThread {
            mail: mail.clone(),
            snapshot,
            note,
        }),
    }
}

/// One block as a line of the Markdown the bar draws (`None`: nothing to
/// show as text). `number` is the item's position in a numbered list.
fn markdown_line(block: &Block, number: usize) -> Option<String> {
    let indent = |depth: u8| "  ".repeat(usize::from(depth.min(4)));
    let line = match block {
        Block::Heading { text, .. } => format!("## {}", inline_text(text)),
        Block::Paragraph { text } => format!("\n{}\n", inline_text(text)),
        Block::Bullet { depth, text } => format!("{}- {}", indent(*depth), inline_text(text)),
        Block::Numbered { depth, text } => {
            format!("{}{}. {}", indent(*depth), number.max(1), inline_text(text))
        }
        Block::Todo {
            depth,
            checked,
            text,
            ..
        } => format!(
            "{}- {} {}",
            indent(*depth),
            if *checked { "☑" } else { "☐" },
            inline_text(text)
        ),
        Block::Quote { text, .. } => format!("> {}", inline_text(text)),
        Block::Code { text, .. } => text.clone(),
        Block::Callout { title, text, .. } => {
            let title = inline_text(title);
            let text = inline_text(text);
            if title.trim().is_empty() {
                format!("\n{text}\n")
            } else {
                format!("\n**{title}** {text}\n")
            }
        }
        Block::SenderStack { title, senders } => {
            let mut out = title
                .as_ref()
                .map(|t| format!("## {t}\n"))
                .unwrap_or_default();
            for sender in senders {
                let name = sender.name.clone().unwrap_or_else(|| sender.email.clone());
                let summary = inline_text(&sender.summary);
                out.push_str(&format!("- **{name}** ({})", sender.count));
                if !summary.trim().is_empty() {
                    out.push_str(&format!(": {summary}"));
                }
                out.push('\n');
            }
            out
        }
        Block::Timeline { title, items } => {
            let mut out = title
                .as_ref()
                .map(|t| format!("## {t}\n"))
                .unwrap_or_default();
            for item in items {
                out.push_str(&format!(
                    "- **{}** {}\n",
                    item.label,
                    inline_text(&item.title)
                ));
            }
            out
        }
        Block::Stats { items } => items
            .iter()
            .map(|item| format!("**{}** {}", item.value, item.label))
            .collect::<Vec<_>>()
            .join(" · "),
        Block::Chart { title, .. } => title.clone()?,
        Block::Divider
        | Block::ThreadEmbed { .. }
        | Block::ActionLog { .. }
        | Block::AgentStatus { .. }
        | Block::Ask { .. } => return None,
    };
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_canvas::blocks::Span;
    use rumomail_canvas::doc::{Author, CanvasOp, DocId, DocKind, Position, apply_ops};
    use rumomail_core::{AccountId, ThreadId, Timestamp};

    fn mail(thread: &str) -> MailRef {
        MailRef {
            account: "me@example.com".into(),
            account_id: Some(AccountId(1)),
            thread: ThreadId::new(thread),
            message: None,
        }
    }

    #[test]
    fn the_runs_blocks_become_text_and_rows() {
        let run = RunId("run_a".into());
        let other = RunId("run_b".into());
        let mut doc = CanvasDoc::new(DocId::new_page(), DocKind::Page, "Quick", Timestamp(0));
        let insert = |blocks: Vec<Block>| CanvasOp::Insert {
            position: Position::End,
            blocks: blocks.into_iter().map(|b| (None, b)).collect(),
        };
        apply_ops(
            &mut doc,
            &Author::Agent(other.clone()),
            &[insert(vec![Block::Paragraph {
                text: vec![Span::plain("an older answer")],
            }])],
            Timestamp(1),
        )
        .unwrap();
        apply_ops(
            &mut doc,
            &Author::Engine,
            &[insert(vec![Block::AgentStatus {
                run: run.clone(),
                state: AgentState::Done,
                detail: String::new(),
            }])],
            Timestamp(2),
        )
        .unwrap();
        let mut linked = Span::plain("the deck");
        linked.link = Some(rumomail_canvas::blocks::InlineLink::Thread { thread: mail("t2") });
        apply_ops(
            &mut doc,
            &Author::Agent(run.clone()),
            &[insert(vec![
                Block::Paragraph {
                    text: vec![Span::plain("Two match."), linked],
                },
                Block::Numbered {
                    depth: 0,
                    text: vec![Span::plain("first")],
                },
                Block::Numbered {
                    depth: 0,
                    text: vec![Span::plain("second")],
                },
                Block::ThreadEmbed {
                    thread: mail("t1"),
                    snapshot: ThreadSnapshot {
                        subject: "Invoice".into(),
                        ..ThreadSnapshot::default()
                    },
                    note: vec![Span::plain("due Friday")],
                    actions: vec![],
                },
                Block::ThreadEmbed {
                    thread: mail("t2"),
                    snapshot: ThreadSnapshot::default(),
                    note: vec![],
                    actions: vec![],
                },
            ])],
            Timestamp(3),
        )
        .unwrap();
        let answer = extract(&doc, &run);
        assert!(answer.is_finished());
        assert!(answer.markdown.contains("Two match.the deck"));
        assert!(answer.markdown.contains("1. first\n2. second"));
        assert!(!answer.markdown.contains("older"), "other runs stay out");
        let ids: Vec<&str> = answer
            .threads
            .iter()
            .map(|t| t.mail.thread.as_str())
            .collect();
        assert_eq!(ids, ["t2", "t1"], "in order, once each");
        assert_eq!(answer.threads[1].note, "due Friday");
        assert!(
            answer.threads[0].snapshot.is_some(),
            "the later embed fills it in"
        );
    }
}
