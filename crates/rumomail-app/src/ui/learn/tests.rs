//! The heartbeat timer on the test executor's clock: active hours, the
//! interval, deferral while typing, the missed nightly pass; and the
//! source of UI actions.

use super::*;
use crate::demo::DemoProvider;
use chrono::{Local, NaiveDate, TimeZone};
use gpui::TestAppContext;
use parking_lot::RwLock;
use rumomail_core::config::{AppConfig, Paths};
use rumomail_learn::heartbeat::STATE_LAST_DEEP;
use rumomail_store::SqliteStore;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Rig {
    hub: Entity<LearnHub>,
    stack: Arc<LearningStack>,
    notes: Arc<AtomicUsize>,
    _dir: tempfile::TempDir,
}

/// Local wall-clock time on 2026-12-20.
fn local(h: u32, m: u32) -> Timestamp {
    let t = NaiveDate::from_ymd_opt(2026, 12, 20)
        .unwrap()
        .and_hms_opt(h, m, 0)
        .unwrap();
    Timestamp(
        Local
            .from_local_datetime(&t)
            .earliest()
            .unwrap()
            .timestamp_millis(),
    )
}

/// A learning stack on an in-memory store, the hub driven by a clock that
/// starts at `start` and follows the test executor.
fn rig(cx: &mut TestAppContext, start: Timestamp, deep_done: bool) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    {
        use rumomail_core::store::MailStore as _;
        store
            .insert_account(&rumomail_core::model::NewAccount::gmail_api(
                "me@example.com",
                "Me",
            ))
            .unwrap();
    }
    let config = AppConfig {
        paths: Paths::at(dir.path()),
        ..AppConfig::default()
    };
    let shared = Arc::new(RwLock::new(config));
    let demo = DemoProvider::empty();
    let stack = Arc::new(LearningStack::new(
        store.clone(),
        store.clone(),
        demo.service(),
        None,
        shared,
        None,
        Arc::new(|| false),
    ));
    if deep_done {
        let day = schedule::deep_day(schedule::local(start));
        stack
            .learn
            .set_learn_state(STATE_LAST_DEEP, &day.format("%Y-%m-%d").to_string())
            .unwrap();
    }
    let notes = Arc::new(AtomicUsize::new(0));
    let counted = notes.clone();
    let origin = cx.executor().now();
    let executor = cx.executor();
    let hub = cx.update(|cx| {
        install(
            LearnDeps {
                stack: stack.clone(),
                notify: Arc::new(move |_| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    true
                }),
                clock: Arc::new(move || {
                    let elapsed = executor.now().saturating_duration_since(origin);
                    Timestamp(start.0 + elapsed.as_millis() as i64)
                }),
                launch_delay: schedule::LAUNCH_DELAY,
            },
            cx,
        )
    });
    Rig {
        hub,
        stack,
        notes,
        _dir: dir,
    }
}

fn all() -> rumomail_core::learn::ActivityFilter {
    rumomail_core::learn::ActivityFilter {
        limit: 1_000,
        ..Default::default()
    }
}

fn beats(cx: &mut TestAppContext, rig: &Rig) -> usize {
    cx.run_until_parked();
    rig.hub.read_with(cx, |hub, _| hub.beats)
}

fn advance(cx: &mut TestAppContext, by: Duration) {
    cx.executor().advance_clock(by);
    cx.run_until_parked();
}

#[gpui::test]
fn beats_after_the_launch_delay_and_then_every_thirty_minutes(cx: &mut TestAppContext) {
    let rig = rig(cx, local(9, 0), true);
    assert_eq!(beats(cx, &rig), 0, "nothing at launch");
    advance(cx, schedule::LAUNCH_DELAY + Duration::from_secs(1));
    assert_eq!(beats(cx, &rig), 1);
    advance(cx, Duration::from_secs(29 * 60));
    assert_eq!(beats(cx, &rig), 1, "not before the interval");
    advance(cx, Duration::from_secs(2 * 60));
    assert_eq!(beats(cx, &rig), 2);
    let runs = rig.stack.learn.list_runs(10).unwrap();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|r| !r.deep), "the nightly pass was done");
    assert_eq!(
        rig.notes.load(Ordering::SeqCst),
        0,
        "no Roder, nothing to say"
    );
}

#[gpui::test]
fn no_beats_outside_the_active_hours(cx: &mut TestAppContext) {
    let rig = rig(cx, local(23, 10), true);
    advance(cx, schedule::LAUNCH_DELAY + Duration::from_secs(1));
    assert_eq!(beats(cx, &rig), 0, "23:11 is outside 07:00-23:00");
    // Through the night in the driver's longest sleeps.
    for _ in 0..31 {
        advance(cx, MAX_WAIT);
    }
    // 23:10 + 90 s + 7 h 45 min = 06:56.
    assert_eq!(beats(cx, &rig), 0);
    advance(cx, Duration::from_secs(5 * 60));
    assert_eq!(beats(cx, &rig), 1, "07:00");
}

#[gpui::test]
fn a_missed_nightly_pass_runs_at_the_next_launch_even_at_night(cx: &mut TestAppContext) {
    let rig = rig(cx, local(23, 30), false);
    advance(cx, schedule::LAUNCH_DELAY + Duration::from_secs(1));
    assert_eq!(beats(cx, &rig), 1);
    let runs = rig.stack.learn.list_runs(10).unwrap();
    assert!(runs[0].deep, "the owed deep pass");
    assert!(
        rig.stack
            .learn
            .learn_state(STATE_LAST_DEEP)
            .unwrap()
            .is_some()
    );
    // The diary has its entry.
    let log = rig
        .stack
        .memory
        .read(rumomail_learn::memory::HEARTBEAT_LOG_MD);
    assert!(log.contains("— nightly"), "{log}");
}

#[gpui::test]
fn typing_defers_the_beat(cx: &mut TestAppContext) {
    let rig = rig(cx, local(10, 0), true);
    // A key just before the beat is due.
    advance(cx, schedule::LAUNCH_DELAY - Duration::from_secs(5));
    cx.update(|cx| {
        let now = cx.background_executor().now();
        cx.global_mut::<Learning>().last_key = Some(now);
    });
    advance(cx, Duration::from_secs(10));
    assert_eq!(beats(cx, &rig), 0, "the user is typing");
    advance(cx, schedule::TYPING_QUIET);
    assert_eq!(beats(cx, &rig), 1, "after the keyboard went quiet");
}

#[gpui::test]
fn a_recent_key_makes_the_action_a_keyboard_action(cx: &mut TestAppContext) {
    let _rig = rig(cx, local(10, 0), true);
    cx.update(|cx| assert_eq!(source(cx), ActivitySource::Mouse));
    cx.update(|cx| {
        let now = cx.background_executor().now();
        cx.global_mut::<Learning>().last_key = Some(now);
        assert_eq!(source(cx), ActivitySource::Keyboard);
    });
    advance(cx, KEYBOARD_WINDOW + Duration::from_millis(1));
    cx.update(|cx| assert_eq!(source(cx), ActivitySource::Mouse));
}

#[gpui::test]
fn dwell_time_is_recorded_when_the_reader_moves_on(cx: &mut TestAppContext) {
    let rig = rig(cx, local(10, 0), true);
    let a = ThreadKey::new(rumomail_core::AccountId(1), "a");
    let b = ThreadKey::new(rumomail_core::AccountId(1), "b");
    cx.update(|cx| viewing(Some(&a), cx));
    advance(cx, Duration::from_secs(42));
    cx.update(|cx| viewing(Some(&a), cx)); // a re-render: still the same look
    advance(cx, Duration::from_secs(3));
    cx.update(|cx| viewing(Some(&b), cx));
    // A glance shorter than MIN_DWELL is not recorded.
    advance(cx, Duration::from_millis(100));
    cx.update(|cx| viewing(None, cx));
    rig.stack.recorder.flush();
    let rows = rig.stack.learn.list_activity(&all()).unwrap();
    // The store has no such conversation, so the row is unenriched but
    // kept with its thread and dwell.
    let seen: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == ActivityKind::Seen)
        .collect();
    assert_eq!(seen.len(), 1, "{rows:?}");
    assert_eq!(seen[0].dwell_ms(), Some(45_000));
    assert_eq!(seen[0].thread.as_ref().map(|t| t.as_str()), Some("a"));
}

#[gpui::test]
fn mailbox_actions_are_recorded_with_their_source(cx: &mut TestAppContext) {
    use rumomail_core::query::{AccountScope, PageRequest, ThreadQuery};
    let rig = rig(cx, local(10, 0), true);
    let services = crate::state::Services::demo();
    let first = services
        .store
        .list_threads(
            &ThreadQuery::inbox(AccountScope::One(rumomail_core::AccountId(1))),
            &PageRequest::top(2),
        )
        .unwrap()
        .threads;
    assert_eq!(first.len(), 2, "the demo has Inbox mail in account 1");
    let mailbox = cx.update(|cx| crate::state::AppState::install(services, cx));
    // A click.
    let (a, b) = (first[0].key.clone(), first[1].key.clone());
    mailbox.update(cx, |m, cx| {
        m.dispatch(MailAction::Archive { threads: vec![a] }, cx)
    });
    cx.run_until_parked();
    // A key press just before.
    cx.update(|cx| {
        let now = cx.background_executor().now();
        cx.global_mut::<Learning>().last_key = Some(now);
    });
    mailbox.update(cx, |m, cx| {
        m.dispatch(
            MailAction::SetStarred {
                threads: vec![b],
                starred: true,
            },
            cx,
        )
    });
    cx.run_until_parked();
    rig.stack.recorder.flush();
    let rows = rig.stack.learn.list_activity(&all()).unwrap();
    let archived = rows
        .iter()
        .find(|r| r.kind == ActivityKind::Archived)
        .unwrap();
    assert_eq!(archived.source, ActivitySource::Mouse);
    let starred = rows
        .iter()
        .find(|r| r.kind == ActivityKind::Starred)
        .unwrap();
    assert_eq!(starred.source, ActivitySource::Keyboard);
}

#[test]
fn reasons_read_as_sentences_before_what_follows() {
    use crate::ui::learn::band::sentence;
    assert_eq!(
        sentence("You labelled 7 of 7 emails from a@b.c as Follow up"),
        "You labelled 7 of 7 emails from a@b.c as Follow up."
    );
    assert_eq!(sentence("Already one. "), "Already one.");
    assert_eq!(sentence("Really?"), "Really?");
}

#[test]
fn an_accepted_rule_reads_whole_in_the_band() {
    let note = |line: &str| FeedbackNote {
        id: "s".into(),
        line: line.into(),
        resolved: true,
        undo: Some(Undo::Accept("s".into())),
        existing: ExistingMail::Offer(15),
    };
    assert_eq!(
        note("From now on: archiving mail from kenji@studio.example as it arrives").band_lines(),
        (
            "Archiving mail from kenji@studio.example as it arrives".to_owned(),
            "New rule: from now on, as mail arrives".to_owned()
        )
    );
    assert_eq!(
        note(
            "From now on: archiving mail from kenji@studio.example as it arrives, and to the 15 \
             conversations you already have"
        )
        .band_lines(),
        (
            "Archiving mail from kenji@studio.example as it arrives".to_owned(),
            "New rule: from now on, as mail arrives · also done to the 15 conversations you \
             already have"
                .to_owned()
        )
    );
    assert_eq!(
        note("Noted").band_lines(),
        ("Noted".to_owned(), String::new())
    );
}

// ---------------------------------------------------------------------------
// "Tell RumoMail what you want instead" in the Canvas band
// ---------------------------------------------------------------------------

mod tell {
    use super::*;
    use crate::ui::learn::band;
    use gpui::{
        Bounds, InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Pixels,
        Render, Styled as _, VisualTestContext, div,
    };
    use rumomail_core::learn::{
        RuleOrigin, Suggestion, SuggestionKind, SuggestionOrigin, SuggestionState,
    };

    struct Host(Entity<LearnHub>);

    impl Render for Host {
        fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context(crate::keymap::context::ROOT)
                .size_full()
                .children(band::render(&self.0, cx))
        }
    }

    fn suggestion(
        kind: SuggestionKind,
        target: &str,
        account: rumomail_core::AccountId,
    ) -> Suggestion {
        let now = Timestamp::now();
        Suggestion {
            id: Suggestion::key(kind, Some(account), target, None),
            kind,
            account: Some(account),
            target: target.into(),
            label: None,
            label_name: None,
            reason: "You ignored 13 of 13 emails from it in the last month".into(),
            confidence: 0.9,
            evidence: 13,
            state: SuggestionState::Open,
            origin: SuggestionOrigin::Patterns,
            created_at: now,
            updated_at: now,
            example: None,
        }
    }

    /// The band in a window over a rig with two open suggestions and a
    /// "Rides" label.
    fn band_rig(cx: &mut TestAppContext) -> (Rig, Suggestion, Suggestion, &mut VisualTestContext) {
        let rig = rig(cx, local(10, 0), true);
        let account = rig.stack.mail.list_accounts().unwrap()[0].id;
        rig.stack
            .mail
            .upsert_label(
                account,
                &rumomail_core::backend::RemoteLabel {
                    id: rumomail_core::LabelId::new("Label_rides"),
                    name: "Rides".into(),
                    kind: rumomail_core::model::LabelKind::User,
                    color: None,
                    show_in_sidebar: true,
                },
            )
            .unwrap();
        let waymo = suggestion(SuggestionKind::AutoArchive, "noreply@waymo.com", account);
        let ci = suggestion(SuggestionKind::SkipInbox, "ci@build.dev", account);
        rig.stack.learn.upsert_suggestion(&waymo).unwrap();
        rig.stack.learn.upsert_suggestion(&ci).unwrap();
        cx.update(|cx| {
            crate::theme::Theme::install(crate::theme::Theme::dark(), cx);
            crate::ui::text_input::bind_keys(cx);
            cx.bind_keys([KeyBinding::new("escape", crate::keymap::Cancel, None)]);
        });
        rig.hub.update(cx, |hub, cx| hub.refresh(cx));
        cx.run_until_parked();
        let hub = rig.hub.clone();
        let (_host, vcx) = cx.add_window_view(|_, _| Host(hub));
        vcx.run_until_parked();
        (rig, waymo, ci, vcx)
    }

    fn bounds(cx: &mut VisualTestContext, selector: String) -> Bounds<Pixels> {
        let selector: &'static str = Box::leak(selector.into_boxed_str());
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} was drawn"))
    }

    fn click(cx: &mut VisualTestContext, selector: String) {
        let at = bounds(cx, selector).center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
    }

    fn reply_focused(rig: &Rig, cx: &mut VisualTestContext) -> bool {
        let input = rig
            .hub
            .read_with(cx, |hub, _| hub.reply.as_ref().map(|r| r.input.clone()));
        input.is_some_and(|input| {
            cx.update(|window, cx| {
                use gpui::Focusable as _;
                input.focus_handle(cx).is_focused(window)
            })
        })
    }

    #[gpui::test]
    fn the_field_opens_under_one_suggestion_at_a_time_and_escape_closes_it(
        cx: &mut TestAppContext,
    ) {
        let (rig, waymo, ci, cx) = band_rig(cx);
        click(cx, format!("learn-tell-{}-icon", waymo.id));
        assert_eq!(
            rig.hub
                .read_with(cx, |h, _| h.reply_for().map(str::to_owned)),
            Some(waymo.id.clone())
        );
        assert!(reply_focused(&rig, cx), "the keyboard is in the field");
        let field = bounds(cx, "learn-reply".to_owned());
        let row = bounds(cx, format!("learn-tell-{}-icon", waymo.id));
        assert!(
            field.top() > row.bottom(),
            "the field sits under its suggestion"
        );
        let placeholder = rig.hub.read_with(cx, |h, cx| {
            h.reply
                .as_ref()
                .unwrap()
                .input
                .read(cx)
                .placeholder_text()
                .to_owned()
        });
        assert!(placeholder.starts_with("Something else?"), "{placeholder}");
        // Another suggestion's: that one opens, the first closes.
        click(cx, format!("learn-tell-{}-icon", ci.id));
        assert_eq!(
            rig.hub
                .read_with(cx, |h, _| h.reply_for().map(str::to_owned)),
            Some(ci.id.clone())
        );
        assert!(reply_focused(&rig, cx));
        cx.simulate_input("keep them");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(rig.hub.read_with(cx, |h, _| h.reply_for().is_none()));
        // Nothing was sent: both still open, no note.
        rig.hub.read_with(cx, |h, _| {
            assert!(h.note.is_none());
            assert_eq!(h.snapshot.open.len(), 2);
        });
        // Enter on an empty field just closes it.
        click(cx, format!("learn-tell-{}-icon", waymo.id));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(
            rig.hub
                .read_with(cx, |h, _| h.reply.is_none() && h.note.is_none())
        );
    }

    #[gpui::test]
    fn a_typed_label_becomes_a_rule_announced_with_undo(cx: &mut TestAppContext) {
        let (rig, waymo, _ci, cx) = band_rig(cx);
        click(cx, format!("learn-tell-{}-icon", waymo.id));
        cx.simulate_input("label these Rides instead");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (note, automated) = rig
            .hub
            .read_with(cx, |h, _| (h.note.clone(), h.snapshot.automated.clone()));
        let note = note.expect("an outcome");
        assert_eq!(
            note.line,
            "Done: labelling mail from noreply@waymo.com as Rides"
        );
        assert!(
            rig.hub.read_with(cx, |h, _| h.reply.is_none()),
            "the field closed"
        );
        let revised = automated
            .iter()
            .find(|s| s.origin == SuggestionOrigin::User)
            .expect("announced like an automation")
            .clone();
        assert_eq!(
            band::learned(&revised, &rig.stack.learn.list_rules().unwrap()),
            note.line
        );
        let rules = rig.stack.learn.list_rules().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].origin, RuleOrigin::Accepted);
        assert_eq!(
            rules[0].action.add_label_ids,
            vec![rumomail_core::LabelId::new("Label_rides")]
        );
        // The instruction is in the log, with its source.
        rig.stack.recorder.flush();
        let told = rig
            .stack
            .learn
            .list_activity(&rumomail_core::learn::ActivityFilter {
                kind: Some(ActivityKind::Instructed),
                limit: 5,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(told[0].value.as_deref(), Some("label these Rides instead"));
        // Undo in the band: rule gone, the original suggestion back.
        click(cx, format!("learn-undo-{}-label", revised.id));
        assert!(rig.stack.learn.list_rules().unwrap().is_empty());
        rig.hub.read_with(cx, |h, _| {
            assert!(h.snapshot.automated.iter().all(|s| s.id != revised.id));
            assert!(h.snapshot.open.iter().any(|s| s.id == waymo.id));
        });
    }

    #[gpui::test]
    fn keep_them_is_noted_with_undo_and_cannot_stays_under_the_suggestion(cx: &mut TestAppContext) {
        let (rig, waymo, ci, cx) = band_rig(cx);
        click(cx, format!("learn-tell-{}-icon", waymo.id));
        cx.simulate_input("keep them in the inbox");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let note = rig.hub.read_with(cx, |h, _| h.note.clone()).unwrap();
        assert_eq!(
            note.line,
            "Noted — RumoMail won't suggest archiving mail from noreply@waymo.com again"
        );
        assert!(note.resolved);
        rig.hub.read_with(cx, |h, _| {
            assert!(h.snapshot.open.iter().all(|s| s.id != waymo.id));
        });
        let user = rig.stack.memory.read(rumomail_learn::memory::USER_MD);
        assert!(user.contains("noreply@waymo.com: don't suggest"), "{user}");
        click(cx, "learn-note-undo-label".to_owned());
        rig.hub.read_with(cx, |h, _| {
            assert!(h.note.is_none());
            assert!(h.snapshot.open.iter().any(|s| s.id == waymo.id));
        });

        // Words it cannot act on: the suggestion stays, the line under it.
        click(cx, format!("learn-tell-{}-icon", ci.id));
        cx.simulate_input("unsubscribe me");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let note = rig.hub.read_with(cx, |h, _| h.note.clone()).unwrap();
        assert!(!note.resolved);
        assert!(
            note.line.starts_with("RumoMail can't do that"),
            "{}",
            note.line
        );
        assert!(bounds(cx, "learn-note-line".to_owned()).size.width > gpui::px(0.));
        rig.hub.read_with(cx, |h, _| {
            assert!(h.snapshot.open.iter().any(|s| s.id == ci.id));
        });
    }

    /// "Tell RumoMail…" in the band's header: a rule in the user's own
    /// words; without a sender RumoMail asks which, and the answer completes
    /// the instruction.
    #[gpui::test]
    fn tell_rumomail_in_the_header_asks_for_the_sender_then_makes_the_rule(
        cx: &mut TestAppContext,
    ) {
        let (rig, _waymo, _ci, cx) = band_rig(cx);
        click(cx, "learn-new-rule-label".to_owned());
        assert_eq!(
            rig.hub
                .read_with(cx, |h, _| h.reply_for().map(str::to_owned)),
            Some(FREE_ID.to_owned())
        );
        assert!(reply_focused(&rig, cx), "the keyboard is in the field");
        cx.simulate_input("always label them Rides and mark them read");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let note = rig.hub.read_with(cx, |h, _| h.note.clone()).unwrap();
        assert_eq!(note.line, rumomail_learn::feedback::ASK_SENDER);
        assert!(!note.resolved);
        assert!(
            rig.hub.read_with(cx, |h, _| h.reply_for() == Some(FREE_ID)),
            "the field stays open for the answer"
        );
        assert!(rig.stack.learn.list_rules().unwrap().is_empty());

        cx.simulate_input("uber.com");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let note = rig.hub.read_with(cx, |h, _| h.note.clone()).unwrap();
        assert_eq!(
            note.line,
            "Done: labelling mail from anyone at uber.com as Rides and marking it read"
        );
        assert!(rig.hub.read_with(cx, |h, _| h.reply.is_none()), "closed");
        let rules = rig.stack.learn.list_rules().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(
            rules[0].matcher,
            rumomail_core::learn::RuleMatch::Domain("uber.com".into())
        );
        assert_eq!(
            rules[0].action.remove_label_ids,
            vec![rumomail_core::LabelId::new("UNREAD")]
        );
        // Announced in the band with Undo, like a typed revision.
        let Some(Undo::Revision(id)) = note.undo.clone() else {
            panic!("undoable");
        };
        click(cx, format!("learn-undo-{id}-label"));
        assert!(rig.stack.learn.list_rules().unwrap().is_empty());
    }
}
