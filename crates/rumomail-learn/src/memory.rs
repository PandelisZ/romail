//! What RumoMail has learned, as plain Markdown on disk (`<data>/memory/`),
//! with no hidden state:
//!
//! | File | What | Who writes it |
//! |---|---|---|
//! | `USER.md` | compact directives, one per subject, replaced in place, never contradictory | the deep pass (keyed lines), the Roder pass (whole file, validated), the user |
//! | `MEMORY.md` | durable facts, dated | the deep pass, the Roder pass (additions), the user |
//! | `YYYY-MM-DD.md` | the day's activity, summarised | every heartbeat (regenerated from the log) |
//! | `HEARTBEAT.md` | the user's checklist for the Roder pass | the user (Settings) |
//! | `HEARTBEAT-LOG.md` | a short diary of each nightly pass | the deep pass |
//!
//! A line RumoMail owns carries its subject in bold: `- **news@letter.io** —
//! …`. A new directive about the same subject replaces that line; lines
//! without a bold subject are the user's and are never touched.
//!
//! Promotion (the deep pass): a pattern becomes a directive and a fact when
//! it held over at least [`PROMOTE_SPAN_DAYS`] days and scores at least
//! [`PROMOTE_MIN_SCORE`] on [`promotion_score`].

use crate::patterns::{Candidate, Habit};
use chrono::{NaiveDate, NaiveDateTime};
use rumomail_core::learn::{ActivityKind, ActivityRecord, SuggestionKind};
use rumomail_core::time::Timestamp;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub const USER_MD: &str = "USER.md";
pub const MEMORY_MD: &str = "MEMORY.md";
pub const HEARTBEAT_MD: &str = "HEARTBEAT.md";
pub const HEARTBEAT_LOG_MD: &str = "HEARTBEAT-LOG.md";

/// USER.md is cut to this many characters (it goes into every prompt).
pub const USER_MD_MAX_CHARS: usize = 2_000;
/// … and this many lines.
pub const USER_MD_MAX_LINES: usize = 25;
/// MEMORY.md keeps at most this many of RumoMail's facts (oldest go first).
pub const MEMORY_MAX_FACTS: usize = 200;
/// RumoMail's facts not confirmed for this long are pruned.
pub const MEMORY_STALE_DAYS: i64 = 90;
/// The learned profile sent with a prompt: at most this many characters.
pub const PROFILE_BUDGET_CHARS: usize = 3_000;

/// A pattern must have held this long to be promoted.
pub const PROMOTE_SPAN_DAYS: i64 = 7;
/// … and score at least this.
pub const PROMOTE_MIN_SCORE: f64 = 0.6;
/// Weights of [`promotion_score`]: how often, how recently, how
/// consistently. They sum to 1.
pub const WEIGHT_FREQUENCY: f64 = 0.35;
pub const WEIGHT_RECENCY: f64 = 0.25;
pub const WEIGHT_CONSISTENCY: f64 = 0.40;
/// Evidence count at which frequency is full.
pub const FREQUENCY_FULL: f64 = 10.0;
/// Recency halves roughly every ten days (e-folding time).
pub const RECENCY_DAYS: f64 = 14.0;

const USER_HEADER: &str = "# What RumoMail knows about how you handle mail\n\n\
_Directives RumoMail follows when it orders, summarises and suggests. RumoMail \
keeps the lines with a **bold subject** up to date (one per subject); edit \
or delete any line, and add your own._\n\n";
const MEMORY_HEADER: &str = "# RumoMail's memory\n\n\
_Durable facts RumoMail noticed from what you do. Edit or delete freely._\n\n";
const CHECKLIST_DEFAULT: &str = "# Heartbeat checklist\n\n\
_What RumoMail's heartbeat should look out for when it checks in. RumoMail only \
proposes; it never acts on mail during a heartbeat._\n\n\
- Tell me when someone I usually reply to quickly is waiting on me.\n\
- Suggest unsubscribing from newsletters I never open.\n\
- Notice when I keep filing one sender's mail the same way.\n";
const LOG_HEADER: &str = "# Heartbeat log\n\n\
_A short diary of each nightly pass: what RumoMail looked at, what it learned \
and what it let go._\n";

/// The memory folder and its files.
#[derive(Clone, Debug)]
pub struct Memory {
    pub dir: PathBuf,
}

impl Memory {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Create the folder and the standing files that are missing.
    pub fn ensure(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        for (name, text) in [
            (USER_MD, USER_HEADER),
            (MEMORY_MD, MEMORY_HEADER),
            (HEARTBEAT_MD, CHECKLIST_DEFAULT),
            (HEARTBEAT_LOG_MD, LOG_HEADER),
        ] {
            let path = self.path(name);
            if !path.exists() {
                write_atomic(&path, text)?;
            }
        }
        Ok(())
    }

    pub fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    pub fn write(&self, name: &str, text: &str) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        write_atomic(&self.path(name), text)
    }

    /// USER.md and MEMORY.md for a prompt, within [`PROFILE_BUDGET_CHARS`]
    /// (directives first; the newest facts fill what is left). `None` when
    /// nothing has been learned yet.
    pub fn profile(&self) -> Option<String> {
        profile_text(
            &self.read(USER_MD),
            &self.read(MEMORY_MD),
            PROFILE_BUDGET_CHARS,
        )
    }

    pub fn daily_note_name(day: NaiveDate) -> String {
        format!("{}.md", day.format("%Y-%m-%d"))
    }
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// Bullet lines only (headers and the italic preamble left out).
fn bullets(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim_end)
        .filter(|l| l.trim_start().starts_with("- "))
}

pub fn profile_text(user_md: &str, memory_md: &str, budget: usize) -> Option<String> {
    let mut out = String::new();
    let directives: Vec<&str> = bullets(user_md).collect();
    if !directives.is_empty() {
        out.push_str("Directives:\n");
        for line in directives {
            if out.len() + line.len() + 1 > budget {
                break;
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    let facts: Vec<&str> = bullets(memory_md).collect();
    if !facts.is_empty() && out.len() + 20 < budget {
        out.push_str("Facts:\n");
        // Newest last in the file; keep the newest that fit.
        let mut kept = Vec::new();
        let mut used = out.len();
        for line in facts.iter().rev() {
            if used + line.len() + 1 > budget {
                break;
            }
            used += line.len() + 1;
            kept.push(*line);
        }
        for line in kept.iter().rev() {
            out.push_str(line);
            out.push('\n');
        }
    }
    (!out.trim().is_empty()).then_some(out)
}

/// The subject of a line RumoMail owns: `- **subject** — text`.
pub fn line_key(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix("- ")?;
    let rest = rest.strip_prefix("**")?;
    let end = rest.find("**")?;
    Some(&rest[..end])
}

/// Replace RumoMail's directives in USER.md: one line per key (replacing the
/// line with the same key in place), keys in `retire` removed, the user's
/// own lines kept. Capped to [`USER_MD_MAX_LINES`] bullet lines.
pub fn upsert_directives(text: &str, directives: &[(String, String)], retire: &[String]) -> String {
    let mut pending: BTreeMap<&str, &str> = directives
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let body = if text.trim().is_empty() {
        USER_HEADER.to_owned()
    } else {
        text.to_owned()
    };
    let mut out = String::new();
    for line in body.lines() {
        match line_key(line) {
            Some(key) if retire.iter().any(|r| r == key) => {}
            Some(key) => match pending.remove(key) {
                Some(text) => {
                    let _ = writeln!(out, "- **{key}** — {text}");
                }
                None => {
                    out.push_str(line);
                    out.push('\n');
                }
            },
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    for (key, text) in pending {
        let _ = writeln!(out, "- **{key}** — {text}");
    }
    cap_user_md(&out)
}

/// Add one of the user's own preferences to USER.md ("Tell RumoMail"): a
/// bullet without a bold subject, so the deep pass never retires or
/// rewrites it, placed before every other bullet so the caps never drop
/// it. Not added twice.
pub fn add_preference(text: &str, line: &str) -> String {
    let line = format!("- {}", line.trim().trim_start_matches("- "));
    let body = if text.trim().is_empty() {
        USER_HEADER.to_owned()
    } else {
        text.to_owned()
    };
    if body.lines().any(|l| l.trim_end() == line) {
        return cap_user_md(&body);
    }
    let mut out = String::new();
    let mut placed = false;
    for l in body.lines() {
        if !placed && l.trim_start().starts_with("- ") {
            out.push_str(&line);
            out.push('\n');
            placed = true;
        }
        out.push_str(l);
        out.push('\n');
    }
    if !placed {
        if !out.ends_with("\n\n") && !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&line);
        out.push('\n');
    }
    cap_user_md(&out)
}

/// Take a preference [`add_preference`] wrote back out (Undo).
pub fn remove_preference(text: &str, line: &str) -> String {
    let line = format!("- {}", line.trim().trim_start_matches("- "));
    let mut out = String::new();
    for l in text.lines() {
        if l.trim_end() != line {
            out.push_str(l);
            out.push('\n');
        }
    }
    out
}

/// Keep USER.md within its caps (the last bullet lines go first).
pub fn cap_user_md(text: &str) -> String {
    let mut out = String::new();
    let mut bullets = 0;
    for line in text.lines() {
        let bullet = line.trim_start().starts_with("- ");
        if bullet {
            bullets += 1;
            if bullets > USER_MD_MAX_LINES {
                continue;
            }
        }
        if out.chars().count() + line.chars().count() + 1 > USER_MD_MAX_CHARS {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Add RumoMail's facts to MEMORY.md (a fact with the same key replaces the
/// old one, which re-dates it), drop RumoMail's facts older than
/// [`MEMORY_STALE_DAYS`] unless re-confirmed, keep the newest
/// [`MEMORY_MAX_FACTS`]. Returns the text and how many were pruned.
pub fn update_memory(text: &str, today: NaiveDate, facts: &[(String, String)]) -> (String, usize) {
    let body = if text.trim().is_empty() {
        MEMORY_HEADER.to_owned()
    } else {
        text.to_owned()
    };
    let mut lines: Vec<String> = Vec::new();
    let mut pruned = 0;
    for line in body.lines() {
        if let Some((date, key)) = fact_parts(line) {
            if facts.iter().any(|(k, _)| k == key) {
                continue; // replaced below
            }
            if (today - date).num_days() > MEMORY_STALE_DAYS {
                pruned += 1;
                continue;
            }
        }
        lines.push(line.to_owned());
    }
    for (key, text) in facts {
        lines.push(format!("- {} **{key}** — {text}", today.format("%Y-%m-%d")));
    }
    // Cap RumoMail's facts, oldest first.
    let rumomail: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| fact_parts(l).is_some())
        .map(|(i, _)| i)
        .collect();
    if rumomail.len() > MEMORY_MAX_FACTS {
        let drop: Vec<usize> = rumomail[..rumomail.len() - MEMORY_MAX_FACTS].to_vec();
        pruned += drop.len();
        lines = lines
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !drop.contains(i))
            .map(|(_, l)| l)
            .collect();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    (out, pruned)
}

/// Append free-form facts (the Roder pass): dated, without a key, never
/// duplicated.
pub fn append_facts(text: &str, today: NaiveDate, facts: &[String]) -> String {
    let mut out = if text.trim().is_empty() {
        MEMORY_HEADER.to_owned()
    } else {
        text.to_owned()
    };
    if !out.ends_with('\n') {
        out.push('\n');
    }
    for fact in facts {
        if out.contains(fact.as_str()) {
            continue;
        }
        let _ = writeln!(out, "- {} {fact}", today.format("%Y-%m-%d"));
    }
    out
}

/// `- 2026-12-20 **key** — text` → (date, key).
fn fact_parts(line: &str) -> Option<(NaiveDate, &str)> {
    let rest = line.trim_start().strip_prefix("- ")?;
    let (date, rest) = rest.split_once(' ')?;
    let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let rest = rest.strip_prefix("**")?;
    let end = rest.find("**")?;
    Some((date, &rest[..end]))
}

/// How strongly a pattern deserves a place in durable memory: frequency
/// (evidence count, full at [`FREQUENCY_FULL`]), recency (`exp(-age /
/// RECENCY_DAYS)`, age = days since the last evidence) and consistency
/// (0..=1), weighted by [`WEIGHT_FREQUENCY`], [`WEIGHT_RECENCY`] and
/// [`WEIGHT_CONSISTENCY`].
pub fn promotion_score(evidence: u32, last_age_days: f64, consistency: f64) -> f64 {
    let frequency = (f64::from(evidence) / FREQUENCY_FULL).min(1.0);
    let recency = (-last_age_days.max(0.0) / RECENCY_DAYS).exp();
    WEIGHT_FREQUENCY * frequency
        + WEIGHT_RECENCY * recency
        + WEIGHT_CONSISTENCY * consistency.clamp(0.0, 1.0)
}

/// What a candidate becomes in USER.md and MEMORY.md.
pub fn directive_for(c: &Candidate) -> (String, String) {
    let text = match c.kind {
        SuggestionKind::Unsubscribe | SuggestionKind::AutoArchive => {
            "low priority: the user does not open this mail; put it last.".to_owned()
        }
        SuggestionKind::SkipInbox => {
            "low priority: archived within seconds; never needs the user's attention.".to_owned()
        }
        SuggestionKind::MarkRead => "low priority: read by the user only in passing.".to_owned(),
        SuggestionKind::AutoLabel => format!(
            "filed under {}.",
            c.label_name.as_deref().unwrap_or("its label")
        ),
        SuggestionKind::Vip => {
            "important: the user reads closely and replies; put it first.".to_owned()
        }
        SuggestionKind::StopRule => {
            "the user keeps undoing what its rule does; leave it in view.".to_owned()
        }
    };
    (c.target.clone(), text)
}

/// A promotable pattern.
#[derive(Clone, Debug, PartialEq)]
pub struct Promotion {
    pub key: String,
    pub directive: String,
    pub fact: String,
    pub score: f64,
}

/// The deep pass's promotions: patterns that held over
/// [`PROMOTE_SPAN_DAYS`] and score at least [`PROMOTE_MIN_SCORE`].
pub fn promotions(candidates: &[Candidate], habits: &[Habit], now: Timestamp) -> Vec<Promotion> {
    let day_ms = 24.0 * 3600.0 * 1000.0;
    let span_ok = |first: Timestamp, last: Timestamp| {
        (last.0 - first.0) as f64 / day_ms >= PROMOTE_SPAN_DAYS as f64
    };
    let mut out = Vec::new();
    for c in candidates {
        if !span_ok(c.first_seen, c.last_seen) {
            continue;
        }
        let age = (now.0 - c.last_seen.0) as f64 / day_ms;
        let score = promotion_score(c.evidence, age, c.confidence);
        if score < PROMOTE_MIN_SCORE {
            continue;
        }
        let (key, directive) = directive_for(c);
        out.push(Promotion {
            key,
            directive,
            fact: c.reason.clone(),
            score,
        });
    }
    for h in habits {
        if !span_ok(h.first_seen, h.last_seen) {
            continue;
        }
        let age = (now.0 - h.last_seen.0) as f64 / day_ms;
        let score = promotion_score(h.count as u32, age, 1.0);
        if score < PROMOTE_MIN_SCORE {
            continue;
        }
        out.push(Promotion {
            key: h.key.clone(),
            directive: h.text.clone(),
            fact: h.text.clone(),
            score,
        });
    }
    out
}

fn human_ms(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 60 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// The day's note, regenerated from that day's rows (any order).
pub fn daily_note(
    day: NaiveDate,
    rows: &[ActivityRecord],
    labels: &dyn Fn(&str) -> String,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# {} — what you did in RumoMail\n",
        day.format("%A %-d %B %Y")
    );
    out.push_str(
        "_Written by RumoMail's heartbeat from the local activity log. Plain Markdown; edit or delete freely._\n\n",
    );
    if rows.is_empty() {
        out.push_str("Nothing recorded.\n");
        return out;
    }
    let mut by_kind: BTreeMap<ActivityKind, usize> = BTreeMap::new();
    for r in rows {
        *by_kind.entry(r.kind).or_default() += 1;
    }
    out.push_str("## Summary\n\n");
    let parts: Vec<String> = by_kind
        .iter()
        .map(|(k, n)| format!("{} {n}", k.label().to_lowercase()))
        .collect();
    let _ = writeln!(out, "- {} events: {}.", rows.len(), parts.join(", "));
    let manual = rows.iter().filter(|r| r.source.is_manual()).count();
    let automated = rows
        .iter()
        .filter(|r| r.source == rumomail_core::learn::ActivitySource::Automation)
        .count();
    let agents = rows
        .iter()
        .filter(|r| {
            matches!(
                r.source,
                rumomail_core::learn::ActivitySource::Canvas
                    | rumomail_core::learn::ActivitySource::Mcp
            )
        })
        .count();
    let _ = writeln!(
        out,
        "- By you: {manual}; by learned rules: {automated}; by agents: {agents}.\n"
    );

    // Read closely.
    let mut long: Vec<&ActivityRecord> = rows
        .iter()
        .filter(|r| r.dwell_ms().is_some_and(|ms| ms >= 30_000))
        .collect();
    long.sort_by_key(|r| std::cmp::Reverse(r.dwell_ms()));
    if !long.is_empty() {
        out.push_str("## Read closely\n\n");
        for r in long.iter().take(10) {
            let _ = writeln!(
                out,
                "- \"{}\" from {} ({})",
                r.subject.replace('\n', " "),
                r.sender.as_deref().unwrap_or("unknown"),
                human_ms(r.dwell_ms().unwrap_or(0))
            );
        }
        out.push('\n');
    }

    // Ignored.
    let mut ignored: BTreeMap<&str, usize> = BTreeMap::new();
    for r in rows.iter().filter(|r| r.kind == ActivityKind::Ignored) {
        *ignored
            .entry(r.sender.as_deref().unwrap_or("unknown"))
            .or_default() += 1;
    }
    if !ignored.is_empty() {
        out.push_str("## Ignored\n\n");
        let mut list: Vec<_> = ignored.into_iter().collect();
        list.sort_by_key(|(s, n)| (std::cmp::Reverse(*n), *s));
        for (sender, n) in list.iter().take(15) {
            let _ = writeln!(out, "- {sender}: {n}");
        }
        out.push('\n');
    }

    // Labels applied.
    let mut applied: BTreeMap<(String, &str), usize> = BTreeMap::new();
    for r in rows.iter().filter(|r| r.kind == ActivityKind::Labeled) {
        let label = labels(r.value.as_deref().unwrap_or(""));
        *applied
            .entry((label, r.sender.as_deref().unwrap_or("unknown")))
            .or_default() += 1;
    }
    if !applied.is_empty() {
        out.push_str("## Labels applied\n\n");
        for ((label, sender), n) in applied.iter().take(20) {
            let _ = writeln!(out, "- {label} ← {sender} ({n})");
        }
        out.push('\n');
    }

    // Per sender.
    #[derive(Default)]
    struct Count {
        seen: usize,
        archived: usize,
        trashed: usize,
        labeled: usize,
        replied: usize,
    }
    let mut senders: BTreeMap<&str, Count> = BTreeMap::new();
    for r in rows {
        let Some(sender) = r.sender.as_deref() else {
            continue;
        };
        let c = senders.entry(sender).or_default();
        match r.kind {
            ActivityKind::Seen | ActivityKind::Opened => c.seen += 1,
            ActivityKind::Archived => c.archived += 1,
            ActivityKind::Trashed | ActivityKind::Deleted => c.trashed += 1,
            ActivityKind::Labeled => c.labeled += 1,
            ActivityKind::Replied | ActivityKind::Forwarded => c.replied += 1,
            _ => {}
        }
    }
    if !senders.is_empty() {
        out.push_str("## Senders\n\n| Sender | Seen | Archived | Trashed | Labelled | Replied |\n|---|---|---|---|---|---|\n");
        let mut list: Vec<_> = senders.into_iter().collect();
        list.sort_by_key(|(s, c)| {
            (
                std::cmp::Reverse(c.seen + c.archived + c.trashed + c.labeled + c.replied),
                *s,
            )
        });
        for (sender, c) in list.iter().take(25) {
            let _ = writeln!(
                out,
                "| {sender} | {} | {} | {} | {} | {} |",
                c.seen, c.archived, c.trashed, c.labeled, c.replied
            );
        }
        out.push('\n');
    }
    let searches = rows
        .iter()
        .filter(|r| r.kind == ActivityKind::Searched)
        .count();
    if searches > 0 {
        let _ = writeln!(out, "_{searches} searches._");
    }
    out
}

/// One diary entry for HEARTBEAT-LOG.md.
pub fn diary_entry(at: NaiveDateTime, lines: &[String]) -> String {
    let mut out = format!("\n## {} — nightly\n\n", at.format("%Y-%m-%d %H:%M"));
    for line in lines {
        let _ = writeln!(out, "- {line}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{DAY_MS, now};
    use rumomail_core::ids::AccountId;

    #[test]
    fn the_users_preferences_lead_survive_the_caps_and_come_out_on_undo() {
        let full: String = (0..USER_MD_MAX_LINES)
            .map(|i| format!("- **s{i}@x.com** — low priority.\n"))
            .collect();
        let text = format!("{USER_HEADER}{full}");
        let line = "w@waymo.com: don't suggest archiving it; the user said “keep them”.";
        let out = add_preference(&text, line);
        let first = out.lines().find(|l| l.starts_with("- ")).unwrap();
        assert_eq!(first, format!("- {line}"));
        assert!(out.lines().filter(|l| l.starts_with("- ")).count() <= USER_MD_MAX_LINES);
        assert_eq!(add_preference(&out, line), out, "not added twice");
        // Unkeyed: the deep pass never retires it.
        assert_eq!(line_key(first), None);
        let back = remove_preference(&out, line);
        assert!(!back.contains("waymo"));
        assert!(back.contains("**s0@x.com**"));
        // An empty file gets the header first.
        let fresh = add_preference("", line);
        assert!(fresh.starts_with("# ") && fresh.ends_with(&format!("- {line}\n")));
    }

    #[test]
    fn directives_are_replaced_in_place_and_user_lines_kept() {
        let text = format!(
            "{USER_HEADER}- **news@l.io** — low priority.\n- I like short summaries.\n- **sam@x.com** — important.\n"
        );
        let out = upsert_directives(
            &text,
            &[
                ("sam@x.com".into(), "important: put first.".into()),
                ("bills@acme.com".into(), "filed under Bills.".into()),
            ],
            &["news@l.io".into()],
        );
        assert!(!out.contains("news@l.io"));
        assert!(out.contains("- I like short summaries."));
        assert_eq!(
            out.matches("**sam@x.com**").count(),
            1,
            "replaced, not added"
        );
        assert!(out.contains("- **sam@x.com** — important: put first."));
        let sam = out.find("sam@x.com").unwrap();
        let short = out.find("short summaries").unwrap();
        assert!(short < sam, "replaced in place");
        assert!(
            out.trim_end()
                .ends_with("- **bills@acme.com** — filed under Bills.")
        );
        // Caps.
        let many: Vec<(String, String)> = (0..40).map(|i| (format!("k{i}"), "x".into())).collect();
        let capped = upsert_directives("", &many, &[]);
        assert_eq!(
            capped.lines().filter(|l| l.starts_with("- ")).count(),
            USER_MD_MAX_LINES
        );
        assert!(capped.chars().count() <= USER_MD_MAX_CHARS);
    }

    #[test]
    fn memory_facts_are_dated_replaced_and_pruned_when_stale() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
        let text = format!(
            "{MEMORY_HEADER}- 2026-08-01 **old@x.com** — stale.\n- 2026-12-01 **sam@x.com** — replies.\n- I keep receipts.\n"
        );
        let (out, pruned) = update_memory(
            &text,
            today,
            &[("sam@x.com".into(), "replies fast.".into())],
        );
        assert_eq!(pruned, 1);
        assert!(!out.contains("old@x.com"));
        assert!(out.contains("- I keep receipts."));
        assert!(out.contains("- 2026-12-20 **sam@x.com** — replies fast."));
        assert_eq!(out.matches("sam@x.com").count(), 1);
        let more = append_facts(&out, today, &["Gets invoices on the 1st.".into()]);
        assert!(more.contains("- 2026-12-20 Gets invoices on the 1st."));
        assert_eq!(
            append_facts(&more, today, &["Gets invoices on the 1st.".into()]),
            more
        );
    }

    #[test]
    fn promotion_needs_a_week_of_evidence_and_a_good_score() {
        // Weights sum to one.
        assert!((WEIGHT_FREQUENCY + WEIGHT_RECENCY + WEIGHT_CONSISTENCY - 1.0).abs() < 1e-9);
        assert!((promotion_score(10, 0.0, 1.0) - 1.0).abs() < 1e-9);
        assert!(promotion_score(2, 30.0, 0.5) < PROMOTE_MIN_SCORE);
        let c = |first_days: i64, evidence: u32| Candidate {
            kind: SuggestionKind::AutoLabel,
            account: AccountId(1),
            target: "bills@acme.com".into(),
            label: None,
            label_name: Some("Bills".into()),
            reason: "You labelled 8 of 8".into(),
            confidence: 1.0,
            evidence,
            sure: true,
            example: None,
            first_seen: Timestamp(now().0 - first_days * DAY_MS),
            last_seen: Timestamp(now().0 - DAY_MS),
        };
        assert!(
            promotions(&[c(5, 8)], &[], now()).is_empty(),
            "under a week"
        );
        let p = promotions(&[c(9, 8)], &[], now());
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].directive, "filed under Bills.");
    }

    #[test]
    fn the_profile_fits_its_budget_directives_first() {
        let user = format!("{USER_HEADER}- **a** — one.\n- **b** — two.\n");
        let memory = format!(
            "{MEMORY_HEADER}- 2026-12-01 **c** — old fact.\n- 2026-12-19 **d** — new fact.\n"
        );
        let p = profile_text(&user, &memory, 3000).unwrap();
        assert!(p.starts_with("Directives:\n- **a** — one."));
        assert!(p.contains("new fact"));
        let tight = profile_text(&user, &memory, 70).unwrap();
        assert!(tight.contains("one.") && !tight.contains("old fact"));
        assert_eq!(profile_text(USER_HEADER, MEMORY_HEADER, 3000), None);
    }

    #[test]
    fn files_are_created_once_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let memory = Memory::new(dir.path().join("memory"));
        memory.ensure().unwrap();
        assert!(memory.read(HEARTBEAT_MD).contains("Heartbeat checklist"));
        memory.write(HEARTBEAT_MD, "- my own list\n").unwrap();
        memory.ensure().unwrap();
        assert_eq!(memory.read(HEARTBEAT_MD), "- my own list\n");
        assert_eq!(memory.profile(), None);
        assert_eq!(
            Memory::daily_note_name(NaiveDate::from_ymd_opt(2026, 12, 3).unwrap()),
            "2026-12-03.md"
        );
    }
}
