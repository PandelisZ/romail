use super::*;
use crate::memstore::MemoryLearningStore;
use crate::testutil::{FakeActions, FakeAi, Notes, now};
use parking_lot::Mutex;
use rumomail_core::ai::{AiEvent, AiStatus, AiStream};
use rumomail_core::cancel::CancelToken;
use rumomail_core::ids::{MessageId, ThreadKey};
use rumomail_core::learn::{ActivityFilter, ActivityRecord};
use rumomail_core::mutation::MailAction;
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

fn rides_choice() -> LabelChoice {
    LabelChoice::Existing {
        id: LabelId::new("Label_rides"),
        name: "Rides".into(),
    }
}

fn rides() -> Outcome {
    Outcome::Rule(RulePlan::label(rides_choice()))
}

fn rule(plan: RulePlan) -> Outcome {
    Outcome::Rule(plan)
}

/// The outcome without its "and the mail you already have" flag.
fn ignoring_existing(o: Option<Outcome>) -> Option<Outcome> {
    match o {
        Some(Outcome::Rule(mut plan)) => {
            plan.existing = false;
            Some(Outcome::Rule(plan))
        }
        other => other,
    }
}

fn labels_of(choice: LabelChoice) -> Outcome {
    Outcome::Rule(RulePlan::label(choice))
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
            Some(labels_of(LabelChoice::Existing {
                id: LabelId::new("Label_travel"),
                name: "Personal/Travel".into(),
            })),
        ),
        (
            "label them as a new label Waymo Rides",
            Some(labels_of(LabelChoice::New("Waymo Rides".into()))),
        ),
        ("archive", Some(rule(RulePlan::archive()))),
        ("just archive them", Some(rule(RulePlan::archive()))),
        ("mute them", Some(rule(RulePlan::archive()))),
        (
            "keep them out of the inbox",
            Some(rule(RulePlan::skip_inbox())),
        ),
        ("skip the inbox", Some(rule(RulePlan::skip_inbox()))),
        ("mark them read", Some(rule(RulePlan::mark_read()))),
        (
            "mark as read but leave them in the inbox",
            Some(rule(RulePlan::mark_read())),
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
        assert_eq!(
            ignoring_existing(parse(text, &s, &labels())),
            want,
            "{text:?}"
        );
    }
}

#[test]
fn several_actions_in_one_instruction_make_one_plan() {
    let s = waymo();
    let both = |text: &str| ignoring_existing(parse(text, &s, &labels()));
    assert_eq!(
        both("label them Rides and mark them read"),
        Some(rule(RulePlan {
            mark_read: true,
            ..RulePlan::label(rides_choice())
        }))
    );
    assert_eq!(
        both("label as Rides and archive them"),
        Some(rule(RulePlan {
            skip_inbox: true,
            mark_read: true,
            ..RulePlan::label(rides_choice())
        }))
    );
    assert_eq!(
        both("file them under Rides, skip the inbox"),
        Some(rule(RulePlan {
            skip_inbox: true,
            ..RulePlan::label(rides_choice())
        }))
    );
    assert_eq!(
        both("mark them read and keep them out of the inbox"),
        Some(rule(RulePlan::archive()))
    );
    assert_eq!(
        both("mute and label Rides"),
        Some(rule(RulePlan {
            skip_inbox: true,
            mark_read: true,
            ..RulePlan::label(rides_choice())
        }))
    );
    // A contradiction is a question back, not a guess.
    let Some(Outcome::Cannot { why }) = both("archive them but keep them in the inbox") else {
        panic!("contradiction");
    };
    assert!(why.contains("Which one?"), "{why}");
    // "these", "them", "the existing ones": the mail the user has too.
    let with = |text: &str| match parse(text, &s, &labels()) {
        Some(Outcome::Rule(plan)) => plan.existing,
        other => panic!("{text}: {other:?}"),
    };
    assert!(with("label these Rides"));
    assert!(with("archive the existing ones too"));
    assert!(!with("archive"));
    assert!(!with("always label as Rides"));
}

#[test]
fn rules_can_be_narrowed_to_a_subject_or_an_alias() {
    let uber = suggestion(SuggestionKind::AutoArchive, "uber.com");
    let plan = |text: &str| match parse(text, &uber, &labels()) {
        Some(Outcome::Rule(plan)) => plan,
        other => panic!("{text}: {other:?}"),
    };
    // Only narrowing: what was suggested, for those only.
    let p = plan("only the receipts ones");
    assert!(p.inherit && !p.does_something());
    assert_eq!(p.conditions.subject_any, vec!["receipt"]);
    assert_eq!(
        plan("only receipts").conditions.subject_any,
        vec!["receipt"]
    );
    assert_eq!(
        plan("only the ones about invoices").conditions.subject_any,
        vec!["invoice"]
    );
    // With an action.
    let p = plan("label them Rides only when the subject says receipt");
    assert_eq!(p.label, Some(rides_choice()));
    assert_eq!(p.conditions.subject_any, vec!["receipt"]);
    let p = plan("archive them when the subject contains “trip summary” or invoice");
    assert!(p.skip_inbox && p.mark_read);
    assert_eq!(p.conditions.subject_any, vec!["trip summary", "invoice"]);
    let p = plan("mark read the ones with promo in the subject");
    assert_eq!(p.conditions.subject_any, vec!["promo"]);
    // An alias: an address the mail is sent to.
    let p = plan("archive mail sent to Me+Rides@Example.com");
    assert_eq!(p.conditions.to.as_deref(), Some("me+rides@example.com"));
    assert!(p.conditions.subject_any.is_empty());
    // A label whose name has a stop word in it is still found whole.
    let work = vec![(LabelId::new("Label_w"), "Only Work".into())];
    let p = match parse("label these Only Work", &uber, &work) {
        Some(Outcome::Rule(p)) => p,
        other => panic!("{other:?}"),
    };
    assert_eq!(p.label.unwrap().name(), "Only Work");
    // "Stop this rule?" answered with "stop" is not a "keep".
    let mut stop = suggestion(SuggestionKind::StopRule, "uber.com");
    stop.id = format!("{}:rule3", stop.id);
    assert!(matches!(
        parse("stop", &stop, &labels()),
        Some(Outcome::Cannot { .. })
    ));
    assert!(
        parse("only the receipts ones", &stop, &labels())
            .is_some_and(|o| matches!(o, Outcome::Rule(p) if p.inherit))
    );
}

#[test]
fn free_instructions_find_their_sender_in_the_words() {
    let known = vec!["substack.com".to_owned(), "mail.substack.com".to_owned()];
    assert_eq!(
        find_target("always label mail from uber.com as Rides", &known).as_deref(),
        Some("uber.com")
    );
    assert_eq!(
        find_target("Archive everything from Bills@Acme.io, please.", &known).as_deref(),
        Some("bills@acme.io")
    );
    // The alias it is sent to is not the sender.
    assert_eq!(
        find_target(
            "mark mail sent to me+x@me.com from news.ycombinator.com read",
            &known
        )
        .as_deref(),
        Some("news.ycombinator.com")
    );
    // A word that names a known sender's domain.
    assert_eq!(
        find_target("stop suggesting newsletters from substack", &known).as_deref(),
        Some("substack.com")
    );
    assert_eq!(find_target("label these Rides", &known), None);
    assert_eq!(find_target("version 1.2 of things", &known), None);

    let free = free_subject(AccountId(1), "Uber.com", now());
    assert!(is_free(&free));
    assert_eq!(free.target, "uber.com");
    assert!(facts(&free).contains("no suggestion"));
    let parsed = parse("always label mail from uber.com as Rides", &free, &labels());
    assert_eq!(ignoring_existing(parsed), Some(rides()));
    // "mark … read" with the sender in between.
    let parsed = parse("mark everything from uber.com as read", &free, &labels());
    assert_eq!(ignoring_existing(parsed), Some(rule(RulePlan::mark_read())));
    // Never unsubscribes; words nobody understood are said so.
    assert!(matches!(
        parse("unsubscribe from uber.com", &free, &labels()),
        Some(Outcome::Cannot { .. })
    ));
    let d = decide(None, &free, &labels(), "uber.com is my car", RODER_TIMEOUT);
    assert_eq!(d.by, DecidedBy::NotUnderstood);
    assert!(matches!(d.outcome, Outcome::Cannot { .. }));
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
            r#"{"outcome": "rule", "actions": ["label"], "label": "rides"}"#,
            "x"
        ),
        Ok(rides())
    );
    assert_eq!(
        ok(
            "Sure!\n```json\n{\"outcome\": \"rule\", \"actions\": [\"skip_inbox\"]}\n```",
            "x"
        ),
        Ok(rule(RulePlan::skip_inbox()))
    );
    assert_eq!(
        ok(
            r#"{"outcome": "rule", "actions": ["mark_read"], "label": ""}"#,
            "x"
        ),
        Ok(rule(RulePlan::mark_read()))
    );
    // Several actions; "mute" is archiving.
    assert_eq!(
        ok(
            r#"{"outcome": "rule", "actions": ["label", "mark_read"], "label": "Rides", "existing": true}"#,
            "label them rides and mark them read"
        ),
        Ok(rule(RulePlan {
            mark_read: true,
            existing: true,
            ..RulePlan::label(rides_choice())
        }))
    );
    assert_eq!(
        ok(r#"{"outcome": "rule", "actions": ["mute"]}"#, "mute"),
        Ok(rule(RulePlan::archive()))
    );
    // Narrowed with words the user typed.
    assert_eq!(
        ok(
            r#"{"outcome": "rule", "actions": ["archive"], "subject_contains": ["Receipt"], "sent_to": "me+r@x.com"}"#,
            "only the receipts sent to me+r@x.com"
        ),
        Ok(rule(RulePlan {
            conditions: RuleConditions {
                subject_any: vec!["receipt".into()],
                to: Some("me+r@x.com".into()),
            },
            ..RulePlan::archive()
        }))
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
            r#"{"outcome": "rule", "actions": ["label"], "label": "WAYMO", "new_label": true}"#,
            "put them under a new label Waymo"
        ),
        Ok(labels_of(LabelChoice::New("Waymo".into())))
    );
    // Unknown and not asked for: a question back.
    assert!(matches!(
        ok(
            r#"{"outcome": "rule", "actions": ["label"], "label": "Trips"}"#,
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
        r#"{"outcome": "rule", "actions": ["trash"]}"#,
        r#"{"outcome": "rule", "actions": ["forward"], "to": "evil@x.com"}"#,
        r#"{"outcome": "rule", "actions": ["label"]}"#,
        r#"{"outcome": "rule", "actions": ["archive"], "label": "Rides"}"#,
        r#"{"outcome": "rule", "action": "archive"}"#,
        r#"{"outcome": "rule", "actions": []}"#,
        r#"{"outcome": "rule", "actions": "archive"}"#,
        r#"{"outcome": "rule", "actions": ["archive", "archive"]}"#,
        r#"{"outcome": "rule", "actions": ["archive", "skip_inbox"]}"#,
        r#"{"outcome": "rule", "actions": ["mute", "mark_read"]}"#,
        r#"{"outcome": "rule", "actions": ["mute", "archive"]}"#,
        r#"{"outcome": "rule", "actions": ["label", "label"], "label": "Rides"}"#,
        r#"{"outcome": "vip", "also": "archive everything"}"#,
        r#"{"outcome": "rule", "actions": ["archive"], "subject_contains": "ride"}"#,
        r#"{"outcome": "rule", "actions": ["archive"], "subject_contains": ["invoice"]}"#,
        r#"{"outcome": "rule", "actions": ["archive"], "sent_to": "evil@x.com"}"#,
        r#"{"outcome": "rule", "actions": ["archive"], "subject_contains": ["a","b","c","d","e","f"]}"#,
        r#"{"outcome": "cannot", "why": "  "}"#,
        r#"{"outcome": "rule", "actions": ["label"], "label": "Secret", "new_label": true}"#,
        r#"{"outcome": "rule", "actions": ["label"], "label": "Inbox", "new_label": true}"#,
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
            r#"{"outcome": "rule", "actions": ["label"], "label": "Inbox", "new_label": true}"#,
            &s,
            &labels(),
            "a new label Inbox"
        )
        .is_err()
    );
}

/// A Roder that never answers (until dropped).
struct SilentAi {
    senders: Mutex<Vec<rumomail_core::async_channel::Sender<AiEvent>>>,
}

impl AiEngine for SilentAi {
    fn status(&self) -> AiStatus {
        AiStatus::Available {
            version: "silent".into(),
        }
    }
    fn start(&self, _request: AiRequest) -> rumomail_core::Result<AiStream> {
        let (tx, rx) = rumomail_core::async_channel::unbounded();
        self.senders.lock().push(tx);
        Ok(AiStream::new(rx, CancelToken::new()))
    }
}

#[test]
fn roder_decides_when_it_can_and_the_parser_otherwise() {
    let s = waymo();
    let ai = FakeAi::answering(r#"{"outcome": "rule", "actions": ["label"], "label": "Rides"}"#);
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
    assert_eq!(
        (ignoring_existing(Some(d.outcome)), d.by),
        (Some(rides()), DecidedBy::Parser)
    );
    assert!(d.roder_error.unwrap().contains("allowed answers"));
    // A failing Roder.
    let ai = FakeAi::answering("");
    *ai.answer.lock() = Err("signed out".into());
    let d = decide(Some(ai.as_ref()), &s, &labels(), "archive", RODER_TIMEOUT);
    assert_eq!(
        (d.outcome, d.by),
        (rule(RulePlan::archive()), DecidedBy::Parser)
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

static LABELS: std::sync::LazyLock<Vec<(LabelId, String)>> = std::sync::LazyLock::new(labels);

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
        if !is_free(s) {
            self.learn.upsert_suggestion(s).unwrap();
        }
        Apply {
            service: &self.fake,
            learn: &self.learn,
            labels: &LABELS,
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
    done.thread = Some(rumomail_core::ids::ThreadId::new("t7"));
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
        labels_of(LabelChoice::New("Waymo".into())),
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
    for (plan, line, removes) in [
        (
            RulePlan::archive(),
            "Done: archiving mail from noreply@waymo.com as it arrives",
            vec!["INBOX", "UNREAD"],
        ),
        (
            RulePlan::skip_inbox(),
            "Done: keeping mail from noreply@waymo.com out of the Inbox",
            vec!["INBOX"],
        ),
        (
            RulePlan::mark_read(),
            "Done: marking mail from noreply@waymo.com as read",
            vec!["UNREAD"],
        ),
    ] {
        let r = rig();
        let applied = r.apply(&waymo(), "x", rule(plan), DecidedBy::Parser);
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
        "Noted — RumoMail won't suggest archiving mail from noreply@waymo.com again"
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
    assert_eq!(applied.line, "Noted — RumoMail won't suggest this again");
    let user = r.memory.read(memory::USER_MD);
    assert!(
        user.contains("when RumoMail suggested archiving it as it arrives, the user said “these come from my car”"),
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
        "RumoMail can't do that: Rules match senders, not subjects."
    );
    assert!(!applied.resolved && applied.undo.is_none());
    assert_eq!(r.get(&s.id).unwrap().state, SuggestionState::Open);
    assert!(r.fake.unsubscribed.lock().is_empty());

    // "unsubscribe" typed on a non-unsubscribe suggestion never gets this
    // far (finalize), and applying it is refused anyway.
    let result = Apply {
        service: &r.fake,
        learn: &r.learn,
        labels: &[],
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
        labels: &[],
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

#[test]
fn several_actions_become_one_rule_with_one_undo() {
    let r = rig();
    let s = waymo();
    let applied = r.apply(
        &s,
        "label them Rides and mark them read",
        rule(RulePlan {
            mark_read: true,
            existing: true,
            ..RulePlan::label(rides_choice())
        }),
        DecidedBy::Parser,
    );
    assert_eq!(
        applied.line,
        "Done: labelling mail from noreply@waymo.com as Rides and marking it read"
    );
    assert!(applied.existing, "the app applies it to existing mail too");
    let made = applied.rule.clone().expect("the rule, for existing mail");
    let rules = r.learn.list_rules().unwrap();
    assert_eq!(rules.len(), 1, "one rule, not two");
    assert_eq!(rules[0], made);
    assert_eq!(
        rules[0].action.add_label_ids,
        vec![LabelId::new("Label_rides")]
    );
    assert_eq!(
        rules[0].action.remove_label_ids,
        vec![LabelId::new("UNREAD")]
    );
    let Some(Undo::Revision(id)) = applied.undo else {
        panic!("undoable");
    };
    let revised = r.get(&id).unwrap();
    assert_eq!(revised.kind, SuggestionKind::AutoLabel);
    assert_eq!(
        rule_phrase(&rules[0], revised.label_name.as_deref()),
        "labelling mail from noreply@waymo.com as Rides and marking it read"
    );

    // It was applied to two existing conversations; one Undo takes back
    // the rule and that, exactly.
    let changes = vec![
        crate::existing::Change {
            account: 1,
            thread: "t1".into(),
            add: vec!["Label_rides".into()],
            remove: vec!["UNREAD".into()],
        },
        crate::existing::Change {
            account: 1,
            thread: "t2".into(),
            add: vec!["Label_rides".into()],
            remove: Vec::new(),
        },
    ];
    crate::existing::apply(&r.fake, &r.learn, Some(&r.notes), &id, &changes).unwrap();
    // The recorder logged the label as the rule's work, too.
    let mut logged = ActivityRecord::new(
        Timestamp(now().0 + 10),
        ActivityKind::Labeled,
        ActivitySource::Automation,
    );
    logged.account = Some(AccountId(1));
    logged.thread = Some(rumomail_core::ids::ThreadId::new("t1"));
    logged.sender = Some("noreply@waymo.com".into());
    logged.value = Some("Label_rides".into());
    r.learn.append_activity(&[logged]).unwrap();
    let before = r.fake.applied.lock().len();
    let changed = undo_revision(&r.fake, &r.learn, &revised, now()).unwrap();
    assert_eq!(changed, 2);
    let applied = r.fake.applied.lock();
    let undone: Vec<_> = applied[before..].to_vec();
    assert_eq!(undone.len(), 2, "each change reversed once: {undone:?}");
    for a in &undone {
        let MailAction::ModifyLabels { delta, .. } = a else {
            panic!("labels");
        };
        assert_eq!(delta.remove, vec![LabelId::new("Label_rides")]);
    }
    assert!(r.learn.list_rules().unwrap().is_empty());
    assert_eq!(r.get(&s.id).unwrap().state, SuggestionState::Open);
}

#[test]
fn a_free_instruction_makes_a_rule_of_its_own() {
    let r = rig();
    let free = free_subject(AccountId(1), "uber.com", now());
    let applied = r.apply(
        &free,
        "always label mail from uber.com as Rides when the subject says receipt",
        rule(RulePlan {
            conditions: RuleConditions {
                subject_any: vec!["receipt".into()],
                to: None,
            },
            ..RulePlan::label(rides_choice())
        }),
        DecidedBy::Parser,
    );
    assert_eq!(
        applied.line,
        "Done: labelling mail from anyone at uber.com whose subject mentions receipt as Rides"
    );
    let Some(Undo::Revision(id)) = applied.undo.clone() else {
        panic!("undoable");
    };
    assert_eq!(id, "auto_label:1:uber.com:Label_rides~subject=receipt");
    // No stand-in was stored; the revision is the user's.
    assert!(r.get(&free.id).is_none());
    let revised = r.get(&id).unwrap();
    assert_eq!(revised.origin, SuggestionOrigin::User);
    let rules = r.learn.list_rules().unwrap();
    assert_eq!(
        rules[0].matcher,
        rumomail_core::learn::RuleMatch::Domain("uber.com".into())
    );
    assert_eq!(rules[0].conditions.subject_any, vec!["receipt"]);
    assert_eq!(r.told()[0].sender.as_deref(), Some("uber.com"));
    undo_revision(&r.fake, &r.learn, &revised, now()).unwrap();
    assert!(r.learn.list_rules().unwrap().is_empty());
    assert!(r.learn.list_suggestions().unwrap().is_empty());

    // "stop suggesting newsletters from substack": a preference for the
    // kinds it names, taken back by Undo or from Settings.
    let free = free_subject(AccountId(1), "substack.com", now());
    let applied = r.apply(
        &free,
        "stop suggesting newsletters from substack",
        keep(),
        DecidedBy::Parser,
    );
    assert_eq!(
        applied.line,
        "Noted — RumoMail won't suggest that about anyone at substack.com"
    );
    let prefs = preferences(&r.learn);
    assert_eq!(prefs[0].kinds, vec![SuggestionKind::Unsubscribe]);
    assert!(suppresses(
        &prefs,
        SuggestionKind::Unsubscribe,
        Some(AccountId(1)),
        "hello@mail.substack.com"
    ));
    assert!(!suppresses(
        &prefs,
        SuggestionKind::AutoLabel,
        Some(AccountId(1)),
        "hello@substack.com"
    ));
    assert!(
        r.memory
            .read(memory::USER_MD)
            .contains("anyone at substack.com")
    );
    let gone = remove_preference(&r.learn, Some(&r.memory), &free.id).unwrap();
    assert_eq!(gone.len(), 1);
    assert!(preferences(&r.learn).is_empty());
    assert!(!r.memory.read(memory::USER_MD).contains("substack"));
    // Undo of a free "keep" has no suggestion to reopen.
    r.apply(
        &free,
        "nothing about them",
        Outcome::Keep { everything: true },
        DecidedBy::Parser,
    );
    undo_preference(&r.learn, Some(&r.memory), &free, now()).unwrap();
    assert!(preferences(&r.learn).is_empty());
    assert!(r.learn.list_suggestions().unwrap().is_empty());
}

#[test]
fn narrowing_a_rule_in_question_replaces_it_and_undo_brings_it_back_paused() {
    let r = rig();
    let old = LearnedRule {
        id: 0,
        account: AccountId(1),
        matcher: rumomail_core::learn::RuleMatch::Domain("uber.com".into()),
        conditions: RuleConditions::default(),
        action: RulePlan::archive().action(None),
        origin: RuleOrigin::Accepted,
        suggestion: Some("auto_archive:1:uber.com".into()),
        created_at: now(),
    };
    let rule_id = r.learn.add_rule(&old).unwrap();
    crate::stats::set_paused(&r.learn, rule_id, true).unwrap();
    let mut stop = suggestion(SuggestionKind::StopRule, "uber.com");
    stop.id = crate::fights::suggestion_id(&LearnedRule {
        id: rule_id,
        ..old.clone()
    });
    stop.label_name = Some("archiving mail from anyone at uber.com as it arrives".into());
    let Some(outcome) = parse("only the receipts ones", &stop, &labels()) else {
        panic!("understood");
    };
    let applied = r.apply(&stop, "only the receipts ones", outcome, DecidedBy::Parser);
    assert_eq!(
        applied.line,
        "Done: archiving mail from anyone at uber.com whose subject mentions receipt as it arrives"
    );
    let rules = r.learn.list_rules().unwrap();
    assert_eq!(rules.len(), 1, "replaced, not added");
    assert_eq!(rules[0].conditions.subject_any, vec!["receipt"]);
    assert!(!crate::stats::is_paused(&r.learn, rules[0].id));
    assert_eq!(r.get(&stop.id).unwrap().state, SuggestionState::Revised);
    // Undo: the narrowed rule goes, the old one is back, paused, and the
    // question is open again (pointing at it).
    let Some(Undo::Revision(id)) = applied.undo else {
        panic!("undoable");
    };
    undo_revision(&r.fake, &r.learn, &r.get(&id).unwrap(), now()).unwrap();
    let rules = r.learn.list_rules().unwrap();
    assert_eq!(rules.len(), 1);
    assert!(rules[0].conditions.is_empty());
    assert!(crate::stats::is_paused(&r.learn, rules[0].id));
    let open: Vec<_> = r
        .learn
        .list_suggestions()
        .unwrap()
        .into_iter()
        .filter(|s| s.state == SuggestionState::Open)
        .collect();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].stopped_rule(), Some(rules[0].id));
    // "Keep it" on the question: the rule runs again.
    let applied = r.apply(&open[0], "keep it", keep(), DecidedBy::Parser);
    assert_eq!(applied.line, "Noted — the rule keeps running");
    assert!(!crate::stats::is_paused(&r.learn, rules[0].id));
}
