//! HTML -> blocks. The document is parsed with a bounded parser and walked
//! with an allow-list; see the parent module for the security story.
//!
//! Round 4 (readable mail) keeps structure that carries meaning:
//! data tables become [`BodyBlock::Table`] while layout tables flow as
//! blocks (R4); a small allow-list of inline styles maps onto the block
//! model (R5, R18); linked images keep their link and small icons read as
//! their alt text (R6, R19); call-to-action links become
//! [`BodyBlock::Button`] (R14); reply history (Gmail, Apple Mail,
//! Thunderbird, Outlook) is marked foldable while other blockquotes are
//! pull-quotes (R13, R16); forwarded headers become cards (R11).

use super::css::{self, Css, DEFAULT_FONT_PX};
use super::text::{self, is_attribution, is_invisible, linkify_styled};
use super::{MAX_QUOTE_DEPTH, sanitize_url};
use rumomail_core::{
    BlockAttrs, BodyBlock, CellAlign, ImageBlock, ImageSource, RenderedBody, TABLE_MAX_CELL_CHARS,
    TABLE_MAX_COLUMNS, TABLE_MAX_ROWS, TableBlock, TableCell, TextSpan,
};
use scraper::Node;

pub(super) type NodeRef<'a> = ego_tree::NodeRef<'a, Node>;

/// DOM depth beyond which a subtree is flattened to its text.
const MAX_DEPTH: usize = 150;
/// Largest declared image size kept (CSS pixels).
const MAX_IMAGE_DIMENSION: u32 = 4096;
/// An image no larger than this (both sides declared) is an icon.
const ICON_MAX_PX: u32 = 48;
/// A block this short (characters) with a large font is a headline.
const HEADLINE_MAX_CHARS: usize = 140;
/// Longest label a call-to-action button keeps.
const BUTTON_MAX_CHARS: usize = 60;
/// Descendants inspected when classifying a table (bounds the work per
/// table; a table beyond it is treated as layout).
const TABLE_SCAN_NODES: usize = 50_000;

#[derive(Clone, Default, PartialEq)]
pub(super) struct Style {
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    code: bool,
    link: Option<String>,
    font_px: Option<f32>,
    small: bool,
    muted: bool,
    rtl: Option<bool>,
}

impl Style {
    fn span(&self, text: String) -> TextSpan {
        TextSpan {
            text,
            bold: self.bold || self.font_px.is_some_and(|px| px >= 20.0),
            italic: self.italic,
            underline: self.underline && self.link.is_none(),
            strikethrough: self.strikethrough,
            code: self.code,
            link: self.link.clone(),
        }
    }

    /// Apply an element's inline style.
    fn with_css(&mut self, css: &Css) {
        if let Some(bold) = css.bold {
            self.bold = bold;
        }
        self.italic |= css.italic;
        self.strikethrough |= css.line_through;
        self.underline |= css.underline;
        self.code |= css.mono;
        if let Some(px) = css.font_px {
            self.font_px = Some(px);
            self.small = px <= 12.5;
        }
        if css.grey {
            self.muted = true;
        }
        if css.rtl.is_some() {
            self.rtl = css.rtl;
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum BlockKind {
    Paragraph,
    Heading(u8),
    ListItem { depth: u8, ordinal: Option<u32> },
}

struct ListState {
    ordered: bool,
    next: u32,
    /// The current `<li>` has produced its first block (later ones are
    /// continuations, R12).
    emitted: bool,
}

/// Per-block facts gathered from the spans pushed into it.
#[derive(Clone, Copy)]
struct BlockFacts {
    min_font: f32,
    all_small: bool,
    all_muted: bool,
    all_bold: bool,
    rtl: Option<bool>,
}

impl Default for BlockFacts {
    fn default() -> Self {
        BlockFacts {
            min_font: f32::INFINITY,
            all_small: true,
            all_muted: true,
            all_bold: true,
            rtl: None,
        }
    }
}

pub(super) struct Builder {
    blocks: Vec<BodyBlock>,
    spans: Vec<TextSpan>,
    facts: BlockFacts,
    kind: BlockKind,
    quote_depth: u8,
    /// The innermost blockquote is reply history (else a pull-quote).
    quote_reply: bool,
    /// Inside a reply container (Gmail quote, Thunderbird prefix).
    history: bool,
    /// Everything from here to the end is history (Outlook separators).
    history_rest: bool,
    signature: bool,
    lists: Vec<ListState>,
    pub blocked_remote_images: u32,
    /// The last thing pushed was an icon link (social rows, R6).
    last_icon_link: bool,
}

/// Right-to-left scripts (Hebrew, Arabic, Syriac, Thaana, NKo, and their
/// presentation forms).
fn is_rtl_char(c: char) -> bool {
    matches!(c, '\u{0590}'..='\u{08FF}' | '\u{FB1D}'..='\u{FDFF}' | '\u{FE70}'..='\u{FEFF}')
}

/// The direction of the first strong character, if it is right-to-left.
pub(super) fn starts_rtl(text: &str) -> bool {
    text.chars()
        .find(|c| c.is_alphabetic())
        .is_some_and(is_rtl_char)
}

impl Builder {
    pub(super) fn new() -> Self {
        Builder {
            blocks: Vec::new(),
            spans: Vec::new(),
            facts: BlockFacts::default(),
            kind: BlockKind::Paragraph,
            quote_depth: 0,
            quote_reply: false,
            history: false,
            history_rest: false,
            signature: false,
            lists: Vec::new(),
            blocked_remote_images: 0,
            last_icon_link: false,
        }
    }

    fn at_line_start(&self) -> bool {
        self.spans
            .last()
            .is_none_or(|s| s.text.ends_with('\n') || s.text.ends_with(' '))
    }

    fn push_text(&mut self, text: &str, style: &Style) {
        // Collapse whitespace the way HTML does; drop zero-width padding.
        let mut out = String::with_capacity(text.len());
        let mut pending_space = false;
        let mut at_start = self.at_line_start();
        for c in text.chars() {
            if is_invisible(c) || (c.is_control() && !c.is_whitespace()) {
                continue;
            }
            if c.is_whitespace() || c == '\u{00A0}' {
                pending_space = true;
                continue;
            }
            if pending_space && !at_start {
                out.push(' ');
            }
            pending_space = false;
            at_start = false;
            out.push(c);
        }
        if pending_space && !at_start {
            out.push(' ');
        }
        if out.is_empty() {
            return;
        }
        if out.trim().is_empty() {
            // Whitespace between things never takes a link's underline.
            self.push_span(out, &Style::default());
            return;
        }
        // R17: URLs written out in text become links too.
        if style.link.is_none() && !style.code {
            let base = style.span(String::new());
            for span in linkify_styled(&out, &base) {
                let mut span_style = style.clone();
                span_style.link = span.link.clone();
                self.push_span(span.text, &span_style);
            }
        } else {
            self.push_span(out, style);
        }
    }

    fn push_span(&mut self, text: String, style: &Style) {
        let blank = text.trim().is_empty();
        if !blank {
            self.last_icon_link = false;
            let font = style.font_px.unwrap_or(DEFAULT_FONT_PX);
            if self.spans.iter().all(|s| s.text.trim().is_empty()) {
                self.facts = BlockFacts::default();
            }
            self.facts.min_font = self.facts.min_font.min(font);
            self.facts.all_small &= style.small;
            self.facts.all_muted &= style.muted;
            self.facts.all_bold &= style.bold || font >= 20.0;
            if self.facts.rtl.is_none() {
                self.facts.rtl = style.rtl;
            }
        }
        let new = style.span(text);
        if let Some(last) = self.spans.last_mut() {
            let same = last.bold == new.bold
                && last.italic == new.italic
                && last.underline == new.underline
                && last.strikethrough == new.strikethrough
                && last.code == new.code
                && last.link == new.link;
            if same {
                last.text.push_str(&new.text);
                return;
            }
            // R14: two different links never touch.
            if last.link.is_some()
                && new.link.is_some()
                && !last.text.ends_with(char::is_whitespace)
                && !new.text.starts_with(char::is_whitespace)
            {
                self.spans.push(TextSpan::plain(" "));
            }
        }
        self.spans.push(new);
    }

    fn line_break(&mut self) {
        // A status mark alone on its line ("✓<br>Ordered") stays in front
        // of what it marks.
        let line: String = self
            .spans
            .iter()
            .rev()
            .map(|s| s.text.as_str())
            .take_while(|t| !t.contains('\n'))
            .collect();
        if matches!(line.trim(), "✓" | "✕" | "✗" | "–" | "!" | "✔" | "✘") {
            self.gap(" ");
            return;
        }
        match self.spans.last_mut() {
            None => {}
            // Two breaks in a row end the paragraph.
            Some(last) if last.text.ends_with('\n') => self.flush(),
            Some(last) => {
                let trimmed = last.text.trim_end_matches(' ').len();
                last.text.truncate(trimmed);
                last.text.push('\n');
            }
        }
    }

    /// Ensure the next text is separated from the previous text with a
    /// plain space of its own (never extending a link's underline).
    fn gap(&mut self, separator: &str) {
        if let Some(last) = self.spans.last()
            && !last.text.ends_with([' ', '\n'])
        {
            self.spans.push(TextSpan::plain(separator));
        }
    }

    fn take_spans(&mut self) -> Vec<TextSpan> {
        let mut spans = std::mem::take(&mut self.spans);
        while let Some(last) = spans.last_mut() {
            let trimmed = last.text.trim_end().len();
            last.text.truncate(trimmed);
            if last.text.is_empty() {
                spans.pop();
            } else {
                break;
            }
        }
        while let Some(first) = spans.first_mut() {
            let trimmed = first.text.trim_start().to_owned();
            if trimmed.is_empty() {
                spans.remove(0);
            } else {
                first.text = trimmed;
                break;
            }
        }
        spans.retain(|s| !s.text.is_empty());
        spans
    }

    fn base_attrs(&self) -> BlockAttrs {
        let history =
            self.history || self.history_rest || (self.quote_depth > 0 && self.quote_reply);
        BlockAttrs {
            history,
            signature: self.signature && !history,
            muted: self.signature && !history,
            ..Default::default()
        }
    }

    /// Push a finished non-text block with the current context's attributes.
    fn push_block(&mut self, block: BodyBlock) {
        let mut attrs = self.base_attrs();
        if self.quote_depth > 0 && !matches!(block, BodyBlock::Quote { .. }) {
            attrs.quote_depth = self.quote_depth;
            attrs.pull_quote = !attrs.history;
        }
        self.blocks.push(block.styled(attrs));
    }

    pub(super) fn flush(&mut self) {
        let facts = self.facts;
        let spans = self.take_spans();
        self.facts = BlockFacts::default();
        if spans.is_empty() {
            return;
        }
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        // A forwarded header written out as text (Gmail's gmail_attr).
        if text::is_forward_marker(text.lines().next().unwrap_or_default()) {
            let lines: Vec<&str> = text.lines().collect();
            if let Some((header, used)) = text::parse_forwarded(&lines) {
                self.push_block(BodyBlock::Forwarded(Box::new(header)));
                let rest: Vec<TextSpan> = if used < lines.len() {
                    vec![TextSpan::plain(lines[used..].join("\n"))]
                } else {
                    Vec::new()
                };
                if !rest.is_empty() {
                    self.spans = rest;
                    self.flush();
                }
                return;
            }
        }
        if text
            .trim_start()
            .to_lowercase()
            .starts_with("-----original message")
        {
            self.history_rest = true;
        }
        let mut attrs = self.base_attrs();
        attrs.rtl = facts.rtl.unwrap_or_else(|| starts_rtl(&text));
        if !attrs.signature {
            attrs.small = facts.all_small;
            attrs.muted = facts.all_muted && !attrs.history;
        } else {
            attrs.small = true;
        }
        let in_list = !self.lists.is_empty();
        let headline_font = facts.min_font.is_finite() && facts.min_font >= 20.0
            || (facts.min_font >= 17.0 && facts.all_bold);
        let block = if self.quote_depth > 0 && self.kind == BlockKind::Paragraph {
            attrs.pull_quote = !attrs.history;
            BodyBlock::Quote {
                depth: self.quote_depth,
                spans,
            }
        } else {
            if self.quote_depth > 0 {
                attrs.quote_depth = self.quote_depth;
                attrs.pull_quote = !attrs.history;
            }
            match self.kind {
                // R18: styled headlines are headings.
                BlockKind::Paragraph
                    if !in_list
                        && headline_font
                        && facts.min_font.is_finite()
                        && text.chars().count() <= HEADLINE_MAX_CHARS
                        && text.lines().count() <= 3 =>
                {
                    attrs.small = false;
                    attrs.muted = false;
                    let level = if facts.min_font >= 26.0 {
                        1
                    } else if facts.min_font >= 20.0 {
                        2
                    } else {
                        3
                    };
                    BodyBlock::Heading {
                        level,
                        spans: unbold(spans),
                    }
                }
                BlockKind::Paragraph => BodyBlock::Paragraph { spans },
                BlockKind::Heading(level) => {
                    attrs.small = false;
                    BodyBlock::Heading { level, spans }
                }
                BlockKind::ListItem { depth, ordinal } => {
                    let first = self.lists.last_mut().is_none_or(|list| {
                        let first = !list.emitted;
                        list.emitted = true;
                        first
                    });
                    if first {
                        BodyBlock::ListItem {
                            depth,
                            ordinal,
                            spans,
                        }
                    } else {
                        attrs.continuation = true;
                        BodyBlock::ListItem {
                            depth,
                            ordinal: None,
                            spans,
                        }
                    }
                }
            }
        };
        self.blocks.push(block.styled(attrs));
    }

    pub(super) fn finish(mut self) -> RenderedBody {
        self.flush();
        RenderedBody {
            blocks: self.blocks,
            blocked_remote_images: self.blocked_remote_images,
        }
    }

    /// Mark the last block as reply history (an attribution line that turns
    /// out to introduce a quote).
    fn mark_last_history(&mut self) {
        if let Some(last) = self.blocks.pop() {
            let (mut attrs, _) = last.parts();
            attrs.history = true;
            attrs.muted = false;
            attrs.signature = false;
            let inner = match last {
                BodyBlock::Styled { inner, .. } => *inner,
                other => other,
            };
            self.blocks.push(inner.styled(attrs));
        }
    }

    fn last_block_is_attribution(&self) -> bool {
        self.blocks.last().is_some_and(|block| {
            matches!(block.parts().1, BodyBlock::Paragraph { .. })
                && is_attribution(&block.plain_text())
        })
    }
}

/// Headings are drawn bold; spans need not say so.
fn unbold(mut spans: Vec<TextSpan>) -> Vec<TextSpan> {
    for span in &mut spans {
        span.bold = false;
    }
    spans
}

/// Elements whose entire subtree is discarded.
pub(super) fn is_dropped(name: &str) -> bool {
    matches!(
        name,
        "script"
            | "style"
            | "head"
            | "title"
            | "meta"
            | "link"
            | "base"
            | "iframe"
            | "frame"
            | "frameset"
            | "object"
            | "embed"
            | "applet"
            | "form"
            | "input"
            | "button"
            | "select"
            | "textarea"
            | "svg"
            | "math"
            | "noscript"
            | "template"
            | "canvas"
            | "audio"
            | "video"
            | "source"
            | "track"
            | "map"
            | "area"
            | "dialog"
            | "picture"
            | "xml"
    )
}

pub(super) fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "main"
            | "aside"
            | "nav"
            | "table"
            | "tbody"
            | "thead"
            | "tfoot"
            | "tr"
            | "caption"
            | "ul"
            | "ol"
            | "dl"
            | "dt"
            | "dd"
            | "figure"
            | "figcaption"
            | "address"
            | "center"
            | "fieldset"
            | "details"
            | "summary"
            | "body"
            | "html"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "blockquote"
            | "li"
            | "pre"
            | "hr"
    )
}

/// CSS is never applied, but content the sender explicitly hides (pre-header
/// padding, "view in browser" tricks, off-screen text) is not shown either.
fn is_hidden(element: &scraper::node::Element, css: &Css) -> bool {
    element.attr("hidden").is_some()
        || element
            .attr("aria-hidden")
            .is_some_and(|v| v.eq_ignore_ascii_case("true") && element.name() != "a")
            && element.name() == "span"
            && element.attr("style").is_some()
        || css.hidden
}

fn dimension(element: &scraper::node::Element, css_style: &str, name: &str) -> Option<u32> {
    let from_attr = element
        .attr(name)
        .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok());
    let from_style = || {
        css_style.split(';').find_map(|declaration| {
            let (property, value) = declaration.split_once(':')?;
            (property.trim().eq_ignore_ascii_case(name))
                .then(|| css::length_px(&value.to_ascii_lowercase()))
                .flatten()
        })
    };
    from_attr
        .or_else(from_style)
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, MAX_IMAGE_DIMENSION as f32) as u32)
}

fn collect_text(node: NodeRef<'_>, out: &mut String) {
    // Iterative: safe for arbitrarily deep trees.
    for descendant in node.descendants() {
        if let Node::Text(text) = descendant.value() {
            out.push_str(text);
        }
    }
}

/// The visible text of a subtree, whitespace collapsed (hidden and dropped
/// elements skipped).
fn visible_text(node: NodeRef<'_>, limit: usize) -> String {
    let mut out = String::new();
    let mut stack = vec![node];
    let mut visited = 0;
    while let Some(current) = stack.pop() {
        visited += 1;
        if visited > TABLE_SCAN_NODES || out.len() > limit {
            break;
        }
        match current.value() {
            Node::Text(text) => {
                out.push_str(text);
                out.push(' ');
            }
            Node::Element(element) => {
                let name = element.name();
                if is_dropped(name) {
                    continue;
                }
                let css = css::parse(element.attr("style").unwrap_or(""));
                if is_hidden(element, &css) {
                    continue;
                }
                if name == "img"
                    && let Some(alt) = element.attr("alt")
                {
                    out.push_str(alt);
                    out.push(' ');
                }
                let children: Vec<_> = current.children().collect();
                stack.extend(children.into_iter().rev());
            }
            _ => {
                let children: Vec<_> = current.children().collect();
                stack.extend(children.into_iter().rev());
            }
        }
    }
    let collapsed: String = out
        .split(|c: char| c.is_whitespace() || c == '\u{00A0}')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    collapsed
        .chars()
        .filter(|c| !is_invisible(*c) && !c.is_control())
        .collect()
}

/// Text of a `pre`-like element: whitespace kept, `<br>` as a line break,
/// `nbsp` as a space; hidden and dropped elements skipped.
fn preformatted_text(node: NodeRef<'_>, keep_whitespace: bool) -> String {
    let mut out = String::new();
    fn walk(node: NodeRef<'_>, keep: bool, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in node.children() {
            match child.value() {
                Node::Text(text) => {
                    if keep {
                        out.push_str(text);
                    } else {
                        let mut pending = false;
                        for c in text.chars() {
                            if c == '\u{00A0}' {
                                if pending {
                                    out.push(' ');
                                    pending = false;
                                }
                                out.push(' ');
                            } else if c.is_whitespace() {
                                pending = true;
                            } else {
                                if pending && !out.ends_with([' ', '\n']) {
                                    out.push(' ');
                                }
                                pending = false;
                                out.push(c);
                            }
                        }
                        if pending && !out.ends_with([' ', '\n']) {
                            out.push(' ');
                        }
                    }
                }
                Node::Element(element) => {
                    let name = element.name();
                    if is_dropped(name) {
                        continue;
                    }
                    let css = css::parse(element.attr("style").unwrap_or(""));
                    if is_hidden(element, &css) {
                        continue;
                    }
                    if name == "br" {
                        while out.ends_with(' ') && !keep {
                            out.pop();
                        }
                        out.push('\n');
                        continue;
                    }
                    if is_block(name) && !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    walk(child, keep, out, depth + 1);
                }
                _ => {}
            }
        }
    }
    walk(node, keep_whitespace, &mut out, 0);
    out.replace("\r\n", "\n")
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .filter(|c| !is_invisible(*c))
        .collect::<String>()
        .trim_matches('\n')
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether a subtree contains block-level structure (so it cannot be one
/// line of a row).
fn has_block_content(node: NodeRef<'_>) -> bool {
    node.descendants()
        .skip(1)
        .take(TABLE_SCAN_NODES)
        .any(|d| match d.value() {
            Node::Element(e) => {
                let name = e.name();
                (is_block(name) && name != "center")
                    || name == "br"
                    || name == "td"
                    || css::parse(e.attr("style").unwrap_or("")).display_block
                    || (name == "img" && !is_icon_image(e))
            }
            _ => false,
        })
}

fn is_icon_image(element: &scraper::node::Element) -> bool {
    let style = element.attr("style").unwrap_or("");
    let w = dimension(element, style, "width");
    let h = dimension(element, style, "height");
    match (w, h) {
        (Some(w), Some(h)) => w <= ICON_MAX_PX && h <= ICON_MAX_PX,
        (Some(v), None) | (None, Some(v)) => v <= 32,
        (None, None) => element.attr("alt").is_some_and(|a| {
            let n = a.trim().chars().count();
            n > 0 && n <= 3
        }),
    }
}

fn has_class(element: &scraper::node::Element, needle: &str) -> bool {
    element
        .attr("class")
        .is_some_and(|c| c.split_whitespace().any(|c| c.eq_ignore_ascii_case(needle)))
}

/// Status words that icons in notifications stand for (R19).
fn status_glyph(alt: &str) -> Option<&'static str> {
    let lower = alt.trim().to_lowercase();
    Some(match lower.as_str() {
        "failed" | "failure" | "error" | "errored" | "cancelled" | "canceled" | "x" => "✕",
        "succeeded" | "success" | "passed" | "pass" | "done" | "completed" | "ok" => "✓",
        "skipped" | "neutral" | "pending" | "queued" | "in progress" => "–",
        "warning" | "warn" => "!",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Tables (R4)
// ---------------------------------------------------------------------------

/// The rows of a table (direct, or inside thead/tbody/tfoot), each with its
/// cells.
fn table_rows<'a>(table: NodeRef<'a>) -> Vec<(NodeRef<'a>, Vec<NodeRef<'a>>)> {
    fn push_row<'a>(tr: NodeRef<'a>, rows: &mut Vec<(NodeRef<'a>, Vec<NodeRef<'a>>)>) {
        let cells = tr
            .children()
            .filter(|c| matches!(c.value(), Node::Element(e) if matches!(e.name(), "td" | "th")))
            .collect();
        rows.push((tr, cells));
    }
    let mut rows = Vec::new();
    for child in table.children() {
        let Node::Element(e) = child.value() else {
            continue;
        };
        match e.name() {
            "tr" => push_row(child, &mut rows),
            "thead" | "tbody" | "tfoot" => {
                for tr in child.children() {
                    if matches!(tr.value(), Node::Element(e) if e.name() == "tr") {
                        push_row(tr, &mut rows);
                    }
                }
            }
            _ => {}
        }
    }
    rows
}

/// A row whose only content is a rule (receipts separate totals with one).
fn is_rule_row(cells: &[NodeRef<'_>]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|cell| visible_text(*cell, 64).is_empty())
        && cells.iter().any(|cell| {
            cell.descendants()
                .any(|d| matches!(d.value(), Node::Element(e) if e.name() == "hr"))
        })
}

fn is_numeric(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty()
        && t.chars().any(|c| c.is_ascii_digit())
        && t.chars().all(|c| {
            c.is_ascii_digit()
                || c.is_whitespace()
                || ".,+-−–$€£¥₹%()'/×x:".contains(c)
                || c.is_ascii_uppercase() && t.len() <= 16
        })
        && t.chars().filter(|c| c.is_ascii_alphabetic()).count() <= 3
}

/// Decide whether `table` holds data (R4): no nested tables, 2..=8 mostly
/// text columns, and a header, a border, or several regular rows of short
/// text cells. Everything else is layout.
fn is_data_table(table: NodeRef<'_>, element: &scraper::node::Element) -> bool {
    if element
        .attr("role")
        .is_some_and(|r| r.eq_ignore_ascii_case("presentation") || r.eq_ignore_ascii_case("none"))
    {
        return false;
    }
    let mut scanned = 0;
    for d in table.descendants().skip(1) {
        scanned += 1;
        if scanned > TABLE_SCAN_NODES {
            return false;
        }
        if let Node::Element(e) = d.value()
            && matches!(
                e.name(),
                "table"
                    | "img"
                    | "p"
                    | "div"
                    | "ul"
                    | "ol"
                    | "blockquote"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "pre"
            )
        {
            return false;
        }
    }
    let rows: Vec<_> = table_rows(table)
        .into_iter()
        .filter(|(_, cells)| !is_rule_row(cells))
        .collect();
    if rows.is_empty() {
        return false;
    }
    let max_cols = rows.iter().map(|(_, c)| c.len()).max().unwrap_or(0);
    if max_cols < 2 {
        return false;
    }
    let has_th = rows.iter().any(|(_, cells)| {
        cells
            .iter()
            .any(|c| matches!(c.value(), Node::Element(e) if e.name() == "th"))
    });
    let bordered = element
        .attr("border")
        .and_then(|b| b.trim().parse::<u32>().ok())
        .is_some_and(|b| b >= 1);
    let texts: Vec<Vec<String>> = rows
        .iter()
        .map(|(_, cells)| cells.iter().map(|c| visible_text(*c, 400)).collect())
        .collect();
    let short = texts.iter().flatten().all(|t| t.chars().count() <= 200);
    let multi_rows = texts
        .iter()
        .filter(|row| row.iter().filter(|t| !t.is_empty()).count() >= 2)
        .count();
    if !short {
        return false;
    }
    (has_th && rows.len() >= 2)
        || (bordered && rows.len() >= 2)
        || (multi_rows >= 2 && max_cols <= 6)
}

/// The spans of a table cell: its content converted on its own, blocks
/// joined by line breaks, capped at [`TABLE_MAX_CELL_CHARS`].
fn cell_spans(cell: NodeRef<'_>, style: &Style, depth: usize, b: &mut Builder) -> Vec<TextSpan> {
    let mut sub = Builder::new();
    for child in cell.children() {
        walk(child, style, depth + 1, &mut sub);
    }
    let body = sub.finish();
    b.blocked_remote_images += body.blocked_remote_images;
    let mut spans: Vec<TextSpan> = Vec::new();
    let mut chars = 0;
    for block in body.blocks {
        let block_spans: Vec<TextSpan> = match block.parts().1 {
            BodyBlock::Button { label, link } => vec![TextSpan {
                text: label.clone(),
                link: Some(link.clone()),
                ..Default::default()
            }],
            BodyBlock::Image(image) if !image.alt.is_empty() => vec![TextSpan {
                text: image.alt.clone(),
                link: image.link.clone(),
                ..Default::default()
            }],
            other => other.spans().map(<[TextSpan]>::to_vec).unwrap_or_default(),
        };
        if block_spans.is_empty() {
            continue;
        }
        if !spans.is_empty() {
            spans.push(TextSpan::plain("\n"));
        }
        for mut span in block_spans {
            let left = TABLE_MAX_CELL_CHARS.saturating_sub(chars);
            if left == 0 {
                break;
            }
            let count = span.text.chars().count();
            if count > left {
                span.text = span.text.chars().take(left.saturating_sub(1)).collect();
                span.text.push('…');
            }
            chars += count.min(left);
            spans.push(span);
        }
    }
    spans
}

fn cell_align(cell: NodeRef<'_>) -> Option<CellAlign> {
    let Node::Element(e) = cell.value() else {
        return None;
    };
    let css = css::parse(e.attr("style").unwrap_or(""));
    let align = e.attr("align").map(str::to_ascii_lowercase);
    if css.text_align_end || align.as_deref() == Some("right") {
        Some(CellAlign::End)
    } else if css.text_align_center || align.as_deref() == Some("center") {
        Some(CellAlign::Center)
    } else {
        None
    }
}

fn convert_data_table(
    table: NodeRef<'_>,
    style: &Style,
    depth: usize,
    b: &mut Builder,
) -> TableBlock {
    let rows: Vec<_> = table_rows(table)
        .into_iter()
        .filter(|(_, cells)| !is_rule_row(cells))
        .collect();
    let mut out = TableBlock::default();
    let mut explicit_align: Vec<Option<CellAlign>> = Vec::new();
    for (index, (_, cells)) in rows.iter().enumerate() {
        if out.rows.len() >= TABLE_MAX_ROWS {
            out.truncated = true;
            break;
        }
        if cells.len() > TABLE_MAX_COLUMNS {
            out.truncated = true;
        }
        let all_th = cells
            .iter()
            .all(|c| matches!(c.value(), Node::Element(e) if e.name() == "th"));
        let mut row = Vec::with_capacity(cells.len().min(TABLE_MAX_COLUMNS));
        for (column, cell) in cells.iter().take(TABLE_MAX_COLUMNS).enumerate() {
            let mut cell_style = style.clone();
            if let Node::Element(e) = cell.value() {
                cell_style.with_css(&css::parse(e.attr("style").unwrap_or("")));
            }
            row.push(TableCell {
                spans: cell_spans(*cell, &cell_style, depth, b),
            });
            if explicit_align.len() <= column {
                explicit_align.resize(column + 1, None);
            }
            if !all_th && let Some(align) = cell_align(*cell) {
                explicit_align[column] = Some(align);
            }
        }
        if index == 0 && all_th && out.header.is_empty() {
            for cell in &mut row {
                for span in &mut cell.spans {
                    span.bold = false;
                }
            }
            out.header = row;
        } else {
            out.rows.push(row);
        }
    }
    let columns = out
        .rows
        .iter()
        .map(Vec::len)
        .chain(std::iter::once(out.header.len()))
        .max()
        .unwrap_or(0);
    out.align = (0..columns)
        .map(|column| {
            if let Some(Some(align)) = explicit_align.get(column) {
                return *align;
            }
            let values: Vec<String> = out
                .rows
                .iter()
                .filter_map(|row| row.get(column))
                .map(|cell| {
                    cell.spans
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<String>()
                })
                .filter(|t| !t.trim().is_empty())
                .collect();
            let numeric = values.iter().filter(|v| is_numeric(v)).count();
            if !values.is_empty() && numeric * 5 >= values.len() * 3 {
                CellAlign::End
            } else {
                CellAlign::Start
            }
        })
        .collect();
    if out.align.iter().all(|a| *a == CellAlign::Start) {
        out.align.clear();
    }
    out
}

/// A layout table flows as blocks. A row of short inline cells (a nav bar,
/// a CI job with its status icon) stays one line with separators; any
/// other cell is a block of its own, so unrelated cells never merge.
fn walk_layout_table(table: NodeRef<'_>, style: &Style, depth: usize, b: &mut Builder) {
    b.flush();
    for (tr, cells) in table_rows(table) {
        let _ = tr;
        let non_empty: Vec<NodeRef<'_>> = cells
            .iter()
            .copied()
            .filter(|cell| {
                !visible_text(*cell, 8).is_empty()
                    || cell
                        .descendants()
                        .any(|d| matches!(d.value(), Node::Element(e) if e.name() == "img" || e.name() == "table"))
            })
            .collect();
        let inline_row = non_empty.len() >= 2
            && non_empty.iter().all(|cell| {
                !has_block_content(*cell) && visible_text(*cell, 200).chars().count() <= 120
            });
        for cell in &non_empty {
            let Node::Element(element) = cell.value() else {
                continue;
            };
            let css = css::parse(element.attr("style").unwrap_or(""));
            if is_hidden(element, &css) {
                continue;
            }
            let mut cell_style = style.clone();
            cell_style.with_css(&css);
            if let Some(color) = element.attr("color")
                && css::is_grey(&color.to_ascii_lowercase())
            {
                cell_style.muted = true;
            }
            if inline_row {
                b.gap(" · ");
            } else {
                b.flush();
            }
            if (css.mono && !has_block_content(*cell) || css.pre)
                && push_preformatted(*cell, css.pre, b)
            {
                continue;
            }
            for child in cell.children() {
                walk(child, &cell_style, depth + 1, b);
            }
            if !inline_row {
                b.flush();
            }
        }
        b.flush();
    }
    // Content of a table outside its rows (sloppy markup).
    for child in table.children() {
        if let Node::Element(e) = child.value()
            && !matches!(
                e.name(),
                "tr" | "thead" | "tbody" | "tfoot" | "caption" | "colgroup" | "col"
            )
        {
            walk(child, style, depth + 1, b);
        }
    }
    b.flush();
}

/// Emit a `pre`-like element as a [`BodyBlock::Preformatted`]; `false` when
/// it holds no text.
fn push_preformatted(node: NodeRef<'_>, keep_whitespace: bool, b: &mut Builder) -> bool {
    let text = preformatted_text(node, keep_whitespace);
    if text.trim().is_empty() {
        return false;
    }
    b.flush();
    if b.quote_depth > 0 {
        let depth = b.quote_depth;
        let mut attrs = b.base_attrs();
        attrs.pull_quote = !attrs.history;
        b.blocks.push(
            BodyBlock::Quote {
                depth,
                spans: vec![TextSpan {
                    text,
                    code: true,
                    ..Default::default()
                }],
            }
            .styled(attrs),
        );
    } else {
        b.push_block(BodyBlock::Preformatted { text });
    }
    true
}

// ---------------------------------------------------------------------------
// Links, buttons, images
// ---------------------------------------------------------------------------

/// Whether an `<a>` is a call-to-action drawn as a button (R14): its own
/// style (or its lone parent cell's) gives it a background or border with
/// padding or rounded corners, or it says `role=button`.
fn is_button(node: NodeRef<'_>, element: &scraper::node::Element, label: &str) -> bool {
    if label.is_empty() || label.chars().count() > BUTTON_MAX_CHARS || label.contains('\n') {
        return false;
    }
    if element
        .attr("role")
        .is_some_and(|r| r.eq_ignore_ascii_case("button"))
    {
        return true;
    }
    let own = css::parse(element.attr("style").unwrap_or(""));
    if (own.background || own.border) && (own.padding || own.radius || own.inline_block) {
        return true;
    }
    // A link alone in a coloured, padded or rounded cell.
    let mut current = node.parent();
    for _ in 0..3 {
        let Some(parent) = current else {
            break;
        };
        if let Node::Element(e) = parent.value() {
            let css = css::parse(e.attr("style").unwrap_or(""));
            let filled = css.background || css.border || e.attr("bgcolor").is_some();
            let shaped = css.radius || css.padding;
            if matches!(e.name(), "td" | "th" | "div" | "span" | "p") && filled && shaped {
                return visible_text(parent, 200) == label;
            }
            if matches!(e.name(), "td" | "th" | "table" | "body") {
                break;
            }
        }
        current = parent.parent();
    }
    false
}

fn handle_image(element: &scraper::node::Element, style: &Style, b: &mut Builder) {
    let style_attr = element.attr("style").unwrap_or("");
    let width = dimension(element, style_attr, "width");
    let height = dimension(element, style_attr, "height");
    let raw_src = element.attr("src").unwrap_or("").trim();
    let lower = raw_src.to_ascii_lowercase();
    let remote =
        lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("//");
    if remote {
        b.blocked_remote_images += 1;
    }
    // Tracking pixels and spacers vanish.
    if width.is_some_and(|w| w <= 2) || height.is_some_and(|h| h <= 2) {
        return;
    }
    let mut alt = String::new();
    for c in element.attr("alt").unwrap_or("").chars() {
        if !c.is_control() && !is_invisible(c) {
            alt.push(c);
        }
    }
    let alt = alt.split_whitespace().collect::<Vec<_>>().join(" ");
    let alt: String = alt.chars().take(300).collect();
    let source = if remote {
        sanitize_url(raw_src).map_or(ImageSource::Unknown, |url| ImageSource::Remote { url })
    } else if lower.starts_with("cid:") {
        let id = raw_src[4..]
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>');
        if id.is_empty() || id.len() > 512 || id.chars().any(char::is_control) {
            ImageSource::Unknown
        } else {
            ImageSource::Inline {
                content_id: id.to_owned(),
            }
        }
    } else {
        ImageSource::Unknown
    };
    let icon = is_icon_image(element);
    if icon {
        // R19: icons read as their alt text; status icons as a mark.
        if alt.is_empty() {
            return;
        }
        let mut icon_style = style.clone();
        let text = match status_glyph(&alt) {
            Some(glyph) if alt.chars().count() > 1 => {
                icon_style.bold = true;
                format!("{glyph} {}", alt.to_lowercase())
            }
            _ => alt,
        };
        let linked = icon_style.link.is_some();
        if linked && b.last_icon_link_pending() {
            // Social icons in a row: "Facebook · Instagram · …".
            if let Some(last) = b.spans.last_mut()
                && last.link.is_none()
                && last.text.trim().is_empty()
            {
                last.text = " · ".into();
            } else {
                b.spans.push(TextSpan::plain(" · "));
            }
        } else if !b.at_line_start() {
            b.gap(" ");
        }
        b.push_span(text, &icon_style);
        b.last_icon_link = linked;
        return;
    }
    // Undescribed remote images that lead nowhere are layout decoration.
    if alt.is_empty() && style.link.is_none() && !matches!(source, ImageSource::Inline { .. }) {
        return;
    }
    b.flush();
    b.push_block(BodyBlock::Image(Box::new(ImageBlock {
        alt,
        source,
        link: style.link.clone(),
        width,
        height,
    })));
}

impl Builder {
    /// The last visible thing pushed is an icon link (whitespace may
    /// follow it).
    fn last_icon_link_pending(&self) -> bool {
        self.last_icon_link
    }
}

/// Outlook's reply header ("From: … Sent: …") under a top border.
fn is_outlook_separator(node: NodeRef<'_>, element: &scraper::node::Element, css: &Css) -> bool {
    if element.id().is_some_and(|id| {
        id.eq_ignore_ascii_case("divRplyFwdMsg") || id.eq_ignore_ascii_case("appendonsend")
    }) {
        return true;
    }
    if !css.border_top {
        return false;
    }
    let text = visible_text(node, 400);
    text.starts_with("From:") && (text.contains("Sent:") || text.contains("Date:"))
}

/// The reply-container classes of the common clients.
fn is_reply_container(element: &scraper::node::Element) -> bool {
    has_class(element, "gmail_quote")
        || has_class(element, "gmail_quote_container")
        || has_class(element, "moz-cite-prefix")
        || has_class(element, "yahoo_quoted")
        || has_class(element, "protonmail_quote")
}

fn is_signature_container(element: &scraper::node::Element) -> bool {
    has_class(element, "gmail_signature")
        || has_class(element, "moz-signature")
        || element
            .attr("data-smartmail")
            .is_some_and(|v| v == "gmail_signature")
        || element.id().is_some_and(|id| {
            id.eq_ignore_ascii_case("signature") || id.eq_ignore_ascii_case("Signature")
        })
}

/// The bullet or number span Outlook puts in front of a `mso-list`
/// paragraph: `(skip it, ordinal)`.
fn mso_marker(child: NodeRef<'_>) -> Option<Option<u32>> {
    let Node::Element(e) = child.value() else {
        return None;
    };
    if e.name() != "span" {
        return None;
    }
    let css = css::parse(e.attr("style").unwrap_or(""));
    let text = visible_text(child, 32);
    let marker = text.trim();
    let number = marker
        .trim_end_matches(['.', ')'])
        .parse::<u32>()
        .ok()
        .filter(|_| marker.ends_with(['.', ')']));
    let bullet = matches!(marker, "·" | "•" | "o" | "§" | "▪" | "-" | "–" | "Ø" | "ü");
    (css.symbol_font || bullet || number.is_some()).then_some(number)
}

pub(super) fn walk(node: NodeRef<'_>, style: &Style, depth: usize, b: &mut Builder) {
    match node.value() {
        Node::Text(text) => b.push_text(text, style),
        Node::Element(element) => {
            let name = element.name().to_ascii_lowercase();
            let name = name.as_str();
            let css = css::parse(element.attr("style").unwrap_or(""));
            if is_dropped(name) || is_hidden(element, &css) {
                return;
            }
            if depth > MAX_DEPTH {
                let mut text = String::new();
                collect_text(node, &mut text);
                b.push_text(&text, style);
                return;
            }
            match name {
                "br" => {
                    b.line_break();
                    return;
                }
                "hr" => {
                    b.flush();
                    b.push_block(BodyBlock::Rule);
                    return;
                }
                "img" => {
                    handle_image(element, style, b);
                    return;
                }
                "pre" => {
                    push_preformatted(node, true, b);
                    return;
                }
                "sup" | "sub" => {
                    let mut text = String::new();
                    collect_text(node, &mut text);
                    let text = text.trim();
                    let digits = !text.is_empty() && text.chars().all(|c| c.is_ascii_digit());
                    let cents = name == "sup"
                        && digits
                        && text.len() == 2
                        && b.spans.last().is_some_and(|last| {
                            let token = last.text.rsplit(char::is_whitespace).next().unwrap_or("");
                            token.ends_with(|c: char| c.is_ascii_digit())
                                && token.chars().any(|c| "$€£¥₹".contains(c))
                        });
                    let shown = if cents {
                        format!(".{text}")
                    } else if digits && text.len() <= 4 {
                        text.chars()
                            .map(|c| {
                                let d = c.to_digit(10).unwrap_or(0) as usize;
                                if name == "sup" {
                                    ['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'][d]
                                } else {
                                    ['₀', '₁', '₂', '₃', '₄', '₅', '₆', '₇', '₈', '₉'][d]
                                }
                            })
                            .collect()
                    } else {
                        text.to_owned()
                    };
                    if !shown.is_empty() {
                        b.push_span(shown, style);
                    }
                    return;
                }
                "table" => {
                    if is_data_table(node, element) {
                        let table = convert_data_table(node, style, depth, b);
                        if !table.rows.is_empty() || !table.header.is_empty() {
                            b.flush();
                            b.push_block(BodyBlock::Table(Box::new(table)));
                        }
                    } else {
                        walk_layout_table(node, style, depth, b);
                    }
                    return;
                }
                _ => {}
            }

            // White-space-preserving and monospace blocks (R5).
            let blockish = is_block(name) || matches!(name, "td" | "th") || css.display_block;
            if (css.pre && !matches!(name, "table" | "tr" | "ul" | "ol")
                || (css.mono && blockish && !has_block_content_except_br(node) && has_br(node)))
                && push_preformatted(node, css.pre, b)
            {
                return;
            }

            let mut child_style = style.clone();
            child_style.with_css(&css);
            if name == "font" {
                if let Some(px) = element.attr("size").and_then(css::font_tag_size) {
                    child_style.font_px = Some(px);
                    child_style.small = px <= 12.5;
                }
                if let Some(color) = element.attr("color")
                    && css::is_grey(&color.to_ascii_lowercase())
                {
                    child_style.muted = true;
                }
            }
            if let Some(dir) = element.attr("dir") {
                if dir.eq_ignore_ascii_case("rtl") {
                    child_style.rtl = Some(true);
                } else if dir.eq_ignore_ascii_case("ltr") {
                    child_style.rtl = Some(false);
                }
            }

            // Outlook reply history: everything from here on.
            if matches!(name, "div" | "p" | "hr") && is_outlook_separator(node, element, &css) {
                b.flush();
                b.history_rest = true;
            }

            let block = blockish || matches!(name, "td" | "th");
            if block {
                b.flush();
            }
            let saved_kind = b.kind;
            let saved_quote = b.quote_depth;
            let saved_reply = b.quote_reply;
            let saved_history = b.history;
            let saved_signature = b.signature;
            let mut skip_first: Option<usize> = None;
            match name {
                "b" | "strong" | "dt" => child_style.bold = true,
                "i" | "em" | "cite" | "var" | "dfn" => child_style.italic = true,
                "u" | "ins" => child_style.underline = true,
                "s" | "strike" | "del" => child_style.strikethrough = true,
                "code" | "kbd" | "samp" | "tt" => child_style.code = true,
                "small" => {
                    child_style.small = true;
                    child_style.font_px =
                        Some(child_style.font_px.unwrap_or(DEFAULT_FONT_PX) * 0.8);
                }
                "big" => {
                    child_style.font_px = Some(child_style.font_px.unwrap_or(DEFAULT_FONT_PX) * 1.2)
                }
                "a" => {
                    child_style.link = element.attr("href").and_then(sanitize_url);
                    child_style.underline = false;
                    if let Some(link) = &child_style.link {
                        let label = visible_text(node, 400);
                        let has_image = node
                            .descendants()
                            .any(|d| matches!(d.value(), Node::Element(e) if e.name() == "img"));
                        if !has_image && is_button(node, element, &label) {
                            b.flush();
                            b.push_block(BodyBlock::Button {
                                label,
                                link: link.clone(),
                            });
                            return;
                        }
                    }
                }
                "h1" => b.kind = BlockKind::Heading(1),
                "h2" => b.kind = BlockKind::Heading(2),
                "h3" => b.kind = BlockKind::Heading(3),
                "h4" => b.kind = BlockKind::Heading(4),
                "h5" => b.kind = BlockKind::Heading(5),
                "h6" => b.kind = BlockKind::Heading(6),
                "blockquote" => {
                    let reply = b.history
                        || b.history_rest
                        || element
                            .attr("type")
                            .is_some_and(|t| t.eq_ignore_ascii_case("cite"))
                        || is_reply_container(element)
                        || b.last_block_is_attribution();
                    if reply && b.last_block_is_attribution() {
                        b.mark_last_history();
                    }
                    b.quote_depth = (b.quote_depth + 1).min(MAX_QUOTE_DEPTH);
                    b.quote_reply = reply || (saved_quote > 0 && saved_reply);
                }
                "ul" | "ol" => {
                    let start = element
                        .attr("start")
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .unwrap_or(1);
                    b.lists.push(ListState {
                        ordered: name == "ol",
                        next: start,
                        emitted: false,
                    });
                }
                "li" => {
                    let depth = b.lists.len().clamp(1, 16) as u8;
                    let ordinal = b.lists.last_mut().and_then(|list| {
                        list.emitted = false;
                        list.ordered.then(|| {
                            let n = list.next;
                            list.next = list.next.saturating_add(1);
                            n
                        })
                    });
                    if b.lists.is_empty() {
                        b.lists.push(ListState {
                            ordered: false,
                            next: 1,
                            emitted: false,
                        });
                    }
                    b.kind = BlockKind::ListItem { depth, ordinal };
                }
                "p" | "div" if css.mso_list.is_some() => {
                    // R16: Outlook's fake bullets are list items.
                    let first_element = node.children().enumerate().find(|(_, c)| {
                        matches!(c.value(), Node::Element(_))
                            || matches!(c.value(), Node::Text(t) if !t.trim().is_empty())
                    });
                    let mut ordinal = None;
                    if let Some((index, child)) = first_element
                        && let Some(number) = mso_marker(child)
                    {
                        skip_first = Some(index);
                        ordinal = number;
                    }
                    b.kind = BlockKind::ListItem {
                        depth: css.mso_list.unwrap_or(1),
                        ordinal,
                    };
                    b.lists.push(ListState {
                        ordered: ordinal.is_some(),
                        next: 1,
                        emitted: false,
                    });
                }
                _ => {}
            }
            if matches!(name, "div" | "blockquote" | "span" | "section") {
                if is_reply_container(element) {
                    let forwarded = visible_text(node, 80)
                        .to_lowercase()
                        .trim_start_matches('-')
                        .trim_start()
                        .starts_with("forwarded message");
                    if !forwarded {
                        if b.last_block_is_attribution() {
                            b.mark_last_history();
                        }
                        b.history = true;
                    }
                }
                if is_signature_container(element) && !b.history {
                    b.flush();
                    b.signature = true;
                }
            }
            let separate = css.display_block && !block;
            if separate {
                b.flush();
            } else if css.inline_block {
                b.gap(" ");
            }
            for (index, child) in node.children().enumerate() {
                if skip_first == Some(index) {
                    continue;
                }
                walk(child, &child_style, depth + 1, b);
            }
            if block || separate {
                b.flush();
            } else if css.inline_block {
                b.gap(" ");
            }
            match name {
                "ul" | "ol" => {
                    b.lists.pop();
                }
                "p" | "div" if css.mso_list.is_some() => {
                    b.lists.pop();
                }
                "td" | "th" => b.gap(" "),
                _ => {}
            }
            b.kind = saved_kind;
            b.quote_depth = saved_quote;
            b.quote_reply = saved_reply;
            b.history = saved_history;
            b.signature = saved_signature;
        }
        Node::Document | Node::Fragment => {
            for child in node.children() {
                walk(child, style, depth + 1, b);
            }
        }
        // Comments (including conditional comments), doctype, PIs: dropped.
        _ => {}
    }
}

fn has_br(node: NodeRef<'_>) -> bool {
    node.descendants()
        .take(TABLE_SCAN_NODES)
        .any(|d| matches!(d.value(), Node::Element(e) if e.name() == "br"))
}

fn has_block_content_except_br(node: NodeRef<'_>) -> bool {
    node.descendants()
        .skip(1)
        .take(TABLE_SCAN_NODES)
        .any(|d| match d.value() {
            Node::Element(e) => is_block(e.name()) || matches!(e.name(), "td" | "img"),
            _ => false,
        })
}

/// Merge runs that the walk split for no visible reason and drop what
/// carries nothing.
/// Drop a " · " separator left dangling at either end of a block (a row
/// of inline cells whose last cell became a block of its own).
fn trim_separators(spans: &mut Vec<TextSpan>) {
    let dangling = |text: &str| text.trim().is_empty() || text.trim() == "·";
    while spans
        .last()
        .is_some_and(|s| s.link.is_none() && dangling(&s.text))
    {
        spans.pop();
    }
    while spans
        .first()
        .is_some_and(|s| s.link.is_none() && dangling(&s.text))
    {
        spans.remove(0);
    }
    if let Some(last) = spans.last_mut().filter(|s| s.link.is_none()) {
        let trimmed = last.text.trim_end().trim_end_matches('·').trim_end().len();
        last.text.truncate(trimmed);
    }
}

pub(super) fn tidy(mut body: RenderedBody) -> RenderedBody {
    for block in &mut body.blocks {
        let spans = match block {
            BodyBlock::Styled { inner, .. } => match inner.as_mut() {
                BodyBlock::Paragraph { spans } => spans,
                _ => continue,
            },
            BodyBlock::Paragraph { spans } => spans,
            _ => continue,
        };
        trim_separators(spans);
    }
    body.blocks.retain(|block| match block.parts().1 {
        BodyBlock::Paragraph { spans } | BodyBlock::Heading { spans, .. } => {
            spans.iter().any(|s| !s.text.trim().is_empty())
        }
        _ => true,
    });
    body
}

pub(super) fn default_style() -> Style {
    Style::default()
}
