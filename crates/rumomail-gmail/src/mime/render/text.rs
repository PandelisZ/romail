//! Text helpers shared by the plain-text and the HTML converter: linkifying,
//! the "Label ( URL )" collapse, forwarded-header parsing and reply
//! attribution lines. Everything is linear in its input.

use super::sanitize_url;
use rumomail_core::links;
use rumomail_core::{ForwardedHeader, TextSpan};

/// Zero-width and soft characters that only pad or disguise text.
pub(super) fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'
            | '\u{200C}'
            | '\u{200D}'
            | '\u{2060}'
            | '\u{FEFF}'
            | '\u{00AD}'
            | '\u{034F}'
            | '\u{180E}'
    )
}

pub(super) fn looks_like_email(word: &str) -> bool {
    let mut parts = word.split('@');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(local), Some(domain), None) => {
            !local.is_empty()
                && local
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._%+-".contains(c))
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && domain
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        }
        _ => false,
    }
}

/// The link a word stands for, if any: explicit URLs, `www.` hosts,
/// `mailto:`, e-mail addresses and (R17) bare domains with a known TLD.
fn word_target(core: &str) -> Option<String> {
    let lower = core.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        sanitize_url(core)
    } else if lower.starts_with("www.") && core.len() > 6 {
        sanitize_url(&format!("https://{core}"))
    } else if looks_like_email(core) {
        sanitize_url(&format!("mailto:{core}"))
    } else {
        links::bare_domain_link(core).and_then(|url| sanitize_url(&url))
    }
}

/// Split `text` into spans, turning URLs, bare domains and e-mail addresses
/// into links. `base` is the style every span starts from.
pub(super) fn linkify_styled(text: &str, base: &TextSpan) -> Vec<TextSpan> {
    let mut spans: Vec<TextSpan> = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    let styled = |text: String| TextSpan {
        text,
        ..base.clone()
    };
    while !rest.is_empty() {
        let word_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        if word_end == 0 {
            let ws_end = rest
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(rest.len());
            plain.push_str(&rest[..ws_end]);
            rest = &rest[ws_end..];
            continue;
        }
        let word = &rest[..word_end];
        rest = &rest[word_end..];
        // Peel wrapping punctuation: "(see https://x.y/z)." -> https://x.y/z
        let start = word
            .find(|c: char| !matches!(c, '(' | '<' | '[' | '"' | '\'' | '{'))
            .unwrap_or(word.len());
        let mut core = &word[start..];
        while let Some(last) = core.chars().next_back() {
            let strip = match last {
                '.' | ',' | ';' | ':' | '!' | '?' | '>' | ']' | '"' | '\'' | '}' => true,
                ')' => !core.contains('('),
                _ => false,
            };
            if !strip {
                break;
            }
            core = &core[..core.len() - last.len_utf8()];
        }
        match (!core.is_empty()).then(|| word_target(core)).flatten() {
            Some(link) => {
                plain.push_str(&word[..start]);
                if !plain.is_empty() {
                    spans.push(styled(std::mem::take(&mut plain)));
                }
                spans.push(TextSpan {
                    text: core.to_owned(),
                    link: Some(link),
                    ..base.clone()
                });
                plain.push_str(&word[start + core.len()..]);
            }
            None => plain.push_str(word),
        }
    }
    if !plain.is_empty() {
        spans.push(styled(plain));
    }
    spans
}

pub(super) fn linkify(text: &str) -> Vec<TextSpan> {
    linkify_styled(text, &TextSpan::default())
}

/// Longest label the "Label ( URL )" collapse takes from the text before a
/// URL.
const MAX_COLLAPSED_LABEL_CHARS: usize = 60;
const MAX_COLLAPSED_LABEL_WORDS: usize = 8;

/// The label in front of an opener, if the text before it ends in one:
/// returns `(label start byte, label)` within `before`.
fn label_before(before: &str) -> Option<(usize, String)> {
    // The label runs back to the previous delimiter on the same line.
    let start = before
        .rfind(['\n', ')', '>', '·', '|', '•', '.', '!', '?', ']'])
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let label = before[start..].trim();
    let label = label
        .trim_start_matches(|c: char| matches!(c, '-' | '*' | '•' | '–' | '—') || c.is_whitespace())
        .trim();
    let words = label.split_whitespace().count();
    if label.is_empty()
        || label.chars().count() > MAX_COLLAPSED_LABEL_CHARS
        || words > MAX_COLLAPSED_LABEL_WORDS
        || !label.chars().any(char::is_alphanumeric)
    {
        return None;
    }
    let offset = start + before[start..].find(label)?;
    Some((offset, label.to_owned()))
}

/// **(R3)** Collapse the plain-text conventions `Label ( URL )`,
/// `Label <URL>`, `Label: URL` (URL last on its line) and `Label [URL]`
/// into one link whose text is the label.
pub(super) fn collapse_labelled_links(spans: Vec<TextSpan>) -> Vec<TextSpan> {
    let mut out: Vec<TextSpan> = Vec::with_capacity(spans.len());
    let mut iter = spans.into_iter().peekable();
    while let Some(span) = iter.next() {
        let is_url_link = span
            .link
            .as_deref()
            .is_some_and(|url| links::label_is_url(&span.text, url));
        let Some(prev) = out.last_mut().filter(|p| is_url_link && p.link.is_none()) else {
            out.push(span);
            continue;
        };
        let before = prev.text.trim_end_matches([' ', '\t']);
        let next_text = iter
            .peek()
            .filter(|n| n.link.is_none())
            .map(|n| n.text.as_str());
        // Which opener precedes the URL, and the closer that must follow.
        let (opener_len, closer) = if before.ends_with('(') {
            (1, Some(')'))
        } else if before.ends_with('<') {
            (1, Some('>'))
        } else if before.ends_with('[') {
            (1, Some(']'))
        } else if before.ends_with(':') {
            (1, None)
        } else {
            out.push(span);
            continue;
        };
        let closer_ok = match closer {
            Some(c) => next_text.is_some_and(|t| t.trim_start_matches([' ', '\t']).starts_with(c)),
            // "Label: URL" only when the URL ends its line.
            None => next_text.is_none_or(|t| {
                t.trim_start_matches([' ', '\t']).is_empty() || t.starts_with('\n')
            }),
        };
        let head = &before[..before.len() - opener_len];
        // "In angle brackets: <URL>": text that ends in a colon introduces
        // the URL, it does not name it.
        let introduces = closer.is_some() && head.trim_end().ends_with(':');
        let label = (closer_ok && !introduces)
            .then(|| label_before(head))
            .flatten();
        let Some((label_start, label)) = label else {
            if closer == Some('>') && closer_ok {
                // `<URL>` delimits a URL (RFC 3986, appendix C): the
                // brackets are not part of what is shown.
                let keep = prev.text.trim_end_matches([' ', '\t']).len() - opener_len;
                let spacing = prev.text[keep + opener_len..].to_owned();
                prev.text.truncate(keep);
                prev.text.push_str(&spacing);
                if prev.text.is_empty() {
                    out.pop();
                }
                out.push(span);
                if let Some(next) = iter.peek_mut() {
                    let at = next.text.len() - next.text.trim_start_matches([' ', '\t']).len();
                    next.text.remove(at);
                    if next.text.is_empty() {
                        iter.next();
                    }
                }
            } else {
                out.push(span);
            }
            continue;
        };
        prev.text.truncate(label_start);
        let keep_prev = !prev.text.is_empty();
        if !keep_prev {
            out.pop();
        }
        out.push(TextSpan {
            text: label,
            ..span
        });
        if let Some(c) = closer
            && let Some(next) = iter.peek_mut()
        {
            let trimmed = next.text.trim_start_matches([' ', '\t']);
            next.text = trimmed[c.len_utf8()..].to_owned();
            if next.text.is_empty() {
                iter.next();
            }
        }
    }
    out
}

/// "On Tue, 3 Mar 2026, Maya wrote:" and its relatives.
pub(super) fn is_attribution(text: &str) -> bool {
    let line = text.trim();
    if line.is_empty() || line.len() > 300 || line.lines().count() > 3 {
        return false;
    }
    let lower = line.to_lowercase();
    lower.ends_with("wrote:")
        || lower.ends_with("schrieb:")
        || (lower.contains(" schrieb ") && lower.ends_with(':'))
        || lower.ends_with("a écrit :")
        || lower.ends_with("a écrit:")
        || lower.ends_with("escribió:")
        || lower.ends_with("ha scritto:")
        || lower.ends_with("skrev:")
        || lower.ends_with("schreef:")
        || lower.starts_with("-----original message")
}

/// A "---------- Forwarded message ---------" or "Begin forwarded message:"
/// line.
pub(super) fn is_forward_marker(line: &str) -> bool {
    let lower = line.trim().to_lowercase();
    let core = lower.trim_matches(|c: char| c == '-' || c.is_whitespace());
    (lower.starts_with("--") && core == "forwarded message")
        || core == "begin forwarded message:"
        || core == "original message" && lower.starts_with("--")
}

/// Parse a forwarded-message header: the marker line followed by
/// `From:`, `Date:`/`Sent:`, `Subject:`, `To:` (and `Cc:`) lines. Returns
/// the header and the number of lines it used.
pub(super) fn parse_forwarded(lines: &[&str]) -> Option<(ForwardedHeader, usize)> {
    let first = lines.first()?;
    if !is_forward_marker(first) || first.to_lowercase().contains("original message") {
        return None;
    }
    let mut header = ForwardedHeader::default();
    let mut used = 1;
    for line in &lines[1..] {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if header.from.is_empty() {
                used += 1;
                continue;
            }
            break;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            break;
        };
        let value = value.trim().replace(['*'], "");
        let value = value.trim().to_owned();
        match key.trim().to_ascii_lowercase().as_str() {
            "from" => header.from = value,
            "date" | "sent" => header.date = Some(value),
            "subject" => header.subject = Some(value),
            "to" => header.to = Some(value),
            "cc" | "reply-to" => {}
            _ => break,
        }
        used += 1;
        if used > 12 {
            break;
        }
    }
    (!header.from.is_empty()).then_some((header, used))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(text: &str, url: &str) -> TextSpan {
        TextSpan {
            text: text.into(),
            link: Some(url.into()),
            ..Default::default()
        }
    }

    #[test]
    fn labelled_urls_collapse_into_links() {
        let spans = collapse_labelled_links(linkify(
            "Like ( https://ex.example/like?t=1 ) · Comment ( https://ex.example/c )",
        ));
        assert_eq!(
            spans,
            vec![
                link("Like", "https://ex.example/like?t=1"),
                TextSpan::plain(" · "),
                link("Comment", "https://ex.example/c"),
            ]
        );
        let spans =
            collapse_labelled_links(linkify("Read online: https://ex.example/p/1\nNext line"));
        assert_eq!(spans[0], link("Read online", "https://ex.example/p/1"));
        assert_eq!(spans[1], TextSpan::plain("\nNext line"));
        let spans = collapse_labelled_links(linkify("The docs <https://ex.example/d>"));
        assert_eq!(spans, vec![link("The docs", "https://ex.example/d")]);
        // A sentence that mentions a URL mid-line is left alone.
        let spans = collapse_labelled_links(linkify("See: https://ex.example/x for more"));
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[1].text, "https://ex.example/x");
        // (R3) Text that introduces a bracketed URL is not its label; the
        // angle brackets are only delimiters.
        let spans = collapse_labelled_links(linkify(
            "6. In angle brackets: <https://ex.example/incidents/1>\nNext",
        ));
        assert_eq!(
            spans,
            vec![
                TextSpan::plain("6. In angle brackets: "),
                link(
                    "https://ex.example/incidents/1",
                    "https://ex.example/incidents/1"
                ),
                TextSpan::plain("\nNext"),
            ]
        );
        let spans = collapse_labelled_links(linkify("See also: (https://ex.example/x)"));
        assert_eq!(spans[1].text, "https://ex.example/x");
        let spans = collapse_labelled_links(linkify("<https://ex.example/only>"));
        assert_eq!(
            spans,
            vec![link("https://ex.example/only", "https://ex.example/only")]
        );
        // Without a closing bracket nothing collapses.
        let spans = collapse_labelled_links(linkify("Like ( https://ex.example/l"));
        assert_eq!(spans[1].text, "https://ex.example/l");
    }

    #[test]
    fn bare_domains_link_but_file_names_do_not() {
        let spans = linkify("Start at northwind.example/onboarding or read CHANGELOG.md today.");
        let links: Vec<_> = spans.iter().filter_map(|s| s.link.clone()).collect();
        assert_eq!(
            links,
            vec!["https://northwind.example/onboarding".to_owned()]
        );
    }

    #[test]
    fn forwarded_headers_parse() {
        let lines = [
            "---------- Forwarded message ---------",
            "From: Jonas Weber <jonas@northwind.example>",
            "Date: Tue, Dec 15, 2026 at 11:02 AM",
            "Subject: Fwd: Offsite logistics",
            "To: Alex Morgan <alex@northwind.example>",
            "",
            "Body",
        ];
        let (header, used) = parse_forwarded(&lines).unwrap();
        assert_eq!(used, 5);
        assert_eq!(header.from, "Jonas Weber <jonas@northwind.example>");
        assert_eq!(header.subject.as_deref(), Some("Fwd: Offsite logistics"));
        assert_eq!(
            header.to.as_deref(),
            Some("Alex Morgan <alex@northwind.example>")
        );
        assert!(parse_forwarded(&["---------- Forwarded message ---------", "hello"]).is_none());
        assert!(is_forward_marker("Begin forwarded message:"));
        assert!(!is_forward_marker("forwarded message"));
    }
}
