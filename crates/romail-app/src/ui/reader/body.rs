//! Message bodies: from the sanitised block model to ready-to-draw text.
//!
//! [`PreparedBody::new`] runs once per message on the background executor
//! when a thread is loaded: it flattens every block's spans into one string
//! with style and link ranges, drops empty blocks and works out which runs
//! of quoted text fold away. [`render_prepared`] only turns that into
//! elements.
//!
//! **Security.** Nothing here interprets HTML, fetches anything or follows
//! a link by itself. Text comes from `MailService::render_body`; a link is
//! opened only by an explicit click (or the `w` picker) and only when
//! [`is_safe_link`] accepts its scheme. The hover text of a link always
//! shows where it really goes, and says so when the visible text names a
//! different site ([`link_mismatch`]).

use crate::theme::{Theme, radius, space, text};
use crate::ui::components::{Icon, IconName, tooltip};
use gpui::{
    AnyElement, App, ClickEvent, FontStyle, FontWeight, HighlightStyle, InteractiveText,
    SharedString, StrikethroughStyle, StyledText, UnderlineStyle, Window, div, prelude::*, px,
};
use romail_core::{BodyBlock, RenderedBody, TextSpan};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

/// Link targets the reader is willing to hand to the system.
pub fn is_safe_link(url: &str) -> bool {
    let lower = url.trim_start().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

/// The host a web address points at (`www.` dropped, lower-cased). Works on
/// full URLs and on bare `example.com/path` text. Anything before an `@` in
/// the authority is user info, not the host.
pub fn link_host(target: &str) -> Option<String> {
    let trimmed = target.trim();
    let lower = trimmed.to_ascii_lowercase();
    let rest = if let Some(rest) = lower.strip_prefix("https://") {
        rest
    } else if let Some(rest) = lower.strip_prefix("http://") {
        rest
    } else if lower.contains("://") || lower.starts_with("mailto:") {
        return None;
    } else {
        lower.as_str()
    };
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default();
    let host = host.strip_prefix("www.").unwrap_or(host);
    let plausible = host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host
            .chars()
            .all(|c| c.is_alphanumeric() || c == '.' || c == '-');
    plausible.then(|| host.to_owned())
}

/// The visible text of a link names one site and the link goes to another
/// (`paypal.com` leading to `evil.example`): the classic phishing shape.
pub fn link_mismatch(visible: &str, url: &str) -> bool {
    let visible = visible.trim();
    if visible.contains(char::is_whitespace) {
        return false;
    }
    match (link_host(visible), link_host(url)) {
        (Some(shown), Some(actual)) => shown != actual,
        _ => false,
    }
}

/// What hovering a link shows: the real destination, flagged when the text
/// suggests another one.
pub fn link_tooltip(visible: &str, url: &str) -> String {
    const MAX: usize = 160;
    let mut shown: String = url.chars().take(MAX).collect();
    if url.chars().count() > MAX {
        shown.push('…');
    }
    if link_mismatch(visible, url) {
        format!(
            "Careful: this link goes to {}, not where its text says. {shown}",
            link_host(url).unwrap_or_default()
        )
    } else {
        shown
    }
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
}

impl RunStyle {
    fn is_plain(&self) -> bool {
        *self == RunStyle::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedLink {
    pub range: Range<usize>,
    pub url: SharedString,
    pub tooltip: SharedString,
    pub mismatch: bool,
}

/// Spans flattened to one string with style and link ranges (byte offsets
/// on character boundaries, ascending, non-overlapping).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedText {
    pub text: SharedString,
    pub runs: Vec<(Range<usize>, RunStyle)>,
    pub links: Arc<[PreparedLink]>,
}

impl PreparedText {
    pub fn new(spans: &[TextSpan]) -> Self {
        let mut out = String::new();
        let mut runs: Vec<(Range<usize>, RunStyle)> = Vec::new();
        let mut links: Vec<PreparedLink> = Vec::new();
        for span in spans {
            let start = out.len();
            // Control characters have no business in display text; bidi
            // overrides in particular can make a link read as another one.
            out.extend(span.text.chars().filter(|c| !is_hidden_control(*c)));
            let range = start..out.len();
            if range.is_empty() {
                continue;
            }
            let link = span.link.as_deref().filter(|url| is_safe_link(url));
            let style = RunStyle {
                bold: span.bold,
                italic: span.italic,
                underline: span.underline,
                strikethrough: span.strikethrough,
                code: span.code,
                link: link.is_some(),
            };
            if !style.is_plain() {
                runs.push((range.clone(), style));
            }
            if let Some(url) = link {
                let visible = &out[range.clone()];
                links.push(PreparedLink {
                    tooltip: link_tooltip(visible, url).into(),
                    mismatch: link_mismatch(visible, url),
                    url: url.to_owned().into(),
                    range,
                });
            }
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
        marker: SharedString,
        text: PreparedText,
    },
    Preformatted(SharedString),
    Rule,
    Image(SharedString),
}

impl PreparedBlock {
    fn is_quote(&self) -> bool {
        matches!(self, PreparedBlock::Quote { .. })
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
    pub folds: Vec<QuoteFold>,
    pub blocked_remote_images: u32,
    /// Every safe link of the body in reading order (the `w` picker).
    pub links: Vec<(SharedString, PreparedLink)>,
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

fn find_folds(blocks: &[PreparedBlock]) -> Vec<QuoteFold> {
    let mut folds = Vec::new();
    let mut index = 0;
    while index < blocks.len() {
        if !blocks[index].is_quote() {
            index += 1;
            continue;
        }
        let start = index;
        while index < blocks.len() && blocks[index].is_quote() {
            index += 1;
        }
        let trailing = index == blocks.len();
        if index - start < FOLD_MIN_BLOCKS && !trailing {
            continue;
        }
        let lines = blocks[start..index]
            .iter()
            .map(|block| match block {
                PreparedBlock::Quote { text, .. } => text.text.lines().count().max(1),
                _ => 1,
            })
            .sum();
        let with_attribution = start > 0
            && folds
                .last()
                .is_none_or(|fold: &QuoteFold| fold.blocks.end < start)
            && matches!(&blocks[start - 1], PreparedBlock::Paragraph(text) if is_attribution(&text.text));
        folds.push(QuoteFold {
            blocks: if with_attribution { start - 1 } else { start }..index,
            lines,
        });
    }
    folds
}

impl PreparedBody {
    pub fn new(body: &RenderedBody) -> Self {
        let mut blocks = Vec::with_capacity(body.blocks.len());
        for block in &body.blocks {
            let prepared = match block {
                BodyBlock::Paragraph { spans } => {
                    PreparedBlock::Paragraph(PreparedText::new(spans))
                }
                BodyBlock::Heading { level, spans } => PreparedBlock::Heading {
                    level: (*level).clamp(1, 6),
                    text: PreparedText::new(spans),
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
                        Some(n) => format!("{n}.").into(),
                        None => "•".into(),
                    },
                    text: PreparedText::new(spans),
                },
                BodyBlock::Preformatted { text } => {
                    let cleaned: String = text.chars().filter(|c| !is_hidden_control(*c)).collect();
                    PreparedBlock::Preformatted(cleaned.trim_end().to_owned().into())
                }
                BodyBlock::Rule => PreparedBlock::Rule,
                BodyBlock::ImagePlaceholder { alt } => {
                    let alt: String = alt.chars().filter(|c| !is_hidden_control(*c)).collect();
                    PreparedBlock::Image(if alt.trim().is_empty() {
                        "Image not loaded".into()
                    } else {
                        format!("Image not loaded: {}", alt.trim()).into()
                    })
                }
            };
            let blank = match &prepared {
                PreparedBlock::Paragraph(text) | PreparedBlock::Heading { text, .. } => {
                    text.is_blank()
                }
                PreparedBlock::Preformatted(text) => text.trim().is_empty(),
                _ => false,
            };
            if !blank {
                blocks.push(prepared);
            }
        }
        let folds = find_folds(&blocks);
        let mut links = Vec::new();
        for block in &blocks {
            let text = match block {
                PreparedBlock::Paragraph(text)
                | PreparedBlock::Heading { text, .. }
                | PreparedBlock::Quote { text, .. }
                | PreparedBlock::ListItem { text, .. } => text,
                _ => continue,
            };
            for link in text.links.iter() {
                let visible: SharedString = text.text[link.range.clone()].to_owned().into();
                links.push((visible, link.clone()));
            }
        }
        Self {
            blocks,
            folds,
            blocked_remote_images: body.blocked_remote_images,
            links,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// The text as the user reads it with quotes shown, one block per line
    /// (copying a message).
    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            match block {
                PreparedBlock::Paragraph(text) | PreparedBlock::Heading { text, .. } => {
                    out.push_str(&text.text);
                }
                PreparedBlock::Quote { depth, text } => {
                    for line in text.text.lines() {
                        out.push_str(&">".repeat(usize::from(*depth)));
                        out.push(' ');
                        out.push_str(line);
                        out.push('\n');
                    }
                    continue;
                }
                PreparedBlock::ListItem { marker, text, .. } => {
                    out.push_str(marker);
                    out.push(' ');
                    out.push_str(&text.text);
                }
                PreparedBlock::Preformatted(text) => out.push_str(text),
                PreparedBlock::Rule => out.push_str("---"),
                PreparedBlock::Image(_) => continue,
            }
            out.push('\n');
        }
        out.truncate(out.trim_end().len());
        out
    }
}

fn highlight(style: RunStyle, theme: &Theme) -> HighlightStyle {
    HighlightStyle {
        color: style.link.then_some(theme.accent),
        font_weight: style.bold.then_some(FontWeight::SEMIBOLD),
        font_style: style.italic.then_some(FontStyle::Italic),
        background_color: style.code.then_some(theme.surface_active),
        underline: (style.underline || style.link).then(|| UnderlineStyle {
            thickness: px(1.),
            ..Default::default()
        }),
        strikethrough: style.strikethrough.then(|| StrikethroughStyle {
            thickness: px(1.),
            ..Default::default()
        }),
        ..Default::default()
    }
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
        return styled.into_any_element();
    }
    let ranges: Vec<Range<usize>> = prepared.links.iter().map(|l| l.range.clone()).collect();
    let (click_links, hover_links) = (prepared.links.clone(), prepared.links.clone());
    InteractiveText::new(("body-text", id), styled)
        .on_click(ranges, move |index, _window, cx| {
            // An explicit click on a link that the sanitiser and
            // `is_safe_link` both accepted: hand it to the system.
            if let Some(link) = click_links.get(index).filter(|l| is_safe_link(&l.url)) {
                cx.open_url(&link.url);
            }
        })
        .tooltip(move |index, window, cx| {
            hover_links
                .iter()
                .find(|link| link.range.contains(&index))
                .map(|link| tooltip::text(link.tooltip.clone(), None)(window, cx))
        })
        .into_any_element()
}

fn render_block(block: &PreparedBlock, id: usize, cx: &App) -> AnyElement {
    let theme = Theme::get(cx);
    match block {
        PreparedBlock::Paragraph(text) => div().child(render_text(text, id, cx)).into_any_element(),
        PreparedBlock::Heading { level, text } => {
            let (size, line) = match level {
                1 => (px(20.), px(28.)),
                2 => (px(17.), px(25.)),
                3 => (text::LG, px(22.)),
                _ => (text::BODY, px(21.)),
            };
            div()
                .pt(space::S1)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(size)
                .line_height(line)
                .when(*level >= 5, |el| el.text_color(theme.text_muted))
                .child(render_text(text, id, cx))
                .into_any_element()
        }
        PreparedBlock::Quote { depth, text } => {
            // One bar per quote level.
            let mut el = div().flex().text_color(theme.text_muted);
            for _ in 0..(*depth).min(5) {
                el = el.child(
                    div()
                        .flex_none()
                        .w(px(2.))
                        .mr(space::S2)
                        .rounded_full()
                        .bg(theme.border_strong),
                );
            }
            el.child(div().flex_1().min_w_0().child(render_text(text, id, cx)))
                .into_any_element()
        }
        PreparedBlock::ListItem {
            depth,
            marker,
            text,
        } => div()
            .flex()
            .gap(space::S2)
            .ml(space::S4 * f32::from(depth.saturating_sub(1).min(5)) + space::S1)
            .child(
                div()
                    .flex_none()
                    .min_w(px(14.))
                    .text_color(theme.text_faint)
                    .child(marker.clone()),
            )
            .child(div().flex_1().min_w_0().child(render_text(text, id, cx)))
            .into_any_element(),
        PreparedBlock::Preformatted(text) => div()
            .p(space::S3)
            .rounded(radius::MD)
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface_hover)
            .font_family(theme.font_mono.clone())
            .text_size(text::SM)
            .line_height(px(18.))
            .child(text.clone())
            .into_any_element(),
        PreparedBlock::Rule => div()
            .h(px(1.))
            .my(space::S1)
            .bg(theme.border)
            .into_any_element(),
        PreparedBlock::Image(label) => div()
            .flex()
            .items_center()
            .gap(space::S1_5)
            .text_size(text::SM)
            .text_color(theme.text_faint)
            .child(
                Icon::new(IconName::File)
                    .size(px(12.))
                    .color(theme.text_faint),
            )
            .child(label.clone())
            .into_any_element(),
    }
}

/// The click handler of a "show quoted text" toggle.
type ToggleQuotes = dyn Fn(&ClickEvent, &mut Window, &mut App);

/// Draw a prepared body. Folded quote runs are replaced by a toggle unless
/// `show_quotes`; `on_toggle_quotes` is called when one is clicked.
/// `message_index` only makes element ids unique.
pub fn render_prepared(
    body: &PreparedBody,
    message_index: usize,
    show_quotes: bool,
    on_toggle_quotes: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = Theme::get(cx);
    let on_toggle: Rc<ToggleQuotes> = Rc::new(on_toggle_quotes);
    let mut column = div()
        .flex()
        .flex_col()
        .gap(space::S2)
        .text_size(text::BODY)
        .line_height(px(21.))
        .text_color(theme.text);
    let mut folds = body.folds.iter().enumerate().peekable();
    let mut index = 0;
    while index < body.blocks.len() {
        let id = message_index * 100_000 + index;
        if let Some((fold_ix, fold)) = folds.peek().copied()
            && fold.blocks.start == index
        {
            folds.next();
            let on_toggle = on_toggle.clone();
            let label: SharedString = if show_quotes {
                "Hide quoted text".into()
            } else if fold.lines == 1 {
                "Show quoted text (1 line)".into()
            } else {
                format!("Show quoted text ({} lines)", fold.lines).into()
            };
            let hover = theme.surface_active;
            column = column.child(
                div().flex().child(
                    div()
                        .id(("quote-toggle", message_index * 1_000 + fold_ix))
                        .flex()
                        .items_center()
                        .gap(space::S1_5)
                        .h(px(20.))
                        .px(space::S2)
                        .rounded(radius::FULL)
                        .bg(theme.surface_hover)
                        .text_size(text::XS)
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
                ),
            );
            if !show_quotes {
                index = fold.blocks.end;
                continue;
            }
        }
        column = column.child(render_block(&body.blocks[index], id, cx));
        index += 1;
    }
    column.into_any_element()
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
    fn only_web_and_mail_links_are_safe() {
        assert!(is_safe_link("https://example.com/a?b=c"));
        assert!(is_safe_link("HTTP://example.com"));
        assert!(is_safe_link("mailto:someone@example.com"));
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,<script>",
            "romail://x",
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
        assert_eq!(prepared.text.as_ref(), "See the doc or this and `code`");
        assert_eq!(prepared.links.len(), 1);
        assert_eq!(prepared.links[0].range, 4..11);
        assert_eq!(prepared.links[0].url.as_ref(), "https://example.com");
        // The unsafe link is plain text: no style, no click target. The code
        // run is clipped to the trimmed text.
        assert_eq!(prepared.runs.len(), 2);
        assert_eq!(prepared.runs[0].0, 4..11);
        assert!(prepared.runs[0].1.bold && prepared.runs[0].1.link);
        assert_eq!(prepared.runs[1].0, 19..30);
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
        assert!(!link_mismatch(
            "see example.com today",
            "https://other.example"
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
            link_tooltip("x", &format!("https://example.com/{}", "a".repeat(400))).ends_with('…')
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
            matches!(&prepared.blocks[5], PreparedBlock::Image(label) if label.as_ref() == "Image not loaded: logo")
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
}
