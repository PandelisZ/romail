//! "Also apply to the mail you already have": a new rule acts on new mail
//! as it arrives; this applies it once to the matching conversations of
//! the last [`EXISTING_DAYS`] days (the Inbox for archiving and marking
//! read; All Mail for a label), through `MailService::apply` like any
//! other change (outbox, sync, events), recorded in the activity log as
//! the rule's (`Automation`). What it changed is remembered per rule
//! (by the suggestion the rule came from), so the one Undo that removes
//! the rule puts these conversations back exactly as they were.
//!
//! Pure planning ([`plan`]) over conversations the app looks up; applying
//! ([`apply`]) and undoing ([`undo`]) go through [`Actions`].

use crate::rules::Actions;
use rumomail_core::error::{Error, Result};
use rumomail_core::ids::{LabelId, ThreadKey};
use rumomail_core::learn::{
    ActivitySink, ActivitySource, LearnedRule, LearningStore, notes_for_action,
};
use rumomail_core::model::{Message, system_labels};
use rumomail_core::mutation::{LabelDelta, MailAction};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// How far back "the mail you already have" goes.
pub const EXISTING_DAYS: u64 = 30;
/// At most this many conversations are changed at once.
pub const EXISTING_MAX: usize = 500;
/// `learn_state` key prefix: what applying a rule to existing mail did
/// (JSON), by the suggestion the rule came from.
pub const STATE_EXISTING: &str = "existing:";

/// A conversation the rule might apply to.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub key: ThreadKey,
    /// The conversation's labels (the union over its messages).
    pub labels: Vec<LabelId>,
    /// Its messages from the window.
    pub messages: Vec<Message>,
}

/// One conversation's change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub account: i64,
    pub thread: String,
    pub add: Vec<String>,
    pub remove: Vec<String>,
}

impl Change {
    fn key(&self) -> ThreadKey {
        ThreadKey::new(
            rumomail_core::ids::AccountId(self.account),
            self.thread.as_str(),
        )
    }
}

/// What applying `rule` to these conversations would change. A label goes
/// on any matching conversation outside Trash and Spam; leaving the Inbox
/// and being marked read only touch conversations in the Inbox.
pub fn plan(rule: &LearnedRule, candidates: &[Candidate]) -> Vec<Change> {
    let has = |labels: &[LabelId], id: &str| labels.iter().any(|l| l.as_str() == id);
    let mut out = Vec::new();
    for c in candidates {
        if c.key.account_id != rule.account
            || has(&c.labels, system_labels::TRASH)
            || has(&c.labels, system_labels::SPAM)
            || !c.messages.iter().any(|m| rule.matches(m))
        {
            continue;
        }
        let in_inbox = has(&c.labels, system_labels::INBOX);
        let mut change = Change {
            account: c.key.account_id.0,
            thread: c.key.thread_id.as_str().to_owned(),
            add: Vec::new(),
            remove: Vec::new(),
        };
        for id in &rule.action.add_label_ids {
            if !c.labels.contains(id) {
                change.add.push(id.as_str().to_owned());
            }
        }
        for id in &rule.action.remove_label_ids {
            if in_inbox && c.labels.contains(id) {
                change.remove.push(id.as_str().to_owned());
            }
        }
        if !change.add.is_empty() || !change.remove.is_empty() {
            out.push(change);
        }
        if out.len() >= EXISTING_MAX {
            break;
        }
    }
    out
}

/// Group conversations that get the same change into one action each.
fn actions(changes: &[Change]) -> Vec<MailAction> {
    let mut groups: BTreeMap<(Vec<String>, Vec<String>), Vec<ThreadKey>> = BTreeMap::new();
    for c in changes {
        groups
            .entry((c.add.clone(), c.remove.clone()))
            .or_default()
            .push(c.key());
    }
    groups
        .into_iter()
        .map(|((add, remove), threads)| MailAction::ModifyLabels {
            threads,
            delta: LabelDelta {
                add: add.into_iter().map(LabelId::new).collect(),
                remove: remove.into_iter().map(LabelId::new).collect(),
            },
        })
        .collect()
}

fn remembered(learn: &dyn LearningStore, suggestion: &str) -> Vec<Change> {
    learn
        .learn_state(&format!("{STATE_EXISTING}{suggestion}"))
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

/// The conversations applying to existing mail changed for the rule made
/// from `suggestion` (Undo leaves the rule's own later work to
/// `rules::remove_rules_and_labels`).
pub fn changed_threads(learn: &dyn LearningStore, suggestion: &str) -> Vec<ThreadKey> {
    remembered(learn, suggestion)
        .iter()
        .map(Change::key)
        .collect()
}

/// Apply `changes` (from [`plan`]) for the rule made from `suggestion`
/// and remember them for Undo. Returns how many conversations changed.
pub fn apply(
    service: &(impl Actions + ?Sized),
    learn: &dyn LearningStore,
    sink: Option<&dyn ActivitySink>,
    suggestion: &str,
    changes: &[Change],
) -> Result<usize> {
    if changes.is_empty() {
        return Ok(0);
    }
    let mut done = remembered(learn, suggestion);
    let mut changed = 0;
    for action in actions(changes) {
        let receipt = service.apply(&action)?;
        changed += receipt.affected;
        if let Some(sink) = sink {
            for note in notes_for_action(&action, ActivitySource::Automation) {
                sink.note(note);
            }
        }
    }
    done.extend(changes.iter().cloned());
    let json = serde_json::to_string(&done).map_err(|e| Error::Invalid(e.to_string()))?;
    learn.set_learn_state(&format!("{STATE_EXISTING}{suggestion}"), &json)?;
    Ok(changed)
}

/// Put back what applying to existing mail changed for the rule made from
/// `suggestion`. Returns how many conversations changed back.
pub fn undo(
    service: &(impl Actions + ?Sized),
    learn: &dyn LearningStore,
    suggestion: &str,
) -> Result<usize> {
    let done = remembered(learn, suggestion);
    if done.is_empty() {
        return Ok(0);
    }
    let reversed: Vec<Change> = done
        .into_iter()
        .map(|c| Change {
            add: c.remove,
            remove: c.add,
            ..c
        })
        .collect();
    let mut changed = 0;
    for action in actions(&reversed) {
        changed += service.apply(&action)?.affected;
    }
    learn.set_learn_state(&format!("{STATE_EXISTING}{suggestion}"), "")?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memstore::MemoryLearningStore;
    use crate::testutil::{FakeActions, Notes, now};
    use rumomail_core::filters::FilterAction;
    use rumomail_core::ids::AccountId;
    use rumomail_core::learn::{RuleConditions, RuleMatch, RuleOrigin};

    fn candidate(thread: &str, from: &str, subject: &str, labels: &[&str]) -> Candidate {
        let mut m = rumomail_store::testkit::message(
            AccountId(1),
            &format!("m-{thread}"),
            thread,
            from,
            subject,
            now().0,
            labels,
        )
        .message;
        m.subject = subject.into();
        Candidate {
            key: ThreadKey::new(AccountId(1), thread),
            labels: labels.iter().map(|l| LabelId::new(*l)).collect(),
            messages: vec![m],
        }
    }

    fn rule(add: &[&str], remove: &[&str], subject: &[&str]) -> LearnedRule {
        LearnedRule {
            id: 1,
            account: AccountId(1),
            matcher: RuleMatch::Domain("uber.com".into()),
            conditions: RuleConditions {
                subject_any: subject.iter().map(|s| s.to_string()).collect(),
                to: None,
            },
            action: FilterAction {
                add_label_ids: add.iter().map(|l| LabelId::new(*l)).collect(),
                remove_label_ids: remove.iter().map(|l| LabelId::new(*l)).collect(),
                ..Default::default()
            },
            origin: RuleOrigin::Accepted,
            suggestion: Some("auto_label:1:uber.com:Label_rides".into()),
            created_at: now(),
        }
    }

    #[test]
    fn labels_reach_all_mail_but_archiving_only_the_inbox() {
        let cands = vec![
            candidate(
                "t1",
                "noreply@uber.com",
                "Your receipt",
                &["INBOX", "UNREAD"],
            ),
            candidate("t2", "noreply@uber.com", "Your receipt", &[]),
            candidate("t3", "noreply@uber.com", "A new offer", &["INBOX"]),
            candidate("t4", "pal@x.com", "Your receipt", &["INBOX"]),
            candidate("t5", "noreply@uber.com", "Receipt", &["TRASH"]),
            candidate(
                "t6",
                "noreply@uber.com",
                "Receipt",
                &["INBOX", "Label_rides"],
            ),
        ];
        // Label and archive, receipts only.
        let changes = plan(
            &rule(&["Label_rides"], &["INBOX", "UNREAD"], &["receipt"]),
            &cands,
        );
        let by: Vec<(&str, Vec<&str>, Vec<&str>)> = changes
            .iter()
            .map(|c| {
                (
                    c.thread.as_str(),
                    c.add.iter().map(String::as_str).collect(),
                    c.remove.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            by,
            vec![
                ("t1", vec!["Label_rides"], vec!["INBOX", "UNREAD"]),
                ("t2", vec!["Label_rides"], vec![]),
                ("t6", vec![], vec!["INBOX"]),
            ]
        );
        // Mark read only: nothing outside the Inbox.
        let changes = plan(&rule(&[], &["UNREAD"], &[]), &cands);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].thread, "t1");
    }

    #[test]
    fn applying_is_remembered_and_undo_puts_everything_back() {
        let learn = MemoryLearningStore::new();
        let fake = FakeActions::default();
        let notes = Notes::default();
        let cands = vec![
            candidate(
                "t1",
                "noreply@uber.com",
                "Your receipt",
                &["INBOX", "UNREAD"],
            ),
            candidate("t2", "noreply@uber.com", "Your receipt", &["INBOX"]),
        ];
        let r = rule(&[], &["INBOX", "UNREAD"], &[]);
        let changes = plan(&r, &cands);
        let n = apply(&fake, &learn, Some(&notes), "s1", &changes).unwrap();
        assert_eq!(n, 2);
        // Two different changes: two actions.
        assert_eq!(fake.applied.lock().len(), 2);
        assert!(
            notes
                .0
                .lock()
                .iter()
                .all(|n| n.source == ActivitySource::Automation)
        );
        assert_eq!(changed_threads(&learn, "s1").len(), 2);
        let back = undo(&fake, &learn, "s1").unwrap();
        assert_eq!(back, 2);
        let applied = fake.applied.lock();
        let restored: Vec<&LabelDelta> = applied[2..]
            .iter()
            .map(|a| match a {
                MailAction::ModifyLabels { delta, .. } => delta,
                _ => panic!("labels"),
            })
            .collect();
        assert!(restored.iter().all(|d| d.remove.is_empty()));
        assert!(
            restored
                .iter()
                .any(|d| d.add == vec![LabelId::new("INBOX"), LabelId::new("UNREAD")])
        );
        assert!(changed_threads(&learn, "s1").is_empty());
        drop(applied);
        assert_eq!(undo(&fake, &learn, "s1").unwrap(), 0, "only once");
    }
}
