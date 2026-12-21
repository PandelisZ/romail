//! From detector candidates to suggestion rows: what is new, what is
//! refreshed, what is gone, and what RumoMail is sure enough to automate.
//!
//! * A suggestion's id is stable for the same proposal, so a dismissal is
//!   remembered: a dismissed suggestion is not made again for
//!   [`DISMISS_QUIET_DAYS`]; an accepted or automated one never (its rule
//!   exists).
//! * "Automate what RumoMail is sure about" applies **only** `AutoLabel`
//!   candidates the detector marked `sure` (≥ 6 consistent manual
//!   labellings in 30 days, no contradiction), and only the **first** time
//!   the proposal is seen: one the user undid stays an ordinary
//!   suggestion. Unsubscribe, archiving, VIP and anything outward-facing are
//!   never automatic.
//! * Open suggestions from the detectors that no longer hold are removed;
//!   the Roder pass's own suggestions expire after [`AI_SUGGESTION_DAYS`].

use crate::patterns::Candidate;
use rumomail_core::learn::{
    DISMISS_QUIET_DAYS, Suggestion, SuggestionKind, SuggestionOrigin, SuggestionState,
};
use rumomail_core::time::Timestamp;
use std::collections::HashMap;
use std::time::Duration;

/// Open suggestions from the Roder pass are dropped after this many days.
pub const AI_SUGGESTION_DAYS: u64 = 3;
/// At most this many open suggestions are kept (best first).
pub const MAX_OPEN: usize = 12;

/// What [`reconcile`] decided.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    /// Rows to write (new, refreshed, reopened, automated).
    pub upsert: Vec<Suggestion>,
    /// Of those, the ones to turn into rules now (state `Auto`).
    pub automate: Vec<Suggestion>,
    /// Ids to delete (stale open suggestions).
    pub remove: Vec<String>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.upsert.is_empty() && self.remove.is_empty()
    }
}

pub fn from_candidate(c: &Candidate, now: Timestamp) -> Suggestion {
    Suggestion {
        id: Suggestion::key(c.kind, Some(c.account), &c.target, c.label.as_ref()),
        kind: c.kind,
        account: Some(c.account),
        target: c.target.clone(),
        label: c.label.clone(),
        label_name: c.label_name.clone(),
        reason: c.reason.clone(),
        confidence: c.confidence.clamp(0.0, 1.0),
        evidence: c.evidence,
        state: SuggestionState::Open,
        origin: SuggestionOrigin::Patterns,
        created_at: now,
        updated_at: now,
        example: c.example.clone(),
    }
}

/// See the module docs. Pure.
pub fn reconcile(
    existing: &[Suggestion],
    candidates: &[Candidate],
    now: Timestamp,
    automate: bool,
) -> Plan {
    let by_id: HashMap<&str, &Suggestion> = existing.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut plan = Plan::default();
    let mut live: Vec<String> = Vec::new();
    for c in candidates {
        let mut next = from_candidate(c, now);
        live.push(next.id.clone());
        match by_id.get(next.id.as_str()) {
            None => {
                if automate && c.sure && c.kind == SuggestionKind::AutoLabel {
                    next.state = SuggestionState::Auto;
                    plan.automate.push(next.clone());
                }
                plan.upsert.push(next);
            }
            Some(old) if !old.may_resurface(now) => {}
            Some(old) => {
                next.created_at = old.created_at;
                let changed = old.state != SuggestionState::Open
                    || old.reason != next.reason
                    || old.evidence != next.evidence
                    || (old.confidence - next.confidence).abs() > 0.01;
                if changed {
                    plan.upsert.push(next);
                }
            }
        }
    }
    let ai_expiry = Duration::from_secs(AI_SUGGESTION_DAYS * 24 * 3600);
    for old in existing {
        if old.state != SuggestionState::Open || live.contains(&old.id) {
            continue;
        }
        let stale = match old.origin {
            // "Stop this rule?" waits for an answer (its rule is paused).
            SuggestionOrigin::Patterns => old.kind != SuggestionKind::StopRule,
            SuggestionOrigin::Ai => now.since(old.updated_at) >= ai_expiry,
            // What the user typed is theirs to remove.
            SuggestionOrigin::User => false,
        };
        if stale {
            plan.remove.push(old.id.clone());
        }
    }
    // Dismissed long ago and not seen again: forget them.
    let forget = Duration::from_secs(DISMISS_QUIET_DAYS * 2 * 24 * 3600);
    for old in existing {
        if old.state == SuggestionState::Dismissed && now.since(old.updated_at) >= forget {
            plan.remove.push(old.id.clone());
        }
    }
    plan
}

/// Dismiss: remembered for [`DISMISS_QUIET_DAYS`].
pub fn dismissed(mut s: Suggestion, now: Timestamp) -> Suggestion {
    s.state = SuggestionState::Dismissed;
    s.updated_at = now;
    s
}

/// The open suggestions to show, best first, at most [`MAX_OPEN`].
pub fn open_for_display(all: &[Suggestion]) -> Vec<Suggestion> {
    let mut open: Vec<Suggestion> = all
        .iter()
        .filter(|s| s.state == SuggestionState::Open)
        .cloned()
        .collect();
    open.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| b.evidence.cmp(&a.evidence))
            .then_with(|| a.id.cmp(&b.id))
    });
    open.truncate(MAX_OPEN);
    open
}

/// What to announce in Canvas, with Undo: automations, and the revised
/// rules the user typed ("Tell RumoMail"), applied in the last `days`.
pub fn recent_automations(all: &[Suggestion], now: Timestamp, days: u64) -> Vec<Suggestion> {
    let within = Duration::from_secs(days * 24 * 3600);
    let mut out: Vec<Suggestion> = all
        .iter()
        .filter(|s| {
            s.state == SuggestionState::Auto
                || (s.state == SuggestionState::Accepted && s.origin == SuggestionOrigin::User)
        })
        .filter(|s| now.since(s.updated_at) < within)
        .cloned()
        .collect();
    // Newest first: what the user just asked for leads.
    out.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{DAY_MS, now};
    use rumomail_core::ids::{AccountId, LabelId};

    fn candidate(kind: SuggestionKind, target: &str, sure: bool) -> Candidate {
        Candidate {
            kind,
            account: AccountId(1),
            target: target.into(),
            label: (kind == SuggestionKind::AutoLabel).then(|| LabelId::new("Label_1")),
            label_name: Some("Bills".into()),
            reason: "because".into(),
            confidence: 0.8,
            evidence: 6,
            sure,
            example: None,
            first_seen: now(),
            last_seen: now(),
        }
    }

    #[test]
    fn new_candidates_open_and_sure_labels_are_automated_once() {
        let cs = vec![
            candidate(SuggestionKind::AutoLabel, "bills@acme.com", true),
            candidate(SuggestionKind::Unsubscribe, "news@l.io", true),
        ];
        let plan = reconcile(&[], &cs, now(), true);
        assert_eq!(plan.upsert.len(), 2);
        assert_eq!(
            plan.automate.len(),
            1,
            "only the label rule, never unsubscribe"
        );
        assert_eq!(plan.automate[0].kind, SuggestionKind::AutoLabel);
        assert_eq!(plan.upsert[1].state, SuggestionState::Open);

        // Automation off: both stay suggestions.
        let plan = reconcile(&[], &cs, now(), false);
        assert!(plan.automate.is_empty());
        // Not sure: a suggestion.
        let plan = reconcile(
            &[],
            &[candidate(
                SuggestionKind::AutoLabel,
                "bills@acme.com",
                false,
            )],
            now(),
            true,
        );
        assert!(plan.automate.is_empty());

        // Undone before (the row exists, open): never automated again.
        let undone = from_candidate(&cs[0], Timestamp(now().0 - DAY_MS));
        let plan = reconcile(&[undone], &cs[..1], now(), true);
        assert!(plan.automate.is_empty());
    }

    #[test]
    fn dismissed_suggestions_stay_quiet_for_ninety_days() {
        let c = candidate(SuggestionKind::Unsubscribe, "news@l.io", false);
        let gone = dismissed(from_candidate(&c, now()), Timestamp(now().0 - 89 * DAY_MS));
        let plan = reconcile(
            std::slice::from_ref(&gone),
            std::slice::from_ref(&c),
            now(),
            true,
        );
        assert!(plan.is_empty(), "{plan:?}");
        let gone = dismissed(from_candidate(&c, now()), Timestamp(now().0 - 90 * DAY_MS));
        let plan = reconcile(&[gone], std::slice::from_ref(&c), now(), true);
        assert_eq!(plan.upsert.len(), 1);
        assert_eq!(plan.upsert[0].state, SuggestionState::Open);
        // Accepted: never again.
        let mut accepted = from_candidate(&c, now());
        accepted.state = SuggestionState::Accepted;
        assert!(reconcile(&[accepted], &[c], now(), true).is_empty());
    }

    #[test]
    fn stale_open_suggestions_are_removed_and_unchanged_ones_left_alone() {
        let c = candidate(SuggestionKind::Vip, "sam@x.com", false);
        let old = from_candidate(&c, Timestamp(now().0 - DAY_MS));
        assert!(
            reconcile(
                std::slice::from_ref(&old),
                std::slice::from_ref(&c),
                now(),
                true
            )
            .is_empty()
        );
        let plan = reconcile(std::slice::from_ref(&old), &[], now(), true);
        assert_eq!(plan.remove, vec![old.id.clone()]);
        let mut ai = old;
        ai.origin = SuggestionOrigin::Ai;
        assert!(reconcile(std::slice::from_ref(&ai), &[], now(), true).is_empty());
        ai.updated_at = Timestamp(now().0 - 4 * DAY_MS);
        assert_eq!(reconcile(&[ai], &[], now(), true).remove.len(), 1);
    }
}
