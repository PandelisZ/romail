//! The little Markdown the assistant writes in summaries and answers: bullet
//! and numbered lists, headings and `**bold**`. Shown as styled text instead
//! of literal `- ` and `**`. Nothing here is interpreted beyond styling:
//! links stay plain text and no remote content is ever fetched.

use std::ops::Range;

use gpui::{
    App, FontWeight, HighlightStyle, IntoElement, ParentElement, SharedString, Styled, StyledText,
    div, px,
};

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
/// the bold text is. An unclosed marker is left as typed (the text may
/// still be streaming).
fn inline(source: &str) -> (String, Vec<Range<usize>>) {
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
        if rest.starts_with('`')
            && let Some(end) = rest[1..].find('`')
            && end > 0
        {
            text.push_str(&rest[1..1 + end]);
            rest = &rest[1 + end + 1..];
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
    let mut lines: Vec<Line> = Vec::new();
    for raw in source.lines() {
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
        let (text, bold) = inline(content.trim());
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
    let theme = Theme::get(cx);
    let styled = |line: &Line| {
        let highlights: Vec<(Range<usize>, HighlightStyle)> = line
            .bold
            .iter()
            .map(|range| {
                (
                    range.clone(),
                    HighlightStyle {
                        font_weight: Some(FontWeight::SEMIBOLD),
                        ..Default::default()
                    },
                )
            })
            .collect();
        StyledText::new(SharedString::from(line.text.clone())).with_highlights(highlights)
    };
    div()
        .flex()
        .flex_col()
        .gap(px(3.))
        .children(parse(source).iter().map(|line| {
            match &line.kind {
                LineKind::Gap => div().h(space::S1).into_any_element(),
                LineKind::Heading => div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(styled(line))
                    .into_any_element(),
                LineKind::Paragraph => div().child(styled(line)).into_any_element(),
                LineKind::Item { marker, depth } => div()
                    .flex()
                    .items_start()
                    .gap(space::S1_5)
                    .pl(px(2. + 14. * (*depth).min(4) as f32))
                    .child(
                        div()
                            .flex_none()
                            .min_w(px(10.))
                            .text_color(theme.text_faint)
                            .child(marker.clone()),
                    )
                    .child(div().flex_1().min_w_0().child(styled(line)))
                    .into_any_element(),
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
}
