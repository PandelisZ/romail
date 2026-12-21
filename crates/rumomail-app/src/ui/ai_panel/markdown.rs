//! The little Markdown the assistant writes in summaries and answers: bullet
//! and numbered lists, headings and `**bold**`. Shown as styled text instead
//! of literal `- ` and `**`. Nothing here is interpreted beyond styling:
//! links stay plain text and no remote content is ever fetched.

use std::ops::Range;

use gpui::{
    App, FontWeight, HighlightStyle, IntoElement, ParentElement, SharedString, Styled, StyledText,
    div, px,
};

use super::stream::{self, RevealFrame};
use crate::theme::{Theme, space};

/// How one line of the answer is drawn.
#[derive(Clone, Debug, PartialEq)]
pub enum LineKind {
    Paragraph,
    Heading,
    /// A list item with its marker ("•" or "1.") and nesting depth.
    Item {
        marker: String,
        depth: usize,
    },
    /// An empty line between paragraphs.
    Gap,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub kind: LineKind,
    /// The text with the Markdown markers removed.
    pub text: String,
    /// Byte ranges of `text` that were `**bold**`.
    pub bold: Vec<Range<usize>>,
}

/// Remove `**bold**`, `__bold__` and `` `code` `` markers, recording where
/// the bold text is. An unclosed marker is left as typed, unless
/// `open_tail` says this is the line text is still streaming into: there an
/// opened `**bold` is drawn bold up to the end, and a marker still being
/// typed is hidden, so no literal asterisks flash by.
fn inline(source: &str, open_tail: bool) -> (String, Vec<Range<usize>>) {
    let mut text = String::with_capacity(source.len());
    let mut bold = Vec::new();
    let mut rest = source;
    while !rest.is_empty() {
        let marker = ["**", "__"].into_iter().find(|m| rest.starts_with(m));
        if let Some(marker) = marker
            && let Some(end) = rest[2..].find(marker)
            && end > 0
            && !rest[2..].starts_with(' ')
        {
            let inner = &rest[2..2 + end];
            let start = text.len();
            text.push_str(inner);
            bold.push(start..text.len());
            rest = &rest[2 + end + 2..];
            continue;
        }
        if open_tail
            && marker.is_some()
            && !rest[2..].starts_with(' ')
            && !rest[2..].contains("**")
            && !rest[2..].contains("__")
        {
            // `**still stream` (or a bare `**` at the very end).
            let start = text.len();
            text.push_str(rest[2..].trim_end_matches(['*', '_']));
            if text.len() > start {
                bold.push(start..text.len());
            }
            break;
        }
        if open_tail && (rest == "*" || rest == "_" || rest == "`") {
            break;
        }
        if rest.starts_with('`')
            && let Some(end) = rest[1..].find('`')
            && end > 0
        {
            text.push_str(&rest[1..1 + end]);
            rest = &rest[1 + end + 1..];
            continue;
        }
        if open_tail && rest.starts_with('`') && !rest[1..].contains('`') {
            rest = &rest[1..];
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        text.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    (text, bold)
}

/// Split an answer into styled lines.
pub fn parse(source: &str) -> Vec<Line> {
    parse_with(source, false)
}

/// [`parse`], with the last line treated as still streaming in.
pub fn parse_streaming(source: &str) -> Vec<Line> {
    parse_with(source, true)
}

fn parse_with(source: &str, streaming: bool) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    let last_line = source.lines().count().saturating_sub(1);
    for (index, raw) in source.lines().enumerate() {
        let indent = raw.len() - raw.trim_start().len();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            // One gap between blocks, none at the start.
            if lines.last().is_some_and(|line| line.kind != LineKind::Gap) {
                lines.push(Line {
                    kind: LineKind::Gap,
                    text: String::new(),
                    bold: Vec::new(),
                });
            }
            continue;
        }
        let (kind, content) = if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("• "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            (
                LineKind::Item {
                    marker: "•".to_owned(),
                    depth: indent / 2,
                },
                rest,
            )
        } else if let Some((number, rest)) = numbered(trimmed) {
            (
                LineKind::Item {
                    marker: format!("{number}."),
                    depth: indent / 2,
                },
                rest,
            )
        } else if trimmed.starts_with('#') {
            let rest = trimmed.trim_start_matches('#');
            if rest.starts_with(' ') {
                (LineKind::Heading, rest.trim())
            } else {
                (LineKind::Paragraph, trimmed)
            }
        } else {
            (LineKind::Paragraph, trimmed)
        };
        let open_tail = streaming && index == last_line && !source.ends_with('\n');
        let (text, bold) = inline(content.trim(), open_tail);
        lines.push(Line { kind, text, bold });
    }
    while lines.last().is_some_and(|line| line.kind == LineKind::Gap) {
        lines.pop();
    }
    lines
}

/// `12. text` or `12) text`.
fn numbered(line: &str) -> Option<(&str, &str)> {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let rest = &line[digits..];
    let rest = rest
        .strip_prefix(". ")
        .or_else(|| rest.strip_prefix(") "))?;
    Some((&line[..digits], rest))
}

/// The answer as elements: one per line, list items with a hanging indent.
pub fn render(source: &str, cx: &App) -> impl IntoElement + use<> {
    render_stream(source, None, cx)
}

/// [`render`] for text that may still be arriving: only the part the
/// reveal has reached is drawn, its newest characters fading in, with the
/// caret after it while the assistant is working.
pub fn render_stream(
    source: &str,
    frame: Option<RevealFrame>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = Theme::get(cx);
    let mut lines = match &frame {
        Some(frame) => parse_streaming(stream::prefix(source, frame.chars)),
        None => parse(source),
    };
    // The caret rides at the end of the last line.
    let caret = frame.and_then(|frame| frame.caret);
    if caret.is_some() && lines.last().is_none_or(|line| line.kind == LineKind::Gap) {
        lines.push(Line {
            kind: LineKind::Paragraph,
            text: String::new(),
            bold: Vec::new(),
        });
    }
    // Characters after each line (for the fade, which runs across lines).
    let mut after = vec![0usize; lines.len()];
    let mut running = 0usize;
    for (index, line) in lines.iter().enumerate().rev() {
        after[index] = running;
        running += line.text.chars().count();
    }
    let bold_style = HighlightStyle {
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    let last = lines.len().saturating_sub(1);
    let accent = theme.accent;
    let styled = |index: usize, line: &Line| {
        let mut text = line.text.clone();
        let mut highlights =
            stream::styled_ranges(&text, &line.bold, bold_style, frame.as_ref(), after[index]);
        if index == last
            && let Some(opacity) = caret
        {
            let start = text.len();
            text.push_str(stream::CARET);
            highlights.push((
                start..text.len(),
                HighlightStyle {
                    color: Some(accent),
                    fade_out: Some(1. - opacity),
                    ..Default::default()
                },
            ));
        }
        StyledText::new(SharedString::from(text)).with_highlights(highlights)
    };
    div()
        .flex()
        .flex_col()
        .gap(px(3.))
        .children(lines.iter().enumerate().map(|(index, line)| {
            match &line.kind {
                LineKind::Gap => div().h(space::S1).into_any_element(),
                LineKind::Heading => div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(styled(index, line))
                    .into_any_element(),
                LineKind::Paragraph => div().child(styled(index, line)).into_any_element(),
                LineKind::Item { marker, depth } => {
                    // A list marker fades in with its first words.
                    let marker_fade = frame.map_or(1., |frame| {
                        frame.alpha(after[index] + line.text.chars().count())
                    });
                    div()
                        .flex()
                        .items_start()
                        .gap(space::S1_5)
                        .pl(px(2. + 14. * (*depth).min(4) as f32))
                        .child(
                            div()
                                .flex_none()
                                .min_w(px(10.))
                                .text_color(theme.text_faint)
                                .opacity(marker_fade)
                                .child(marker.clone()),
                        )
                        .child(div().flex_1().min_w_0().child(styled(index, line)))
                        .into_any_element()
                }
            }
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(marker: &str, depth: usize) -> LineKind {
        LineKind::Item {
            marker: marker.to_owned(),
            depth,
        }
    }

    #[test]
    fn lists_headings_and_bold_lose_their_markers() {
        let lines = parse(
            "## Summary\n\n- **Priya** wants the budget by Friday\n- Kenji is out\n  - back on \
             Monday\n\n1. Reply to Priya\n2) Book the room\n\nThat is all.\n\n",
        );
        let kinds: Vec<LineKind> = lines.iter().map(|line| line.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                LineKind::Heading,
                LineKind::Gap,
                item("•", 0),
                item("•", 0),
                item("•", 1),
                LineKind::Gap,
                item("1.", 0),
                item("2.", 0),
                LineKind::Gap,
                LineKind::Paragraph,
            ]
        );
        assert_eq!(lines[0].text, "Summary");
        assert_eq!(lines[2].text, "Priya wants the budget by Friday");
        assert_eq!(lines[2].bold.len(), 1);
        assert_eq!(&lines[2].text[lines[2].bold[0].clone()], "Priya");
        assert_eq!(lines[4].text, "back on Monday");
        assert_eq!(lines[6].text, "Reply to Priya");
        assert!(lines.iter().all(|line| !line.text.starts_with("- ")));
    }

    #[test]
    fn text_that_only_looks_like_markdown_is_kept() {
        // Half-streamed bold, arithmetic, hyphenated words, a year.
        let lines = parse("The **total is 2 * 3 - 1\n2026 was fine\n-not a list\n#hashtag");
        assert_eq!(lines[0].text, "The **total is 2 * 3 - 1");
        assert!(lines[0].bold.is_empty());
        assert_eq!(lines[1].kind, LineKind::Paragraph);
        assert_eq!(lines[2].kind, LineKind::Paragraph);
        assert_eq!(lines[2].text, "-not a list");
        assert_eq!(lines[3].text, "#hashtag");
        // Bold ranges are byte ranges on character boundaries.
        let lines = parse("- Zoë: **très bien** `code`");
        assert_eq!(lines[0].text, "Zoë: très bien code");
        assert_eq!(&lines[0].text[lines[0].bold[0].clone()], "très bien");
        assert!(parse("").is_empty());
    }

    #[test]
    fn a_streaming_tail_never_flashes_its_markers() {
        // Bold that has opened but not closed yet is drawn bold.
        let lines = parse_streaming("Hello\n- **Priya** and **Ken");
        assert_eq!(lines[1].text, "Priya and Ken");
        assert_eq!(&lines[1].text[lines[1].bold[1].clone()], "Ken");
        // A marker still being typed is hidden.
        assert_eq!(
            parse_streaming("Reply to *")
                .last()
                .unwrap()
                .text
                .trim_end(),
            "Reply to"
        );
        assert_eq!(
            parse_streaming("Reply to **")
                .last()
                .unwrap()
                .text
                .trim_end(),
            "Reply to"
        );
        assert_eq!(
            parse_streaming("run `cargo").last().unwrap().text,
            "run cargo"
        );
        // Only the last line is open; finished lines read as typed.
        let lines = parse_streaming("The **total is 2 * 3\nnext");
        assert_eq!(lines[0].text, "The **total is 2 * 3");
        // A finished answer is parsed as before.
        assert_eq!(parse("Reply to **Ken")[0].text, "Reply to **Ken");
    }
}
