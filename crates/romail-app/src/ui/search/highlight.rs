//! Highlighting of matched text (search results, palette matches).

use gpui::{FontWeight, HighlightStyle, Hsla, SharedString, StyledText};
use std::ops::Range;

/// Byte ranges of every case-insensitive occurrence of any of `terms` in
/// `text`: ascending, merged, always on character boundaries.
pub fn find_terms<S: AsRef<str>>(text: &str, terms: &[S]) -> Vec<Range<usize>> {
    let fold = |c: char| c.to_lowercase().next().unwrap_or(c);
    let hay: Vec<(usize, char)> = text.char_indices().map(|(i, c)| (i, fold(c))).collect();
    let mut found: Vec<Range<usize>> = Vec::new();
    for term in terms {
        let needle: Vec<char> = term.as_ref().chars().map(fold).collect();
        if needle.is_empty() || needle.len() > hay.len() {
            continue;
        }
        let mut at = 0;
        while at + needle.len() <= hay.len() {
            if hay[at..at + needle.len()]
                .iter()
                .map(|(_, c)| *c)
                .eq(needle.iter().copied())
            {
                let start = hay[at].0;
                let end = hay
                    .get(at + needle.len())
                    .map_or(text.len(), |(index, _)| *index);
                found.push(start..end);
                at += needle.len();
            } else {
                at += 1;
            }
        }
    }
    found.sort_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(found.len());
    for range in found {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// How a match is drawn.
#[derive(Clone, Copy, Debug)]
pub struct MatchStyle {
    pub color: Hsla,
    pub background: Option<Hsla>,
}

/// `text` with `ranges` emphasised. Ranges must be ascending, disjoint and
/// on character boundaries (what [`find_terms`] and the fuzzy matcher give).
pub fn styled(
    text: impl Into<SharedString>,
    ranges: &[Range<usize>],
    style: MatchStyle,
) -> StyledText {
    let text: SharedString = text.into();
    let highlight = HighlightStyle {
        color: Some(style.color),
        font_weight: Some(FontWeight::SEMIBOLD),
        background_color: style.background,
        ..Default::default()
    };
    let valid: Vec<(Range<usize>, HighlightStyle)> = ranges
        .iter()
        .filter(|range| {
            range.start < range.end
                && range.end <= text.len()
                && text.is_char_boundary(range.start)
                && text.is_char_boundary(range.end)
        })
        .map(|range| (range.clone(), highlight))
        .collect();
    StyledText::new(text).with_highlights(valid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_every_occurrence_case_insensitively() {
        let text = "Invoice for March: invoice #12 (INVOICE)";
        assert_eq!(find_terms(text, &["invoice"]), vec![0..7, 19..26, 32..39]);
    }

    #[test]
    fn merges_overlapping_and_adjacent_terms() {
        assert_eq!(find_terms("syncengine", &["sync", "engine"]), vec![0..10]);
        assert_eq!(find_terms("abcabc", &["abc", "bca"]), vec![0..6]);
        assert_eq!(find_terms("a b", &["a", "b"]), vec![0..1, 2..3]);
    }

    #[test]
    fn ranges_stay_on_character_boundaries() {
        let text = "Größe: 42 — größer";
        let ranges = find_terms(text, &["größe"]);
        assert_eq!(ranges.len(), 2);
        for range in &ranges {
            assert!(text.is_char_boundary(range.start) && text.is_char_boundary(range.end));
            assert_eq!(text[range.clone()].to_lowercase(), "größe");
        }
        // A needle ending at the very end of the text.
        assert_eq!(find_terms("naïve", &["ïve"]), vec![2..6]);
    }

    #[test]
    fn empty_and_oversized_terms_find_nothing() {
        assert!(find_terms("abc", &[""]).is_empty());
        assert!(find_terms("abc", &["abcd"]).is_empty());
        assert!(find_terms("", &["a"]).is_empty());
        let none: [&str; 0] = [];
        assert!(find_terms("abc", &none).is_empty());
    }
}
