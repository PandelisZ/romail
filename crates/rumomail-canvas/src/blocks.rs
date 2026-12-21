//! The canvas block model: what a canvas document is made of.
//!
//! **Contract** (canvas-engine owns this file; canvas-ui renders it; the
//! agent emits it through the `canvas_emit` tool). Every block is typed and
//! drawn with native components: there is no HTML anywhere, links are only
//! `http`/`https`/`mailto` or internal references (thread, person), and all
//! sizes are capped ([`limits`]). Agent output is untrusted model text: it
//! goes through [`Block::validate`] before it is stored.
//!
//! JSON shape (serde, `snake_case`, internally tagged by `type`) is the wire
//! format of `canvas_emit` and the storage format of `blocks.json`; changing
//! it needs a store migration and a tool-schema update together.

use rumomail_core::ids::{AccountId, MessageId, ThreadId};
use rumomail_core::time::Timestamp;
use serde::{Deserialize, Serialize};

/// Caps. Over a cap, validation fails (agent input) or the editor refuses
/// the edit (user input); nothing is silently truncated except where noted.
pub mod limits {
    /// Blocks in one document.
    pub const MAX_BLOCKS_PER_DOC: usize = 2_000;
    /// Characters of text in one inline run sequence.
    pub const MAX_INLINE_CHARS: usize = 4_000;
    /// Spans in one inline sequence.
    pub const MAX_SPANS: usize = 200;
    /// Characters in a code block.
    pub const MAX_CODE_CHARS: usize = 20_000;
    /// Nesting of list / to-do items.
    pub const MAX_DEPTH: u8 = 4;
    /// Entries in a sender stack, timeline, stat row, action log.
    pub const MAX_ITEMS: usize = 50;
    /// Points per chart series and series per chart.
    pub const MAX_POINTS: usize = 64;
    pub const MAX_SERIES: usize = 4;
    /// Threads referenced by one block.
    pub const MAX_THREAD_REFS: usize = 50;
    /// Bytes of a URL.
    pub const MAX_URL_BYTES: usize = 2_048;
    /// Output kept per shell command in the action log (the rest is cut and
    /// flagged).
    pub const MAX_COMMAND_OUTPUT_BYTES: usize = 16 * 1024;
}

/// Inline marks (bit set). Serialised as a list of names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Marks {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub italic: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strike: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub code: bool,
    /// Highlighted (the canvas's "marker" emphasis).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub highlight: bool,
}

/// What an inline link points at.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InlineLink {
    /// `http`, `https` or `mailto` only (validated); opened only on click.
    Url { url: String },
    /// A conversation: opens it in the reader.
    Thread { thread: MailRef },
    /// A person: opens the Contact view.
    Person { email: String },
}

/// One styled run of text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Span {
    pub text: String,
    #[serde(default, flatten)]
    pub marks: Marks,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<InlineLink>,
}

impl Span {
    pub fn plain(text: impl Into<String>) -> Span {
        Span {
            text: text.into(),
            ..Span::default()
        }
    }
}

/// A run of inline text (the "markdown-like" part).
pub type Inline = Vec<Span>;

/// Plain text of an inline sequence.
pub fn inline_text(inline: &[Span]) -> String {
    inline.iter().map(|s| s.text.as_str()).collect()
}

/// A reference to mail. `account` is the account's e-mail address (stable
/// across a re-added account and readable by the model); `account_id` is
/// filled by the engine when it resolves the reference and is the key the
/// UI uses.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MailRef {
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<AccountId>,
    pub thread: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<MessageId>,
}

/// What a live thread embed shows when it is painted before the store has
/// answered (instant paint from the document); refreshed from the store on
/// load and on `ThreadsChanged`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ThreadSnapshot {
    pub subject: String,
    /// Display names of the people in it, newest first.
    #[serde(default)]
    pub people: Vec<String>,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    pub unread: bool,
    #[serde(default)]
    pub last_date: Option<Timestamp>,
}

/// Mail actions a thread embed or sender stack offers as buttons with keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbedAction {
    Open,
    Reply,
    Archive,
    Trash,
    Snooze,
    Star,
    MarkRead,
    Label,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    #[default]
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
}

/// Canvas-specific glyphs (mapped to `IconName` by the UI; unknown names
/// fall back to a neutral dot).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanvasIcon {
    Briefing,
    Mail,
    Reply,
    Calendar,
    Clock,
    Check,
    Star,
    Person,
    Warning,
    Info,
    Sparkle,
    Archive,
    Trash,
    Label,
    Terminal,
    Link,
}

/// One person in a [`Block::SenderStack`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SenderEntry {
    pub email: String,
    #[serde(default)]
    pub name: Option<String>,
    /// Conversations from them in the period.
    pub count: u32,
    #[serde(default)]
    pub threads: Vec<MailRef>,
    /// One line on what they want ("asks for the Q3 numbers").
    #[serde(default)]
    pub summary: Inline,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineKind {
    #[default]
    Event,
    Meeting,
    Deadline,
    Mail,
}

/// One entry of a [`Block::Timeline`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TimelineItem {
    /// Exact time when known; `label` is what is shown ("09:30",
    /// "Tomorrow", "Fri").
    #[serde(default)]
    pub at: Option<Timestamp>,
    pub label: String,
    pub title: Inline,
    #[serde(default)]
    pub detail: Inline,
    #[serde(default)]
    pub kind: TimelineKind,
    #[serde(default)]
    pub thread: Option<MailRef>,
}

/// One figure of a [`Block::Stats`] row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatItem {
    pub label: String,
    /// Shown as given ("12", "3h", "–").
    pub value: String,
    /// Change against the previous period, shown as an arrow and percent.
    #[serde(default)]
    pub delta: Option<f32>,
    /// Sparkline points (at most [`limits::MAX_POINTS`]).
    #[serde(default)]
    pub trend: Vec<f32>,
    #[serde(default)]
    pub tone: Tone,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChartKind {
    #[default]
    Bar,
    Line,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChartSeries {
    pub label: String,
    pub points: Vec<f32>,
}

/// One entry of the "actions taken" block. `id` keys the engine's action
/// log; undo goes through [`crate::Canvas::undo_action`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionEntry {
    pub id: crate::actions::ActionId,
    pub at: Timestamp,
    /// One line: "Archived 3 newsletters", "Ran `ls ~/Downloads`".
    pub summary: String,
    pub kind: crate::actions::ActionKindTag,
    #[serde(default)]
    pub threads: Vec<MailRef>,
    /// Undo exists for this entry (and has not been used).
    pub undoable: bool,
    #[serde(default)]
    pub undone: bool,
    #[serde(default)]
    pub failed: bool,
}

/// Agent run state, shown live in an [`Block::AgentStatus`] block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentState {
    Queued,
    Thinking,
    /// `step`: what it is doing ("Reading 42 conversations").
    Working {
        step: String,
    },
    Done,
    Cancelled,
    Failed {
        message: String,
    },
}

/// A canvas block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    /// `level` 1..=3.
    Heading {
        level: u8,
        text: Inline,
    },
    Paragraph {
        text: Inline,
    },
    /// Bulleted list item; consecutive items form a list.
    Bullet {
        #[serde(default)]
        depth: u8,
        text: Inline,
    },
    /// Numbered list item; numbers are computed when drawn.
    Numbered {
        #[serde(default)]
        depth: u8,
        text: Inline,
    },
    /// Checklist item. `thread` links a task found in mail.
    Todo {
        #[serde(default)]
        depth: u8,
        checked: bool,
        text: Inline,
        #[serde(default)]
        due: Option<Timestamp>,
        #[serde(default)]
        thread: Option<MailRef>,
    },
    Quote {
        text: Inline,
        #[serde(default)]
        cite: Option<MailRef>,
    },
    Code {
        #[serde(default)]
        language: Option<String>,
        text: String,
    },
    Callout {
        #[serde(default)]
        tone: Tone,
        #[serde(default)]
        icon: Option<CanvasIcon>,
        #[serde(default)]
        title: Inline,
        text: Inline,
    },
    Divider,
    /// A live conversation: opens the thread, shows its current state and
    /// carries actions.
    ThreadEmbed {
        thread: MailRef,
        #[serde(default)]
        snapshot: ThreadSnapshot,
        /// Why it is here ("Sam needs the contract by Friday").
        #[serde(default)]
        note: Inline,
        #[serde(default)]
        actions: Vec<EmbedAction>,
    },
    /// Grouped senders ("5 people need you").
    SenderStack {
        #[serde(default)]
        title: Option<String>,
        senders: Vec<SenderEntry>,
    },
    Timeline {
        #[serde(default)]
        title: Option<String>,
        items: Vec<TimelineItem>,
    },
    /// A row of figures with optional sparklines.
    Stats {
        items: Vec<StatItem>,
    },
    /// A small chart.
    Chart {
        #[serde(default)]
        kind: ChartKind,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        x_labels: Vec<String>,
        series: Vec<ChartSeries>,
    },
    /// "Actions taken" by one run, with undo handles. Written by the
    /// engine only (the agent cannot emit or edit it).
    ActionLog {
        run: crate::engine::RunId,
        entries: Vec<ActionEntry>,
    },
    /// Live status of one run. Written by the engine only (the agent
    /// reports progress through `canvas_status`).
    AgentStatus {
        run: crate::engine::RunId,
        state: AgentState,
        /// Streaming commentary (the latest agent message delta, capped).
        #[serde(default)]
        detail: String,
    },
    /// The user's in-place request ("summarise this thread here"). The
    /// answer lands as blocks after it.
    Ask {
        prompt: String,
        #[serde(default)]
        run: Option<crate::engine::RunId>,
    },
}

/// Why a block was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BlockError {
    #[error("{0} is too long")]
    TooLong(&'static str),
    #[error("too many {0}")]
    TooMany(&'static str),
    #[error("unsafe link: {0}")]
    UnsafeLink(String),
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error("{0} blocks are written by RumoMail, not by the agent")]
    EngineOnly(&'static str),
}

impl Block {
    /// The block's type name as in the JSON (`"thread_embed"`).
    pub fn kind(&self) -> &'static str {
        match self {
            Block::Heading { .. } => "heading",
            Block::Paragraph { .. } => "paragraph",
            Block::Bullet { .. } => "bullet",
            Block::Numbered { .. } => "numbered",
            Block::Todo { .. } => "todo",
            Block::Quote { .. } => "quote",
            Block::Code { .. } => "code",
            Block::Callout { .. } => "callout",
            Block::Divider => "divider",
            Block::ThreadEmbed { .. } => "thread_embed",
            Block::SenderStack { .. } => "sender_stack",
            Block::Timeline { .. } => "timeline",
            Block::Stats { .. } => "stats",
            Block::Chart { .. } => "chart",
            Block::ActionLog { .. } => "action_log",
            Block::AgentStatus { .. } => "agent_status",
            Block::Ask { .. } => "ask",
        }
    }

    /// Blocks only the engine writes.
    pub fn is_engine_only(&self) -> bool {
        matches!(self, Block::ActionLog { .. } | Block::AgentStatus { .. })
    }

    /// Every thread the block references (for live refresh and the agent's
    /// context).
    pub fn thread_refs(&self) -> Vec<&MailRef> {
        fn inline_refs<'a>(inline: &'a [Span], out: &mut Vec<&'a MailRef>) {
            out.extend(inline.iter().filter_map(|s| match &s.link {
                Some(InlineLink::Thread { thread }) => Some(thread),
                _ => None,
            }));
        }
        let mut out = Vec::new();
        match self {
            Block::Heading { text, .. }
            | Block::Paragraph { text }
            | Block::Bullet { text, .. }
            | Block::Numbered { text, .. } => inline_refs(text, &mut out),
            Block::Todo { text, thread, .. } => {
                out.extend(thread.iter());
                inline_refs(text, &mut out);
            }
            Block::Quote { text, cite } => {
                out.extend(cite.iter());
                inline_refs(text, &mut out);
            }
            Block::Callout { title, text, .. } => {
                inline_refs(title, &mut out);
                inline_refs(text, &mut out);
            }
            Block::ThreadEmbed { thread, note, .. } => {
                out.push(thread);
                inline_refs(note, &mut out);
            }
            Block::SenderStack { senders, .. } => {
                out.extend(senders.iter().flat_map(|s| s.threads.iter()))
            }
            Block::Timeline { items, .. } => {
                out.extend(items.iter().filter_map(|i| i.thread.as_ref()))
            }
            Block::ActionLog { entries, .. } => {
                out.extend(entries.iter().flat_map(|e| e.threads.iter()))
            }
            Block::Code { .. }
            | Block::Divider
            | Block::Stats { .. }
            | Block::Chart { .. }
            | Block::AgentStatus { .. }
            | Block::Ask { .. } => {}
        }
        out
    }

    /// Check a block against the caps and the link rules. `from_agent`
    /// additionally refuses engine-only blocks.
    pub fn validate(&self, from_agent: bool) -> Result<(), BlockError> {
        use limits::*;
        if from_agent && self.is_engine_only() {
            return Err(BlockError::EngineOnly(self.kind()));
        }
        let depth_ok = |d: u8| {
            if d > MAX_DEPTH {
                Err(BlockError::Invalid("depth"))
            } else {
                Ok(())
            }
        };
        let count = |n: usize, what: &'static str| {
            if n > MAX_ITEMS {
                Err(BlockError::TooMany(what))
            } else {
                Ok(())
            }
        };
        match self {
            Block::Heading { level, text } => {
                if !(1..=3).contains(level) {
                    return Err(BlockError::Invalid("heading level"));
                }
                validate_inline(text)
            }
            Block::Paragraph { text } => validate_inline(text),
            Block::Bullet { depth, text } | Block::Numbered { depth, text } => {
                depth_ok(*depth)?;
                validate_inline(text)
            }
            Block::Todo { depth, text, .. } => {
                depth_ok(*depth)?;
                validate_inline(text)
            }
            Block::Quote { text, .. } => validate_inline(text),
            Block::Code { language, text } => {
                if text.chars().count() > MAX_CODE_CHARS {
                    return Err(BlockError::TooLong("code"));
                }
                if language.as_ref().is_some_and(|l| l.len() > 32) {
                    return Err(BlockError::TooLong("language"));
                }
                Ok(())
            }
            Block::Callout { title, text, .. } => {
                validate_inline(title)?;
                validate_inline(text)
            }
            Block::Divider => Ok(()),
            Block::ThreadEmbed { note, actions, .. } => {
                if actions.len() > 8 {
                    return Err(BlockError::TooMany("actions"));
                }
                validate_inline(note)
            }
            Block::SenderStack { senders, .. } => {
                count(senders.len(), "senders")?;
                for s in senders {
                    if s.threads.len() > MAX_THREAD_REFS {
                        return Err(BlockError::TooMany("threads"));
                    }
                    validate_inline(&s.summary)?;
                }
                Ok(())
            }
            Block::Timeline { items, .. } => {
                count(items.len(), "timeline items")?;
                for item in items {
                    if item.label.chars().count() > 40 {
                        return Err(BlockError::TooLong("timeline label"));
                    }
                    validate_inline(&item.title)?;
                    validate_inline(&item.detail)?;
                }
                Ok(())
            }
            Block::Stats { items } => {
                count(items.len(), "stats")?;
                for item in items {
                    if item.trend.len() > MAX_POINTS {
                        return Err(BlockError::TooMany("points"));
                    }
                    if item
                        .trend
                        .iter()
                        .chain(item.delta.iter())
                        .any(|v| !v.is_finite())
                    {
                        return Err(BlockError::Invalid("number"));
                    }
                }
                Ok(())
            }
            Block::Chart {
                series, x_labels, ..
            } => {
                if series.len() > MAX_SERIES {
                    return Err(BlockError::TooMany("series"));
                }
                if x_labels.len() > MAX_POINTS {
                    return Err(BlockError::TooMany("labels"));
                }
                for s in series {
                    if s.points.len() > MAX_POINTS {
                        return Err(BlockError::TooMany("points"));
                    }
                    if s.points.iter().any(|v| !v.is_finite()) {
                        return Err(BlockError::Invalid("number"));
                    }
                }
                Ok(())
            }
            Block::ActionLog { entries, .. } => {
                if entries.len() > 500 {
                    return Err(BlockError::TooMany("actions"));
                }
                Ok(())
            }
            Block::AgentStatus { .. } => Ok(()),
            Block::Ask { prompt, .. } => {
                if prompt.chars().count() > MAX_INLINE_CHARS {
                    return Err(BlockError::TooLong("prompt"));
                }
                Ok(())
            }
        }
    }
}

/// Caps and link rules for one inline sequence.
pub fn validate_inline(inline: &[Span]) -> Result<(), BlockError> {
    if inline.len() > limits::MAX_SPANS {
        return Err(BlockError::TooMany("spans"));
    }
    let chars: usize = inline.iter().map(|s| s.text.chars().count()).sum();
    if chars > limits::MAX_INLINE_CHARS {
        return Err(BlockError::TooLong("text"));
    }
    for span in inline {
        if let Some(InlineLink::Url { url }) = &span.link
            && !is_safe_url(url)
        {
            return Err(BlockError::UnsafeLink(url.chars().take(80).collect()));
        }
    }
    Ok(())
}

/// `http:`, `https:` or `mailto:` with something after the scheme, no
/// whitespace or control characters, at most [`limits::MAX_URL_BYTES`].
pub fn is_safe_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    url.len() <= limits::MAX_URL_BYTES
        && ["http://", "https://", "mailto:"]
            .iter()
            .any(|scheme| lower.starts_with(scheme) && url.len() > scheme.len())
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail_ref() -> MailRef {
        MailRef {
            account: "ada@example.com".into(),
            account_id: None,
            thread: ThreadId::new("t1"),
            message: None,
        }
    }

    #[test]
    fn json_shape_is_tagged_and_round_trips() {
        let block = Block::ThreadEmbed {
            thread: mail_ref(),
            snapshot: ThreadSnapshot::default(),
            note: vec![Span {
                text: "needs you".into(),
                marks: Marks {
                    bold: true,
                    ..Marks::default()
                },
                link: None,
            }],
            actions: vec![EmbedAction::Reply, EmbedAction::Archive],
        };
        let json = serde_json::to_value(&block).unwrap();
        assert_eq!(json["type"], "thread_embed");
        assert_eq!(json["note"][0]["bold"], true);
        let back: Block = serde_json::from_value(json).unwrap();
        assert_eq!(back, block);
        assert_eq!(back.thread_refs().len(), 1);
        // What a model would write: minimal fields, defaults fill the rest.
        let todo: Block = serde_json::from_str(
            r#"{"type":"todo","checked":false,"text":[{"text":"Send the deck"}]}"#,
        )
        .unwrap();
        assert!(todo.validate(true).is_ok());
    }

    #[test]
    fn validation_refuses_unsafe_links_oversize_and_engine_blocks() {
        let link = |url: &str| Block::Paragraph {
            text: vec![Span {
                text: "x".into(),
                marks: Marks::default(),
                link: Some(InlineLink::Url { url: url.into() }),
            }],
        };
        assert!(link("https://example.com").validate(true).is_ok());
        assert!(link("mailto:a@example.com").validate(true).is_ok());
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://a b",
            "data:text/html,x",
        ] {
            assert!(
                matches!(link(bad).validate(true), Err(BlockError::UnsafeLink(_))),
                "{bad}"
            );
        }
        let long = Block::Paragraph {
            text: vec![Span::plain("a".repeat(limits::MAX_INLINE_CHARS + 1))],
        };
        assert_eq!(long.validate(false), Err(BlockError::TooLong("text")));
        let status = Block::AgentStatus {
            run: crate::engine::RunId("r1".into()),
            state: AgentState::Done,
            detail: String::new(),
        };
        assert!(matches!(
            status.validate(true),
            Err(BlockError::EngineOnly(_))
        ));
        assert!(status.validate(false).is_ok());
        let chart = Block::Chart {
            kind: ChartKind::Bar,
            title: None,
            x_labels: vec![],
            series: vec![ChartSeries {
                label: "mail".into(),
                points: vec![1.0, f32::NAN],
            }],
        };
        assert_eq!(chart.validate(true), Err(BlockError::Invalid("number")));
        let heading = Block::Heading {
            level: 4,
            text: vec![],
        };
        assert!(heading.validate(true).is_err());
    }
}
