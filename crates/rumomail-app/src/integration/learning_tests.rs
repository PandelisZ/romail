//! The learning stack over the demo mailbox: free instructions, the mail
//! the user already has, rule counts and pausing, Gmail filters.

use super::*;
use crate::demo::DemoProvider;
use rumomail_core::config::{AppConfig, Paths};
use rumomail_core::learn::{RuleConditions, RuleMatch, RuleOrigin};
use rumomail_learn::feedback::Undo;
use rumomail_learn::memstore::MemoryLearningStore;

struct Rig {
    demo: DemoProvider,
    stack: LearningStack,
    account: AccountId,
    _dir: tempfile::TempDir,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let demo = DemoProvider::with_size(40);
    let config = AppConfig {
        paths: Paths::at(dir.path()),
        ..AppConfig::default()
    };
    let stack = LearningStack::new(
        Arc::new(MemoryLearningStore::new()),
        demo.store(),
        demo.service(),
        None,
        Arc::new(RwLock::new(config)),
        None,
        Arc::new(|| false),
    );
    let account = demo.list_accounts().unwrap()[0].id;
    Rig {
        demo,
        stack,
        account,
        _dir: dir,
    }
}

fn search(rig: &Rig, query: &str) -> usize {
    rig.demo
        .list_threads(
            &ThreadQuery::new(
                AccountScope::One(rig.account),
                MailboxView::Search(query.to_owned()),
            ),
            &PageRequest::top(500),
        )
        .unwrap()
        .threads
        .len()
}

/// A sender with mail in the Inbox from the last 30 days.
fn inbox_sender(rig: &Rig) -> String {
    let page = rig
        .demo
        .list_threads(
            &ThreadQuery::inbox(AccountScope::One(rig.account)),
            &PageRequest::top(50),
        )
        .unwrap();
    let since = Timestamp::now().0 - 20 * 24 * 3600 * 1000;
    page.threads
        .iter()
        .filter_map(|t| rig.demo.get_thread(&t.key).ok()?)
        .flat_map(|d| d.messages)
        .map(|m| m.message)
        .find(|m| m.date.0 >= since && m.label_ids.iter().any(|l| l.as_str() == "INBOX"))
        .map(|m| m.from.email.to_ascii_lowercase())
        .expect("the demo has recent Inbox mail")
}

#[test]
fn a_free_rule_offers_the_mail_already_there_and_one_undo_takes_back_both() {
    let rig = rig();
    let sender = inbox_sender(&rig);
    let in_inbox = format!("from:{sender} in:inbox newer_than:30d");
    let before = search(&rig, &in_inbox);
    assert!(before > 0);

    let told = rig
        .stack
        .tell_free(
            &format!("archive mail from {sender}"),
            ActivitySource::Keyboard,
        )
        .unwrap();
    assert_eq!(
        told.applied.line,
        format!("Done: archiving mail from {sender} as it arrives")
    );
    let ExistingMail::Offer(n) = told.existing else {
        panic!("offered: {:?}", told.existing);
    };
    assert_eq!(n, before, "every recent Inbox conversation from them");
    assert_eq!(search(&rig, &in_inbox), before, "nothing moved yet");
    let Some(Undo::Revision(id)) = told.applied.undo.clone() else {
        panic!("undoable");
    };
    let rules = rig.stack.snapshot(Timestamp::now()).rule_rows;
    assert_eq!(rules.len(), 1);
    assert_eq!(
        rules[0].origin,
        format!("You asked: “archive mail from {sender}”")
    );
    assert_eq!(
        rules[0].what,
        format!("Archiving mail from {sender} as it arrives")
    );

    // "Also apply to the N you already have".
    assert_eq!(rig.stack.apply_existing(&id).unwrap(), n);
    assert_eq!(search(&rig, &in_inbox), 0, "archived");

    // One Undo: the rule and what it did to the mail already there.
    rig.stack.undo(&id).unwrap();
    assert!(rig.stack.learn.list_rules().unwrap().is_empty());
    assert_eq!(search(&rig, &in_inbox), before, "back in the Inbox");
}

#[test]
fn these_means_the_mail_already_there_too() {
    let rig = rig();
    let sender = inbox_sender(&rig);
    let in_inbox = format!("from:{sender} in:inbox newer_than:30d");
    let before = search(&rig, &in_inbox);
    let told = rig
        .stack
        .tell_free(
            &format!("archive these from {sender} and mark them read"),
            ActivitySource::Mouse,
        )
        .unwrap();
    assert_eq!(told.existing, ExistingMail::Applied(before));
    assert!(
        told.applied
            .line
            .ends_with(&format!("and to the {} you already have", plural(before))),
        "{}",
        told.applied.line
    );
    assert_eq!(search(&rig, &in_inbox), 0);
}

#[test]
fn without_a_sender_rumomail_asks_which() {
    let rig = rig();
    let told = rig
        .stack
        .tell_free("always archive the receipts", ActivitySource::Keyboard)
        .unwrap();
    assert!(told.applied.needs_sender);
    assert_eq!(told.applied.line, feedback::ASK_SENDER);
    assert!(told.decision.is_none(), "nothing was decided");
    assert!(rig.stack.learn.list_rules().unwrap().is_empty());
}

#[test]
fn rules_count_their_hits_and_a_paused_rule_does_nothing() {
    let rig = rig();
    let sender = inbox_sender(&rig);
    rig.stack
        .tell_free(
            &format!("mark mail from {sender} read"),
            ActivitySource::Keyboard,
        )
        .unwrap();
    let rule = rig.stack.learn.list_rules().unwrap().remove(0);
    let page = rig
        .demo
        .list_threads(
            &ThreadQuery::new(
                AccountScope::One(rig.account),
                MailboxView::Search(format!("from:{sender} is:unread")),
            ),
            &PageRequest::top(5),
        )
        .unwrap();
    let mut message = rig
        .demo
        .get_thread(&page.threads[0].key)
        .unwrap()
        .unwrap()
        .messages
        .remove(0)
        .message;
    message.from.email = sender.clone();
    message.label_ids = vec![LabelId::new("INBOX"), LabelId::new("UNREAD")];
    rig.stack.on_new_mail(std::slice::from_ref(&message));
    let row = &rig.stack.snapshot(Timestamp::now()).rule_rows[0];
    assert_eq!(row.stats.hits, 1);
    assert!(row.stats.last.is_some());

    // Paused (the user kept undoing it): it neither acts nor counts.
    stats::set_paused(rig.stack.learn.as_ref(), rule.id, true).unwrap();
    rig.stack.reload_rules();
    rig.stack.on_new_mail(std::slice::from_ref(&message));
    let row = &rig.stack.snapshot(Timestamp::now()).rule_rows[0];
    assert_eq!(row.stats.hits, 1);
    assert!(row.stats.paused);
    // "Let it run again".
    rig.stack.resume_rule(rule.id).unwrap();
    rig.stack.on_new_mail(std::slice::from_ref(&message));
    assert_eq!(
        rig.stack.snapshot(Timestamp::now()).rule_rows[0].stats.hits,
        2
    );
    // Remove: gone, with its counts.
    rig.stack.delete_rule(rule.id).unwrap();
    assert!(rig.stack.snapshot(Timestamp::now()).rule_rows.is_empty());
    assert_eq!(stats::stats(rig.stack.learn.as_ref(), rule.id).hits, 0);
}

#[test]
fn a_rule_as_a_gmail_filter() {
    let rule = LearnedRule {
        id: 1,
        account: AccountId(1),
        matcher: RuleMatch::Domain("uber.com".into()),
        conditions: RuleConditions {
            subject_any: vec!["receipt".into(), "your trip".into()],
            to: Some("me+rides@example.com".into()),
        },
        action: rumomail_core::filters::FilterAction {
            add_label_ids: vec![LabelId::new("Label_rides")],
            remove_label_ids: vec![LabelId::new("UNREAD")],
            forward: None,
        },
        origin: RuleOrigin::Accepted,
        suggestion: None,
        created_at: Timestamp::now(),
    };
    let spec = gmail_filter_spec(&rule);
    assert_eq!(spec.criteria.from.as_deref(), Some("uber.com"));
    assert_eq!(spec.criteria.to.as_deref(), Some("me+rides@example.com"));
    assert_eq!(spec.criteria.subject, None);
    assert_eq!(
        spec.criteria.query.as_deref(),
        Some("subject:(receipt OR \"your trip\")")
    );
    assert_eq!(spec.action, rule.action);
    spec.validate().unwrap();
    // One word: Gmail's own subject field.
    let one = LearnedRule {
        conditions: RuleConditions {
            subject_any: vec!["receipt".into()],
            to: None,
        },
        ..rule.clone()
    };
    let spec = gmail_filter_spec(&one);
    assert_eq!(spec.criteria.subject.as_deref(), Some("receipt"));
    assert_eq!(spec.criteria.query, None);

    use rumomail_core::account::Capabilities;
    assert_eq!(
        gmail_availability(Some(&Capabilities::gmail_api())),
        GmailFilter::Available
    );
    let GmailFilter::Unavailable(why) = gmail_availability(Some(&Capabilities::imap(
        rumomail_core::account::MailProvider::Gmail,
    ))) else {
        panic!("IMAP has no filters");
    };
    assert!(why.contains("Sign in with Google"), "{why}");
}

#[test]
fn an_accepted_suggestion_offers_the_mail_already_there_and_undo_takes_back_both() {
    use rumomail_core::learn::{Suggestion, SuggestionKind, SuggestionOrigin, SuggestionState};
    let rig = rig();
    let sender = inbox_sender(&rig);
    let in_inbox = format!("from:{sender} in:inbox newer_than:30d");
    let before = search(&rig, &in_inbox);
    let now = Timestamp::now();
    let s = Suggestion {
        id: Suggestion::key(SuggestionKind::SkipInbox, Some(rig.account), &sender, None),
        kind: SuggestionKind::SkipInbox,
        account: Some(rig.account),
        target: sender.clone(),
        label: None,
        label_name: None,
        reason: "You archived 9 of 9".into(),
        confidence: 0.9,
        evidence: 9,
        state: SuggestionState::Open,
        origin: SuggestionOrigin::Patterns,
        created_at: now,
        updated_at: now,
        example: None,
    };
    rig.stack.learn.upsert_suggestion(&s).unwrap();
    let (_, accepted, existing) = rig.stack.accept(&s.id, ActivitySource::Mouse).unwrap();
    assert!(matches!(accepted, Accepted::Rule(_)));
    assert_eq!(existing, ExistingMail::Offer(before));
    assert_eq!(rig.stack.apply_existing(&s.id).unwrap(), before);
    assert_eq!(search(&rig, &in_inbox), 0);
    let row = &rig.stack.snapshot(now).rule_rows[0];
    assert_eq!(row.origin, "You accepted a suggestion");
    // Undo (the note's): the rule, and the mail back in the Inbox.
    rig.stack.undo(&s.id).unwrap();
    assert!(rig.stack.learn.list_rules().unwrap().is_empty());
    assert_eq!(search(&rig, &in_inbox), before);
    let back = rig.stack.learn.list_suggestions().unwrap();
    assert_eq!(back[0].state, SuggestionState::Open);
}
