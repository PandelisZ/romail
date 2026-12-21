//! The real `GmailClient` and `SyncEngine` against the mock Gmail server:
//! initial sync, incremental sync, history expiry, token refresh, rate
//! limits, the outbox, drafts and sending.

mod common;

use common::*;
use rumomail_core::backend::{
    LabelSpec, ListThreadsRequest, MailBackend, MessageFormat, OAuthTokens, TokenStore,
};
use rumomail_core::config::SyncConfig;
use rumomail_core::mutation::{LabelDelta, Mutation, MutationState};
use rumomail_core::query::AccountScope;
use rumomail_core::store::MailStore;
use rumomail_core::{
    Address, Draft, DraftAttachment, DraftId, Error, HistoryId, LabelColor, LabelId, MessageId,
    ServiceEvent, SyncPhase, ThreadId, ThreadKey, Timestamp,
};
use rumomail_gmail::mock::{IncomingMail, MockFile};
use rumomail_gmail::sync::{EngineTuning, SyncWorker};
use rumomail_gmail::{ClientOptions, RetryPolicy};
use std::sync::Arc;
use std::time::Duration;

fn key(rig: &Rig, thread: &str) -> ThreadKey {
    ThreadKey::new(rig.id(), thread)
}

fn modify(threads: &[&str], add: &[&str], remove: &[&str]) -> Mutation {
    Mutation::ModifyThreads {
        thread_ids: threads.iter().map(|t| ThreadId::new(*t)).collect(),
        delta: LabelDelta::new(add, remove),
    }
}

fn queue(rig: &Rig, mutation: &Mutation) -> rumomail_core::MutationId {
    rig.store
        .apply_local_mutation(rig.id(), mutation, Timestamp::now())
        .unwrap()
        .mutation_id
}

fn server_labels(rig: &Rig, thread: &str) -> Vec<Vec<String>> {
    rig.mock
        .thread(EMAIL, thread)
        .into_iter()
        .map(|m| m.labels)
        .collect()
}

// ---------------------------------------------------------------------------
// Initial sync
// ---------------------------------------------------------------------------

#[test]
fn initial_sync_downloads_the_whole_mailbox() {
    let rig = Rig::new(300);
    let engine = rig.engine_with(
        SyncConfig {
            page_size: 50,
            ..SyncConfig::default()
        },
        fast_tuning(),
    );
    engine.sync_once().unwrap();

    // Every thread and message arrived.
    let stats = rig.store.stats().unwrap();
    assert_eq!(stats.threads as usize, rig.mock.thread_count(EMAIL));
    assert_eq!(stats.messages as usize, rig.mock.message_count(EMAIL));
    assert!(stats.threads >= 300);

    // Views agree with the server, in the same order.
    for label in [
        "INBOX",
        "SENT",
        "STARRED",
        "DRAFT",
        "TRASH",
        "SPAM",
        "CATEGORY_UPDATES",
    ] {
        let local = thread_ids(rig.store(), rig.id(), label);
        assert_eq!(local, rig.mock.thread_ids(EMAIL, label), "view {label}");
        assert!(!local.is_empty(), "the seed should populate {label}");
    }

    // Labels (system and user) with locally computed counts.
    let labels = rig.store.list_labels(rig.id()).unwrap();
    assert_eq!(labels[0].id.as_str(), "INBOX");
    assert_eq!(labels[0].threads_total as usize, rig.inbox().len());
    assert!(labels[0].threads_unread > 0 && labels[0].threads_unread < labels[0].threads_total);
    let work = labels
        .iter()
        .find(|l| l.name == "Work")
        .expect("user label synced");
    assert!(!work.is_system() && work.color.is_some() && work.threads_total > 0);
    assert!(labels.iter().any(|l| l.name == "Projects/Atlas"));

    // Cursor and progress.
    let state = rig.store.sync_state(rig.id()).unwrap();
    assert!(state.initial_sync_done);
    assert_eq!(
        state.history_id,
        Some(HistoryId(rig.mock.history_id(EMAIL)))
    );
    assert_eq!(state.initial_page_token, None);
    assert!(state.last_synced_at.is_some() && state.last_error.is_none());
    let status = engine.status();
    assert_eq!(status.phase, SyncPhase::Idle);
    assert_eq!(status.threads_done, status.threads_total);
    assert!(status.threads_done >= 300);

    // Events: progress was reported and lists were told to refresh.
    let events = drain(&rig.rx);
    let phases: Vec<SyncPhase> = events
        .iter()
        .filter_map(|e| match e {
            ServiceEvent::SyncStatusChanged { status, .. } => Some(status.phase),
            _ => None,
        })
        .collect();
    assert_eq!(phases.first(), Some(&SyncPhase::Initial));
    assert_eq!(phases.last(), Some(&SyncPhase::Idle));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServiceEvent::LabelsChanged { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServiceEvent::ThreadsChanged { .. }))
    );
    // The first download is not "new mail".
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ServiceEvent::NewMail { .. }))
    );

    // Metadata first; bodies only for the newest inbox threads.
    let inbox = rig.inbox();
    assert!(
        rig.store
            .messages_missing_body(&key(&rig, &inbox[0]))
            .unwrap()
            .is_empty()
    );
    assert!(
        !rig.store
            .messages_missing_body(&key(&rig, inbox.last().unwrap()))
            .unwrap()
            .is_empty()
    );
    assert!(stats.bodies > 0 && stats.bodies < stats.messages);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServiceEvent::BodyLoaded { .. }))
    );

    // Summaries carry what the list needs.
    let top = &list(rig.store(), rig.id(), "INBOX")[0];
    let server = rig.mock.thread(EMAIL, top.key.thread_id.as_str());
    assert_eq!(top.subject, server[0].subject);
    assert_eq!(top.message_count as usize, server.len());
    assert_eq!(top.last_date, server.last().unwrap().date);
    assert!(!top.participants.is_empty());
}

#[test]
fn initial_sync_shows_priority_views_first_and_honours_the_cap() {
    let rig = Rig::new(400);
    let engine = rig.engine_with(
        SyncConfig {
            page_size: 20,
            initial_sync_threads: 60,
            backfill: rumomail_core::syncpolicy::BackfillPolicy::Conversations(100),
            ..SyncConfig::default()
        },
        fast_tuning(),
    );
    engine.sync_once().unwrap();

    // The initial sync stops at the newest 60; the same cycle's backfill
    // step carries on to the policy's 100 and no further.
    let cached = rig.store.stats().unwrap().threads as usize;
    assert!(
        cached >= 100,
        "the newest 100 threads are cached, got {cached}"
    );
    assert!(
        cached <= 100 + 4 * 20,
        "the policy bounds the download, got {cached}"
    );
    let state = rig.store.sync_state(rig.id()).unwrap();
    assert_eq!(state.backfill.threads_synced, 100);
    assert!(!state.backfill.complete);
    assert!(cached < rig.mock.thread_count(EMAIL));

    // The newest page of each priority view is complete even though most
    // of those threads are older than the cap.
    for label in ["INBOX", "STARRED", "DRAFT", "SENT"] {
        let server: Vec<String> = rig
            .mock
            .thread_ids(EMAIL, label)
            .into_iter()
            .take(20)
            .collect();
        let local = thread_ids(rig.store(), rig.id(), label);
        assert!(local.len() >= server.len());
        assert_eq!(
            &local[..server.len()],
            &server[..],
            "newest page of {label}"
        );
    }

    // The very first API calls after profile/labels are the priority lists.
    let lists: Vec<String> = rig
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/threads"))
        .map(|r| r.query)
        .collect();
    assert!(lists[0].contains("labelIds=INBOX"), "{lists:?}");
    assert!(lists[1].contains("labelIds=STARRED"));
    assert!(lists[4].contains("includeSpamTrash=true") && !lists[4].contains("labelIds"));
    assert!(rig.store.sync_state(rig.id()).unwrap().initial_sync_done);

    rig.mock.clear_requests();
    engine.sync_once().unwrap();
    assert_eq!(
        rig.mock.request_count("/threads$"),
        0,
        "a satisfied policy lists nothing more"
    );
    assert_eq!(rig.store.stats().unwrap().threads as usize, cached);
}

#[test]
fn initial_sync_resumes_where_it_failed() {
    let rig = Rig::new(230);
    let config = SyncConfig {
        page_size: 50,
        ..SyncConfig::default()
    };
    let engine = rig.engine_with(config.clone(), fast_tuning());
    // Four priority lists and the first backfill page succeed; the second
    // backfill page fails.
    rig.mock.fail_after("/threads$", 5, 503, 1);
    let error = engine.sync_once().unwrap_err();
    assert!(matches!(error, Error::Http { status: 503, .. }), "{error}");
    assert!(error.is_transient());

    let state = rig.store.sync_state(rig.id()).unwrap();
    assert!(!state.initial_sync_done);
    assert_eq!(state.initial_page_token.as_deref(), Some("50"));
    assert_eq!(state.initial_threads_synced, 50);
    assert!(state.last_error.as_deref().unwrap().contains("503"));
    let status = engine.status();
    assert_eq!(status.phase, SyncPhase::Backoff);
    assert!(status.error.is_some());
    // What was downloaded is usable already.
    assert!(!rig.inbox().is_empty());

    // A new engine (as after an app restart) continues from the saved page.
    rig.mock.clear_requests();
    let engine = rig.engine_with(config, fast_tuning());
    engine.sync_once().unwrap();
    let lists: Vec<String> = rig
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/threads"))
        .map(|r| r.query)
        .collect();
    assert!(lists[0].contains("pageToken=50"), "{lists:?}");
    assert!(
        lists.iter().all(|q| !q.contains("labelIds")),
        "priority views are not repeated"
    );
    let total = rig.mock.thread_count(EMAIL);
    assert_eq!(lists.len(), total.div_ceil(50) - 1);

    assert_eq!(rig.store.stats().unwrap().threads as usize, total);
    let state = rig.store.sync_state(rig.id()).unwrap();
    assert!(state.initial_sync_done && state.last_error.is_none());
    assert_eq!(engine.status().phase, SyncPhase::Idle);
    assert_eq!(rig.inbox(), rig.mock.thread_ids(EMAIL, "INBOX"));
}

#[test]
fn changes_during_the_initial_sync_are_not_lost() {
    let rig = Rig::new(30);
    let engine = rig.engine();
    // The profile (and with it the starting history id) is read, then the
    // sync fails; mail arrives before the retry.
    rig.mock.fail_next("/labels", 500, 1);
    assert!(engine.sync_once().is_err());
    let recorded = rig.store.sync_state(rig.id()).unwrap().history_id;
    assert_eq!(recorded, Some(HistoryId(rig.mock.history_id(EMAIL))));
    let (_, thread) = rig.mock.deliver(
        EMAIL,
        IncomingMail::new(sender(), "Arrived mid-sync", "hello"),
    );
    engine.sync_once().unwrap();
    // The retry keeps the older cursor, so the next incremental pass
    // replays the delivery instead of skipping it.
    assert_eq!(rig.store.sync_state(rig.id()).unwrap().history_id, recorded);
    assert!(rig.inbox().contains(&thread));
    engine.sync_once().unwrap();
    assert_eq!(
        rig.store.sync_state(rig.id()).unwrap().history_id,
        Some(HistoryId(rig.mock.history_id(EMAIL)))
    );
    assert_eq!(rig.inbox(), rig.mock.thread_ids(EMAIL, "INBOX"));
}

// ---------------------------------------------------------------------------
// Incremental sync
// ---------------------------------------------------------------------------

#[test]
fn incremental_sync_applies_new_mail_label_changes_and_deletions() {
    let rig = Rig::new(40);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    drain(&rig.rx);
    let inbox = rig.inbox();
    let (archived, deleted, starred, replied) = (&inbox[0], &inbox[1], &inbox[2], &inbox[3]);
    let replied_before = rig
        .store
        .get_thread(&key(&rig, replied))
        .unwrap()
        .unwrap()
        .summary
        .message_count;

    // Things happen on the server (other devices, incoming mail).
    let (new_message, new_thread) = rig.mock.deliver(
        EMAIL,
        IncomingMail::new(sender(), "Lunch tomorrow?", "Are you free at noon?")
            .html("<p>Are you free at <b>noon</b>?</p>")
            .attach(MockFile::new(
                "menu.pdf",
                "application/pdf",
                vec![7u8; 5000],
            )),
    );
    rig.mock
        .modify_thread(EMAIL, archived, &[], &["INBOX", "UNREAD"]);
    assert!(rig.mock.delete_thread(EMAIL, deleted));
    let last = rig.mock.thread(EMAIL, starred).last().unwrap().id.clone();
    rig.mock.modify_message(EMAIL, &last, &["STARRED"], &[]);
    let (reply_message, _) = rig.mock.deliver(
        EMAIL,
        IncomingMail::new(sender(), "Re: following up", "Any news on this?").in_thread(replied),
    );
    let label = rig.mock.create_label(EMAIL, "Fresh label");

    rig.mock.clear_requests();
    engine.sync_once().unwrap();

    // Only history-driven requests: no listing of the mailbox.
    assert_eq!(rig.mock.request_count("/history"), 1);
    assert_eq!(rig.mock.request_count("/threads$"), 0);
    assert_eq!(rig.mock.request_count("/threads/"), 0);

    assert_eq!(rig.inbox(), rig.mock.thread_ids(EMAIL, "INBOX"));
    assert!(rig.inbox().contains(&new_thread));
    assert!(!rig.inbox().contains(archived));
    let archived_thread = rig.store.get_thread(&key(&rig, archived)).unwrap().unwrap();
    assert!(!archived_thread.summary.in_inbox() && !archived_thread.summary.unread);
    assert!(rig.store.get_thread(&key(&rig, deleted)).unwrap().is_none());
    assert!(
        rig.store
            .get_thread(&key(&rig, starred))
            .unwrap()
            .unwrap()
            .summary
            .starred
    );
    let replied_thread = rig.store.get_thread(&key(&rig, replied)).unwrap().unwrap();
    assert_eq!(replied_thread.summary.message_count, replied_before + 1);
    assert!(replied_thread.summary.unread);
    assert_eq!(replied_thread.summary.snippet, "Any news on this?");
    assert!(
        rig.store
            .get_label(rig.id(), &LabelId::new(label))
            .unwrap()
            .is_some()
    );

    // New mail arrives complete: body, sanitised rendering, attachments.
    let fresh = rig
        .store
        .get_thread(&key(&rig, &new_thread))
        .unwrap()
        .unwrap();
    assert_eq!(fresh.summary.subject, "Lunch tomorrow?");
    assert!(fresh.summary.unread && fresh.summary.has_attachments);
    let message = &fresh.messages[0];
    assert_eq!(message.message.from, sender());
    assert_eq!(message.message.to, vec![Address::new(NAME, EMAIL)]);
    let body = message.body.as_ref().expect("new mail is fetched in full");
    assert_eq!(body.plain.as_deref(), Some("Are you free at noon?"));
    assert!(body.html.as_deref().unwrap().contains("<b>noon</b>"));
    assert_eq!(message.message.attachments.len(), 1);
    let attachment = &message.message.attachments[0];
    assert_eq!(
        (attachment.filename.as_str(), attachment.size),
        ("menu.pdf", 5000)
    );
    assert_eq!(attachment.mime_type, "application/pdf");
    assert!(!attachment.id.as_str().is_empty() && !attachment.inline);

    // Events.
    let events = drain(&rig.rx);
    let new_mail: Vec<&MessageId> = events
        .iter()
        .filter_map(|e| match e {
            ServiceEvent::NewMail { message_ids, .. } => Some(message_ids),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(new_mail.len(), 2, "{new_mail:?}");
    assert!(new_mail.contains(&&MessageId::new(new_message.clone())));
    assert!(new_mail.contains(&&MessageId::new(reply_message)));
    let changes = events
        .iter()
        .find_map(|e| match e {
            ServiceEvent::ThreadsChanged { changes } => Some(changes),
            _ => None,
        })
        .expect("lists are told what changed");
    assert!(
        changes
            .threads_removed
            .contains(&ThreadId::new(deleted.clone()))
    );
    assert!(
        changes
            .threads_changed
            .contains(&ThreadId::new(new_thread.clone()))
    );
    assert!(changes.labels_changed.contains(&LabelId::new("INBOX")));

    assert_eq!(
        rig.store.sync_state(rig.id()).unwrap().history_id,
        Some(HistoryId(rig.mock.history_id(EMAIL)))
    );
}

#[test]
fn an_idle_incremental_sync_costs_two_requests() {
    let rig = Rig::new(25);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    engine.sync_once().unwrap(); // settles body prefetch
    rig.mock.clear_requests();
    drain(&rig.rx);
    engine.sync_once().unwrap();
    let paths: Vec<String> = rig.mock.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(paths[0].ends_with("/history") && paths[1].ends_with("/labels"));
    // Nothing changed, so nothing is announced beyond the phase flipping.
    assert!(
        drain(&rig.rx)
            .iter()
            .all(|e| matches!(e, ServiceEvent::SyncStatusChanged { .. }))
    );
}

#[test]
fn long_histories_are_paged() {
    let rig = Rig::new(5);
    let engine = rig.engine_with(
        SyncConfig::default(),
        EngineTuning {
            prefetch_threads: 0,
            ..fast_tuning()
        },
    );
    engine.sync_once().unwrap();
    for i in 0..520 {
        rig.mock.deliver(
            EMAIL,
            IncomingMail::new(sender(), &format!("Bulk {i}"), "body"),
        );
    }
    rig.mock.clear_requests();
    engine.sync_once().unwrap();
    let history: Vec<String> = rig
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/history"))
        .map(|r| r.query)
        .collect();
    assert_eq!(history.len(), 2);
    assert!(history[1].contains("pageToken=500"));
    assert_eq!(rig.inbox(), rig.mock.thread_ids(EMAIL, "INBOX"));
    assert!(rig.inbox().len() >= 520);
}

#[test]
fn expired_history_falls_back_to_a_full_resync() {
    let rig = Rig::new(60);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    let inbox = rig.inbox();
    let gone = inbox[0].clone();

    // Changes whose history the server then forgets.
    assert!(rig.mock.delete_thread(EMAIL, &gone));
    rig.mock.modify_thread(EMAIL, &inbox[1], &[], &["INBOX"]);
    let (_, arrived) = rig.mock.deliver(
        EMAIL,
        IncomingMail::new(sender(), "While you were away", "hi"),
    );
    rig.mock.expire_history(EMAIL);

    // The backend reports it the way the contract says.
    let stale = rig.store.sync_state(rig.id()).unwrap().history_id.unwrap();
    assert!(matches!(
        rig.client().history(stale, None),
        Err(Error::HistoryExpired)
    ));
    // The low-level step surfaces it; the cycle recovers by itself.
    assert!(matches!(
        engine.incremental_sync(),
        Err(Error::HistoryExpired)
    ));

    rig.mock.clear_requests();
    drain(&rig.rx);
    engine.sync_once().unwrap();
    assert!(
        rig.mock.request_count("/threads$") >= 5,
        "the mailbox was listed again"
    );
    assert_eq!(rig.mock.requests()[0].status, 404);

    // The cache matches the server again, including the deletion that no
    // history record described.
    assert!(rig.store.get_thread(&key(&rig, &gone)).unwrap().is_none());
    assert_eq!(
        rig.store.stats().unwrap().threads as usize,
        rig.mock.thread_count(EMAIL)
    );
    for label in ["INBOX", "SENT", "TRASH"] {
        assert_eq!(
            thread_ids(rig.store(), rig.id(), label),
            rig.mock.thread_ids(EMAIL, label)
        );
    }
    assert!(rig.inbox().contains(&arrived));
    let state = rig.store.sync_state(rig.id()).unwrap();
    assert!(state.initial_sync_done);
    assert_eq!(
        state.history_id,
        Some(HistoryId(rig.mock.history_id(EMAIL)))
    );
    assert!(
        drain(&rig.rx)
            .iter()
            .any(|e| matches!(e, ServiceEvent::LabelsChanged { .. }))
    );

    // And incremental sync works from the new cursor.
    let (_, later) = rig
        .mock
        .deliver(EMAIL, IncomingMail::new(sender(), "After the resync", "hi"));
    rig.mock.clear_requests();
    engine.sync_once().unwrap();
    assert_eq!(rig.mock.request_count("/threads$"), 0);
    assert_eq!(rig.inbox()[0], later);
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[test]
fn rejected_access_tokens_are_refreshed_once_and_persisted() {
    let rig = Rig::new(10);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    let before = rig.tokens.load(EMAIL).unwrap().unwrap();

    // The server stops accepting the access token (revoked early, clock
    // skew...). Concurrent requests must share one refresh.
    rig.mock.expire_access_tokens(EMAIL);
    for i in 0..12 {
        rig.mock.deliver(
            EMAIL,
            IncomingMail::new(sender(), &format!("Mail {i}"), "x"),
        );
    }
    rig.mock.clear_requests();
    engine.sync_once().unwrap();
    assert_eq!(rig.mock.request_count("/token"), 1);
    assert_eq!(rig.mock.requests()[0].status, 401);
    assert_eq!(rig.inbox(), rig.mock.thread_ids(EMAIL, "INBOX"));

    let after = rig.tokens.load(EMAIL).unwrap().unwrap();
    assert_ne!(after.access_token, before.access_token);
    assert_eq!(
        after.refresh_token, before.refresh_token,
        "the refresh token is kept"
    );
    assert!(after.expires_at > Timestamp::now());
}

#[test]
fn locally_expired_tokens_are_refreshed_before_the_request() {
    let rig = Rig::new(3);
    let issued = rig.tokens.load(EMAIL).unwrap().unwrap();
    // Expires within the skew window: refreshed proactively.
    rig.tokens
        .save(
            EMAIL,
            &OAuthTokens {
                expires_at: Timestamp::now().plus(Duration::from_secs(20)),
                ..issued.clone()
            },
        )
        .unwrap();
    let profile = rig.client().profile().unwrap();
    assert_eq!(profile.email, EMAIL);
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        (requests[0].path.as_str(), requests[0].status),
        ("/token", 200)
    );
    assert_eq!(requests[1].status, 200, "no 401 round trip was needed");
    assert_ne!(
        rig.tokens.load(EMAIL).unwrap().unwrap().access_token,
        issued.access_token
    );
}

#[test]
fn a_dead_refresh_token_stops_sync_and_flags_the_account() {
    let rig = Rig::new(10);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    rig.mock.revoke_tokens(EMAIL);

    let error = engine.sync_once().unwrap_err();
    assert!(error.needs_reauth(), "{error}");
    assert!(matches!(error, Error::AuthRequired { account_id: Some(id), .. } if id == rig.id()));
    assert_eq!(engine.status().phase, SyncPhase::AuthRequired);
    // The cache stays readable.
    assert!(!rig.inbox().is_empty());

    // The worker gives up instead of hammering the token endpoint.
    drain(&rig.rx);
    rig.mock.clear_requests();
    let worker = SyncWorker::spawn(Arc::new(rig.engine()), Duration::from_millis(60)).unwrap();
    assert!(wait_until(Duration::from_secs(10), || worker.is_finished()));
    assert!(
        !rig.store
            .get_account(rig.id())
            .unwrap()
            .unwrap()
            .authenticated
    );
    assert_eq!(worker.engine().status().phase, SyncPhase::AuthRequired);
    assert!(
        drain(&rig.rx)
            .iter()
            .any(|e| matches!(e, ServiceEvent::AccountsChanged))
    );
    std::thread::sleep(Duration::from_millis(250));
    assert!(rig.mock.request_count("/token") <= 2, "no retry storm");

    // No tokens at all is the same condition.
    rig.tokens.delete(EMAIL).unwrap();
    assert!(rig.client().profile().unwrap_err().needs_reauth());
}

// ---------------------------------------------------------------------------
// Rate limits and server errors
// ---------------------------------------------------------------------------

#[test]
fn rate_limits_and_server_errors_follow_the_retry_policy() {
    let rig = Rig::new(5);

    // Contract default: no hidden retries, the hint is passed on.
    let strict = rig.client();
    rig.mock.rate_limit_next("/labels", 7, 1);
    match strict.list_labels() {
        Err(Error::RateLimited { retry_after }) => {
            assert_eq!(retry_after, Some(Duration::from_secs(7)))
        }
        other => panic!("expected a rate limit error, got {other:?}"),
    }
    rig.mock.fail_next("/labels", 502, 1);
    assert!(matches!(
        strict.list_labels(),
        Err(Error::Http { status: 502, .. })
    ));
    assert_eq!(rig.mock.request_count("/labels"), 2);

    // With a retry policy the client waits (Retry-After or backoff).
    let patient = rig.client_with(ClientOptions {
        retry: RetryPolicy {
            max_retries: 3,
            base_delay: Duration::from_millis(30),
            max_delay: Duration::from_secs(2),
        },
        ..ClientOptions::default()
    });
    rig.mock.clear_requests();
    rig.mock.rate_limit_next("/labels", 1, 1);
    rig.mock.fail_next("/labels", 503, 1);
    let started = std::time::Instant::now();
    assert!(patient.list_labels().unwrap().len() >= 10);
    assert!(
        started.elapsed() >= Duration::from_millis(1000),
        "Retry-After was honoured"
    );
    assert_eq!(rig.mock.request_count("/labels"), 3);

    // Gives up after max_retries.
    rig.mock.clear_requests();
    rig.mock.fail_next("/profile", 500, 10);
    assert!(matches!(
        patient.profile(),
        Err(Error::Http { status: 500, .. })
    ));
    assert_eq!(rig.mock.request_count("/profile"), 4);
    rig.mock.clear_faults();

    // A Retry-After beyond the cap is not slept on; the caller schedules.
    rig.mock.rate_limit_next("/profile", 120, 1);
    let started = std::time::Instant::now();
    assert!(matches!(
        patient.profile(),
        Err(Error::RateLimited { retry_after: Some(d) }) if d == Duration::from_secs(120)
    ));
    assert!(started.elapsed() < Duration::from_secs(2));

    // Client errors are never retried.
    rig.mock.clear_requests();
    assert!(matches!(
        patient.get_attachment(
            &MessageId::new("nope"),
            &rumomail_core::AttachmentId::new("x")
        ),
        Err(Error::NotFound(_))
    ));
    assert_eq!(rig.mock.requests().len(), 1);
}

#[test]
fn a_rate_limited_sync_cycle_backs_off_and_recovers() {
    let rig = Rig::new(20);
    let engine = rig.engine();
    rig.mock.rate_limit_next("/threads$", 1, 1);
    let error = engine.sync_once().unwrap_err();
    assert!(matches!(
        error,
        Error::RateLimited {
            retry_after: Some(_)
        }
    ));
    assert_eq!(engine.status().phase, SyncPhase::Backoff);
    engine.sync_once().unwrap();
    assert_eq!(engine.status().phase, SyncPhase::Idle);
    assert_eq!(rig.inbox(), rig.mock.thread_ids(EMAIL, "INBOX"));

    // The worker does the waiting on its own.
    rig.mock
        .deliver(EMAIL, IncomingMail::new(sender(), "After the limit", "x"));
    rig.mock.rate_limit_next("/history", 1, 2);
    let worker = SyncWorker::spawn(Arc::new(rig.engine()), Duration::from_millis(60)).unwrap();
    assert!(wait_until(Duration::from_secs(15), || rig.inbox()
        == rig.mock.thread_ids(EMAIL, "INBOX")));
    assert_eq!(
        rig.mock
            .requests()
            .iter()
            .filter(|r| r.path.ends_with("/history") && r.status == 429)
            .count(),
        2
    );
    worker.stop(Duration::from_secs(5));
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

#[test]
fn the_worker_polls_pushes_and_stops() {
    let rig = Rig::new(30);
    let worker = SyncWorker::spawn(Arc::new(rig.engine()), Duration::from_millis(80)).unwrap();
    assert!(wait_until(Duration::from_secs(20), || {
        rig.store.sync_state(rig.id()).unwrap().initial_sync_done
    }));

    // Polling notices new mail without being asked.
    let (_, thread) = rig
        .mock
        .deliver(EMAIL, IncomingMail::new(sender(), "Ping", "pong"));
    let new_mail = wait_for_event(&rig.rx, Duration::from_secs(10), |e| match e {
        ServiceEvent::NewMail { message_ids, .. } => Some(message_ids.clone()),
        _ => None,
    });
    assert_eq!(new_mail.map(|ids| ids.len()), Some(1));
    assert_eq!(rig.inbox()[0], thread);

    // A local change is pushed as soon as the worker is woken.
    queue(&rig, &modify(&[&thread], &["STARRED"], &["UNREAD"]));
    worker.wake_outbox();
    assert!(wait_until(Duration::from_secs(10), || {
        let labels = &server_labels(&rig, &thread)[0];
        labels.contains(&"STARRED".to_owned()) && !labels.contains(&"UNREAD".to_owned())
    }));
    assert!(wait_until(Duration::from_secs(5), || worker
        .engine()
        .status()
        .pending_mutations
        == 0));

    // An entry scheduled for later (undo window) leaves on time by itself.
    let later = Timestamp::now().plus(Duration::from_millis(400));
    rig.store
        .apply_local_mutation(rig.id(), &modify(&[&thread], &[], &["INBOX"]), later)
        .unwrap();
    worker.wake_outbox();
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        server_labels(&rig, &thread)[0].contains(&"INBOX".to_owned()),
        "not before its time"
    );
    assert!(wait_until(Duration::from_secs(10), || {
        !server_labels(&rig, &thread)[0].contains(&"INBOX".to_owned())
    }));

    let started = std::time::Instant::now();
    let engine = worker.engine().clone();
    worker.stop(Duration::from_secs(5));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(engine.status().phase, SyncPhase::Stopped);
    // Stopped means stopped.
    rig.mock.clear_requests();
    std::thread::sleep(Duration::from_millis(300));
    assert!(rig.mock.requests().is_empty());
}

// ---------------------------------------------------------------------------
// Outbox
// ---------------------------------------------------------------------------

#[test]
fn local_mutations_are_replayed_in_order() {
    let rig = Rig::new(40);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    let inbox = rig.inbox();
    let (a, b, c) = (inbox[0].as_str(), inbox[1].as_str(), inbox[2].as_str());
    let star_target = rig.mock.thread(EMAIL, c).last().unwrap().id.clone();

    queue(&rig, &modify(&[a, b], &[], &["INBOX", "UNREAD"]));
    queue(
        &rig,
        &Mutation::TrashThreads {
            thread_ids: vec![ThreadId::new(c)],
        },
    );
    queue(
        &rig,
        &Mutation::UntrashThreads {
            thread_ids: vec![ThreadId::new(c)],
        },
    );
    queue(
        &rig,
        &Mutation::ModifyMessages {
            message_ids: vec![MessageId::new(star_target.clone())],
            delta: LabelDelta::new(&["STARRED"], &[]),
        },
    );
    // The cache changed immediately...
    assert!(!rig.inbox().contains(&a.to_owned()) && !rig.inbox().contains(&b.to_owned()));
    // ...the server only after the replay.
    assert!(
        server_labels(&rig, a)
            .iter()
            .any(|l| l.contains(&"INBOX".to_owned()))
    );
    rig.mock.clear_requests();

    let report = engine.outbox_once().unwrap();
    assert_eq!(
        (report.completed, report.failed, report.deferred),
        (4, 0, false)
    );
    assert!(
        rig.store
            .list_mutations(AccountScope::All)
            .unwrap()
            .is_empty()
    );
    assert_eq!(engine.status().pending_mutations, 0);
    for thread in [a, b] {
        for labels in server_labels(&rig, thread) {
            assert!(
                !labels.contains(&"INBOX".to_owned()) && !labels.contains(&"UNREAD".to_owned())
            );
        }
    }
    assert!(
        server_labels(&rig, c)
            .iter()
            .all(|l| l.contains(&"INBOX".to_owned()) && !l.contains(&"TRASH".to_owned()))
    );
    assert!(
        rig.mock
            .message(EMAIL, &star_target)
            .unwrap()
            .has_label("STARRED")
    );
    let paths: Vec<String> = rig.mock.requests().into_iter().map(|r| r.path).collect();
    let position = |needle: &str| paths.iter().position(|p| p.ends_with(needle)).unwrap();
    assert!(position("/trash") < position("/untrash"));
    assert!(position("/untrash") < position("/messages/batchModify"));

    // The echo of our own changes in the history changes nothing for those
    // threads (other rows may change: bodies are prefetched for threads that
    // moved up in the inbox).
    drain(&rig.rx);
    engine.sync_once().unwrap();
    for event in drain(&rig.rx) {
        if let ServiceEvent::ThreadsChanged { changes } = event {
            for thread in [a, b, c] {
                assert!(
                    !changes.threads_changed.contains(&ThreadId::new(thread)),
                    "{changes:?}"
                );
            }
            assert!(changes.threads_removed.is_empty() && changes.messages_added.is_empty());
        }
    }
    assert_eq!(rig.inbox(), rig.mock.thread_ids(EMAIL, "INBOX"));
}

#[test]
fn transient_failures_back_off_without_reordering() {
    let rig = Rig::new(30);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    let inbox = rig.inbox();
    let (a, b) = (inbox[0].as_str(), inbox[1].as_str());
    let first = queue(&rig, &modify(&[a], &[], &["INBOX"]));
    let second = queue(&rig, &modify(&[b], &[], &["INBOX"]));

    rig.mock.fail_next("/modify", 503, 1);
    let report = engine.outbox_once().unwrap();
    assert_eq!(
        (report.completed, report.failed, report.deferred),
        (0, 0, true)
    );
    let outbox = rig.store.list_mutations(AccountScope::All).unwrap();
    assert_eq!(
        outbox.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![first, second]
    );
    assert_eq!(outbox[0].attempts, 1);
    assert!(outbox[0].last_error.as_deref().unwrap().contains("503"));
    assert!(outbox[0].next_attempt_at > Timestamp::now());
    assert_eq!(outbox[1].attempts, 0);
    assert_eq!(engine.status().pending_mutations, 2);

    // While the first entry waits, the second one must not overtake it.
    let report = engine.outbox_once().unwrap();
    assert_eq!((report.completed, report.deferred), (0, true));
    assert!(
        server_labels(&rig, b)
            .iter()
            .any(|l| l.contains(&"INBOX".to_owned()))
    );
    // The optimistic state survives a sync that still sees the old labels.
    engine.sync_once().unwrap();
    assert!(!rig.inbox().contains(&a.to_owned()) && !rig.inbox().contains(&b.to_owned()));

    assert!(wait_until(Duration::from_secs(5), || {
        engine.outbox_once().unwrap();
        rig.store
            .list_mutations(AccountScope::All)
            .unwrap()
            .is_empty()
    }));
    for thread in [a, b] {
        assert!(
            server_labels(&rig, thread)
                .iter()
                .all(|l| !l.contains(&"INBOX".to_owned()))
        );
    }

    // Retry-After from the server sets the schedule.
    let third = queue(&rig, &modify(&[a], &["STARRED"], &[]));
    rig.mock.rate_limit_next("/modify", 2, 1);
    engine.outbox_once().unwrap();
    let entry = rig
        .store
        .list_mutations(AccountScope::All)
        .unwrap()
        .remove(0);
    assert_eq!(entry.id, third);
    let wait = entry.next_attempt_at.since(Timestamp::now());
    assert!(
        wait > Duration::from_millis(1500) && wait <= Duration::from_secs(2),
        "{wait:?}"
    );
    assert_eq!(engine.next_outbox_due(), Some(entry.next_attempt_at));
}

#[test]
fn permanent_failures_are_reported_and_the_cache_is_reconciled() {
    let rig = Rig::new(30);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    let inbox = rig.inbox();
    let (a, b) = (inbox[0].as_str(), inbox[1].as_str());
    drain(&rig.rx);

    // A label the server does not know (deleted on another device).
    let bad = queue(&rig, &modify(&[a], &["Label_gone"], &["INBOX"]));
    let good = queue(&rig, &modify(&[b], &[], &["INBOX"]));
    assert!(!rig.inbox().contains(&a.to_owned()));

    let report = engine.outbox_once().unwrap();
    assert_eq!((report.completed, report.failed), (1, 1));
    let outbox = rig.store.list_mutations(AccountScope::All).unwrap();
    assert_eq!(outbox.len(), 1);
    assert_eq!(
        (outbox[0].id, outbox[0].state),
        (bad, MutationState::Failed)
    );
    assert!(!outbox.iter().any(|m| m.id == good));
    let message = drain(&rig.rx)
        .into_iter()
        .find_map(|e| match e {
            ServiceEvent::MutationFailed {
                mutation_id,
                message,
                ..
            } if mutation_id == bad => Some(message),
            _ => None,
        })
        .expect("the failure is reported");
    assert!(message.starts_with("Could not update labels"), "{message}");
    assert!(message.contains("400"));

    // The refused change is no longer shown; the accepted one is.
    assert!(
        rig.inbox().contains(&a.to_owned()),
        "thread is back in the inbox"
    );
    let labels = rig
        .store
        .get_thread(&key(&rig, a))
        .unwrap()
        .unwrap()
        .summary
        .label_ids;
    assert!(!labels.contains(&LabelId::new("Label_gone")));
    assert!(!rig.inbox().contains(&b.to_owned()));
    assert_eq!(engine.status().pending_mutations, 0);
    // Failed entries are not retried.
    rig.mock.clear_requests();
    engine.outbox_once().unwrap();
    assert!(rig.mock.requests().is_empty());

    // Transient errors become permanent after max_attempts.
    let engine = rig.engine_with(
        SyncConfig::default(),
        EngineTuning {
            max_attempts: 2,
            backoff_base: Duration::from_millis(10),
            backoff_max: Duration::from_millis(20),
            ..fast_tuning()
        },
    );
    rig.store.cancel_mutation(bad).unwrap();
    let stubborn = queue(&rig, &modify(&[a], &[], &["UNREAD"]));
    rig.mock.fail_next("/modify", 500, 5);
    engine.outbox_once().unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        engine.outbox_once().unwrap();
        rig.store
            .list_mutations(AccountScope::All)
            .unwrap()
            .iter()
            .any(|m| m.id == stubborn && m.state == MutationState::Failed)
    }));
    assert_eq!(
        rig.mock
            .requests()
            .iter()
            .filter(|r| r.status == 500)
            .count(),
        2
    );
    rig.mock.clear_faults();
}

#[test]
fn mutations_on_mail_deleted_elsewhere_are_dropped_quietly() {
    let rig = Rig::new(20);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    let inbox = rig.inbox();
    let gone = inbox[0].as_str();
    let gone_message = rig.mock.thread(EMAIL, gone)[0].id.clone();
    drain(&rig.rx);

    // Another device deletes the thread for good; we archive, star and
    // trash it before noticing.
    assert!(rig.mock.delete_thread(EMAIL, gone));
    queue(&rig, &modify(&[gone], &[], &["INBOX"]));
    queue(
        &rig,
        &Mutation::ModifyMessages {
            message_ids: vec![MessageId::new(gone_message)],
            delta: LabelDelta::new(&["STARRED"], &[]),
        },
    );
    queue(
        &rig,
        &Mutation::TrashThreads {
            thread_ids: vec![ThreadId::new(gone)],
        },
    );
    queue(&rig, &modify(&[inbox[1].as_str()], &[], &["UNREAD"]));

    let report = engine.outbox_once().unwrap();
    assert_eq!(
        (report.completed, report.failed, report.deferred),
        (4, 0, false)
    );
    assert!(
        !drain(&rig.rx)
            .iter()
            .any(|e| matches!(e, ServiceEvent::MutationFailed { .. }))
    );
    assert!(
        server_labels(&rig, &inbox[1])
            .iter()
            .all(|l| !l.contains(&"UNREAD".to_owned()))
    );
    engine.sync_once().unwrap();
    assert!(rig.store.get_thread(&key(&rig, gone)).unwrap().is_none());
    assert_eq!(rig.inbox(), rig.mock.thread_ids(EMAIL, "INBOX"));
}

#[test]
fn server_changes_merge_with_pending_local_changes() {
    let rig = Rig::new(20);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    let thread = rig.inbox()[0].clone();
    let message = rig.mock.thread(EMAIL, &thread).last().unwrap().id.clone();

    // Offline: the archive stays queued. Meanwhile another device stars
    // the thread and a reply arrives in it.
    rig.mock.fail_next("/modify", 503, 1);
    queue(&rig, &modify(&[&thread], &[], &["INBOX"]));
    rig.mock.modify_message(EMAIL, &message, &["STARRED"], &[]);
    rig.mock.deliver(
        EMAIL,
        IncomingMail::new(sender(), "Re: more", "one more thing").in_thread(&thread),
    );
    engine.sync_once().unwrap();

    let detail = rig.store.get_thread(&key(&rig, &thread)).unwrap().unwrap();
    assert!(detail.summary.starred, "the server's change arrived");
    assert_eq!(
        detail
            .messages
            .last()
            .unwrap()
            .body
            .as_ref()
            .unwrap()
            .plain
            .as_deref(),
        Some("one more thing")
    );
    assert!(
        !detail.summary.in_inbox(),
        "our pending archive also covers the new reply"
    );
    assert_eq!(
        rig.store.list_mutations(AccountScope::All).unwrap().len(),
        1
    );

    assert!(wait_until(Duration::from_secs(5), || {
        engine.outbox_once().unwrap();
        rig.store
            .list_mutations(AccountScope::All)
            .unwrap()
            .is_empty()
    }));
    assert!(
        server_labels(&rig, &thread)
            .iter()
            .all(|l| !l.contains(&"INBOX".to_owned()))
    );
    engine.sync_once().unwrap();
    assert_eq!(rig.inbox(), rig.mock.thread_ids(EMAIL, "INBOX"));
}

// ---------------------------------------------------------------------------
// Drafts and sending
// ---------------------------------------------------------------------------

fn draft(rig: &Rig, id: &str, to: &str, subject: &str, body: &str) -> Draft {
    let mut draft = Draft::new(DraftId::new(id), rig.id());
    draft.to = vec![Address::bare(to)];
    draft.subject = subject.to_owned();
    draft.body = body.to_owned();
    draft
}

#[test]
fn drafts_are_created_updated_and_deleted_on_the_server() {
    let rig = Rig::new(0);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    drain(&rig.rx);

    let local = draft(
        &rig,
        "local:d1",
        "grace.okafor@example.org",
        "Trip plan",
        "First version",
    );
    rig.store.save_draft(&local).unwrap();
    queue(
        &rig,
        &Mutation::SaveDraft {
            draft_id: local.id.clone(),
        },
    );
    // A second queued save of the same draft collapses into the upload.
    queue(
        &rig,
        &Mutation::SaveDraft {
            draft_id: local.id.clone(),
        },
    );
    let report = engine.outbox_once().unwrap();
    assert_eq!(report.completed, 2);
    assert_eq!(
        rig.mock.request_count("/drafts"),
        2,
        "one create, one update of identical content"
    );

    let server = rig.mock.drafts(EMAIL);
    assert_eq!(server.len(), 1);
    let (remote_id, message) = &server[0];
    assert_eq!(message.subject, "Trip plan");
    assert_eq!(
        message.plain.as_deref().map(str::trim_end),
        Some("First version")
    );
    assert_eq!(message.to, vec![Address::bare("grace.okafor@example.org")]);
    assert_eq!(message.from, Address::new(NAME, EMAIL));
    assert!(message.has_label("DRAFT"));

    // The local draft now carries Gmail's id.
    assert!(rig.store.get_draft(rig.id(), &local.id).unwrap().is_none());
    let rebound = rig
        .store
        .get_draft(rig.id(), &DraftId::new(remote_id.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(rebound.body, "First version");
    assert!(
        drain(&rig.rx)
            .iter()
            .any(|e| matches!(e, ServiceEvent::DraftsChanged { .. }))
    );

    // Edit and upload again: same draft, new content.
    let mut edited = rebound.clone();
    edited.body = "Second version, with more detail".into();
    edited.cc = vec![Address::new("Noah Stein", "noah@example.net")];
    edited.updated_at = Timestamp::now().plus(Duration::from_millis(5));
    rig.store.save_draft(&edited).unwrap();
    queue(
        &rig,
        &Mutation::SaveDraft {
            draft_id: edited.id.clone(),
        },
    );
    engine.outbox_once().unwrap();
    let server = rig.mock.drafts(EMAIL);
    assert_eq!(server.len(), 1);
    assert_eq!(&server[0].0, remote_id);
    assert_eq!(
        server[0].1.plain.as_deref().map(str::trim_end),
        Some("Second version, with more detail")
    );
    assert_eq!(server[0].1.cc.len(), 1);
    assert_eq!(
        rig.mock.message_count(EMAIL),
        1,
        "the old draft message was replaced"
    );

    // The draft shows up in the Drafts view after a sync.
    engine.sync_once().unwrap();
    assert_eq!(thread_ids(rig.store(), rig.id(), "DRAFT").len(), 1);

    // A draft the server lost (deleted elsewhere) is created again.
    rig.mock
        .delete_message(EMAIL, &rig.mock.drafts(EMAIL)[0].1.id);
    assert!(rig.mock.drafts(EMAIL).is_empty());
    queue(
        &rig,
        &Mutation::SaveDraft {
            draft_id: edited.id.clone(),
        },
    );
    engine.outbox_once().unwrap();
    let recreated = rig.mock.drafts(EMAIL);
    assert_eq!(recreated.len(), 1);
    let current = rig.store.list_drafts(AccountScope::One(rig.id())).unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].id.as_str(), recreated[0].0);

    // Discard: local delete + queued server delete.
    rig.store.delete_draft(rig.id(), &current[0].id).unwrap();
    queue(
        &rig,
        &Mutation::DeleteDraft {
            draft_id: current[0].id.clone(),
        },
    );
    engine.outbox_once().unwrap();
    assert!(rig.mock.drafts(EMAIL).is_empty());
    assert_eq!(rig.mock.message_count(EMAIL), 0);
    // Deleting again (already gone) is not an error.
    queue(
        &rig,
        &Mutation::DeleteDraft {
            draft_id: current[0].id.clone(),
        },
    );
    queue(
        &rig,
        &Mutation::DeleteDraft {
            draft_id: DraftId::new("local:never-uploaded"),
        },
    );
    let report = engine.outbox_once().unwrap();
    assert_eq!((report.completed, report.failed), (2, 0));

    // Blank and half-typed drafts stay local.
    rig.mock.clear_requests();
    let blank = Draft::new(DraftId::new("local:blank"), rig.id());
    rig.store.save_draft(&blank).unwrap();
    queue(
        &rig,
        &Mutation::SaveDraft {
            draft_id: blank.id.clone(),
        },
    );
    let typing = draft(&rig, "local:typing", "not-an-address", "Hi", "text");
    rig.store.save_draft(&typing).unwrap();
    queue(
        &rig,
        &Mutation::SaveDraft {
            draft_id: typing.id.clone(),
        },
    );
    let report = engine.outbox_once().unwrap();
    assert_eq!((report.completed, report.failed), (2, 0));
    assert!(rig.mock.requests().is_empty());
    assert!(rig.store.get_draft(rig.id(), &typing.id).unwrap().is_some());
}

#[test]
fn sending_delivers_the_message_with_attachments() {
    let rig = Rig::new(0);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    drain(&rig.rx);

    let dir = tempfile::tempdir().unwrap();
    let report_path = dir.path().join("report.pdf");
    let report_bytes: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&report_path, &report_bytes).unwrap();
    let notes_path = dir.path().join("notes.txt");
    std::fs::write(&notes_path, "línea uno\nline two\n").unwrap();

    let mut outgoing = draft(
        &rig,
        "local:send-1",
        "priya.raman@northwind.example",
        "Quarterly report – final",
        "Hi Priya,\n\nThe report is attached.\n\nAlex",
    );
    outgoing.to = vec![Address::new("Priya Raman", "priya.raman@northwind.example")];
    outgoing.cc = vec![Address::bare("marcus@northwind.example")];
    outgoing.bcc = vec![Address::bare("archive@example.com")];
    outgoing.attachments = vec![
        DraftAttachment {
            path: report_path,
            filename: "report.pdf".into(),
            mime_type: "application/pdf".into(),
            size: report_bytes.len() as u64,
        },
        DraftAttachment {
            path: notes_path,
            filename: "notes.txt".into(),
            mime_type: "text/plain".into(),
            size: 20,
        },
    ];
    rig.store.save_draft(&outgoing).unwrap();
    // Uploaded as a server draft first, as happens while composing.
    queue(
        &rig,
        &Mutation::SaveDraft {
            draft_id: outgoing.id.clone(),
        },
    );
    engine.outbox_once().unwrap();
    let remote_id = DraftId::new(rig.mock.drafts(EMAIL)[0].0.clone());
    queue(
        &rig,
        &Mutation::SendDraft {
            draft_id: remote_id.clone(),
            not_before: Timestamp::now(),
        },
    );
    let report = engine.outbox_once().unwrap();
    assert_eq!((report.completed, report.failed), (1, 0));

    // On the server: one sent message, no draft left.
    assert!(rig.mock.drafts(EMAIL).is_empty());
    let all = rig.mock.messages(EMAIL);
    assert_eq!(all.len(), 1);
    let sent = &all[0];
    assert!(sent.has_label("SENT") && !sent.has_label("DRAFT"));
    assert_eq!(sent.subject, "Quarterly report – final");
    assert_eq!(sent.from, Address::new(NAME, EMAIL));
    assert_eq!(
        sent.to,
        vec![Address::new("Priya Raman", "priya.raman@northwind.example")]
    );
    assert_eq!(sent.cc, vec![Address::bare("marcus@northwind.example")]);
    assert_eq!(sent.bcc, vec![Address::bare("archive@example.com")]);
    assert_eq!(
        sent.plain.as_deref().map(str::trim_end),
        Some("Hi Priya,\n\nThe report is attached.\n\nAlex")
    );
    assert!(sent.message_id.starts_with('<') && sent.message_id.ends_with("@example.com>"));
    assert_eq!(sent.attachments.len(), 2);
    assert_eq!(sent.attachments[0].0, "report.pdf");
    assert_eq!(sent.attachments[0].1, "application/pdf");
    assert_eq!(sent.attachments[0].2, report_bytes);
    assert_eq!(
        String::from_utf8(sent.attachments[1].2.clone()).unwrap(),
        "línea uno\nline two\n"
    );

    // Locally: the draft is gone, the message is under Sent with its body.
    assert!(rig.store.list_drafts(AccountScope::All).unwrap().is_empty());
    assert_eq!(
        thread_ids(rig.store(), rig.id(), "SENT"),
        vec![sent.thread_id.clone()]
    );
    let cached = rig
        .store
        .get_thread(&key(&rig, &sent.thread_id))
        .unwrap()
        .unwrap();
    assert!(cached.messages[0].body.is_some());
    assert_eq!(cached.messages[0].message.attachments.len(), 2);
    let events = drain(&rig.rx);
    assert!(events.iter().any(|e| matches!(
        e,
        ServiceEvent::MessageSent { draft_id, message_id, .. }
            if *draft_id == remote_id && message_id.as_str() == sent.id
    )));

    // The attachment can be downloaded back through the API.
    let attachment = &cached.messages[0].message.attachments[0];
    let bytes = rig
        .client()
        .get_attachment(&MessageId::new(sent.id.clone()), &attachment.id)
        .unwrap();
    assert_eq!(bytes, report_bytes);

    // A draft whose attachment vanished fails permanently with a clear
    // message instead of sending without it.
    let mut broken = draft(
        &rig,
        "local:broken",
        "tom.whitfield@example.org",
        "Photos",
        "attached",
    );
    broken.attachments = vec![DraftAttachment {
        path: dir.path().join("missing.jpg"),
        filename: "missing.jpg".into(),
        mime_type: "image/jpeg".into(),
        size: 10,
    }];
    rig.store.save_draft(&broken).unwrap();
    let id = queue(
        &rig,
        &Mutation::SendDraft {
            draft_id: broken.id.clone(),
            not_before: Timestamp::now(),
        },
    );
    let report = engine.outbox_once().unwrap();
    assert_eq!((report.completed, report.failed), (0, 1));
    let failure = drain(&rig.rx)
        .into_iter()
        .find_map(|e| match e {
            ServiceEvent::MutationFailed {
                mutation_id,
                message,
                ..
            } if mutation_id == id => Some(message),
            _ => None,
        })
        .unwrap();
    assert!(
        failure.starts_with("Could not send the message") && failure.contains("missing.jpg"),
        "{failure}"
    );
    assert_eq!(rig.mock.messages(EMAIL).len(), 1, "nothing was sent");
    assert!(
        rig.store.get_draft(rig.id(), &broken.id).unwrap().is_some(),
        "the draft is kept"
    );
}

#[test]
fn replies_stay_in_their_thread_with_reference_headers() {
    let rig = Rig::new(0);
    let engine = rig.engine();
    let (_, thread) = rig.mock.deliver(
        EMAIL,
        IncomingMail::new(
            sender(),
            "Contract renewal terms",
            "Can you confirm the dates?",
        ),
    );
    engine.sync_once().unwrap();
    let original = rig
        .store
        .get_thread(&key(&rig, &thread))
        .unwrap()
        .unwrap()
        .messages[0]
        .message
        .clone();
    let original_id = original
        .rfc822_message_id
        .clone()
        .expect("Message-ID is synced");

    let mut reply = draft(
        &rig,
        "local:reply",
        &sender().email,
        "Re: Contract renewal terms",
        "Confirmed: 1 March.",
    );
    reply.thread_id = Some(ThreadId::new(thread.clone()));
    reply.in_reply_to = Some(original_id.clone());
    reply.references = vec![original_id.clone()];
    reply.quoted = Some("> Can you confirm the dates?".into());
    rig.store.save_draft(&reply).unwrap();
    queue(
        &rig,
        &Mutation::SendDraft {
            draft_id: reply.id.clone(),
            not_before: Timestamp::now(),
        },
    );
    assert_eq!(engine.outbox_once().unwrap().completed, 1);

    let server = rig.mock.thread(EMAIL, &thread);
    assert_eq!(server.len(), 2, "the reply joined the conversation");
    let sent = &server[1];
    assert!(sent.has_label("SENT"));
    assert_eq!(sent.in_reply_to.as_deref(), Some(original_id.as_str()));
    assert_eq!(sent.references, vec![original_id.clone()]);
    assert_eq!(
        sent.plain.as_deref().map(str::trim_end),
        Some("Confirmed: 1 March.\n\n> Can you confirm the dates?")
    );
    let send_request = rig
        .mock
        .requests()
        .into_iter()
        .find(|r| r.path.ends_with("/messages/send"))
        .unwrap();
    assert_eq!(send_request.status, 200);

    let cached = rig.store.get_thread(&key(&rig, &thread)).unwrap().unwrap();
    assert_eq!(cached.summary.message_count, 2);
    assert_eq!(
        cached.messages[1].message.in_reply_to.as_deref(),
        Some(original_id.as_str())
    );
    assert_eq!(cached.messages[1].message.references, vec![original_id]);
    assert!(cached.messages[1].message.is_sent());

    // If the conversation was deleted meanwhile the reply still goes out.
    let (_, doomed) = rig
        .mock
        .deliver(EMAIL, IncomingMail::new(sender(), "Short-lived", "x"));
    let mut orphan = draft(
        &rig,
        "local:orphan",
        &sender().email,
        "Re: Short-lived",
        "Still replying",
    );
    orphan.thread_id = Some(ThreadId::new(doomed.clone()));
    rig.store.save_draft(&orphan).unwrap();
    rig.mock.delete_thread(EMAIL, &doomed);
    queue(
        &rig,
        &Mutation::SendDraft {
            draft_id: orphan.id.clone(),
            not_before: Timestamp::now(),
        },
    );
    assert_eq!(engine.outbox_once().unwrap().completed, 1);
    assert!(
        rig.mock
            .messages(EMAIL)
            .iter()
            .any(|m| m.subject == "Re: Short-lived" && m.has_label("SENT"))
    );
}

#[test]
fn large_messages_use_the_upload_endpoint() {
    let rig = Rig::new(0);
    let engine = rig.engine();
    engine.sync_once().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("video.bin");
    let bytes: Vec<u8> = (0..5_200_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    std::fs::write(&path, &bytes).unwrap();
    let mut big = draft(
        &rig,
        "local:big",
        "kenji@fabrikam.example",
        "Recording",
        "See attached.",
    );
    big.attachments = vec![DraftAttachment {
        path,
        filename: "video.bin".into(),
        mime_type: "application/octet-stream".into(),
        size: bytes.len() as u64,
    }];
    rig.store.save_draft(&big).unwrap();
    // The draft upload leaves the big attachment out...
    queue(
        &rig,
        &Mutation::SaveDraft {
            draft_id: big.id.clone(),
        },
    );
    engine.outbox_once().unwrap();
    let server_draft = rig.mock.drafts(EMAIL).remove(0);
    assert!(server_draft.1.attachments.is_empty());
    // ...the send includes it, through the multipart upload endpoint.
    queue(
        &rig,
        &Mutation::SendDraft {
            draft_id: DraftId::new(server_draft.0),
            not_before: Timestamp::now(),
        },
    );
    rig.mock.clear_requests();
    assert_eq!(engine.outbox_once().unwrap().completed, 1);
    let upload = rig
        .mock
        .requests()
        .into_iter()
        .find(|r| r.path.contains("/messages/send"))
        .unwrap();
    assert_eq!(upload.path, "/upload/gmail/v1/users/me/messages/send");
    assert_eq!(upload.query, "uploadType=multipart");
    let sent = rig
        .mock
        .messages(EMAIL)
        .into_iter()
        .find(|m| m.has_label("SENT"))
        .unwrap();
    assert_eq!(sent.attachments.len(), 1);
    assert!(
        sent.attachments[0].2 == bytes,
        "attachment bytes survive the upload"
    );
}

// ---------------------------------------------------------------------------
// Client endpoints not covered above
// ---------------------------------------------------------------------------

#[test]
fn client_endpoints_round_trip() {
    let rig = Rig::new(120);
    let client = rig.client();

    // Profile.
    let profile = client.profile().unwrap();
    assert_eq!(profile.email, EMAIL);
    assert_eq!(profile.threads_total as usize, rig.mock.thread_count(EMAIL));
    assert_eq!(profile.history_id, HistoryId(rig.mock.history_id(EMAIL)));

    // Labels: create, update, delete, errors.
    let spec = LabelSpec {
        name: "Clients/Fabrikam".into(),
        color: Some(LabelColor {
            background: "#16a766".into(),
            text: "#ffffff".into(),
        }),
        show_in_sidebar: true,
    };
    let created = client.create_label(&spec).unwrap();
    assert_eq!(created.name, "Clients/Fabrikam");
    assert_eq!(created.color, spec.color);
    assert!(matches!(
        client.create_label(&spec),
        Err(Error::Http { status: 409, .. })
    ));
    let renamed = client
        .update_label(
            &created.id,
            &LabelSpec {
                name: "Clients/Fabrikam Inc".into(),
                color: None,
                show_in_sidebar: false,
            },
        )
        .unwrap();
    assert_eq!(
        (
            renamed.name.as_str(),
            renamed.show_in_sidebar,
            &renamed.color
        ),
        ("Clients/Fabrikam Inc", false, &None)
    );
    assert!(
        client
            .list_labels()
            .unwrap()
            .iter()
            .any(|l| l.id == created.id)
    );
    client.delete_label(&created.id).unwrap();
    assert!(matches!(
        client.delete_label(&created.id),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        client.update_label(&LabelId::new("INBOX"), &spec),
        Err(Error::Http { status: 400, .. })
    ));

    // Listing: paging, labels, search queries.
    let mut collected = Vec::new();
    let mut token = None;
    loop {
        let page = client
            .list_thread_ids(&ListThreadsRequest {
                label_ids: vec![LabelId::new("INBOX")],
                max_results: 25,
                page_token: token.clone(),
                ..Default::default()
            })
            .unwrap();
        assert!(page.thread_ids.len() <= 25);
        collected.extend(page.thread_ids.into_iter().map(|t| t.0));
        token = page.next_page_token;
        if token.is_none() {
            break;
        }
    }
    assert_eq!(collected, rig.mock.thread_ids(EMAIL, "INBOX"));
    let search = client
        .list_thread_ids(&ListThreadsRequest {
            query: Some("from:ledgerly has:attachment".into()),
            max_results: 100,
            ..Default::default()
        })
        .unwrap();
    assert!(!search.thread_ids.is_empty());
    for id in &search.thread_ids {
        let messages = rig.mock.thread(EMAIL, id.as_str());
        assert!(
            messages
                .iter()
                .any(|m| m.from.email.contains("ledgerly") && !m.attachments.is_empty())
        );
    }

    // Threads and messages in both formats; missing ids are skipped.
    let wanted = vec![
        ThreadId::new(collected[0].clone()),
        ThreadId::new("0000missing"),
        ThreadId::new(collected[1].clone()),
    ];
    let metadata = client
        .get_threads(&wanted, MessageFormat::Metadata)
        .unwrap();
    assert_eq!(
        metadata.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
        vec![wanted[0].clone(), wanted[2].clone()]
    );
    assert!(
        metadata[0]
            .messages
            .iter()
            .all(|m| m.body.is_none() && !m.attachments_known)
    );
    assert!(!metadata[0].messages[0].message.subject.is_empty());
    let full = client
        .get_threads(&wanted[..1], MessageFormat::Full)
        .unwrap();
    assert!(
        full[0]
            .messages
            .iter()
            .all(|m| m.body.is_some() && m.attachments_known)
    );
    assert_eq!(
        full[0].messages[0].message.subject,
        metadata[0].messages[0].message.subject
    );
    assert_eq!(
        full[0].messages[0].message.from,
        metadata[0].messages[0].message.from
    );

    // Non-ASCII names and subjects survive header encoding.
    let (unicode_id, _) = rig.mock.deliver(
        EMAIL,
        IncomingMail::new(
            Address::new("Élodie Marchand", "elodie.marchand@example.net"),
            "Déjeuner à 12h – ça marche ?",
            "À bientôt",
        ),
    );
    let fetched = client
        .get_messages(
            &[MessageId::new(unicode_id.clone()), MessageId::new("nope")],
            MessageFormat::Metadata,
        )
        .unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].message.subject, "Déjeuner à 12h – ça marche ?");
    assert_eq!(
        fetched[0].message.from.name.as_deref(),
        Some("Élodie Marchand")
    );
    assert_eq!(fetched[0].message.snippet, "À bientôt");

    // Raw format parses to the same content.
    let raw = client.get_message_raw(&MessageId::new(unicode_id)).unwrap();
    assert_eq!(raw.message.subject, "Déjeuner à 12h – ça marche ?");
    assert_eq!(
        raw.body.unwrap().plain.as_deref().map(str::trim_end),
        Some("À bientôt")
    );

    // Tiny attachments are inlined in the payload and read by part id.
    let (tiny_id, _) = rig.mock.deliver(
        EMAIL,
        IncomingMail::new(sender(), "Key", "see file").attach(MockFile::new(
            "key.txt",
            "text/plain",
            b"abc123".to_vec(),
        )),
    );
    let tiny = client
        .get_messages(&[MessageId::new(tiny_id.clone())], MessageFormat::Full)
        .unwrap()
        .remove(0);
    let part = &tiny.message.attachments[0];
    assert!(
        part.id.as_str().is_empty(),
        "small parts have no attachment id"
    );
    assert_eq!(
        client
            .get_part_data(&MessageId::new(tiny_id), &part.part_id)
            .unwrap(),
        b"abc123"
    );

    // Server-side drafts: list, read, send through drafts.send.
    let drafts = client.list_drafts().unwrap();
    assert_eq!(drafts.len(), rig.mock.drafts(EMAIL).len());
    assert!(drafts.len() >= 2);
    let body = client.get_draft(&drafts[0].id).unwrap();
    assert!(body.message.is_draft() && body.body.is_some());
    let sent = client.send_draft(&drafts[0].id).unwrap();
    assert!(sent.label_ids.contains(&LabelId::new("SENT")));
    assert_eq!(client.list_drafts().unwrap().len(), drafts.len() - 1);
    assert!(matches!(
        client.send_draft(&DraftId::new("r0")),
        Err(Error::NotFound(_))
    ));

    // batchModify with an unknown id fails as a whole.
    assert!(matches!(
        client.modify_messages(
            &[MessageId::new("nope")],
            &LabelDelta::new(&["STARRED"], &[])
        ),
        Err(Error::NotFound(_))
    ));
}
