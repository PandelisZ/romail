//! The canvas view's pure logic: no GPUI, no engine calls, unit-tested.
//!
//! Days and titles, list numbering, what a block's text is, the
//! markdown-like typing shortcuts, inline markdown, block ↔ markdown for
//! the clipboard, inverse operations for the editor's undo, the slash menu,
//! the minimal list splice for a changed document, and mail-reference
//! resolution.

use chrono::{Datelike, Local, NaiveDate, Weekday};
use rumomail_canvas::blocks::{Block, InlineLink, MailRef, Marks, Span, inline_text, is_safe_url};
use rumomail_canvas::doc::{BlockId, BlockNode, CanvasDoc, CanvasOp, Position};
use rumomail_canvas::schedule;
use rumomail_canvas::{DocId, LocalDay};
use rumomail_core::{Account, ThreadKey};
use std::ops::Range;

// ---------------------------------------------------------------------------
// What the pane shows
// ---------------------------------------------------------------------------

/// The document on screen: a day's briefing or a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Day(LocalDay),
    Page(DocId),
}

/// Today in the user's time zone.
pub fn today() -> LocalDay {
    schedule::local_day(Local::now().naive_local())
}

fn date(day: LocalDay) -> Option<NaiveDate> {
    schedule::naive_date(day)
}

/// "Today", "Yesterday", "Tomorrow", else "Friday 18 December" (the year
/// only when it is not this year's).
pub fn day_title(day: LocalDay, today: LocalDay) -> String {
    let (Some(d), Some(t)) = (date(day), date(today)) else {
        return day.to_string();
    };
    match (d - t).num_days() {
        0 => "Today".to_owned(),
        -1 => "Yesterday".to_owned(),
        1 => "Tomorrow".to_owned(),
        _ if d.year() == t.year() => d.format("%A %-d %B").to_string(),
        _ => d.format("%A %-d %B %Y").to_string(),
    }
}

/// The long form under the title: "Saturday 19 December 2026".
pub fn day_long(day: LocalDay) -> String {
    date(day).map_or_else(|| day.to_string(), |d| d.format("%A %-d %B %Y").to_string())
}

/// Weekday initials and day number for the day strip: ("Sat", "19").
pub fn day_chip(day: LocalDay) -> (String, String) {
    match date(day) {
        Some(d) => (d.format("%a").to_string(), d.day().to_string()),
        None => (String::new(), day.day.to_string()),
    }
}

/// The greeting a fresh briefing is headed with.
pub fn greeting(hour: u32) -> &'static str {
    match hour {
        5..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    }
}

/// The last `count` days ending at `today`, oldest first.
pub fn recent_days(today: LocalDay, count: usize) -> Vec<LocalDay> {
    (0..count as i64)
        .rev()
        .filter_map(|back| schedule::shift_day(today, -back))
        .collect()
}

/// How many days the header's week strip shows in a canvas pane `width`
/// points wide. The header also holds the title and its subtitle (which
/// keep about 300 points), the chevrons and two buttons; the strip drops
/// its earliest days first, then goes (the chevrons and `[` / `]` stay).
pub fn strip_days(width: f32) -> usize {
    if width >= 900. {
        7
    } else if width >= 820. {
        5
    } else if width >= 720. {
        3
    } else {
        0
    }
}

/// The date under the header's title: "Sunday 20 December", the year only
/// when it is not this year's (it is low value and the header is tight).
pub fn day_subtitle(day: LocalDay, today: LocalDay) -> String {
    match (date(day), date(today)) {
        (Some(d), Some(t)) if d.year() == t.year() => d.format("%A %-d %B").to_string(),
        _ => day_long(day),
    }
}

/// Most avatars a sender stack overlaps before the rest become a "+N".
pub const STACK_MAX: usize = 4;

/// A sender stack of `count` people: how many avatars it draws and the
/// "+N" for the rest. Never more than [`STACK_MAX`] discs in all, the
/// chip counting as one, and never a "+1" (that disc may as well be the
/// avatar).
pub fn avatar_stack(count: usize) -> (usize, Option<usize>) {
    if count <= STACK_MAX {
        (count, None)
    } else {
        (STACK_MAX - 1, Some(count - (STACK_MAX - 1)))
    }
}

/// The per-sender count badge: only when there is more than one; a "1" on
/// every row is noise.
pub fn count_badge(count: u32) -> Option<String> {
    (count > 1).then(|| count.to_string())
}

/// Average advance of the timeline's label type (12 pt, medium), for
/// sizing its column without shaping text.
const LABEL_ADVANCE: f32 = 6.8;
/// The timeline's label column: at least a clock time wide, at most this.
pub const TIMELINE_LABEL_MIN: f32 = 44.;
pub const TIMELINE_LABEL_MAX: f32 = 112.;
/// Lines a timeline label may take before it is cut with an ellipsis.
pub const TIMELINE_LABEL_LINES: usize = 2;

/// Width of a timeline's label column for these labels: a clock time
/// ("9:30") gets a narrow column; a free-form label ("Within 30 days of
/// purchase") one wide enough to fit in two lines with its longest word
/// whole, capped so the titles keep the room. Longer ones are clamped to
/// [`TIMELINE_LABEL_LINES`] lines.
pub fn timeline_label_width<'a>(labels: impl IntoIterator<Item = &'a str>) -> f32 {
    let mut width = TIMELINE_LABEL_MIN;
    for label in labels {
        let chars = label.trim().chars().count() as f32;
        let word = label
            .split_whitespace()
            .map(|w| w.chars().count())
            .max()
            .unwrap_or(0) as f32;
        let lines = TIMELINE_LABEL_LINES as f32;
        // Wrapping breaks at words: half the longest word of slack.
        let need = (chars / lines + word / 2.).max(word) * LABEL_ADVANCE + 6.;
        width = width.max(need);
    }
    width.min(TIMELINE_LABEL_MAX).ceil()
}

/// Whether `day` is a weekend day (the strip draws them quieter).
pub fn is_weekend(day: LocalDay) -> bool {
    date(day).is_some_and(|d| matches!(d.weekday(), Weekday::Sat | Weekday::Sun))
}

// ---------------------------------------------------------------------------
// Blocks
// ---------------------------------------------------------------------------

/// Blocks whose text the user edits in place.
pub fn is_text_block(block: &Block) -> bool {
    matches!(
        block,
        Block::Heading { .. }
            | Block::Paragraph { .. }
            | Block::Bullet { .. }
            | Block::Numbered { .. }
            | Block::Todo { .. }
            | Block::Quote { .. }
            | Block::Callout { .. }
            | Block::Code { .. }
    )
}

/// List-like blocks: `enter` on a non-empty one continues the list.
pub fn is_list_block(block: &Block) -> bool {
    matches!(
        block,
        Block::Bullet { .. } | Block::Numbered { .. } | Block::Todo { .. }
    )
}

/// The inline text a block carries (callouts: the body).
pub fn block_inline(block: &Block) -> Option<&[Span]> {
    match block {
        Block::Heading { text, .. }
        | Block::Paragraph { text }
        | Block::Bullet { text, .. }
        | Block::Numbered { text, .. }
        | Block::Todo { text, .. }
        | Block::Quote { text, .. }
        | Block::Callout { text, .. } => Some(text),
        _ => None,
    }
}

/// `block` with its inline text replaced (blocks without inline text are
/// returned unchanged).
pub fn with_inline(block: &Block, inline: Vec<Span>) -> Block {
    let mut out = block.clone();
    match &mut out {
        Block::Heading { text, .. }
        | Block::Paragraph { text }
        | Block::Bullet { text, .. }
        | Block::Numbered { text, .. }
        | Block::Todo { text, .. }
        | Block::Quote { text, .. }
        | Block::Callout { text, .. } => *text = inline,
        _ => {}
    }
    out
}

/// Plain text of a block for search, accessibility and the clipboard.
pub fn block_plain(block: &Block) -> String {
    match block {
        Block::Code { text, .. } => text.clone(),
        Block::Callout { title, text, .. } => {
            let title = inline_text(title);
            let text = inline_text(text);
            if title.is_empty() {
                text
            } else {
                format!("{title}: {text}")
            }
        }
        Block::ThreadEmbed { snapshot, note, .. } => {
            let note = inline_text(note);
            if note.is_empty() {
                snapshot.subject.clone()
            } else {
                format!("{} — {note}", snapshot.subject)
            }
        }
        Block::Ask { prompt, .. } => prompt.clone(),
        other => block_inline(other).map(inline_text).unwrap_or_default(),
    }
}

/// List depth of a block (0 for non-list blocks).
pub fn depth(block: &Block) -> u8 {
    match block {
        Block::Bullet { depth, .. } | Block::Numbered { depth, .. } | Block::Todo { depth, .. } => {
            *depth
        }
        _ => 0,
    }
}

/// `block` with its list depth changed by `delta` (clamped); `None` when it
/// is not a list block or the depth would not change.
pub fn shift_depth(block: &Block, delta: i8) -> Option<Block> {
    let max = rumomail_canvas::blocks::limits::MAX_DEPTH as i8;
    let mut out = block.clone();
    let d = match &mut out {
        Block::Bullet { depth, .. } | Block::Numbered { depth, .. } | Block::Todo { depth, .. } => {
            depth
        }
        _ => return None,
    };
    let next = (*d as i8 + delta).clamp(0, max) as u8;
    if next == *d {
        return None;
    }
    *d = next;
    Some(out)
}

/// The number drawn before each numbered item (`None` for other blocks).
/// Consecutive items at the same depth count up; a deeper item starts its
/// own count; anything else ends the list.
pub fn list_numbers(blocks: &[BlockNode]) -> Vec<Option<usize>> {
    let mut out = Vec::with_capacity(blocks.len());
    // counters[d] = last number used at depth d in the current run.
    let mut counters: Vec<usize> = Vec::new();
    for node in blocks {
        match &node.block {
            Block::Numbered { depth, .. } => {
                let d = usize::from(*depth);
                counters.truncate(d + 1);
                while counters.len() <= d {
                    counters.push(0);
                }
                counters[d] += 1;
                out.push(Some(counters[d]));
            }
            Block::Bullet { depth, .. } | Block::Todo { depth, .. } => {
                // A bullet at a shallower depth ends the deeper numbering.
                counters.truncate(usize::from(*depth));
                out.push(None);
            }
            _ => {
                counters.clear();
                out.push(None);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Typing shortcuts (markdown-like, at the start of a paragraph)
// ---------------------------------------------------------------------------

/// What a prefix typed at the start of a paragraph turns it into.
#[derive(Clone, Debug, PartialEq)]
pub enum Shortcut {
    /// Convert to this block (empty text) and keep the rest of the line.
    Convert { block: Box<Block>, strip: usize },
    /// `---`: a divider, then a fresh paragraph after it.
    Divider,
}

/// Recognise a markdown-like prefix in the text of a paragraph being
/// edited: `# `, `## `, `### `, `- `, `* `, `1. `, `[] `, `[ ] `, `[x] `,
/// `> `, `! ` (callout), `` ``` `` (code) and `---`.
pub fn typing_shortcut(text: &str) -> Option<Shortcut> {
    let empty = Vec::new;
    let convert = |block: Block, strip: usize| {
        Some(Shortcut::Convert {
            block: Box::new(block),
            strip,
        })
    };
    if text == "---" || text == "***" {
        return Some(Shortcut::Divider);
    }
    if text == "```" {
        return convert(
            Block::Code {
                language: None,
                text: String::new(),
            },
            3,
        );
    }
    for (prefix, level) in [("### ", 3u8), ("## ", 2), ("# ", 1)] {
        if text.starts_with(prefix) {
            return convert(
                Block::Heading {
                    level,
                    text: empty(),
                },
                prefix.len(),
            );
        }
    }
    for prefix in ["- ", "* ", "• "] {
        if text.starts_with(prefix) {
            return convert(
                Block::Bullet {
                    depth: 0,
                    text: empty(),
                },
                prefix.len(),
            );
        }
    }
    for (prefix, checked) in [
        ("[] ", false),
        ("[ ] ", false),
        ("[x] ", true),
        ("[X] ", true),
    ] {
        if text.starts_with(prefix) {
            return convert(
                Block::Todo {
                    depth: 0,
                    checked,
                    text: empty(),
                    due: None,
                    thread: None,
                },
                prefix.len(),
            );
        }
    }
    if text.starts_with("> ") {
        return convert(
            Block::Quote {
                text: empty(),
                cite: None,
            },
            2,
        );
    }
    if text.starts_with("! ") {
        return convert(
            Block::Callout {
                tone: rumomail_canvas::blocks::Tone::Accent,
                icon: None,
                title: empty(),
                text: empty(),
            },
            2,
        );
    }
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=3).contains(&digits)
        && (text[digits..].starts_with(". ") || text[digits..].starts_with(") "))
    {
        return convert(
            Block::Numbered {
                depth: 0,
                text: empty(),
            },
            digits + 2,
        );
    }
    None
}

// ---------------------------------------------------------------------------
// Inline markdown
// ---------------------------------------------------------------------------

/// Turn conservative inline markdown typed into unformatted text into
/// marks: `**bold**`, `*italic*`, `` `code` ``, `~~strike~~`,
/// `==highlight==` and `[label](https://…)`. A marker only counts when it
/// is closed on the same run and does not hug whitespace on the inside, so
/// `5 * 3` and `snake_case` stay as typed. Spans that already carry marks
/// or a link are kept as they are.
pub fn apply_inline_markdown(spans: Vec<Span>) -> Vec<Span> {
    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        if span.marks != Marks::default() || span.link.is_some() {
            out.push(span);
            continue;
        }
        out.extend(parse_inline(&span.text));
    }
    merge_spans(out)
}

fn parse_inline(text: &str) -> Vec<Span> {
    const PAIRS: [(&str, Mark); 5] = [
        ("**", Mark::Bold),
        ("~~", Mark::Strike),
        ("==", Mark::Highlight),
        ("`", Mark::Code),
        ("*", Mark::Italic),
    ];
    let mut out = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    'scan: while !rest.is_empty() {
        // [label](url)
        if let Some(after) = rest.strip_prefix('[')
            && let Some(close) = after.find("](")
            && let Some(end) = after[close + 2..].find(')')
        {
            let label = &after[..close];
            let url = &after[close + 2..close + 2 + end];
            if !label.is_empty() && !label.contains('[') && is_safe_url(url) {
                flush(&mut plain, &mut out);
                out.push(Span {
                    text: label.to_owned(),
                    marks: Marks::default(),
                    link: Some(InlineLink::Url {
                        url: url.to_owned(),
                    }),
                });
                rest = &after[close + 2 + end + 1..];
                continue 'scan;
            }
        }
        for (marker, mark) in PAIRS {
            if let Some(after) = rest.strip_prefix(marker)
                && let Some(end) = after.find(marker)
            {
                let inner = &after[..end];
                let hugs =
                    inner.starts_with(char::is_whitespace) || inner.ends_with(char::is_whitespace);
                // `**` must not be read as two italics, nor `*` inside `**`.
                let nested_star = marker == "*" && inner.starts_with('*');
                if !inner.is_empty() && !hugs && !nested_star {
                    flush(&mut plain, &mut out);
                    let mut marks = Marks::default();
                    mark.set(&mut marks);
                    out.push(Span {
                        text: inner.to_owned(),
                        marks,
                        link: None,
                    });
                    rest = &after[end + marker.len()..];
                    continue 'scan;
                }
            }
        }
        let ch = rest.chars().next().unwrap_or_default();
        plain.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    flush(&mut plain, &mut out);
    out
}

#[derive(Clone, Copy)]
enum Mark {
    Bold,
    Italic,
    Strike,
    Code,
    Highlight,
}

impl Mark {
    fn set(self, marks: &mut Marks) {
        match self {
            Mark::Bold => marks.bold = true,
            Mark::Italic => marks.italic = true,
            Mark::Strike => marks.strike = true,
            Mark::Code => marks.code = true,
            Mark::Highlight => marks.highlight = true,
        }
    }
}

fn flush(plain: &mut String, out: &mut Vec<Span>) {
    if !plain.is_empty() {
        out.push(Span::plain(std::mem::take(plain)));
    }
}

/// Join neighbouring spans with the same marks and link; drop empty ones.
pub fn merge_spans(spans: Vec<Span>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.marks == span.marks && last.link == span.link => {
                last.text.push_str(&span.text);
            }
            _ => out.push(span),
        }
    }
    out
}

/// Inline text as markdown (clipboard, the plain-text form of a copy).
pub fn inline_markdown(spans: &[Span]) -> String {
    let mut out = String::new();
    for span in spans {
        let mut text = span.text.clone();
        let m = span.marks;
        if m.code {
            text = format!("`{text}`");
        }
        if m.bold {
            text = format!("**{text}**");
        }
        if m.italic {
            text = format!("*{text}*");
        }
        if m.strike {
            text = format!("~~{text}~~");
        }
        if m.highlight {
            text = format!("=={text}==");
        }
        if let Some(InlineLink::Url { url }) = &span.link {
            text = format!("[{text}]({url})");
        }
        out.push_str(&text);
    }
    out
}

/// Blocks as markdown: what a copy puts on the clipboard as text (the
/// blocks themselves travel as JSON metadata for a paste back into a
/// canvas).
pub fn blocks_markdown(blocks: &[Block]) -> String {
    let mut out = Vec::new();
    let mut number = 0usize;
    for block in blocks {
        let indent = |d: u8| "  ".repeat(usize::from(d));
        if !matches!(block, Block::Numbered { .. }) {
            number = 0;
        }
        let line = match block {
            Block::Heading { level, text } => {
                format!(
                    "{} {}",
                    "#".repeat(usize::from(*level)),
                    inline_markdown(text)
                )
            }
            Block::Paragraph { text } => inline_markdown(text),
            Block::Bullet { depth, text } => {
                format!("{}- {}", indent(*depth), inline_markdown(text))
            }
            Block::Numbered { depth, text } => {
                number += 1;
                format!("{}{number}. {}", indent(*depth), inline_markdown(text))
            }
            Block::Todo {
                depth,
                checked,
                text,
                ..
            } => format!(
                "{}- [{}] {}",
                indent(*depth),
                if *checked { "x" } else { " " },
                inline_markdown(text)
            ),
            Block::Quote { text, .. } => format!("> {}", inline_markdown(text)),
            Block::Code { language, text } => format!(
                "```{}\n{}\n```",
                language.as_deref().unwrap_or_default(),
                text
            ),
            Block::Callout { title, text, .. } => {
                let title = inline_markdown(title);
                if title.is_empty() {
                    format!("> {}", inline_markdown(text))
                } else {
                    format!("> **{title}** {}", inline_markdown(text))
                }
            }
            Block::Divider => "---".to_owned(),
            Block::ThreadEmbed { snapshot, note, .. } => {
                let note = inline_markdown(note);
                if note.is_empty() {
                    format!("- ✉ {}", snapshot.subject)
                } else {
                    format!("- ✉ {} — {note}", snapshot.subject)
                }
            }
            Block::SenderStack { title, senders } => {
                let mut lines = Vec::new();
                if let Some(title) = title {
                    lines.push(format!("**{title}**"));
                }
                for s in senders {
                    let who = s.name.clone().unwrap_or_else(|| s.email.clone());
                    lines.push(format!(
                        "- {who} ({}) {}",
                        s.count,
                        inline_markdown(&s.summary)
                    ));
                }
                lines.join("\n")
            }
            Block::Timeline { title, items } => {
                let mut lines = Vec::new();
                if let Some(title) = title {
                    lines.push(format!("**{title}**"));
                }
                for item in items {
                    lines.push(format!(
                        "- {} — {}",
                        item.label,
                        inline_markdown(&item.title)
                    ));
                }
                lines.join("\n")
            }
            Block::Stats { items } => items
                .iter()
                .map(|s| format!("- {}: {}", s.label, s.value))
                .collect::<Vec<_>>()
                .join("\n"),
            Block::Chart { title, .. } => title.clone().unwrap_or_else(|| "(chart)".to_owned()),
            Block::ActionLog { entries, .. } => entries
                .iter()
                .map(|e| format!("- {}", e.summary))
                .collect::<Vec<_>>()
                .join("\n"),
            Block::AgentStatus { .. } => continue,
            Block::Ask { prompt, .. } => format!("> {prompt}"),
        };
        out.push(line);
    }
    out.join("\n\n")
}

// ---------------------------------------------------------------------------
// Undo: the inverse of a user batch
// ---------------------------------------------------------------------------

/// The batch that undoes `ops` applied to `before` (the document as it was
/// before them), or `None` when one of the ops cannot be inverted (titles,
/// unknown blocks). Inserted blocks must carry explicit ids (the editor
/// always mints them) so their removal can name them.
pub fn inverse_ops(before: &CanvasDoc, ops: &[CanvasOp]) -> Option<Vec<CanvasOp>> {
    let mut doc = before.clone();
    let mut inverse: Vec<CanvasOp> = Vec::new();
    for op in ops {
        // Where a block sits now, as a position an insert or a move can name.
        let position_of = |doc: &CanvasDoc, id: &BlockId| -> Option<Position> {
            let ix = doc.index_of(id)?;
            Some(if ix == 0 {
                Position::Start
            } else {
                Position::After {
                    id: doc.blocks[ix - 1].id.clone(),
                }
            })
        };
        match op {
            CanvasOp::Insert { position, blocks } => {
                let at = match position {
                    Position::Start => 0,
                    Position::End => doc.blocks.len(),
                    Position::After { id } => doc.index_of(id)? + 1,
                };
                for (offset, (id, block)) in blocks.iter().enumerate() {
                    let id = id.clone()?;
                    inverse.push(CanvasOp::Remove { id: id.clone() });
                    doc.blocks.insert(
                        at + offset,
                        BlockNode {
                            id,
                            block: block.clone(),
                            origin: rumomail_canvas::doc::Origin::User,
                            updated_at: rumomail_core::Timestamp::ZERO,
                        },
                    );
                }
            }
            CanvasOp::Replace { id, block } => {
                let ix = doc.index_of(id)?;
                inverse.push(CanvasOp::Replace {
                    id: id.clone(),
                    block: Box::new(doc.blocks[ix].block.clone()),
                });
                doc.blocks[ix].block = (**block).clone();
            }
            CanvasOp::Remove { id } => {
                let position = position_of(&doc, id)?;
                let ix = doc.index_of(id)?;
                let node = doc.blocks.remove(ix);
                inverse.push(CanvasOp::Insert {
                    position,
                    blocks: vec![(Some(node.id), node.block)],
                });
            }
            CanvasOp::Move { id, position } => {
                let back = position_of(&doc, id)?;
                inverse.push(CanvasOp::Move {
                    id: id.clone(),
                    position: back,
                });
                let ix = doc.index_of(id)?;
                let node = doc.blocks.remove(ix);
                let at = match position {
                    Position::Start => 0,
                    Position::End => doc.blocks.len(),
                    Position::After { id } => doc.index_of(id)? + 1,
                };
                doc.blocks.insert(at, node);
            }
            CanvasOp::SetChecked { id, checked } => {
                let ix = doc.index_of(id)?;
                let was = match &doc.blocks[ix].block {
                    Block::Todo { checked, .. } => *checked,
                    _ => return None,
                };
                inverse.push(CanvasOp::SetChecked {
                    id: id.clone(),
                    checked: was,
                });
                if let Block::Todo { checked: c, .. } = &mut doc.blocks[ix].block {
                    *c = *checked;
                }
            }
            CanvasOp::SetTitle { title } => {
                inverse.push(CanvasOp::SetTitle {
                    title: doc.title.clone(),
                });
                doc.title = title.clone();
            }
        }
    }
    inverse.reverse();
    Some(inverse)
}

// ---------------------------------------------------------------------------
// The slash menu
// ---------------------------------------------------------------------------

/// What a slash-menu entry does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlashKind {
    Heading(u8),
    Text,
    Bullet,
    Numbered,
    Todo,
    Quote,
    Code,
    Callout,
    Divider,
    /// Search for a conversation and embed it.
    Thread,
    /// Agent commands: they become an `ask` block.
    Ask,
    Summarise,
    Draft,
    Brief,
}

impl SlashKind {
    pub fn is_agent(self) -> bool {
        matches!(
            self,
            SlashKind::Ask | SlashKind::Summarise | SlashKind::Draft | SlashKind::Brief
        )
    }

    /// The empty block this entry inserts (agent commands and the thread
    /// picker have none).
    pub fn block(self) -> Option<Block> {
        let empty = Vec::new;
        Some(match self {
            SlashKind::Heading(level) => Block::Heading {
                level,
                text: empty(),
            },
            SlashKind::Text => Block::Paragraph { text: empty() },
            SlashKind::Bullet => Block::Bullet {
                depth: 0,
                text: empty(),
            },
            SlashKind::Numbered => Block::Numbered {
                depth: 0,
                text: empty(),
            },
            SlashKind::Todo => Block::Todo {
                depth: 0,
                checked: false,
                text: empty(),
                due: None,
                thread: None,
            },
            SlashKind::Quote => Block::Quote {
                text: empty(),
                cite: None,
            },
            SlashKind::Code => Block::Code {
                language: None,
                text: String::new(),
            },
            SlashKind::Callout => Block::Callout {
                tone: rumomail_canvas::blocks::Tone::Accent,
                icon: None,
                title: empty(),
                text: empty(),
            },
            SlashKind::Divider => Block::Divider,
            _ => return None,
        })
    }
}

/// One entry of the slash menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashItem {
    pub kind: SlashKind,
    pub title: &'static str,
    pub hint: &'static str,
    /// What typing after `/` matches besides the title.
    pub keywords: &'static str,
    /// The markdown shortcut that does the same while typing.
    pub shortcut: &'static str,
}

pub const SLASH_ITEMS: [SlashItem; 15] = [
    SlashItem {
        kind: SlashKind::Ask,
        title: "Ask Canvas",
        hint: "Ask the agent; the answer lands here",
        keywords: "ask ai agent question prompt",
        shortcut: "i",
    },
    SlashItem {
        kind: SlashKind::Summarise,
        title: "Summarise",
        hint: "Summarise the conversation above",
        keywords: "summarise summarize summary tldr",
        shortcut: "",
    },
    SlashItem {
        kind: SlashKind::Draft,
        title: "Draft replies",
        hint: "Draft replies to the conversations above",
        keywords: "draft reply replies respond answer",
        shortcut: "",
    },
    SlashItem {
        kind: SlashKind::Brief,
        title: "Regenerate briefing",
        hint: "Write the briefing again from your mail",
        keywords: "brief briefing regenerate refresh update",
        shortcut: "",
    },
    SlashItem {
        kind: SlashKind::Text,
        title: "Text",
        hint: "Plain paragraph",
        keywords: "text paragraph plain",
        shortcut: "",
    },
    SlashItem {
        kind: SlashKind::Heading(1),
        title: "Heading 1",
        hint: "Large section heading",
        keywords: "heading h1 title",
        shortcut: "#",
    },
    SlashItem {
        kind: SlashKind::Heading(2),
        title: "Heading 2",
        hint: "Medium section heading",
        keywords: "heading h2 subtitle",
        shortcut: "##",
    },
    SlashItem {
        kind: SlashKind::Heading(3),
        title: "Heading 3",
        hint: "Small section heading",
        keywords: "heading h3",
        shortcut: "###",
    },
    SlashItem {
        kind: SlashKind::Bullet,
        title: "Bulleted list",
        hint: "A simple list",
        keywords: "bullet list unordered ul",
        shortcut: "-",
    },
    SlashItem {
        kind: SlashKind::Numbered,
        title: "Numbered list",
        hint: "A list with numbers",
        keywords: "numbered list ordered ol",
        shortcut: "1.",
    },
    SlashItem {
        kind: SlashKind::Todo,
        title: "To-do",
        hint: "Track a task with a checkbox",
        keywords: "todo to-do task checkbox check",
        shortcut: "[]",
    },
    SlashItem {
        kind: SlashKind::Quote,
        title: "Quote",
        hint: "Set a passage apart",
        keywords: "quote blockquote citation",
        shortcut: ">",
    },
    SlashItem {
        kind: SlashKind::Code,
        title: "Code",
        hint: "Monospaced block",
        keywords: "code snippet monospace pre",
        shortcut: "```",
    },
    SlashItem {
        kind: SlashKind::Callout,
        title: "Callout",
        hint: "Highlighted note with an icon",
        keywords: "callout note info tip warning",
        shortcut: "!",
    },
    SlashItem {
        kind: SlashKind::Divider,
        title: "Divider",
        hint: "A quiet horizontal rule",
        keywords: "divider rule separator line hr",
        shortcut: "---",
    },
];

/// The thread picker entry is offered too, after the block kinds.
pub const THREAD_ITEM: SlashItem = SlashItem {
    kind: SlashKind::Thread,
    title: "Conversation…",
    hint: "Embed a live conversation",
    keywords: "thread conversation mail email embed message",
    shortcut: "",
};

/// Entries matching `query` (case-insensitive; every word must match the
/// title or the keywords), best first: title prefix matches lead.
pub fn filter_slash(query: &str) -> Vec<SlashItem> {
    let query = query.trim().to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    let mut items: Vec<(u8, usize, SlashItem)> = SLASH_ITEMS
        .iter()
        .copied()
        .chain(std::iter::once(THREAD_ITEM))
        .enumerate()
        .filter_map(|(order, item)| {
            let title = item.title.to_lowercase();
            let all = format!("{title} {}", item.keywords);
            if !words.iter().all(|w| all.contains(w)) {
                return None;
            }
            let rank = if words.is_empty() || title.starts_with(&query) {
                0
            } else if title.contains(&query) {
                1
            } else {
                2
            };
            Some((rank, order, item))
        })
        .collect();
    items.sort_by_key(|(rank, order, _)| (*rank, *order));
    items.into_iter().map(|(_, _, item)| item).collect()
}

/// The prompt an agent slash command asks with. `context` is the subject
/// of the conversation above, when there is one.
pub fn agent_prompt(kind: SlashKind, context: Option<&str>) -> String {
    match (kind, context) {
        (SlashKind::Summarise, Some(subject)) => {
            format!("Summarise the conversation “{subject}” here.")
        }
        (SlashKind::Summarise, None) => "Summarise the conversations above here.".to_owned(),
        (SlashKind::Draft, Some(subject)) => {
            format!("Draft a reply to “{subject}” and show it here.")
        }
        (SlashKind::Draft, None) => {
            "Draft replies to the conversations above and show them here.".to_owned()
        }
        (SlashKind::Brief, _) => "Regenerate today's briefing.".to_owned(),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Keeping the virtual list in step with the document
// ---------------------------------------------------------------------------

/// The smallest `(old range, new count)` splice that turns `old` into
/// `new` (one contiguous region: the common prefix and suffix of equal
/// blocks stay measured). `None` when nothing changed.
pub fn splice_for(old: &[BlockNode], new: &[BlockNode]) -> Option<(Range<usize>, usize)> {
    let same = |a: &BlockNode, b: &BlockNode| a.id == b.id && a.block == b.block;
    let prefix = old.iter().zip(new).take_while(|(a, b)| same(a, b)).count();
    if prefix == old.len() && prefix == new.len() {
        return None;
    }
    let max_suffix = old.len().min(new.len()) - prefix;
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(max_suffix)
        .take_while(|(a, b)| same(a, b))
        .count();
    Some((prefix..old.len() - suffix, new.len() - suffix - prefix))
}

// ---------------------------------------------------------------------------
// Mail references
// ---------------------------------------------------------------------------

/// The thread a reference points at, if its account is known here: the
/// engine-resolved id, else the account whose address matches.
pub fn thread_key(mail: &MailRef, accounts: &[Account]) -> Option<ThreadKey> {
    thread_key_in(mail, accounts.iter().map(|a| (a.id, a.email.as_str())))
}

/// [`thread_key`] over `(id, address)` pairs.
pub fn thread_key_in<'a>(
    mail: &MailRef,
    mut accounts: impl Iterator<Item = (rumomail_core::AccountId, &'a str)>,
) -> Option<ThreadKey> {
    let account = match mail.account_id {
        Some(id) => id,
        None => {
            accounts
                .find(|(_, email)| email.eq_ignore_ascii_case(mail.account.trim()))?
                .0
        }
    };
    Some(ThreadKey::new(account, mail.thread.clone()))
}

/// Every thread the document refers to (for the live refresh), without
/// duplicates, in document order, capped.
pub fn referenced_threads(doc: &CanvasDoc, accounts: &[Account], cap: usize) -> Vec<ThreadKey> {
    let mut out: Vec<ThreadKey> = Vec::new();
    for node in &doc.blocks {
        for mail in node.block.thread_refs() {
            if let Some(key) = thread_key(mail, accounts)
                && !out.contains(&key)
            {
                out.push(key);
                if out.len() >= cap {
                    return out;
                }
            }
        }
    }
    out
}

/// Initials-friendly display name for an address ("ada@example.com" →
/// "ada").
pub fn name_from_email(email: &str) -> String {
    let local = email.split('@').next().unwrap_or(email);
    let mut out = String::with_capacity(local.len());
    for (i, part) in local
        .split(['.', '_', '-'])
        .filter(|p| !p.is_empty())
        .enumerate()
    {
        if i > 0 {
            out.push(' ');
        }
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    if out.is_empty() {
        email.to_owned()
    } else {
        out
    }
}

/// "3 need you" from a count.
pub fn badge_text(count: usize) -> Option<String> {
    (count > 0).then(|| format!("{count} need you"))
}

/// A thread snippet as a card shows it. Snippets are cut at a fixed length
/// by the server (Gmail) or the store, often mid-word ("I've booked the
/// larg"): a long snippet that does not end a sentence loses the partial
/// word and gets an ellipsis.
pub fn card_snippet(snippet: &str) -> String {
    /// Shorter than this, the snippet is the whole message.
    const CUT_AT: usize = 80;
    let text = snippet.trim();
    let ended = text
        .chars()
        .last()
        .is_none_or(|c| matches!(c, '.' | '!' | '?' | '…' | ')' | '"' | '\'' | '”' | '’'));
    if ended || text.chars().count() < CUT_AT {
        return text.to_owned();
    }
    let kept = match text.rfind(char::is_whitespace) {
        Some(at) => text[..at].trim_end_matches(|c: char| c.is_whitespace() || c == ','),
        None => text,
    };
    format!("{kept}…")
}

#[cfg(test)]
mod tests {

    #[test]
    fn card_snippets_end_on_a_word() {
        use super::card_snippet;
        let cut = "Thanks for the draft, I left a few comments inline. I've booked the larger room for Thursday and the larg";
        assert_eq!(
            card_snippet(cut),
            "Thanks for the draft, I left a few comments inline. I've booked the larger room for Thursday and the…"
        );
        // Short snippets and finished sentences stay as they are.
        assert_eq!(card_snippet("See you at 3"), "See you at 3");
        let whole =
            "Thanks for the draft, I left a few comments inline and booked the larger room for us.";
        assert_eq!(card_snippet(whole), whole);
        assert_eq!(card_snippet(""), "");
    }

    #[test]
    fn the_week_strip_gives_way_in_narrow_windows() {
        // The pane, not the window: 1200 wide with the assistant open.
        assert_eq!(strip_days(1200.), 7);
        assert_eq!(strip_days(850.), 5);
        assert_eq!(strip_days(750.), 3);
        assert_eq!(strip_days(640.), 0);
    }

    #[test]
    fn the_header_date_drops_this_years_year() {
        let today = LocalDay {
            year: 2026,
            month: 12,
            day: 20,
        };
        assert_eq!(day_subtitle(today, today), "Sunday 20 December");
        let last_year = LocalDay {
            year: 2025,
            month: 12,
            day: 31,
        };
        assert_eq!(day_subtitle(last_year, today), "Wednesday 31 December 2025");
    }

    #[test]
    fn sender_stacks_cap_at_four_discs_with_a_plus_n() {
        assert_eq!(avatar_stack(0), (0, None));
        assert_eq!(avatar_stack(3), (3, None));
        assert_eq!(avatar_stack(4), (4, None));
        assert_eq!(avatar_stack(5), (3, Some(2)));
        assert_eq!(avatar_stack(6), (3, Some(3)));
        assert_eq!(avatar_stack(40), (3, Some(37)));
    }

    #[test]
    fn a_count_of_one_has_no_badge() {
        assert_eq!(count_badge(0), None);
        assert_eq!(count_badge(1), None);
        assert_eq!(count_badge(2).as_deref(), Some("2"));
        assert_eq!(count_badge(12).as_deref(), Some("12"));
    }

    #[test]
    fn timeline_labels_get_a_column_that_fits_them_in_two_lines() {
        // Clock times: the narrow column.
        assert_eq!(
            timeline_label_width(["9:30", "12:00", "18:00"]),
            TIMELINE_LABEL_MIN
        );
        // A long label widens it enough for two lines, its words whole.
        let long = timeline_label_width(["9:30", "Within 30 days of purchase", "22 Jan"]);
        assert!(
            long > TIMELINE_LABEL_MIN && long <= TIMELINE_LABEL_MAX,
            "{long}"
        );
        assert!(long >= "Within 30 days".len() as f32 * 6.8 / 1.05, "{long}");
        // Anything longer is capped (and clamped to two lines when drawn).
        assert_eq!(
            timeline_label_width(["Some time after the quarterly planning meeting wraps up"]),
            TIMELINE_LABEL_MAX
        );
    }

    use super::*;
    use rumomail_canvas::doc::{Author, DocKind, Origin, apply_ops};
    use rumomail_core::Timestamp;

    fn node(id: &str, block: Block) -> BlockNode {
        BlockNode {
            id: BlockId(id.into()),
            block,
            origin: Origin::User,
            updated_at: Timestamp::ZERO,
        }
    }

    fn para(text: &str) -> Block {
        Block::Paragraph {
            text: vec![Span::plain(text)],
        }
    }

    fn numbered(depth: u8) -> Block {
        Block::Numbered {
            depth,
            text: vec![Span::plain("n")],
        }
    }

    fn doc(blocks: Vec<BlockNode>) -> CanvasDoc {
        let mut d = CanvasDoc::new(DocId("page-x".into()), DocKind::Page, "x", Timestamp::ZERO);
        d.blocks = blocks;
        d
    }

    #[test]
    fn days_read_naturally() {
        let today = LocalDay::parse("2026-12-19").unwrap();
        assert_eq!(day_title(today, today), "Today");
        assert_eq!(
            day_title(LocalDay::parse("2026-12-18").unwrap(), today),
            "Yesterday"
        );
        assert_eq!(
            day_title(LocalDay::parse("2026-12-16").unwrap(), today),
            "Wednesday 16 December"
        );
        assert_eq!(
            day_title(LocalDay::parse("2025-12-16").unwrap(), today),
            "Tuesday 16 December 2025"
        );
        assert_eq!(day_chip(today), ("Sat".to_owned(), "19".to_owned()));
        assert!(is_weekend(today));
        let days = recent_days(today, 7);
        assert_eq!(days.len(), 7);
        assert_eq!(days.last(), Some(&today));
        assert_eq!(days[0], LocalDay::parse("2026-12-13").unwrap());
        assert_eq!(greeting(8), "Good morning");
        assert_eq!(greeting(23), "Good evening");
    }

    #[test]
    fn numbered_lists_count_per_run_and_depth() {
        let blocks = vec![
            node("a", numbered(0)),
            node("b", numbered(0)),
            node("c", numbered(1)),
            node("d", numbered(1)),
            node("e", numbered(0)),
            node("f", para("break")),
            node("g", numbered(0)),
        ];
        assert_eq!(
            list_numbers(&blocks),
            vec![Some(1), Some(2), Some(1), Some(2), Some(3), None, Some(1)]
        );
    }

    #[test]
    fn typing_shortcuts_convert_paragraphs() {
        let kind = |text: &str| match typing_shortcut(text) {
            Some(Shortcut::Convert { block, strip }) => Some((block.kind(), strip)),
            Some(Shortcut::Divider) => Some(("divider", 3)),
            None => None,
        };
        assert_eq!(kind("# "), Some(("heading", 2)));
        assert_eq!(kind("## Plans"), Some(("heading", 3)));
        assert_eq!(kind("- "), Some(("bullet", 2)));
        assert_eq!(kind("1. "), Some(("numbered", 3)));
        assert_eq!(kind("12) "), Some(("numbered", 4)));
        assert_eq!(kind("[] "), Some(("todo", 3)));
        assert_eq!(kind("[x] "), Some(("todo", 4)));
        assert_eq!(kind("> "), Some(("quote", 2)));
        assert_eq!(kind("! "), Some(("callout", 2)));
        assert_eq!(kind("```"), Some(("code", 3)));
        assert_eq!(kind("---"), Some(("divider", 3)));
        assert_eq!(kind("#hashtag"), None);
        assert_eq!(kind("-1 degrees"), None);
        assert_eq!(kind("2026. "), None, "four digits is a year, not a list");
        assert!(matches!(
            typing_shortcut("[x] "),
            Some(Shortcut::Convert { block, .. }) if matches!(*block, Block::Todo { checked: true, .. })
        ));
    }

    #[test]
    fn inline_markdown_is_conservative() {
        let spans = apply_inline_markdown(vec![Span::plain(
            "Send **the deck** to *Sam*, see `q3.pdf`, ~~old~~ ==now== [doc](https://example.com/d) 5 * 3 snake_case",
        )]);
        let find = |t: &str| spans.iter().find(|s| s.text == t).cloned().unwrap();
        assert!(find("the deck").marks.bold);
        assert!(find("Sam").marks.italic);
        assert!(find("q3.pdf").marks.code);
        assert!(find("old").marks.strike);
        assert!(find("now").marks.highlight);
        assert!(matches!(find("doc").link, Some(InlineLink::Url { .. })));
        let text = inline_text(&spans);
        assert!(text.ends_with(" 5 * 3 snake_case"), "{text}");
        // Unsafe links stay literal; marked spans are untouched.
        let unsafe_link = apply_inline_markdown(vec![Span::plain("[x](javascript:alert(1))")]);
        assert!(unsafe_link.iter().all(|s| s.link.is_none()));
        let bold = Span {
            text: "**keep**".into(),
            marks: Marks {
                bold: true,
                ..Marks::default()
            },
            link: None,
        };
        assert_eq!(apply_inline_markdown(vec![bold.clone()]), vec![bold]);
        // Round trip through the markdown writer.
        let again = apply_inline_markdown(vec![Span::plain(inline_markdown(&spans))]);
        assert_eq!(inline_text(&again), inline_text(&spans));
    }

    #[test]
    fn blocks_copy_as_markdown() {
        let md = blocks_markdown(&[
            Block::Heading {
                level: 2,
                text: vec![Span::plain("Today")],
            },
            numbered(0),
            numbered(0),
            Block::Todo {
                depth: 1,
                checked: true,
                text: vec![Span::plain("done")],
                due: None,
                thread: None,
            },
            Block::Divider,
        ]);
        assert_eq!(md, "## Today\n\n1. n\n\n2. n\n\n  - [x] done\n\n---");
        // And it parses back to the same kinds.
        let back = rumomail_canvas::markdown::to_blocks(&md);
        let kinds: Vec<&str> = back.iter().map(Block::kind).collect();
        assert_eq!(
            kinds,
            ["heading", "numbered", "numbered", "todo", "divider"]
        );
    }

    #[test]
    fn inverse_ops_undo_every_user_edit() {
        let original = doc(vec![
            node("a", para("a")),
            node("b", para("b")),
            node(
                "t",
                Block::Todo {
                    depth: 0,
                    checked: false,
                    text: vec![],
                    due: None,
                    thread: None,
                },
            ),
        ]);
        let batches = vec![
            vec![CanvasOp::Insert {
                position: Position::After {
                    id: BlockId("a".into()),
                },
                blocks: vec![(Some(BlockId("n".into())), para("new"))],
            }],
            vec![CanvasOp::Replace {
                id: BlockId("b".into()),
                block: Box::new(para("B")),
            }],
            vec![CanvasOp::Remove {
                id: BlockId("a".into()),
            }],
            vec![CanvasOp::Move {
                id: BlockId("t".into()),
                position: Position::Start,
            }],
            vec![CanvasOp::SetChecked {
                id: BlockId("t".into()),
                checked: true,
            }],
            // A compound batch (convert + insert after it).
            vec![
                CanvasOp::Replace {
                    id: BlockId("a".into()),
                    block: Box::new(Block::Divider),
                },
                CanvasOp::Insert {
                    position: Position::After {
                        id: BlockId("a".into()),
                    },
                    blocks: vec![(Some(BlockId("p".into())), para(""))],
                },
            ],
        ];
        for ops in batches {
            let mut edited = original.clone();
            apply_ops(&mut edited, &Author::User, &ops, Timestamp(1)).unwrap();
            let inverse = inverse_ops(&original, &ops).expect("invertible");
            apply_ops(&mut edited, &Author::User, &inverse, Timestamp(2)).unwrap();
            let ids = |d: &CanvasDoc| -> Vec<(BlockId, Block)> {
                d.blocks
                    .iter()
                    .map(|n| (n.id.clone(), n.block.clone()))
                    .collect()
            };
            assert_eq!(ids(&edited), ids(&original), "{ops:?}");
        }
        // Inserts without explicit ids cannot be named, so no undo.
        assert!(
            inverse_ops(
                &original,
                &[CanvasOp::Insert {
                    position: Position::End,
                    blocks: vec![(None, para("x"))]
                }]
            )
            .is_none()
        );
    }

    #[test]
    fn slash_menu_filters_and_ranks() {
        let all = filter_slash("");
        assert_eq!(all.len(), SLASH_ITEMS.len() + 1);
        assert_eq!(all[0].kind, SlashKind::Ask);
        let head = filter_slash("head");
        assert_eq!(head[0].kind, SlashKind::Heading(1));
        assert_eq!(head.len(), 3);
        assert_eq!(filter_slash("todo")[0].kind, SlashKind::Todo);
        assert_eq!(filter_slash("summarize")[0].kind, SlashKind::Summarise);
        assert_eq!(filter_slash("mail")[0].kind, SlashKind::Thread);
        assert!(filter_slash("zzz").is_empty());
        assert!(SlashKind::Draft.is_agent() && SlashKind::Draft.block().is_none());
        assert_eq!(SlashKind::Todo.block().unwrap().kind(), "todo");
        assert!(agent_prompt(SlashKind::Summarise, Some("Q3")).contains("Q3"));
    }

    #[test]
    fn splices_cover_only_what_changed() {
        let a = vec![
            node("a", para("a")),
            node("b", para("b")),
            node("c", para("c")),
        ];
        assert_eq!(splice_for(&a, &a), None);
        let mut inserted = a.clone();
        inserted.insert(1, node("x", para("x")));
        assert_eq!(splice_for(&a, &inserted), Some((1..1, 1)));
        let mut edited = a.clone();
        edited[2].block = para("C");
        assert_eq!(splice_for(&a, &edited), Some((2..3, 1)));
        assert_eq!(splice_for(&a, &a[..1]), Some((1..3, 0)));
        assert_eq!(splice_for(&[], &a), Some((0..0, 3)));
        // Repeated equal blocks: the splice still yields the right length.
        let same = vec![node("a", para("x")), node("a", para("x"))];
        let (range, count) = splice_for(&same, &same[..1]).unwrap();
        assert_eq!(same.len() - range.len() + count, 1);
    }

    #[test]
    fn mail_refs_resolve_by_id_or_address_and_names_read_well() {
        let accounts = || [(rumomail_core::AccountId(7), "ada@example.com")].into_iter();
        let by_address = MailRef {
            account: "ADA@example.com ".into(),
            account_id: None,
            thread: rumomail_core::ThreadId::new("t1"),
            message: None,
        };
        assert_eq!(
            thread_key_in(&by_address, accounts()),
            Some(ThreadKey::new(rumomail_core::AccountId(7), "t1"))
        );
        let unknown = MailRef {
            account: "nobody@example.com".into(),
            ..by_address.clone()
        };
        assert_eq!(thread_key_in(&unknown, accounts()), None);
        let resolved = MailRef {
            account_id: Some(rumomail_core::AccountId(9)),
            ..unknown
        };
        assert_eq!(
            thread_key_in(&resolved, accounts()),
            Some(ThreadKey::new(rumomail_core::AccountId(9), "t1"))
        );
        assert_eq!(name_from_email("sam.lee@example.com"), "Sam Lee");
        assert_eq!(badge_text(0), None);
        assert_eq!(badge_text(3).as_deref(), Some("3 need you"));
    }

    #[test]
    fn list_depth_shifts_are_clamped() {
        let bullet = Block::Bullet {
            depth: 0,
            text: vec![],
        };
        assert_eq!(depth(&shift_depth(&bullet, 1).unwrap()), 1);
        assert!(shift_depth(&bullet, -1).is_none());
        assert!(shift_depth(&para("x"), 1).is_none());
        let deep = Block::Bullet {
            depth: 4,
            text: vec![],
        };
        assert!(shift_depth(&deep, 1).is_none());
    }
}
