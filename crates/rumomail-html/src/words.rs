//! Places to break very long words. litehtml only breaks lines between
//! words, so a link printed in full (a sign-in mail's "paste this into your
//! browser") would make the whole mail as wide as the link: shrunk to
//! [`crate::MIN_SCALE`] and cut off on the right.
//!
//! [`break_long_words`] cuts such words into pieces litehtml can wrap,
//! like CSS `word-break: break-all`. The pieces of one line touch, so a
//! word that fits looks as it did. Each piece but the last ends in
//! [`CONTINUES`], which the container turns into
//! [`crate::Item::Text`]'s `continues`, so copied text is whole again.

use crate::prepare::{find_ignore_case, tag_end, tag_name};

/// Ends a piece whose word goes on: the last private-use character, which
/// no mail uses (litehtml replaces noncharacters with U+FFFD).
pub(crate) const CONTINUES: char = '\u{10fffd}';

/// Words up to this long are left whole (characters).
const LONGEST: usize = 40;
/// Longest piece (characters); pieces also end after punctuation.
const PIECE: usize = 8;

/// Length in bytes of the character at the start of `text`: a whole
/// reference such as `&amp;` counts as one.
fn unit(text: &str) -> usize {
    if text.starts_with('&')
        && let Some(end) = text
            .bytes()
            .take(12)
            .skip(1)
            .position(|b| !b.is_ascii_alphanumeric() && b != b'#')
        && text.as_bytes()[end + 1] == b';'
    {
        return end + 2;
    }
    text.chars().next().map_or(0, char::len_utf8)
}

fn push_word(out: &mut String, word: &str) {
    if word.len() <= LONGEST {
        out.push_str(word);
        return;
    }
    let mut units = Vec::new();
    let mut at = 0;
    while at < word.len() {
        let len = unit(&word[at..]);
        units.push(&word[at..at + len]);
        at += len;
    }
    if units.len() <= LONGEST {
        out.push_str(word);
        return;
    }
    let mut piece = 0;
    for (i, unit) in units.iter().enumerate() {
        out.push_str(unit);
        piece += 1;
        let Some(next) = units.get(i + 1) else {
            break;
        };
        // Only between ASCII: scripts that join or stack stay whole.
        let ends = piece >= PIECE || matches!(*unit, "/" | "?" | "&amp;" | "&" | "=" | "-" | "_");
        if ends && unit.is_ascii() && next.is_ascii() {
            out.push(CONTINUES);
            out.push_str("<wbr>");
            piece = 0;
        }
    }
}

fn push_text(out: &mut String, text: &str) {
    for part in text.split_inclusive(|c: char| c.is_ascii_whitespace()) {
        let word = part.trim_end_matches(|c: char| c.is_ascii_whitespace());
        push_word(out, word);
        out.push_str(&part[word.len()..]);
    }
}

/// Let litehtml wrap the words of `html` longer than [`LONGEST`] (module
/// docs).
pub(crate) fn break_long_words(html: &str) -> String {
    let mut out = String::with_capacity(html.len() + 64);
    let mut at = 0;
    while let Some(offset) = html[at..].find('<') {
        let start = at + offset;
        push_text(&mut out, &html[at..start]);
        let rest = &html[start..];
        // Comments and raw text are copied as they are.
        let end = if rest.starts_with("<!--") {
            rest.find("-->").map_or(html.len(), |end| start + end + 3)
        } else {
            let Some(end) = tag_end(html.as_bytes(), start) else {
                at = start;
                break;
            };
            let name = tag_name(&html[start + 1..end]);
            ["style", "script", "title", "textarea", "xmp"]
                .iter()
                .find(|raw| name.eq_ignore_ascii_case(raw))
                .map_or(end + 1, |raw| {
                    find_ignore_case(&html[end..], &format!("</{raw}"))
                        .map_or(html.len(), |i| end + i)
                })
        };
        out.push_str(&html[start..end]);
        at = end;
    }
    out.push_str(&html[at..]);
    out
}
