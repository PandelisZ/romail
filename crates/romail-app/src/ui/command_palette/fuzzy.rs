//! Fuzzy matching for the command palette: an in-order subsequence match
//! scored so that prefixes, word starts and unbroken runs rank first, with
//! the matched positions returned for highlighting.

/// A successful match of a needle against a haystack.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FuzzyMatch {
    /// Higher is better. Only comparable for the same needle.
    pub score: i32,
    /// Byte ranges of the matched characters in the haystack, ascending and
    /// merged, ready for `StyledText::with_highlights`.
    pub ranges: Vec<std::ops::Range<usize>>,
}

/// Longest haystack prefix that is examined (in characters).
const MAX_HAYSTACK: usize = 96;
const MATCH: i32 = 1;
const RUN: i32 = 6;
const WORD_START: i32 = 8;
const STRING_START: i32 = 10;
const MAX_GAP_PENALTY: i32 = 4;

fn is_separator(c: char) -> bool {
    !c.is_alphanumeric()
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Match one word (no whitespace) against `haystack`, case-insensitively.
/// Returns `None` when the characters do not occur in order, or only so
/// scattered that the match would be noise.
pub fn match_word(needle: &str, haystack: &str) -> Option<FuzzyMatch> {
    let needle: Vec<char> = needle.chars().map(lower).collect();
    if needle.is_empty() {
        return Some(FuzzyMatch::default());
    }
    let hay: Vec<(usize, char)> = haystack.char_indices().take(MAX_HAYSTACK).collect();
    if hay.len() < needle.len() {
        return None;
    }
    let n = hay.len();
    let m = needle.len();
    let bonus = |j: usize| -> i32 {
        if j == 0 {
            STRING_START
        } else {
            let prev = hay[j - 1].1;
            let here = hay[j].1;
            if is_separator(prev) || (prev.is_lowercase() && here.is_uppercase()) {
                WORD_START
            } else {
                0
            }
        }
    };
    const NONE: i32 = i32::MIN / 2;
    // best[i][j]: best score with needle[i] placed on hay[j].
    let mut best = vec![vec![NONE; n]; m];
    let mut parent = vec![vec![usize::MAX; n]; m];
    for j in 0..n {
        if lower(hay[j].1) == needle[0] {
            best[0][j] = MATCH + bonus(j) - (j as i32).min(MAX_GAP_PENALTY - 1);
        }
    }
    for i in 1..m {
        for j in i..n {
            if lower(hay[j].1) != needle[i] {
                continue;
            }
            let mut top = NONE;
            let mut from = usize::MAX;
            for (k, &previous) in best[i - 1].iter().enumerate().take(j).skip(i - 1) {
                if previous == NONE {
                    continue;
                }
                let step = if k + 1 == j {
                    RUN.max(bonus(j))
                } else {
                    bonus(j) - ((j - k - 1) as i32).min(MAX_GAP_PENALTY)
                };
                if previous + step > top {
                    top = previous + step;
                    from = k;
                }
            }
            if top != NONE {
                best[i][j] = top + MATCH;
                parent[i][j] = from;
            }
        }
    }
    let (mut end, mut score) = (usize::MAX, NONE);
    for (j, &candidate) in best[m - 1].iter().enumerate() {
        if candidate > score {
            score = candidate;
            end = j;
        }
    }
    // A match that earned no run or word-start bonus at all is noise.
    if end == usize::MAX || score < m as i32 + 2 {
        return None;
    }
    let mut positions = vec![0usize; m];
    let mut j = end;
    for i in (0..m).rev() {
        positions[i] = j;
        j = parent[i][j];
    }
    // Whole-string and prefix matches lead.
    if positions[0] == 0 && positions[m - 1] == m - 1 {
        score += if n == m { 60 } else { 24 };
    }
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for position in positions {
        let (start, c) = hay[position];
        let end = start + c.len_utf8();
        match ranges.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => ranges.push(start..end),
        }
    }
    Some(FuzzyMatch { score, ranges })
}

/// Match a whole query: every whitespace-separated word must match either
/// `title` (fuzzy, scored and highlighted) or occur in `extra` (plain
/// substring; weak score, no highlight). An empty query matches everything
/// with score 0.
pub fn match_query(query: &str, title: &str, extra: &str) -> Option<FuzzyMatch> {
    let mut total = FuzzyMatch::default();
    let mut extra_lower: Option<String> = None;
    for word in query.split_whitespace() {
        match match_word(word, title) {
            Some(found) => {
                total.score += found.score;
                total.ranges.extend(found.ranges);
            }
            None => {
                let extra_lower = extra_lower.get_or_insert_with(|| extra.to_lowercase());
                if !extra_lower.contains(&word.to_lowercase()) {
                    return None;
                }
                total.score += 1;
            }
        }
    }
    total.ranges.sort_by_key(|range| range.start);
    let mut merged: Vec<std::ops::Range<usize>> = Vec::with_capacity(total.ranges.len());
    for range in total.ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    total.ranges = merged;
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(needle: &str, haystack: &str) -> Option<i32> {
        match_word(needle, haystack).map(|m| m.score)
    }

    fn marked(needle: &str, haystack: &str) -> String {
        let found = match_query(needle, haystack, "").unwrap();
        let mut out = String::new();
        let mut at = 0;
        for range in found.ranges {
            out.push_str(&haystack[at..range.start]);
            out.push('[');
            out.push_str(&haystack[range.clone()]);
            out.push(']');
            at = range.end;
        }
        out.push_str(&haystack[at..]);
        out
    }

    #[test]
    fn subsequences_match_in_order_and_case_insensitively() {
        assert!(score("arc", "Archive").is_some());
        assert!(score("ARCH", "archive").is_some());
        assert!(score("gti", "Go to Inbox").is_some());
        assert!(score("mrk", "Mark read").is_some());
        assert!(score("xyz", "Archive").is_none());
        assert!(score("evihcra", "Archive").is_none(), "order matters");
        assert!(score("archives", "Archive").is_none(), "needle longer");
    }

    #[test]
    fn ranking_prefers_exact_then_prefix_then_word_starts_then_scatter() {
        let exact = score("archive", "Archive").unwrap();
        let prefix = score("archive", "Archive all read").unwrap();
        let inner = score("archive", "Unarchive").unwrap();
        assert!(exact > prefix, "{exact} {prefix}");
        assert!(prefix > inner, "{prefix} {inner}");

        let initials = score("gi", "Go to Inbox").unwrap();
        let scattered = score("gi", "Toggle important").unwrap_or(i32::MIN);
        assert!(initials > scattered, "{initials} {scattered}");

        let run = score("star", "Go to Starred").unwrap();
        let spread = score("star", "Switch theme (system / dark)").unwrap_or(i32::MIN);
        assert!(run > spread, "{run} {spread}");
    }

    #[test]
    fn scattered_single_letters_are_rejected_as_noise() {
        // Every letter of "send" occurs in order, but never adjacent and
        // never at a word start.
        assert!(score("oeai", "Toggle performance overlay stays").is_none());
        // Two letters with nothing in their favour.
        assert!(score("rv", "Archive").is_none());
    }

    #[test]
    fn positions_are_byte_ranges_and_runs_are_merged() {
        assert_eq!(marked("arch", "Archive"), "[Arch]ive");
        assert_eq!(marked("gti", "Go to Inbox"), "[G]o [t]o [I]nbox");
        // Multi-byte characters before and inside the match.
        assert_eq!(marked("über", "Zur Übersicht"), "Zur [Über]sicht");
        assert_eq!(marked("label", "New label…"), "New [label]…");
    }

    #[test]
    fn queries_need_every_word_and_may_fall_back_to_the_extra_text() {
        assert!(match_query("go inbox", "Go to Inbox", "Navigation").is_some());
        assert!(match_query("go zebra", "Go to Inbox", "Navigation").is_none());
        // "navigation" only occurs in the extra text.
        let found = match_query("inbox navigation", "Go to Inbox", "Navigation").unwrap();
        assert_eq!(found.ranges, vec![6..11]);
        // Overlapping word matches merge into one range.
        let found = match_query("arch archive", "Archive", "").unwrap();
        assert_eq!(found.ranges, vec![0..7]);
        // The empty query matches with a neutral score.
        assert_eq!(match_query("  ", "Anything", "").unwrap().score, 0);
    }

    #[test]
    fn long_haystacks_are_bounded() {
        let long = format!("{}needle", "x ".repeat(200));
        assert!(match_word("needle", &long).is_none(), "beyond the window");
        assert!(match_word("x", &long).is_some());
    }
}
