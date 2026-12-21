//! Deterministic pattern detectors over the activity log. No AI: explicit
//! thresholds, explicit confidence, negative cases tested.
//!
//! Evidence is grouped per account and sender (a domain-wide label rule
//! when several senders of one domain get the same label). Only the user's
//! own hand counts (`ActivitySource::is_manual`): what an agent or a
//! learned rule did is never evidence of a habit.
//!
//! | Detector | Fires when (last [`WINDOW_DAYS`] days) | Suggests |
//! |---|---|---|
//! | ignored | ≥ [`IGNORE_MIN`] ignored threads, none opened, glanced at for [`GLANCE_MS`] or more, or replied to | Unsubscribe (has `List-Unsubscribe`), else Auto-archive |
//! | labels | one label applied by hand to ≥ [`LABEL_MIN`] threads of a sender, ≥ [`LABEL_CONSISTENCY`] of the sender's filed threads | Auto-label (applied by itself at ≥ [`AUTO_LABEL_MIN`] with no contradiction) |
//! | quick archive | ≥ [`QUICK_ARCHIVE_MIN`] threads archived unread after a glance under [`GLANCE_MS`], ≥ [`QUICK_ARCHIVE_SHARE`] of the sender's threads, no engagement | Skip the Inbox |
//! | engaged | ≥ [`VIP_MIN`] threads replied to, read for ≥ [`LONG_READ_MS`] or opened within [`FAST_OPEN_MS`] of arriving, with ≥ 1 reply or ≥ [`VIP_MIN`] long reads; never ignored or trashed | VIP |
//! | snooze habit | ≥ [`HABIT_MIN`] snoozes to the same local time, ≥ [`HABIT_SHARE`] of all snoozes | a note in memory (no action) |

use chrono::Timelike;
use rumomail_core::ids::{AccountId, LabelId, MessageId, ThreadId, ThreadKey};
use rumomail_core::learn::{ActivityKind, ActivityRecord, SuggestionKind};
use rumomail_core::time::Timestamp;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Duration;

/// How far back the detectors look.
pub const WINDOW_DAYS: u64 = 30;
/// Ignored threads before Unsubscribe / Auto-archive is suggested.
pub const IGNORE_MIN: usize = 5;
/// Threads labelled by hand before Auto-label is suggested.
pub const LABEL_MIN: usize = 4;
/// Share of a sender's filed threads that must carry the label.
pub const LABEL_CONSISTENCY: f64 = 0.9;
/// Consistent manual labellings (and no contradiction) before RumoMail
/// applies the rule by itself.
pub const AUTO_LABEL_MIN: usize = 6;
/// A look shorter than this is a glance, not reading.
pub const GLANCE_MS: u64 = 3_000;
/// Quick archives before Skip the Inbox is suggested.
pub const QUICK_ARCHIVE_MIN: usize = 5;
/// Share of the sender's threads that must be quick archives.
pub const QUICK_ARCHIVE_SHARE: f64 = 0.9;
/// Engaged threads before VIP is suggested.
pub const VIP_MIN: usize = 3;
/// Reading this long counts as reading closely.
pub const LONG_READ_MS: u64 = 30_000;
/// Opened this soon after arriving counts as opened fast.
pub const FAST_OPEN_MS: i64 = 60 * 60 * 1000;
/// Snoozes to the same time before it is noted as a habit.
pub const HABIT_MIN: usize = 3;
/// Share of all snoozes that must go to that time.
pub const HABIT_SHARE: f64 = 0.6;

/// Domains shared by unrelated people: never a domain-wide rule.
/// Local parts of machine senders: never suggested as VIP, however
/// closely the user reads them (receipts, alerts, tracking).
const MACHINE_LOCAL_PARTS: &[&str] = &[
    "no-reply",
    "noreply",
    "do-not-reply",
    "donotreply",
    "notifications",
    "notification",
    "notify",
    "alerts",
    "alert",
    "receipts",
    "receipt",
    "billing",
    "invoices",
    "orders",
    "tracking",
    "updates",
    "news",
    "newsletter",
    "digest",
    "mailer-daemon",
    "postmaster",
    "bounce",
    "automated",
    "system",
];

/// Whether an address looks like a machine rather than a person.
pub fn is_machine_sender(address: &str) -> bool {
    let local = address.split('@').next().unwrap_or("").to_ascii_lowercase();
    MACHINE_LOCAL_PARTS.iter().any(|m| {
        local == *m
            || local.starts_with(&format!("{m}+"))
            || local.starts_with(&format!("{m}-"))
            || local.starts_with(&format!("{m}."))
    })
}

const SHARED_DOMAINS: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "yahoo.com",
    "icloud.com",
    "me.com",
    "mac.com",
    "aol.com",
    "proton.me",
    "protonmail.com",
    "gmx.com",
    "gmx.de",
    "fastmail.com",
    "hey.com",
];

/// What a detector found.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub kind: SuggestionKind,
    pub account: AccountId,
    /// Sender address, or a domain.
    pub target: String,
    pub label: Option<LabelId>,
    pub label_name: Option<String>,
    pub reason: String,
    pub confidence: f64,
    pub evidence: u32,
    /// Enough to apply by itself (only `AutoLabel` ever is).
    pub sure: bool,
    pub example: Option<(ThreadKey, MessageId)>,
    /// First and last evidence (promotion to memory needs a span).
    pub first_seen: Timestamp,
    pub last_seen: Timestamp,
}

/// A habit worth remembering (not an action).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Habit {
    /// `snooze:08:00`.
    pub key: String,
    pub text: String,
    pub count: usize,
    pub first_seen: Timestamp,
    pub last_seen: Timestamp,
}

/// What the detectors need besides the log.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub now: Timestamp,
    /// Seconds east of UTC (snooze times are compared in local time).
    pub utc_offset_secs: i32,
    /// User label names per account (system labels are never suggested).
    pub labels: HashMap<(AccountId, LabelId), String>,
    /// The user's own addresses (never a target).
    pub own: HashSet<String>,
    /// Addresses already VIP.
    pub vips: HashSet<String>,
}

#[derive(Default)]
struct ThreadStat {
    seen_ms: u64,
    opened: bool,
    opened_fast: bool,
    replied: bool,
    engaged: bool,
    ignored: bool,
    trashed: bool,
    quick_archived: bool,
    filed: bool,
    added: BTreeSet<LabelId>,
    removed: BTreeSet<LabelId>,
    newsletter_message: Option<MessageId>,
}

#[derive(Default)]
struct SenderStat {
    threads: BTreeMap<ThreadId, ThreadStat>,
    newsletter: bool,
    first: Option<Timestamp>,
    last: Option<Timestamp>,
    /// Per label: when it was applied by hand (for the span).
    label_times: BTreeMap<LabelId, (Timestamp, Timestamp)>,
}

fn widen(span: &mut Option<Timestamp>, ts: Timestamp, earliest: bool) {
    *span = Some(match *span {
        Some(old) if earliest => old.min(ts),
        Some(old) => old.max(ts),
        None => ts,
    });
}

fn is_user_label(ctx: &Context, account: AccountId, label: &LabelId) -> Option<String> {
    let id = label.as_str();
    if id.starts_with("shared:") {
        return None;
    }
    let name = ctx.labels.get(&(account, label.clone()))?;
    (!name.starts_with("Romail/")).then(|| name.clone())
}

/// Run every detector over `rows` (any order; rows outside the window are
/// ignored).
pub fn detect(rows: &[ActivityRecord], ctx: &Context) -> (Vec<Candidate>, Vec<Habit>) {
    let since = ctx.now.minus(Duration::from_secs(WINDOW_DAYS * 24 * 3600));
    let mut senders: BTreeMap<(AccountId, String), SenderStat> = BTreeMap::new();
    // Quick archives need the glance length first: two passes.
    let mut glance: HashMap<(AccountId, ThreadId), u64> = HashMap::new();
    for r in rows.iter().filter(|r| r.ts >= since) {
        if let (Some(a), Some(t), Some(ms)) = (r.account, &r.thread, r.dwell_ms()) {
            let g = glance.entry((a, t.clone())).or_default();
            *g = (*g).max(ms);
        }
    }
    let mut snoozes: Vec<(String, Timestamp)> = Vec::new();
    for r in rows.iter().filter(|r| r.ts >= since) {
        if r.kind == ActivityKind::Snoozed && r.source.is_manual() {
            if let Some(wake) = r.value.as_deref().and_then(|v| v.parse::<i64>().ok()) {
                let local = crate::schedule::at_offset(Timestamp(wake), ctx.utc_offset_secs);
                snoozes.push((format!("{:02}:{:02}", local.hour(), local.minute()), r.ts));
            }
            continue;
        }
        let (Some(account), Some(thread), Some(sender)) = (r.account, &r.thread, &r.sender) else {
            continue;
        };
        if ctx.own.contains(sender) {
            continue;
        }
        let s = senders.entry((account, sender.clone())).or_default();
        s.newsletter |= r.newsletter;
        let t = s.threads.entry(thread.clone()).or_default();
        if r.newsletter
            && let Some(m) = &r.message
        {
            t.newsletter_message = Some(m.clone());
        }
        let manual = r.source.is_manual();
        if manual || r.kind == ActivityKind::Ignored {
            widen(&mut s.first, r.ts, true);
            widen(&mut s.last, r.ts, false);
        }
        match r.kind {
            ActivityKind::Ignored => t.ignored = true,
            ActivityKind::Seen => {
                let ms = r.dwell_ms().unwrap_or(0);
                t.seen_ms = t.seen_ms.max(ms);
                if let Some(arrived) = r.msg_date
                    && r.ts.0 - arrived.0 <= FAST_OPEN_MS
                    && ms >= GLANCE_MS
                {
                    t.opened_fast = true;
                }
            }
            ActivityKind::Opened => {
                t.opened = true;
                if let Some(arrived) = r.msg_date
                    && r.ts.0 - arrived.0 <= FAST_OPEN_MS
                {
                    t.opened_fast = true;
                }
            }
            ActivityKind::Replied | ActivityKind::Forwarded => {
                t.replied = true;
                t.engaged = true;
            }
            kind if kind.is_engagement() => t.engaged = true,
            _ => {}
        }
        if !manual {
            continue;
        }
        match r.kind {
            ActivityKind::Trashed | ActivityKind::Deleted | ActivityKind::Spam => {
                t.trashed = true;
                t.filed = true;
            }
            ActivityKind::Archived => {
                t.filed = true;
                let looked = glance.get(&(account, thread.clone())).copied().unwrap_or(0);
                if r.was_unread() && looked < GLANCE_MS {
                    t.quick_archived = true;
                }
            }
            ActivityKind::Moved => t.filed = true,
            ActivityKind::Labeled => {
                t.filed = true;
                if let Some(label) = r.value.as_deref().map(LabelId::new) {
                    t.removed.remove(&label);
                    t.added.insert(label.clone());
                    let span = s.label_times.entry(label).or_insert((r.ts, r.ts));
                    span.0 = span.0.min(r.ts);
                    span.1 = span.1.max(r.ts);
                }
            }
            ActivityKind::Unlabeled => {
                if let Some(label) = r.value.as_deref().map(LabelId::new) {
                    t.added.remove(&label);
                    t.removed.insert(label);
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    for ((account, sender), s) in &senders {
        let first = s.first.unwrap_or(ctx.now);
        let last = s.last.unwrap_or(ctx.now);
        let total = s.threads.len();
        let ignored = s.threads.values().filter(|t| t.ignored).count();
        let looked_at = s
            .threads
            .values()
            .filter(|t| t.opened || t.replied || t.seen_ms >= GLANCE_MS)
            .count();
        let engaged_any = s.threads.values().any(|t| t.engaged);
        let example = s.threads.iter().rev().find_map(|(thread, t)| {
            t.newsletter_message
                .clone()
                .map(|m| (ThreadKey::new(*account, thread.clone()), m))
        });

        // 1. Ignored: unsubscribe or auto-archive.
        let mut has_ignore = false;
        if ignored >= IGNORE_MIN && looked_at == 0 && !engaged_any {
            has_ignore = true;
            let share = ignored as f64 / total.max(1) as f64;
            let kind = if s.newsletter && example.is_some() {
                SuggestionKind::Unsubscribe
            } else {
                SuggestionKind::AutoArchive
            };
            out.push(Candidate {
                kind,
                account: *account,
                target: sender.clone(),
                label: None,
                label_name: None,
                reason: format!(
                    "You ignored {ignored} of {total} emails from {sender} in the last month"
                ),
                confidence: share * ramp(ignored, IGNORE_MIN),
                evidence: ignored as u32,
                sure: false,
                example: if kind == SuggestionKind::Unsubscribe {
                    example.clone()
                } else {
                    None
                },
                first_seen: first,
                last_seen: last,
            });
        }

        // 2. Quick archive: skip the Inbox.
        let quick = s.threads.values().filter(|t| t.quick_archived).count();
        if !has_ignore
            && quick >= QUICK_ARCHIVE_MIN
            && quick as f64 / total.max(1) as f64 >= QUICK_ARCHIVE_SHARE
            && !engaged_any
        {
            out.push(Candidate {
                kind: SuggestionKind::SkipInbox,
                account: *account,
                target: sender.clone(),
                label: None,
                label_name: None,
                reason: format!(
                    "You archived {quick} of {total} emails from {sender} within seconds, without reading them"
                ),
                confidence: quick as f64 / total.max(1) as f64 * ramp(quick, QUICK_ARCHIVE_MIN),
                evidence: quick as u32,
                sure: false,
                example: None,
                first_seen: first,
                last_seen: last,
            });
        }

        // 3. Engaged: VIP.
        let replies = s.threads.values().filter(|t| t.replied).count();
        let long_reads = s
            .threads
            .values()
            .filter(|t| t.seen_ms >= LONG_READ_MS)
            .count();
        let engaged = s
            .threads
            .values()
            .filter(|t| t.replied || t.seen_ms >= LONG_READ_MS || t.opened_fast)
            .count();
        let dismissed = s.threads.values().any(|t| t.ignored || t.trashed);
        if engaged >= VIP_MIN
            && (replies >= 1 || long_reads >= VIP_MIN)
            && !dismissed
            && !s.newsletter
            && !is_machine_sender(sender)
            && !ctx.vips.contains(sender)
        {
            let reason = if replies >= long_reads {
                format!("You replied to {replies} of {total} emails from {sender} this month")
            } else {
                format!("You read mail from {sender} closely ({long_reads} times this month)")
            };
            out.push(Candidate {
                kind: SuggestionKind::Vip,
                account: *account,
                target: sender.clone(),
                label: None,
                label_name: None,
                reason,
                confidence: engaged as f64 / total.max(1) as f64 * ramp(engaged, VIP_MIN),
                evidence: engaged as u32,
                sure: false,
                example: None,
                first_seen: first,
                last_seen: last,
            });
        }
    }

    out.extend(label_candidates(&senders, ctx));
    (out, habits(&snoozes))
}

/// 0.5 at the threshold, 1.0 at twice the threshold.
fn ramp(n: usize, min: usize) -> f64 {
    (0.5 + 0.5 * (n.saturating_sub(min) as f64 / min.max(1) as f64)).min(1.0)
}

/// Account, domain, label.
type DomainLabel = (AccountId, String, LabelId);

struct LabelEvidence {
    labeled: usize,
    filed: usize,
    contradictions: usize,
    first: Timestamp,
    last: Timestamp,
}

fn label_evidence(s: &SenderStat, label: &LabelId) -> LabelEvidence {
    let labeled = s
        .threads
        .values()
        .filter(|t| t.added.contains(label))
        .count();
    let filed = s.threads.values().filter(|t| t.filed).count();
    let removed = s
        .threads
        .values()
        .filter(|t| t.removed.contains(label))
        .count();
    let unlabeled_filings = s
        .threads
        .values()
        .filter(|t| t.filed && !t.added.contains(label) && !t.removed.contains(label))
        .count();
    let (first, last) = s
        .label_times
        .get(label)
        .copied()
        .unwrap_or((Timestamp(0), Timestamp(0)));
    LabelEvidence {
        labeled,
        filed,
        contradictions: removed + unlabeled_filings,
        first,
        last,
    }
}

fn label_candidates(
    senders: &BTreeMap<(AccountId, String), SenderStat>,
    ctx: &Context,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    // Per sender first.
    let mut by_domain: BTreeMap<DomainLabel, Vec<LabelEvidence>> = BTreeMap::new();
    for ((account, sender), s) in senders {
        let labels: BTreeSet<&LabelId> = s.threads.values().flat_map(|t| t.added.iter()).collect();
        for label in labels {
            let Some(name) = is_user_label(ctx, *account, label) else {
                continue;
            };
            let ev = label_evidence(s, label);
            if let Some(domain) = sender.rsplit_once('@').map(|(_, d)| d.to_owned()) {
                by_domain
                    .entry((*account, domain, label.clone()))
                    .or_default()
                    .push(label_evidence(s, label));
            }
            if let Some(c) = label_candidate(*account, sender, sender, label, &name, &ev) {
                out.push(c);
            }
        }
    }
    // A domain where several senders get the same label: one rule for
    // the domain replaces the per-sender ones.
    for ((account, domain, label), members) in by_domain {
        if members.len() < 2 || SHARED_DOMAINS.contains(&domain.as_str()) {
            continue;
        }
        let name = is_user_label(ctx, account, &label).unwrap_or_default();
        let total = LabelEvidence {
            labeled: members.iter().map(|e| e.labeled).sum(),
            filed: members.iter().map(|e| e.filed).sum(),
            contradictions: members.iter().map(|e| e.contradictions).sum(),
            first: members.iter().map(|e| e.first).min().unwrap_or_default(),
            last: members.iter().map(|e| e.last).max().unwrap_or_default(),
        };
        if let Some(c) = label_candidate(
            account,
            &domain,
            &format!("anyone at {domain}"),
            &label,
            &name,
            &total,
        ) {
            out.retain(|o| {
                !(o.kind == SuggestionKind::AutoLabel
                    && o.account == account
                    && o.label.as_ref() == Some(&label)
                    && o.target.ends_with(&format!("@{domain}")))
            });
            out.push(c);
        }
    }
    out
}

fn label_candidate(
    account: AccountId,
    target: &str,
    who: &str,
    label: &LabelId,
    name: &str,
    ev: &LabelEvidence,
) -> Option<Candidate> {
    if ev.labeled < LABEL_MIN || ev.filed == 0 {
        return None;
    }
    let consistency = ev.labeled as f64 / (ev.labeled + ev.contradictions).max(1) as f64;
    if consistency < LABEL_CONSISTENCY {
        return None;
    }
    Some(Candidate {
        kind: SuggestionKind::AutoLabel,
        account,
        target: target.to_owned(),
        label: Some(label.clone()),
        label_name: Some(name.to_owned()),
        reason: format!(
            "You labelled {} of {} emails from {who} as {name}",
            ev.labeled,
            ev.labeled + ev.contradictions
        ),
        confidence: consistency * ramp(ev.labeled, LABEL_MIN),
        evidence: ev.labeled as u32,
        sure: ev.labeled >= AUTO_LABEL_MIN && ev.contradictions == 0,
        example: None,
        first_seen: ev.first,
        last_seen: ev.last,
    })
}

fn habits(snoozes: &[(String, Timestamp)]) -> Vec<Habit> {
    let mut by_time: BTreeMap<&str, (usize, Timestamp, Timestamp)> = BTreeMap::new();
    for (time, ts) in snoozes {
        let e = by_time.entry(time).or_insert((0, *ts, *ts));
        e.0 += 1;
        e.1 = e.1.min(*ts);
        e.2 = e.2.max(*ts);
    }
    by_time
        .into_iter()
        .filter(|(_, (n, ..))| {
            *n >= HABIT_MIN && *n as f64 / snoozes.len().max(1) as f64 >= HABIT_SHARE
        })
        .map(|(time, (count, first, last))| Habit {
            key: format!("snooze:{time}"),
            text: format!(
                "Usually snoozes mail to {time} ({count} of {} snoozes).",
                snoozes.len()
            ),
            count,
            first_seen: first,
            last_seen: last,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{DAY_MS, now};
    use rumomail_core::learn::ActivitySource;

    const A: AccountId = AccountId(1);

    fn row(
        day: i64,
        thread: &str,
        sender: &str,
        kind: ActivityKind,
        source: ActivitySource,
    ) -> ActivityRecord {
        let mut r = ActivityRecord::new(Timestamp(now().0 - day * DAY_MS), kind, source);
        r.account = Some(A);
        r.thread = Some(ThreadId::new(thread));
        r.message = Some(MessageId::new(format!("m-{thread}")));
        r.sender = Some(sender.into());
        r.domain = sender.rsplit_once('@').map(|(_, d)| d.into());
        r.labels = vec![LabelId::new("INBOX"), LabelId::new("UNREAD")];
        r.msg_date = Some(Timestamp(r.ts.0 - 60_000));
        r
    }

    fn ctx() -> Context {
        let mut labels = HashMap::new();
        labels.insert((A, LabelId::new("Label_bills")), "Bills".to_owned());
        labels.insert((A, LabelId::new("Label_team")), "Team".to_owned());
        labels.insert((A, LabelId::new("Label_snz")), "Romail/Snoozed".to_owned());
        Context {
            now: now(),
            utc_offset_secs: 0,
            labels,
            own: ["me@example.com".to_owned()].into(),
            vips: HashSet::new(),
        }
    }

    fn ignored(n: usize, sender: &str, newsletter: bool) -> Vec<ActivityRecord> {
        (0..n)
            .map(|i| {
                let mut r = row(
                    i as i64 + 1,
                    &format!("{sender}-{i}"),
                    sender,
                    ActivityKind::Ignored,
                    ActivitySource::Derived,
                );
                r.newsletter = newsletter;
                r
            })
            .collect()
    }

    fn kinds(c: &[Candidate]) -> Vec<(SuggestionKind, String)> {
        c.iter().map(|c| (c.kind, c.target.clone())).collect()
    }

    #[test]
    fn ignored_newsletters_suggest_unsubscribe_and_others_auto_archive() {
        let mut rows = ignored(14, "news@letter.io", true);
        rows.extend(ignored(5, "promo@shop.com", false));
        rows.extend(ignored(4, "few@x.com", true));
        let (c, _) = detect(&rows, &ctx());
        assert_eq!(
            kinds(&c),
            vec![
                (SuggestionKind::Unsubscribe, "news@letter.io".into()),
                (SuggestionKind::AutoArchive, "promo@shop.com".into()),
            ]
        );
        assert_eq!(
            c[0].reason,
            "You ignored 14 of 14 emails from news@letter.io in the last month"
        );
        assert!(c[0].example.is_some());
        assert!(c[0].confidence > 0.99);
        assert!(c[1].confidence >= 0.5 && c[1].confidence < 0.6);
    }

    #[test]
    fn one_open_or_old_evidence_blocks_the_ignore_suggestion() {
        let mut rows = ignored(6, "news@letter.io", true);
        let mut seen = row(
            2,
            "news-open",
            "news@letter.io",
            ActivityKind::Seen,
            ActivitySource::Mouse,
        );
        seen.value = Some("9000".into());
        rows.push(seen);
        let (c, _) = detect(&rows, &ctx());
        assert!(c.is_empty(), "read once: not ignored");

        // Older than the window: not counted.
        let mut rows = ignored(6, "news@letter.io", true);
        for r in &mut rows[..2] {
            r.ts = Timestamp(now().0 - 40 * DAY_MS);
        }
        assert!(detect(&rows, &ctx()).0.is_empty());
    }

    fn labelled(n: usize, sender: &str, label: &str, day0: i64) -> Vec<ActivityRecord> {
        (0..n)
            .map(|i| {
                let mut r = row(
                    day0 + i as i64,
                    &format!("{sender}-L{i}"),
                    sender,
                    ActivityKind::Labeled,
                    ActivitySource::Keyboard,
                );
                r.value = Some(label.into());
                r
            })
            .collect()
    }

    #[test]
    fn consistent_manual_labelling_suggests_auto_label_and_is_sure_at_six() {
        let rows = labelled(4, "bills@acme.com", "Label_bills", 1);
        let (c, _) = detect(&rows, &ctx());
        assert_eq!(
            kinds(&c),
            vec![(SuggestionKind::AutoLabel, "bills@acme.com".into())]
        );
        assert!(!c[0].sure, "4 is enough to suggest, not to automate");
        assert_eq!(
            c[0].reason,
            "You labelled 4 of 4 emails from bills@acme.com as Bills"
        );

        let (c, _) = detect(&labelled(6, "bills@acme.com", "Label_bills", 1), &ctx());
        assert!(c[0].sure);

        // A contradiction (the label removed again) stops automation and,
        // below 90 %, the suggestion.
        let mut rows = labelled(10, "bills@acme.com", "Label_bills", 1);
        let mut undo = row(
            1,
            "bills@acme.com-L0",
            "bills@acme.com",
            ActivityKind::Unlabeled,
            ActivitySource::Keyboard,
        );
        undo.value = Some("Label_bills".into());
        undo.ts = Timestamp(undo.ts.0 + 1000);
        rows.push(undo);
        let (c, _) = detect(&rows, &ctx());
        assert_eq!(c.len(), 1);
        assert!(!c[0].sure);
        let mut rows = labelled(4, "bills@acme.com", "Label_bills", 1);
        rows.push(row(
            9,
            "bills@acme.com-x",
            "bills@acme.com",
            ActivityKind::Archived,
            ActivitySource::Keyboard,
        ));
        assert!(detect(&rows, &ctx()).0.is_empty(), "4 of 5 is under 90 %");
    }

    #[test]
    fn automation_agents_system_and_reserved_labels_are_not_evidence() {
        let mut rows = labelled(8, "bills@acme.com", "Label_bills", 1);
        for r in &mut rows {
            r.source = ActivitySource::Automation;
        }
        rows.extend(labelled(8, "x@acme.com", "IMPORTANT", 1));
        rows.extend(labelled(8, "y@acme.com", "Label_snz", 1));
        let mut canvas = labelled(8, "z@acme.com", "Label_team", 1);
        for r in &mut canvas {
            r.source = ActivitySource::Canvas;
        }
        rows.extend(canvas);
        assert!(detect(&rows, &ctx()).0.is_empty());
    }

    #[test]
    fn several_senders_of_one_domain_become_a_domain_rule_but_not_on_gmail() {
        let mut rows = labelled(3, "alice@team.io", "Label_team", 1);
        rows.extend(labelled(3, "bob@team.io", "Label_team", 5));
        let (c, _) = detect(&rows, &ctx());
        assert_eq!(
            kinds(&c),
            vec![(SuggestionKind::AutoLabel, "team.io".into())]
        );
        assert!(c[0].sure);
        assert!(c[0].reason.contains("anyone at team.io"));
        let mut rows = labelled(3, "alice@gmail.com", "Label_team", 1);
        rows.extend(labelled(3, "bob@gmail.com", "Label_team", 5));
        assert!(detect(&rows, &ctx()).0.is_empty());
    }

    #[test]
    fn quick_archives_suggest_skipping_the_inbox() {
        let mut rows = Vec::new();
        for i in 0..5 {
            let thread = format!("q{i}");
            let mut glance = row(
                i + 1,
                &thread,
                "alerts@ci.dev",
                ActivityKind::Seen,
                ActivitySource::Mouse,
            );
            glance.value = Some("800".into());
            rows.push(glance);
            rows.push(row(
                i + 1,
                &thread,
                "alerts@ci.dev",
                ActivityKind::Archived,
                ActivitySource::Keyboard,
            ));
        }
        let (c, _) = detect(&rows, &ctx());
        assert_eq!(
            kinds(&c),
            vec![(SuggestionKind::SkipInbox, "alerts@ci.dev".into())]
        );
        // A read one among them: no.
        let mut more = rows.clone();
        let mut read = row(
            1,
            "q9",
            "alerts@ci.dev",
            ActivityKind::Opened,
            ActivitySource::Mouse,
        );
        read.labels.clear();
        more.push(read);
        assert!(detect(&more, &ctx()).0.is_empty());
    }

    #[test]
    fn replies_and_close_reading_suggest_vip_unless_already_vip_or_dismissed() {
        let mut rows = Vec::new();
        for i in 0..3 {
            rows.push(row(
                i + 1,
                &format!("v{i}"),
                "sam@client.com",
                ActivityKind::Replied,
                ActivitySource::Keyboard,
            ));
        }
        let (c, _) = detect(&rows, &ctx());
        assert_eq!(
            kinds(&c),
            vec![(SuggestionKind::Vip, "sam@client.com".into())]
        );
        assert_eq!(
            c[0].reason,
            "You replied to 3 of 3 emails from sam@client.com this month"
        );
        let mut vip = ctx();
        vip.vips.insert("sam@client.com".into());
        assert!(detect(&rows, &vip).0.is_empty());
        let mut trashed = rows.clone();
        trashed.push(row(
            1,
            "v9",
            "sam@client.com",
            ActivityKind::Trashed,
            ActivitySource::Keyboard,
        ));
        assert!(detect(&trashed, &ctx()).0.is_empty());
        // Two replies are not enough.
        assert!(detect(&rows[..2], &ctx()).0.is_empty());
    }

    #[test]
    fn machine_senders_are_never_vip_however_closely_read() {
        let mut rows = Vec::new();
        for i in 0..4 {
            let mut read = row(
                i + 1,
                &format!("r{i}"),
                "receipts@shop.example",
                ActivityKind::Seen,
                ActivitySource::Keyboard,
            );
            read.value = Some((LONG_READ_MS * 2).to_string());
            rows.push(read);
        }
        assert!(detect(&rows, &ctx()).0.is_empty());
        assert!(is_machine_sender("no-reply@x.example"));
        assert!(is_machine_sender("Notifications+abc@x.example"));
        assert!(!is_machine_sender("sam@client.com"));
        assert!(!is_machine_sender("newsom@client.com"));
        // A person read that closely is suggested.
        for r in &mut rows {
            r.sender = Some("sam@client.com".into());
        }
        assert_eq!(
            kinds(&detect(&rows, &ctx()).0),
            vec![(SuggestionKind::Vip, "sam@client.com".into())]
        );
    }

    #[test]
    fn repeated_snoozes_to_one_time_are_a_habit() {
        let wake = |h: i64| Timestamp(now().0 + DAY_MS - 12 * 3600 * 1000 + h * 3600 * 1000);
        let mut rows = Vec::new();
        for i in 0..4 {
            let mut r = row(
                i + 1,
                &format!("s{i}"),
                "x@y.com",
                ActivityKind::Snoozed,
                ActivitySource::Keyboard,
            );
            r.value = Some(wake(8).0.to_string());
            rows.push(r);
        }
        let mut other = row(
            1,
            "s9",
            "x@y.com",
            ActivityKind::Snoozed,
            ActivitySource::Keyboard,
        );
        other.value = Some(wake(18).0.to_string());
        rows.push(other);
        let (_, habits) = detect(&rows, &ctx());
        assert_eq!(habits.len(), 1);
        assert_eq!(habits[0].key, "snooze:08:00");
        assert_eq!(habits[0].count, 4);
        assert!(detect(&rows[..2], &ctx()).1.is_empty());
    }
}
