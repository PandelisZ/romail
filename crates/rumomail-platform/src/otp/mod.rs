//! One-time-code detection (requirement G).
//!
//! [`Extractor`] implements [`OneTimeCodeScanner`]: pure CPU, no I/O, no
//! allocation-heavy work, bounded input, linear-time regexes only (the
//! `regex` crate has no backtracking), so hostile mail cannot make it slow.
//!
//! ## How it decides
//!
//! 1. **The message must talk about a code.** Without a one-time-code phrase
//!    ("verification code", "Bestätigungscode", "验证码", "is your … code",
//!    …) in the subject or body nothing is ever returned. Phrases such as
//!    "promo code", "zip code" or "tracking code" do not count.
//! 2. **Candidates** are found by a small hand-written tokenizer: 4-10 digit
//!    numbers, grouped numbers (`123 456`, `123-456`, `1234 5678`,
//!    `4 9 3 8 1 7`), alphanumeric codes (`G7K2QX`, `G7K-2QX`) and, only
//!    when directly labelled, upper-case letter codes. URLs and e-mail
//!    addresses are removed first.
//! 3. **Rejections**: prices and decimals, dates and times, percentages,
//!    quantities with units, phone numbers, ZIP codes, anything labelled as
//!    an order / invoice / tracking / reference / account / card number,
//!    years (unless directly labelled as the code), meeting invitations.
//! 4. **Scoring**: shape (six digits is the classic), a keyword right before
//!    or after the candidate, a direct label ("code: 123456"), the code on a
//!    line of its own, expiry/secrecy wording, the sender. The best
//!    candidate wins; below [`MIN_REPORTED_CONFIDENCE`] nothing is returned.
//!
//! The acceptance bar is the table-driven corpus in `tests/otp_corpus.rs`.
//!
//! Codes are never logged here (there is no logging in this module at all).

mod lexicon;
mod service;

use lexicon::Lexicon;
use rumomail_core::otp::{OneTimeCode, OneTimeCodeScanner, OtpInput};
use std::sync::LazyLock;

pub use service::service_name;

/// Detections scoring below this are not reported at all. (The app acts only
/// from `OtpConfig::min_confidence`, 75 by default.)
pub const MIN_REPORTED_CONFIDENCE: u8 = 60;

/// At most this many bytes of each text are examined.
pub const MAX_SCANNED_BYTES: usize = 24 * 1024;

static LEXICON: LazyLock<Lexicon> = LazyLock::new(Lexicon::new);

/// The one-time-code detector. Cheap to construct and `Copy`; the compiled
/// patterns are shared process-wide.
#[derive(Clone, Copy, Debug, Default)]
pub struct Extractor;

impl Extractor {
    pub fn new() -> Self {
        // Patterns compile lazily on first scan (or via `Extractor::warm` on
        // a background thread after the first frame), keeping cold start fast.
        Extractor
    }

    /// Pre-compile the regex lexicon on a background thread after startup.
    pub fn warm() {
        LazyLock::force(&LEXICON);
    }
}

impl OneTimeCodeScanner for Extractor {
    fn detect(&self, input: &OtpInput<'_>) -> Option<OneTimeCode> {
        detect(input)
    }
}

/// Convenience for callers that only have a subject and a body.
pub fn detect_in_text(subject: &str, body: &str) -> Option<OneTimeCode> {
    detect(&OtpInput {
        subject,
        plain: Some(body),
        ..OtpInput::default()
    })
}

fn detect(input: &OtpInput<'_>) -> Option<OneTimeCode> {
    let lex = &*LEXICON;
    let subject = normalize(input.subject, 1024);
    let sender_bonus = sender_signal(input.from_email);

    // The bodies we may look at, best first. A useless text/plain stub
    // ("view this message in HTML") must not hide the code in the HTML part.
    let bodies = [input.plain, input.html_text, Some(input.snippet)];
    let mut best: Option<Scored> = None;
    let mut seen_body = false;
    for body in bodies.into_iter().flatten() {
        if body.trim().is_empty() {
            continue;
        }
        seen_body = true;
        let body = normalize(body, MAX_SCANNED_BYTES);
        if let Some(found) = scan_message(lex, &subject, &body, sender_bonus)
            && best.as_ref().is_none_or(|b| found.score > b.score)
        {
            best = Some(found);
        }
        // A confident hit in the preferred body is final.
        if best.as_ref().is_some_and(|b| b.score >= 75) {
            break;
        }
    }
    if !seen_body {
        best = scan_message(lex, &subject, "", sender_bonus);
    }

    let best = best?;
    let confidence = best.score.clamp(0, 100) as u8;
    if confidence < MIN_REPORTED_CONFIDENCE {
        return None;
    }
    Some(OneTimeCode {
        code: best.code,
        display: best.display,
        service: service_name(input),
        confidence,
    })
}

// ---------------------------------------------------------------------------
// Redaction
// ---------------------------------------------------------------------------

/// Remove every occurrence of `code` from `text`, like
/// [`rumomail_core::otp::redact_code`], but also when the mail writes the code
/// with full-width or Arabic-Indic digits, or hides zero-width characters
/// inside it (forms the extractor itself sees through). Use this one before
/// text leaves the process (Roder, MCP, widget, notifications).
pub fn redact(text: &str, code: &OneTimeCode) -> String {
    let needle: Vec<char> = code
        .code
        .chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if needle.is_empty() {
        return text.to_owned();
    }
    // What a character counts as when matching.
    enum Kind {
        /// Zero-width: invisible, skipped inside a match.
        Ignorable,
        Separator,
        Char(char),
    }
    let classify = |c: char| match c {
        '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}' | '\u{ad}' | '\u{34f}' => Kind::Ignorable,
        ' '
        | '-'
        | '.'
        | '\u{a0}'
        | '\u{2000}'..='\u{200a}'
        | '\u{202f}'
        | '\u{205f}'
        | '\u{3000}'
        | '\u{2010}'..='\u{2013}'
        | '\u{2212}' => Kind::Separator,
        '\u{ff10}'..='\u{ff19}' | '\u{ff21}'..='\u{ff3a}' | '\u{ff41}'..='\u{ff5a}' => Kind::Char(
            char::from_u32(c as u32 - 0xff01 + 0x21)
                .unwrap_or(c)
                .to_ascii_lowercase(),
        ),
        '\u{660}'..='\u{669}' => Kind::Char((b'0' + (c as u32 - 0x660) as u8) as char),
        '\u{6f0}'..='\u{6f9}' => Kind::Char((b'0' + (c as u32 - 0x6f0) as u8) as char),
        '\u{966}'..='\u{96f}' => Kind::Char((b'0' + (c as u32 - 0x966) as u8) as char),
        _ => Kind::Char(c.to_ascii_lowercase()),
    };
    let is_word = |c: char| matches!(classify(c), Kind::Char(f) if f.is_ascii_alphanumeric());

    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = String::with_capacity(text.len());
    let mut copied_to = 0;
    let mut i = 0;
    while i < chars.len() {
        let (mut k, mut matched, mut last_was_sep) = (i, 0, true);
        while matched < needle.len() && k < chars.len() {
            match classify(chars[k].1) {
                Kind::Char(f) if f == needle[matched] => {
                    matched += 1;
                    last_was_sep = false;
                }
                Kind::Ignorable if matched > 0 => {}
                Kind::Separator if matched > 0 && !last_was_sep => last_was_sep = true,
                _ => break,
            }
            k += 1;
        }
        let bounded_left = i == 0 || !is_word(chars[i - 1].1);
        let bounded_right = k >= chars.len() || !is_word(chars[k].1);
        if matched == needle.len() && bounded_left && bounded_right {
            out.push_str(&text[copied_to..chars[i].0]);
            out.push_str(rumomail_core::otp::REDACTED_CODE);
            copied_to = chars.get(k).map_or(text.len(), |(b, _)| *b);
            i = k.max(i + 1);
        } else {
            i += 1;
        }
    }
    out.push_str(&text[copied_to..]);
    out
}

// ---------------------------------------------------------------------------
// Normalisation
// ---------------------------------------------------------------------------

/// Bound the input and fold the characters that only differ typographically:
/// full-width digits/letters to ASCII, exotic spaces to a plain space,
/// zero-width characters removed, URLs and e-mail addresses dropped.
fn normalize(text: &str, max_bytes: usize) -> String {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let text = &text[..end];
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\r' => {}
            '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}' | '\u{ad}' | '\u{34f}' => {}
            '\u{a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\t' => {
                out.push(' ')
            }
            // Full-width digits and letters (punctuation stays as it is:
            // "，" must not turn "829104，5分钟" into a decimal number).
            '\u{ff10}'..='\u{ff19}' | '\u{ff21}'..='\u{ff3a}' | '\u{ff41}'..='\u{ff5a}' => {
                out.push(char::from_u32(c as u32 - 0xff01 + 0x21).unwrap_or(c));
            }
            // Dashes that are used like a hyphen between code groups.
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2212}' => out.push('-'),
            // Arabic-Indic and extended Arabic-Indic digits.
            '\u{660}'..='\u{669}' => out.push((b'0' + (c as u32 - 0x660) as u8) as char),
            '\u{6f0}'..='\u{6f9}' => out.push((b'0' + (c as u32 - 0x6f0) as u8) as char),
            // Devanagari digits.
            '\u{966}'..='\u{96f}' => out.push((b'0' + (c as u32 - 0x966) as u8) as char),
            _ => out.push(c),
        }
    }
    let lex = &*LEXICON;
    if lex.url_or_email.is_match(&out) {
        out = lex.url_or_email.replace_all(&out, " ").into_owned();
    }
    out
}

fn sender_signal(from_email: &str) -> i32 {
    let local = from_email
        .split('@')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    const HINTS: [&str; 14] = [
        "noreply",
        "no-reply",
        "no_reply",
        "donotreply",
        "do-not-reply",
        "security",
        "verify",
        "verification",
        "account",
        "login",
        "signin",
        "auth",
        "otp",
        "notification",
    ];
    if HINTS.iter().any(|h| local.contains(h)) {
        5
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Scanning one subject + body pair
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Scored {
    code: String,
    display: String,
    score: i32,
}

/// Message-level evidence shared by every candidate.
struct Evidence {
    /// An unambiguous one-time-code phrase occurs somewhere.
    strong: bool,
    strong_in_subject: bool,
    /// Only weaker wording ("confirmation code", a bare "code:") occurs.
    weak: bool,
    /// Expiry or secrecy wording ("expires in", "do not share").
    urgency: bool,
    /// The message looks like a receipt, shipment, booking or newsletter.
    commerce: bool,
    /// The message is a meeting or calendar invitation.
    meeting: bool,
}

fn scan_message(lex: &Lexicon, subject: &str, body: &str, sender_bonus: i32) -> Option<Scored> {
    let subject_kw = keywords(lex, subject);
    let body_kw = keywords(lex, body);
    let strong_in_subject = subject_kw.iter().any(|k| k.strong);
    let strong = strong_in_subject || body_kw.iter().any(|k| k.strong);
    let weak = !subject_kw.is_empty() || !body_kw.is_empty();
    if !strong && !weak {
        return None;
    }
    let evidence = Evidence {
        strong,
        strong_in_subject,
        weak,
        urgency: lex.urgency.is_match(subject) || lex.urgency.is_match(body),
        commerce: lex.commerce.is_match(subject) || lex.commerce.is_match(body),
        meeting: lex.meeting.is_match(subject) || lex.meeting.is_match(body),
    };
    // Invitations carry meeting ids and passcodes that look exactly like
    // one-time codes. Only an explicit one-time-code subject overrides.
    if evidence.meeting && !evidence.strong_in_subject {
        return None;
    }
    // Receipts, bookings and shipping notices only count with unambiguous
    // one-time-code wording ("confirmation code" alone is a booking ref).
    if evidence.commerce && !evidence.strong {
        return None;
    }

    let subject_cands = candidates(lex, subject);
    let body_cands = candidates(lex, body);
    let total = subject_cands.len() + body_cands.len();

    let mut best: Option<Scored> = None;
    let mut consider = |text: &str, kws: &[Keyword], cands: &[Candidate], in_subject: bool| {
        for cand in cands {
            let Some(score) = score_candidate(
                lex,
                text,
                kws,
                cand,
                &evidence,
                in_subject,
                total == 1,
                sender_bonus,
            ) else {
                continue;
            };
            // Ties go to the earlier candidate (subject first).
            if best.as_ref().is_none_or(|b| score > b.score) {
                best = Some(Scored {
                    code: cand.code.clone(),
                    display: text[cand.start..cand.end].to_owned(),
                    score,
                });
            }
        }
    };
    consider(subject, &subject_kw, &subject_cands, true);
    consider(body, &body_kw, &body_cands, false);
    best
}

// ---------------------------------------------------------------------------
// Keywords
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Keyword {
    start: usize,
    end: usize,
    strong: bool,
}

fn keywords(lex: &Lexicon, text: &str) -> Vec<Keyword> {
    let mut out: Vec<Keyword> = Vec::new();
    for m in lex.strong.find_iter(text) {
        // "is your promo code" and friends.
        if lex.strong_is_disqualified(text, m.start(), m.end()) {
            continue;
        }
        out.push(Keyword {
            start: m.start(),
            end: m.end(),
            strong: true,
        });
    }
    for m in lex.generic.find_iter(text) {
        // "promo code", "zip code", "tracking code", "code of conduct", …
        if lex.is_disqualified_generic(text, m.start(), m.end()) {
            continue;
        }
        // Covered by a strong phrase already.
        if out
            .iter()
            .any(|k| k.strong && m.start() >= k.start && m.end() <= k.end)
        {
            continue;
        }
        out.push(Keyword {
            start: m.start(),
            end: m.end(),
            strong: false,
        });
    }
    out.retain(|k| k.end - k.start <= MAX_KEYWORD_BYTES);
    out.sort_by_key(|k| k.start);
    out
}

// ---------------------------------------------------------------------------
// Candidates
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// A run of 4-10 digits.
    Digits(usize),
    /// `123 456`, `123-456`, `1234 5678`, `123 456 789`, `4 9 3 8 1 7`.
    GroupedDigits(usize),
    /// Letters and digits mixed, upper case (`G7K2QX`).
    Alnum,
    /// Mixed with lower-case letters (`g7k2qx`); needs a direct label.
    AlnumLower,
    /// `G7K-2QX`.
    GroupedAlnum,
    /// Upper-case letters only (`QWXKZP`); needs a direct label.
    Letters,
}

#[derive(Clone, Debug)]
struct Candidate {
    start: usize,
    end: usize,
    /// Compact form (separators removed).
    code: String,
    shape: Shape,
    /// Looks like a year (1900-2099).
    year_like: bool,
    /// Part of a run of three or more space-separated digit groups.
    crowded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WordKind {
    Digits,
    Letters,
    Mixed,
}

#[derive(Clone, Copy, Debug)]
struct Word {
    start: usize,
    end: usize,
    kind: WordKind,
}

/// Maximal runs of ASCII letters and digits. Everything else (punctuation,
/// spaces, non-ASCII text such as CJK) separates words, so `コードは493817です`
/// yields the word `493817`.
fn words(text: &str) -> Vec<Word> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphanumeric() {
            let start = i;
            let (mut digits, mut letters) = (false, false);
            while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                if bytes[i].is_ascii_digit() {
                    digits = true;
                } else {
                    letters = true;
                }
                i += 1;
            }
            let kind = match (digits, letters) {
                (true, false) => WordKind::Digits,
                (false, true) => WordKind::Letters,
                _ => WordKind::Mixed,
            };
            out.push(Word {
                start,
                end: i,
                kind,
            });
        } else {
            i += 1;
        }
    }
    out
}

fn candidates(lex: &Lexicon, text: &str) -> Vec<Candidate> {
    let bytes = text.as_bytes();
    let ws = words(text);
    let mut out = Vec::new();
    let mut i = 0;
    while i < ws.len() {
        let w = ws[i];
        // --- grouped alphanumeric: G7K-2QX, AB12-CD34 ----------------------
        if let Some((n, cand)) = grouped_alnum(text, &ws, i) {
            if boundaries_ok(lex, text, cand.start, cand.end, false) {
                out.push(cand);
            }
            i += n;
            continue;
        }
        match w.kind {
            WordKind::Digits => {
                // Collect the run of digit groups joined by single separators.
                let mut run = vec![w];
                let mut joiners: Vec<u8> = Vec::new();
                let mut j = i + 1;
                while j < ws.len() && ws[j].kind == WordKind::Digits {
                    let gap = &bytes[run.last().map_or(w.end, |r| r.end)..ws[j].start];
                    if gap.len() == 1 && matches!(gap[0], b' ' | b'-' | b'.' | b',' | b'/' | b':') {
                        joiners.push(gap[0]);
                        run.push(ws[j]);
                        j += 1;
                    } else {
                        break;
                    }
                }
                digit_run(lex, text, &run, &joiners, &mut out);
                i = j;
            }
            WordKind::Mixed => {
                let len = w.end - w.start;
                if (5..=10).contains(&len) {
                    let token = &text[w.start..w.end];
                    if let Some(shape) = alnum_shape(token)
                        && boundaries_ok(lex, text, w.start, w.end, false)
                    {
                        out.push(Candidate {
                            start: w.start,
                            end: w.end,
                            code: token.to_owned(),
                            shape,
                            year_like: false,
                            crowded: false,
                        });
                    }
                }
                i += 1;
            }
            WordKind::Letters => {
                let len = w.end - w.start;
                let token = &text[w.start..w.end];
                if (5..=8).contains(&len)
                    && token.bytes().all(|b| b.is_ascii_uppercase())
                    && !neighbours_shout(text, &ws, i)
                    && !lex.is_common_caps_word(token)
                    && boundaries_ok(lex, text, w.start, w.end, false)
                {
                    out.push(Candidate {
                        start: w.start,
                        end: w.end,
                        code: token.to_owned(),
                        shape: Shape::Letters,
                        year_like: false,
                        crowded: false,
                    });
                }
                i += 1;
            }
        }
    }
    out
}

/// Whether an upper-case word sits in upper-case text ("YOUR CODE IS BELOW"),
/// in which case it is a word, not a code.
fn neighbours_shout(text: &str, ws: &[Word], i: usize) -> bool {
    let shouting = |w: &Word| {
        w.kind == WordKind::Letters
            && w.end - w.start >= 2
            && text[w.start..w.end].bytes().all(|b| b.is_ascii_uppercase())
    };
    let same_line = |a: usize, b: usize| !text[a..b].contains('\n');
    let prev = i.checked_sub(1).map(|p| &ws[p]);
    let next = ws.get(i + 1);
    prev.is_some_and(|p| shouting(p) && same_line(p.end, ws[i].start))
        || next.is_some_and(|n| shouting(n) && same_line(ws[i].end, n.start))
}

/// Classify a mixed letters+digits token, or reject it as a tech token.
fn alnum_shape(token: &str) -> Option<Shape> {
    let bytes = token.as_bytes();
    let digits = bytes.iter().filter(|b| b.is_ascii_digit()).count();
    let lower = bytes.iter().any(|b| b.is_ascii_lowercase());
    let upper = bytes.iter().any(|b| b.is_ascii_uppercase());
    // Count letter<->digit transitions: `sha256`, `COVID19`, `10min`, `mp3`
    // have exactly one; random codes usually interleave.
    let transitions = bytes
        .windows(2)
        .filter(|p| p[0].is_ascii_digit() != p[1].is_ascii_digit())
        .count();
    if lower {
        // Lower or mixed case: plausible only when it interleaves and is
        // not mostly a word.
        if transitions < 2 || digits < 2 {
            return None;
        }
        return Some(Shape::AlnumLower);
    }
    debug_assert!(upper);
    if transitions < 2 {
        // `AB1234`, `1234AB`, `ISO9001`: allowed (airline-style codes do
        // look like this) but they need a direct label, like lower case.
        return Some(Shape::AlnumLower);
    }
    Some(Shape::Alnum)
}

/// `G7K-2QX`, `AB12-CD34`, `A1B-2C3-D4E`: two or three hyphen-joined groups
/// of equal length (3-5), upper-case letters and digits, with at least one
/// letter and one digit overall. Returns the number of words consumed.
fn grouped_alnum(text: &str, ws: &[Word], i: usize) -> Option<(usize, Candidate)> {
    let bytes = text.as_bytes();
    let first = ws[i];
    let len = first.end - first.start;
    if !(3..=5).contains(&len) {
        return None;
    }
    let mut n = 1;
    while i + n < ws.len() && n < 4 {
        let (prev, next) = (ws[i + n - 1], ws[i + n]);
        if next.start - prev.end == 1 && bytes[prev.end] == b'-' && next.end - next.start == len {
            n += 1;
        } else {
            break;
        }
    }
    if !(2..=3).contains(&n) {
        return None;
    }
    let (start, end) = (first.start, ws[i + n - 1].end);
    let token = &text[start..end];
    let ok_chars = token
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-');
    let has_letter = token.bytes().any(|b| b.is_ascii_uppercase());
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    if !ok_chars || !has_letter || !has_digit {
        return None;
    }
    Some((
        n,
        Candidate {
            start,
            end,
            code: token.replace('-', ""),
            shape: Shape::GroupedAlnum,
            year_like: false,
            crowded: false,
        },
    ))
}

/// Turn a run of digit groups into zero or more candidates.
fn digit_run(lex: &Lexicon, text: &str, run: &[Word], joiners: &[u8], out: &mut Vec<Candidate>) {
    let (start, end) = (run[0].start, run[run.len() - 1].end);
    let lens: Vec<usize> = run.iter().map(|w| w.end - w.start).collect();

    let mut push = |s: usize, e: usize, shape: Shape, crowded: bool, grouped: bool| {
        if !boundaries_ok(lex, text, s, e, true) {
            return;
        }
        let code: String = text[s..e].chars().filter(char::is_ascii_digit).collect();
        let year_like = !grouped
            && code.len() == 4
            && code
                .parse::<u32>()
                .is_ok_and(|y| (1900..=2099).contains(&y));
        out.push(Candidate {
            start: s,
            end: e,
            code,
            shape,
            year_like,
            crowded,
        });
    };

    if run.len() == 1 {
        if (4..=10).contains(&lens[0]) {
            push(start, end, Shape::Digits(lens[0]), false, false);
        }
        return;
    }
    // Decimal points, thousands separators, dates, times, IP addresses,
    // versions: never a code.
    if joiners
        .iter()
        .any(|j| matches!(j, b'.' | b',' | b'/' | b':'))
    {
        return;
    }
    let uniform = joiners.iter().all(|j| *j == joiners[0]);
    let total: usize = lens.iter().sum();
    let grouped_shape = uniform
        && (matches!(
            lens.as_slice(),
            [3, 3] | [4, 4] | [3, 3, 3] | [2, 2, 2] | [2, 2, 2, 2]
        ) || (joiners[0] == b' '
            && (4..=8).contains(&run.len())
            && lens.iter().all(|l| *l == 1)));
    if grouped_shape {
        push(start, end, Shape::GroupedDigits(total), false, true);
        return;
    }
    if joiners.contains(&b'-') {
        // 555-0100, 555-123-4567, 2024-05-12, 112-1234567-1234567.
        return;
    }
    // Space-separated numbers that do not form a code together ("123456 10
    // minutes"): each long-enough group on its own; three or more groups in
    // a row look like a phone or card number.
    let crowded = run.len() >= 3;
    for w in run {
        let len = w.end - w.start;
        if (4..=10).contains(&len) {
            push(w.start, w.end, Shape::Digits(len), crowded, false);
        }
    }
}

/// Reject a candidate because of what is directly around it.
fn boundaries_ok(lex: &Lexicon, text: &str, start: usize, end: usize, numeric: bool) -> bool {
    // Only the immediate surroundings matter; bounding them keeps every
    // check O(1) per candidate.
    let before = lexicon::tail(&text[..start], 48);
    let after = lexicon::head(&text[end..], 32);
    let prev = before.chars().next_back();
    let prev2 = {
        let mut it = before.chars().rev();
        it.next();
        it.next()
    };
    let next = after.chars().next();
    let next2 = after.chars().nth(1);

    // Glued to something: #1234, $1234, +1234, user_1234, a/1234, x=1234.
    if let Some(p) = prev {
        if matches!(
            p,
            '#' | '$'
                | '€'
                | '£'
                | '¥'
                | '₹'
                | '₽'
                | '₩'
                | '+'
                | '_'
                | '/'
                | '='
                | '@'
                | '\\'
                | '~'
                | '^'
                | '&'
                | '№'
        ) {
            return false;
        }
        // ABC-1234, 12.1234, 10:1234 — except "G-123456" (Google).
        if matches!(p, '-' | '.' | ':' | ',') && prev2.is_some_and(|c| c.is_ascii_alphanumeric()) {
            let google_style = numeric && p == '-' && {
                let mut it = before.chars().rev();
                it.next();
                let letter = it.next();
                let before_letter = it.next();
                letter.is_some_and(|c| c.is_ascii_uppercase())
                    && !before_letter.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-')
            };
            // "code:1234" (no space after the colon) is fine.
            let label_colon = p == ':' && prev2.is_some_and(|c| c.is_ascii_alphabetic());
            if !google_style && !label_colon {
                return false;
            }
        }
    }
    if let Some(n) = next {
        if matches!(
            n,
            '%' | '$' | '€' | '£' | '¥' | '₹' | '₽' | '₩' | '@' | '_' | '/' | '=' | '°' | '+'
        ) {
            return false;
        }
        // 1234-abc, 1234.5, 1234:56, 1234,5
        if matches!(n, '-' | '.' | ':' | ',') && next2.is_some_and(|c| c.is_ascii_alphanumeric()) {
            return false;
        }
        // Ordinals and quantities glued by a non-ASCII letter are left alone
        // (CJK text has no spaces), but "1234×" is a quantity.
        if matches!(n, '×' | '*') && numeric && next2.is_some_and(|c| c.is_ascii_digit()) {
            return false;
        }
    }
    if numeric {
        if lex.unit_after.is_match(after) || lex.currency_before.is_match(before) {
            return false;
        }
        if lex.date_before.is_match(before) || lex.date_after.is_match(after) {
            return false;
        }
        // "CA 94105": a US state and ZIP code.
        if end - start == 5 && lex.state_before.is_match(before) {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Scoring
// ---------------------------------------------------------------------------

/// How a keyword relates to a candidate.
#[derive(Clone, Copy, Debug, Default)]
struct Proximity {
    /// A keyword shortly before or after.
    near: bool,
    /// The keyword labels the candidate directly ("code: 123456",
    /// "123456 is your code").
    direct: bool,
    /// The nearby keyword is a strong phrase.
    strong: bool,
    /// Bytes between keyword and candidate (smaller is better).
    distance: usize,
}

const NEAR_BEFORE: usize = 140;
const NEAR_AFTER: usize = 90;
/// Longest keyword match considered when windowing (longer matches are
/// simply not found by the window search; none of the patterns get close).
const MAX_KEYWORD_BYTES: usize = 160;

fn proximity(lex: &Lexicon, text: &str, kws: &[Keyword], cand: &Candidate) -> Proximity {
    let mut best = Proximity {
        distance: usize::MAX,
        ..Proximity::default()
    };
    let mut offer = |p: Proximity| {
        let better = (p.direct, p.strong, std::cmp::Reverse(p.distance))
            > (best.direct, best.strong, std::cmp::Reverse(best.distance));
        if !best.near || better {
            best = p;
        }
    };
    // Keywords are sorted by start and bounded in length, so only a small
    // window of them can be near this candidate.
    let window_start = cand.start.saturating_sub(NEAR_BEFORE + MAX_KEYWORD_BYTES);
    let first = kws.partition_point(|k| k.start < window_start);
    for kw in &kws[first..] {
        if kw.start > cand.end + NEAR_AFTER {
            break;
        }
        if kw.end <= cand.start {
            let gap = &text[kw.end..cand.start];
            let direct = gap.len() <= 64 && lex.direct_gap.is_match(gap);
            // Without a direct label the keyword and the number must at
            // least share a sentence.
            if !direct
                && (gap.len() > NEAR_BEFORE
                    || gap.matches('\n').count() > 2
                    || has_sentence_break(gap))
            {
                continue;
            }
            // Another number in between: the keyword labels that one.
            if has_long_number(gap) {
                continue;
            }
            offer(Proximity {
                near: true,
                direct,
                strong: kw.strong,
                distance: gap.len(),
            });
        } else if kw.start >= cand.end {
            let gap = &text[cand.end..kw.start];
            if gap.len() > NEAR_AFTER || gap.contains('\n') || has_sentence_break(gap) {
                continue;
            }
            offer(Proximity {
                near: true,
                direct: gap.len() <= 48 && lex.direct_gap_after.is_match(gap),
                strong: kw.strong,
                distance: gap.len(),
            });
        }
    }
    best
}

/// Whether a sentence ends inside `gap` ("… attacks. Join 48000 teams").
fn has_sentence_break(gap: &str) -> bool {
    let bytes = gap.as_bytes();
    bytes.iter().enumerate().any(|(i, b)| {
        matches!(b, b'.' | b'!' | b'?' | b';')
            && bytes.get(i + 1).is_none_or(|n| n.is_ascii_whitespace())
    }) || gap.contains('。')
}

/// Whether `gap` contains four or more digits in a row.
fn has_long_number(gap: &str) -> bool {
    let mut run = 0;
    for b in gap.bytes() {
        if b.is_ascii_digit() {
            run += 1;
            if run >= 4 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// The candidate is the only thing on its line (typical of HTML mail, where
/// the code sits in its own block).
fn on_own_line(text: &str, cand: &Candidate) -> bool {
    // A line with more than a little around the candidate is not "its own".
    let before = lexicon::tail(&text[..cand.start], 16);
    let after = lexicon::head(&text[cand.end..], 16);
    let line_start = match before.rfind('\n') {
        Some(p) => cand.start - before.len() + p + 1,
        None if before.len() == cand.start => 0,
        None => return false,
    };
    let line_end = match after.find('\n') {
        Some(p) => cand.end + p,
        None if cand.end + after.len() == text.len() => text.len(),
        None => return false,
    };
    let is_noise = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '*' | '_' | '>' | '|' | '`' | '"' | '\'' | '.' | ':' | '[' | ']' | '(' | ')' | '-'
            )
    };
    text[line_start..cand.start].chars().all(is_noise)
        && text[cand.end..line_end].chars().all(is_noise)
        // A whole text that is just the number is not "a line of its own".
        && (line_start > 0 || line_end < text.len())
}

#[allow(clippy::too_many_arguments)]
fn score_candidate(
    lex: &Lexicon,
    text: &str,
    kws: &[Keyword],
    cand: &Candidate,
    ev: &Evidence,
    in_subject: bool,
    sole_candidate: bool,
    sender_bonus: i32,
) -> Option<i32> {
    // Labelled as something else: "Order #", "Invoice no.", "Tracking
    // number", "card ending in", "call", "Ref:", "Meeting ID".
    if lex.labelled_otherwise(&text[..cand.start]) {
        return None;
    }
    let prox = proximity(lex, text, kws, cand);
    let own_line = !in_subject && on_own_line(text, cand);

    // A candidate must be tied to the code wording somehow.
    let qualified = prox.near
        || (own_line && ev.strong)
        || (sole_candidate && ev.strong_in_subject && lex.presented(&text[..cand.start]));
    if !qualified {
        return None;
    }

    // Shapes that are too word-like or too ordinary need a direct label or
    // their own line.
    let anchored = prox.direct || own_line;
    match cand.shape {
        Shape::AlnumLower | Shape::Letters if !prox.direct => return None,
        Shape::Alnum | Shape::GroupedAlnum if !anchored => return None,
        _ => {}
    }
    if cand.year_like && !prox.direct {
        return None;
    }
    // A bare "code" somewhere nearby is not enough: without one-time-code
    // wording the number must be labelled or stand alone.
    if !ev.strong && !anchored {
        return None;
    }
    // Long numbers are usually identifiers; grouped pairs are usually dates.
    if matches!(cand.shape, Shape::Digits(9..) | Shape::GroupedDigits(9..)) && !anchored {
        return None;
    }

    let mut score = match cand.shape {
        Shape::Digits(6) => 30,
        Shape::Digits(8) => 26,
        Shape::Digits(5) | Shape::Digits(7) => 24,
        Shape::Digits(4) => 18,
        Shape::Digits(_) => 12,
        Shape::GroupedDigits(6) => 30,
        Shape::GroupedDigits(8) => 24,
        Shape::GroupedDigits(_) => 14,
        Shape::Alnum | Shape::GroupedAlnum => 22,
        Shape::AlnumLower => 16,
        Shape::Letters => 16,
    };
    score += if ev.strong {
        25
    } else if ev.weak {
        10
    } else {
        0
    };
    if prox.near {
        score += 22;
        if prox.direct {
            score += 12;
        }
        if prox.strong {
            score += 4;
        }
        // Closer is better; mostly a tie-breaker.
        score += 6_i32.saturating_sub((prox.distance / 20) as i32).max(0);
    } else if sole_candidate && ev.strong_in_subject && !own_line {
        score += 18;
    }
    if own_line {
        score += 12;
    }
    if ev.urgency {
        score += 10;
    }
    if ev.strong_in_subject {
        score += 5;
    }
    score += sender_bonus;
    if cand.crowded {
        score -= 15;
    }
    if cand.year_like {
        score -= 10;
    }
    if ev.commerce {
        score -= 12;
    }
    Some(score)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect_body(subject: &str, body: &str) -> Option<(String, u8)> {
        detect_in_text(subject, body).map(|c| (c.code, c.confidence))
    }

    #[test]
    fn classic_six_digits() {
        let (code, confidence) = detect_body(
            "Your verification code",
            "Your verification code is 493817.",
        )
        .unwrap();
        assert_eq!(code, "493817");
        assert!(confidence >= 90, "{confidence}");
    }

    #[test]
    fn no_keyword_no_code() {
        assert_eq!(detect_body("Lunch", "See you at 123456 Main Street"), None);
        assert_eq!(detect_body("Numbers", "493817"), None);
    }

    #[test]
    fn grouped_forms_are_compacted_and_displayed_as_written() {
        let c = detect_in_text("Sign in", "Your login code: 123 456").unwrap();
        assert_eq!((c.code.as_str(), c.display.as_str()), ("123456", "123 456"));
        let c = detect_in_text("Sign in", "Your login code: 123-456").unwrap();
        assert_eq!((c.code.as_str(), c.display.as_str()), ("123456", "123-456"));
        let c = detect_in_text("Sign in", "Security code: G7K-2QX").unwrap();
        assert_eq!((c.code.as_str(), c.display.as_str()), ("G7K2QX", "G7K-2QX"));
    }

    #[test]
    fn normalisation_folds_width_and_spaces() {
        assert_eq!(normalize("１２３\u{a0}４５６，５", 100), "123 456，5");
        assert_eq!(normalize("12\u{200b}34", 100), "1234");
        assert_eq!(
            normalize("see https://x.test/verify/123456 or a@b.co now", 100).trim(),
            "see   or   now"
        );
        // Truncation never splits a character.
        assert_eq!(normalize("ééé", 3), "é");
    }

    #[test]
    fn redact_agrees_with_core_and_sees_through_typography() {
        use rumomail_core::otp::{REDACTED_CODE, redact_code};
        let code = OneTimeCode {
            code: "493817".into(),
            display: "493 817".into(),
            service: None,
            confidence: 90,
        };
        for text in [
            "Your code is 493817.",
            "Code: 493 817 (expires soon)",
            "493-817 is your code",
            "4 9 3 8 1 7",
            "twice 493817 and 493\u{a0}817",
            "no code here, call 555 0100",
            "order 14938170",
            "ref 4938 17x",
            "",
            "認証コードは493817です",
        ] {
            assert_eq!(redact(text, &code), redact_code(text, &code), "{text:?}");
        }
        assert_eq!(
            redact("認証コード：４９３８１７", &code),
            format!("認証コード：{REDACTED_CODE}")
        );
        assert_eq!(
            redact("49\u{200b}38\u{200b}17!", &code),
            format!("{REDACTED_CODE}!")
        );
        assert_eq!(redact("رمز ٤٩٣٨١٧", &code), format!("رمز {REDACTED_CODE}"));
        let alnum = OneTimeCode {
            code: "G7K2QX".into(),
            display: "G7K-2QX".into(),
            service: None,
            confidence: 90,
        };
        assert_eq!(
            redact("code g7k-2qx.", &alnum),
            format!("code {REDACTED_CODE}.")
        );
    }

    #[test]
    fn input_is_bounded() {
        let mut body = "x ".repeat(MAX_SCANNED_BYTES);
        body.push_str("Your verification code is 493817");
        assert_eq!(detect_body("Hello", &body), None);
    }

    #[test]
    fn words_split_on_non_ascii() {
        let ws = words("コードは493817です abc12");
        assert_eq!(ws.len(), 2);
        assert_eq!(ws[0].kind, WordKind::Digits);
        assert_eq!(ws[1].kind, WordKind::Mixed);
    }

    #[test]
    fn debug_output_of_a_detection_has_no_code() {
        let c = detect_in_text("Code", "Your verification code is 493817").unwrap();
        assert!(!format!("{c:?}").contains("493817"));
    }

    #[test]
    fn scanner_trait_object_works() {
        let scanner: Box<dyn OneTimeCodeScanner> = Box::new(Extractor::new());
        let input = OtpInput {
            from_name: Some("GitHub"),
            from_email: "noreply@github.com",
            subject: "[GitHub] Please verify your device",
            plain: Some(
                "Verification code: 482913\n\nIf you did not attempt to sign in, change your password.",
            ),
            html_text: None,
            snippet: "",
        };
        let c = scanner.detect(&input).unwrap();
        assert_eq!(c.code, "482913");
        assert_eq!(c.service.as_deref(), Some("GitHub"));
    }
}
