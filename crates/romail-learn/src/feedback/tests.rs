use super::*;
use crate::memstore::MemoryLearningStore;
use crate::testutil::{FakeActions, FakeAi, Notes, now};
use parking_lot::Mutex;
use romail_core::ai::{AiEvent, AiStatus, AiStream};
use romail_core::cancel::CancelToken;
use romail_core::ids::{MessageId, ThreadKey};
use romail_core::learn::{ActivityFilter, ActivityRecord};
use romail_core::mutation::MailAction;
use std::sync::Arc;

fn suggestion(kind: SuggestionKind, target: &str) -> Suggestion {
    Suggestion {
        id: Suggestion::key(kind, Some(AccountId(1)), target, None),
        kind,
        account: Some(AccountId(1)),
        target: target.into(),
        label: None,
        label_name: None,
        reason: "You ignored 13 of 13 emails from it in the last month".into(),
        confidence: 0.9,
        evidence: 13,
        state: SuggestionState::Open,
        origin: SuggestionOrigin::Patterns,
        created_at: now(),
        updated_at: now(),
        example: None,
    }
}

fn waymo() -> Suggestion {
    suggestion(SuggestionKind::AutoArchive, "noreply@waymo.com")
}

fn labels() -> Vec<(LabelId, String)> {
    vec![
        (LabelId::new("Label_rides"), "Rides".into()),
        (LabelId::new("Label_bills"), "Bills".into()),
        (LabelId::new("Label_travel"), "Personal/Travel".into()),
    ]
}

fn rides() -> Outcome {
    Outcome::Rule {
        action: RuleAction::Label,
        label: Some(LabelChoice::Existing {
            id: LabelId::new("Label_rides"),
            name: "Rides".into(),
        }),
    }
}

fn rule(action: RuleAction) -> Outcome {
    Outcome::Rule {
        action,
        label: None,
    }
}

fn keep() -> Outcome {
    Outcome::Keep { everything: false }
}

#[test]
fn the_parser_understands_the_common_phrasings() {
    let s = waymo();
    let cases: Vec<(&str, Option<Outcome>)> = vec![
        ("label these Rides instead", Some(rides())),
        ("Label them as rides", Some(rides())),
        ("label it with “Rides”, please", Some(rides())),
        ("tag as Rides", Some(rides())),
        ("put them in Rides", Some(rides())),
        ("move these to rides instead", Some(rides())),
        ("no, label them Rides", Some(rides())),
        ("don't archive, label them Rides", Some(rides())),
        (
            "file under travel",
            Some(Outcome::Rule {
                action: RuleAction::Label,
                label: Some(LabelChoice::Existing {
                    id: LabelId::new("Label_travel"),
                    name: "Personal/Travel".into(),
                }),
            }),
        ),
        (
            "label them as a new label Waymo Rides",
            Some(Outcome::Rule {
                action: RuleAction::Label,
                label: Some(LabelChoice::New("Waymo Rides".into())),
            }),
        ),
        ("archive", Some(rule(RuleAction::Archive))),
        ("just archive them", Some(rule(RuleAction::Archive))),
        (
            "keep them out of the inbox",
            Some(rule(RuleAction::SkipInbox)),
        ),
        ("skip the inbox", Some(rule(RuleAction::SkipInbox))),
        ("mark them read", Some(rule(RuleAction::MarkRead))),
        (
            "mark as read but leave them in the inbox",
            Some(rule(RuleAction::MarkRead)),
        ),
        ("keep in inbox", Some(keep())),
        ("Keep them", Some(keep())),
        ("leave them alone", Some(keep())),
        ("stop", Some(keep())),
        ("Nope, thanks", Some(keep())),
        ("no", Some(keep())),
        ("never", Some(keep())),
        ("don't archive these", Some(keep())),
        ("I don’t want that", Some(keep())),
        ("never suggest this again", Some(keep())),
        (
            "don't suggest anything about them",
            Some(Outcome::Keep { everything: true }),
        ),
        ("I read these on my phone", None),
        ("", None),
    ];
    for (text, want) in cases {
        assert_eq!(parse(text, &s, &labels()), want, "{text:?}");
    }
}

#[test]
fn the_parser_asks_about_unknown_labels_and_refuses_what_is_never_automatic() {
    let s = waymo();
    let Some(Outcome::Cannot { why }) = parse("label these Trips", &s, &labels()) else {
        panic!("an unknown label is a question back");
    };
    assert!(why.contains("no label called “Trips”"), "{why}");
    assert!(why.contains("new label Trips"), "{why}");
    let Some(Outcome::Cannot { why }) = parse("label them", &s, &labels()) else {
        panic!("which label?");
    };
    assert!(why.starts_with("Which label?"));
    // Unsubscribe is only ever the Accept of an Unsubscribe suggestion.
    let Some(Outcome::Cannot { why }) = parse("unsubscribe me", &s, &labels()) else {
        panic!("never automatic");
    };
    assert!(why.contains("never unsubscribes by itself"), "{why}");
    let mut unsub = suggestion(SuggestionKind::Unsubscribe, "news@letter.io");
    assert!(matches!(
        parse("yes unsubscribe", &unsub, &labels()),
        Some(Outcome::Cannot { .. })
    ));
    unsub.example = Some((ThreadKey::new(AccountId(1), "t1"), MessageId::new("m1")));
    assert_eq!(
        parse("yes unsubscribe", &unsub, &labels()),
        Some(Outcome::Unsubscribe)
    );
    assert_eq!(parse("don't unsubscribe", &unsub, &labels()), Some(keep()));
    // A VIP is a person, not a domain.
    assert_eq!(parse("make them a VIP", &s, &labels()), Some(Outcome::Vip));
    let domain = suggestion(SuggestionKind::SkipInbox, "waymo.com");
    assert!(matches!(
        parse("vip", &domain, &labels()),
        Some(Outcome::Cannot { .. })
    ));
}

#[test]
fn roder_answers_map_onto_the_closed_set() {
    let s = waymo();
    let ok = |raw: &str, instruction: &str| validate(raw, &s, &labels(), instruction);
    assert_eq!(
        ok(
            r#"{"outcome": "rule", "action": "label", "label": "rides"}"#,
            "x"
        ),
        Ok(rides())
    );
    assert_eq!(
        ok(
            "Sure!\n```json\n{\"outcome\": \"rule\", \"action\": \"skip_inbox\"}\n```",
            "x"
        ),
        Ok(rule(RuleAction::SkipInbox))
    );
    assert_eq!(
        ok(
            r#"{"outcome": "rule", "action": "mark_read", "label": ""}"#,
            "x"
        ),
        Ok(rule(RuleAction::MarkRead))
    );
    assert_eq!(ok(r#"{"outcome": "vip"}"#, "x"), Ok(Outcome::Vip));
    assert_eq!(ok(r#"{"outcome": "keep"}"#, "x"), Ok(keep()));
    assert_eq!(
        ok(r#"{"outcome": "keep", "everything": true}"#, "x"),
        Ok(Outcome::Keep { everything: true })
    );
    assert_eq!(
        ok(
            r#"{"outcome": "cannot", "why": "Rules match senders,\nnot subjects."}"#,
            "x"
        ),
        Ok(Outcome::Cannot {
            why: "Rules match senders, not subjects.".into()
        })
    );
    // A new label only when the user typed it; their spelling is kept.
    assert_eq!(
        ok(
            r#"{"outcome": "rule", "action": "label", "label": "WAYMO", "new_label": true}"#,
            "put them under a new label Waymo"
        ),
        Ok(Outcome::Rule {
            action: RuleAction::Label,
            label: Some(LabelChoice::New("Waymo".into())),
        })
    );
    // Unknown and not asked for: a question back.
    assert!(matches!(
        ok(
            r#"{"outcome": "rule", "action": "label", "label": "Trips"}"#,
            "x"
        ),
        Ok(Outcome::Cannot { .. })
    ));
    // Unsubscribe on a suggestion that is not one: refused.
    assert!(matches!(
        ok(r#"{"outcome": "unsubscribe"}"#, "unsubscribe"),
        Ok(Outcome::Cannot { .. })
    ));
}

#[test]
fn invalid_roder_answers_are_rejected() {
    let s = waymo();
    let bad = |raw: &str| validate(raw, &s, &labels(), "label these as Rides");
    for raw in [
        "I would archive them.",
        "{not json",
        r#"{"outcome": "delete"}"#,
        r#"{"outcome": "rule", "action": "trash"}"#,
        r#"{"outcome": "rule", "action": "forward", "to": "evil@x.com"}"#,
        r#"{"outcome": "rule", "action": "label"}"#,
        r#"{"outcome": "rule", "action": "archive", "label": "Rides"}"#,
        r#"{"outcome": "vip", "also": "archive everything"}"#,
        r#"{"outcome": "rule", "action": "archive", "subject_contains": "ride"}"#,
        r#"{"outcome": "cannot", "why": "  "}"#,
        r#"{"outcome": "rule", "action": "label", "label": "Secret", "new_label": true}"#,
        r#"{"outcome": "rule", "action": "label", "label": "Inbox", "new_label": true}"#,
        r#"[{"outcome": "vip"}]"#,
    ] {
        assert!(bad(raw).is_err(), "{raw}");
    }
    let huge = format!(
        r#"{{"outcome": "cannot", "why": "{}"}}"#,
        "x".repeat(RAW_MAX_BYTES)
    );
    assert!(bad(&huge).is_err());
    // The Inbox is not a label the user can create here.
    assert!(
        validate(
            r#"{"outcome": "rule", "action": "label", "label": "Inbox", "new_label": true}"#,
            &s,
            &labels(),
            "a new label Inbox"
        )
        .is_err()
    );
}

/// A Roder that never answers (until dropped).
struct SilentAi {
    senders: Mutex<Vec<romail_core::async_channel::Sender<AiEvent>>>,
}

impl AiEngine for SilentAi {
    fn status(&self) -> AiStatus {
        AiStatus::Available {
            version: "silent".into(),
        }
    }
    fn start(&self, _request: AiRequest) -> romail_core::Result<AiStream> {
        let (tx, rx) = romail_core::async_channel::unbounded();
        self.senders.lock().push(tx);
        Ok(AiStream::new(rx, CancelToken::new()))
    }
}

#[test]
fn roder_decides_when_it_can_and_the_parser_otherwise() {
    let s = waymo();
    let ai = FakeAi::answering(r#"{"outcome": "rule", "action": "label", "label": "Rides"}"#);
    let d = decide(
        Some(ai.as_ref()),
        &s,
        &labels(),
        "these are my rides",
        RODER_TIMEOUT,
    );
    assert_eq!(d.outcome, rides());
    assert_eq!(d.by, DecidedBy::Roder);
    // What Roder was asked: the user's words, the facts, the labels.
    let requests = ai.requests.lock();
    let AiTask::SuggestionFeedback {
        instruction,
        suggestion,
        labels: offered,
    } = &requests[0].task
    else {
        panic!("a feedback task");
    };
    assert_eq!(instruction, "these are my rides");
    assert!(suggestion.contains("sender: noreply@waymo.com"));
    assert!(suggestion.contains("kind: auto_archive"));
    assert_eq!(offered.len(), 3);
    drop(requests);

    // A refused answer: the parser reads the words instead.
    let ai = FakeAi::answering(r#"{"outcome": "archive_everything"}"#);
    let d = decide(
        Some(ai.as_ref()),
        &s,
        &labels(),
        "label these Rides",
        RODER_TIMEOUT,
    );
    assert_eq!((d.outcome, d.by), (rides(), DecidedBy::Parser));
    assert!(d.roder_error.unwrap().contains("allowed answers"));
    // A failing Roder.
    let ai = FakeAi::answering("");
    *ai.answer.lock() = Err("signed out".into());
    let d = decide(Some(ai.as_ref()), &s, &labels(), "archive", RODER_TIMEOUT);
    assert_eq!(
        (d.outcome, d.by),
        (rule(RuleAction::Archive), DecidedBy::Parser)
    );
    // A Roder that does not answer in time.
    let silent = SilentAi {
        senders: Mutex::new(Vec::new()),
    };
    let d = decide(
        Some(&silent),
        &s,
        &labels(),
        "keep them",
        Duration::from_millis(50),
    );
    assert_eq!((d.outcome, d.by), (keep(), DecidedBy::Parser));
    assert_eq!(d.roder_error.as_deref(), Some("Roder took too long"));
    // No Roder, words nobody understands: noted, honestly.
    let d = decide(None, &s, &labels(), "these come from my car", RODER_TIMEOUT);
    assert_eq!((d.outcome, d.by), (keep(), DecidedBy::NotUnderstood));
}

struct Rig {
    learn: MemoryLearningStore,
    fake: FakeActions,
    notes: Notes,
    memory: Memory,
    _dir: tempfile::TempDir,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    Rig {
        learn: MemoryLearningStore::new(),
        fake: FakeActions::default(),
        notes: Notes::default(),
        memory: Memory::new(dir.path().join("memory")),
        _dir: dir,
    }
}

impl Rig {
    fn apply(&self, s: &Suggestion, text: &str, outcome: Outcome, by: DecidedBy) -> Applied {
        self.learn.upsert_suggestion(s).unwrap();
        Apply {
            service: &self.fake,
            learn: &self.learn,
            memory: Some(&self.memory),
            sink: Some(&self.notes),
            record: true,
            source: ActivitySource::Keyboard,
            now: now(),
        }
        .apply(
            s,
            text,
            &Decision {
                outcome,
                by,
                roder_error: None,
            },
        )
        .unwrap()
    }

    fn get(&self, id: &str) -> Option<Suggestion> {
        self.learn
            .list_suggestions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
    }

    fn told(&self) -> Vec<ActivityRecord> {
        self.learn
            .list_activity(&ActivityFilter {
                kind: Some(ActivityKind::Instructed),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
    }
}

#[test]
fn a_revised_label_rule_is_applied_announced_and_undoable() {
    let r = rig();
    let s = waymo();
    let applied = r.apply(&s, "label these Rides instead", rides(), DecidedBy::Parser);
    assert_eq!(
        applied.line,
        "Done: labelling mail from noreply@waymo.com as Rides"
    );
    let Some(Undo::Revision(revised_id)) = applied.undo.clone() else {
        panic!("undoable");
    };
    assert!(applied.resolved);
    // The original is answered; the revision is the user's, accepted.
    assert_eq!(r.get(&s.id).unwrap().state, SuggestionState::Revised);
    let revised = r.get(&revised_id).unwrap();
    assert_eq!(revised.kind, SuggestionKind::AutoLabel);
    assert_eq!(revised.label, Some(LabelId::new("Label_rides")));
    assert_eq!(revised.origin, SuggestionOrigin::User);
    assert_eq!(revised.state, SuggestionState::Accepted);
    assert_eq!(revised.reason, "You asked: “label these Rides instead”");
    let rules = r.learn.list_rules().unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(
        rules[0].action.add_label_ids,
        vec![LabelId::new("Label_rides")]
    );
    assert!(
        rules[0].action.remove_label_ids.is_empty(),
        "nothing archived"
    );
    assert_eq!(rules[0].suggestion.as_deref(), Some(revised_id.as_str()));
    assert!(r.fake.applied.lock().is_empty(), "existing mail untouched");
    // Announced (like an automation) until undone.
    let all = r.learn.list_suggestions().unwrap();
    let shown = crate::suggest::recent_automations(&all, now(), 7);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].id, revised_id);
    assert!(crate::suggest::open_for_display(&all).is_empty());
    // The heartbeat would not suggest the original again.
    assert!(
        !r.get(&s.id)
            .unwrap()
            .may_resurface(Timestamp(now().0 + 400 * 86_400_000))
    );
    // Recorded: the user's words, the sender; never mail content.
    let told = r.told();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].value.as_deref(), Some("label these Rides instead"));
    assert_eq!(told[0].sender.as_deref(), Some("noreply@waymo.com"));
    assert_eq!(told[0].source, ActivitySource::Keyboard);

    // The rule labelled one conversation since; Undo takes the label off
    // it, removes the rule and reopens the original.
    let mut done = ActivityRecord::new(
        Timestamp(now().0 + 1_000),
        ActivityKind::Labeled,
        ActivitySource::Automation,
    );
    done.account = Some(AccountId(1));
    done.thread = Some(romail_core::ids::ThreadId::new("t7"));
    done.sender = Some("noreply@waymo.com".into());
    done.value = Some("Label_rides".into());
    r.learn.append_activity(&[done]).unwrap();
    let changed = undo_revision(&r.fake, &r.learn, &revised, now()).unwrap();
    assert_eq!(changed, 1);
    let MailAction::ModifyLabels { delta, .. } = &r.fake.applied.lock()[0] else {
        panic!("label removal");
    };
    assert_eq!(delta.remove, vec![LabelId::new("Label_rides")]);
    assert!(r.learn.list_rules().unwrap().is_empty());
    assert!(r.get(&revised_id).is_none());
    assert_eq!(r.get(&s.id).unwrap().state, SuggestionState::Open);
}

#[test]
fn a_new_label_is_created_only_when_asked_and_stop_keeps_the_original_answered() {
    let r = rig();
    let s = waymo();
    let applied = r.apply(
        &s,
        "new label Waymo",
        Outcome::Rule {
            action: RuleAction::Label,
            label: Some(LabelChoice::New("Waymo".into())),
        },
        DecidedBy::Parser,
    );
    assert_eq!(*r.fake.labels_created.lock(), vec!["Waymo".to_owned()]);
    assert_eq!(
        applied.line,
        "Done: labelling mail from noreply@waymo.com as Waymo"
    );
    let Some(Undo::Revision(id)) = applied.undo else {
        panic!("undoable");
    };
    let revised = r.get(&id).unwrap();
    assert_eq!(revised.label, Some(LabelId::new("Label_new_1")));
    stop_revision(&r.fake, &r.learn, &revised, now()).unwrap();
    assert!(r.learn.list_rules().unwrap().is_empty());
    assert_eq!(r.get(&id).unwrap().state, SuggestionState::Dismissed);
    assert_eq!(r.get(&s.id).unwrap().state, SuggestionState::Revised);
}

#[test]
fn other_rules_and_vip_are_applied_directly_and_undone() {
    for (action, line, removes) in [
        (
            RuleAction::Archive,
            "Done: archiving mail from noreply@waymo.com as it arrives",
            vec!["INBOX", "UNREAD"],
        ),
        (
            RuleAction::SkipInbox,
            "Done: keeping mail from noreply@waymo.com out of the Inbox",
            vec!["INBOX"],
        ),
        (
            RuleAction::MarkRead,
            "Done: marking mail from noreply@waymo.com as read",
            vec!["UNREAD"],
        ),
    ] {
        let r = rig();
        let applied = r.apply(&waymo(), "x", rule(action), DecidedBy::Parser);
        assert_eq!(applied.line, line);
        let rules = r.learn.list_rules().unwrap();
        let ids: Vec<&str> = rules[0]
            .action
            .remove_label_ids
            .iter()
            .map(LabelId::as_str)
            .collect();
        assert_eq!(ids, removes);
    }
    let r = rig();
    let s = suggestion(SuggestionKind::SkipInbox, "sam@client.com");
    let applied = r.apply(&s, "make sam a vip", Outcome::Vip, DecidedBy::Roder);
    assert_eq!(applied.line, "Done: sam@client.com is a VIP");
    assert_eq!(
        *r.fake.vips.lock(),
        vec![("sam@client.com".to_owned(), true)]
    );
    let Some(Undo::Revision(id)) = applied.undo else {
        panic!("undoable");
    };
    undo_revision(&r.fake, &r.learn, &r.get(&id).unwrap(), now()).unwrap();
    assert_eq!(r.fake.vips.lock()[1], ("sam@client.com".to_owned(), false));
    assert_eq!(r.get(&s.id).unwrap().state, SuggestionState::Open);
}

#[test]
fn keep_dismisses_and_writes_a_lasting_preference() {
    let r = rig();
    let s = waymo();
    let applied = r.apply(&s, "keep them in the inbox", keep(), DecidedBy::Parser);
    assert_eq!(
        applied.line,
        "Noted — Romail won't suggest archiving mail from noreply@waymo.com again"
    );
    assert_eq!(r.get(&s.id).unwrap().state, SuggestionState::Dismissed);
    assert!(r.learn.list_rules().unwrap().is_empty());
    let prefs = preferences(&r.learn);
    assert_eq!(prefs.len(), 1);
    // Leaving the Inbox is one family: no archive, skip or mark-read.
    for kind in [
        SuggestionKind::AutoArchive,
        SuggestionKind::SkipInbox,
        SuggestionKind::MarkRead,
    ] {
        assert!(suppresses(
            &prefs,
            kind,
            Some(AccountId(1)),
            "NoReply@waymo.com"
        ));
    }
    assert!(!suppresses(
        &prefs,
        SuggestionKind::AutoLabel,
        Some(AccountId(1)),
        "noreply@waymo.com"
    ));
    assert!(!suppresses(
        &prefs,
        SuggestionKind::AutoArchive,
        Some(AccountId(1)),
        "other@waymo.com"
    ));
    // USER.md says so, for the briefings and the assistant.
    let user = r.memory.read(memory::USER_MD);
    assert!(
        user.contains(
            "- noreply@waymo.com: don't suggest archiving it as it arrives; the user said “keep them in the inbox”"
        ),
        "{user}"
    );
    assert_eq!(r.told().len(), 1);

    // Undo: preference and line gone, the suggestion back.
    undo_preference(&r.learn, Some(&r.memory), &s, now()).unwrap();
    assert!(preferences(&r.learn).is_empty());
    assert!(!r.memory.read(memory::USER_MD).contains("noreply@waymo.com"));
    assert_eq!(r.get(&s.id).unwrap().state, SuggestionState::Open);
}

#[test]
fn words_nobody_understood_are_noted_honestly() {
    let r = rig();
    let s = waymo();
    let applied = r.apply(
        &s,
        "these come from my car",
        keep(),
        DecidedBy::NotUnderstood,
    );
    assert_eq!(applied.line, "Noted — Romail won't suggest this again");
    let user = r.memory.read(memory::USER_MD);
    assert!(
        user.contains("when Romail suggested archiving it as it arrives, the user said “these come from my car”"),
        "{user}"
    );
    // "Everything" covers every kind, for the whole domain.
    let r = rig();
    let domain = suggestion(SuggestionKind::SkipInbox, "waymo.com");
    let applied = r.apply(
        &domain,
        "nothing about them",
        Outcome::Keep { everything: true },
        DecidedBy::Parser,
    );
    assert_eq!(
        applied.line,
        "Noted — no more suggestions about anyone at waymo.com"
    );
    let prefs = preferences(&r.learn);
    assert!(suppresses(
        &prefs,
        SuggestionKind::Vip,
        Some(AccountId(1)),
        "a@mail.waymo.com"
    ));
}

#[test]
fn cannot_keeps_the_suggestion_and_unsubscribe_is_only_accept() {
    let r = rig();
    let s = waymo();
    let applied = r.apply(
        &s,
        "only the ride receipts",
        Outcome::Cannot {
            why: "Rules match senders, not subjects.".into(),
        },
        DecidedBy::Roder,
    );
    assert_eq!(
        applied.line,
        "Romail can't do that: Rules match senders, not subjects."
    );
    assert!(!applied.resolved && applied.undo.is_none());
    assert_eq!(r.get(&s.id).unwrap().state, SuggestionState::Open);
    assert!(r.fake.unsubscribed.lock().is_empty());

    // "unsubscribe" typed on a non-unsubscribe suggestion never gets this
    // far (finalize), and applying it is refused anyway.
    let result = Apply {
        service: &r.fake,
        learn: &r.learn,
        memory: None,
        sink: None,
        record: false,
        source: ActivitySource::Mouse,
        now: now(),
    }
    .apply(
        &s,
        "unsubscribe",
        &Decision {
            outcome: Outcome::Unsubscribe,
            by: DecidedBy::Roder,
            roder_error: None,
        },
    );
    assert!(result.is_err());
    assert!(r.fake.unsubscribed.lock().is_empty(), "never automatic");

    // On an Unsubscribe suggestion it is exactly its Accept.
    let mut unsub = suggestion(SuggestionKind::Unsubscribe, "news@letter.io");
    unsub.example = Some((ThreadKey::new(AccountId(1), "t9"), MessageId::new("m9")));
    let applied = r.apply(
        &unsub,
        "yes, unsubscribe",
        Outcome::Unsubscribe,
        DecidedBy::Parser,
    );
    assert_eq!(applied.line, "Done: unsubscribed from news@letter.io");
    assert_eq!(r.fake.unsubscribed.lock().len(), 1);
    assert_eq!(r.get(&unsub.id).unwrap().state, SuggestionState::Accepted);
    assert_eq!(r.notes.0.lock()[0].kind, ActivityKind::Unsubscribed);
}

#[test]
fn recording_off_writes_no_activity() {
    let learn = MemoryLearningStore::new();
    let fake = FakeActions::default();
    let s = waymo();
    learn.upsert_suggestion(&s).unwrap();
    Apply {
        service: &fake,
        learn: &learn,
        memory: None,
        sink: None,
        record: false,
        source: ActivitySource::Mouse,
        now: now(),
    }
    .apply(
        &s,
        "keep them",
        &Decision {
            outcome: keep(),
            by: DecidedBy::Parser,
            roder_error: None,
        },
    )
    .unwrap();
    assert!(
        learn
            .list_activity(&ActivityFilter {
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .is_empty()
    );
    // The preference is the user's instruction, kept regardless.
    assert_eq!(preferences(&learn).len(), 1);
}

#[test]
fn an_arc_engine_works_too() {
    let ai: Arc<dyn AiEngine> = FakeAi::answering(r#"{"outcome": "vip"}"#);
    let d = decide(Some(ai.as_ref()), &waymo(), &[], "vip", RODER_TIMEOUT);
    assert_eq!(d.outcome, Outcome::Vip);
}
