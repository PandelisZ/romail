//! Plain text -> blocks (R10, R3, R16, R17).
//!
//! Lines are classified in one pass: `>` quotes (split at blank quoted
//! lines, marked as reply history), lists, indented code, unified diffs,
//! column-aligned ASCII tables, rule lines, markdown-style headings, the
//! `-- ` signature, forwarded headers and Outlook's unquoted reply history.
//! Hard-wrapped prose is reflowed; URLs wrapped across lines are joined;
//! `Label ( URL )` conventions collapse into labelled links and `[n]`
//! footnote references link to their footnote. Every step is linear in the
//! input.

use super::text::{self, collapse_labelled_links, is_attribution, linkify};
use super::{MAX_QUOTE_DEPTH, clip};
use rumomail_core::{BlockAttrs, BodyBlock, RenderedBody, TextSpan};
use std::borrow::Cow;

/// Prose lines are wrapped at most this wide; wider lines are not reflowed.
const REFLOW_MAX_LINE: usize = 80;
/// The longest line of a reflowed paragraph is at least this wide (shorter
/// lines are deliberate breaks: addresses, poems, signatures).
const REFLOW_MIN_WIDTH: usize = 55;

/// Leading `>` markers of a line: `(depth, rest)`.
fn quote_depth(line: &str) -> (u8, &str) {
    let mut depth = 0u8;
    let mut rest = line;
    loop {
        let trimmed = rest.strip_prefix(' ').unwrap_or(rest);
        match trimmed.strip_prefix('>') {
            Some(after) if depth < MAX_QUOTE_DEPTH => {
                depth += 1;
                rest = after;
            }
            _ => break,
        }
    }
    if depth > 0 {
        rest = rest.strip_prefix(' ').unwrap_or(rest);
        (depth, rest)
    } else {
        (0, line)
    }
}

fn indent_of(line: &str) -> usize {
    let mut width = 0;
    for c in line.chars() {
        match c {
            ' ' => width += 1,
            '\t' => width += 4,
            _ => break,
        }
    }
    width
}

/// `/^[-=_*~#]{5,}$/` (one kind of character, surrounding space allowed).
fn is_rule_line(line: &str) -> bool {
    let t = line.trim();
    let mut chars = t.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, '-' | '=' | '_' | '*' | '~' | '#')
        && t.chars().count() >= 5
        && t.chars().all(|c| c == first)
}

/// A list line: `(indent, ordinal, text start)`.
fn list_marker(line: &str) -> Option<(usize, Option<u32>, usize)> {
    let indent = indent_of(line);
    let trimmed = line.trim_start();
    let offset = line.len() - trimmed.len();
    let mut chars = trimmed.char_indices();
    let (_, first) = chars.next()?;
    if matches!(first, '-' | '*' | '•' | '+' | '–' | '◦' | '▪') {
        let after = &trimmed[first.len_utf8()..];
        if after.starts_with(' ') && !after.trim().is_empty() && !is_rule_line(trimmed) {
            let skip = after.len() - after.trim_start().len();
            return Some((indent, None, offset + first.len_utf8() + skip));
        }
        return None;
    }
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    if (1..=3).contains(&digits) {
        let rest = &trimmed[digits..];
        if (rest.starts_with(". ") || rest.starts_with(") ")) && !rest[2..].trim().is_empty() {
            let number = trimmed[..digits].parse().ok();
            let skip = rest[1..].len() - rest[1..].trim_start().len();
            return Some((indent, number, offset + digits + 1 + skip));
        }
    }
    None
}

/// Start of a unified diff or a `git format-patch` diffstat.
fn starts_diff(line: &str, next: Option<&str>) -> bool {
    line.starts_with("diff --git ")
        || line.starts_with("Index: ")
        || (line.starts_with("--- a/") && next.is_some_and(|n| n.starts_with("+++ ")))
        || (line.starts_with("@@ ") && line[3..].contains(" @@"))
        || (line == "---"
            && next.is_some_and(|n| n.contains(" | ") && n.chars().any(|c| c.is_ascii_digit())))
}

fn is_diff_line(line: &str) -> bool {
    !line.is_empty()
        && line != "--"
        && line != "-- "
        && (line.starts_with([' ', '+', '-', '@', '\\'])
            || line.starts_with("diff ")
            || line.starts_with("index ")
            || line.starts_with("new file")
            || line.starts_with("deleted file")
            || line.starts_with("similarity ")
            || line.starts_with("rename ")
            || line.starts_with("Index: ")
            || line.starts_with("===="))
}

/// Character positions where a column starts after a gap of two or more
/// spaces (not a sentence's double space).
fn column_starts(line: &str) -> Vec<usize> {
    let chars: Vec<char> = line.chars().collect();
    let mut starts = Vec::new();
    let mut i = 0;
    let first_content = chars
        .iter()
        .position(|c| !c.is_whitespace())
        .unwrap_or(chars.len());
    i = i.max(first_content);
    while i < chars.len() {
        if chars[i] == ' ' && i + 1 < chars.len() && chars[i + 1] == ' ' {
            let gap_start = i;
            while i < chars.len() && chars[i] == ' ' {
                i += 1;
            }
            let after_sentence =
                gap_start > 0 && matches!(chars[gap_start - 1], '.' | '!' | '?' | ':');
            if i < chars.len() && !after_sentence {
                starts.push(i);
            }
        } else if chars[i] == '\t' {
            i += 1;
            if i < chars.len() {
                starts.push(i);
            }
        } else {
            i += 1;
        }
    }
    starts
}

fn is_tabular(line: &str) -> bool {
    line.matches('|').count() >= 2 || !column_starts(line).is_empty() || is_column_rule(line)
}

/// `--------   ------` under a table header.
fn is_column_rule(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3
        && t.chars()
            .all(|c| matches!(c, '-' | '=' | '+' | '|' | ' ' | ':'))
        && t.contains(['-', '='])
}

/// Whether `lines` (consecutive, unquoted) look like an ASCII table: two
/// or more lines with column gaps that line up.
fn is_table(lines: &[&str]) -> bool {
    if lines.len() < 2 {
        return false;
    }
    let with_columns: Vec<Vec<usize>> = lines
        .iter()
        .filter(|l| !is_column_rule(l))
        .map(|l| column_starts(l))
        .collect();
    let piped = lines.iter().filter(|l| l.matches('|').count() >= 2).count();
    if piped >= 2 {
        return true;
    }
    if with_columns.len() < 2 || with_columns.iter().any(Vec::is_empty) {
        return false;
    }
    // At least one column starts at the same place on every row (±1).
    with_columns[0].iter().any(|start| {
        with_columns[1..]
            .iter()
            .all(|row| row.iter().any(|s| s.abs_diff(*start) <= 1))
    })
}

/// Markdown `**bold**` inside plain spans (only balanced pairs on one span).
fn markdown_bold(spans: Vec<TextSpan>) -> Vec<TextSpan> {
    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        if span.link.is_some() || span.code || span.text.matches("**").count() < 2 {
            out.push(span);
            continue;
        }
        let pieces: Vec<&str> = span.text.split("**").collect();
        if pieces.len().is_multiple_of(2) {
            out.push(span);
            continue;
        }
        for (index, piece) in pieces.into_iter().enumerate() {
            if piece.is_empty() {
                continue;
            }
            out.push(TextSpan {
                text: piece.to_owned(),
                bold: span.bold || index % 2 == 1,
                ..span.clone()
            });
        }
    }
    out
}

/// Whether hard-wrapped `lines` are prose that should flow.
fn should_reflow(lines: &[&str]) -> bool {
    if lines.len() < 2 {
        return false;
    }
    let lengths: Vec<usize> = lines.iter().map(|l| l.trim_end().chars().count()).collect();
    let max = lengths.iter().copied().max().unwrap_or(0);
    if !(REFLOW_MIN_WIDTH..=REFLOW_MAX_LINE).contains(&max) {
        return false;
    }
    lines.iter().all(|l| !l.ends_with("  "))
        && lengths[..lengths.len() - 1]
            .iter()
            .all(|len| *len * 10 >= max * 6)
}

fn join_lines(lines: &[&str]) -> String {
    if should_reflow(lines) {
        lines.iter().map(|l| l.trim()).collect::<Vec<_>>().join(" ")
    } else {
        lines
            .iter()
            .map(|l| l.trim_end())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn text_spans(text: &str) -> Vec<TextSpan> {
    markdown_bold(collapse_labelled_links(linkify(text)))
}

/// **(R17)** Join a URL that the sender's client hard-wrapped: the line
/// ends inside a URL and the next line continues it without spaces.
fn join_wrapped_urls(lines: Vec<&str>) -> Vec<Cow<'_, str>> {
    let mut out: Vec<Cow<'_, str>> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let mut current: Cow<'_, str> = Cow::Borrowed(lines[i]);
        while i + 1 < lines.len() {
            let line = current.trim_end();
            let last = line.rsplit(char::is_whitespace).next().unwrap_or("");
            let last = last.trim_start_matches(['<', '(']);
            let lower = last.to_ascii_lowercase();
            let in_url = (lower.starts_with("http://") || lower.starts_with("https://"))
                && last.ends_with(['+', '-', '/', '=', '&', '?', '_', '%', '.', '#', '~'])
                && line.chars().count() >= 60;
            let next = lines[i + 1].trim();
            let continues = !next.is_empty()
                && !next.contains(char::is_whitespace)
                && !next.to_ascii_lowercase().starts_with("http")
                && next
                    .starts_with(|c: char| c.is_ascii_alphanumeric() || "/%&=?+_.~#-".contains(c))
                && quote_depth(lines[i + 1]).0 == quote_depth(&current).0;
            if !(in_url && continues) {
                break;
            }
            let mut joined = line.to_owned();
            joined.push_str(next);
            current = Cow::Owned(joined);
            i += 1;
        }
        out.push(current);
        i += 1;
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    Signature,
    /// Outlook's unquoted history: everything to the end.
    History,
}

struct Out {
    blocks: Vec<BodyBlock>,
}

impl Out {
    fn push(&mut self, block: BodyBlock, mode: Mode) {
        let attrs = BlockAttrs {
            signature: mode == Mode::Signature,
            muted: mode == Mode::Signature,
            history: mode == Mode::History,
            ..Default::default()
        };
        self.blocks.push(block.styled(attrs));
    }

    fn paragraph(&mut self, lines: &mut Vec<&str>, mode: Mode) {
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        if lines.is_empty() {
            return;
        }
        let text = join_lines(lines);
        lines.clear();
        let spans = text_spans(&text);
        if spans.is_empty() {
            return;
        }
        let rtl = super::html::starts_rtl(&text);
        let mut attrs = BlockAttrs {
            signature: mode == Mode::Signature,
            muted: mode == Mode::Signature,
            history: mode == Mode::History,
            ..Default::default()
        };
        attrs.rtl = rtl;
        self.blocks
            .push(BodyBlock::Paragraph { spans }.styled(attrs));
    }

    /// Mark the last block as reply history (an attribution line above a
    /// quote).
    fn mark_last_history(&mut self) {
        if let Some(last) = self.blocks.pop() {
            let (mut attrs, _) = last.parts();
            attrs.history = true;
            attrs.signature = false;
            attrs.muted = false;
            let inner = match last {
                BodyBlock::Styled { inner, .. } => *inner,
                other => other,
            };
            self.blocks.push(inner.styled(attrs));
        }
    }
}

/// An Outlook reply header starting at `lines[i]`: `From:` followed within
/// a few lines by `Sent:` and `Subject:`.
fn is_outlook_header(lines: &[Cow<'_, str>], i: usize) -> bool {
    let first = lines[i].trim_start();
    if !first.starts_with("From:") {
        return false;
    }
    let window = &lines[i + 1..lines.len().min(i + 6)];
    window.iter().any(|l| l.trim_start().starts_with("Sent:"))
        && window
            .iter()
            .any(|l| l.trim_start().starts_with("Subject:"))
}

/// Plain text to blocks.
pub fn plain_to_blocks(text: &str) -> RenderedBody {
    let text = clip(text).replace("\r\n", "\n").replace('\r', "\n");
    let lines = join_wrapped_urls(text.split('\n').collect());
    let mut out = Out { blocks: Vec::new() };
    let mut mode = Mode::Normal;
    let mut paragraph: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line: &str = &lines[i];
        let next: Option<&str> = lines.get(i + 1).map(|l| l.as_ref());
        let (depth, rest) = quote_depth(line);

        // ---- quoted text: one block per depth run, split at blank lines.
        if depth > 0 {
            out.paragraph(&mut paragraph, mode);
            if mode == Mode::Signature {
                mode = Mode::Normal;
            }
            if out.blocks.last().is_some_and(|b| {
                matches!(b.parts().1, BodyBlock::Paragraph { .. })
                    && is_attribution(&b.plain_text())
            }) {
                out.mark_last_history();
            }
            let mut quoted: Vec<&str> = Vec::new();
            let flush_quote = |quoted: &mut Vec<&str>, out: &mut Out| {
                while quoted.last().is_some_and(|l| l.trim().is_empty()) {
                    quoted.pop();
                }
                if quoted.is_empty() {
                    return;
                }
                let text = join_lines(quoted);
                quoted.clear();
                let spans = collapse_labelled_links(linkify(&text));
                out.blocks
                    .push(BodyBlock::Quote { depth, spans }.styled(BlockAttrs {
                        history: true,
                        rtl: super::html::starts_rtl(&text),
                        ..Default::default()
                    }));
            };
            while i < lines.len() {
                let (d, r) = quote_depth(&lines[i]);
                if d != depth {
                    break;
                }
                if r.trim().is_empty() {
                    flush_quote(&mut quoted, &mut out);
                } else {
                    quoted.push(r);
                }
                i += 1;
            }
            flush_quote(&mut quoted, &mut out);
            let _ = rest;
            continue;
        }

        let trimmed = line.trim_end();

        // ---- blank line: ends a paragraph.
        if trimmed.trim().is_empty() {
            out.paragraph(&mut paragraph, mode);
            i += 1;
            continue;
        }

        // ---- the signature separator.
        if trimmed == "--" || line == "-- " {
            out.paragraph(&mut paragraph, mode);
            if mode != Mode::History {
                mode = Mode::Signature;
            }
            i += 1;
            continue;
        }

        // ---- a forwarded message header.
        if text::is_forward_marker(trimmed) {
            let rest: Vec<&str> = lines[i..lines.len().min(i + 16)]
                .iter()
                .map(|l| l.as_ref())
                .collect();
            if let Some((header, used)) = text::parse_forwarded(&rest) {
                out.paragraph(&mut paragraph, mode);
                if mode == Mode::Signature {
                    mode = Mode::Normal;
                }
                out.push(BodyBlock::Forwarded(Box::new(header)), mode);
                i += used;
                continue;
            }
        }

        // ---- Outlook's unquoted history (R16).
        if mode != Mode::History
            && (trimmed
                .trim()
                .to_lowercase()
                .starts_with("-----original message")
                || (paragraph.is_empty() && is_outlook_header(&lines, i)))
        {
            out.paragraph(&mut paragraph, mode);
            mode = Mode::History;
        }

        // An attribution line ends a signature.
        if mode == Mode::Signature && is_attribution(trimmed) {
            out.paragraph(&mut paragraph, mode);
            mode = Mode::Normal;
        }

        // ---- diffs and diffstats: monospace.
        if starts_diff(trimmed, next.map(str::trim_end)) {
            out.paragraph(&mut paragraph, mode);
            let start = i;
            i += 1;
            while i < lines.len()
                && (is_diff_line(lines[i].trim_end()) || lines[i].trim_end().starts_with(' '))
            {
                i += 1;
            }
            let text = lines[start..i]
                .iter()
                .map(|l| l.trim_end())
                .collect::<Vec<_>>()
                .join("\n");
            out.push(BodyBlock::Preformatted { text }, mode);
            continue;
        }

        // ---- a setext heading framed by rules, or a markdown heading.
        if paragraph.is_empty() && is_rule_line(trimmed) {
            let title = next
                .map(str::trim)
                .filter(|t| !t.is_empty() && !is_rule_line(t));
            let closing = lines.get(i + 2).is_some_and(|l| is_rule_line(l));
            if let (Some(title), true) = (title, closing) {
                out.push(
                    BodyBlock::Heading {
                        level: 1,
                        spans: text_spans(title),
                    },
                    mode,
                );
                i += 3;
                continue;
            }
            out.push(BodyBlock::Rule, mode);
            i += 1;
            continue;
        }
        if paragraph.len() == 1
            && is_rule_line(trimmed)
            && !trimmed.starts_with(['*', '#', '_', '~'])
        {
            let level = if trimmed.starts_with('=') { 1 } else { 2 };
            let title = paragraph.pop().unwrap_or_default().trim().to_owned();
            out.push(
                BodyBlock::Heading {
                    level,
                    spans: text_spans(&title),
                },
                mode,
            );
            i += 1;
            continue;
        }
        if is_rule_line(trimmed) {
            out.paragraph(&mut paragraph, mode);
            out.push(BodyBlock::Rule, mode);
            i += 1;
            continue;
        }
        if paragraph.is_empty()
            && let Some(hashes) = trimmed
                .strip_prefix('#')
                .map(|_| trimmed.chars().take_while(|c| *c == '#').count())
            && (1..=4).contains(&hashes)
            && trimmed[hashes..].starts_with(' ')
            && !trimmed[hashes..].trim().is_empty()
        {
            out.push(
                BodyBlock::Heading {
                    level: (hashes as u8 + 1).min(4),
                    spans: text_spans(trimmed[hashes..].trim()),
                },
                mode,
            );
            i += 1;
            continue;
        }

        // ---- indented code (after a blank line or a line ending in ':').
        let after_colon = paragraph
            .last()
            .is_some_and(|l| l.trim_end().ends_with(':'));
        if (paragraph.is_empty() || after_colon)
            && indent_of(line) >= 4
            && list_marker(line).is_none()
        {
            let start = i;
            let mut end = i;
            let mut j = i;
            while j < lines.len() {
                let l: &str = &lines[j];
                if l.trim().is_empty() {
                    j += 1;
                    continue;
                }
                if indent_of(l) >= 4 && quote_depth(l).0 == 0 {
                    end = j + 1;
                    j += 1;
                } else {
                    break;
                }
            }
            let block: Vec<&str> = lines[start..end].iter().map(|l| l.as_ref()).collect();
            let content_lines = block.iter().filter(|l| !l.trim().is_empty()).count();
            if content_lines >= 2 || after_colon {
                out.paragraph(&mut paragraph, mode);
                let common = block
                    .iter()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| indent_of(l))
                    .min()
                    .unwrap_or(0);
                let text = block
                    .iter()
                    .map(|l| {
                        let l = l.replace('\t', "    ");
                        let cut = l.char_indices().nth(common).map_or(l.len(), |(b, _)| b);
                        let cut = if l[..cut].trim().is_empty() { cut } else { 0 };
                        l[cut..].trim_end().to_owned()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                out.push(BodyBlock::Preformatted { text }, mode);
                i = end;
                continue;
            }
        }

        // ---- ASCII tables: monospace.
        if paragraph.is_empty() && is_tabular(trimmed) && list_marker(line).is_none() {
            let mut j = i;
            while j < lines.len()
                && !lines[j].trim().is_empty()
                && quote_depth(&lines[j]).0 == 0
                && is_tabular(lines[j].trim_end())
            {
                j += 1;
            }
            let block: Vec<&str> = lines[i..j].iter().map(|l| l.trim_end()).collect();
            if is_table(&block) {
                let common = block.iter().map(|l| indent_of(l)).min().unwrap_or(0);
                let text = block
                    .iter()
                    .map(|l| l.get(common..).unwrap_or(l))
                    .collect::<Vec<_>>()
                    .join("\n");
                out.push(BodyBlock::Preformatted { text }, mode);
                i = j;
                continue;
            }
        }

        // ---- list items, with their continuation lines.
        if let Some((indent, ordinal, start)) = list_marker(line) {
            out.paragraph(&mut paragraph, mode);
            let mut item: Vec<&str> = vec![&line[start..]];
            let mut j = i + 1;
            while j < lines.len() {
                let l: &str = &lines[j];
                if l.trim().is_empty()
                    || list_marker(l).is_some()
                    || quote_depth(l).0 > 0
                    || is_rule_line(l)
                {
                    break;
                }
                if l.trim_end() == "--" || l == "-- " {
                    break;
                }
                item.push(l.trim());
                j += 1;
            }
            // A list item's continuation lines are its own wrapped text.
            let text = item.join(" ");
            let depth = (indent / 2 + 1).clamp(1, 4) as u8;
            let spans = text_spans(&text);
            out.push(
                BodyBlock::ListItem {
                    depth,
                    ordinal,
                    spans,
                },
                mode,
            );
            i = j;
            continue;
        }

        paragraph.push(line);
        i += 1;
    }
    out.paragraph(&mut paragraph, mode);
    let mut blocks = out.blocks;
    link_footnotes(&mut blocks);
    RenderedBody {
        blocks,
        blocked_remote_images: 0,
    }
}

/// `[n]` references link to their footnote (`[n] https://…` lines).
fn link_footnotes(blocks: &mut [BodyBlock]) {
    let mut notes: Vec<(String, String)> = Vec::new();
    for block in blocks.iter() {
        let Some(spans) = block.spans() else {
            continue;
        };
        for pair in spans.windows(2) {
            let label = pair[0].text.trim_end();
            let marker = label.rsplit('\n').next().unwrap_or(label).trim();
            if pair[0].link.is_none()
                && marker.starts_with('[')
                && marker.ends_with(']')
                && marker[1..marker.len() - 1]
                    .chars()
                    .all(|c| c.is_ascii_digit())
                && marker.len() <= 6
                && let Some(link) = &pair[1].link
                && !notes.iter().any(|(m, _)| m == marker)
            {
                notes.push((marker.to_owned(), link.clone()));
            }
        }
        if notes.len() > 200 {
            break;
        }
    }
    if notes.is_empty() {
        return;
    }
    for block in blocks.iter_mut() {
        let spans = match block {
            BodyBlock::Styled { inner, .. } => match inner.as_mut() {
                BodyBlock::Paragraph { spans }
                | BodyBlock::ListItem { spans, .. }
                | BodyBlock::Heading { spans, .. } => spans,
                _ => continue,
            },
            BodyBlock::Paragraph { spans }
            | BodyBlock::ListItem { spans, .. }
            | BodyBlock::Heading { spans, .. } => spans,
            _ => continue,
        };
        let mut rebuilt: Vec<TextSpan> = Vec::with_capacity(spans.len());
        for (index, span) in spans.iter().enumerate() {
            // The footnote line itself ("[1] https://…") keeps its marker.
            let is_note_line = spans.get(index + 1).is_some_and(|n| n.link.is_some())
                && span.text.trim_end().ends_with(']');
            if span.link.is_some() || is_note_line || !span.text.contains('[') {
                rebuilt.push(span.clone());
                continue;
            }
            let mut rest = span.text.as_str();
            while let Some((marker, url)) = notes
                .iter()
                .filter_map(|(m, u)| rest.find(m.as_str()).map(|at| (at, m, u)))
                .min_by_key(|(at, _, _)| *at)
                .map(|(at, m, u)| {
                    let before = &rest[..at];
                    if !before.is_empty() {
                        rebuilt.push(TextSpan {
                            text: before.to_owned(),
                            ..span.clone()
                        });
                    }
                    rest = &rest[at + m.len()..];
                    (m.clone(), u.clone())
                })
            {
                rebuilt.push(TextSpan {
                    text: marker,
                    link: Some(url),
                    ..span.clone()
                });
            }
            if !rest.is_empty() {
                rebuilt.push(TextSpan {
                    text: rest.to_owned(),
                    ..span.clone()
                });
            }
        }
        *spans = rebuilt;
    }
}
