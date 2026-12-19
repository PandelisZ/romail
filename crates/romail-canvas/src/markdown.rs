//! Fallback: the final assistant text of a run that emitted no blocks,
//! converted to blocks. Deliberately small (no HTML, no images, no tables):
//! `#`..`###` headings, `-`/`*` bullets, `1.` numbered items, `- [ ]` /
//! `- [x]` to-dos, `>` quotes, fenced code, `---` dividers, paragraphs.
//! Inline: `**bold**`, `*italic*` (asterisks only; `_` stays literal so
//! snake_case survives), `` `code` ``, `[text](https://…)` (unsafe
//! links become plain text). Raw HTML stays literal text.

use crate::blocks::{Block, InlineLink, Marks, Span, is_safe_url, limits};

/// Convert `text`; output blocks always validate (long text is cut at the
/// caps).
pub fn to_blocks(text: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let mut code: Option<(Option<String>, Vec<&str>)> = None;
    let flush = |paragraph: &mut Vec<&str>, out: &mut Vec<Block>| {
        if !paragraph.is_empty() {
            out.push(Block::Paragraph {
                text: inline(&paragraph.join(" ")),
            });
            paragraph.clear();
        }
    };
    for line in text.lines() {
        if let Some((language, lines)) = &mut code {
            if line.trim_start().starts_with("```") {
                let mut body = lines.join("\n");
                cut(&mut body, limits::MAX_CODE_CHARS);
                out.push(Block::Code {
                    language: language.take(),
                    text: body,
                });
                code = None;
            } else {
                lines.push(line);
            }
            continue;
        }
        let trimmed = line.trim();
        let indent = (line.len() - line.trim_start().len()) / 2;
        let depth = (indent as u8).min(limits::MAX_DEPTH);
        if let Some(rest) = trimmed.strip_prefix("```") {
            flush(&mut paragraph, &mut out);
            let lang = rest.trim();
            code = Some((
                (!lang.is_empty() && lang.len() <= 32).then(|| lang.to_owned()),
                Vec::new(),
            ));
        } else if trimmed.is_empty() {
            flush(&mut paragraph, &mut out);
        } else if trimmed == "---" || trimmed == "***" {
            flush(&mut paragraph, &mut out);
            out.push(Block::Divider);
        } else if let Some((level, rest)) = heading(trimmed) {
            flush(&mut paragraph, &mut out);
            out.push(Block::Heading {
                level,
                text: inline(rest),
            });
        } else if let Some((checked, rest)) = todo(trimmed) {
            flush(&mut paragraph, &mut out);
            out.push(Block::Todo {
                depth,
                checked,
                text: inline(rest),
                due: None,
                thread: None,
            });
        } else if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            flush(&mut paragraph, &mut out);
            out.push(Block::Bullet {
                depth,
                text: inline(rest),
            });
        } else if let Some(rest) = numbered(trimmed) {
            flush(&mut paragraph, &mut out);
            out.push(Block::Numbered {
                depth,
                text: inline(rest),
            });
        } else if let Some(rest) = trimmed.strip_prefix('>') {
            flush(&mut paragraph, &mut out);
            out.push(Block::Quote {
                text: inline(rest.trim_start()),
                cite: None,
            });
        } else {
            paragraph.push(trimmed);
        }
    }
    if let Some((language, lines)) = code {
        let mut body = lines.join("\n");
        cut(&mut body, limits::MAX_CODE_CHARS);
        out.push(Block::Code {
            language,
            text: body,
        });
    }
    flush(&mut paragraph, &mut out);
    out.truncate(limits::MAX_BLOCKS_PER_DOC / 4);
    out
}

fn heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    let rest = line[hashes..].strip_prefix(' ')?;
    (1..=6)
        .contains(&hashes)
        .then(|| ((hashes as u8).min(3), rest))
}

fn todo(line: &str) -> Option<(bool, &str)> {
    let rest = line
        .strip_prefix("- [")
        .or_else(|| line.strip_prefix("* ["))?;
    let (mark, rest) = rest.split_at_checked(1)?;
    let rest = rest.strip_prefix("] ")?;
    match mark {
        " " => Some((false, rest)),
        "x" | "X" => Some((true, rest)),
        _ => None,
    }
}

fn numbered(line: &str) -> Option<&str> {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    line[digits..]
        .strip_prefix(". ")
        .or_else(|| line[digits..].strip_prefix(") "))
}

fn cut(text: &mut String, max_chars: usize) {
    if let Some((i, _)) = text.char_indices().nth(max_chars) {
        text.truncate(i);
    }
}

/// Inline markdown to spans (bold, italic, code, safe links).
pub fn inline(text: &str) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    let mut marks = Marks::default();
    let mut buf = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    let push = |buf: &mut String, marks: Marks, link: Option<InlineLink>, spans: &mut Vec<Span>| {
        if !buf.is_empty() {
            spans.push(Span {
                text: std::mem::take(buf),
                marks,
                link,
            });
        }
    };
    while i < chars.len() {
        let c = chars[i];
        if c == '*' && chars.get(i + 1) == Some(&'*') {
            push(&mut buf, marks, None, &mut spans);
            marks.bold = !marks.bold;
            i += 2;
        } else if c == '*' && !marks.code {
            push(&mut buf, marks, None, &mut spans);
            marks.italic = !marks.italic;
            i += 1;
        } else if c == '`' {
            push(&mut buf, marks, None, &mut spans);
            marks.code = !marks.code;
            i += 1;
        } else if c == '[' && !marks.code {
            // [label](url)
            let close = chars[i + 1..]
                .iter()
                .position(|&c| c == ']')
                .map(|p| p + i + 1);
            let link = close.and_then(|close| {
                (chars.get(close + 1) == Some(&'(')).then_some(())?;
                let end = chars[close + 2..].iter().position(|&c| c == ')')? + close + 2;
                Some((close, end))
            });
            match link {
                Some((close, end)) => {
                    push(&mut buf, marks, None, &mut spans);
                    let label: String = chars[i + 1..close].iter().collect();
                    let url: String = chars[close + 2..end].iter().collect();
                    let link = is_safe_url(&url).then_some(InlineLink::Url { url });
                    let mut label = label;
                    push(&mut label, marks, link, &mut spans);
                    i = end + 1;
                }
                None => {
                    buf.push(c);
                    i += 1;
                }
            }
        } else {
            buf.push(c);
            i += 1;
        }
    }
    push(&mut buf, marks, None, &mut spans);
    // Respect the caps.
    spans.truncate(limits::MAX_SPANS);
    let mut budget = limits::MAX_INLINE_CHARS;
    spans.retain_mut(|s| {
        if budget == 0 {
            return false;
        }
        let n = s.text.chars().count();
        if n > budget {
            cut(&mut s.text, budget);
        }
        budget = budget.saturating_sub(n);
        true
    });
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_fallback_maps_to_typed_blocks_without_html() {
        let blocks = to_blocks(
            "# Today\n\nThree **people** need you.\n\n- [ ] Reply to Sam\n- [x] Pay invoice\n- Read [the doc](https://example.com/d)\n  - nested\n1. first\n> quoted\n---\n```rust\nfn main() {}\n```\n<script>alert(1)</script> [x](javascript:alert(1))",
        );
        let kinds: Vec<&str> = blocks.iter().map(Block::kind).collect();
        assert_eq!(
            kinds,
            [
                "heading",
                "paragraph",
                "todo",
                "todo",
                "bullet",
                "bullet",
                "numbered",
                "quote",
                "divider",
                "code",
                "paragraph"
            ]
        );
        assert!(
            matches!(&blocks[1], Block::Paragraph { text } if text.iter().any(|s| s.marks.bold && s.text == "people"))
        );
        assert!(matches!(&blocks[3], Block::Todo { checked: true, .. }));
        assert!(matches!(&blocks[5], Block::Bullet { depth: 1, .. }));
        assert!(
            matches!(&blocks[4], Block::Bullet { text, .. } if text.iter().any(|s| s.link.is_some()))
        );
        // HTML stays text; the javascript: link is dropped.
        match &blocks[10] {
            Block::Paragraph { text } => {
                assert!(crate::blocks::inline_text(text).contains("<script>"));
                assert!(text.iter().all(|s| s.link.is_none()));
            }
            other => panic!("unexpected {other:?}"),
        }
        for block in &blocks {
            block.validate(true).unwrap();
        }
        let huge = to_blocks(&"word ".repeat(10_000));
        huge[0].validate(true).unwrap();
    }
}
