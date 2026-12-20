//! Quoting the original in replies and forwards.
//!
//! A draft keeps its quoted original as plain text (`Draft::quoted`): an
//! attribution line ("On …, Ada wrote:") followed by the original with `> `
//! in front of **every** line (RFC 3676 style: a blank line is `>`, a line
//! that was already quoted gets one more `>`). That is exactly what the
//! `text/plain` part carries. Everything else is derived from it:
//!
//! * [`readable_text`]: the original as readable text when it is HTML only
//!   (paragraphs apart, line breaks kept), the input of [`cite`];
//! * [`cite`]: the `>` prefixing;
//! * [`split_quote`]: attribution and paragraphs again, without the
//!   markers, for the composer's quote block and for [`quote_html`] (the
//!   `<blockquote type="cite">` of the HTML part).

use crate::model::{BodyBlock, RenderedBody};
use crate::richtext::escape;

/// A rendered body as text to quote: one paragraph per block with a blank
/// line between paragraphs (items of one list stay together), the line
/// breaks inside a block kept, quoted history `>`-prefixed. Images are left
/// out; a button keeps its label and target.
pub fn readable_text(body: &RenderedBody) -> String {
    let mut out = String::new();
    // Depth and list-ness of the block written last.
    let mut previous: Option<(usize, bool)> = None;
    for block in &body.blocks {
        let (attrs, inner) = block.parts();
        let mut depth = usize::from(attrs.quote_depth);
        let mut list = false;
        let text = match inner {
            BodyBlock::Quote { depth: d, spans } => {
                depth = depth.max(usize::from(*d));
                BodyBlock::Paragraph {
                    spans: spans.clone(),
                }
                .plain_text()
            }
            BodyBlock::ListItem {
                depth: level,
                ordinal,
                ..
            } => {
                list = true;
                let indent = "   ".repeat(usize::from(level.saturating_sub(1)));
                let marker = match (attrs.continuation, ordinal) {
                    (true, _) => "  ".to_owned(),
                    (false, Some(n)) => format!("{n}. "),
                    (false, None) => "- ".to_owned(),
                };
                format!("{indent}{marker}{}", inner.plain_text())
            }
            BodyBlock::Image(_) | BodyBlock::ImagePlaceholder { .. } | BodyBlock::Rule => {
                continue;
            }
            BodyBlock::Button { label, link } => format!("{label} <{link}>"),
            BodyBlock::Table(_) => inner.plain_text().replace('\t', "  "),
            other => other.plain_text(),
        };
        let text = text.trim_matches('\n');
        if text.trim().is_empty() {
            continue;
        }
        if let Some((before, was_list)) = previous {
            out.push('\n');
            // Items of one list sit on consecutive lines.
            if !(list && was_list && before == depth) {
                out.push_str(&">".repeat(before.min(depth)));
                out.push('\n');
            }
        }
        for (ix, line) in text.lines().enumerate() {
            if ix > 0 {
                out.push('\n');
            }
            if depth > 0 {
                out.push_str(&">".repeat(depth));
                out.push(' ');
            }
            out.push_str(line.trim_end());
        }
        previous = Some((depth, list));
    }
    out
}

/// `text` with `> ` in front of every line: a blank line becomes `>`, a
/// line that is already quoted gets one more `>` (`>> older`). Trailing
/// blank lines are dropped.
pub fn cite(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    for (ix, line) in text.trim_end().lines().enumerate() {
        if ix > 0 {
            out.push('\n');
        }
        let line = line.trim_end();
        if line.is_empty() {
            out.push('>');
        } else if line.starts_with('>') {
            out.push('>');
            out.push_str(line);
        } else {
            out.push_str("> ");
            out.push_str(line);
        }
    }
    out
}

/// A piece of quoted text without its markers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuoteBlock {
    /// Lines of one paragraph (the line breaks are the sender's).
    Paragraph(Vec<String>),
    /// What was one quote level deeper.
    Cited(Vec<QuoteBlock>),
}

/// A quoted original taken apart again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuoteParts {
    /// The attribution of a reply ("On …, Ada wrote:"), or the header block
    /// of a forward.
    pub head: Vec<String>,
    /// The quoted text. For a reply this is normally one
    /// [`QuoteBlock::Cited`] holding the original.
    pub blocks: Vec<QuoteBlock>,
    /// Lines of the quoted text below the head (blank lines included).
    pub lines: usize,
}

/// Take `quoted` (as `Draft::quoted` holds it) apart: the head (a reply's
/// attribution: every line above the first `>` line; a forward's header:
/// every line above the first blank line), then the paragraphs, with every
/// run of `>` lines one [`QuoteBlock::Cited`] level deeper.
pub fn split_quote(quoted: &str, forward: bool) -> QuoteParts {
    let quoted = quoted.replace("\r\n", "\n");
    let lines: Vec<&str> = quoted.trim_end().lines().map(str::trim_end).collect();
    let head_len = if forward {
        lines
            .iter()
            .position(|line| line.is_empty())
            .unwrap_or(lines.len())
    } else {
        lines
            .iter()
            .position(|line| line.starts_with('>'))
            .unwrap_or(0)
    };
    let head: Vec<String> = lines[..head_len]
        .iter()
        .map(|line| (*line).to_owned())
        .filter(|line| !line.trim().is_empty())
        .collect();
    let body: Vec<&str> = {
        let rest = &lines[head_len..];
        let start = rest
            .iter()
            .position(|line| !line.is_empty())
            .unwrap_or(rest.len());
        rest[start..].to_vec()
    };
    QuoteParts {
        head,
        lines: body.len(),
        blocks: parse_blocks(&body),
    }
}

fn parse_blocks(lines: &[&str]) -> Vec<QuoteBlock> {
    let mut blocks = Vec::new();
    let mut paragraph: Vec<String> = Vec::new();
    let mut ix = 0;
    while ix < lines.len() {
        let line = lines[ix];
        if line.starts_with('>') {
            if !paragraph.is_empty() {
                blocks.push(QuoteBlock::Paragraph(std::mem::take(&mut paragraph)));
            }
            let mut inner = Vec::new();
            while ix < lines.len() && lines[ix].starts_with('>') {
                let stripped = &lines[ix][1..];
                inner.push(stripped.strip_prefix(' ').unwrap_or(stripped));
                ix += 1;
            }
            blocks.push(QuoteBlock::Cited(parse_blocks(&inner)));
            continue;
        }
        if line.trim().is_empty() {
            if !paragraph.is_empty() {
                blocks.push(QuoteBlock::Paragraph(std::mem::take(&mut paragraph)));
            }
        } else {
            paragraph.push(line.to_owned());
        }
        ix += 1;
    }
    if !paragraph.is_empty() {
        blocks.push(QuoteBlock::Paragraph(paragraph));
    }
    blocks
}

/// The HTML of a quoted original: a reply's attribution as a paragraph
/// followed by the original in `<blockquote type="cite">` (deeper levels
/// nested the same way); a forward's header and text in a `<div>`. Text is
/// escaped, paragraphs are `<p>` with the sender's line breaks as `<br>`.
pub fn quote_html(quoted: &str, forward: bool) -> String {
    let parts = split_quote(quoted, forward);
    let mut out = String::new();
    if forward {
        out.push_str("<div>");
    }
    if !parts.head.is_empty() {
        push_paragraph(&mut out, &parts.head);
    }
    push_blocks(&mut out, &parts.blocks);
    if forward {
        out.push_str("</div>");
    }
    out
}

fn push_paragraph(out: &mut String, lines: &[String]) {
    out.push_str("<p>");
    for (ix, line) in lines.iter().enumerate() {
        if ix > 0 {
            out.push_str("<br>");
        }
        out.push_str(&escape(line));
    }
    out.push_str("</p>");
}

fn push_blocks(out: &mut String, blocks: &[QuoteBlock]) {
    for block in blocks {
        match block {
            QuoteBlock::Paragraph(lines) => push_paragraph(out, lines),
            QuoteBlock::Cited(inner) => {
                out.push_str("<blockquote type=\"cite\">");
                push_blocks(out, inner);
                out.push_str("</blockquote>");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BlockAttrs, TextSpan};

    fn para(text: &str) -> BodyBlock {
        BodyBlock::Paragraph {
            spans: vec![TextSpan::plain(text)],
        }
    }

    #[test]
    fn readable_text_keeps_paragraphs_lines_and_lists() {
        let body = RenderedBody {
            blocks: vec![
                BodyBlock::ImagePlaceholder { alt: "Logo".into() },
                para("Hello,"),
                para("First paragraph\nwith a break."),
                BodyBlock::ListItem {
                    depth: 1,
                    ordinal: None,
                    spans: vec![TextSpan::plain("one")],
                },
                BodyBlock::ListItem {
                    depth: 1,
                    ordinal: None,
                    spans: vec![TextSpan::plain("two")],
                },
                BodyBlock::Rule,
                para("こんにちは。"),
                BodyBlock::Quote {
                    depth: 1,
                    spans: vec![TextSpan::plain("older")],
                },
                para("Thanks").styled(BlockAttrs {
                    quote_depth: 1,
                    ..BlockAttrs::default()
                }),
                BodyBlock::Button {
                    label: "Open".into(),
                    link: "https://example.com/x".into(),
                },
            ],
            blocked_remote_images: 0,
        };
        assert_eq!(
            readable_text(&body),
            "Hello,\n\nFirst paragraph\nwith a break.\n\n- one\n- two\n\nこんにちは。\n\n\
             > older\n>\n> Thanks\n\nOpen <https://example.com/x>"
        );
    }

    #[test]
    fn every_line_is_cited() {
        assert_eq!(
            cite("Hello\n\nworld\n> older\n\n"),
            "> Hello\n>\n> world\n>> older"
        );
        assert_eq!(cite(""), "");
    }

    #[test]
    fn a_reply_quote_comes_apart_into_attribution_and_paragraphs() {
        let quoted = "On Sun, Ada wrote:\n> Hello\n>\n> one\n> two\n>> older";
        let parts = split_quote(quoted, false);
        assert_eq!(parts.head, ["On Sun, Ada wrote:"]);
        assert_eq!(parts.lines, 5);
        assert_eq!(
            parts.blocks,
            vec![QuoteBlock::Cited(vec![
                QuoteBlock::Paragraph(vec!["Hello".into()]),
                QuoteBlock::Paragraph(vec!["one".into(), "two".into()]),
                QuoteBlock::Cited(vec![QuoteBlock::Paragraph(vec!["older".into()])]),
            ])]
        );
        assert_eq!(
            quote_html(quoted, false),
            "<p>On Sun, Ada wrote:</p><blockquote type=\"cite\"><p>Hello</p>\
             <p>one<br>two</p><blockquote type=\"cite\"><p>older</p></blockquote>\
             </blockquote>"
        );
        // No attribution: all of it is quoted.
        assert!(split_quote("> a", false).head.is_empty());
    }

    #[test]
    fn a_forward_keeps_its_header_and_text() {
        let quoted = "---------- Forwarded message ---------\nFrom: Ada <a@example.com>\n\n\
                      Hi <all>\n\nBye";
        let parts = split_quote(quoted, true);
        assert_eq!(parts.head.len(), 2);
        assert_eq!(
            quote_html(quoted, true),
            "<div><p>---------- Forwarded message ---------<br>From: Ada &lt;a@example.com&gt;</p>\
             <p>Hi &lt;all&gt;</p><p>Bye</p></div>"
        );
    }
}
