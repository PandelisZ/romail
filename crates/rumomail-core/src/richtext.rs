//! The rich-text document the composer edits and the HTML it is sent as.
//!
//! ## Contract
//!
//! * The composer's document is a [`RichText`]: a list of the same
//!   [`BodyBlock`]s / [`TextSpan`]s the reader displays. There is no HTML in
//!   the editor and none is ever parsed from user input; pasted content is
//!   inserted as plain text.
//! * `Draft::rich` holds the document; `Draft::body` always holds its plain
//!   text mirror ([`RichText::to_plain`]), so every consumer that only knows
//!   plain text (search, AI, MCP, the outbox's exactly-once comparison, old
//!   builds) keeps working.
//! * A draft whose document [`RichText::is_plain`] is sent as `text/plain`
//!   exactly as before. Otherwise it is sent as `multipart/alternative`:
//!   `text/plain` = [`crate::model::Draft::full_text`], `text/html` =
//!   [`draft_html`].
//! * **The HTML is safe by construction**: [`RichText::to_html`] emits only
//!   the tags in [`ALLOWED_TAGS`], no attributes except `href` on `<a>`
//!   (`http:`, `https:` and `mailto:` only), and escapes all text. This is
//!   the *outgoing* path; it shares nothing with, and must not relax, the
//!   reader's sanitiser for incoming mail (`rumomail-gmail::mime::render_body`),
//!   which must still reduce this HTML to the same blocks (round-trip test in
//!   `rumomail-gmail`).
//!
//! Formatting commands and their default keys (`cmd-b`, `cmd-i`, `cmd-u`,
//! …) are [`InlineStyle`] / [`BlockStyle`]; applying them to a selection is
//! the editor's job (`rumomail-app/src/ui/composer`).

use crate::model::{BodyBlock, Draft, TextSpan};
use serde::{Deserialize, Serialize};

/// Every tag [`RichText::to_html`] can emit.
pub const ALLOWED_TAGS: [&str; 17] = [
    "p",
    "br",
    "b",
    "i",
    "u",
    "s",
    "code",
    "a",
    "ul",
    "ol",
    "li",
    "blockquote",
    "pre",
    "h1",
    "h2",
    "h3",
    "hr",
];

/// Deepest list / quote nesting kept.
pub const MAX_DEPTH: u8 = 6;

/// Character-level formatting the composer can toggle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InlineStyle {
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Code,
}

impl InlineStyle {
    pub const ALL: [InlineStyle; 5] = [
        InlineStyle::Bold,
        InlineStyle::Italic,
        InlineStyle::Underline,
        InlineStyle::Strikethrough,
        InlineStyle::Code,
    ];

    pub fn is_set(self, span: &TextSpan) -> bool {
        match self {
            InlineStyle::Bold => span.bold,
            InlineStyle::Italic => span.italic,
            InlineStyle::Underline => span.underline,
            InlineStyle::Strikethrough => span.strikethrough,
            InlineStyle::Code => span.code,
        }
    }

    pub fn set(self, span: &mut TextSpan, on: bool) {
        match self {
            InlineStyle::Bold => span.bold = on,
            InlineStyle::Italic => span.italic = on,
            InlineStyle::Underline => span.underline = on,
            InlineStyle::Strikethrough => span.strikethrough = on,
            InlineStyle::Code => span.code = on,
        }
    }
}

/// Paragraph-level formatting the composer can apply to the current block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockStyle {
    Paragraph,
    BulletList,
    NumberedList,
    Quote,
}

/// A composer document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RichText {
    pub blocks: Vec<BodyBlock>,
}

impl RichText {
    /// Plain text as a document: blank lines separate paragraphs, single
    /// line breaks stay inside a paragraph.
    pub fn from_plain(text: &str) -> Self {
        let text = text.replace("\r\n", "\n");
        let blocks = text
            .split("\n\n")
            .map(|p| BodyBlock::Paragraph {
                spans: if p.is_empty() {
                    Vec::new()
                } else {
                    vec![TextSpan::plain(p)]
                },
            })
            .collect();
        RichText { blocks }
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.iter().all(|b| match b {
            BodyBlock::Paragraph { spans }
            | BodyBlock::Heading { spans, .. }
            | BodyBlock::Quote { spans, .. }
            | BodyBlock::ListItem { spans, .. } => spans.iter().all(|s| s.text.trim().is_empty()),
            BodyBlock::Preformatted { text } => text.trim().is_empty(),
            BodyBlock::Rule => false,
            BodyBlock::ImagePlaceholder { .. } | BodyBlock::Image(_) => true,
            // Round-4 reader blocks are not edited in the composer; they
            // only arrive here from outside and read as their text.
            other => other.plain_text().trim().is_empty(),
        })
    }

    /// True when the document carries no formatting at all, i.e. sending it
    /// as `text/plain` loses nothing.
    pub fn is_plain(&self) -> bool {
        self.blocks.iter().all(|b| match b {
            BodyBlock::Paragraph { spans } => spans
                .iter()
                .all(|s| !InlineStyle::ALL.iter().any(|style| style.is_set(s)) && s.link.is_none()),
            BodyBlock::ImagePlaceholder { .. } => true,
            _ => false,
        })
    }

    /// A copy that is safe to store and send: unusable link targets are
    /// removed (the text stays), depths and heading levels are clamped,
    /// control characters other than line breaks and tabs are dropped,
    /// image placeholders and empty spans are removed.
    pub fn sanitized(&self) -> RichText {
        fn clean_text(text: &str) -> String {
            text.chars()
                .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
                .collect()
        }
        fn clean_spans(spans: &[TextSpan]) -> Vec<TextSpan> {
            spans
                .iter()
                .filter(|s| !s.text.is_empty())
                .map(|s| TextSpan {
                    text: clean_text(&s.text),
                    link: s.link.as_deref().and_then(safe_link).map(str::to_owned),
                    ..s.clone()
                })
                .collect()
        }
        let depth = |d: u8| d.clamp(1, MAX_DEPTH);
        let blocks = self
            .blocks
            .iter()
            .filter_map(|b| {
                Some(match b {
                    BodyBlock::Paragraph { spans } => BodyBlock::Paragraph {
                        spans: clean_spans(spans),
                    },
                    BodyBlock::Heading { level, spans } => BodyBlock::Heading {
                        level: (*level).clamp(1, 3),
                        spans: clean_spans(spans),
                    },
                    BodyBlock::Quote { depth: d, spans } => BodyBlock::Quote {
                        depth: depth(*d),
                        spans: clean_spans(spans),
                    },
                    BodyBlock::ListItem {
                        depth: d,
                        ordinal,
                        spans,
                    } => BodyBlock::ListItem {
                        depth: depth(*d),
                        ordinal: *ordinal,
                        spans: clean_spans(spans),
                    },
                    BodyBlock::Preformatted { text } => BodyBlock::Preformatted {
                        text: clean_text(text),
                    },
                    BodyBlock::Rule => BodyBlock::Rule,
                    BodyBlock::ImagePlaceholder { .. } | BodyBlock::Image(_) => return None,
                    // Round-4 reader blocks (tables, buttons, forwarded
                    // cards, styled blocks) are flattened to a paragraph of
                    // their text: the composer's model stays the round-3 set.
                    other => {
                        let text = clean_text(&other.plain_text());
                        if text.trim().is_empty() {
                            return None;
                        }
                        BodyBlock::Paragraph {
                            spans: vec![TextSpan::plain(text)],
                        }
                    }
                })
            })
            .collect();
        RichText { blocks }
    }

    /// The plain-text mirror: what `Draft::body` holds and what the
    /// `text/plain` alternative says. Paragraphs are separated by a blank
    /// line; list items become `- ` / `1. ` lines, quotes `> ` lines.
    pub fn to_plain(&self) -> String {
        let mut out = String::new();
        let mut previous: Option<&BodyBlock> = None;
        for block in &self.blocks {
            if matches!(
                block,
                BodyBlock::ImagePlaceholder { .. } | BodyBlock::Image(_)
            ) {
                continue;
            }
            if let Some(prev) = previous {
                let tight = matches!(
                    (prev, block),
                    (BodyBlock::ListItem { .. }, BodyBlock::ListItem { .. })
                        | (BodyBlock::Quote { .. }, BodyBlock::Quote { .. })
                );
                out.push_str(if tight { "\n" } else { "\n\n" });
            }
            let text_of =
                |spans: &[TextSpan]| spans.iter().map(|s| s.text.as_str()).collect::<String>();
            match block {
                BodyBlock::Paragraph { spans } | BodyBlock::Heading { spans, .. } => {
                    out.push_str(&text_of(spans));
                }
                BodyBlock::Quote { depth, spans } => {
                    let prefix = "> ".repeat(usize::from((*depth).clamp(1, MAX_DEPTH)));
                    let text = text_of(spans);
                    for (i, line) in text.split('\n').enumerate() {
                        if i > 0 {
                            out.push('\n');
                        }
                        out.push_str(&prefix);
                        out.push_str(line);
                    }
                }
                BodyBlock::ListItem {
                    depth,
                    ordinal,
                    spans,
                } => {
                    let indent = usize::from((*depth).clamp(1, MAX_DEPTH)) - 1;
                    out.push_str(&"  ".repeat(indent));
                    match ordinal {
                        Some(n) => out.push_str(&format!("{n}. ")),
                        None => out.push_str("- "),
                    }
                    out.push_str(&text_of(spans).replace('\n', " "));
                }
                BodyBlock::Preformatted { text } => out.push_str(text),
                BodyBlock::Rule => out.push_str("---"),
                BodyBlock::ImagePlaceholder { .. } => {}
                other => out.push_str(&other.plain_text()),
            }
            previous = Some(block);
        }
        out
    }

    /// The HTML fragment for the `text/html` alternative (no `<html>` /
    /// `<body>` wrapper). Sanitises first; see the module docs for the
    /// guarantees.
    pub fn to_html(&self) -> String {
        let doc = self.sanitized();
        let mut out = String::new();
        // Open lists, innermost last; `true` = ordered.
        let mut lists: Vec<bool> = Vec::new();
        let mut quote_depth: u8 = 0;

        fn close_lists(out: &mut String, lists: &mut Vec<bool>, down_to: usize) {
            while lists.len() > down_to {
                let ordered = lists.pop().unwrap_or(false);
                out.push_str(if ordered { "</li></ol>" } else { "</li></ul>" });
            }
        }
        fn set_quote(out: &mut String, current: &mut u8, target: u8) {
            while *current > target {
                out.push_str("</blockquote>");
                *current -= 1;
            }
            while *current < target {
                out.push_str("<blockquote>");
                *current += 1;
            }
        }

        for block in &doc.blocks {
            if !matches!(block, BodyBlock::ListItem { .. }) {
                close_lists(&mut out, &mut lists, 0);
            }
            if !matches!(block, BodyBlock::Quote { .. }) {
                set_quote(&mut out, &mut quote_depth, 0);
            }
            match block {
                BodyBlock::Paragraph { spans } => {
                    out.push_str("<p>");
                    if spans.is_empty() {
                        out.push_str("<br>");
                    }
                    push_spans(&mut out, spans);
                    out.push_str("</p>");
                }
                BodyBlock::Heading { level, spans } => {
                    out.push_str(&format!("<h{level}>"));
                    push_spans(&mut out, spans);
                    out.push_str(&format!("</h{level}>"));
                }
                BodyBlock::Quote { depth, spans } => {
                    set_quote(&mut out, &mut quote_depth, *depth);
                    out.push_str("<p>");
                    push_spans(&mut out, spans);
                    out.push_str("</p>");
                }
                BodyBlock::ListItem {
                    depth,
                    ordinal,
                    spans,
                } => {
                    let depth = usize::from(*depth);
                    let ordered = ordinal.is_some();
                    close_lists(&mut out, &mut lists, depth);
                    if lists.len() == depth {
                        if lists.last() == Some(&ordered) {
                            out.push_str("</li>");
                        } else {
                            close_lists(&mut out, &mut lists, depth - 1);
                        }
                    }
                    while lists.len() < depth {
                        out.push_str(if ordered { "<ol>" } else { "<ul>" });
                        lists.push(ordered);
                        if lists.len() < depth {
                            out.push_str("<li>");
                        }
                    }
                    out.push_str("<li>");
                    push_spans(&mut out, spans);
                }
                BodyBlock::Preformatted { text } => {
                    out.push_str("<pre>");
                    out.push_str(&escape(text));
                    out.push_str("</pre>");
                }
                BodyBlock::Rule => out.push_str("<hr>"),
                BodyBlock::ImagePlaceholder { .. } => {}
                // `sanitized()` has already flattened round-4 blocks.
                other => {
                    out.push_str("<p>");
                    out.push_str(&escape(&other.plain_text()));
                    out.push_str("</p>");
                }
            }
        }
        close_lists(&mut out, &mut lists, 0);
        set_quote(&mut out, &mut quote_depth, 0);
        out
    }
}

/// The link target if it may be sent: `http:`, `https:` or `mailto:`,
/// without control characters or whitespace, at most 2,048 bytes.
pub fn safe_link(url: &str) -> Option<&str> {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    let allowed = ["http://", "https://", "mailto:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme) && url.len() > scheme.len());
    (allowed && url.len() <= 2048 && !url.chars().any(|c| c.is_control() || c.is_whitespace()))
        .then_some(url)
}

/// Escape text for HTML element content and double-quoted attributes.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn push_spans(out: &mut String, spans: &[TextSpan]) {
    for span in spans {
        let mut close: Vec<&str> = Vec::new();
        if let Some(link) = span.link.as_deref().and_then(safe_link) {
            out.push_str("<a href=\"");
            out.push_str(&escape(link));
            out.push_str("\">");
            close.push("</a>");
        }
        for (on, open, end) in [
            (span.bold, "<b>", "</b>"),
            (span.italic, "<i>", "</i>"),
            (span.underline, "<u>", "</u>"),
            (span.strikethrough, "<s>", "</s>"),
            (span.code, "<code>", "</code>"),
        ] {
            if on {
                out.push_str(open);
                close.push(end);
            }
        }
        out.push_str(&escape(&span.text).replace('\n', "<br>"));
        for end in close.iter().rev() {
            out.push_str(end);
        }
    }
}

/// The HTML alternative of a draft, or `None` when the draft is plain text
/// (no document, or a document without formatting) and must be sent as
/// `text/plain` only. The quoted original follows the user's text: a
/// reply's attribution, then the original in `<blockquote type="cite">`
/// with its paragraphs and line breaks and without the `>` markers of the
/// text part (see [`crate::quote::quote_html`]), escaped.
pub fn draft_html(draft: &Draft) -> Option<String> {
    let rich = draft.rich.as_ref().filter(|r| !r.is_plain())?;
    let mut html = rich.to_html();
    if let Some(quoted) = draft.quoted.as_deref().filter(|q| !q.is_empty()) {
        html.push_str(&crate::quote::quote_html(
            quoted,
            draft.mode == crate::model::ComposeMode::Forward,
        ));
    }
    Some(html)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{AccountId, DraftId};

    fn span(text: &str) -> TextSpan {
        TextSpan::plain(text)
    }
    fn item(depth: u8, ordinal: Option<u32>, text: &str) -> BodyBlock {
        BodyBlock::ListItem {
            depth,
            ordinal,
            spans: vec![span(text)],
        }
    }

    #[test]
    fn plain_round_trip() {
        let text = "Hello Ada,\nsecond line\n\nNext paragraph\n\n\nafter an empty one";
        let doc = RichText::from_plain(text);
        // A third line break stays inside the following paragraph, so the
        // round trip is exact for any text.
        assert_eq!(doc.blocks.len(), 3);
        assert!(doc.is_plain());
        assert!(!doc.is_empty());
        assert_eq!(doc.to_plain(), text);
        assert!(RichText::from_plain("").is_empty());
        assert!(RichText::from_plain("  \n").is_empty());
        assert_eq!(RichText::from_plain("a\r\n\r\nb").to_plain(), "a\n\nb");
        assert_eq!(
            doc.to_html(),
            "<p>Hello Ada,<br>second line</p><p>Next paragraph</p>\
             <p><br>after an empty one</p>"
        );
    }

    #[test]
    fn inline_styles_nest_and_text_is_escaped() {
        let doc = RichText {
            blocks: vec![BodyBlock::Paragraph {
                spans: vec![
                    span("1 < 2 & \"x\" "),
                    TextSpan {
                        text: "bold-italic".into(),
                        bold: true,
                        italic: true,
                        ..TextSpan::default()
                    },
                    TextSpan {
                        text: "u".into(),
                        underline: true,
                        strikethrough: true,
                        ..TextSpan::default()
                    },
                    TextSpan {
                        text: "let x = <T>;".into(),
                        code: true,
                        ..TextSpan::default()
                    },
                    TextSpan {
                        text: "site".into(),
                        link: Some("https://example.com/?a=1&b=\"2\"".into()),
                        bold: true,
                        ..TextSpan::default()
                    },
                ],
            }],
        };
        assert!(!doc.is_plain());
        assert_eq!(
            doc.to_html(),
            "<p>1 &lt; 2 &amp; &quot;x&quot; <b><i>bold-italic</i></b><u><s>u</s></u>\
             <code>let x = &lt;T&gt;;</code>\
             <a href=\"https://example.com/?a=1&amp;b=&quot;2&quot;\"><b>site</b></a></p>"
        );
        assert_eq!(doc.to_plain(), "1 < 2 & \"x\" bold-italiculet x = <T>;site");
        for style in InlineStyle::ALL {
            let mut s = TextSpan::plain("x");
            assert!(!style.is_set(&s));
            style.set(&mut s, true);
            assert!(style.is_set(&s));
        }
    }

    #[test]
    fn hostile_links_and_markup_cannot_get_out() {
        for bad in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "data:text/html,<script>x</script>",
            "file:///etc/passwd",
            "https://",
            "https://a.example/ onmouseover=x",
            "//a.example",
        ] {
            let doc = RichText {
                blocks: vec![BodyBlock::Paragraph {
                    spans: vec![TextSpan {
                        text: "<script>alert(1)</script>".into(),
                        link: Some(bad.into()),
                        ..TextSpan::default()
                    }],
                }],
            };
            let html = doc.to_html();
            assert_eq!(safe_link(bad), None, "{bad}");
            assert!(!html.contains("<a"), "{bad}: {html}");
            assert!(!html.contains("<script"), "{bad}: {html}");
            assert!(!html.contains("javascript:"), "{bad}: {html}");
        }
        // A quote inside an otherwise valid URL stays inside the attribute.
        assert_eq!(
            safe_link("https://a.example/\"><script>"),
            Some("https://a.example/\"><script>")
        );
        let doc = RichText {
            blocks: vec![BodyBlock::Paragraph {
                spans: vec![TextSpan {
                    text: "x".into(),
                    link: Some("https://a.example/\"><script>".into()),
                    ..TextSpan::default()
                }],
            }],
        };
        assert_eq!(
            doc.to_html(),
            "<p><a href=\"https://a.example/&quot;&gt;&lt;script&gt;\">x</a></p>"
        );
        assert_eq!(safe_link(" mailto:a@b.c "), Some("mailto:a@b.c"));
        assert_eq!(safe_link("mailto:"), None);
        assert_eq!(safe_link("https://a b"), None);
    }

    #[test]
    fn only_allowed_tags_are_emitted() {
        let doc = RichText {
            blocks: vec![
                BodyBlock::Heading {
                    level: 9,
                    spans: vec![span("Title")],
                },
                item(1, None, "a"),
                item(2, Some(1), "a1"),
                item(2, Some(2), "a2"),
                item(1, None, "b"),
                item(1, Some(1), "one"),
                BodyBlock::Quote {
                    depth: 1,
                    spans: vec![span("q1")],
                },
                BodyBlock::Quote {
                    depth: 2,
                    spans: vec![span("q2")],
                },
                BodyBlock::Preformatted {
                    text: "fn main() {}\n<b>".into(),
                },
                BodyBlock::Rule,
                BodyBlock::ImagePlaceholder { alt: "x".into() },
                item(3, None, "deep"),
            ],
        };
        let html = doc.to_html();
        assert_eq!(
            html,
            "<h3>Title</h3>\
             <ul><li>a<ol><li>a1</li><li>a2</li></ol></li><li>b</li></ul>\
             <ol><li>one</li></ol>\
             <blockquote><p>q1</p><blockquote><p>q2</p></blockquote></blockquote>\
             <pre>fn main() {}\n&lt;b&gt;</pre><hr>\
             <ul><li><ul><li><ul><li>deep</li></ul></li></ul></li></ul>"
        );
        // Every tag that appears is on the allow-list, and tags balance.
        let mut rest = html.as_str();
        let mut stack: Vec<String> = Vec::new();
        while let Some(open) = rest.find('<') {
            let end = rest[open..].find('>').unwrap() + open;
            let tag = &rest[open + 1..end];
            rest = &rest[end + 1..];
            let (closing, name) = match tag.strip_prefix('/') {
                Some(name) => (true, name),
                None => (false, tag.split(' ').next().unwrap()),
            };
            assert!(ALLOWED_TAGS.contains(&name), "{name}");
            if closing {
                assert_eq!(stack.pop().as_deref(), Some(name));
            } else if !matches!(name, "br" | "hr") {
                stack.push(name.to_owned());
            }
        }
        assert!(stack.is_empty());

        assert_eq!(
            doc.to_plain(),
            "Title\n\n- a\n  1. a1\n  2. a2\n- b\n1. one\n\n> q1\n> > q2\n\n\
             fn main() {}\n<b>\n\n---\n\n    - deep"
        );
        assert!(!doc.is_plain());
    }

    #[test]
    fn sanitising_cleans_without_losing_text() {
        let doc = RichText {
            blocks: vec![
                BodyBlock::Paragraph {
                    spans: vec![
                        TextSpan {
                            text: "click\u{0}me\u{7}".into(),
                            link: Some("javascript:x".into()),
                            ..TextSpan::default()
                        },
                        span(""),
                    ],
                },
                BodyBlock::Quote {
                    depth: 0,
                    spans: vec![span("q")],
                },
                item(200, None, "far"),
            ],
        };
        let clean = doc.sanitized();
        assert_eq!(
            clean.blocks[0],
            BodyBlock::Paragraph {
                spans: vec![span("clickme")]
            }
        );
        assert!(matches!(clean.blocks[1], BodyBlock::Quote { depth: 1, .. }));
        assert!(matches!(
            clean.blocks[2],
            BodyBlock::ListItem {
                depth: MAX_DEPTH,
                ..
            }
        ));
    }

    #[test]
    fn draft_html_only_for_formatted_drafts() {
        let mut draft = Draft::new(DraftId::new("local:1"), AccountId(1));
        draft.body = "hi".into();
        assert_eq!(draft_html(&draft), None, "no document");
        draft.rich = Some(RichText::from_plain("hi"));
        assert_eq!(draft_html(&draft), None, "unformatted document");
        draft.rich = Some(RichText {
            blocks: vec![BodyBlock::Paragraph {
                spans: vec![TextSpan {
                    text: "hi".into(),
                    bold: true,
                    ..TextSpan::default()
                }],
            }],
        });
        draft.quoted = Some("> <b>old</b>".into());
        assert_eq!(
            draft_html(&draft).as_deref(),
            Some(
                "<p><b>hi</b></p><blockquote type=\"cite\"><p>&lt;b&gt;old&lt;/b&gt;</p></blockquote>"
            )
        );
        // The document round-trips through the draft's JSON.
        let json = serde_json::to_string(&draft).unwrap();
        assert_eq!(serde_json::from_str::<Draft>(&json).unwrap(), draft);
    }
}
