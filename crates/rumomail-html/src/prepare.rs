//! Mail HTML made ready for litehtml, and the link policy.

use std::hash::{BuildHasher, Hasher};

/// Prefix of the attribute that tags links (see [`Prepared::link_attribute`]).
pub const LINK_ATTRIBUTE: &str = "data-rumomail-link";

/// Longest link target kept (longer ones are not links).
const MAX_URL_BYTES: usize = 8 * 1024;
/// Longest phone number (with its pauses, extension and PIN) taken.
const MAX_PHONE_BYTES: usize = 64;

/// Mail HTML ready for [`crate::layout`].
#[derive(Clone, Debug, Default)]
pub struct Prepared {
    /// Sanitised UTF-8 HTML with the links tagged.
    pub html: String,
    /// Targets of the tagged links: link `n` carries
    /// `<link_attribute>="n"`.
    pub links: Vec<String>,
    /// The tagging attribute: [`LINK_ATTRIBUTE`] plus a random suffix per
    /// mail, so markup in the mail cannot pose as one of RumoMail's links.
    pub link_attribute: String,
    /// Appended (with the link's number) as a fragment to the `src` of an
    /// image inside link `n`, so its draw call says which link it is in.
    pub image_marker: String,
}

/// Run litehtml's email preprocessing over `html` (charset decoding,
/// legacy attributes, the sanitiser) and tag every link [`link_target`]
/// accepts. Images are left for the app to resolve when drawn.
pub fn prepare(html: &str) -> Prepared {
    // `litehtml::email::prepare_email_html` without its image pass (it
    // would decode every `data:` image now; the app decodes the ones that
    // are drawn, when they are drawn): charset decoding, legacy attributes
    // to CSS, then the sanitiser.
    let decoded = litehtml::html::decode_html(html.as_bytes());
    // Our copy of litehtml's sanitiser: litehtml 0.2.6's panics on some
    // non-ASCII text (`sanitize`).
    let sanitized = crate::sanitize::sanitize_html(&litehtml::html::preprocess_attrs(&decoded));
    // litehtml would give a row of one-word cells' spare width to its last
    // cell (`cells`).
    let sanitized = crate::cells::spread_cells(&sanitized);
    // It would not wrap a link printed in full (`words`).
    let sanitized = crate::words::break_long_words(&sanitized);
    let nonce = random_u32();
    let link_attribute = format!("{LINK_ATTRIBUTE}-{nonce:08x}");
    let image_marker = format!("#rumomail-link-{nonce:08x}-");
    let (html, links) = tag_links(&sanitized, &link_attribute, &image_marker);
    Prepared {
        html,
        links,
        link_attribute,
        image_marker,
    }
}

fn random_u32() -> u32 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u8(0);
    hasher.finish() as u32
}

/// What a click on a link with this `href` opens: `http`, `https`,
/// `mailto` and `tel` targets only (trimmed, with the tabs and line breaks
/// browsers ignore removed; a phone number only of the characters dial
/// strings use); anything else (`javascript:`, `data:`, `file:`, relative
/// paths, fragments) is not a link.
pub fn link_target(href: &str) -> Option<String> {
    let cleaned: String = href
        .trim_matches(|c: char| c.is_whitespace() || c.is_control())
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    if cleaned.is_empty() || cleaned.len() > MAX_URL_BYTES {
        return None;
    }
    if cleaned.chars().any(|c| c.is_control()) {
        return None;
    }
    let scheme_end = cleaned.find(':')?;
    let scheme = cleaned[..scheme_end].to_ascii_lowercase();
    let rest = &cleaned[scheme_end + 1..];
    match scheme.as_str() {
        "http" | "https" => {
            let host = rest.strip_prefix("//")?;
            let host_end = host.find(['/', '?', '#']).unwrap_or(host.len());
            if host[..host_end].is_empty() {
                return None;
            }
            Some(format!("{scheme}:{rest}"))
        }
        "mailto" if !rest.is_empty() => Some(format!("mailto:{rest}")),
        "tel" => {
            let number: String = rest.chars().filter(|c| *c != ' ').collect();
            let dialable = number.len() <= MAX_PHONE_BYTES
                && number.chars().any(|c| c.is_ascii_digit())
                && number
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.()/;,=#*".contains(c));
            dialable.then(|| format!("tel:{number}"))
        }
        _ => None,
    }
}

/// The `text-emphasis-color` that marks text inside link `index`: the link
/// number in the colour channels with an alpha no text is drawn with (only
/// the font description carries it; no emphasis mark is ever drawn).
pub(crate) fn link_color(index: usize) -> String {
    let n = index + 1;
    format!(
        "rgba({},{},{},0.01)",
        (n >> 16) & 0xff,
        (n >> 8) & 0xff,
        n & 0xff
    )
}

/// The link number a `text-emphasis-color` marks (see [`link_color`]).
pub(crate) fn link_of_color(r: u8, g: u8, b: u8, a: u8) -> Option<usize> {
    if !(1..=4).contains(&a) {
        return None;
    }
    let n = (usize::from(r) << 16) | (usize::from(g) << 8) | usize::from(b);
    n.checked_sub(1)
}

/// Tag each `<a href>` with an accepted target: `<a attribute="n" ...>`, a
/// [`link_color`] in its inline style (inherited by its text), and the
/// images inside it with `image_marker` + `n` on their `src`. Returns the
/// new HTML and the targets by `n`.
fn tag_links(html: &str, attribute: &str, image_marker: &str) -> (String, Vec<String>) {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() + 64);
    let mut links = Vec::new();
    let mut copied = 0;
    let mut at = 0;
    // The link whose element is open (images inside it are marked).
    let mut open: Option<usize> = None;
    while let Some(offset) = html[at..].find('<') {
        let start = at + offset;
        let rest = &html[start..];
        // Comments and raw-text elements are skipped whole.
        if rest.starts_with("<!--") {
            at = rest.find("-->").map_or(html.len(), |end| start + end + 3);
            continue;
        }
        let Some(end) = tag_end(bytes, start) else {
            break;
        };
        let inner = &html[start + 1..end];
        let closing = inner.starts_with('/');
        let name = tag_name(inner.trim_start_matches('/'));
        if !closing
            && let Some(raw) = ["style", "script", "title", "textarea", "xmp"]
                .iter()
                .find(|raw| name.eq_ignore_ascii_case(raw))
        {
            let close = format!("</{raw}");
            at = find_ignore_case(&html[end..], &close).map_or(html.len(), |i| end + i);
            continue;
        }
        if closing {
            if name.eq_ignore_ascii_case("a") {
                open = None;
            }
        } else if name.eq_ignore_ascii_case("a") {
            open = None;
            let attributes = start + 2..end;
            if let Some((href, _)) = attribute_value(&html[attributes.clone()], "href")
                && let Some(target) = link_target(&decode_entities(&href))
                && links.len() < crate::MAX_LINKS
            {
                let index = links.len();
                let color = format!("text-emphasis-color:{} !important;", link_color(index));
                out.push_str(&html[copied..start + 2]);
                out.push_str(&format!(" {attribute}=\"{index}\""));
                match attribute_value(&html[attributes.clone()], "style") {
                    // Into the existing style (a second `style` would be
                    // ignored).
                    Some((_, value)) => {
                        let value_start = attributes.start + value.start;
                        let quoted = matches!(html.as_bytes()[value_start - 1], b'"' | b'\'');
                        out.push_str(&html[start + 2..value_start]);
                        if quoted {
                            out.push_str(&color);
                            copied = value_start;
                        } else {
                            // `style=color:red`: quote it, colour first.
                            let value_end = attributes.start + value.end;
                            out.push('"');
                            out.push_str(&color);
                            out.push_str(&html[value_start..value_end]);
                            out.push('"');
                            copied = value_end;
                        }
                    }
                    None => {
                        out.push_str(&format!(" style=\"{color}\""));
                        copied = start + 2;
                    }
                }
                links.push(target);
                open = Some(index);
            }
        } else if name.eq_ignore_ascii_case("img")
            && let Some(index) = open
            && let Some((_, value)) = attribute_value(&html[start + 4..end], "src")
            && !value.is_empty()
        {
            let value_end = start + 4 + value.end;
            out.push_str(&html[copied..value_end]);
            out.push_str(&format!("{image_marker}{index}"));
            copied = value_end;
        }
        at = end + 1;
    }
    out.push_str(&html[copied..]);
    (out, links)
}

pub(crate) fn find_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let needle = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

/// Index of the `>` closing the tag at `start`, outside quotes.
pub(crate) fn tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut quote = None;
    for (i, &b) in bytes.iter().enumerate().skip(start + 1) {
        match (quote, b) {
            (Some(q), _) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(b),
            (None, b'>') => return Some(i),
            _ => {}
        }
    }
    None
}

pub(crate) fn tag_name(inner: &str) -> &str {
    let end = inner
        .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        .unwrap_or(inner.len());
    &inner[..end]
}

/// The value of attribute `name` in a tag's attribute text, and where the
/// value sits in that text (empty range after the name when it has none).
pub(crate) fn attribute_value(
    attributes: &str,
    name: &str,
) -> Option<(String, std::ops::Range<usize>)> {
    let bytes = attributes.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'/' | b'>')
        {
            i += 1;
        }
        let found = attributes[name_start..i].eq_ignore_ascii_case(name);
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            if found {
                return Some((String::new(), i..i));
            }
            if i == name_start {
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let range = if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
            let quote = bytes[i];
            let value_start = i + 1;
            let value_end = bytes[value_start..]
                .iter()
                .position(|&b| b == quote)
                .map_or(bytes.len(), |p| value_start + p);
            i = (value_end + 1).min(bytes.len());
            value_start..value_end
        } else {
            let value_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            value_start..i
        };
        if found {
            return Some((attributes[range.clone()].to_owned(), range));
        }
    }
    None
}

/// Decode the character references that turn up in attribute values.
pub(crate) fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let end = rest[1..]
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '#')
            .map_or(rest.len(), |i| i + 1);
        let name = &rest[1..end];
        let decoded = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => name.strip_prefix('#').and_then(|number| {
                let code = match number.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok(),
                    None => number.parse().ok(),
                };
                code.and_then(char::from_u32)
            }),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end..];
                if rest.starts_with(';') {
                    rest = &rest[1..];
                }
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}
