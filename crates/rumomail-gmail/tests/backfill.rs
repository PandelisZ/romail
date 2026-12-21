//! The progressive backfill of older mail: paging, the retention policy,
//! progress, pause, resuming after a restart or a failure, and running
//! side by side with new mail arriving.

mod common;

use common::*;
use rumomail_core::config::SyncConfig;
use rumomail_core::store::MailStore;
use rumomail_core::syncpolicy::{
    ActivityEvent, BackfillPhase, BackfillPolicy, PollingPolicy, backfill_policy_key,
};
use rumomail_core::{MessageId, ServiceEvent, SyncPhase, ThreadKey, Timestamp};
use rumomail_gmail::mock::IncomingMail;
use rumomail_gmail::sync::{ActivityTracker, Pacing, SyncWorker};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

fn config(page_size: u32, initial: u32, policy: BackfillPolicy) -> SyncConfig {
    SyncConfig {
        page_size,
        initial_sync_threads: initial,
        backfill: policy,
        backfill_pages_per_cycle: 2,
        backfill_pause_ms: 20,
        ..SyncConfig::default()
    }
}

fn cached_threads(rig: &Rig) -> usize {
    rig.store.stats().unwrap().threads as usize
}

fn new_mail(events: &[ServiceEvent]) -> Vec<MessageId> {
    events
        .iter()
        .filter_map(|e| match e {
            ServiceEvent::NewMail { message_ids, .. } => Some(message_ids.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

/// Thread ids the client downloaded (`GET …/threads/{id}`), in order.
fn fetched_threads(rig: &Rig) -> Vec<String> {
    rig.mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET" && r.status == 200)
        .filter_map(|r| r.path.rsplit_once("/threads/").map(|(_, id)| id.to_owned()))
        .collect()
}

fn list_requests(rig: &Rig) -> Vec<String> {
    rig.mock
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/threads"))
        .map(|r| r.query)
        .collect()
}

#[test]
fn older_mail_arrives_page_by_page_with_progress() {
    let rig = Rig::new(260);
    let total = rig.mock.thread_count(EMAIL);
    let engine = rig.engine_with(config(25, 50, BackfillPolicy::Everything), fast_tuning());

    // The first cycle makes the account usable and already fetches the
    // first two pages of older mail.
    engine.sync_once().unwrap();
    let state = rig.store.sync_state(rig.id()).unwrap();
    assert!(state.initial_sync_done);
    assert_eq!(state.backfill.threads_synced, 100, "50 initial + 2 pages");
    assert!(!state.backfill.complete && state.backfill.page_token.is_some());
    assert_eq!(state.backfill.estimated_total as usize, total);
    assert!(cached_threads(&rig) < total);
    let status = engine.status();
    assert_eq!(status.phase, SyncPhase::Idle);
    assert_eq!(status.backfill.phase, BackfillPhase::Running);
    assert_eq!(status.backfill.threads_synced, 100);
    assert!(status.backfill.oldest_synced.is_some());
    let fraction = status
        .backfill
        .fraction(BackfillPolicy::Everything)
        .unwrap();
    assert!(fraction > 0.2 && fraction < 0.6, "{fraction}");

    // Each further step is bounded: two list pages, at most 50 threads.
    let mut steps = 0;
    let mut last = 100;
    loop {
        rig.mock.clear_requests();
        let more = engine.backfill_once().unwrap();
        steps += 1;
        let lists = list_requests(&rig);
        assert!(lists.len() <= 2, "{lists:?}");
        assert!(fetched_threads(&rig).len() <= 50);
        assert_eq!(rig.mock.request_count("/history"), 0, "no poll in a step");
        let synced = rig
            .store
            .sync_state(rig.id())
            .unwrap()
            .backfill
            .threads_synced;
        assert!(synced > last && synced - last <= 50, "{last} -> {synced}");
        last = synced;
        if !more {
            break;
        }
        assert!(steps < 20, "the backfill does not end");
    }
    assert!(steps >= 3, "several steps, got {steps}");

    // Everything is here, in the server's order.
    assert_eq!(cached_threads(&rig), total);
    assert_eq!(
        rig.store.stats().unwrap().messages as usize,
        rig.mock.message_count(EMAIL)
    );
    for label in ["INBOX", "SENT", "TRASH", "SPAM", "CATEGORY_UPDATES"] {
        assert_eq!(
            thread_ids(rig.store(), rig.id(), label),
            rig.mock.thread_ids(EMAIL, label),
            "view {label}"
        );
    }
    let state = rig.store.sync_state(rig.id()).unwrap();
    assert!(state.backfill.complete && state.backfill.page_token.is_none());
    assert_eq!(engine.status().backfill.phase, BackfillPhase::Complete);
    assert_eq!(
        engine
            .status()
            .backfill
            .fraction(BackfillPolicy::Everything),
        Some(1.0)
    );

    // The phase was visible while it ran, and none of it was "new mail".
    let events = drain(&rig.rx);
    assert!(events.iter().any(|e| matches!(
        e,
        ServiceEvent::SyncStatusChanged { status, .. } if status.phase == SyncPhase::Backfill
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        ServiceEvent::SyncStatusChanged { status, .. }
            if status.backfill.phase == BackfillPhase::Running && status.backfill.threads_synced > 100
    )));
    assert_eq!(new_mail(&events), Vec::<MessageId>::new());

    // A finished backfill costs nothing afterwards.
    rig.mock.clear_requests();
    engine.sync_once().unwrap();
    assert!(!engine.backfill_once().unwrap());
    assert_eq!(rig.mock.request_count("/threads$"), 0);
    assert!(fetched_threads(&rig).is_empty());
}

#[test]
fn the_policy_decides_how_much_is_kept() {
    // Newest N conversations.
    let rig = Rig::new(260);
    let total = rig.mock.thread_count(EMAIL);
    let engine = rig.engine_with(
        config(30, 40, BackfillPolicy::Conversations(130)),
        fast_tuning(),
    );
    engine.sync_once().unwrap();
    while engine.backfill_once().unwrap() {}
    let state = rig.store.sync_state(rig.id()).unwrap();
    assert_eq!(
        state.backfill.threads_synced, 130,
        "never lists past the cap"
    );
    assert!(!state.backfill.complete);
    assert_eq!(engine.status().backfill.phase, BackfillPhase::Done);
    let cached = cached_threads(&rig);
    assert!((130..total).contains(&cached), "{cached} of {total}");
    // The newest 130 of the whole mailbox are all here.
    let newest: Vec<String> = {
        let mut seen = HashSet::new();
        let mut messages = rig.mock.messages(EMAIL);
        messages.sort_by_key(|m| std::cmp::Reverse(m.date));
        messages
            .into_iter()
            .filter(|m| seen.insert(m.thread_id.clone()))
            .map(|m| m.thread_id)
            .take(130)
            .collect()
    };
    let keys: Vec<ThreadKey> = newest
        .iter()
        .map(|id| ThreadKey::new(rig.id(), id.as_str()))
        .collect();
    assert_eq!(rig.store.get_thread_summaries(&keys).unwrap().len(), 130);

    // A date cut-off: the seed spreads mail over 120 days.
    let rig = Rig::new(260);
    let total = rig.mock.thread_count(EMAIL);
    let engine = rig.engine_with(config(20, 20, BackfillPolicy::Months(1)), fast_tuning());
    engine.sync_once().unwrap();
    while engine.backfill_once().unwrap() {}
    let cutoff = BackfillPolicy::Months(1).cutoff(Timestamp::now()).unwrap();
    let state = rig.store.sync_state(rig.id()).unwrap();
    assert!(!state.backfill.complete, "the walk stopped at the cut-off");
    assert!(state.backfill.oldest_synced.unwrap() < cutoff);
    assert!((state.backfill.threads_synced as usize) < total);
    assert_eq!(engine.status().backfill.phase, BackfillPhase::Done);
    // Every conversation with mail inside the window is cached...
    let mut newest_per_thread: std::collections::HashMap<String, Timestamp> = Default::default();
    for message in rig.mock.messages(EMAIL) {
        let entry = newest_per_thread
            .entry(message.thread_id.clone())
            .or_insert(message.date);
        *entry = (*entry).max(message.date);
    }
    let inside: Vec<ThreadKey> = newest_per_thread
        .iter()
        .filter(|(_, date)| **date >= cutoff)
        .map(|(id, _)| ThreadKey::new(rig.id(), id.as_str()))
        .collect();
    assert!(inside.len() > 20 && inside.len() < total);
    assert_eq!(
        rig.store.get_thread_summaries(&inside).unwrap().len(),
        inside.len()
    );
    // ...and nothing beyond it was kept by the backfill: what is older came
    // with the first pages of the Inbox, Starred, Drafts and Sent.
    let priority: HashSet<String> = ["INBOX", "STARRED", "DRAFT", "SENT"]
        .iter()
        .flat_map(|label| rig.mock.thread_ids(EMAIL, label).into_iter().take(20))
        .collect();
    for (id, date) in &newest_per_thread {
        if *date < cutoff && !priority.contains(id) {
            let key = ThreadKey::new(rig.id(), id.as_str());
            assert!(
                rig.store.get_thread_summaries(&[key]).unwrap().is_empty(),
                "thread {id} is older than the policy"
            );
        }
    }
    assert_eq!(new_mail(&drain(&rig.rx)), Vec::<MessageId>::new());
}

#[test]
fn a_restart_resumes_where_the_backfill_stopped() {
    let rig = Rig::new(240);
    let total = rig.mock.thread_count(EMAIL);
    let config = config(20, 40, BackfillPolicy::Everything);
    let engine = rig.engine_with(config.clone(), fast_tuning());
    engine.sync_once().unwrap();
    assert!(engine.backfill_once().unwrap());
    let before = rig.store.sync_state(rig.id()).unwrap().backfill;
    assert_eq!(before.threads_synced, 120);
    let token = before.page_token.clone().expect("a resume point is stored");
    let cached_before = cached_threads(&rig);
    let downloaded_before: HashSet<String> = fetched_threads(&rig).into_iter().collect();
    drop(engine);

    // "Quit and relaunch": a new engine over the same store.
    rig.mock.clear_requests();
    let engine = rig.engine_with(config.clone(), fast_tuning());
    assert_eq!(engine.status().backfill.phase, BackfillPhase::Waiting);
    assert!(engine.backfill_once().unwrap());
    let lists = list_requests(&rig);
    assert!(
        lists[0].contains(&format!("pageToken={token}")),
        "continues from the saved page: {lists:?}"
    );
    assert!(
        lists.iter().all(|q| q.contains("pageToken=")),
        "never starts over: {lists:?}"
    );
    let again: Vec<String> = fetched_threads(&rig)
        .into_iter()
        .filter(|id| downloaded_before.contains(id))
        .collect();
    assert!(again.is_empty(), "downloaded twice: {again:?}");
    let after = rig.store.sync_state(rig.id()).unwrap().backfill;
    assert_eq!(after.threads_synced, 160);
    assert!(cached_threads(&rig) > cached_before);
    assert_eq!(engine.status().backfill.phase, BackfillPhase::Running);

    // A failure in the middle of a step loses nothing either: the page that
    // was committed stays, the failed one is fetched again.
    rig.mock.fail_after("/threads$", 1, 503, 1);
    let error = engine.backfill_once().unwrap_err();
    assert!(error.is_transient(), "{error}");
    let failed = rig.store.sync_state(rig.id()).unwrap().backfill;
    assert_eq!(
        failed.threads_synced, 180,
        "the first page of the step counted"
    );
    assert_eq!(engine.status().phase, SyncPhase::Backoff);
    drop(engine);

    let engine = rig.engine_with(config, fast_tuning());
    rig.mock.clear_requests();
    let mut downloaded: Vec<String> = Vec::new();
    while engine.backfill_once().unwrap() {
        downloaded.extend(fetched_threads(&rig));
        rig.mock.clear_requests();
    }
    downloaded.extend(fetched_threads(&rig));
    let unique: HashSet<&String> = downloaded.iter().collect();
    assert_eq!(unique.len(), downloaded.len(), "no thread fetched twice");
    assert_eq!(cached_threads(&rig), total);
    assert_eq!(
        rig.store.stats().unwrap().messages as usize,
        rig.mock.message_count(EMAIL)
    );
    assert!(rig.store.sync_state(rig.id()).unwrap().backfill.complete);
    assert_eq!(new_mail(&drain(&rig.rx)), Vec::<MessageId>::new());
}

#[test]
fn a_rejected_page_token_restarts_the_walk_without_refetching() {
    let rig = Rig::new(120);
    let total = rig.mock.thread_count(EMAIL);
    let engine = rig.engine_with(config(20, 20, BackfillPolicy::Everything), fast_tuning());
    engine.sync_once().unwrap();
    let cached = cached_threads(&rig);
    // The server no longer knows the saved token.
    let mut state = rig.store.sync_state(rig.id()).unwrap();
    state.backfill.page_token = Some("gone".into());
    rig.store.set_sync_state(rig.id(), &state).unwrap();

    rig.mock.clear_requests();
    assert!(
        engine.backfill_once().unwrap(),
        "more to do after the reset"
    );
    let state = rig.store.sync_state(rig.id()).unwrap();
    assert_eq!(state.backfill.page_token, None);
    assert_eq!(cached_threads(&rig), cached, "nothing was thrown away");

    let mut downloaded: Vec<String> = Vec::new();
    while engine.backfill_once().unwrap() {}
    downloaded.extend(fetched_threads(&rig));
    assert_eq!(cached_threads(&rig), total);
    assert_eq!(
        downloaded.len(),
        total - cached,
        "cached conversations are listed again but not downloaded again"
    );
    assert!(rig.store.sync_state(rig.id()).unwrap().backfill.complete);
}

#[test]
fn pause_resume_and_policy_changes() {
    let rig = Rig::new(200);
    let total = rig.mock.thread_count(EMAIL);
    let config = config(20, 20, BackfillPolicy::Everything);
    let engine = rig.engine_with(config.clone(), fast_tuning());
    engine.sync_once().unwrap();
    let synced = rig
        .store
        .sync_state(rig.id())
        .unwrap()
        .backfill
        .threads_synced;

    // Paused: no older mail is fetched, new mail still arrives.
    engine.set_backfill_paused(true).unwrap();
    assert_eq!(engine.status().backfill.phase, BackfillPhase::Paused);
    rig.mock.clear_requests();
    assert!(!engine.backfill_once().unwrap());
    let (arrived, _) = rig
        .mock
        .deliver(EMAIL, IncomingMail::new(sender(), "While paused", "hello"));
    drain(&rig.rx);
    engine.sync_once().unwrap();
    assert_eq!(rig.mock.request_count("/threads$"), 0);
    assert_eq!(
        new_mail(&drain(&rig.rx)),
        vec![MessageId::new(arrived.clone())]
    );
    let state = rig.store.sync_state(rig.id()).unwrap();
    assert!(state.backfill.paused);
    assert_eq!(state.backfill.threads_synced, synced);

    // The pause survives a restart.
    drop(engine);
    let engine = rig.engine_with(config.clone(), fast_tuning());
    engine.sync_once().unwrap();
    assert_eq!(rig.mock.request_count("/threads$"), 0);
    assert_eq!(engine.status().backfill.phase, BackfillPhase::Paused);

    // Resumed: it carries on to the end.
    engine.set_backfill_paused(false).unwrap();
    assert_eq!(engine.status().backfill.phase, BackfillPhase::Running);
    while engine.backfill_once().unwrap() {}
    assert_eq!(cached_threads(&rig), total + 1);

    // A narrower policy prunes the cache (on the worker's cycle), keeping
    // what the user would miss: starred threads and drafts.
    let starred = rig.mock.thread_ids(EMAIL, "STARRED");
    let drafts = rig.mock.thread_ids(EMAIL, "DRAFT");
    assert!(!starred.is_empty() && !drafts.is_empty());
    rig.store
        .set_setting(
            &backfill_policy_key(rig.id()),
            &serde_json::to_string(&BackfillPolicy::Conversations(100)).unwrap(),
        )
        .unwrap();
    assert_eq!(engine.backfill_policy(), BackfillPolicy::Conversations(100));
    drain(&rig.rx);
    let server_messages = rig.mock.message_count(EMAIL);
    engine.sync_once().unwrap();
    while engine.backfill_once().unwrap() {}
    let kept = cached_threads(&rig);
    assert!(kept >= 100 && kept < total, "pruned to {kept} of {total}");
    assert_eq!(thread_ids(rig.store(), rig.id(), "STARRED"), starred);
    assert_eq!(thread_ids(rig.store(), rig.id(), "DRAFT"), drafts);
    assert_eq!(
        rig.mock.message_count(EMAIL),
        server_messages,
        "nothing on the server is touched"
    );
    let events = drain(&rig.rx);
    assert!(events.iter().any(|e| matches!(
        e,
        ServiceEvent::ThreadsChanged { changes } if !changes.is_empty()
    )));
    assert_eq!(new_mail(&events), Vec::<MessageId>::new());
    assert_eq!(engine.status().backfill.phase, BackfillPhase::Done);
    assert_eq!(
        rig.store
            .sync_state(rig.id())
            .unwrap()
            .backfill
            .threads_synced,
        100
    );

    // Widening it again brings the rest back.
    rig.store
        .set_setting(
            &backfill_policy_key(rig.id()),
            &serde_json::to_string(&BackfillPolicy::Everything).unwrap(),
        )
        .unwrap();
    engine.sync_once().unwrap();
    while engine.backfill_once().unwrap() {}
    assert_eq!(cached_threads(&rig), total + 1);
    assert_eq!(engine.status().backfill.phase, BackfillPhase::Complete);
    assert_eq!(new_mail(&drain(&rig.rx)), Vec::<MessageId>::new());
}

/// The worker backfills in the background while mail keeps arriving: every
/// new message is announced exactly once, nothing old is announced, and in
/// the end the cache holds the whole mailbox.
#[test]
fn new_mail_keeps_arriving_while_the_backfill_runs() {
    let rig = Rig::new(300);
    let old_thread = rig
        .mock
        .thread_ids(EMAIL, "CATEGORY_UPDATES")
        .into_iter()
        .last()
        .expect("an old thread outside the first pages");
    let engine = Arc::new(rig.engine_with(
        SyncConfig {
            backfill_pages_per_cycle: 1,
            backfill_pause_ms: 60,
            ..config(10, 20, BackfillPolicy::Everything)
        },
        fast_tuning(),
    ));
    let worker = SyncWorker::spawn(engine.clone(), Duration::from_millis(90)).unwrap();
    assert!(wait_until(Duration::from_secs(20), || {
        rig.store.sync_state(rig.id()).unwrap().initial_sync_done
    }));

    let mut delivered: Vec<MessageId> = Vec::new();
    let mut replied = false;
    for round in 0..12 {
        let state = rig.store.sync_state(rig.id()).unwrap();
        assert!(
            !state.backfill.complete,
            "the backfill finished before round {round}; nothing ran concurrently"
        );
        let mail = IncomingMail::new(sender(), &format!("Arriving {round}"), "While you backfill");
        // One of them is a reply in a conversation the backfill has not
        // reached yet.
        let mail = if round == 3 {
            let key = ThreadKey::new(rig.id(), old_thread.as_str());
            assert!(
                rig.store.get_thread_summaries(&[key]).unwrap().is_empty(),
                "the old thread is not cached yet"
            );
            replied = true;
            mail.in_thread(&old_thread)
        } else {
            mail
        };
        let (id, _) = rig.mock.deliver(EMAIL, mail);
        delivered.push(MessageId::new(id));
        std::thread::sleep(Duration::from_millis(70));
    }
    assert!(replied);
    assert!(
        wait_until(Duration::from_secs(60), || {
            rig.store.sync_state(rig.id()).unwrap().backfill.complete
                && delivered
                    .iter()
                    .all(|id| rig.store.get_message(rig.id(), id).unwrap().is_some())
        }),
        "backfill did not finish: {:?}",
        engine.status()
    );
    worker.stop(Duration::from_secs(5));

    // The whole mailbox, exactly as the server has it.
    assert_eq!(cached_threads(&rig), rig.mock.thread_count(EMAIL));
    assert_eq!(
        rig.store.stats().unwrap().messages as usize,
        rig.mock.message_count(EMAIL)
    );
    for label in ["INBOX", "SENT", "CATEGORY_UPDATES", "TRASH"] {
        assert_eq!(
            thread_ids(rig.store(), rig.id(), label),
            rig.mock.thread_ids(EMAIL, label),
            "view {label}"
        );
    }
    // The reply's conversation is complete, not just its newest message.
    let detail = rig
        .store
        .get_thread(&ThreadKey::new(rig.id(), old_thread.as_str()))
        .unwrap()
        .unwrap();
    assert_eq!(
        detail.messages.len(),
        rig.mock.thread(EMAIL, &old_thread).len()
    );
    assert!(detail.messages.len() >= 2);

    // New mail was announced once each; old mail never.
    let events = drain(&rig.rx);
    let mut announced = new_mail(&events);
    let mut expected = delivered.clone();
    announced.sort();
    expected.sort();
    assert_eq!(announced, expected);
    // Both kinds of work really interleaved.
    let phases: Vec<SyncPhase> = events
        .iter()
        .filter_map(|e| match e {
            ServiceEvent::SyncStatusChanged { status, .. } => Some(status.phase),
            _ => None,
        })
        .collect();
    let first_new_mail = events
        .iter()
        .position(|e| matches!(e, ServiceEvent::NewMail { .. }))
        .unwrap();
    let last_new_mail = events
        .iter()
        .rposition(|e| matches!(e, ServiceEvent::NewMail { .. }))
        .unwrap();
    let backfill_between = events[first_new_mail..last_new_mail].iter().any(|e| {
        matches!(
            e,
            ServiceEvent::SyncStatusChanged { status, .. } if status.phase == SyncPhase::Backfill
        )
    });
    assert!(backfill_between, "backfill steps ran between arrivals");
    assert!(phases.contains(&SyncPhase::Incremental));
}

/// Polls follow what the app is doing: rare while idle, immediate on
/// focus / wake / network change, frequent while in use.
#[test]
fn polling_adapts_to_activity() {
    let rig = Rig::new(8);
    let engine = Arc::new(rig.engine());
    let activity = Arc::new(ActivityTracker::new());
    let policy = PollingPolicy {
        active_secs: 1,
        active_window_secs: 60,
        recent_secs: 1,
        recent_window_secs: 60,
        idle_secs: 40,
        max_idle_secs: 80,
        ..PollingPolicy::default()
    };
    let worker = SyncWorker::spawn_paced(
        engine.clone(),
        Pacing::Adaptive {
            policy,
            activity: activity.clone(),
        },
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(20), || {
        engine.status().phase == SyncPhase::Idle
            && engine.status().next_poll_at.is_some()
            && rig.store.sync_state(rig.id()).unwrap().initial_sync_done
    }));
    let polls = || rig.mock.request_count("/history");

    // Nobody is using the app: the next poll is far away, and none happens.
    let next = engine.status().next_poll_at.unwrap();
    let ahead = next.since(Timestamp::now());
    assert!(
        ahead > Duration::from_secs(30) && ahead <= Duration::from_secs(40),
        "{ahead:?}"
    );
    let idle_polls = polls();
    let (waiting, _) = rig
        .mock
        .deliver(EMAIL, IncomingMail::new(sender(), "Waiting", "for a poll"));
    std::thread::sleep(Duration::from_millis(1600));
    assert_eq!(polls(), idle_polls, "no poll while idle");
    assert!(
        rig.store
            .get_message(rig.id(), &MessageId::new(waiting.clone()))
            .unwrap()
            .is_none()
    );

    // The window gets focus: sync at once (the service wakes the worker for
    // events that say so), then keep polling every second while in use.
    assert!(ActivityEvent::Focused.syncs_now());
    assert!(activity.note(ActivityEvent::Focused));
    worker.wake_sync();
    assert!(wait_until(Duration::from_secs(5), || {
        rig.store
            .get_message(rig.id(), &MessageId::new(waiting.clone()))
            .unwrap()
            .is_some()
    }));
    let focused_polls = polls();
    assert!(focused_polls > idle_polls);
    assert!(wait_until(Duration::from_secs(5), || {
        engine
            .status()
            .next_poll_at
            .is_some_and(|at| at.since(Timestamp::now()) <= Duration::from_millis(1100))
    }));
    std::thread::sleep(Duration::from_millis(3300));
    let in_use = polls() - focused_polls;
    assert!((2..=5).contains(&in_use), "{in_use} polls in 3.3 s of use");

    // Typing on is not a reason to wake anything.
    assert!(!activity.note(ActivityEvent::UserInput));
    worker.stop(Duration::from_secs(5));

    // Back to idle pace only by the policy: a fresh worker over an idle
    // tracker that hears "user input" switches to the active pace without
    // being told to sync.
    let rig = Rig::new(4);
    let engine = Arc::new(rig.engine());
    let activity = Arc::new(ActivityTracker::new());
    let worker = SyncWorker::spawn_paced(
        engine.clone(),
        Pacing::Adaptive {
            policy: PollingPolicy {
                active_secs: 1,
                recent_secs: 1,
                idle_secs: 40,
                max_idle_secs: 80,
                ..PollingPolicy::default()
            },
            activity: activity.clone(),
        },
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(20), || {
        engine.status().next_poll_at.is_some()
            && rig.store.sync_state(rig.id()).unwrap().initial_sync_done
    }));
    let before = rig.mock.request_count("/history");
    assert!(activity.note(ActivityEvent::UserInput), "the pace changes");
    worker.nudge();
    assert!(
        wait_until(Duration::from_secs(4), || {
            rig.mock.request_count("/history") > before
        }),
        "the next poll moved up to the in-use interval"
    );
    worker.stop(Duration::from_secs(5));
}
