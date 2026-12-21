//! How streamed assistant text arrives on screen.
//!
//! Roder sends text in uneven bursts (a word, then forty, then a pause).
//! Drawn as it comes, the answer jerks forward. Instead a [`StreamReveal`]
//! keeps a cursor that glides towards the end of what has arrived, fast
//! when far behind and gently when close, so the text flows at an even,
//! reading-like pace. The last few characters behind the cursor fade in
//! (a soft ink-drying edge), and while the assistant is still working a
//! caret breathes at the end of the text. When the stream ends the cursor
//! runs past the end so the fade settles and the caret goes away.
//!
//! Under Reduce Motion everything is shown at once, with a steady caret.

use std::ops::Range;
use std::time::{Duration, Instant};

use gpui::{HighlightStyle, Hsla};

use crate::ui::components::motion::Prefs;

/// Characters over which fresh text fades in.
pub const FADE_CHARS: f32 = 26.;
/// Slowest reveal speed, in characters per second (a short tail still
/// flows rather than popping in).
const MIN_SPEED: f32 = 70.;
/// How quickly a backlog is drained: the cursor covers this share of the
/// remaining distance per second (on top of `MIN_SPEED`).
const CATCH_UP: f32 = 6.;
/// Longest step taken in one frame (a stalled frame doesn't jump).
const MAX_STEP: Duration = Duration::from_millis(50);
/// One breath of the caret.
const CARET_PERIOD: f32 = 1.15;
/// The caret glyph: a slim block that sits on the text's baseline.
pub const CARET: &str = "\u{258F}";

/// The reveal state of one stream (one answer, one summary).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamReveal {
    /// Characters revealed, fractional; may run past the end by up to
    /// [`FADE_CHARS`] so the last characters finish fading in.
    cursor: f32,
    last: Option<Instant>,
    /// When the caret started breathing (its phase).
    born: Option<Instant>,
}

impl Default for StreamReveal {
    fn default() -> Self {
        Self::new()
    }
}

/// What to draw this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RevealFrame {
    /// Characters of the source to show.
    pub chars: usize,
    /// How far the cursor is past the last shown character (0 while text
    /// is still arriving at the edge, up to [`FADE_CHARS`] once settled).
    pub settle: f32,
    /// The caret's opacity, if one is shown.
    pub caret: Option<f32>,
    /// Another frame is needed (the cursor or the caret is moving).
    pub animating: bool,
}

impl RevealFrame {
    /// Everything shown, nothing moving.
    pub fn still(chars: usize) -> Self {
        Self {
            chars,
            settle: FADE_CHARS,
            caret: None,
            animating: false,
        }
    }

    /// Opacity of the character `from_end` places before the end of the
    /// shown text (0 = the newest).
    pub fn alpha(&self, from_end: usize) -> f32 {
        ((self.settle + from_end as f32 + 1.) / FADE_CHARS).clamp(0., 1.)
    }
}

impl StreamReveal {
    pub const fn new() -> Self {
        Self {
            cursor: 0.,
            last: None,
            born: None,
        }
    }

    /// A reveal for text that is already complete (history, a reopened
    /// answer): shown at once, no fade.
    pub fn settled(total: usize) -> Self {
        Self {
            cursor: total as f32 + FADE_CHARS,
            last: None,
            born: None,
        }
    }

    /// Advance to `now` with `total` characters available. `running` is
    /// true while more text may still come.
    pub fn step(&mut self, total: usize, running: bool, now: Instant, prefs: Prefs) -> RevealFrame {
        let total_f = total as f32;
        if self.cursor > total_f + FADE_CHARS {
            // The text got shorter: a new stream in the same place.
            self.cursor = 0.;
        }
        let caret_phase = |born: Option<Instant>| -> f32 {
            let t = born.map_or(0., |born| now.saturating_duration_since(born).as_secs_f32());
            let wave = (t / CARET_PERIOD * std::f32::consts::TAU).cos();
            // 1 → 0.3 → 1: bright when it appears, then a slow breath.
            0.65 + 0.35 * wave
        };
        if prefs.reduce_motion {
            self.cursor = total_f + FADE_CHARS;
            self.last = Some(now);
            return RevealFrame {
                chars: total,
                settle: FADE_CHARS,
                caret: running.then_some(0.9),
                animating: false,
            };
        }
        if running && self.born.is_none() {
            self.born = Some(now);
        }
        if !running {
            self.born = None;
        }
        let dt = self
            .last
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
            .min(MAX_STEP)
            .as_secs_f32();
        self.last = Some(now);
        // While text is arriving the cursor waits a little past the edge
        // (the newest characters half in); once the stream is over it runs
        // on until everything has faded in.
        let goal = if running {
            total_f + FADE_CHARS * 0.35
        } else {
            total_f + FADE_CHARS
        };
        if self.cursor < goal {
            let remaining = goal - self.cursor;
            let speed = MIN_SPEED + remaining * CATCH_UP;
            self.cursor = (self.cursor + speed * dt).min(goal);
        }
        let chars = (self.cursor.floor().max(0.) as usize).min(total);
        let settle = (self.cursor - chars as f32).clamp(0., FADE_CHARS);
        let moving = self.cursor < goal;
        RevealFrame {
            chars,
            settle,
            caret: running.then(|| caret_phase(self.born)),
            animating: moving || running,
        }
    }
}

/// The first `chars` characters of `text`, cut on a character boundary.
pub fn prefix(text: &str, chars: usize) -> &str {
    match text.char_indices().nth(chars) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

/// Split `len` bytes of `text` into ranges, each with the highlight it
/// should get: `bold` ranges keep their weight, and characters near the end
/// fade per `frame` (counting `before_end` more characters that follow this
/// text in later lines). Ranges are sorted and never overlap.
pub fn styled_ranges(
    text: &str,
    bold: &[Range<usize>],
    bold_style: HighlightStyle,
    frame: Option<&RevealFrame>,
    before_end: usize,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let count = chars.len();
    let mut out: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let is_bold = |at: usize| bold.iter().any(|r| r.contains(&at));
    // The fading tail: characters whose alpha is below 1.
    let fade_start = match frame {
        Some(frame) => {
            let mut start = count;
            while start > 0 && frame.alpha(count - start + before_end) < 1. {
                start -= 1;
            }
            start
        }
        None => count,
    };
    let fade_start_byte = chars.get(fade_start).map_or(text.len(), |(at, _)| *at);
    // The steady part: bold ranges clipped to before the fade.
    for range in bold {
        let end = range.end.min(fade_start_byte);
        if range.start < end {
            out.push((range.start..end, bold_style));
        }
    }
    // The fade: one range per character.
    if let Some(frame) = frame {
        for (index, (at, ch)) in chars.iter().enumerate().skip(fade_start) {
            let from_end = count - 1 - index + before_end;
            let mut style = if is_bold(*at) {
                bold_style
            } else {
                HighlightStyle::default()
            };
            style.fade_out = Some(1. - frame.alpha(from_end));
            out.push((*at..*at + ch.len_utf8(), style));
        }
    }
    out.sort_by_key(|(range, _)| range.start);
    out
}

/// Per-character highlights for a shimmering status line ("Thinking…"): a
/// soft band of light travels across the text, then rests, then again.
pub fn shimmer(
    text: &str,
    now: Instant,
    epoch: Instant,
    base: Hsla,
    bright: Hsla,
) -> Vec<(Range<usize>, HighlightStyle)> {
    const PERIOD: f32 = 1.8;
    const BAND: f32 = 5.;
    let t = now.saturating_duration_since(epoch).as_secs_f32() / PERIOD;
    let count = text.chars().count() as f32;
    // The band starts before the first letter and ends after the last.
    let head = (t.fract() * (count + BAND * 3.)) - BAND;
    text.char_indices()
        .enumerate()
        .map(|(index, (at, ch))| {
            let distance = ((index as f32 - head) / BAND).abs();
            let light = (1. - distance).clamp(0., 1.);
            let light = light * light * (3. - 2. * light);
            let color = Hsla {
                h: base.h + (bright.h - base.h) * light,
                s: base.s + (bright.s - base.s) * light,
                l: base.l + (bright.l - base.l) * light,
                a: base.a + (bright.a - base.a) * light,
            };
            (
                at..at + ch.len_utf8(),
                HighlightStyle {
                    color: Some(color),
                    ..Default::default()
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn a_burst_flows_in_instead_of_popping() {
        let start = Instant::now();
        let mut reveal = StreamReveal::new();
        // 400 characters arrive at once.
        let first = reveal.step(400, true, start, Prefs::FULL);
        assert_eq!(first.chars, 0, "nothing jumps in on the first frame");
        let mut shown = Vec::new();
        for frame in 1..=40 {
            shown.push(
                reveal
                    .step(400, true, ms(start, frame * 16), Prefs::FULL)
                    .chars,
            );
        }
        assert!(shown.windows(2).all(|w| w[0] <= w[1]), "never goes back");
        assert!(shown[0] > 0 && shown[0] < 100, "gentle start: {}", shown[0]);
        // A backlog is drained in well under a second.
        assert_eq!(*shown.last().unwrap(), 400, "{shown:?}");
        // Steps are even-ish: no single frame shows more than a fifth.
        let biggest = shown.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(biggest < 80, "largest step {biggest}");
    }

    #[test]
    fn the_tail_fades_and_settles_when_the_stream_ends() {
        let start = Instant::now();
        let mut reveal = StreamReveal::new();
        let mut frame = reveal.step(50, true, start, Prefs::FULL);
        for step in 1..=60 {
            frame = reveal.step(50, true, ms(start, step * 16), Prefs::FULL);
        }
        assert_eq!(frame.chars, 50);
        assert!(frame.alpha(0) < 1., "the newest character is still fading");
        assert!(frame.caret.is_some() && frame.animating);
        // Done: the cursor runs on, the fade completes, the caret goes.
        for step in 61..=120 {
            frame = reveal.step(50, false, ms(start, step * 16), Prefs::FULL);
        }
        assert_eq!(frame.alpha(0), 1.);
        assert_eq!(frame.caret, None);
        assert!(!frame.animating, "settled text asks for no more frames");
    }

    #[test]
    fn reduce_motion_shows_everything_at_once() {
        let still = Prefs {
            reduce_motion: true,
            reduce_transparency: false,
        };
        let mut reveal = StreamReveal::new();
        let frame = reveal.step(300, true, Instant::now(), still);
        assert_eq!(frame.chars, 300);
        assert_eq!(frame.alpha(0), 1.);
        assert!(!frame.animating);
        assert_eq!(frame.caret, Some(0.9), "a steady caret while working");
    }

    #[test]
    fn settled_history_is_not_replayed_and_a_new_stream_restarts() {
        let now = Instant::now();
        let mut reveal = StreamReveal::settled(120);
        let frame = reveal.step(120, false, now, Prefs::FULL);
        assert_eq!(frame.chars, 120);
        assert!(!frame.animating);
        // A shorter text in the same slot starts from the beginning.
        let frame = reveal.step(10, true, ms(now, 16), Prefs::FULL);
        assert!(frame.chars < 10);
    }

    #[test]
    fn ranges_are_sorted_disjoint_and_keep_bold() {
        let frame = RevealFrame {
            chars: 0,
            settle: 0.,
            caret: None,
            animating: true,
        };
        let bold = HighlightStyle {
            font_weight: Some(gpui::FontWeight::SEMIBOLD),
            ..Default::default()
        };
        let text = "Zoë wants the budget by Friday, très bien";
        let ranges = styled_ranges(text, &[0..4, 34..39], bold, Some(&frame), 0);
        assert!(ranges.windows(2).all(|w| w[0].0.end <= w[1].0.start));
        assert!(
            ranges
                .iter()
                .all(|(r, _)| text.is_char_boundary(r.start) && text.is_char_boundary(r.end))
        );
        assert_eq!(ranges[0], (0..4, bold), "steady bold kept whole");
        let last = ranges.last().unwrap();
        assert!(last.1.fade_out.unwrap() > 0.9, "the newest letter is faint");
        // Without a reveal only the bold ranges remain.
        assert_eq!(
            styled_ranges(text, std::slice::from_ref(&(0..4)), bold, None, 0),
            vec![(0..4, bold)]
        );
        assert_eq!(prefix("Zoë!", 3), "Zoë");
        assert_eq!(prefix("Zoë!", 9), "Zoë!");
    }

    #[test]
    fn the_shimmer_band_moves() {
        let epoch = Instant::now();
        let base = gpui::hsla(0., 0., 0.5, 0.6);
        let bright = gpui::hsla(0., 0., 0.95, 1.);
        let lit = |now| {
            shimmer("Thinking…", now, epoch, base, bright)
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.1.color.unwrap().l.total_cmp(&b.1.1.color.unwrap().l))
                .map(|(index, _)| index)
                .unwrap()
        };
        assert!(lit(ms(epoch, 700)) > lit(ms(epoch, 350)));
    }
}
