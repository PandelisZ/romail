//! The heartbeat timer on the test executor's clock: active hours, the
//! interval, deferral while typing, the missed nightly pass; and the
//! source of UI actions.

use super::*;
use crate::demo::DemoProvider;
use chrono::{Local, NaiveDate, TimeZone};
use gpui::TestAppContext;
use parking_lot::RwLock;
use romail_core::config::{AppConfig, Paths};
use romail_learn::heartbeat::STATE_LAST_DEEP;
use romail_store::SqliteStore;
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
        use romail_core::store::MailStore as _;
        store
            .insert_account(&romail_core::model::NewAccount::gmail_api(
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

fn all() -> romail_core::learn::ActivityFilter {
    romail_core::learn::ActivityFilter {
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
        .read(romail_learn::memory::HEARTBEAT_LOG_MD);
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
    let a = ThreadKey::new(romail_core::AccountId(1), "a");
    let b = ThreadKey::new(romail_core::AccountId(1), "b");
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
    use romail_core::query::{AccountScope, PageRequest, ThreadQuery};
    let rig = rig(cx, local(10, 0), true);
    let services = crate::state::Services::demo();
    let first = services
        .store
        .list_threads(
            &ThreadQuery::inbox(AccountScope::One(romail_core::AccountId(1))),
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
