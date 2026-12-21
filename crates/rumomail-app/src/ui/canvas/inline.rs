//! Inline text: drawing canvas spans (marks, links, highlight) and moving
//! them in and out of the rich text field the editor uses.
//!
//! The editor is the app's one text field in rich mode
//! (`TextInput::rich_text`), so bold, italic, strikethrough and code show
//! while typing (`cmd-b`, `cmd-i`, `cmd-shift-x`, `cmd-e`). The canvas's
//! highlighter rides on the field's underline (`cmd-u`). Links to
//! conversations and people have no URL; while a block is edited they are
//! parked as numbered `https://rumomail.invalid/ref/<n>` targets and turned
//! back into the same links when the edit is committed (a target that is
//! not in the table is dropped, never followed).

use crate::theme::Theme;
use crate::ui::components::tooltip;
use gpui::{
    AnyElement, App, FontStyle, FontWeight, HighlightStyle, InteractiveText, SharedString,
    StrikethroughStyle, StyledText, UnderlineStyle, div, prelude::*, px,
};
use rumomail_canvas::blocks::{InlineLink, Marks, Span, is_safe_url};
use rumomail_core::model::{BodyBlock, TextSpan};
use rumomail_core::richtext::RichText;
use std::ops::Range;
use std::rc::Rc;

/// Where parked internal links point while a block is edited.
pub const REF_PREFIX: &str = "https://rumomail.invalid/ref/";

/// What a click on an inline link asks the view to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkClick {
    Url(String),
    Thread(rumomail_canvas::blocks::MailRef),
    Person(String),
}

/// The text field's document for `spans`, and the table of internal links
/// parked in it.
pub fn to_rich(spans: &[Span]) -> (RichText, Vec<InlineLink>) {
    let mut refs: Vec<InlineLink> = Vec::new();
    let text_spans = spans
        .iter()
        .map(|span| {
            let link = match &span.link {
                Some(InlineLink::Url { url }) => Some(url.clone()),
                Some(other) => {
                    let n = refs.iter().position(|r| r == other).unwrap_or_else(|| {
                        refs.push(other.clone());
                        refs.len() - 1
                    });
                    Some(format!("{REF_PREFIX}{n}"))
                }
                None => None,
            };
            TextSpan {
                text: span.text.clone(),
                bold: span.marks.bold,
                italic: span.marks.italic,
                underline: span.marks.highlight,
                strikethrough: span.marks.strike,
                code: span.marks.code,
                link,
            }
        })
        .collect();
    (
        RichText {
            blocks: vec![BodyBlock::Paragraph { spans: text_spans }],
        },
        refs,
    )
}

/// Canvas spans for what the field holds. Paragraphs the field split the
/// text into are joined with a blank line; parked links come back from
/// `refs`; unsafe or unknown targets lose their link.
pub fn from_rich(document: &RichText, refs: &[InlineLink]) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    for (i, block) in document.blocks.iter().enumerate() {
        if i > 0 {
            out.push(Span::plain("\n\n"));
        }
        let Some(spans) = block.spans() else {
            let text = block.plain_text();
            if !text.is_empty() {
                out.push(Span::plain(text));
            }
            continue;
        };
        for span in spans {
            let link =
                span.link
                    .as_deref()
                    .and_then(|target| match target.strip_prefix(REF_PREFIX) {
                        Some(n) => n.parse::<usize>().ok().and_then(|n| refs.get(n).cloned()),
                        None => is_safe_url(target).then(|| InlineLink::Url {
                            url: target.to_owned(),
                        }),
                    });
            out.push(Span {
                text: span.text.clone(),
                marks: Marks {
                    bold: span.bold,
                    italic: span.italic,
                    strike: span.strikethrough,
                    code: span.code,
                    highlight: span.underline,
                },
                link,
            });
        }
    }
    let joined = super::model::merge_spans(out);
    // Trailing blank paragraphs the field keeps are not content.
    trim_end(joined)
}

fn trim_end(mut spans: Vec<Span>) -> Vec<Span> {
    while let Some(last) = spans.last_mut() {
        let trimmed = last.text.trim_end_matches('\n').len();
        if trimmed == 0 {
            spans.pop();
        } else {
            last.text.truncate(trimmed);
            break;
        }
    }
    spans
}

/// Flattened text with the style of every run, ready for `StyledText`.
pub struct Prepared {
    pub text: SharedString,
    pub runs: Vec<(Range<usize>, Marks, bool)>,
    pub links: Vec<(Range<usize>, LinkClick)>,
}

/// Lay spans out as one string with runs (empty spans dropped).
pub fn prepare(spans: &[Span]) -> Prepared {
    let mut text = String::new();
    let mut runs = Vec::new();
    let mut links = Vec::new();
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let start = text.len();
        text.push_str(&span.text);
        let range = start..text.len();
        let click = match &span.link {
            Some(InlineLink::Url { url }) if is_safe_url(url) => Some(LinkClick::Url(url.clone())),
            Some(InlineLink::Url { .. }) | None => None,
            Some(InlineLink::Thread { thread }) => Some(LinkClick::Thread(thread.clone())),
            Some(InlineLink::Person { email }) => Some(LinkClick::Person(email.clone())),
        };
        runs.push((range.clone(), span.marks, click.is_some()));
        if let Some(click) = click {
            links.push((range, click));
        }
    }
    Prepared {
        text: text.into(),
        runs,
        links,
    }
}

fn highlight(marks: Marks, link: bool, theme: &Theme) -> HighlightStyle {
    HighlightStyle {
        color: link.then_some(theme.accent_text),
        font_weight: marks.bold.then_some(FontWeight::SEMIBOLD),
        font_style: marks.italic.then_some(FontStyle::Italic),
        background_color: if marks.highlight {
            Some(theme.warning.opacity(if theme.dark { 0.28 } else { 0.30 }))
        } else if marks.code {
            Some(theme.surface_active)
        } else {
            None
        },
        underline: link.then(|| UnderlineStyle {
            thickness: px(1.),
            color: Some(theme.accent_text.opacity(0.45)),
            wavy: false,
        }),
        strikethrough: marks.strike.then(|| StrikethroughStyle {
            thickness: px(1.),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// What a click on a link in inline text calls.
pub type LinkHandler = Rc<dyn Fn(LinkClick, &mut gpui::Window, &mut App)>;

/// Draw inline text. `on_link` gets the link that was clicked; `id` must
/// be unique on screen. Plain text without links is a static `StyledText`.
pub fn render(
    id: impl Into<gpui::ElementId>,
    spans: &[Span],
    on_link: LinkHandler,
    cx: &App,
) -> AnyElement {
    let theme = Theme::get(cx);
    let prepared = prepare(spans);
    let mono: Vec<(Range<usize>, SharedString)> = prepared
        .runs
        .iter()
        .filter(|(_, marks, _)| marks.code)
        .map(|(range, _, _)| (range.clone(), theme.font_mono.clone()))
        .collect();
    let mut styled = StyledText::new(prepared.text.clone()).with_highlights(
        prepared
            .runs
            .iter()
            .filter(|(_, marks, link)| *link || *marks != Marks::default())
            .map(|(range, marks, link)| (range.clone(), highlight(*marks, *link, theme))),
    );
    if !mono.is_empty() {
        styled = styled.with_font_family_overrides(mono);
    }
    if prepared.links.is_empty() {
        return div().child(styled).into_any_element();
    }
    let ranges: Vec<Range<usize>> = prepared.links.iter().map(|(r, _)| r.clone()).collect();
    let clicks: Vec<LinkClick> = prepared.links.iter().map(|(_, c)| c.clone()).collect();
    let tips = clicks.clone();
    let tip_ranges = ranges.clone();
    InteractiveText::new(id, styled)
        .on_click(ranges, move |index, window, cx| {
            if let Some(click) = clicks.get(index) {
                on_link(click.clone(), window, cx);
            }
        })
        .tooltip(move |index, window, cx| {
            let n = tip_ranges.iter().position(|r| r.contains(&index))?;
            let label: SharedString = match &tips[n] {
                LinkClick::Url(url) => url.clone().into(),
                LinkClick::Thread(_) => "Open the conversation".into(),
                LinkClick::Person(email) => email.clone().into(),
            };
            Some(tooltip::text(label, None)(window, cx))
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_canvas::blocks::MailRef;

    #[test]
    fn rich_round_trip_keeps_marks_and_every_kind_of_link() {
        let thread = InlineLink::Thread {
            thread: MailRef {
                account: "ada@example.com".into(),
                account_id: None,
                thread: rumomail_core::ThreadId::new("t1"),
                message: None,
            },
        };
        let spans = vec![
            Span::plain("Reply to "),
            Span {
                text: "Sam".into(),
                marks: Marks::default(),
                link: Some(InlineLink::Person {
                    email: "sam@example.com".into(),
                }),
            },
            Span {
                text: " about ".into(),
                marks: Marks {
                    highlight: true,
                    ..Marks::default()
                },
                link: None,
            },
            Span {
                text: "the contract".into(),
                marks: Marks {
                    bold: true,
                    ..Marks::default()
                },
                link: Some(thread.clone()),
            },
            Span {
                text: " (site)".into(),
                marks: Marks::default(),
                link: Some(InlineLink::Url {
                    url: "https://example.com".into(),
                }),
            },
        ];
        let (rich, refs) = to_rich(&spans);
        assert_eq!(refs.len(), 2);
        assert_eq!(from_rich(&rich, &refs), spans);
        // A parked target that is not in the table, or an unsafe one, is
        // dropped.
        let forged = RichText {
            blocks: vec![BodyBlock::Paragraph {
                spans: vec![
                    TextSpan {
                        text: "x".into(),
                        link: Some(format!("{REF_PREFIX}9")),
                        ..TextSpan::default()
                    },
                    TextSpan {
                        text: "y".into(),
                        link: Some("javascript:alert(1)".into()),
                        ..TextSpan::default()
                    },
                ],
            }],
        };
        assert!(from_rich(&forged, &refs).iter().all(|s| s.link.is_none()));
        // Paragraphs join with a blank line; trailing blank lines go.
        let two = RichText {
            blocks: vec![
                BodyBlock::Paragraph {
                    spans: vec![TextSpan::plain("a")],
                },
                BodyBlock::Paragraph {
                    spans: vec![TextSpan::plain("b")],
                },
                BodyBlock::Paragraph { spans: vec![] },
            ],
        };
        assert_eq!(
            rumomail_canvas::blocks::inline_text(&from_rich(&two, &[])),
            "a\n\nb"
        );
    }

    #[test]
    fn prepared_text_maps_links_and_skips_empty_spans() {
        let spans = vec![
            Span::plain(""),
            Span::plain("see "),
            Span {
                text: "docs".into(),
                marks: Marks::default(),
                link: Some(InlineLink::Url {
                    url: "https://example.com/d".into(),
                }),
            },
            Span {
                text: " bad".into(),
                marks: Marks::default(),
                link: Some(InlineLink::Url {
                    url: "javascript:x".into(),
                }),
            },
        ];
        let p = prepare(&spans);
        assert_eq!(p.text.as_ref(), "see docs bad");
        assert_eq!(p.links.len(), 1, "an unsafe URL is not clickable");
        assert_eq!(p.links[0].0, 4..8);
    }
}
