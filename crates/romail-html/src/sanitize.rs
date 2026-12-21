//! The mail sanitiser: litehtml's `html::sanitize_html` (litehtml-rs 0.2.6,
//! MIT, Franz Geffke), kept here with its string slicing made safe.
//!
//! The original compares `rest[..pattern.len()]` while it skips a stripped
//! element's content, and `attr_name[..2]` while it looks for `on*`
//! handlers; both panic when a multi-byte character straddles that byte
//! offset (any non-ASCII text inside a `<button>` or `<form>`, say), and a
//! panic on the background thread that prepares a message aborts the app.
//! Here every such comparison is on bytes.

/// Elements stripped entirely (tag and contents).
const STRIP_ELEMENTS: &[&str] = &[
    "script", "iframe", "object", "embed", "form", "input", "textarea", "select", "button",
];

/// Strip `<script>`, `<iframe>`, `<object>`, `<embed>`, `<form>` and form
/// controls (with their content), `on*` event handler attributes and
/// `<link rel="stylesheet">`; everything else passes through unchanged.
pub(crate) fn sanitize_html(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut chars = html.char_indices().peekable();

    while let Some(&(i, c)) = chars.peek() {
        if c != '<' {
            result.push(c);
            chars.next();
            continue;
        }
        let rest = &html[i..];
        // Comments pass through.
        if rest.starts_with("<!--")
            && let Some(end) = rest.find("-->")
        {
            let comment_end = i + end + 3;
            result.push_str(&html[i..comment_end]);
            advance_past(&mut chars, comment_end);
            continue;
        }
        let Some(tag_end) = find_tag_end(html, i) else {
            // Malformed: no closing '>', kept as text.
            result.push(c);
            chars.next();
            continue;
        };
        // `i` is a '<' and `tag_end` a '>': both ASCII, so both boundaries.
        let tag_content = &html[i + 1..tag_end];
        let tag_str = &html[i..=tag_end];
        let tag_lower = extract_tag_name(tag_content).to_ascii_lowercase();
        let is_closing = tag_content.starts_with('/');

        if tag_lower == "link" && is_stylesheet_link(tag_content) {
            advance_past(&mut chars, tag_end + 1);
            continue;
        }
        if let Some(stripped) = STRIP_ELEMENTS.iter().find(|&&s| s == tag_lower) {
            advance_past(&mut chars, tag_end + 1);
            if !is_closing && !tag_content.ends_with('/') {
                skip_until_close_tag(html, &mut chars, stripped);
            }
            continue;
        }
        result.push_str(&strip_event_handlers(tag_str));
        advance_past(&mut chars, tag_end + 1);
    }
    result
}

/// Index of the '>' closing the tag at `start` (a '<'), outside quotes.
fn find_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'>' => return Some(i),
            quote @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn extract_tag_name(tag_content: &str) -> &str {
    let s = tag_content.trim_start_matches('/').trim_start();
    let end = s
        .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        .unwrap_or(s.len());
    &s[..end]
}

/// Whether `bytes` starts with `pattern`, ASCII case ignored.
fn starts_with_ignore_case(bytes: &[u8], pattern: &[u8]) -> bool {
    bytes.len() >= pattern.len() && bytes[..pattern.len()].eq_ignore_ascii_case(pattern)
}

/// Skip a stripped element's content up to and including its close tag
/// (nested elements of the same name counted).
fn skip_until_close_tag(
    html: &str,
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
    tag_name: &str,
) {
    let close_pattern = format!("</{tag_name}");
    let open_pattern = format!("<{tag_name}");
    let mut depth = 1u32;
    let bytes = html.as_bytes();

    while let Some(&(i, _)) = chars.peek() {
        let rest = &bytes[i..];
        // A matched pattern is ASCII, so the offset after it is a boundary.
        if starts_with_ignore_case(rest, close_pattern.as_bytes()) {
            let after = &html[i + close_pattern.len()..];
            if after.starts_with('>') || after.starts_with(char::is_whitespace) {
                depth -= 1;
                if depth == 0 {
                    if let Some(end) = find_tag_end(html, i) {
                        advance_past(chars, end + 1);
                    }
                    return;
                }
            }
        } else if starts_with_ignore_case(rest, open_pattern.as_bytes()) {
            let after = &html[i + open_pattern.len()..];
            if after.starts_with('>')
                || after.starts_with('/')
                || after.starts_with(char::is_whitespace)
            {
                depth += 1;
            }
        }
        chars.next();
    }
}

fn is_stylesheet_link(tag_content: &str) -> bool {
    // ASCII lowercasing keeps every byte offset.
    let lower = tag_content.to_ascii_lowercase();
    let Some(pos) = lower.find("rel") else {
        return false;
    };
    let Some(rest) = lower[pos + 3..].trim_start().strip_prefix('=') else {
        return false;
    };
    let rest = rest.trim_start();
    let value = if let Some(inner) = rest.strip_prefix('"') {
        &inner[..inner.find('"').unwrap_or(inner.len())]
    } else if let Some(inner) = rest.strip_prefix('\'') {
        &inner[..inner.find('\'').unwrap_or(inner.len())]
    } else {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>')
            .unwrap_or(rest.len());
        &rest[..end]
    };
    value.trim() == "stylesheet"
}

fn advance_past(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>, target: usize) {
    while chars.peek().is_some_and(|&(j, _)| j < target) {
        chars.next();
    }
}

/// `tag` (with its '<' and '>') without its `on*` event handler attributes.
fn strip_event_handlers(tag: &str) -> String {
    if !tag.to_ascii_lowercase().contains(" on") {
        return tag.to_owned();
    }
    let bytes = tag.as_bytes();
    let mut result = String::with_capacity(tag.len());
    // Up to the end of the tag name. Every index the loop below stops at
    // is just after an ASCII byte (or the end), so a char boundary.
    let mut j = usize::from(bytes.first() == Some(&b'<'));
    if bytes.get(j) == Some(&b'/') {
        j += 1;
    }
    while j < bytes.len() && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' && bytes[j] != b'/'
    {
        j += 1;
    }
    result.push_str(&tag[..j]);
    let mut i = j;

    while i < bytes.len() {
        if !bytes[i].is_ascii_whitespace() {
            let ch = tag[i..].chars().next().expect("i is inside the tag");
            result.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let ws_start = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' || bytes[i] == b'/' {
            result.push_str(&tag[ws_start..i]);
            continue;
        }
        // The attribute name.
        let attr_start = i;
        while i < bytes.len()
            && bytes[i] != b'='
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &bytes[attr_start..i];
        let is_event = name.len() > 2
            && name[..2].eq_ignore_ascii_case(b"on")
            && name[2].is_ascii_alphabetic();
        // An optional '=' and value.
        let mut val_end = i;
        let mut temp = i;
        while temp < bytes.len() && bytes[temp].is_ascii_whitespace() {
            temp += 1;
        }
        if temp < bytes.len() && bytes[temp] == b'=' {
            temp += 1;
            while temp < bytes.len() && bytes[temp].is_ascii_whitespace() {
                temp += 1;
            }
            match bytes.get(temp) {
                Some(&quote @ (b'"' | b'\'')) => {
                    temp += 1;
                    while temp < bytes.len() && bytes[temp] != quote {
                        temp += 1;
                    }
                    if temp < bytes.len() {
                        temp += 1;
                    }
                }
                _ => {
                    while temp < bytes.len()
                        && !bytes[temp].is_ascii_whitespace()
                        && bytes[temp] != b'>'
                    {
                        temp += 1;
                    }
                }
            }
            val_end = temp;
        }
        if !is_event {
            result.push_str(&tag[ws_start..val_end]);
        }
        i = val_end;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::sanitize_html;

    /// litehtml's own sanitiser, for comparing on input it handles.
    fn upstream(html: &str) -> String {
        litehtml::html::sanitize_html(html)
    }

    #[test]
    fn litehtml_0_2_6_panics_where_this_one_does_not() {
        let html = "<p>a</p><button>abcdefgé</button><p>b</p>";
        assert!(std::panic::catch_unwind(|| upstream(html)).is_err());
        assert_eq!(sanitize_html(html), "<p>a</p><p>b</p>");
    }

    #[test]
    fn non_ascii_inside_a_stripped_element_is_skipped_without_a_panic() {
        // "</button" is 8 bytes; from the 'a', the 'é' (bytes 7 and 8)
        // straddles offset 8: the slice litehtml 0.2.6 panics on.
        for html in [
            "<p>a</p><button>abcdefgé</button><p>b</p>",
            "<form><label>Café ☕ 😀 résumé</label></form><p>after</p>",
            "<script>var s = '日本語のテキスト';</script>x",
            "<button>😀😀😀😀</button><button>éééé",
        ] {
            let out = sanitize_html(html);
            assert!(!out.contains("button") && !out.contains("script") && !out.contains("form"));
        }
        assert_eq!(
            sanitize_html("<p>a</p><button>abcdefgé</button><p>b</p>"),
            "<p>a</p><p>b</p>"
        );
        assert_eq!(
            sanitize_html("<form><label>Café</label></form><p>after</p>"),
            "<p>after</p>"
        );
    }

    #[test]
    fn a_non_ascii_attribute_name_after_on_is_kept_without_a_panic() {
        assert_eq!(
            sanitize_html(r#"<p oé="1" onclick="x()">hi</p>"#),
            r#"<p oé="1">hi</p>"#
        );
    }

    #[test]
    fn it_matches_litehtml_where_litehtml_does_not_panic() {
        for html in [
            "<p>Hello <b>world</b></p>",
            r#"<a href="x" onclick="evil()" onMouseOver='y'>link</a>"#,
            r#"<link rel="stylesheet" href="a.css"><link rel=icon href=b>"#,
            "<!-- note --><div>x</div>",
            "<iframe src=x></iframe><object><object></object></object>after",
            "<input type=text/><p>kept</p>",
            "<p>unclosed < tag",
            "<SCRIPT>alert(1)</SCRIPT >done",
            "<div data-x='a>b'>quoted</div>",
            "<p>Café, naïve, 日本語, 😀</p>",
        ] {
            assert_eq!(sanitize_html(html), upstream(html), "{html}");
        }
    }
}
