//! The formatting model behind a rich [`super::TextInput`]. No GPUI here, so
//! all of it is unit-tested directly.
//!
//! The editor keeps one flat `String` (hard lines separated by `\n`), exactly
//! as a plain input does, plus two parallel structures:
//!
//! * [`StyleRuns`]: run-length character formatting (bold, italic,
//!   underline, strikethrough, inline code, link target) over the bytes of
//!   the text;
//! * one [`LineKind`] per hard line (paragraph, bulleted or numbered list
//!   item with a depth, quote).
//!
//! [`to_document`] and [`from_document`] convert between that and the
//! `rumomail_core::RichText` contract. The mapping is chosen so that
//!
//! * a document without formatting has `RichText::to_plain()` equal to the
//!   editor's text, byte for byte (plain drafts behave exactly as before);
//! * editor → document → editor and document → editor → document are
//!   identities for everything the editor can produce.
//!
//! Consecutive paragraph lines form one run; inside a run a blank line
//! separates paragraphs (the rule of `RichText::from_plain`). Every list or
//! quote line is one block.

use rumomail_core::richtext::{BlockStyle, InlineStyle, MAX_DEPTH, RichText};
use rumomail_core::{BodyBlock, TextSpan};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use std::sync::Arc;

/// Character formatting of one run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Style {
    bits: u8,
    pub link: Option<Arc<str>>,
}

impl Style {
    fn bit(style: InlineStyle) -> u8 {
        match style {
            InlineStyle::Bold => 1,
            InlineStyle::Italic => 2,
            InlineStyle::Underline => 4,
            InlineStyle::Strikethrough => 8,
            InlineStyle::Code => 16,
        }
    }

    pub fn has(&self, style: InlineStyle) -> bool {
        self.bits & Self::bit(style) != 0
    }

    pub fn set(&mut self, style: InlineStyle, on: bool) {
        if on {
            self.bits |= Self::bit(style);
        } else {
            self.bits &= !Self::bit(style);
        }
    }

    pub fn with(mut self, style: InlineStyle) -> Self {
        self.set(style, true);
        self
    }

    pub fn is_plain(&self) -> bool {
        self.bits == 0 && self.link.is_none()
    }

    fn of_span(span: &TextSpan) -> Self {
        let mut style = Style {
            bits: 0,
            link: span.link.as_deref().map(Arc::from),
        };
        for inline in InlineStyle::ALL {
            style.set(inline, inline.is_set(span));
        }
        style
    }

    fn span(&self, text: &str) -> TextSpan {
        let mut span = TextSpan::plain(text);
        for inline in InlineStyle::ALL {
            inline.set(&mut span, self.has(inline));
        }
        span.link = self.link.as_deref().map(str::to_owned);
        span
    }
}

/// Run-length formatting over the bytes of a text. The lengths always add up
/// to the text's length; runs are never empty and neighbours always differ.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyleRuns {
    runs: Vec<(usize, Style)>,
}

impl StyleRuns {
    /// `len` bytes without formatting.
    pub fn plain(len: usize) -> Self {
        let mut runs = Self::default();
        runs.push(len, &Style::default());
        runs
    }

    pub fn len(&self) -> usize {
        self.runs.iter().map(|(len, _)| len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// No formatting anywhere.
    pub fn is_plain(&self) -> bool {
        self.runs.iter().all(|(_, style)| style.is_plain())
    }

    fn push(&mut self, len: usize, style: &Style) {
        if len == 0 {
            return;
        }
        match self.runs.last_mut() {
            Some((last_len, last)) if last == style => *last_len += len,
            _ => self.runs.push((len, style.clone())),
        }
    }

    /// The runs overlapping `range`, clipped to it, with absolute offsets.
    pub fn slices(&self, range: Range<usize>) -> Vec<(Range<usize>, Style)> {
        let mut out = Vec::new();
        let mut start = 0;
        for (len, style) in &self.runs {
            let end = start + len;
            let from = start.max(range.start);
            let to = end.min(range.end);
            if from < to {
                out.push((from..to, style.clone()));
            }
            if end >= range.end {
                break;
            }
            start = end;
        }
        out
    }

    /// The formatting of the byte at `offset` (none past the end).
    pub fn at(&self, offset: usize) -> Style {
        self.slices(offset..offset + 1)
            .pop()
            .map(|(_, style)| style)
            .unwrap_or_default()
    }

    /// Replace `range` with `new_len` bytes of `style`.
    pub fn splice(&mut self, range: Range<usize>, new_len: usize, style: &Style) {
        let total = self.len();
        let range = range.start.min(total)..range.end.min(total);
        let mut next = StyleRuns::default();
        for (slice, style) in self.slices(0..range.start) {
            next.push(slice.len(), &style);
        }
        next.push(new_len, style);
        for (slice, style) in self.slices(range.end..total) {
            next.push(slice.len(), &style);
        }
        *self = next;
    }

    /// Replace `range` with the runs of `other`.
    pub fn splice_runs(&mut self, range: Range<usize>, other: &StyleRuns) {
        let total = self.len();
        let range = range.start.min(total)..range.end.min(total);
        let mut next = StyleRuns::default();
        for (slice, style) in self.slices(0..range.start) {
            next.push(slice.len(), &style);
        }
        for (len, style) in &other.runs {
            next.push(*len, style);
        }
        for (slice, style) in self.slices(range.end..total) {
            next.push(slice.len(), &style);
        }
        *self = next;
    }

    /// Change the formatting of every byte in `range`.
    pub fn update(&mut self, range: Range<usize>, change: impl Fn(&mut Style)) {
        let total = self.len();
        let mut next = StyleRuns::default();
        for (slice, style) in self.slices(0..range.start) {
            next.push(slice.len(), &style);
        }
        for (slice, mut style) in self.slices(range.clone()) {
            change(&mut style);
            next.push(slice.len(), &style);
        }
        for (slice, style) in self.slices(range.end..total) {
            next.push(slice.len(), &style);
        }
        *self = next;
    }

    /// Whether every byte of `range` that `counts` has `style`.
    pub fn all(
        &self,
        range: Range<usize>,
        style: InlineStyle,
        counts: impl Fn(usize) -> bool,
    ) -> bool {
        let mut any = false;
        for (slice, run) in self.slices(range) {
            for offset in slice {
                if counts(offset) {
                    if !run.has(style) {
                        return false;
                    }
                    any = true;
                }
            }
        }
        any
    }

    /// The extent of the link around `offset` (the caret counts as inside
    /// when it touches the link on either side).
    pub fn link_around(&self, offset: usize) -> Option<(Range<usize>, Arc<str>)> {
        let mut start = 0;
        let mut found: Option<(Range<usize>, Arc<str>)> = None;
        for (len, style) in &self.runs {
            let end = start + len;
            if let Some(link) = &style.link {
                match &mut found {
                    // Runs of one link that differ only in bold etc.
                    Some((range, target)) if range.end == start && target == link => {
                        range.end = end;
                    }
                    _ => {
                        if found
                            .as_ref()
                            .is_some_and(|(range, _)| range.start <= offset && offset <= range.end)
                        {
                            return found;
                        }
                        found = Some((start..end, link.clone()));
                    }
                }
            }
            start = end;
        }
        found.filter(|(range, _)| range.start <= offset && offset <= range.end)
    }
}

/// What kind of block a hard line is. Depths are `1..=MAX_DEPTH`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineKind {
    #[default]
    Paragraph,
    Bullet(u8),
    Numbered(u8),
    Quote,
}

impl LineKind {
    pub fn block_style(self) -> BlockStyle {
        match self {
            LineKind::Paragraph => BlockStyle::Paragraph,
            LineKind::Bullet(_) => BlockStyle::BulletList,
            LineKind::Numbered(_) => BlockStyle::NumberedList,
            LineKind::Quote => BlockStyle::Quote,
        }
    }

    pub fn is_list(self) -> bool {
        matches!(self, LineKind::Bullet(_) | LineKind::Numbered(_))
    }

    /// List nesting (0 for everything else).
    pub fn depth(self) -> u8 {
        match self {
            LineKind::Bullet(depth) | LineKind::Numbered(depth) => depth,
            _ => 0,
        }
    }

    /// The same kind one level deeper (`delta` = 1) or shallower (-1).
    /// `None` when that is not possible.
    pub fn shifted(self, delta: i8) -> Option<LineKind> {
        let depth = i16::from(self.depth()) + i16::from(delta);
        if !(1..=i16::from(MAX_DEPTH)).contains(&depth) {
            return None;
        }
        match self {
            LineKind::Bullet(_) => Some(LineKind::Bullet(depth as u8)),
            LineKind::Numbered(_) => Some(LineKind::Numbered(depth as u8)),
            _ => None,
        }
    }

    /// This line turned into `style`, keeping the depth of a list item.
    pub fn with_style(self, style: BlockStyle) -> LineKind {
        let depth = self.depth().max(1);
        match style {
            BlockStyle::Paragraph => LineKind::Paragraph,
            BlockStyle::BulletList => LineKind::Bullet(depth),
            BlockStyle::NumberedList => LineKind::Numbered(depth),
            BlockStyle::Quote => LineKind::Quote,
        }
    }
}

/// The number shown before each numbered line (`None` for other lines).
/// Counting restarts after anything that is not part of the same list.
pub fn ordinals(lines: &[LineKind]) -> Vec<Option<u32>> {
    let mut counters = [0u32; MAX_DEPTH as usize + 2];
    lines
        .iter()
        .map(|kind| match *kind {
            LineKind::Numbered(depth) => {
                let depth = usize::from(depth.clamp(1, MAX_DEPTH));
                counters[depth] += 1;
                counters[depth + 1..].fill(0);
                Some(counters[depth])
            }
            LineKind::Bullet(depth) => {
                let depth = usize::from(depth.clamp(1, MAX_DEPTH));
                counters[depth..].fill(0);
                None
            }
            LineKind::Paragraph | LineKind::Quote => {
                counters.fill(0);
                None
            }
        })
        .collect()
}

/// The byte range of every hard line of `text` (without its `\n`).
pub fn line_ranges(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0;
    for (ix, _) in text.match_indices('\n') {
        out.push(start..ix);
        start = ix + 1;
    }
    out.push(start..text.len());
    out
}

/// A text with its formatting: what the editor holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Content {
    pub text: String,
    pub styles: StyleRuns,
    pub lines: Vec<LineKind>,
}

impl Content {
    pub fn plain(text: &str) -> Self {
        Content {
            styles: StyleRuns::plain(text.len()),
            lines: vec![LineKind::Paragraph; text.matches('\n').count() + 1],
            text: text.to_owned(),
        }
    }

    fn push(&mut self, text: &str, style: &Style, kind: LineKind) {
        self.lines
            .extend(std::iter::repeat_n(kind, text.matches('\n').count()));
        self.styles.push(text.len(), style);
        self.text.push_str(text);
    }

    /// The part of this content inside `range`. A line that is only partly
    /// covered keeps its kind.
    pub fn slice(&self, range: Range<usize>) -> Content {
        let first = self.text[..range.start].matches('\n').count();
        let count = self.text[range.clone()].matches('\n').count() + 1;
        let mut styles = StyleRuns::default();
        for (slice, style) in self.styles.slices(range.clone()) {
            styles.push(slice.len(), &style);
        }
        Content {
            text: self.text[range].to_owned(),
            styles,
            lines: self.lines[first..first + count].to_vec(),
        }
    }
}

/// The spans of `range`. A run that holds nothing but line breaks carries no
/// formatting (a break has none to show), so formatting that only a break
/// still has never makes a document "formatted".
fn spans(text: &str, styles: &StyleRuns, range: Range<usize>) -> Vec<TextSpan> {
    let mut normal = StyleRuns::default();
    for (slice, style) in styles.slices(range.clone()) {
        if text[slice.clone()].bytes().all(|byte| byte == b'\n') {
            normal.push(slice.len(), &Style::default());
        } else {
            normal.push(slice.len(), &style);
        }
    }
    normal
        .slices(0..range.len())
        .into_iter()
        .map(|(slice, style)| style.span(&text[range.start + slice.start..range.start + slice.end]))
        .collect()
}

/// The document for an editor state. `lines` has one entry per hard line.
pub fn to_document(text: &str, styles: &StyleRuns, lines: &[LineKind]) -> RichText {
    let ranges = line_ranges(text);
    let numbers = ordinals(lines);
    let kind_of = |ix: usize| lines.get(ix).copied().unwrap_or_default();
    let mut blocks = Vec::new();
    let mut ix = 0;
    while ix < ranges.len() {
        match kind_of(ix) {
            LineKind::Paragraph => {
                let first = ix;
                while ix + 1 < ranges.len() && kind_of(ix + 1) == LineKind::Paragraph {
                    ix += 1;
                }
                let run = ranges[first].start..ranges[ix].end;
                // The rule of `RichText::from_plain`: a blank line separates
                // paragraphs, single breaks stay inside one.
                let mut start = run.start;
                for piece in text[run].split("\n\n") {
                    let end = start + piece.len();
                    blocks.push(BodyBlock::Paragraph {
                        spans: spans(text, styles, start..end),
                    });
                    start = end + 2;
                }
            }
            LineKind::Bullet(depth) => blocks.push(BodyBlock::ListItem {
                depth,
                ordinal: None,
                spans: spans(text, styles, ranges[ix].clone()),
            }),
            LineKind::Numbered(depth) => blocks.push(BodyBlock::ListItem {
                depth,
                ordinal: numbers[ix].or(Some(1)),
                spans: spans(text, styles, ranges[ix].clone()),
            }),
            LineKind::Quote => blocks.push(BodyBlock::Quote {
                depth: 1,
                spans: spans(text, styles, ranges[ix].clone()),
            }),
        }
        ix += 1;
    }
    RichText { blocks }
}

/// The editor state for a document. Blocks the editor cannot produce are
/// kept as readable text: a heading becomes a bold paragraph, preformatted
/// text becomes code, a rule becomes `---`.
pub fn from_document(document: &RichText) -> Content {
    let mut out = Content {
        lines: vec![LineKind::Paragraph],
        ..Content::default()
    };
    let plain = Style::default();
    let mut first = true;
    let mut after_paragraph = false;
    for block in &document.blocks {
        if matches!(
            block,
            BodyBlock::ImagePlaceholder { .. } | BodyBlock::Image(_)
        ) {
            continue;
        }
        let kind = match block {
            BodyBlock::ListItem {
                depth,
                ordinal: None,
                ..
            } => LineKind::Bullet((*depth).clamp(1, MAX_DEPTH)),
            BodyBlock::ListItem { depth, .. } => LineKind::Numbered((*depth).clamp(1, MAX_DEPTH)),
            BodyBlock::Quote { .. } => LineKind::Quote,
            _ => LineKind::Paragraph,
        };
        let is_paragraph = kind == LineKind::Paragraph;
        if first {
            out.lines[0] = kind;
        } else {
            if is_paragraph && after_paragraph {
                // The blank line that separates two paragraphs.
                out.push("\n", &plain, LineKind::Paragraph);
            }
            out.push("\n", &plain, kind);
        }
        first = false;
        after_paragraph = is_paragraph;
        match block {
            BodyBlock::Paragraph { spans } => {
                for span in spans {
                    out.push(&span.text, &Style::of_span(span), kind);
                }
            }
            BodyBlock::Heading { spans, .. } => {
                for span in spans {
                    let style = Style::of_span(span).with(InlineStyle::Bold);
                    out.push(&span.text, &style, kind);
                }
            }
            BodyBlock::Quote { depth, spans } => {
                // Deeper levels stay visible as text.
                let prefix = "> ".repeat(usize::from((*depth).clamp(1, MAX_DEPTH)) - 1);
                out.push(&prefix, &plain, kind);
                for span in spans {
                    let text = span.text.replace('\n', &format!("\n{prefix}"));
                    out.push(&text, &Style::of_span(span), kind);
                }
            }
            BodyBlock::ListItem { spans, .. } => {
                for span in spans {
                    out.push(&span.text.replace('\n', " "), &Style::of_span(span), kind);
                }
            }
            BodyBlock::Preformatted { text } => {
                out.push(text, &Style::default().with(InlineStyle::Code), kind);
            }
            BodyBlock::Rule => out.push("---", &plain, kind),
            BodyBlock::ImagePlaceholder { .. } => {}
            // Round-4 reader blocks never come from the composer; if one
            // arrives (a pasted fragment), it is its text.
            other => out.push(&other.plain_text(), &plain, kind),
        }
    }
    out
}

/// What a rich input puts on the clipboard next to the plain text, so a
/// paste into a rich input keeps the formatting. Only RumoMail reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fragment {
    pub rumomail_rich: RichText,
}

/// Recognise the structure plain text from elsewhere carries in its line
/// starts: `- ` / `* ` / `• ` bullets, `1. ` / `1) ` numbers (two spaces of
/// indentation per level), `> ` quotes. The markers are removed; nothing
/// else is interpreted (no HTML, no inline markup).
pub fn parse_structure(text: &str) -> Content {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = Content {
        lines: Vec::new(),
        ..Content::default()
    };
    let plain = Style::default();
    for (ix, line) in text.split('\n').enumerate() {
        if ix > 0 {
            out.styles.push(1, &plain);
            out.text.push('\n');
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        let rest = &line[indent..];
        let depth = ((indent / 2) as u8 + 1).min(MAX_DEPTH);
        let bullet = ["- ", "* ", "• "]
            .iter()
            .find_map(|marker| rest.strip_prefix(marker));
        let numbered = || {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if !(1..=3).contains(&digits) {
                return None;
            }
            rest[digits..]
                .strip_prefix(". ")
                .or_else(|| rest[digits..].strip_prefix(") "))
        };
        let (kind, body) = if let Some(body) = bullet {
            (LineKind::Bullet(depth), body)
        } else if let Some(body) = numbered() {
            (LineKind::Numbered(depth), body)
        } else if let Some(body) = line.strip_prefix("> ") {
            (LineKind::Quote, body)
        } else if line == ">" {
            (LineKind::Quote, "")
        } else {
            (LineKind::Paragraph, line)
        };
        out.lines.push(kind);
        out.styles.push(body.len(), &plain);
        out.text.push_str(body);
    }
    out
}

/// Text a link target may be typed as, completed to something
/// `richtext::safe_link` accepts: a bare address becomes `mailto:`, a bare
/// host or path becomes `https://`. `None` for anything unusable.
pub fn normalize_link(input: &str) -> Option<String> {
    let input = input.trim();
    if input.is_empty() || input.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let lower = input.to_ascii_lowercase();
    let candidate = if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
    {
        input.to_owned()
    } else if lower.contains("://")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:")
    {
        return None;
    } else if input.contains('@') && !input.contains('/') {
        format!("mailto:{input}")
    } else if input.contains('.') {
        format!("https://{input}")
    } else {
        return None;
    };
    rumomail_core::richtext::safe_link(&candidate).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bold() -> Style {
        Style::default().with(InlineStyle::Bold)
    }

    #[test]
    fn runs_stay_normalised_through_edits() {
        let mut runs = StyleRuns::plain(10);
        runs.update(2..6, |s| s.set(InlineStyle::Bold, true));
        assert_eq!(runs.len(), 10);
        assert_eq!(runs.slices(0..10).len(), 3);
        assert!(runs.at(2).has(InlineStyle::Bold));
        assert!(!runs.at(6).has(InlineStyle::Bold));
        assert!(runs.all(2..6, InlineStyle::Bold, |_| true));
        assert!(!runs.all(1..6, InlineStyle::Bold, |_| true));
        assert!(!runs.all(3..3, InlineStyle::Bold, |_| true), "empty range");
        // Insert bold text inside the bold run: still three runs.
        runs.splice(4..4, 3, &bold());
        assert_eq!(runs.len(), 13);
        assert_eq!(runs.slices(0..13).len(), 3);
        // Delete across a boundary.
        runs.splice(1..5, 0, &Style::default());
        assert_eq!(runs.len(), 9);
        assert!(runs.at(1).has(InlineStyle::Bold));
        // Removing the formatting merges everything again.
        runs.update(0..9, |s| s.set(InlineStyle::Bold, false));
        assert_eq!(runs, StyleRuns::plain(9));
        assert!(runs.is_plain());
        // Out-of-range input is clamped, never a panic.
        runs.splice(50..60, 2, &bold());
        assert_eq!(runs.len(), 11);
        assert_eq!(StyleRuns::plain(0).at(0), Style::default());
    }

    #[test]
    fn a_link_is_found_from_either_edge() {
        let mut runs = StyleRuns::plain(12);
        let link = |s: &mut Style| s.link = Some(Arc::from("https://a.example"));
        runs.update(4..8, link);
        runs.update(5..6, |s| s.set(InlineStyle::Bold, true));
        for offset in 4..=8 {
            let (range, target) = runs.link_around(offset).unwrap();
            assert_eq!(range, 4..8, "offset {offset}");
            assert_eq!(&*target, "https://a.example");
        }
        assert_eq!(runs.link_around(3), None);
        assert_eq!(runs.link_around(9), None);
        // Two different links side by side stay two links.
        runs.update(8..10, |s| s.link = Some(Arc::from("https://b.example")));
        assert_eq!(runs.link_around(5).unwrap().0, 4..8);
        assert_eq!(runs.link_around(9).unwrap().0, 8..10);
    }

    #[test]
    fn plain_text_maps_to_the_same_plain_document() {
        for text in [
            "",
            "one line",
            "Hello Ada,\nsecond line\n\nNext paragraph\n\n\nafter an empty one",
            "trailing break\n",
            "\n\nleading breaks",
            "a\n\n\n\nb",
        ] {
            let content = Content::plain(text);
            let doc = to_document(&content.text, &content.styles, &content.lines);
            assert!(doc.is_plain(), "{text:?}");
            assert_eq!(doc.to_plain(), text, "{text:?}");
            assert_eq!(doc, RichText::from_plain(text), "{text:?}");
            assert_eq!(from_document(&doc), content, "{text:?}");
        }
    }

    #[test]
    fn lists_quotes_and_styles_round_trip() {
        let mut content =
            Content::plain("Intro\nfirst\nsecond\nnested\nthird\n\nquoted\nmore\nend");
        content.lines = vec![
            LineKind::Paragraph,
            LineKind::Numbered(1),
            LineKind::Numbered(1),
            LineKind::Bullet(2),
            LineKind::Numbered(1),
            LineKind::Paragraph,
            LineKind::Quote,
            LineKind::Quote,
            LineKind::Paragraph,
        ];
        content
            .styles
            .update(6..11, |s| s.set(InlineStyle::Bold, true));
        content
            .styles
            .update(12..18, |s| s.link = Some(Arc::from("https://example.com")));
        let doc = to_document(&content.text, &content.styles, &content.lines);
        assert_eq!(
            doc.to_plain(),
            "Intro\n\n1. first\n2. second\n  - nested\n3. third\n\n\n\n> quoted\n> more\n\nend"
        );
        assert_eq!(
            doc.to_html(),
            "<p>Intro</p><ol><li><b>first</b></li>\
             <li><a href=\"https://example.com\">second</a><ul><li>nested</li></ul></li>\
             <li>third</li></ol><p><br></p>\
             <blockquote><p>quoted</p><p>more</p></blockquote><p>end</p>"
        );
        assert!(!doc.is_plain());
        let back = from_document(&doc);
        assert_eq!(back, content);
        assert_eq!(to_document(&back.text, &back.styles, &back.lines), doc);
        assert_eq!(
            doc.sanitized(),
            doc,
            "the editor only produces clean documents"
        );
    }

    #[test]
    fn numbering_restarts_where_a_list_ends() {
        use LineKind::*;
        let lines = [
            Numbered(1),
            Numbered(1),
            Numbered(2),
            Numbered(2),
            Numbered(1),
            Bullet(1),
            Numbered(1),
            Paragraph,
            Numbered(1),
            Quote,
        ];
        assert_eq!(
            ordinals(&lines),
            vec![
                Some(1),
                Some(2),
                Some(1),
                Some(2),
                Some(3),
                None,
                Some(1),
                None,
                Some(1),
                None
            ]
        );
    }

    #[test]
    fn foreign_blocks_become_readable_text() {
        let doc = RichText {
            blocks: vec![
                BodyBlock::Heading {
                    level: 1,
                    spans: vec![TextSpan::plain("Title")],
                },
                BodyBlock::Preformatted {
                    text: "let x = 1;\nlet y = 2;".into(),
                },
                BodyBlock::Rule,
                BodyBlock::ImagePlaceholder { alt: "x".into() },
                BodyBlock::Quote {
                    depth: 2,
                    spans: vec![TextSpan::plain("deep\nquote")],
                },
                BodyBlock::ListItem {
                    depth: 9,
                    ordinal: Some(4),
                    spans: vec![TextSpan::plain("two\nlines")],
                },
            ],
        };
        let content = from_document(&doc);
        assert_eq!(
            content.text,
            "Title\n\nlet x = 1;\nlet y = 2;\n\n---\n> deep\n> quote\ntwo lines"
        );
        assert!(content.styles.at(0).has(InlineStyle::Bold));
        assert!(content.styles.at(8).has(InlineStyle::Code));
        assert_eq!(content.lines.len(), content.text.matches('\n').count() + 1);
        assert_eq!(content.lines[6], LineKind::Quote);
        assert_eq!(content.lines[7], LineKind::Quote);
        assert_eq!(content.lines[8], LineKind::Numbered(MAX_DEPTH));
        assert_eq!(content.styles.len(), content.text.len());
    }

    #[test]
    fn slices_keep_formatting_and_line_kinds() {
        let mut content = Content::plain("alpha\nbeta\ngamma");
        content.lines = vec![
            LineKind::Paragraph,
            LineKind::Bullet(1),
            LineKind::Bullet(1),
        ];
        content
            .styles
            .update(6..10, |s| s.set(InlineStyle::Italic, true));
        let part = content.slice(3..12);
        assert_eq!(part.text, "ha\nbeta\ng");
        assert_eq!(
            part.lines,
            vec![
                LineKind::Paragraph,
                LineKind::Bullet(1),
                LineKind::Bullet(1)
            ]
        );
        assert!(part.styles.at(3).has(InlineStyle::Italic));
        assert!(!part.styles.at(1).has(InlineStyle::Italic));
        assert_eq!(part.styles.len(), part.text.len());
        let word = content.slice(6..10);
        assert_eq!(word.lines, vec![LineKind::Bullet(1)]);
    }

    #[test]
    fn structure_is_read_from_line_starts_only() {
        let content = parse_structure(
            "Plan:\r\n- one\n  * two\n1. first\n12) twelfth\n> quoted\n>\n-not a list\n1.5 km\n<b>x</b>",
        );
        assert_eq!(
            content.text,
            "Plan:\none\ntwo\nfirst\ntwelfth\nquoted\n\n-not a list\n1.5 km\n<b>x</b>"
        );
        assert_eq!(
            content.lines,
            vec![
                LineKind::Paragraph,
                LineKind::Bullet(1),
                LineKind::Bullet(2),
                LineKind::Numbered(1),
                LineKind::Numbered(1),
                LineKind::Quote,
                LineKind::Quote,
                LineKind::Paragraph,
                LineKind::Paragraph,
                LineKind::Paragraph,
            ]
        );
        assert!(content.styles.is_plain());
        assert_eq!(content.styles.len(), content.text.len());
        // Markup is text: it comes out escaped.
        let html = to_document(&content.text, &content.styles, &content.lines).to_html();
        assert!(html.contains("&lt;b&gt;x&lt;/b&gt;"), "{html}");
    }

    #[test]
    fn link_targets_are_completed_or_refused() {
        assert_eq!(
            normalize_link(" example.com/a?b=1 ").as_deref(),
            Some("https://example.com/a?b=1")
        );
        assert_eq!(
            normalize_link("https://example.com").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            normalize_link("ada@example.com").as_deref(),
            Some("mailto:ada@example.com")
        );
        assert_eq!(
            normalize_link("MAILTO:ada@example.com").as_deref(),
            Some("MAILTO:ada@example.com")
        );
        for bad in [
            "",
            "   ",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,x",
            "file:///etc/passwd",
            "ftp://example.com",
            "two words.com",
            "nodots",
        ] {
            assert_eq!(normalize_link(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn block_styles_toggle_and_shift() {
        assert_eq!(
            LineKind::Bullet(3).with_style(BlockStyle::NumberedList),
            LineKind::Numbered(3)
        );
        assert_eq!(
            LineKind::Paragraph.with_style(BlockStyle::BulletList),
            LineKind::Bullet(1)
        );
        assert_eq!(
            LineKind::Quote.with_style(BlockStyle::Paragraph),
            LineKind::Paragraph
        );
        assert_eq!(LineKind::Bullet(1).shifted(1), Some(LineKind::Bullet(2)));
        assert_eq!(LineKind::Bullet(1).shifted(-1), None);
        assert_eq!(LineKind::Numbered(MAX_DEPTH).shifted(1), None);
        assert_eq!(LineKind::Quote.shifted(1), None);
        assert_eq!(
            LineKind::Numbered(2).block_style(),
            BlockStyle::NumberedList
        );
    }
}
