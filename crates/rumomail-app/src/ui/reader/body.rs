//! Message bodies: from the sanitised block model to ready-to-draw text.
//!
//! [`PreparedBody::new`] runs once per message on the background executor
//! when a thread is loaded: it flattens every block's spans into one string
//! with style and link ranges, shortens raw URLs to readable labels, drops
//! empty blocks, merges runs of images and buttons into one row, and works
//! out which runs of reply history fold away. [`render_body_row`] and
//! [`render_prepared`] only turn that into elements.
//!
//! **Reading layout (R2, R18).** Text is set at 15/24 in a column at most
//! [`READING_MEASURE`] wide (at most about 80 characters), code at 13. The space
//! above a block depends on its kind ([`PreparedBody::space_before`]).
//!
//! **Security.** Nothing here interprets HTML, fetches anything or follows
//! a link by itself. Text comes from `MailService::render_body_with`; a link
//! is opened only by an explicit click (or the `w` picker) and only when
//! [`is_safe_link`] accepts its scheme. Remote images are never loaded:
//! they are placeholders (decision D2 is open). Inline `cid:` images are
//! drawn once [`super::inline_images`] has decoded the message's own part
//! (R7); until then, or if that fails, they are placeholders too.
//!
//! **Links (R3, R15).** A raw URL reads as host and trimmed path of where
//! it really goes (tracking redirects are decoded locally), kept on one
//! line. A click opens the link as written; the `w` picker also offers the
//! decoded destination. The hover text names the real host and holds the
//! full link. A redirector that is not a well-known one is named next to
//! a label that shows the destination, and a link whose text names another
//! site than the real destination carries a warning badge with the real
//! host ([`rumomail_core::links::link_mismatch`]).

use super::inline_images::{InlinePicture, InlinePictures, InlineState};
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::{self, Accessible as _};
use crate::ui::components::{Button, Icon, IconName, tooltip};
use gpui::{
    AnyElement, App, ClickEvent, FontStyle, FontWeight, HighlightStyle, InteractiveText, Pixels,
    Role, SharedString, StrikethroughStyle, StyledText, UnderlineStyle, Window, div, prelude::*,
    px, relative,
};
use rumomail_core::links;
use rumomail_core::{
    BlockAttrs, BodyBlock, CellAlign, ImageSource, RenderedBody, TableBlock, TextSpan,
};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

/// The widest a body's text column gets (R2): at most about 80 characters
/// of 15 px text (the system font averages about 6.6 px a character). The
/// message card stays full width; the column is left-aligned.
pub const READING_MEASURE: Pixels = px(520.);
/// Tables, code and pictures may use more width than prose: they are read
/// by column or by line, not as running text.
pub const WIDE_MEASURE: Pixels = px(760.);
/// Body text: size and line height (R2).
pub const BODY_SIZE: Pixels = px(15.);
pub const BODY_LINE: Pixels = px(24.);
/// Code and preformatted text.
pub const CODE_SIZE: Pixels = px(13.);
pub const CODE_LINE: Pixels = px(20.);
/// Fine print and signatures.
pub const SMALL_SIZE: Pixels = px(13.);
pub const SMALL_LINE: Pixels = px(20.);

/// The longest a shortened link label gets, in characters (and about
/// 0.6 em per character of width): well inside one line of the reading
/// measure, so a label never wraps (R3).
pub const LINK_LABEL_CHARS: usize = 46;

/// Word joiner: glues the characters around it so a line never breaks
/// there. Invisible, zero width.
const WORD_JOINER: char = '\u{2060}';

/// A shortened link label that the line breaker cannot split: spaces become
/// no-break spaces, hyphens no-break hyphens, and a word joiner follows
/// every other character after which a line may break (`/`, `?`, `=`,
/// ideographs …). (R3) A label is at most [`LINK_LABEL_CHARS`] long, so it
/// always fits on one line; this keeps it from starting at the end of one
/// line and finishing on the next.
pub fn unbreakable(label: &str) -> String {
    let mut out = String::with_capacity(label.len() + 16);
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' => out.push('\u{00A0}'),
            '-' => out.push('\u{2011}'),
            _ => out.push(c),
        }
        let glue =
            (!c.is_alphanumeric() && !matches!(c, '.' | ' ' | '-' | '…')) || (c as u32) >= 0x2E80;
        if glue && chars.peek().is_some() {
            out.push(WORD_JOINER);
        }
    }
    out
}

/// The text of a label made [`unbreakable`], as written: for copying,
/// reading aloud and lists.
pub fn plain_label(text: &str) -> String {
    text.chars()
        .filter(|c| *c != WORD_JOINER)
        .map(|c| match c {
            '\u{2011}' => '-',
            '\u{00A0}' => ' ',
            other => other,
        })
        .collect()
}

/// Link targets the reader is willing to hand to the system (`tel:` only
/// comes from mail shown as designed, whose link policy checked the
/// number: `rumomail_html::link_target`).
pub fn is_safe_link(url: &str) -> bool {
    let lower = url.trim_start().to_ascii_lowercase();
    lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
}

/// The host a web address points at (`www.` dropped, lower-cased). Works on
/// full URLs and on bare `example.com/path` text. Anything before an `@` in
/// the authority is user info, not the host.
pub fn link_host(target: &str) -> Option<String> {
    let trimmed = target.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("mailto:") {
        return None;
    }
    let host = if lower.starts_with("https://") || lower.starts_with("http://") {
        links::target_host(trimmed)?
    } else if lower.contains("://") {
        return None;
    } else {
        links::target_host(&format!("https://{trimmed}"))?
    };
    let host = host.strip_prefix("www.").unwrap_or(&host).to_owned();
    let plausible = host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host
            .chars()
            .all(|c| c.is_alphanumeric() || c == '.' || c == '-');
    plausible.then_some(host)
}

/// The visible text of a link names one site and the link goes to another
/// (`paypal.com` or "Visit paypal.com today" leading to `evil.example`):
/// the classic phishing shape. File names (`CHANGELOG.md`) are not sites
/// (R15).
pub fn link_mismatch(visible: &str, url: &str) -> bool {
    links::link_mismatch(visible, url)
}

/// What hovering a link shows: where it really goes (through tracking
/// redirects, decoded locally), flagged when the text suggests another
/// site, and the full link that a click opens.
pub fn link_tooltip(visible: &str, url: &str) -> String {
    const MAX: usize = 600;
    let shorten = |text: &str| {
        let mut shown: String = text.chars().take(MAX).collect();
        if text.chars().count() > MAX {
            shown.push('…');
        }
        shown
    };
    let redirect = links::resolve_redirect(url);
    let real_host = redirect
        .as_ref()
        .and_then(|r| link_host(&r.destination))
        .or_else(|| link_host(url))
        .unwrap_or_default();
    let mut out = String::new();
    if link_mismatch(visible, url) {
        out.push_str(&format!(
            "Careful: this link goes to {real_host}, not where its text says."
        ));
        if let Some(redirect) = &redirect {
            out.push_str(&format!(" It opens {} first.", redirect.via));
        }
        out.push('\n');
    } else if let Some(redirect) = &redirect {
        if redirect.trusted {
            out.push_str(&format!(
                "Goes to {real_host} (through {}).\n",
                redirect.via
            ));
        } else {
            out.push_str(&format!(
                "Goes to {real_host} through {}, which could send you elsewhere.\n",
                redirect.via
            ));
        }
    }
    if let Some(redirect) = &redirect {
        out.push_str(&format!("{}\nLink: ", shorten(&redirect.destination)));
    }
    out.push_str(&shorten(url));
    out
}

/// Style of a run of text; colours are resolved from the theme when drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub code: bool,
    pub link: bool,
    /// The warning badge after a deceptive link (R15).
    pub warning: bool,
    /// The redirector named after a link (R3).
    pub note: bool,
}

impl RunStyle {
    fn is_plain(&self) -> bool {
        *self == RunStyle::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedLink {
    pub range: Range<usize>,
    /// What a click opens: the link as written.
    pub url: SharedString,
    pub tooltip: SharedString,
    pub mismatch: bool,
    /// The host the link really leads to (through tracking redirects).
    pub host: SharedString,
    /// Where a tracking redirect leads, decoded locally (`http(s)` only):
    /// the `w` picker offers to open it directly.
    pub destination: Option<SharedString>,
    /// The redirector a click goes through first, when it is not a
    /// well-known one that surely forwards: named next to a label that
    /// shows the destination.
    pub via: Option<SharedString>,
}

impl PreparedLink {
    fn new(range: Range<usize>, visible: &str, url: &str) -> Self {
        let redirect = links::resolve_redirect(url);
        let real = redirect
            .as_ref()
            .map_or(url, |redirect| redirect.destination.as_str());
        Self {
            tooltip: link_tooltip(visible, url).into(),
            mismatch: link_mismatch(visible, url),
            host: link_host(real)
                .or_else(|| real.strip_prefix("mailto:").map(str::to_owned))
                .unwrap_or_else(|| real.to_owned())
                .into(),
            destination: redirect
                .as_ref()
                .map(|redirect| redirect.destination.clone().into()),
            via: redirect
                .filter(|redirect| !redirect.trusted)
                .map(|redirect| redirect.via.into()),
            url: url.to_owned().into(),
            range,
        }
    }
}

/// Spans flattened to one string with style and link ranges (byte offsets
/// on character boundaries, ascending, non-overlapping).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedText {
    pub text: SharedString,
    pub runs: Vec<(Range<usize>, RunStyle)>,
    pub links: Arc<[PreparedLink]>,
}

/// Drop characters that can disguise text.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !is_hidden_control(*c)).collect()
}

impl PreparedText {
    /// Text that runs across the reading measure (paragraphs, quotes, list
    /// items): a link label that fits on a line is kept on one (R3).
    pub fn new(spans: &[TextSpan]) -> Self {
        Self::prepare(spans, true)
    }

    /// Text in large type or in a narrow column (headings, table cells),
    /// where a label must be free to wrap.
    pub fn loose(spans: &[TextSpan]) -> Self {
        Self::prepare(spans, false)
    }

    /// The text with every link label as written, without the glue that
    /// keeps it on one line: for copying.
    pub fn plain(&self) -> String {
        let mut out = String::with_capacity(self.text.len());
        let mut at = 0;
        for link in self.links.iter() {
            out.push_str(&self.text[at..link.range.start]);
            out.push_str(&plain_label(&self.text[link.range.clone()]));
            at = link.range.end;
        }
        out.push_str(&self.text[at..]);
        out
    }

    fn prepare(spans: &[TextSpan], glue: bool) -> Self {
        let mut out = String::new();
        let mut runs: Vec<(Range<usize>, RunStyle)> = Vec::new();
        let mut links: Vec<PreparedLink> = Vec::new();
        for span in spans {
            // Control characters have no business in display text; bidi
            // overrides in particular can make a link read as another one.
            let written = clean(&span.text);
            if written.is_empty() {
                continue;
            }
            let link = span.link.as_deref().filter(|url| is_safe_link(url));
            let mut style = RunStyle {
                bold: span.bold,
                italic: span.italic,
                underline: span.underline,
                strikethrough: span.strikethrough,
                code: span.code,
                link: false,
                warning: false,
                note: false,
            };
            let Some(url) = link else {
                let start = out.len();
                out.push_str(&written);
                if !style.is_plain() {
                    runs.push((start..out.len(), style));
                }
                continue;
            };
            // (R14) Space around a link is not part of it: no underline
            // runs over it and neighbouring links never touch.
            let core = written.trim();
            let lead = &written[..written.len() - written.trim_start().len()];
            let trail = &written[written.trim_end().len()..];
            // Nothing to keep apart at the start of the text.
            if !out.is_empty() {
                out.push_str(lead);
            }
            if core.is_empty() {
                out.push_str(trail);
                continue;
            }
            // (R3) A raw URL as the text reads as host and trimmed path of
            // where it really goes (through tracking redirects, decoded
            // locally), on one line; the full link is in the tooltip.
            let raw = links::label_is_url(core, url);
            let shown = if raw {
                let written = if core == url.trim() { url } else { core };
                let target = links::unwrap_redirect(written).unwrap_or_else(|| written.to_owned());
                let label = clean(&links::display_label(&target, LINK_LABEL_CHARS));
                if glue { unbreakable(&label) } else { label }
            } else if glue
                && links::label_fits(core, LINK_LABEL_CHARS)
                // Right-to-left text flows word by word (`rtl_chunks`).
                && !core.chars().any(|c| strong(c) == Strong::Rtl)
            {
                // A short label is one thing to read and to click.
                unbreakable(core)
            } else {
                core.to_owned()
            };
            let start = out.len();
            out.push_str(&shown);
            let range = start..out.len();
            style.link = true;
            runs.push((range.clone(), style));
            let prepared = PreparedLink::new(range, core, url);
            if prepared.mismatch {
                // (R15) A badge with the real host, outside the link.
                let start = out.len();
                out.push_str(&format!("\u{00A0}⚠\u{00A0}{}\u{00A0}", prepared.host));
                runs.push((
                    start..out.len(),
                    RunStyle {
                        warning: true,
                        ..RunStyle::default()
                    },
                ));
            } else if let Some(via) = &prepared.via {
                // The text shows (or names) where a redirect says it
                // leads; a click opens a redirector that is not known to
                // forward there, so it is named next to the link.
                let names_destination =
                    raw || links::domain_in_label(core).as_deref() == Some(prepared.host.as_ref());
                if names_destination {
                    let start = out.len();
                    out.push_str(&format!(" via\u{00A0}{via}"));
                    runs.push((
                        start..out.len(),
                        RunStyle {
                            note: true,
                            ..RunStyle::default()
                        },
                    ));
                }
            }
            links.push(prepared);
            out.push_str(trail);
        }
        // Trailing whitespace would only add blank lines.
        let trimmed = out.trim_end().len();
        out.truncate(trimmed);
        runs.retain_mut(|(range, _)| {
            range.end = range.end.min(trimmed);
            range.start < range.end
        });
        links.retain_mut(|link| {
            link.range.end = link.range.end.min(trimmed);
            link.range.start < link.range.end
        });
        Self {
            text: out.into(),
            runs,
            links: links.into(),
        }
    }

    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }
}

/// Invisible characters that can disguise text: C0/C1 controls other than
/// newline and tab, and the bidirectional override/isolate marks.
fn is_hidden_control(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// An image: a placeholder, or (R7) a picture decoded from the message's
/// own `cid:` attachment once [`super::inline_images`] has it. Remote
/// images are never loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedImage {
    /// What the chip says: the alt text, or "Image".
    pub label: SharedString,
    pub has_alt: bool,
    pub remote: bool,
    /// The normalised `Content-ID` of an inline (`cid:`) image.
    pub content_id: Option<SharedString>,
    pub link: Option<PreparedLink>,
    /// Declared size, capped for drawing.
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedButton {
    pub label: SharedString,
    pub link: PreparedLink,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PreparedTable {
    pub header: Vec<PreparedText>,
    pub rows: Vec<Vec<PreparedText>>,
    pub align: Vec<CellAlign>,
    /// Share of the width per column (sums to 1).
    pub widths: Vec<f32>,
    pub truncated: bool,
    /// A later piece of a long table (see [`TABLE_PIECE_ROWS`]): no header
    /// of its own, drawn straight under the piece above with the same
    /// columns.
    pub continued: bool,
}

impl Eq for PreparedTable {}

impl PreparedTable {
    fn new(table: &TableBlock) -> Self {
        let prepare = |cells: &[rumomail_core::TableCell]| -> Vec<PreparedText> {
            cells
                .iter()
                .map(|c| PreparedText::loose(&c.spans))
                .collect()
        };
        let header = prepare(&table.header);
        let rows: Vec<Vec<PreparedText>> = table.rows.iter().map(|r| prepare(r)).collect();
        let columns = rows
            .iter()
            .map(Vec::len)
            .chain(std::iter::once(header.len()))
            .max()
            .unwrap_or(0);
        // Column widths follow the longest cell, within limits, so short
        // number columns do not get half the table. Every column also pays
        // for its padding (about three characters), so a short cell such
        // as a date is not wrapped ("Dec / 01").
        const PADDING: usize = 3;
        let mut chars = vec![4 + PADDING; columns];
        for row in rows.iter().chain(std::iter::once(&header)) {
            for (column, cell) in row.iter().enumerate() {
                let longest = cell
                    .text
                    .lines()
                    .map(|l| l.chars().count())
                    .max()
                    .unwrap_or(0);
                chars[column] = chars[column].max(longest.min(40) + PADDING + 1);
            }
        }
        let total: usize = chars.iter().sum::<usize>().max(1);
        let widths = chars.iter().map(|c| *c as f32 / total as f32).collect();
        let mut align = table.align.clone();
        align.resize(columns, CellAlign::Start);
        Self {
            header,
            rows,
            align,
            widths,
            truncated: table.truncated,
            continued: false,
        }
    }

    fn texts(&self) -> impl Iterator<Item = &PreparedText> {
        self.header.iter().chain(self.rows.iter().flatten())
    }
}

/// The header of a forwarded message (R11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedForward {
    pub from: SharedString,
    pub details: SharedString,
    pub subject: Option<SharedString>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreparedBlock {
    Paragraph(PreparedText),
    Heading {
        level: u8,
        text: PreparedText,
    },
    Quote {
        depth: u8,
        text: PreparedText,
    },
    ListItem {
        depth: u8,
        /// Empty for a later paragraph of the same item (R12).
        marker: SharedString,
        text: PreparedText,
    },
    Preformatted(SharedString),
    Rule,
    /// One row of image placeholders (R6, R19): consecutive images are
    /// drawn together.
    Images(Vec<PreparedImage>),
    /// One row of call-to-action buttons (R14).
    Buttons(Vec<PreparedButton>),
    Table(Arc<PreparedTable>),
    Forwarded(PreparedForward),
}

impl PreparedBlock {
    fn texts(&self) -> Vec<&PreparedText> {
        match self {
            PreparedBlock::Paragraph(text)
            | PreparedBlock::Heading { text, .. }
            | PreparedBlock::Quote { text, .. }
            | PreparedBlock::ListItem { text, .. } => vec![text],
            PreparedBlock::Table(table) => table.texts().collect(),
            _ => Vec::new(),
        }
    }

    /// The kind, for tests that look up a block's bounds.
    pub fn kind_name(&self) -> &'static str {
        match self {
            PreparedBlock::Paragraph(_) => "paragraph",
            PreparedBlock::Heading { .. } => "heading",
            PreparedBlock::Quote { .. } => "quote",
            PreparedBlock::ListItem { .. } => "list-item",
            PreparedBlock::Preformatted(_) => "preformatted",
            PreparedBlock::Rule => "rule",
            PreparedBlock::Images(_) => "images",
            PreparedBlock::Buttons(_) => "buttons",
            PreparedBlock::Table(_) => "table",
            PreparedBlock::Forwarded(_) => "forwarded",
        }
    }

    fn is_text(&self) -> bool {
        !matches!(
            self,
            PreparedBlock::Images(_) | PreparedBlock::Rule | PreparedBlock::Buttons(_)
        )
    }
}

/// How a block is presented, from the converter's [`BlockAttrs`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockStyle {
    /// Fine print, footers, signatures: muted and smaller (R18, R10).
    pub muted: bool,
    pub small: bool,
    pub signature: bool,
    /// Reply history: folds behind "Show quoted text" (R13, R16).
    pub history: bool,
    /// A newsletter's blockquote: drawn as a quote, never folded (R13).
    pub pull_quote: bool,
    /// Right-to-left text: right-aligned, markers on the right (R8).
    pub rtl: bool,
    /// Quote bars to draw left of a non-quote block inside a quote.
    pub quote_depth: u8,
    /// Whether the converter said anything about this block (bodies from
    /// older converters fold their quotes the old way).
    pub explicit: bool,
}

impl BlockStyle {
    fn new(attrs: &BlockAttrs) -> Self {
        Self {
            muted: attrs.muted || attrs.signature,
            small: attrs.small || attrs.signature,
            signature: attrs.signature,
            history: attrs.history,
            pull_quote: attrs.pull_quote,
            rtl: attrs.rtl,
            quote_depth: attrs.quote_depth.min(5),
            explicit: *attrs != BlockAttrs::default(),
        }
    }
}

/// A run of quoted text that is hidden until asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuoteFold {
    /// Blocks covered, including a leading "On … wrote:" line.
    pub blocks: Range<usize>,
    /// Lines of text inside, for the toggle's label.
    pub lines: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedBody {
    pub blocks: Vec<PreparedBlock>,
    /// Presentation of each block (same length as `blocks`).
    pub styles: Vec<BlockStyle>,
    pub folds: Vec<QuoteFold>,
    pub blocked_remote_images: u32,
    /// Every safe link of the body in reading order (the `w` picker).
    pub links: Vec<(SharedString, PreparedLink)>,
    /// The body is mostly images that are not loaded (R6): the banner
    /// offers its first link.
    pub mostly_images: Option<PreparedLink>,
}

/// Quote runs shorter than this stay visible unless they end the message.
const FOLD_MIN_BLOCKS: usize = 3;

/// "On Tue, 3 Mar 2026, Maya wrote:" and its relatives.
fn is_attribution(text: &str) -> bool {
    let line = text.trim();
    if line.is_empty() || line.len() > 240 || line.lines().count() > 2 {
        return false;
    }
    let lower = line.to_lowercase();
    let ends = lower.ends_with("wrote:")
        || lower.ends_with("schrieb:")
        || (lower.contains(" schrieb ") && lower.ends_with(':'))
        || lower.ends_with("a écrit :")
        || lower.ends_with("a écrit:")
        || lower.ends_with("escribió:")
        || lower.ends_with("ha scritto:");
    ends || lower.starts_with("-----original message")
        || lower.starts_with("---------- forwarded message")
}

/// Whether a block is folded-away reply history: marked so by the
/// converter, or (bodies without attributes) any quote.
fn is_foldable(block: &PreparedBlock, style: &BlockStyle) -> bool {
    if style.pull_quote {
        return false;
    }
    style.history || (!style.explicit && matches!(block, PreparedBlock::Quote { .. }))
}

/// A later piece of a long table (see [`split_table`]).
fn is_table_piece(block: &PreparedBlock) -> bool {
    matches!(block, PreparedBlock::Table(table) if table.continued)
}

fn find_folds(blocks: &[PreparedBlock], styles: &[BlockStyle]) -> Vec<QuoteFold> {
    let mut folds = Vec::new();
    let mut index = 0;
    while index < blocks.len() {
        if !is_foldable(&blocks[index], &styles[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < blocks.len() && is_foldable(&blocks[index], &styles[index]) {
            index += 1;
        }
        let trailing = index == blocks.len();
        // The pieces of a long table count as the one table they are.
        let run = blocks[start..index]
            .iter()
            .filter(|block| !is_table_piece(block))
            .count();
        if run < FOLD_MIN_BLOCKS && !trailing {
            continue;
        }
        let lines = blocks[start..index]
            .iter()
            .map(|block| match block {
                PreparedBlock::Quote { text, .. }
                | PreparedBlock::Paragraph(text)
                | PreparedBlock::ListItem { text, .. }
                | PreparedBlock::Heading { text, .. } => text.text.lines().count().max(1),
                PreparedBlock::Preformatted(text) => text.lines().count().max(1),
                PreparedBlock::Table(table) => table.rows.len() + usize::from(!table.continued),
                _ => 1,
            })
            .sum();
        let with_attribution = start > 0
            && folds
                .last()
                .is_none_or(|fold: &QuoteFold| fold.blocks.end < start)
            && !styles[start - 1].history
            && matches!(&blocks[start - 1], PreparedBlock::Paragraph(text) if is_attribution(&text.text));
        folds.push(QuoteFold {
            blocks: if with_attribution { start - 1 } else { start }..index,
            lines,
        });
    }
    folds
}

/// A block longer than this is cut into several, so that no single piece of
/// text is so large that shaping it costs a frame. The reader draws blocks
/// through a virtualised list: only the pieces on screen are laid out.
pub const MAX_BLOCK_BYTES: usize = 6_000;

/// Where to cut `text` so the first piece is at most about `max` bytes:
/// after the last newline before the limit, else after the last space, else
/// at the limit (on a character boundary). `None` when it already fits.
fn cut_point(text: &str, max: usize) -> Option<usize> {
    if text.len() <= max {
        return None;
    }
    let mut limit = max;
    while !text.is_char_boundary(limit) {
        limit -= 1;
    }
    let head = &text[..limit];
    let cut = head
        .rfind('\n')
        .or_else(|| head.rfind(' '))
        .map(|at| at + 1)
        .filter(|at| *at > max / 4)
        .unwrap_or(limit);
    Some(cut.max(1))
}

impl PreparedText {
    /// Cut into pieces of at most about `max` bytes. Style runs are split
    /// with the text; a link is never cut in two (the cut moves behind it).
    pub fn split(self, max: usize) -> Vec<PreparedText> {
        if self.text.len() <= max {
            return vec![self];
        }
        let mut pieces = Vec::new();
        let full = self.text.as_ref();
        let mut start = 0;
        while start < full.len() {
            let mut end = match cut_point(&full[start..], max) {
                Some(cut) => start + cut,
                None => full.len(),
            };
            if let Some(link) = self
                .links
                .iter()
                .find(|link| link.range.start < end && end < link.range.end)
            {
                end = link.range.end;
            }
            let piece = &full[start..end];
            let trimmed = piece.trim_end().len();
            let clip = |range: &Range<usize>| -> Option<Range<usize>> {
                let from = range.start.max(start);
                let to = range.end.min(start + trimmed);
                (from < to).then(|| from - start..to - start)
            };
            let text = PreparedText {
                text: piece[..trimmed].to_owned().into(),
                runs: self
                    .runs
                    .iter()
                    .filter_map(|(range, style)| clip(range).map(|range| (range, *style)))
                    .collect(),
                links: self
                    .links
                    .iter()
                    .filter_map(|link| {
                        clip(&link.range).map(|range| PreparedLink {
                            range,
                            ..link.clone()
                        })
                    })
                    .collect::<Vec<_>>()
                    .into(),
            };
            if !text.is_blank() {
                pieces.push(text);
            }
            start = end;
        }
        pieces
    }
}

/// Most images in one row of chips: a longer run of images (a gallery) is
/// drawn as several rows, so a frame never builds thousands of chips.
pub const IMAGES_PER_ROW: usize = 32;

/// Most rows of a data table in one piece. A table is cut into pieces that
/// the reader's list draws as rows of their own (same columns, no gap), so
/// a frame lays out only the part of a long table that is on screen
/// instead of all of its (up to 200 x 8) cells.
pub const TABLE_PIECE_ROWS: usize = 12;

/// Cut a long table into pieces of at most [`TABLE_PIECE_ROWS`] rows and
/// about [`MAX_BLOCK_BYTES`] of text (at least one row each). The first
/// piece keeps the header, the last one the "shortened" note.
fn split_table(table: PreparedTable, out: &mut Vec<PreparedBlock>) {
    let PreparedTable {
        header,
        rows,
        align,
        widths,
        truncated,
        continued: _,
    } = table;
    let mut piece_rows: Vec<Vec<PreparedText>> = Vec::new();
    let mut bytes: usize = header.iter().map(|cell| cell.text.len()).sum();
    let mut header = Some(header);
    let mut push = |piece_rows: Vec<Vec<PreparedText>>, header: Option<Vec<_>>, last: bool| {
        let continued = header.is_none();
        out.push(PreparedBlock::Table(Arc::new(PreparedTable {
            header: header.unwrap_or_default(),
            rows: piece_rows,
            align: align.clone(),
            widths: widths.clone(),
            truncated: truncated && last,
            continued,
        })));
    };
    let total = rows.len();
    for (index, row) in rows.into_iter().enumerate() {
        let row_bytes: usize = row.iter().map(|cell| cell.text.len()).sum();
        if !piece_rows.is_empty()
            && (piece_rows.len() >= TABLE_PIECE_ROWS || bytes + row_bytes > MAX_BLOCK_BYTES)
        {
            push(std::mem::take(&mut piece_rows), header.take(), false);
            bytes = 0;
        }
        bytes += row_bytes;
        piece_rows.push(row);
        if index + 1 == total {
            push(std::mem::take(&mut piece_rows), header.take(), true);
        }
    }
}

/// Push `block`, cut into several blocks of the same kind when its text is
/// longer than [`MAX_BLOCK_BYTES`] (a table also when it has more rows than
/// [`TABLE_PIECE_ROWS`]).
fn split_long_block(block: PreparedBlock, out: &mut Vec<PreparedBlock>) {
    match block {
        PreparedBlock::Table(table)
            if table.rows.len() > TABLE_PIECE_ROWS
                || (table.rows.len() > 1
                    && table.texts().map(|cell| cell.text.len()).sum::<usize>()
                        > MAX_BLOCK_BYTES) =>
        {
            split_table(Arc::unwrap_or_clone(table), out);
        }
        PreparedBlock::Paragraph(text) if text.text.len() > MAX_BLOCK_BYTES => {
            out.extend(
                text.split(MAX_BLOCK_BYTES)
                    .into_iter()
                    .map(PreparedBlock::Paragraph),
            );
        }
        PreparedBlock::Quote { depth, text } if text.text.len() > MAX_BLOCK_BYTES => {
            out.extend(
                text.split(MAX_BLOCK_BYTES)
                    .into_iter()
                    .map(|text| PreparedBlock::Quote { depth, text }),
            );
        }
        PreparedBlock::ListItem {
            depth,
            marker,
            text,
        } if text.text.len() > MAX_BLOCK_BYTES => {
            // Only the first piece carries the marker.
            for (n, text) in text.split(MAX_BLOCK_BYTES).into_iter().enumerate() {
                out.push(PreparedBlock::ListItem {
                    depth,
                    marker: if n == 0 { marker.clone() } else { "".into() },
                    text,
                });
            }
        }
        PreparedBlock::Preformatted(text) if text.len() > MAX_BLOCK_BYTES => {
            let mut rest = text.as_ref();
            while let Some(cut) = cut_point(rest, MAX_BLOCK_BYTES) {
                let piece = rest[..cut].trim_end_matches('\n');
                if !piece.trim().is_empty() {
                    out.push(PreparedBlock::Preformatted(piece.to_owned().into()));
                }
                rest = &rest[cut..];
            }
            if !rest.trim().is_empty() {
                out.push(PreparedBlock::Preformatted(rest.to_owned().into()));
            }
        }
        other => out.push(other),
    }
}

/// One drawable row of a body: a block, or the toggle that stands in for
/// (or precedes) a folded run of quoted text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BodyRow {
    /// Index into [`PreparedBody::blocks`].
    Block(usize),
    /// Index into [`PreparedBody::folds`].
    Fold(usize),
}

fn prepare_image(image: &rumomail_core::ImageBlock) -> PreparedImage {
    let alt = clean(&image.alt);
    let alt = alt.split_whitespace().collect::<Vec<_>>().join(" ");
    let label: String = if alt.is_empty() {
        "Image".into()
    } else if alt.chars().count() > 60 {
        alt.chars().take(59).chain(std::iter::once('…')).collect()
    } else {
        alt.clone()
    };
    let link = image
        .link
        .as_deref()
        .filter(|url| is_safe_link(url))
        .map(|url| PreparedLink::new(0..0, &alt, url));
    PreparedImage {
        label: label.into(),
        has_alt: !alt.is_empty(),
        remote: matches!(image.source, ImageSource::Remote { .. }),
        content_id: match &image.source {
            ImageSource::Inline { content_id } => {
                Some(super::inline_images::normalize_cid(content_id).into())
            }
            _ => None,
        },
        link,
        width: image.width,
        height: image.height,
    }
}

impl PreparedBody {
    /// The rows to draw, top to bottom. Folded quote runs are replaced by
    /// their toggle unless `show_quotes`.
    pub fn rows(&self, show_quotes: bool) -> Vec<BodyRow> {
        let mut rows = Vec::with_capacity(self.blocks.len() + self.folds.len());
        let mut folds = self.folds.iter().enumerate().peekable();
        let mut index = 0;
        while index < self.blocks.len() {
            if let Some((fold_ix, fold)) = folds.peek().copied()
                && fold.blocks.start == index
            {
                folds.next();
                rows.push(BodyRow::Fold(fold_ix));
                if !show_quotes {
                    index = fold.blocks.end;
                    continue;
                }
            }
            rows.push(BodyRow::Block(index));
            index += 1;
        }
        rows
    }

    pub fn new(body: &RenderedBody) -> Self {
        let mut blocks: Vec<PreparedBlock> = Vec::with_capacity(body.blocks.len());
        let mut styles: Vec<BlockStyle> = Vec::with_capacity(body.blocks.len());
        for block in &body.blocks {
            let (attrs, block) = block.parts();
            let style = BlockStyle::new(&attrs);
            let prepared = match block {
                BodyBlock::Paragraph { spans } => {
                    PreparedBlock::Paragraph(PreparedText::new(spans))
                }
                BodyBlock::Heading { level, spans } => PreparedBlock::Heading {
                    level: (*level).clamp(1, 6),
                    text: PreparedText::loose(spans),
                },
                BodyBlock::Quote { depth, spans } => PreparedBlock::Quote {
                    depth: (*depth).max(1),
                    text: PreparedText::new(spans),
                },
                BodyBlock::ListItem {
                    depth,
                    ordinal,
                    spans,
                } => PreparedBlock::ListItem {
                    depth: (*depth).max(1),
                    marker: match ordinal {
                        _ if attrs.continuation => "".into(),
                        Some(n) => format!("{n}.").into(),
                        None => "•".into(),
                    },
                    text: PreparedText::new(spans),
                },
                BodyBlock::Preformatted { text } => {
                    PreparedBlock::Preformatted(clean(text).trim_end().to_owned().into())
                }
                BodyBlock::Rule => PreparedBlock::Rule,
                BodyBlock::ImagePlaceholder { alt } => {
                    PreparedBlock::Images(vec![prepare_image(&rumomail_core::ImageBlock {
                        alt: alt.clone(),
                        ..Default::default()
                    })])
                }
                BodyBlock::Image(image) => PreparedBlock::Images(vec![prepare_image(image)]),
                BodyBlock::Button { label, link } => {
                    let label = clean(label).trim().to_owned();
                    if is_safe_link(link) && !label.is_empty() {
                        PreparedBlock::Buttons(vec![PreparedButton {
                            link: PreparedLink::new(0..0, &label, link),
                            label: label.into(),
                        }])
                    } else {
                        PreparedBlock::Paragraph(PreparedText::new(&[TextSpan::plain(label)]))
                    }
                }
                BodyBlock::Table(table) => {
                    let table = PreparedTable::new(table);
                    if table.texts().all(PreparedText::is_blank) {
                        continue;
                    }
                    PreparedBlock::Table(Arc::new(table))
                }
                BodyBlock::Forwarded(header) => {
                    let mut details = Vec::new();
                    if let Some(date) = header.date.as_deref() {
                        details.push(clean(date));
                    }
                    if let Some(to) = header.to.as_deref() {
                        details.push(format!("to {}", clean(to)));
                    }
                    PreparedBlock::Forwarded(PreparedForward {
                        from: clean(&header.from).into(),
                        details: details.join(" · ").into(),
                        subject: header.subject.as_deref().map(|s| clean(s).into()),
                    })
                }
                other => PreparedBlock::Paragraph(PreparedText::new(&[TextSpan::plain(
                    other.plain_text(),
                )])),
            };
            let blank = match &prepared {
                PreparedBlock::Paragraph(text) | PreparedBlock::Heading { text, .. } => {
                    text.is_blank()
                }
                PreparedBlock::Quote { text, .. } | PreparedBlock::ListItem { text, .. } => {
                    text.is_blank()
                }
                PreparedBlock::Preformatted(text) => text.trim().is_empty(),
                _ => false,
            };
            if blank {
                continue;
            }
            // Consecutive images and buttons share one row (up to a
            // screenful: a list row is laid out whole).
            match (blocks.last_mut(), prepared) {
                (Some(PreparedBlock::Images(row)), PreparedBlock::Images(more))
                    if styles.last() == Some(&style) && row.len() < IMAGES_PER_ROW =>
                {
                    row.extend(more);
                }
                (Some(PreparedBlock::Buttons(row)), PreparedBlock::Buttons(more))
                    if styles.last() == Some(&style) && row.len() < 6 =>
                {
                    row.extend(more);
                }
                (_, prepared) => {
                    let before = blocks.len();
                    split_long_block(prepared, &mut blocks);
                    styles.resize(blocks.len().max(before), style);
                }
            }
        }
        debug_assert_eq!(blocks.len(), styles.len());
        let folds = find_folds(&blocks, &styles);
        let mut links = Vec::new();
        for block in &blocks {
            match block {
                PreparedBlock::Images(images) => {
                    for image in images {
                        if let Some(link) = &image.link {
                            links.push((image.label.clone(), link.clone()));
                        }
                    }
                }
                PreparedBlock::Buttons(buttons) => {
                    for button in buttons {
                        links.push((button.label.clone(), button.link.clone()));
                    }
                }
                other => {
                    for text in other.texts() {
                        for link in text.links.iter() {
                            let visible: SharedString =
                                plain_label(&text.text[link.range.clone()]).into();
                            links.push((visible, link.clone()));
                        }
                    }
                }
            }
        }
        let images: usize = blocks
            .iter()
            .map(|b| match b {
                PreparedBlock::Images(images) => images.len(),
                _ => 0,
            })
            .sum();
        let text_blocks = blocks
            .iter()
            .filter(|b| b.is_text() && !is_table_piece(b))
            .count();
        let mostly_images = (images >= 2 && text_blocks < 2)
            .then(|| links.first().map(|(_, link)| link.clone()))
            .flatten();
        Self {
            blocks,
            styles,
            folds,
            blocked_remote_images: body.blocked_remote_images,
            links,
            mostly_images,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Presentation of block `index`.
    pub fn style(&self, index: usize) -> BlockStyle {
        self.styles.get(index).copied().unwrap_or_default()
    }

    /// The space above block `index` (R18): blocks of one list sit close,
    /// headings get room above and stay with what follows, paragraphs are
    /// apart.
    pub fn space_before(&self, index: usize) -> Pixels {
        if index == 0 {
            return px(0.);
        }
        let (Some(prev), Some(cur)) = (self.blocks.get(index - 1), self.blocks.get(index)) else {
            return px(0.);
        };
        let (prev_style, cur_style) = (self.style(index - 1), self.style(index));
        let quoted = |block: &PreparedBlock, style: &BlockStyle| {
            matches!(block, PreparedBlock::Quote { .. }) || style.quote_depth > 0
        };
        match (prev, cur) {
            // The pieces of one long table join up; a long run of images
            // wraps on as if it were one row.
            (PreparedBlock::Table(_), PreparedBlock::Table(table)) if table.continued => px(0.),
            (PreparedBlock::Images(_), PreparedBlock::Images(_)) if prev_style == cur_style => {
                space::S1_5
            }
            (_, PreparedBlock::Heading { level, .. }) if *level <= 3 => px(20.),
            (PreparedBlock::Heading { .. }, _) => px(8.),
            (PreparedBlock::ListItem { .. }, PreparedBlock::ListItem { .. }) => px(4.),
            _ if quoted(prev, &prev_style) && quoted(cur, &cur_style) => px(8.),
            _ if prev_style.small && cur_style.small => px(4.),
            _ => px(12.),
        }
    }

    /// The bytes of text a row lays out when it is drawn: the measure of
    /// the work a list row costs a frame (the reader keeps every row small,
    /// see [`MAX_BLOCK_BYTES`] and [`TABLE_PIECE_ROWS`]).
    pub fn row_text_bytes(&self, row: BodyRow) -> usize {
        let BodyRow::Block(index) = row else {
            return 0;
        };
        match self.blocks.get(index) {
            Some(PreparedBlock::Preformatted(text)) => text.len(),
            Some(PreparedBlock::Images(images)) => images.iter().map(|i| i.label.len()).sum(),
            Some(PreparedBlock::Buttons(buttons)) => buttons.iter().map(|b| b.label.len()).sum(),
            Some(PreparedBlock::Forwarded(header)) => {
                header.from.len()
                    + header.details.len()
                    + header.subject.as_ref().map_or(0, |s| s.len())
            }
            Some(block) => block.texts().iter().map(|text| text.text.len()).sum(),
            None => 0,
        }
    }

    /// The text as the user reads it with quotes shown, one block per line
    /// (copying a message).
    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            match block {
                PreparedBlock::Paragraph(text) | PreparedBlock::Heading { text, .. } => {
                    out.push_str(&text.plain());
                }
                PreparedBlock::Quote { depth, text } => {
                    for line in text.plain().lines() {
                        out.push_str(&">".repeat(usize::from(*depth)));
                        out.push(' ');
                        out.push_str(line);
                        out.push('\n');
                    }
                    continue;
                }
                PreparedBlock::ListItem { marker, text, .. } => {
                    if marker.is_empty() {
                        out.push_str("  ");
                    } else {
                        out.push_str(marker);
                        out.push(' ');
                    }
                    out.push_str(&text.plain());
                }
                PreparedBlock::Preformatted(text) => out.push_str(text),
                PreparedBlock::Rule => out.push_str("---"),
                PreparedBlock::Images(_) => continue,
                PreparedBlock::Buttons(buttons) => {
                    let labels: Vec<&str> = buttons.iter().map(|b| b.label.as_ref()).collect();
                    out.push_str(&labels.join(" · "));
                }
                PreparedBlock::Table(table) => {
                    let line = |cells: &[PreparedText]| {
                        cells
                            .iter()
                            .map(|c| c.plain())
                            .collect::<Vec<_>>()
                            .join("\t")
                    };
                    if !table.header.is_empty() {
                        out.push_str(&line(&table.header));
                        out.push('\n');
                    }
                    for row in &table.rows {
                        out.push_str(&line(row));
                        out.push('\n');
                    }
                    continue;
                }
                PreparedBlock::Forwarded(header) => {
                    out.push_str("Forwarded message from ");
                    out.push_str(&header.from);
                    if let Some(subject) = &header.subject {
                        out.push_str(": ");
                        out.push_str(subject);
                    }
                }
            }
            out.push('\n');
        }
        out.truncate(out.trim_end().len());
        out
    }
}

fn highlight(style: RunStyle, theme: &Theme) -> HighlightStyle {
    if style.warning {
        return HighlightStyle {
            color: Some(theme.danger),
            font_weight: Some(FontWeight::SEMIBOLD),
            background_color: Some(theme.danger.opacity(0.12)),
            ..Default::default()
        };
    }
    if style.note {
        return HighlightStyle {
            color: Some(theme.text_muted),
            ..Default::default()
        };
    }
    HighlightStyle {
        color: style.link.then_some(theme.accent),
        font_weight: style.bold.then_some(FontWeight::SEMIBOLD),
        font_style: style.italic.then_some(FontStyle::Italic),
        background_color: style.code.then_some(theme.surface_active),
        // (R3) Links are accent-coloured with a subtle underline; an
        // explicit underline in the text stays a full-strength one.
        underline: if style.underline {
            Some(UnderlineStyle {
                thickness: px(1.),
                ..Default::default()
            })
        } else if style.link {
            Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(theme.accent.opacity(0.4)),
                wavy: false,
            })
        } else {
            None
        },
        strikethrough: style.strikethrough.then(|| StrikethroughStyle {
            thickness: px(1.),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Open `link` if it is still safe: the only way a body opens anything.
/// A3: `mailto:` opens RumoMail's own composer (from the account in view);
/// web links go to the system browser.
pub(crate) fn open_link(url: &str, window: &mut gpui::Window, cx: &mut App) {
    if !is_safe_link(url) {
        return;
    }
    if url.trim_start().to_ascii_lowercase().starts_with("mailto:")
        && crate::ui::composer::open_mailto(url.trim(), None, window, cx)
    {
        return;
    }
    // The activity log keeps the domain only.
    let open = crate::state::AppState::mailbox(cx)
        .read(cx)
        .open_thread()
        .cloned();
    crate::ui::learn::note_link(url, open.as_ref(), cx);
    cx.open_url(url);
}

/// `id` must be unique among the texts on screen.
fn render_text(prepared: &PreparedText, id: usize, cx: &App) -> AnyElement {
    let theme = Theme::get(cx);
    let mono: Vec<(Range<usize>, SharedString)> = prepared
        .runs
        .iter()
        .filter(|(_, style)| style.code)
        .map(|(range, _)| (range.clone(), theme.font_mono.clone()))
        .collect();
    let mut styled = StyledText::new(prepared.text.clone()).with_highlights(
        prepared
            .runs
            .iter()
            .map(|(range, style)| (range.clone(), highlight(*style, theme))),
    );
    if !mono.is_empty() {
        styled = styled.with_font_family_overrides(mono);
    }
    if prepared.links.is_empty() {
        // Text without an id is drawn but not read: the wrapper is the
        // paragraph's static-text node.
        return div()
            .a11y_text(("body-text", id), prepared.text.clone())
            .child(styled)
            .into_any_element();
    }
    let ranges: Vec<Range<usize>> = prepared.links.iter().map(|l| l.range.clone()).collect();
    let (click_links, hover_links) = (prepared.links.clone(), prepared.links.clone());
    let text = InteractiveText::new(("body-text", id), styled)
        .on_click(ranges, move |index, window, cx| {
            // An explicit click on a link that the sanitiser and
            // `is_safe_link` both accepted: hand it to the system.
            if let Some(link) = click_links.get(index) {
                open_link(&link.url, window, cx);
            }
        })
        .tooltip(move |index, window, cx| {
            hover_links
                .iter()
                .find(|link| link.range.contains(&index))
                .map(|link| tooltip::text(link.tooltip.clone(), None)(window, cx))
        });
    // The links of the paragraph as elements of their own, for assistive
    // technology only: they cover the paragraph, draw nothing and take no
    // mouse input. Activating one is the same explicit, user-made click as
    // above, with the same safety check.
    let links = prepared.links.iter().enumerate().map(|(n, link)| {
        let visible = plain_label(prepared.text.get(link.range.clone()).unwrap_or_default());
        let url = link.url.clone();
        div()
            .a11y(
                ("body-link", id * MAX_SPOKEN_LINKS + n),
                Role::Link,
                visible,
            )
            .aria_description(link.tooltip.clone())
            .absolute()
            .inset_0()
            .on_a11y_action(gpui::AccessibleAction::Click, move |_, window, cx| {
                open_link(&url, window, cx);
            })
    });
    div()
        .relative()
        .child(text)
        .children(links.take(MAX_SPOKEN_LINKS))
        .into_any_element()
}

/// Strong direction of a character, for [`rtl_chunks`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Strong {
    Ltr,
    Rtl,
    Neutral,
}

fn strong(c: char) -> Strong {
    let rtl = matches!(c as u32,
        0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF);
    if rtl {
        Strong::Rtl
    } else if c.is_alphabetic() {
        Strong::Ltr
    } else {
        Strong::Neutral
    }
}

fn word_direction(word: &str) -> Strong {
    word.chars()
        .map(strong)
        .find(|d| *d != Strong::Neutral)
        .unwrap_or(Strong::Neutral)
}

/// Longest right-to-left text laid out word by word; anything longer is
/// left to the text system (its lines then read bottom-up, R8's known
/// limit).
const RTL_FLOW_MAX_BYTES: usize = 8_000;

/// **(R8)** A right-to-left paragraph split into the pieces laid out from
/// the right, line by line in logical order: each right-to-left word is a
/// piece, a run of left-to-right words (with the numbers and punctuation
/// between them) stays one piece so it reads left to right. Hard line
/// breaks start a new line (outer `Vec`). Byte ranges into `text`.
pub fn rtl_chunks(text: &str) -> Vec<Vec<Range<usize>>> {
    let mut lines = Vec::new();
    let mut offset = 0;
    for line in text.split('\n') {
        let mut chunks: Vec<(Range<usize>, Strong)> = Vec::new();
        let mut at = 0;
        for word in line.split(' ') {
            let start = offset + at;
            at += word.len() + 1;
            if word.is_empty() {
                continue;
            }
            let range = start..start + word.len();
            let direction = word_direction(word);
            match chunks.last_mut() {
                // Join a left-to-right run (numbers and punctuation after
                // a left-to-right word belong to it).
                Some((last, Strong::Ltr)) if direction != Strong::Rtl => last.end = range.end,
                _ => chunks.push((range, direction)),
            }
        }
        // A neutral tail of a left-to-right run that ends the run before
        // right-to-left text stays with it; nothing more to resolve here.
        lines.push(chunks.into_iter().map(|(range, _)| range).collect());
        offset += line.len() + 1;
    }
    lines
}

impl PreparedText {
    /// The part of the text in `range` (on character boundaries), with its
    /// styles and links.
    pub fn slice(&self, range: Range<usize>) -> PreparedText {
        let clip = |r: &Range<usize>| -> Option<Range<usize>> {
            let start = r.start.max(range.start);
            let end = r.end.min(range.end);
            (start < end).then(|| start - range.start..end - range.start)
        };
        PreparedText {
            text: self
                .text
                .get(range.clone())
                .unwrap_or_default()
                .to_owned()
                .into(),
            runs: self
                .runs
                .iter()
                .filter_map(|(r, style)| clip(r).map(|r| (r, *style)))
                .collect(),
            links: self
                .links
                .iter()
                .filter_map(|link| {
                    clip(&link.range).map(|r| PreparedLink {
                        range: r,
                        ..link.clone()
                    })
                })
                .collect::<Vec<_>>()
                .into(),
        }
    }
}

/// Text of a block: right-to-left blocks flow from the right in logical
/// line order (R8); everything else is one text element.
fn render_flow(prepared: &PreparedText, rtl: bool, id: usize, cx: &App) -> AnyElement {
    if !rtl || prepared.text.len() > RTL_FLOW_MAX_BYTES {
        return render_text(prepared, id, cx);
    }
    let lines = rtl_chunks(&prepared.text);
    let mut n = 0usize;
    div()
        .flex()
        .flex_col()
        .items_end()
        .children(lines.into_iter().map(|chunks| {
            div()
                .flex()
                .flex_row_reverse()
                .flex_wrap()
                .gap_x(px(4.))
                .min_h(BODY_LINE)
                .children(chunks.into_iter().map(|range| {
                    n += 1;
                    let piece = prepared.slice(range);
                    // Unique ids per piece (blocks are < 100,000 per
                    // message, pieces < 8,000 per block).
                    render_text(&piece, (1 << 40) + id * 8_192 + n, cx)
                }))
        }))
        .into_any_element()
}

/// Links of one paragraph exposed to assistive technology (a paragraph
/// with more is a link farm; the text itself is still read in full).
const MAX_SPOKEN_LINKS: usize = 32;

/// A small picture-frame glyph: images are not attachments (R19).
fn image_glyph(color: gpui::Hsla) -> impl IntoElement {
    div()
        .flex_none()
        .relative()
        .w(px(13.))
        .h(px(10.))
        .rounded(px(2.))
        .border_1()
        .border_color(color)
        .child(
            div()
                .absolute()
                .top(px(1.5))
                .right(px(1.5))
                .size(px(3.))
                .rounded_full()
                .bg(color),
        )
        .child(
            div()
                .absolute()
                .bottom(px(1.))
                .left(px(1.5))
                .w(px(6.))
                .h(px(3.))
                .bg(color),
        )
}

/// A declared image size (CSS pixels = points) scaled down to fit the
/// reading column, aspect kept; never below a visible minimum.
pub fn fit_to_column(width: f32, height: f32) -> (f32, f32) {
    let max = f32::from(WIDE_MEASURE);
    let (w, h) = (width.max(1.), height.max(1.));
    let scale = (max / w).min(1.);
    ((w * scale).max(8.), (h * scale).max(8.))
}

/// (R7) An inline image drawn from its decoded bytes, at its declared
/// size (or its pixel size) scaled down to the reading column.
fn render_picture(
    image: &PreparedImage,
    picture: &InlinePicture,
    id: usize,
    cx: &App,
) -> AnyElement {
    let theme = Theme::get(cx);
    let (w, h) = picture.display_size(image.width, image.height);
    let label: SharedString = image.label.clone();
    let mut frame = div()
        .id(("body-picture", id))
        .debug_selector(|| "body-picture".to_owned())
        .flex_none()
        .w(px(w))
        .h(px(h))
        .rounded(radius::SM)
        .overflow_hidden()
        .role(Role::Image)
        .aria_label(label.clone())
        .child(
            gpui::img(gpui::ImageSource::Render(picture.image.clone()))
                .size_full()
                .object_fit(gpui::ObjectFit::Contain),
        );
    if let Some(link) = &image.link {
        let url = link.url.clone();
        frame = frame
            .role(Role::Link)
            .cursor_pointer()
            .border_1()
            .border_color(theme.border)
            .on_click(move |_, window, cx| open_link(&url, window, cx))
            .tooltip(tooltip::text(link.tooltip.clone(), None));
    } else if image.has_alt {
        frame = frame.tooltip(tooltip::text(label, None));
    }
    frame.into_any_element()
}

fn render_images(
    images: &[PreparedImage],
    pictures: Option<&InlinePictures>,
    id: usize,
    cx: &App,
) -> AnyElement {
    let theme = Theme::get(cx);
    // A lone large image keeps a box of (about) its declared shape; small
    // or undescribed ones are compact chips in one wrapping row.
    let single_large = images.len() == 1
        && images[0]
            .width
            .zip(images[0].height)
            .is_some_and(|(w, h)| w >= 200 && h >= 80);
    let chips = images.iter().enumerate().map(|(n, image)| {
        let inline = image
            .content_id
            .as_ref()
            .zip(pictures)
            .and_then(|(cid, pictures)| pictures.state(cid));
        if let Some(InlineState::Ready(picture)) = &inline {
            return render_picture(image, picture, id * 64 + n, cx);
        }
        let label: SharedString = match inline {
            Some(InlineState::Pending) if !image.has_alt => "Loading image…".into(),
            _ => image.label.clone(),
        };
        let tip: SharedString = match (&image.link, image.remote, &inline) {
            (_, _, Some(InlineState::Failed)) => {
                "Image from the message that could not be shown (unreadable or too large).".into()
            }
            (_, _, Some(_)) => "Image from the message, loading…".into(),
            (Some(link), _, None) => format!(
                "{} Not loaded: the readable view never loads remote content.",
                link.tooltip
            )
            .into(),
            (None, true, None) => {
                "Remote image, not loaded: the readable view never loads remote content.".into()
            }
            (None, false, None) => "Image from the message, not shown.".into(),
        };
        let mut chip = div()
            .id(("body-image", id * 64 + n))
            .debug_selector(|| "body-image".to_owned())
            .flex()
            .items_center()
            .gap(space::S1_5)
            .px(space::S2)
            .min_h(px(24.))
            .max_w_full()
            .rounded(radius::SM)
            .border_1()
            .border_dashed()
            .border_color(theme.border)
            .text_size(text::SM)
            .line_height(px(18.))
            .text_color(if image.link.is_some() {
                theme.accent
            } else {
                theme.text_faint
            })
            .child(image_glyph(theme.text_faint))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .child(a11y::text(("body-image-label", id * 64 + n), label.clone())),
            )
            .tooltip(tooltip::text(tip, None));
        let reserve = matches!(inline, Some(InlineState::Pending))
            .then(|| image.width.zip(image.height))
            .flatten()
            .filter(|(w, h)| *w >= 32 && *h >= 32);
        if let Some((w, h)) = reserve {
            // The picture is on its way: keep its box so the text below
            // does not jump when it arrives.
            let (w, h) = fit_to_column(w as f32, h as f32);
            chip = chip.w(px(w)).h(px(h)).justify_center();
        } else if single_large {
            let (w, h) = images[0].width.zip(images[0].height).unwrap_or((0, 0));
            let height = (h as f32 * (f32::from(WIDE_MEASURE) / (w as f32).max(1.))).min(h as f32);
            chip = chip
                .w(px((w as f32).min(f32::from(WIDE_MEASURE))))
                .h(px(height.clamp(32., 120.)))
                .justify_center();
        }
        if let Some(link) = &image.link {
            let url = link.url.clone();
            let hover = theme.surface_hover;
            chip = chip
                .role(Role::Link)
                .aria_label(label)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_click(move |_, window, cx| open_link(&url, window, cx));
        }
        chip.into_any_element()
    });
    div()
        .flex()
        .flex_wrap()
        .gap(space::S1_5)
        .children(chips)
        .into_any_element()
}

fn render_buttons(buttons: &[PreparedButton], id: usize, cx: &App) -> AnyElement {
    let _ = cx;
    div()
        .flex()
        .flex_wrap()
        .gap(space::S2)
        .children(buttons.iter().enumerate().map(|(n, button)| {
            let url = button.link.url.clone();
            Button::new(("body-button", id * 16 + n), button.label.clone())
                .icon(if button.link.mismatch {
                    IconName::Warning
                } else {
                    IconName::Link
                })
                .tooltip(button.link.tooltip.clone(), None)
                .on_click(move |_, window, cx| open_link(&url, window, cx))
        }))
        .into_any_element()
}

fn render_table(table: &PreparedTable, id: usize, cx: &App) -> AnyElement {
    let theme = Theme::get(cx);
    let row = |cells: &[PreparedText], row_ix: usize, header: bool| {
        div()
            .flex()
            .w_full()
            .border_b_1()
            .border_color(if header {
                theme.border
            } else {
                theme.border_subtle
            })
            .children(cells.iter().enumerate().map(|(column, cell)| {
                let align = table.align.get(column).copied().unwrap_or_default();
                let width = table.widths.get(column).copied().unwrap_or(0.);
                div()
                    .flex_none()
                    .w(relative(width))
                    .min_w_0()
                    .px(space::S2)
                    .py(space::S1)
                    .when(header, |el| {
                        el.font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted)
                    })
                    .map(|el| match align {
                        CellAlign::End => el.text_right(),
                        CellAlign::Center => el.text_center(),
                        CellAlign::Start => el,
                    })
                    .child(render_text(cell, id * 4096 + row_ix * 16 + column, cx))
            }))
    };
    let mut grid = div()
        .flex()
        .flex_col()
        .w_full()
        .text_size(px(14.))
        .line_height(px(21.));
    if !table.header.is_empty() {
        grid = grid.child(row(&table.header, 0, true));
    }
    for (n, cells) in table.rows.iter().enumerate().take(255) {
        grid = grid.child(row(cells, n + 1, false));
    }
    if table.truncated {
        grid = grid.child(
            div()
                .pt(space::S1)
                .text_size(text::SM)
                .text_color(theme.text_faint)
                .child("Table shortened"),
        );
    }
    grid.into_any_element()
}

fn render_forwarded(header: &PreparedForward, id: usize, cx: &App) -> AnyElement {
    let theme = Theme::get(cx);
    div()
        .flex()
        .flex_col()
        .gap(space::S0_5)
        .px(space::S3)
        .py(space::S2)
        .rounded(radius::MD)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_hover)
        .text_size(SMALL_SIZE)
        .line_height(SMALL_LINE)
        .child(
            div()
                .flex()
                .items_center()
                .gap(space::S1_5)
                .text_color(theme.text_muted)
                .child(
                    Icon::new(IconName::Forward)
                        .size(px(12.))
                        .color(theme.text_faint),
                )
                .child("Forwarded from")
                .child(
                    div()
                        .text_color(theme.text)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(a11y::text(("body-fwd-from", id), header.from.clone())),
                ),
        )
        .when_some(header.subject.clone(), |el, subject| {
            el.child(div().text_color(theme.text).child(subject))
        })
        .when(!header.details.is_empty(), |el| {
            el.child(
                div()
                    .text_color(theme.text_faint)
                    .child(header.details.clone()),
            )
        })
        .into_any_element()
}

/// Quote bars for `depth` levels in front of `content`.
fn with_quote_bars(depth: u8, pull: bool, content: AnyElement, theme: &Theme) -> AnyElement {
    let mut el = div().flex();
    for _ in 0..depth.min(5) {
        el = el.child(
            div()
                .flex_none()
                .w(if pull { px(3.) } else { px(2.) })
                .mr(space::S3)
                .rounded_full()
                .bg(if pull {
                    theme.accent.opacity(0.5)
                } else {
                    theme.border_strong
                }),
        );
    }
    el.child(div().flex_1().min_w_0().child(content))
        .into_any_element()
}

fn render_block(
    block: &PreparedBlock,
    style: BlockStyle,
    pictures: Option<&InlinePictures>,
    id: usize,
    cx: &App,
) -> AnyElement {
    let theme = Theme::get(cx);
    let content = match block {
        PreparedBlock::Paragraph(text) => div()
            .child(render_flow(text, style.rtl, id, cx))
            .into_any_element(),
        PreparedBlock::Heading { level, text } => {
            // (R18) Reading type scale.
            let body_px = f32::from(theme.body_font_size);
            let body_line = px((body_px * 1.6).round());
            let (size, line) = match level {
                1 => (px(body_px + 7.), px((body_px + 7.) * 1.3)),
                2 => (px(body_px + 3.), px((body_px + 3.) * 1.44)),
                3 => (px(body_px + 1.), body_line),
                _ => (theme.body_font_size, body_line),
            };
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(size)
                .line_height(line)
                .when(*level >= 5, |el| el.text_color(theme.text_muted))
                .child(render_flow(text, style.rtl, id, cx))
                .into_any_element()
        }
        PreparedBlock::Quote { depth, text } => {
            let body = div()
                .when(!style.pull_quote, |el| el.text_color(theme.text_muted))
                .when(style.pull_quote, |el| el.italic())
                .child(render_flow(text, style.rtl, id, cx))
                .into_any_element();
            return finish_block(
                with_quote_bars(*depth, style.pull_quote, body, theme),
                style,
                theme,
            );
        }
        PreparedBlock::ListItem {
            depth,
            marker,
            text,
        } => div()
            .flex()
            .when(style.rtl, |el| el.flex_row_reverse())
            .gap(space::S2)
            .ml(space::S5 * f32::from(depth.saturating_sub(1).min(5)) + space::S1)
            .child(
                div()
                    .flex_none()
                    .min_w(px(16.))
                    .when(style.rtl, |el| el.text_right())
                    .text_color(theme.text_faint)
                    .child(marker.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(render_flow(text, style.rtl, id, cx)),
            )
            .into_any_element(),
        PreparedBlock::Preformatted(text) => div()
            .id(("body-pre-scroll", id))
            .overflow_x_scroll()
            .p(space::S3)
            .rounded(radius::MD)
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface_hover)
            .font_family(theme.font_mono.clone())
            .text_size(px((f32::from(theme.body_font_size) - 2.).max(11.)))
            .line_height(px(
                ((f32::from(theme.body_font_size) - 2.).max(11.) * 1.54).round()
            ))
            .whitespace_nowrap()
            .child(a11y::text(("body-pre", id), text.clone()))
            .into_any_element(),
        // Padding, not margin: a block-layout margin collapses through the
        // row's wrappers and left a strip outside the message card.
        PreparedBlock::Rule => div()
            .py(space::S1)
            .child(
                div()
                    .h(px(1.))
                    .bg(theme.border)
                    .debug_selector(|| "body-rule-line".to_owned()),
            )
            .into_any_element(),
        PreparedBlock::Images(images) => render_images(images, pictures, id, cx),
        PreparedBlock::Buttons(buttons) => render_buttons(buttons, id, cx),
        PreparedBlock::Table(table) => render_table(table, id, cx),
        PreparedBlock::Forwarded(header) => render_forwarded(header, id, cx),
    };
    let content = if style.quote_depth > 0 {
        let inner = div()
            .when(!style.pull_quote, |el| el.text_color(theme.text_muted))
            .child(content)
            .into_any_element();
        with_quote_bars(style.quote_depth, style.pull_quote, inner, theme)
    } else {
        content
    };
    finish_block(content, style, theme)
}

/// Block-level presentation: muted, small, right-to-left.
fn finish_block(content: AnyElement, style: BlockStyle, theme: &Theme) -> AnyElement {
    div()
        .when(style.muted, |el| el.text_color(theme.text_muted))
        .when(style.small, |el| {
            el.text_size(SMALL_SIZE).line_height(SMALL_LINE)
        })
        .when(style.rtl, |el| el.text_right())
        .child(content)
        .into_any_element()
}

/// The click handler of a "show quoted text" toggle.
pub type ToggleQuotes = dyn Fn(&ClickEvent, &mut Window, &mut App);

/// Text styling shared by every body row (R2): 15/24 by default, scaling with
/// `Theme::body_font_size`.
pub fn body_text_style(el: gpui::Div, theme: &Theme) -> gpui::Div {
    let size = theme.body_font_size;
    let line = px((f32::from(size) * 1.6).round());
    el.text_size(size).line_height(line).text_color(theme.text)
}

/// Draw one row of a prepared body (see [`PreparedBody::rows`]): its space
/// above and its content, in a column no wider than [`READING_MEASURE`].
/// `message_index` only makes element ids unique.
pub fn render_body_row(
    body: &PreparedBody,
    row: BodyRow,
    message_index: usize,
    show_quotes: bool,
    on_toggle: &Rc<ToggleQuotes>,
    pictures: Option<&InlinePictures>,
    cx: &App,
) -> AnyElement {
    let theme = Theme::get(cx);
    let (space_above, content, kind) = match row {
        BodyRow::Block(index) => match body.blocks.get(index) {
            Some(block) => (
                body.space_before(index),
                render_block(
                    block,
                    body.style(index),
                    pictures,
                    message_index * 100_000 + index,
                    cx,
                ),
                block.kind_name(),
            ),
            None => return div().into_any_element(),
        },
        BodyRow::Fold(fold_ix) => {
            let Some(fold) = body.folds.get(fold_ix) else {
                return div().into_any_element();
            };
            let on_toggle = on_toggle.clone();
            let label: SharedString = if show_quotes {
                "Hide quoted text".into()
            } else if fold.lines == 1 {
                "Show quoted text (1 line)".into()
            } else {
                format!("Show quoted text ({} lines)", fold.lines).into()
            };
            let hover = theme.surface_active;
            let toggle = div()
                .flex()
                .child(
                    div()
                        .id(("quote-toggle", message_index * 1_000 + fold_ix))
                        .role(Role::Button)
                        .aria_label(label.clone())
                        .aria_expanded(show_quotes)
                        .flex()
                        .items_center()
                        .gap(space::S1_5)
                        .h(px(20.))
                        .px(space::S2)
                        .rounded(radius::FULL)
                        .bg(theme.surface_hover)
                        .text_size(text::XS)
                        .line_height(px(20.))
                        .text_color(theme.text_muted)
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .on_click(move |event, window, cx| on_toggle(event, window, cx))
                        .child(
                            Icon::new(IconName::More)
                                .size(px(12.))
                                .color(theme.text_faint),
                        )
                        .child(label),
                )
                .into_any_element();
            let first = body.folds.get(fold_ix).is_some_and(|f| f.blocks.start == 0);
            (if first { px(0.) } else { px(12.) }, toggle, "fold")
        }
    };
    // Prose keeps the reading measure; grids, code and pictures may be
    // wider.
    let measure = if matches!(kind, "table" | "preformatted" | "images") {
        WIDE_MEASURE
    } else {
        READING_MEASURE
    };
    div()
        .w_full()
        .max_w(measure)
        .pt(space_above)
        .debug_selector(move || format!("body-row-{kind}"))
        .child(content)
        .into_any_element()
}

/// Draw a whole prepared body in one column (small bodies and previews; the
/// reader draws row by row through a virtualised list instead). Folded
/// quote runs are replaced by a toggle unless `show_quotes`;
/// `on_toggle_quotes` is called when one is clicked.
pub fn render_prepared(
    body: &PreparedBody,
    message_index: usize,
    show_quotes: bool,
    on_toggle_quotes: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = Theme::get(cx);
    let on_toggle: Rc<ToggleQuotes> = Rc::new(on_toggle_quotes);
    body_text_style(div().flex().flex_col(), theme)
        .children(body.rows(show_quotes).into_iter().map(|row| {
            render_body_row(body, row, message_index, show_quotes, &on_toggle, None, cx)
        }))
        .into_any_element()
}

/// Draw a sanitised body in one go, quotes shown (previews in other panes).
pub fn render_body(body: &RenderedBody, message_index: usize, cx: &App) -> AnyElement {
    render_prepared(
        &PreparedBody::new(body),
        message_index,
        true,
        |_, _, _| {},
        cx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str) -> TextSpan {
        TextSpan::plain(text)
    }

    fn quote(depth: u8, text: &str) -> BodyBlock {
        BodyBlock::Quote {
            depth,
            spans: vec![span(text)],
        }
    }

    fn para(text: &str) -> BodyBlock {
        BodyBlock::Paragraph {
            spans: vec![span(text)],
        }
    }

    #[test]
    fn only_web_mail_and_phone_links_are_safe() {
        assert!(is_safe_link("https://example.com/a?b=c"));
        assert!(is_safe_link("HTTP://example.com"));
        assert!(is_safe_link("mailto:someone@example.com"));
        assert!(is_safe_link("tel:+14155550142"));
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,<script>",
            "rumomail://x",
            "//example.com",
            "",
        ] {
            assert!(!is_safe_link(bad), "{bad}");
        }
    }

    #[test]
    fn spans_flatten_with_style_and_link_ranges() {
        let spans = vec![
            span("See "),
            TextSpan {
                text: "the doc".into(),
                link: Some("https://example.com".into()),
                bold: true,
                ..Default::default()
            },
            TextSpan {
                text: " or this".into(),
                link: Some("javascript:alert(1)".into()),
                ..Default::default()
            },
            TextSpan {
                text: " and `code`  \n".into(),
                code: true,
                ..Default::default()
            },
        ];
        let prepared = PreparedText::new(&spans);
        // (R3) The short label is kept on one line by a no-break space;
        // copying gives it back as written.
        assert_eq!(
            prepared.text.as_ref(),
            "See the\u{a0}doc or this and `code`"
        );
        assert_eq!(prepared.plain(), "See the doc or this and `code`");
        assert_eq!(
            PreparedText::loose(&spans).text.as_ref(),
            "See the doc or this and `code`"
        );
        assert_eq!(prepared.links.len(), 1);
        assert_eq!(prepared.links[0].range, 4..12);
        assert_eq!(prepared.links[0].url.as_ref(), "https://example.com");
        // The unsafe link is plain text: no style, no click target. The code
        // run is clipped to the trimmed text.
        assert_eq!(prepared.runs.len(), 2);
        assert_eq!(prepared.runs[0].0, 4..12);
        assert!(prepared.runs[0].1.bold && prepared.runs[0].1.link);
        assert_eq!(prepared.runs[1].0, 20..31);
        assert!(prepared.runs[1].1.code && !prepared.runs[1].1.link);
    }

    #[test]
    fn hidden_control_characters_are_removed() {
        // A right-to-left override can make "evil.example/moc.knab" read as
        // a bank's address.
        let prepared = PreparedText::new(&[span("pay\u{202E}moc.knab\u{202C}\u{0007} now")]);
        assert_eq!(prepared.text.as_ref(), "paymoc.knab now");
    }

    #[test]
    fn hosts_and_mismatched_links() {
        assert_eq!(
            link_host("https://www.Example.com/a/b?c").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            link_host("example.com/login").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            link_host("http://example.com:8080").as_deref(),
            Some("example.com")
        );
        // User info is not the host.
        assert_eq!(
            link_host("https://paypal.com@evil.example/x").as_deref(),
            Some("evil.example")
        );
        assert_eq!(link_host("mailto:a@example.com"), None);
        assert_eq!(link_host("click here"), None);
        assert_eq!(link_host("ftp://example.com"), None);

        assert!(link_mismatch(
            "paypal.com",
            "https://evil.example/paypal.com"
        ));
        assert!(link_mismatch(
            "https://bank.example/login",
            "http://bank.example.evil.test/"
        ));
        assert!(!link_mismatch(
            "www.example.com",
            "https://example.com/welcome"
        ));
        assert!(!link_mismatch("Click here", "https://example.com"));
        // (R15, deliberate change) a domain inside a sentence is checked
        // too; file names are not domains.
        assert!(link_mismatch(
            "see example.com today",
            "https://other.example"
        ));
        assert!(link_mismatch(
            "Visit paypal.com today",
            "https://evil.example/"
        ));
        assert!(!link_mismatch(
            "CHANGELOG.md",
            "https://github.com/acme/app/pull/1/files#diff-3"
        ));

        let tip = link_tooltip("paypal.com", "https://evil.example/x");
        assert!(
            tip.starts_with("Careful: this link goes to evil.example"),
            "{tip}"
        );
        assert_eq!(
            link_tooltip("the doc", "https://example.com/d"),
            "https://example.com/d"
        );
        assert!(
            link_tooltip("x", &format!("https://example.com/{}", "a".repeat(800))).ends_with('…')
        );
        // (R3) A redirect: where it goes, through what, and the full link.
        let google = "https://www.google.com/url?q=https://docs.example.org/guide&sa=D";
        assert_eq!(
            link_tooltip("the guide", google),
            format!(
                "Goes to docs.example.org (through google.com).\nhttps://docs.example.org/guide\nLink: {google}"
            )
        );
        let tracker = "https://click.mailer.example/t?u=https%3A%2F%2Fshop.example%2Fsale";
        let tip = link_tooltip("Shop the sale", tracker);
        assert!(
            tip.starts_with(
                "Goes to shop.example through click.mailer.example, which could send you elsewhere."
            ),
            "{tip}"
        );
        assert!(tip.ends_with(tracker), "{tip}");
        // A deceptive label through a redirect names the real destination.
        let tip = link_tooltip(
            "paypal.com",
            "https://www.google.com/url?q=https://evil.example/login",
        );
        assert!(
            tip.starts_with("Careful: this link goes to evil.example, not where its text says. It opens google.com first."),
            "{tip}"
        );
    }

    #[test]
    fn trailing_and_long_quote_runs_fold_with_their_attribution() {
        let body = RenderedBody {
            blocks: vec![
                para("Sounds good."),
                quote(1, "a short inline quote"),
                para("And one more thing."),
                para("   "),
                para("On Tue, 3 Mar 2026 at 09:14, Maya Okafor wrote:"),
                quote(1, "first\nsecond"),
                quote(2, "older"),
            ],
            blocked_remote_images: 2,
        };
        let prepared = PreparedBody::new(&body);
        // The blank paragraph is dropped.
        assert_eq!(prepared.blocks.len(), 6);
        // The single inline quote stays; the trailing run folds together
        // with the "wrote:" line above it.
        assert_eq!(
            prepared.folds,
            vec![QuoteFold {
                blocks: 3..6,
                lines: 3
            }]
        );
        assert_eq!(prepared.blocked_remote_images, 2);

        // A long run in the middle folds too, without eating the paragraph
        // before it.
        let body = RenderedBody {
            blocks: vec![
                para("Replying inline:"),
                quote(1, "one"),
                quote(1, "two"),
                quote(1, "three"),
                para("My answer."),
            ],
            blocked_remote_images: 0,
        };
        let prepared = PreparedBody::new(&body);
        assert_eq!(
            prepared.folds,
            vec![QuoteFold {
                blocks: 1..4,
                lines: 3
            }]
        );
        // Two quoted blocks followed by more text: left alone.
        let body = RenderedBody {
            blocks: vec![quote(1, "one"), quote(1, "two"), para("answer")],
            blocked_remote_images: 0,
        };
        assert!(PreparedBody::new(&body).folds.is_empty());
    }

    #[test]
    fn attribution_lines_are_recognised() {
        assert!(is_attribution(
            "On Mon, 2 Mar 2026 at 10:00 Jonas <j@example.com> wrote:"
        ));
        assert!(is_attribution("Am 02.03.2026 um 10:00 schrieb Jonas:"));
        assert!(is_attribution("-----Original Message-----"));
        assert!(is_attribution("---------- Forwarded message ---------"));
        assert!(!is_attribution("I wrote: a novel"));
        assert!(!is_attribution(""));
    }

    #[test]
    fn plain_text_export_and_link_list() {
        let body = RenderedBody {
            blocks: vec![
                BodyBlock::Heading {
                    level: 9,
                    spans: vec![span("Agenda")],
                },
                BodyBlock::ListItem {
                    depth: 1,
                    ordinal: Some(2),
                    spans: vec![
                        span("Read "),
                        TextSpan {
                            text: "the notes".into(),
                            link: Some("https://example.com/notes".into()),
                            ..Default::default()
                        },
                    ],
                },
                BodyBlock::ListItem {
                    depth: 2,
                    ordinal: None,
                    spans: vec![span("nested")],
                },
                BodyBlock::Preformatted {
                    text: "let x = 1;\n".into(),
                },
                BodyBlock::Rule,
                BodyBlock::ImagePlaceholder {
                    alt: " logo ".into(),
                },
                quote(2, "earlier\ntext"),
            ],
            blocked_remote_images: 0,
        };
        let prepared = PreparedBody::new(&body);
        assert!(
            matches!(&prepared.blocks[0], PreparedBlock::Heading { level: 6, .. }),
            "heading levels are clamped"
        );
        assert!(
            matches!(&prepared.blocks[5], PreparedBlock::Images(images) if images.len() == 1 && images[0].label.as_ref() == "logo" && images[0].has_alt && !images[0].remote)
        );
        assert_eq!(
            prepared.to_plain_text(),
            "Agenda\n2. Read the notes\n• nested\nlet x = 1;\n---\n>> earlier\n>> text"
        );
        assert_eq!(prepared.links.len(), 1);
        assert_eq!(prepared.links[0].0.as_ref(), "the notes");
        assert_eq!(
            prepared.links[0].1.url.as_ref(),
            "https://example.com/notes"
        );
        assert!(!prepared.links[0].1.mismatch);
    }

    #[test]
    fn rows_stand_for_blocks_and_fold_toggles() {
        let body = PreparedBody::new(&RenderedBody {
            blocks: vec![
                para("Thanks."),
                para("On Tue, 3 Mar 2026, Maya wrote:"),
                quote(1, "one"),
                quote(1, "two"),
            ],
            ..Default::default()
        });
        assert_eq!(body.folds.len(), 1);
        assert_eq!(
            body.rows(false),
            [BodyRow::Block(0), BodyRow::Fold(0)],
            "a folded run is just its toggle"
        );
        assert_eq!(
            body.rows(true),
            [
                BodyRow::Block(0),
                BodyRow::Fold(0),
                BodyRow::Block(1),
                BodyRow::Block(2),
                BodyRow::Block(3)
            ]
        );
    }

    #[test]
    fn very_long_blocks_are_cut_into_pieces_without_losing_text_or_links() {
        // One paragraph of ~60 KB with a link straddling a cut point.
        let sentence = "The quick brown fox jumps over the lazy dog. ";
        let before = sentence.repeat((MAX_BLOCK_BYTES - 20) / sentence.len());
        let spans = vec![
            span(&before),
            TextSpan {
                text: "a link whose text is long enough to straddle the limit".into(),
                link: Some("https://example.com/x".into()),
                bold: true,
                ..Default::default()
            },
            span(&format!(" {}", sentence.repeat(1_200))),
        ];
        let whole = PreparedText::new(&spans);
        let body = PreparedBody::new(&RenderedBody {
            blocks: vec![BodyBlock::Paragraph { spans }],
            ..Default::default()
        });
        assert!(body.blocks.len() >= 9, "{} pieces", body.blocks.len());
        let mut joined = String::new();
        let mut links = 0;
        for block in &body.blocks {
            let PreparedBlock::Paragraph(text) = block else {
                panic!("pieces keep the block kind");
            };
            assert!(
                text.text.len() <= MAX_BLOCK_BYTES + 64,
                "{}",
                text.text.len()
            );
            for (range, _) in &text.runs {
                assert!(text.text.is_char_boundary(range.start));
                assert!(range.end <= text.text.len());
            }
            for link in text.links.iter() {
                links += 1;
                assert_eq!(
                    &text.text[link.range.clone()],
                    "a link whose text is long enough to straddle the limit"
                );
                assert_eq!(link.url.as_ref(), "https://example.com/x");
            }
            joined.push_str(&text.text);
            joined.push(' ');
        }
        assert_eq!(links, 1, "the link is in exactly one piece, whole");
        assert_eq!(body.links.len(), 1);
        let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(squash(&joined), squash(&whole.text), "no text is lost");

        // Text without any break still gets cut, on character boundaries.
        let solid = PreparedBody::new(&RenderedBody {
            blocks: vec![
                para(&"é".repeat(MAX_BLOCK_BYTES)),
                BodyBlock::Preformatted {
                    text: "line of log output\n".repeat(2_000),
                },
            ],
            ..Default::default()
        });
        assert!(solid.blocks.len() >= 8);
        assert!(solid.blocks.iter().all(|block| match block {
            PreparedBlock::Paragraph(text) => text.text.len() <= MAX_BLOCK_BYTES,
            PreparedBlock::Preformatted(text) => text.len() <= MAX_BLOCK_BYTES,
            _ => false,
        }));
        // A short body is left alone.
        let short = PreparedBody::new(&RenderedBody {
            blocks: vec![para("Hello")],
            ..Default::default()
        });
        assert_eq!(short.blocks.len(), 1);
    }

    fn styled(block: BodyBlock, attrs: BlockAttrs) -> BodyBlock {
        block.styled(attrs)
    }

    fn link_span(text: &str, url: &str) -> TextSpan {
        TextSpan {
            text: text.into(),
            link: Some(url.into()),
            ..Default::default()
        }
    }

    /// (R3) Raw URLs read as host and trimmed path; tracking redirects are
    /// unwrapped for the label, the tooltip and the picker's host, but the
    /// link itself is unchanged.
    #[test]
    fn raw_urls_get_short_labels_and_redirects_show_their_destination() {
        let url = "https://paperline.letters.example/p/the-quiet-economics-of-small-things?utm_source=x&token=eyJ1c2VyIjoxfQ";
        let prepared = PreparedText::new(&[span("Read: "), link_span(url, url)]);
        let shown = &prepared.text[prepared.links[0].range.clone()];
        let label = plain_label(shown);
        assert!(
            label.starts_with("paperline.letters.example/p/the-quiet-econ"),
            "{label}"
        );
        assert!(label.chars().count() <= LINK_LABEL_CHARS);
        // One line: nothing in the label lets the line breaker split it.
        assert!(!shown.contains([' ', '-']), "{shown:?}");
        assert!(
            shown.contains("/\u{2060}p/\u{2060}the\u{2011}quiet"),
            "{shown:?}"
        );
        assert_eq!(prepared.links[0].url.as_ref(), url);
        assert!(
            prepared.links[0].tooltip.contains("utm_source"),
            "the full URL is in the tooltip"
        );

        let google =
            "https://www.google.com/url?q=https://northwind.example/handbook/onboarding&sa=D&usg=x";
        let prepared = PreparedText::new(&[link_span(google, google)]);
        assert_eq!(
            plain_label(&prepared.text),
            "northwind.example/handbook/onboarding"
        );
        assert_eq!(prepared.links[0].host.as_ref(), "northwind.example");
        assert_eq!(
            prepared.links[0].url.as_ref(),
            google,
            "the original is opened"
        );
        assert_eq!(
            prepared.links[0].destination.as_deref(),
            Some("https://northwind.example/handbook/onboarding")
        );
        assert_eq!(prepared.links[0].via, None, "Google surely forwards");
        assert!(
            prepared.links[0]
                .tooltip
                .starts_with("Goes to northwind.example (through google.com)")
        );
        assert!(prepared.links[0].tooltip.ends_with(google));
        assert!(!prepared.links[0].mismatch);

        // A redirector that is not a well-known one: the label shows the
        // destination and the redirector is named next to it, outside the
        // link.
        let tracker = "https://click.mailer.example/t?u=https%3A%2F%2Fshop.example%2Fsale&id=9";
        let prepared = PreparedText::new(&[link_span(tracker, tracker)]);
        let link = &prepared.links[0];
        assert_eq!(
            plain_label(&prepared.text[link.range.clone()]),
            "shop.example/sale"
        );
        assert_eq!(link.host.as_ref(), "shop.example");
        assert_eq!(link.via.as_deref(), Some("click.mailer.example"));
        assert_eq!(link.url.as_ref(), tracker);
        let note = prepared.runs.iter().find(|(_, s)| s.note).unwrap();
        assert_eq!(
            &prepared.text[note.0.clone()],
            " via\u{a0}click.mailer.example"
        );
        assert!(note.0.start >= link.range.end);
        // A sender's label that names the destination gets the note too; a
        // label that names nothing does not.
        let prepared = PreparedText::new(&[link_span("shop.example", tracker)]);
        assert!(prepared.text.ends_with("via\u{a0}click.mailer.example"));
        let prepared = PreparedText::new(&[link_span("Shop the sale", tracker)]);
        assert_eq!(plain_label(&prepared.text), "Shop the sale");
        assert_eq!(prepared.links[0].host.as_ref(), "shop.example");

        // Labels made unbreakable read back as written.
        assert_eq!(
            plain_label(&unbreakable("a.example/x-y?z=1 2")),
            "a.example/x-y?z=1 2"
        );
        assert!(!unbreakable("a.example/x-y?z=1 2").contains([' ', '-']));

        // Labelled links keep their label.
        let prepared = PreparedText::new(&[link_span("the docs", url)]);
        assert_eq!(prepared.plain(), "the docs");
    }

    /// (R15) A deceptive link gets a badge with the real host, outside the
    /// link; (R14) space around a link is not underlined.
    #[test]
    fn deceptive_links_carry_a_badge_and_links_never_cover_spaces() {
        let prepared = PreparedText::new(&[
            span("Log in at "),
            link_span(
                "www.paypal.com ",
                "https://secure-paypa1-review.example/signin",
            ),
            span("now"),
        ]);
        assert_eq!(
            prepared.text.as_ref(),
            "Log in at www.paypal.com\u{a0}⚠\u{a0}secure-paypa1-review.example\u{a0} now"
        );
        let link = &prepared.links[0];
        assert!(link.mismatch);
        // The claim is shown as written, so the badge can contradict it.
        assert_eq!(&prepared.text[link.range.clone()], "www.paypal.com");
        let badge = prepared.runs.iter().find(|(_, s)| s.warning).unwrap();
        assert!(prepared.text[badge.0.clone()].contains("secure-paypa1-review.example"));
        assert!(
            badge.0.start >= link.range.end,
            "the badge is not part of the link"
        );

        let prepared = PreparedText::new(&[
            link_span(" MEN ", "https://a.example/men"),
            link_span("WOMEN", "https://a.example/women"),
        ]);
        for link in prepared.links.iter() {
            let text = &prepared.text[link.range.clone()];
            assert_eq!(text.trim(), text);
        }
        assert_eq!(prepared.text.as_ref(), "MEN WOMEN");
    }

    /// (R6, R19) Images collapse into one row, keep their (safe) links and
    /// never claim to be attachments; buttons share a row; a body that is
    /// mostly images offers its first link.
    #[test]
    fn a_long_run_of_images_is_drawn_as_several_rows() {
        let gallery: Vec<BodyBlock> = (0..100)
            .map(|n| {
                BodyBlock::Image(Box::new(rumomail_core::ImageBlock {
                    alt: format!("Product {n}"),
                    source: ImageSource::Remote {
                        url: format!("https://img.example/{n}.png"),
                    },
                    link: Some(format!("https://shop.example/{n}")),
                    width: Some(64),
                    height: Some(64),
                }))
            })
            .collect();
        let body = PreparedBody::new(&RenderedBody {
            blocks: gallery,
            blocked_remote_images: 100,
        });
        assert_eq!(body.blocks.len(), 100usize.div_ceil(IMAGES_PER_ROW));
        let labels: Vec<&str> = body
            .blocks
            .iter()
            .flat_map(|block| match block {
                PreparedBlock::Images(images) => images.iter().map(|i| i.label.as_ref()),
                _ => panic!("{block:?}"),
            })
            .collect();
        assert_eq!(labels.len(), 100);
        assert_eq!(labels[99], "Product 99");
        assert_eq!(body.links.len(), 100);
        // The rows wrap on with the chips' own gap.
        assert_eq!(body.space_before(1), space::S1_5);
        assert!(
            body.rows(false)
                .iter()
                .all(|row| body.row_text_bytes(*row) < 1_000)
        );
    }

    #[test]
    fn images_and_buttons_share_rows() {
        let image = |alt: &str, link: Option<&str>| {
            BodyBlock::Image(Box::new(rumomail_core::ImageBlock {
                alt: alt.into(),
                source: ImageSource::Remote {
                    url: "https://img.example/a.png".into(),
                },
                link: link.map(str::to_owned),
                width: Some(600),
                height: Some(300),
            }))
        };
        let body = PreparedBody::new(&RenderedBody {
            blocks: vec![
                image("Line-up", Some("https://tickets.example/buy")),
                image("", Some("javascript:alert(1)")),
                image("Map", None),
                BodyBlock::Button {
                    label: "Buy tickets".into(),
                    link: "https://tickets.example/buy".into(),
                },
                BodyBlock::Button {
                    label: "Evil".into(),
                    link: "javascript:alert(1)".into(),
                },
            ],
            blocked_remote_images: 3,
        });
        let PreparedBlock::Images(images) = &body.blocks[0] else {
            panic!("{:?}", body.blocks[0]);
        };
        assert_eq!(images.len(), 3);
        assert_eq!(
            images[0].link.as_ref().unwrap().url.as_ref(),
            "https://tickets.example/buy"
        );
        assert!(images[1].link.is_none(), "unsafe links are dropped");
        assert_eq!(images[1].label.as_ref(), "Image");
        assert!(images.iter().all(|i| i.remote));
        let PreparedBlock::Buttons(buttons) = &body.blocks[1] else {
            panic!("{:?}", body.blocks[1]);
        };
        assert_eq!(buttons.len(), 1);
        // The unsafe button is plain text.
        assert!(
            matches!(&body.blocks[2], PreparedBlock::Paragraph(t) if t.text.as_ref() == "Evil" && t.links.is_empty())
        );
        assert_eq!(body.links.len(), 2);
        assert_eq!(
            body.mostly_images.as_ref().map(|l| l.url.as_ref()),
            Some("https://tickets.example/buy")
        );
        assert_eq!(body.blocks.len(), body.styles.len());
    }

    /// (R13) Pull-quotes stay; reply history folds; lists in quotes keep
    /// their markers; (R12) later paragraphs of an item have no marker.
    #[test]
    fn history_folds_and_pull_quotes_stay() {
        let history = BlockAttrs {
            history: true,
            ..Default::default()
        };
        let pull = BlockAttrs {
            pull_quote: true,
            ..Default::default()
        };
        let body = PreparedBody::new(&RenderedBody {
            blocks: vec![
                para("Intro"),
                styled(quote(1, "one"), pull),
                styled(quote(1, "two"), pull),
                styled(quote(1, "three"), pull),
                BodyBlock::ListItem {
                    depth: 1,
                    ordinal: Some(1),
                    spans: vec![span("First")],
                },
                styled(
                    BodyBlock::ListItem {
                        depth: 1,
                        ordinal: Some(1),
                        spans: vec![span("still first")],
                    },
                    BlockAttrs {
                        continuation: true,
                        ..Default::default()
                    },
                ),
                para("Thanks"),
                styled(para("On Mon, Ada wrote:"), history),
                styled(quote(1, "please bring:"), history),
                styled(
                    BodyBlock::ListItem {
                        depth: 1,
                        ordinal: None,
                        spans: vec![span("a laptop")],
                    },
                    BlockAttrs {
                        history: true,
                        quote_depth: 1,
                        ..Default::default()
                    },
                ),
            ],
            blocked_remote_images: 0,
        });
        assert_eq!(
            body.folds,
            vec![QuoteFold {
                blocks: 7..10,
                lines: 3
            }]
        );
        assert!(
            matches!(&body.blocks[5], PreparedBlock::ListItem { marker, .. } if marker.is_empty())
        );
        assert!(
            matches!(&body.blocks[9], PreparedBlock::ListItem { marker, .. } if marker.as_ref() == "•")
        );
        assert_eq!(body.style(9).quote_depth, 1);
        assert!(body.to_plain_text().contains("1. First\n  still first"));
    }

    /// (R18) The space above a block depends on its kind.
    #[test]
    fn spacing_depends_on_the_kind_of_block() {
        let item = |text: &str| BodyBlock::ListItem {
            depth: 1,
            ordinal: None,
            spans: vec![span(text)],
        };
        let body = PreparedBody::new(&RenderedBody {
            blocks: vec![
                para("First paragraph"),
                para("Second paragraph"),
                BodyBlock::Heading {
                    level: 2,
                    spans: vec![span("Section")],
                },
                item("one"),
                item("two"),
                para("After the list"),
                quote(1, "q1"),
                quote(1, "q2"),
            ],
            blocked_remote_images: 0,
        });
        let gaps: Vec<f32> = (0..body.blocks.len())
            .map(|i| f32::from(body.space_before(i)))
            .collect();
        assert_eq!(gaps, vec![0., 12., 20., 8., 4., 12., 12., 8.]);
    }

    #[test]
    fn rtl_text_flows_word_by_word_and_keeps_latin_runs_together() {
        let text = "שלום אלכס, הבא MacBook Pro 14 עם Xcode 17.\nשורה שנייה";
        let lines = rtl_chunks(text);
        let pieces: Vec<Vec<&str>> = lines
            .iter()
            .map(|line| line.iter().map(|r| &text[r.clone()]).collect())
            .collect();
        assert_eq!(
            pieces,
            vec![
                vec!["שלום", "אלכס,", "הבא", "MacBook Pro 14", "עם", "Xcode 17."],
                vec!["שורה", "שנייה"],
            ]
        );
        // Slicing keeps link and style ranges, rebased.
        let prepared = PreparedText::new(&[
            span("לפרטים נוספים: "),
            link_span("לחצו כאן", "https://workshop.example/he"),
        ]);
        let lines = rtl_chunks(&prepared.text);
        let last = lines[0].last().unwrap().clone();
        let piece = prepared.slice(last);
        assert_eq!(piece.text.as_ref(), "כאן");
        assert_eq!(piece.links.len(), 1);
        assert_eq!(piece.links[0].range, 0..piece.text.len());
        assert_eq!(piece.links[0].url.as_ref(), "https://workshop.example/he");
        assert!(piece.runs.iter().all(|(r, _)| r.end <= piece.text.len()));
    }

    #[test]
    fn long_tables_are_drawn_in_pieces_with_shared_columns() {
        let cell = |t: &str| rumomail_core::TableCell {
            spans: vec![span(t)],
        };
        let linked = |t: &str, url: &str| rumomail_core::TableCell {
            spans: vec![TextSpan {
                text: t.into(),
                link: Some(url.into()),
                ..Default::default()
            }],
        };
        let table = |rows: usize, truncated: bool| {
            BodyBlock::Table(Box::new(TableBlock {
                header: vec![cell("Order"), cell("Customer"), cell("Amount")],
                rows: (0..rows)
                    .map(|n| {
                        vec![
                            linked(&format!("#{n}"), &format!("https://shop.example/{n}")),
                            cell(&format!("Customer {n} of the northern region")),
                            cell(&format!("{n}.00")),
                        ]
                    })
                    .collect(),
                align: vec![CellAlign::Start, CellAlign::Start, CellAlign::End],
                truncated,
            }))
        };
        let whole = PreparedTable::new(match &table(200, true) {
            BodyBlock::Table(t) => t,
            _ => unreachable!(),
        });
        let body = PreparedBody::new(&RenderedBody {
            blocks: vec![para("Your export:"), table(200, true), para("Thanks.")],
            ..Default::default()
        });
        let pieces: Vec<&PreparedTable> = body
            .blocks
            .iter()
            .filter_map(|block| match block {
                PreparedBlock::Table(table) => Some(table.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(pieces.len(), 200usize.div_ceil(TABLE_PIECE_ROWS));
        assert_eq!(body.blocks.len(), pieces.len() + 2);
        for (n, piece) in pieces.iter().enumerate() {
            assert!((1..=TABLE_PIECE_ROWS).contains(&piece.rows.len()));
            assert_eq!(piece.continued, n > 0);
            assert_eq!(
                piece.header.is_empty(),
                n > 0,
                "only the first has the header"
            );
            assert_eq!(piece.truncated, n + 1 == pieces.len(), "the note goes last");
            assert_eq!(
                piece.widths, whole.widths,
                "every piece has the same columns"
            );
            assert_eq!(piece.align, whole.align);
        }
        // Nothing is lost or reordered, and the pieces sit flush.
        let rows: Vec<&Vec<PreparedText>> = pieces.iter().flat_map(|p| &p.rows).collect();
        assert_eq!(rows.len(), 200);
        assert!(rows.iter().zip(&whole.rows).all(|(a, b)| *a == b));
        assert_eq!(body.links.len(), 200);
        assert_eq!(body.links[199].1.url.as_ref(), "https://shop.example/199");
        for index in 2..=pieces.len() {
            assert_eq!(body.space_before(index), px(0.));
        }
        assert_eq!(body.space_before(1), px(12.));
        let unsplit = {
            let mut text = String::from("Your export:\n");
            text.push_str("Order\tCustomer\tAmount\n");
            for row in &whole.rows {
                let cells: Vec<&str> = row.iter().map(|c| c.text.as_ref()).collect();
                text.push_str(&cells.join("\t"));
                text.push('\n');
            }
            text.push_str("Thanks.");
            text
        };
        assert_eq!(body.to_plain_text(), unsplit);

        // Wide cells cut a table with few rows too; a short table stays whole.
        let wide = |n: usize| cell(&"wide cell text ".repeat(30 + n % 2));
        let few = PreparedBody::new(&RenderedBody {
            blocks: vec![BodyBlock::Table(Box::new(TableBlock {
                header: Vec::new(),
                rows: (0..10)
                    .map(|n| vec![wide(n), wide(n + 1), wide(n)])
                    .collect(),
                align: Vec::new(),
                truncated: false,
            }))],
            ..Default::default()
        });
        assert!(few.blocks.len() > 1, "{} pieces", few.blocks.len());
        assert!(few.blocks.iter().all(|block| matches!(block,
            PreparedBlock::Table(t) if t.texts().map(|c| c.text.len()).sum::<usize>()
                <= MAX_BLOCK_BYTES || t.rows.len() == 1)));
        let short = PreparedBody::new(&RenderedBody {
            blocks: vec![table(TABLE_PIECE_ROWS, false)],
            ..Default::default()
        });
        assert_eq!(short.blocks.len(), 1);

        // Quoted history folds as before: one long table in it is still one
        // block, not enough to fold mid-message.
        let history = BlockAttrs {
            history: true,
            ..Default::default()
        };
        let quoted = PreparedBody::new(&RenderedBody {
            blocks: vec![
                para("See the numbers."),
                styled(table(40, false), history),
                para("Thanks."),
            ],
            ..Default::default()
        });
        assert!(quoted.blocks.len() > 3);
        assert!(quoted.folds.is_empty(), "{:?}", quoted.folds);
        let trailing = PreparedBody::new(&RenderedBody {
            blocks: vec![para("See below."), styled(table(40, false), history)],
            ..Default::default()
        });
        assert_eq!(trailing.folds.len(), 1);
        assert_eq!(trailing.folds[0].blocks, 1..trailing.blocks.len());
        assert_eq!(trailing.folds[0].lines, 41, "40 rows and the header");
    }

    #[test]
    fn tables_get_column_shares_and_alignment() {
        let cell = |t: &str| rumomail_core::TableCell {
            spans: vec![span(t)],
        };
        let body = PreparedBody::new(&RenderedBody {
            blocks: vec![BodyBlock::Table(Box::new(TableBlock {
                header: vec![cell("Date"), cell("Description"), cell("Amount")],
                rows: vec![vec![
                    cell("Dec 01"),
                    cell("Coffee Roasters Ltd — beans, 1 kg"),
                    cell("−€24.90"),
                ]],
                align: vec![CellAlign::Start, CellAlign::Start, CellAlign::End],
                truncated: false,
            }))],
            blocked_remote_images: 0,
        });
        let PreparedBlock::Table(table) = &body.blocks[0] else {
            panic!()
        };
        let sum: f32 = table.widths.iter().sum();
        assert!((sum - 1.).abs() < 0.001);
        assert!(table.widths[1] > table.widths[0] && table.widths[1] > table.widths[2]);
        assert_eq!(table.align[2], CellAlign::End);
        assert_eq!(
            body.to_plain_text(),
            "Date\tDescription\tAmount\nDec 01\tCoffee Roasters Ltd — beans, 1 kg\t−€24.90"
        );
    }
}
