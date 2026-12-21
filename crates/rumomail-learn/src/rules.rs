//! Acting on suggestions, safely and reversibly.
//!
//! * **Accept**: unsubscribe through `MailService::unsubscribe` (the
//!   existing `rumomail_core::unsubscribe` path), make a VIP
//!   (`MailService::set_vip`), or create a [`LearnedRule`] for Auto-label,
//!   Auto-archive and Skip the Inbox. Learned rules use the Gmail filter
//!   vocabulary (`rumomail_core::filters::FilterAction`) and are applied by
//!   RumoMail to new mail as it arrives ([`apply_rules`]), on every account
//!   kind, IMAP included (which has no server filters).
//! * **Dismiss**: remembered for 90 days.
//! * An automated rule offers **Undo** (remove the rule, take its label off
//!   the conversations it labelled, keep the proposal as an ordinary
//!   suggestion) and **Stop doing this** (remove the rule, dismiss it).
//! * Everything a rule does to mail goes through `MailService::apply` (the
//!   outbox, undo bookkeeping, events) and is recorded in the activity log
//!   with source `Automation`.

use crate::stats;
use rumomail_core::cancel::CancelToken;
use rumomail_core::error::{Error, Result};
use rumomail_core::filters::FilterAction;
use rumomail_core::ids::{AccountId, LabelId, MessageId, ThreadKey};
use rumomail_core::learn::{
    ActivityFilter, ActivityKind, ActivityNote, ActivitySink, ActivitySource, LearnedRule,
    LearningStore, RuleMatch, RuleOrigin, Suggestion, SuggestionKind, SuggestionState,
    notes_for_action,
};
use rumomail_core::model::{Message, system_labels};
use rumomail_core::mutation::{ActionReceipt, LabelDelta, MailAction};
use rumomail_core::service::MailService;
use rumomail_core::time::Timestamp;
use rumomail_core::unsubscribe::UnsubscribeOutcome;

/// What acting on a suggestion needs from the mail service (every
/// `MailService` has it; tests use a recording fake).
pub trait Actions {
    fn apply(&self, action: &MailAction) -> Result<ActionReceipt>;
    fn unsubscribe(&self, thread: &ThreadKey, message: &MessageId) -> Result<UnsubscribeOutcome>;
    /// Make `email` a VIP (`on`) or not.
    fn set_vip(&self, email: &str, on: bool) -> Result<bool>;
    /// A new user label (only when the user typed "new label X").
    fn create_label(&self, account: AccountId, name: &str) -> Result<LabelId>;
}

impl<T: MailService + ?Sized> Actions for T {
    fn apply(&self, action: &MailAction) -> Result<ActionReceipt> {
        MailService::apply(self, action)
    }
    fn unsubscribe(&self, thread: &ThreadKey, message: &MessageId) -> Result<UnsubscribeOutcome> {
        MailService::unsubscribe(self, thread, message, &CancelToken::new())
    }
    fn set_vip(&self, email: &str, on: bool) -> Result<bool> {
        MailService::set_vip(self, email, on)
    }
    fn create_label(&self, account: AccountId, name: &str) -> Result<LabelId> {
        let spec = rumomail_core::backend::LabelSpec {
            name: name.to_owned(),
            color: None,
            show_in_sidebar: true,
        };
        Ok(MailService::create_label(self, account, &spec)?.id)
    }
}

/// The rule a suggestion becomes (`None` for Unsubscribe and VIP).
/// Mark-read rules only come from what the user typed (`crate::feedback`).
pub fn rule_for(s: &Suggestion, origin: RuleOrigin, now: Timestamp) -> Option<LearnedRule> {
    let account = s.account?;
    let matcher = if s.target.contains('@') {
        RuleMatch::Sender(s.target.to_ascii_lowercase())
    } else {
        RuleMatch::Domain(s.target.to_ascii_lowercase())
    };
    let label = |id: &str| LabelId::new(id);
    let action = match s.kind {
        SuggestionKind::AutoLabel => FilterAction {
            add_label_ids: vec![s.label.clone()?],
            ..Default::default()
        },
        SuggestionKind::AutoArchive => FilterAction {
            remove_label_ids: vec![label(system_labels::INBOX), label(system_labels::UNREAD)],
            ..Default::default()
        },
        SuggestionKind::SkipInbox => FilterAction {
            remove_label_ids: vec![label(system_labels::INBOX)],
            ..Default::default()
        },
        SuggestionKind::MarkRead => FilterAction {
            remove_label_ids: vec![label(system_labels::UNREAD)],
            ..Default::default()
        },
        SuggestionKind::Unsubscribe | SuggestionKind::Vip | SuggestionKind::StopRule => {
            return None;
        }
    };
    Some(LearnedRule {
        id: 0,
        account,
        matcher,
        conditions: Default::default(),
        action,
        origin,
        suggestion: Some(s.id.clone()),
        created_at: now,
    })
}

/// What accepting did.
#[derive(Clone, Debug, PartialEq)]
pub enum Accepted {
    Rule(LearnedRule),
    Vip,
    Unsubscribed(UnsubscribeOutcome),
    /// "Stop this rule?" accepted: the rule is gone.
    RuleStopped(Option<LearnedRule>),
}

/// Accept a suggestion (the user pressed Accept). Blocking.
pub fn accept(
    service: &(impl Actions + ?Sized),
    learn: &dyn LearningStore,
    sink: Option<&dyn ActivitySink>,
    suggestion: &Suggestion,
    source: ActivitySource,
    now: Timestamp,
) -> Result<Accepted> {
    let outcome = match suggestion.kind {
        SuggestionKind::Unsubscribe => {
            let (thread, message) = suggestion.example.clone().ok_or_else(|| {
                Error::Invalid("RumoMail has no message from this list to unsubscribe with.".into())
            })?;
            let outcome = service.unsubscribe(&thread, &message)?;
            if let Some(sink) = sink {
                sink.note(
                    ActivityNote::new(ActivityKind::Unsubscribed, source, vec![thread])
                        .message(message),
                );
            }
            Accepted::Unsubscribed(outcome)
        }
        SuggestionKind::Vip => {
            service.set_vip(&suggestion.target, true)?;
            Accepted::Vip
        }
        SuggestionKind::StopRule => {
            let rule = suggestion
                .stopped_rule()
                .and_then(|id| learn.list_rules().ok()?.into_iter().find(|r| r.id == id));
            if let Some(rule) = &rule {
                learn.delete_rule(rule.id)?;
                stats::forget(learn, rule.id)?;
            }
            Accepted::RuleStopped(rule)
        }
        _ => {
            let mut rule = rule_for(suggestion, RuleOrigin::Accepted, now)
                .ok_or_else(|| Error::Invalid("This suggestion cannot become a rule.".into()))?;
            rule.id = learn.add_rule(&rule)?;
            Accepted::Rule(rule)
        }
    };
    let mut done = suggestion.clone();
    done.state = SuggestionState::Accepted;
    done.updated_at = now;
    learn.upsert_suggestion(&done)?;
    Ok(outcome)
}

/// Dismiss (not suggested again for 90 days). Dismissing "stop this
/// rule?" keeps the rule: it runs again.
pub fn dismiss(learn: &dyn LearningStore, suggestion: &Suggestion, now: Timestamp) -> Result<()> {
    if let Some(rule) = suggestion.stopped_rule() {
        stats::set_paused(learn, rule, false)?;
    }
    learn.upsert_suggestion(&crate::suggest::dismissed(suggestion.clone(), now))
}

/// Turn an automated suggestion into a rule (the heartbeat, for `Auto`).
pub fn automate(
    learn: &dyn LearningStore,
    suggestion: &Suggestion,
    now: Timestamp,
) -> Result<LearnedRule> {
    let mut rule = rule_for(suggestion, RuleOrigin::Auto, now)
        .ok_or_else(|| Error::Invalid("only label rules are automated".into()))?;
    if suggestion.kind != SuggestionKind::AutoLabel {
        return Err(Error::Invalid("only label rules are automated".into()));
    }
    rule.id = learn.add_rule(&rule)?;
    Ok(rule)
}

pub(crate) fn remove_rules_of(
    learn: &dyn LearningStore,
    suggestion: &Suggestion,
) -> Result<Vec<LearnedRule>> {
    let mut removed = Vec::new();
    for rule in learn.list_rules()? {
        if rule.suggestion.as_deref() == Some(suggestion.id.as_str()) {
            learn.delete_rule(rule.id)?;
            stats::forget(learn, rule.id)?;
            removed.push(rule);
        }
    }
    Ok(removed)
}

/// Remove the rules made from `suggestion`, put back what applying them to
/// existing mail changed (`crate::existing`), and take their labels off
/// the conversations they labelled since (as the activity log recorded
/// it). Returns how many conversations were changed.
pub fn remove_rules_and_labels(
    service: &(impl Actions + ?Sized),
    learn: &dyn LearningStore,
    suggestion: &Suggestion,
) -> Result<usize> {
    let rules = remove_rules_of(learn, suggestion)?;
    let done_before = crate::existing::changed_threads(learn, &suggestion.id);
    let mut changed = crate::existing::undo(service, learn, &suggestion.id)?;
    for rule in &rules {
        for label in &rule.action.add_label_ids {
            let rows = learn.list_activity(&ActivityFilter {
                kind: Some(ActivityKind::Labeled),
                source: Some(ActivitySource::Automation),
                since: Some(rule.created_at),
                limit: 5_000,
                ..Default::default()
            })?;
            let mut threads: Vec<ThreadKey> = rows
                .iter()
                .filter(|r| r.value.as_deref() == Some(label.as_str()))
                .filter(|r| r.sender.as_deref().is_some_and(|s| rule.matcher.matches(s)))
                .filter_map(|r| r.thread_key())
                .filter(|k| k.account_id == rule.account && !done_before.contains(k))
                .collect();
            threads.sort_by(|a, b| {
                (a.account_id.0, a.thread_id.as_str()).cmp(&(b.account_id.0, b.thread_id.as_str()))
            });
            threads.dedup();
            if threads.is_empty() {
                continue;
            }
            let receipt = service.apply(&MailAction::ModifyLabels {
                threads,
                delta: LabelDelta {
                    add: Vec::new(),
                    remove: vec![label.clone()],
                },
            })?;
            changed += receipt.affected;
        }
    }
    Ok(changed)
}

/// "Undo" on an automation: remove the rule, take its label off what it
/// labelled, keep the proposal as an ordinary (open) suggestion that will
/// not be automated again. Returns how many conversations were changed.
pub fn undo_automation(
    service: &(impl Actions + ?Sized),
    learn: &dyn LearningStore,
    suggestion: &Suggestion,
    now: Timestamp,
) -> Result<usize> {
    let changed = remove_rules_and_labels(service, learn, suggestion)?;
    let mut back = suggestion.clone();
    back.state = SuggestionState::Open;
    back.updated_at = now;
    learn.upsert_suggestion(&back)?;
    Ok(changed)
}

/// "Stop doing this": remove the rule and dismiss the proposal.
pub fn stop_automation(
    learn: &dyn LearningStore,
    suggestion: &Suggestion,
    now: Timestamp,
) -> Result<()> {
    remove_rules_of(learn, suggestion)?;
    dismiss(learn, suggestion, now)
}

/// The combined change the rules make to a message from `from` in
/// `account`, or `None`.
pub fn delta_for(rules: &[LearnedRule], message: &Message) -> Option<LabelDelta> {
    let mut delta = LabelDelta::default();
    for rule in rules {
        if !rule.matches(message) {
            continue;
        }
        for id in &rule.action.add_label_ids {
            if !delta.add.contains(id) && !message.label_ids.contains(id) {
                delta.add.push(id.clone());
            }
        }
        for id in &rule.action.remove_label_ids {
            if !delta.remove.contains(id) && message.label_ids.contains(id) {
                delta.remove.push(id.clone());
            }
        }
    }
    (!delta.add.is_empty() || !delta.remove.is_empty()).then_some(delta)
}

/// What [`apply_rules`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RulesApplied {
    /// Conversations that left the Inbox (not to be announced).
    pub quiet: Vec<ThreadKey>,
    /// One rule id per message it changed (`crate::stats::record_hits`).
    pub fired: Vec<i64>,
}

/// Apply the learned rules to messages that just arrived. Blocking.
pub fn apply_rules(
    service: &(impl Actions + ?Sized),
    rules: &[LearnedRule],
    sink: Option<&dyn ActivitySink>,
    messages: &[Message],
) -> RulesApplied {
    let mut out = RulesApplied::default();
    if rules.is_empty() {
        return out;
    }
    for message in messages {
        let Some(delta) = delta_for(rules, message) else {
            continue;
        };
        let fired: Vec<i64> = rules
            .iter()
            .filter(|r| r.matches(message))
            .map(|r| r.id)
            .collect();
        let key = ThreadKey::new(message.account_id, message.thread_id.clone());
        let leaves_inbox = delta
            .remove
            .iter()
            .any(|l| l.as_str() == system_labels::INBOX);
        let action = MailAction::ModifyLabels {
            threads: vec![key.clone()],
            delta,
        };
        match service.apply(&action) {
            Ok(_) => {
                if let Some(sink) = sink {
                    for note in notes_for_action(&action, ActivitySource::Automation) {
                        sink.note(note.message(message.id.clone()));
                    }
                }
                if leaves_inbox {
                    out.quiet.push(key);
                }
                out.fired.extend(fired);
            }
            Err(error) => tracing::warn!(%error, "a learned rule could not be applied"),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memstore::MemoryLearningStore;
    use crate::testutil::{FakeActions, Notes, now};
    use rumomail_core::ids::AccountId;
    use rumomail_core::learn::SuggestionOrigin;

    fn suggestion(kind: SuggestionKind, target: &str) -> Suggestion {
        Suggestion {
            id: Suggestion::key(kind, Some(AccountId(1)), target, None),
            kind,
            account: Some(AccountId(1)),
            target: target.into(),
            label: Some(LabelId::new("Label_1")),
            label_name: Some("Bills".into()),
            reason: String::new(),
            confidence: 1.0,
            evidence: 6,
            state: SuggestionState::Open,
            origin: SuggestionOrigin::Patterns,
            created_at: now(),
            updated_at: now(),
            example: None,
        }
    }

    #[test]
    fn suggestions_become_filing_rules_only() {
        let r = rule_for(
            &suggestion(SuggestionKind::AutoLabel, "Bills@Acme.com"),
            RuleOrigin::Auto,
            now(),
        )
        .unwrap();
        assert_eq!(r.matcher, RuleMatch::Sender("bills@acme.com".into()));
        assert_eq!(r.action.add_label_ids, vec![LabelId::new("Label_1")]);
        let r = rule_for(
            &suggestion(SuggestionKind::SkipInbox, "ci.dev"),
            RuleOrigin::Accepted,
            now(),
        )
        .unwrap();
        assert_eq!(r.matcher, RuleMatch::Domain("ci.dev".into()));
        assert_eq!(r.action.remove_label_ids, vec![LabelId::new("INBOX")]);
        let r = rule_for(
            &suggestion(SuggestionKind::AutoArchive, "p@s.com"),
            RuleOrigin::Accepted,
            now(),
        )
        .unwrap();
        assert_eq!(r.action.remove_label_ids.len(), 2);
        assert!(
            rule_for(
                &suggestion(SuggestionKind::Unsubscribe, "n@l.io"),
                RuleOrigin::Accepted,
                now()
            )
            .is_none()
        );
        assert!(
            rule_for(
                &suggestion(SuggestionKind::Vip, "s@x.com"),
                RuleOrigin::Accepted,
                now()
            )
            .is_none()
        );
        let r = rule_for(
            &suggestion(SuggestionKind::MarkRead, "p@s.com"),
            RuleOrigin::Accepted,
            now(),
        )
        .unwrap();
        assert_eq!(r.action.remove_label_ids, vec![LabelId::new("UNREAD")]);
        for kind in [
            SuggestionKind::AutoLabel,
            SuggestionKind::AutoArchive,
            SuggestionKind::SkipInbox,
            SuggestionKind::MarkRead,
        ] {
            assert!(
                rule_for(&suggestion(kind, "a@b.c"), RuleOrigin::Auto, now())
                    .unwrap()
                    .validate()
                    .is_ok()
            );
        }
    }

    #[test]
    fn only_label_rules_are_automated() {
        let learn = MemoryLearningStore::new();
        assert!(
            automate(
                &learn,
                &suggestion(SuggestionKind::AutoArchive, "p@s.com"),
                now()
            )
            .is_err()
        );
        assert!(
            automate(
                &learn,
                &suggestion(SuggestionKind::Unsubscribe, "p@s.com"),
                now()
            )
            .is_err()
        );
        assert!(
            automate(
                &learn,
                &suggestion(SuggestionKind::AutoLabel, "p@s.com"),
                now()
            )
            .is_ok()
        );
        assert_eq!(learn.list_rules().unwrap().len(), 1);
    }

    fn msg(from: &str, labels: &[&str]) -> Message {
        rumomail_store::testkit::message(AccountId(1), "m1", "t1", from, "Invoice", now().0, labels)
            .message
    }

    #[test]
    fn accepting_does_the_one_thing_it_says() {
        let learn = MemoryLearningStore::new();
        let fake = FakeActions::default();
        let notes = Notes::default();
        // VIP.
        let vip = suggestion(SuggestionKind::Vip, "sam@x.com");
        assert_eq!(
            accept(
                &fake,
                &learn,
                Some(&notes),
                &vip,
                ActivitySource::Mouse,
                now()
            )
            .unwrap(),
            Accepted::Vip
        );
        assert_eq!(*fake.vips.lock(), vec![("sam@x.com".to_owned(), true)]);
        // Unsubscribe needs an example message, and records it.
        let mut unsub = suggestion(SuggestionKind::Unsubscribe, "news@l.io");
        assert!(
            accept(
                &fake,
                &learn,
                Some(&notes),
                &unsub,
                ActivitySource::Mouse,
                now()
            )
            .is_err()
        );
        let key = ThreadKey::new(AccountId(1), rumomail_core::ids::ThreadId::new("t9"));
        unsub.example = Some((key.clone(), MessageId::new("m9")));
        accept(
            &fake,
            &learn,
            Some(&notes),
            &unsub,
            ActivitySource::Mouse,
            now(),
        )
        .unwrap();
        assert_eq!(fake.unsubscribed.lock().len(), 1);
        assert_eq!(notes.0.lock()[0].kind, ActivityKind::Unsubscribed);
        // A rule, and the suggestion is accepted (never suggested again).
        let label = suggestion(SuggestionKind::AutoLabel, "bills@acme.com");
        let Accepted::Rule(rule) =
            accept(&fake, &learn, None, &label, ActivitySource::Mouse, now()).unwrap()
        else {
            panic!("a rule");
        };
        assert_eq!(rule.origin, RuleOrigin::Accepted);
        assert!(
            fake.applied.lock().is_empty(),
            "accepting never touches existing mail"
        );
        let states: Vec<_> = learn
            .list_suggestions()
            .unwrap()
            .into_iter()
            .map(|s| s.state)
            .collect();
        assert!(
            states.iter().all(|s| *s == SuggestionState::Accepted),
            "{states:?}"
        );
    }

    #[test]
    fn learned_rules_file_new_mail_and_record_it_as_automation() {
        let learn = MemoryLearningStore::new();
        let s = suggestion(SuggestionKind::AutoLabel, "acme.com");
        let label_rule = automate(&learn, &s, now()).unwrap();
        let skip = rule_for(
            &suggestion(SuggestionKind::SkipInbox, "ci@build.dev"),
            RuleOrigin::Accepted,
            now(),
        )
        .unwrap();
        let rules = vec![label_rule, skip];
        // Matching, by domain (subdomains too); not already labelled.
        let m = msg("Billing <billing@eu.acme.com>", &["INBOX", "UNREAD"]);
        let d = delta_for(&rules, &m).unwrap();
        assert_eq!(d.add, vec![LabelId::new("Label_1")]);
        assert!(d.remove.is_empty());
        assert_eq!(
            delta_for(&rules, &msg("billing@acme.com", &["INBOX", "Label_1"])),
            None
        );
        assert_eq!(delta_for(&rules, &msg("x@notacme.com", &["INBOX"])), None);
        let mut other_account = msg("billing@acme.com", &["INBOX"]);
        other_account.account_id = AccountId(2);
        assert_eq!(delta_for(&rules, &other_account), None);

        let fake = FakeActions::default();
        let notes = Notes::default();
        let done = apply_rules(
            &fake,
            &rules,
            Some(&notes),
            &[
                m,
                msg("ci@build.dev", &["INBOX", "UNREAD"]),
                msg("pal@x.com", &["INBOX"]),
            ],
        );
        assert_eq!(fake.applied.lock().len(), 2);
        assert_eq!(done.quiet.len(), 1, "only the skip-inbox mail stays quiet");
        assert_eq!(done.fired.len(), 2, "one firing per message changed");
        let notes = notes.0.lock();
        assert!(notes.iter().all(|n| n.source == ActivitySource::Automation));
        assert!(notes.iter().any(|n| n.kind == ActivityKind::Labeled));
        assert!(notes.iter().any(|n| n.kind == ActivityKind::Archived));
    }

    #[test]
    fn undo_removes_the_rule_and_its_labels_and_stop_dismisses() {
        let learn = MemoryLearningStore::new();
        let mut s = suggestion(SuggestionKind::AutoLabel, "bills@acme.com");
        s.state = SuggestionState::Auto;
        learn.upsert_suggestion(&s).unwrap();
        automate(&learn, &s, Timestamp(now().0 - 1000)).unwrap();
        // What the rule did, as the recorder wrote it.
        let mut rows = Vec::new();
        for (thread, sender, label, source) in [
            (
                "t1",
                "bills@acme.com",
                "Label_1",
                ActivitySource::Automation,
            ),
            (
                "t2",
                "bills@acme.com",
                "Label_1",
                ActivitySource::Automation,
            ),
            ("t3", "bills@acme.com", "Label_1", ActivitySource::Keyboard),
            (
                "t4",
                "other@acme.com",
                "Label_1",
                ActivitySource::Automation,
            ),
        ] {
            let mut r =
                rumomail_core::learn::ActivityRecord::new(now(), ActivityKind::Labeled, source);
            r.account = Some(AccountId(1));
            r.thread = Some(rumomail_core::ids::ThreadId::new(thread));
            r.sender = Some(sender.into());
            r.value = Some(label.into());
            rows.push(r);
        }
        learn.append_activity(&rows).unwrap();
        let fake = FakeActions::default();
        let changed = undo_automation(&fake, &learn, &s, now()).unwrap();
        assert_eq!(changed, 2, "only what the rule labelled");
        let applied = fake.applied.lock();
        let MailAction::ModifyLabels { threads, delta } = &applied[0] else {
            panic!("label removal");
        };
        assert_eq!(threads.len(), 2);
        assert_eq!(delta.remove, vec![LabelId::new("Label_1")]);
        assert!(learn.list_rules().unwrap().is_empty());
        let back = &learn.list_suggestions().unwrap()[0];
        assert_eq!(back.state, SuggestionState::Open);
        // Next beat would not automate it again (it exists).
        let plan = crate::suggest::reconcile(std::slice::from_ref(back), &[], now(), true);
        assert!(plan.automate.is_empty());

        // Stop doing this.
        automate(&learn, &s, now()).unwrap();
        stop_automation(&learn, &s, now()).unwrap();
        assert!(learn.list_rules().unwrap().is_empty());
        assert_eq!(
            learn.list_suggestions().unwrap()[0].state,
            SuggestionState::Dismissed
        );
    }
}
