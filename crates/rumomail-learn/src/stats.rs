//! How often each learned rule fired, when it last did, and whether it is
//! paused (the heartbeat pauses a rule the user keeps reversing until they
//! answer, `crate::fights`). Small values in `learn_state`, one key per
//! rule and per writer, so the pipeline (hits) and the heartbeat or the UI
//! (pause) never overwrite each other. No migration needed.

use rumomail_core::error::Result;
use rumomail_core::learn::{LearnedRule, LearningStore};
use rumomail_core::time::Timestamp;
use std::collections::BTreeMap;

/// `learn_state` key prefix: `"<hits>,<last fired, ms>"`.
pub const STATE_HITS: &str = "rule_hits:";
/// `learn_state` key prefix: `"1"` while paused (empty: not).
pub const STATE_PAUSED: &str = "rule_paused:";
/// `learn_state` key prefix: the Gmail filter a rule was also saved as.
pub const STATE_GMAIL: &str = "rule_gmail:";

/// What Settings shows next to a rule.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuleStats {
    pub hits: u64,
    pub last: Option<Timestamp>,
    pub paused: bool,
}

pub fn stats(learn: &dyn LearningStore, rule: i64) -> RuleStats {
    let (hits, last) = learn
        .learn_state(&format!("{STATE_HITS}{rule}"))
        .ok()
        .flatten()
        .and_then(|v| {
            let (n, at) = v.split_once(',')?;
            Some((n.parse().ok()?, at.parse().ok().map(Timestamp)))
        })
        .unwrap_or((0, None));
    RuleStats {
        hits,
        last,
        paused: is_paused(learn, rule),
    }
}

/// Count one firing per entry of `fired` (a rule id per message it
/// changed). The pipeline is the only writer of these keys.
pub fn record_hits(learn: &dyn LearningStore, fired: &[i64], now: Timestamp) -> Result<()> {
    let mut counts: BTreeMap<i64, u64> = BTreeMap::new();
    for id in fired {
        *counts.entry(*id).or_default() += 1;
    }
    for (id, n) in counts {
        let before = stats(learn, id).hits;
        learn.set_learn_state(
            &format!("{STATE_HITS}{id}"),
            &format!("{},{}", before + n, now.0),
        )?;
    }
    Ok(())
}

pub fn is_paused(learn: &dyn LearningStore, rule: i64) -> bool {
    learn
        .learn_state(&format!("{STATE_PAUSED}{rule}"))
        .ok()
        .flatten()
        .is_some_and(|v| v == "1")
}

pub fn set_paused(learn: &dyn LearningStore, rule: i64, paused: bool) -> Result<()> {
    learn.set_learn_state(
        &format!("{STATE_PAUSED}{rule}"),
        if paused { "1" } else { "" },
    )
}

/// The Gmail filter id a rule was saved as, if it was.
pub fn gmail_filter(learn: &dyn LearningStore, rule: i64) -> Option<String> {
    learn
        .learn_state(&format!("{STATE_GMAIL}{rule}"))
        .ok()
        .flatten()
        .filter(|v| !v.is_empty())
}

pub fn set_gmail_filter(learn: &dyn LearningStore, rule: i64, filter: &str) -> Result<()> {
    learn.set_learn_state(&format!("{STATE_GMAIL}{rule}"), filter)
}

/// Forget a removed rule's numbers.
pub fn forget(learn: &dyn LearningStore, rule: i64) -> Result<()> {
    for prefix in [STATE_HITS, STATE_PAUSED, STATE_GMAIL] {
        learn.set_learn_state(&format!("{prefix}{rule}"), "")?;
    }
    Ok(())
}

/// The rules the pipeline applies: every one that is not paused.
pub fn active(learn: &dyn LearningStore, rules: &[LearnedRule]) -> Vec<LearnedRule> {
    rules
        .iter()
        .filter(|r| !is_paused(learn, r.id))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memstore::MemoryLearningStore;

    #[test]
    fn hits_accumulate_and_pausing_is_separate() {
        let learn = MemoryLearningStore::new();
        assert_eq!(stats(&learn, 3), RuleStats::default());
        record_hits(&learn, &[3, 3, 4], Timestamp(10)).unwrap();
        record_hits(&learn, &[3], Timestamp(20)).unwrap();
        assert_eq!(
            stats(&learn, 3),
            RuleStats {
                hits: 3,
                last: Some(Timestamp(20)),
                paused: false
            }
        );
        assert_eq!(stats(&learn, 4).hits, 1);
        set_paused(&learn, 3, true).unwrap();
        assert!(stats(&learn, 3).paused);
        assert_eq!(stats(&learn, 3).hits, 3, "pausing keeps the count");
        set_gmail_filter(&learn, 3, "f1").unwrap();
        assert_eq!(gmail_filter(&learn, 3).as_deref(), Some("f1"));
        forget(&learn, 3).unwrap();
        assert_eq!(stats(&learn, 3), RuleStats::default());
        assert_eq!(gmail_filter(&learn, 3), None);
    }
}
