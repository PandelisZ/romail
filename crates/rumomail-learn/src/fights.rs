//! Rules that fight the user: a learned rule whose work the user keeps
//! reversing by hand (moves its mail back to the Inbox, takes its label
//! off, marks it unread) [`FIGHT_MIN`] times in [`FIGHT_DAYS`] days. The
//! heartbeat then asks "Stop archiving mail from X?" (a
//! `SuggestionKind::StopRule` suggestion) and pauses the rule until the
//! user answers. Read from the activity log alone: what a rule did is
//! recorded with source `Automation`; the reversal is a manual row on the
//! same conversation, later.

use rumomail_core::ids::ThreadKey;
use rumomail_core::learn::{ActivityKind, ActivityRecord, LearnedRule, Suggestion};
use rumomail_core::model::system_labels;
use rumomail_core::time::Timestamp;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// How far back reversals count.
pub const FIGHT_DAYS: u64 = 14;
/// Reversed conversations before RumoMail asks.
pub const FIGHT_MIN: usize = 3;

/// What the user undid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Reversal {
    /// Moved back to the Inbox what the rule took out of it.
    BackToInbox,
    /// Took off the label the rule put on.
    Unlabeled,
    /// Marked unread what the rule marked read.
    MarkedUnread,
}

/// A rule the user keeps reversing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fight {
    pub rule: i64,
    pub reversal: Reversal,
    /// Conversations reversed.
    pub count: usize,
}

impl Fight {
    /// "You moved 3 back to the Inbox in the last two weeks".
    pub fn reason(&self) -> String {
        let n = self.count;
        match self.reversal {
            Reversal::BackToInbox => {
                format!("You moved {n} back to the Inbox in the last two weeks")
            }
            Reversal::Unlabeled => {
                format!("You took the label off {n} in the last two weeks")
            }
            Reversal::MarkedUnread => {
                format!("You marked {n} unread again in the last two weeks")
            }
        }
    }
}

/// What the rule did to a row's conversation, if this row is its work.
fn did(rule: &LearnedRule, row: &ActivityRecord) -> Option<Reversal> {
    let removes = |id: &str| {
        rule.action
            .remove_label_ids
            .iter()
            .any(|l| l.as_str() == id)
    };
    match row.kind {
        ActivityKind::Archived if removes(system_labels::INBOX) => Some(Reversal::BackToInbox),
        ActivityKind::MarkedRead if removes(system_labels::UNREAD) => Some(Reversal::MarkedUnread),
        ActivityKind::Labeled
            if row
                .value
                .as_deref()
                .is_some_and(|v| rule.action.add_label_ids.iter().any(|l| l.as_str() == v)) =>
        {
            Some(Reversal::Unlabeled)
        }
        _ => None,
    }
}

/// Whether a manual row undoes `what` (for a label: that label).
fn undoes(rule: &LearnedRule, what: Reversal, row: &ActivityRecord) -> bool {
    match (what, row.kind) {
        (Reversal::BackToInbox, ActivityKind::Restored) => row.value.as_deref() == Some("inbox"),
        (Reversal::MarkedUnread, ActivityKind::MarkedUnread) => true,
        (Reversal::Unlabeled, ActivityKind::Unlabeled) => row
            .value
            .as_deref()
            .is_some_and(|v| rule.action.add_label_ids.iter().any(|l| l.as_str() == v)),
        _ => false,
    }
}

/// The rules among `rules` the user keeps reversing, judged on `rows`
/// (any order; the last [`FIGHT_DAYS`] days are used).
pub fn detect(rules: &[LearnedRule], rows: &[ActivityRecord], now: Timestamp) -> Vec<Fight> {
    let since = now.minus(Duration::from_secs(FIGHT_DAYS * 24 * 3600));
    let mut recent: Vec<&ActivityRecord> = rows.iter().filter(|r| r.ts >= since).collect();
    recent.sort_by_key(|r| (r.ts, r.id));
    let mut out = Vec::new();
    for rule in rules {
        // When the rule last did each thing to each conversation.
        let mut work: HashMap<(ThreadKey, Reversal), Timestamp> = HashMap::new();
        let mut reversed: HashMap<Reversal, HashSet<ThreadKey>> = HashMap::new();
        for row in &recent {
            let Some(key) = row.thread_key() else {
                continue;
            };
            if key.account_id != rule.account || row.ts < rule.created_at {
                continue;
            }
            if row.source == rumomail_core::learn::ActivitySource::Automation {
                let ours = row
                    .sender
                    .as_deref()
                    .is_some_and(|s| rule.matcher.matches(s))
                    && (rule.conditions.subject_any.is_empty()
                        || rule.conditions.matches(&row.subject, &[]));
                if let Some(what) = did(rule, row).filter(|_| ours) {
                    work.insert((key, what), row.ts);
                }
                continue;
            }
            if !row.source.is_manual() {
                continue;
            }
            for what in [
                Reversal::BackToInbox,
                Reversal::Unlabeled,
                Reversal::MarkedUnread,
            ] {
                if undoes(rule, what, row)
                    && work
                        .get(&(key.clone(), what))
                        .is_some_and(|at| *at <= row.ts)
                {
                    reversed.entry(what).or_default().insert(key.clone());
                }
            }
        }
        if let Some((reversal, threads)) = reversed
            .into_iter()
            .filter(|(_, t)| t.len() >= FIGHT_MIN)
            .max_by_key(|(what, t)| (t.len(), std::cmp::Reverse(*what)))
        {
            out.push(Fight {
                rule: rule.id,
                reversal,
                count: threads.len(),
            });
        }
    }
    out
}

/// The id of the "stop this rule?" suggestion for `rule`.
pub fn suggestion_id(rule: &LearnedRule) -> String {
    format!(
        "{}:rule{}",
        Suggestion::key(
            rumomail_core::learn::SuggestionKind::StopRule,
            Some(rule.account),
            rule.matcher.target(),
            None
        ),
        rule.id
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{DAY_MS, now};
    use rumomail_core::filters::FilterAction;
    use rumomail_core::ids::{AccountId, LabelId, ThreadId};
    use rumomail_core::learn::{ActivitySource, RuleConditions, RuleMatch, RuleOrigin};

    fn archive_rule() -> LearnedRule {
        LearnedRule {
            id: 7,
            account: AccountId(1),
            matcher: RuleMatch::Sender("news@shop.com".into()),
            conditions: RuleConditions::default(),
            action: FilterAction {
                remove_label_ids: vec![LabelId::new("INBOX"), LabelId::new("UNREAD")],
                ..Default::default()
            },
            origin: RuleOrigin::Accepted,
            suggestion: None,
            created_at: Timestamp(now().0 - 20 * DAY_MS),
        }
    }

    fn row(
        days_ago: i64,
        thread: &str,
        kind: ActivityKind,
        value: Option<&str>,
        source: ActivitySource,
    ) -> ActivityRecord {
        let mut r = ActivityRecord::new(Timestamp(now().0 - days_ago * DAY_MS), kind, source);
        r.account = Some(AccountId(1));
        r.thread = Some(ThreadId::new(thread));
        r.sender = Some("news@shop.com".into());
        r.value = value.map(str::to_owned);
        r
    }

    #[test]
    fn three_moves_back_to_the_inbox_within_two_weeks_is_a_fight() {
        let rule = archive_rule();
        let mut rows = Vec::new();
        for (i, t) in ["a", "b", "c"].iter().enumerate() {
            let d = 10 - i as i64;
            rows.push(row(
                d,
                t,
                ActivityKind::Archived,
                None,
                ActivitySource::Automation,
            ));
            rows.push(row(
                d - 1,
                t,
                ActivityKind::Restored,
                Some("inbox"),
                ActivitySource::Keyboard,
            ));
        }
        let fights = detect(std::slice::from_ref(&rule), &rows, now());
        assert_eq!(
            fights,
            vec![Fight {
                rule: 7,
                reversal: Reversal::BackToInbox,
                count: 3
            }]
        );
        assert_eq!(
            fights[0].reason(),
            "You moved 3 back to the Inbox in the last two weeks"
        );
        // Two are not enough; a restore by an agent does not count; the
        // same conversation twice counts once; older than two weeks is out.
        let mut fewer = rows.clone();
        fewer.truncate(4);
        fewer.push(row(
            1,
            "a",
            ActivityKind::Restored,
            Some("inbox"),
            ActivitySource::Mouse,
        ));
        fewer.push(row(
            1,
            "x",
            ActivityKind::Archived,
            None,
            ActivitySource::Automation,
        ));
        fewer.push(row(
            0,
            "x",
            ActivityKind::Restored,
            Some("inbox"),
            ActivitySource::Mcp,
        ));
        assert!(detect(std::slice::from_ref(&rule), &fewer, now()).is_empty());
        assert!(detect(&[rule], &rows, Timestamp(now().0 + 20 * DAY_MS)).is_empty());
    }

    #[test]
    fn only_reversals_of_the_rules_own_work_count() {
        let rule = archive_rule();
        let mut rows = Vec::new();
        for t in ["a", "b", "c"] {
            // The user restored mail the rule never touched.
            rows.push(row(
                3,
                t,
                ActivityKind::Restored,
                Some("inbox"),
                ActivitySource::Mouse,
            ));
            // A restore before the rule archived it does not count either.
            rows.push(row(
                2,
                t,
                ActivityKind::Archived,
                None,
                ActivitySource::Automation,
            ));
        }
        assert!(detect(std::slice::from_ref(&rule), &rows, now()).is_empty());
        // Labels: taking the rule's label off.
        let mut label = archive_rule();
        label.action = FilterAction {
            add_label_ids: vec![LabelId::new("Label_1")],
            ..Default::default()
        };
        let mut rows = Vec::new();
        for t in ["a", "b", "c"] {
            rows.push(row(
                3,
                t,
                ActivityKind::Labeled,
                Some("Label_1"),
                ActivitySource::Automation,
            ));
            rows.push(row(
                2,
                t,
                ActivityKind::Unlabeled,
                Some("Label_1"),
                ActivitySource::Keyboard,
            ));
        }
        let fights = detect(&[label], &rows, now());
        assert_eq!(fights[0].reversal, Reversal::Unlabeled);
        assert_eq!(
            suggestion_id(&archive_rule()),
            "stop_rule:1:news@shop.com:rule7"
        );
    }
}
