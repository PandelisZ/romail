//! Text preparation for the full-text index. Nothing here is ever displayed:
//! the HTML reduction only has to produce searchable words.

use rumomail_core::model::{Address, MessageBody};

/// Upper bound on indexed body text per message (bytes). Mail beyond this is
/// almost always machine-generated; the head is what people search for.
const MAX_INDEXED_BODY_BYTES: usize = 256 * 1024;

/// `"Ada Lovelace ada@example.com"` per address, one per line.
pub(crate) fn address_text<'a>(addresses: impl IntoIterator<Item = &'a Address>) -> String {
    let mut out = String::new();
    for address in addresses {
        if let Some(name) = address.name.as_deref() {
            out.push_str(name);
            out.push(' ');
        }
        out.push_str(&address.email);
        out.push('\n');
    }
    out
}

/// What goes into the `body` column: the body text when it is cached,
/// otherwise Gmail's snippet (so metadata-only mail is searchable too).
pub(crate) fn body_index_text(snippet: &str, body: Option<&MessageBody>) -> String {
    let text = match body {
        Some(body) => match body.plain.as_deref() {
            Some(plain) if !plain.trim().is_empty() => plain.to_owned(),
            _ => body.html.as_deref().map(html_to_text).unwrap_or_default(),
        },
        None => String::new(),
    };
    let mut text = if text.trim().is_empty() {
        snippet.to_owned()
    } else {
        text
    };
    if text.len() > MAX_INDEXED_BODY_BYTES {
        let mut end = MAX_INDEXED_BODY_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// Reduce untrusted HTML to its visible words: tags become spaces, the
/// contents of `<script>`, `<style>`, `<head>` and comments are dropped and
/// the common entities are decoded.
pub(crate) fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut rest = html;
    // Name of the element whose content is being skipped.
    let mut skipping: Option<&'static str> = None;
    while let Some(open) = rest.find('<') {
        if skipping.is_none() {
            push_decoded(&mut out, &rest[..open]);
        }
        let after = &rest[open + 1..];
        if let Some(comment) = after.strip_prefix("!--") {
            rest = match comment.find("-->") {
                Some(end) => &comment[end + 3..],
                None => "",
            };
            continue;
        }
        let Some(close) = after.find('>') else {
            rest = "";
            break;
        };
        let tag = &after[..close];
        rest = &after[close + 1..];
        let closing = tag.starts_with('/');
        let name_end = tag
            .trim_start_matches('/')
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(tag.trim_start_matches('/').len());
        let name = tag.trim_start_matches('/')[..name_end].to_ascii_lowercase();
        match skipping {
            Some(skipped) => {
                if closing && name == skipped {
                    skipping = None;
                }
            }
            None => {
                if !closing {
                    skipping = match name.as_str() {
                        "script" => Some("script"),
                        "style" => Some("style"),
                        "head" => Some("head"),
                        _ => None,
                    };
                }
                out.push(' ');
            }
        }
    }
    if skipping.is_none() {
        push_decoded(&mut out, rest);
    }
    out
}

fn push_decoded(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let entity_end = tail
            .char_indices()
            .take(12)
            .find(|(_, c)| *c == ';')
            .map(|(i, _)| i);
        let Some(end) = entity_end else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_is_reduced_to_visible_words() {
        let html = "<html><head><title>T</title><style>p{color:red}</style></head>\
                    <body><!-- hidden --><p>Hello&nbsp;<b>w&ouml;rld</b> &amp; caf&#233; &#x263A;</p>\
                    <script>alert('x')</script><img src=\"http://t/p.gif\">bye</body></html>";
        let text = html_to_text(html);
        let words: Vec<&str> = text.split_whitespace().collect();
        assert_eq!(words, ["Hello", "w&ouml;rld", "&", "café", "☺", "bye"]);
        assert!(!text.contains("alert") && !text.contains("color") && !text.contains("hidden"));
    }

    #[test]
    fn broken_html_does_not_panic() {
        for input in [
            "<",
            "<<<>>>",
            "a < b",
            "<script>never closed",
            "&",
            "&#xZZ;",
            "&#99999999;",
            "é<é>é",
            "<!-- open",
        ] {
            let _ = html_to_text(input);
        }
        assert_eq!(html_to_text("a < b").trim(), "a");
        assert_eq!(html_to_text("1 &lt; 2").trim(), "1 < 2");
    }

    #[test]
    fn body_text_prefers_plain_then_html_then_snippet() {
        let both = MessageBody {
            plain: Some("plain words".into()),
            html: Some("<p>html words</p>".into()),
        };
        assert_eq!(body_index_text("snip", Some(&both)), "plain words");
        let html = MessageBody {
            plain: Some("  ".into()),
            html: Some("<p>html words</p>".into()),
        };
        assert_eq!(body_index_text("snip", Some(&html)).trim(), "html words");
        assert_eq!(body_index_text("snip", None), "snip");
        assert_eq!(
            body_index_text("snip", Some(&MessageBody::default())),
            "snip"
        );
        let huge = MessageBody {
            plain: Some("é".repeat(MAX_INDEXED_BODY_BYTES)),
            html: None,
        };
        let indexed = body_index_text("", Some(&huge));
        assert!(indexed.len() <= MAX_INDEXED_BODY_BYTES && indexed.chars().all(|c| c == 'é'));
    }

    #[test]
    fn addresses_are_flattened() {
        let list = [
            Address::new("Ada Lovelace", "ada@example.com"),
            Address::bare("bob@x.org"),
        ];
        assert_eq!(
            address_text(&list),
            "Ada Lovelace ada@example.com\nbob@x.org\n"
        );
    }
}
