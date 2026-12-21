//! IDLE push: new mail within a second, keep-alive, cancellation, and
//! recovery from a connection dropped while idling.

mod common;

use common::{Cache, mail, mid, open, open_with, tuning};
use rumomail_core::backend::{MailBackend, PushSignal};
use rumomail_core::{CancelToken, Error};
use rumomail_imap::Tuning;
use rumomail_imap::mock::{MockConfig, MockServer};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Run `wait_for_push` on its own thread, as the push loop does.
fn wait_in_background(
    backend: Arc<dyn MailBackend>,
    timeout: Duration,
    cancel: CancelToken,
) -> std::thread::JoinHandle<(rumomail_core::Result<PushSignal>, Duration)> {
    std::thread::spawn(move || {
        let started = Instant::now();
        let result = backend.wait_for_push(timeout, &cancel);
        (result, started.elapsed())
    })
}

#[test]
fn new_mail_is_announced_within_a_second() {
    let server = MockServer::gmail();
    server.seed(5, 1);
    let client = open(&server);
    let mut cache = Cache::new();
    cache.initial_sync(client.backend.as_ref()).unwrap();

    let waiter = wait_in_background(
        client.backend.clone(),
        Duration::from_secs(20),
        CancelToken::new(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle", || {
        server.idling() == 1
    });
    let delivered_at = Instant::now();
    let id = server.deliver(&mail("Grace", "Ping", "are you there?"));
    let (result, _) = waiter.join().unwrap();
    let latency = delivered_at.elapsed();
    assert_eq!(result.unwrap(), PushSignal::Changed);
    assert!(latency < Duration::from_secs(1), "push took {latency:?}");

    // The signal only says "look"; the sync brings the message.
    let applied = cache.sync(client.backend.as_ref()).unwrap();
    assert_eq!(applied.added, [mid(id)].into_iter().collect());
    // The push connection idles on the Inbox and is separate from the
    // connections that do the work.
    assert!(
        server
            .log()
            .iter()
            .any(|l| l.starts_with("SELECT \"INBOX\""))
    );
    assert_eq!(server.idling(), 0);
}

#[test]
fn flag_changes_and_removals_by_another_client_also_wake_the_client() {
    let server = MockServer::gmail();
    let id = server.deliver(&mail("Grace", "Read me", "x"));
    let other = server.deliver(&mail("Kenji", "Remove me", "y"));
    let client = open(&server);

    let waiter = wait_in_background(
        client.backend.clone(),
        Duration::from_secs(20),
        CancelToken::new(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle", || {
        server.idling() == 1
    });
    server.set_flags(id, &["\\Seen"], &[]);
    assert_eq!(waiter.join().unwrap().0.unwrap(), PushSignal::Changed);

    let waiter = wait_in_background(
        client.backend.clone(),
        Duration::from_secs(20),
        CancelToken::new(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle", || {
        server.idling() == 1
    });
    server.expunge(other);
    assert_eq!(waiter.join().unwrap().0.unwrap(), PushSignal::Changed);
}

#[test]
fn mail_that_arrives_between_two_waits_is_not_missed() {
    let server = MockServer::gmail();
    let client = open(&server);
    let backend = client.backend.as_ref();
    // First wait: nothing happens.
    let quiet = backend
        .wait_for_push(Duration::from_millis(300), &CancelToken::new())
        .unwrap();
    assert_eq!(quiet, PushSignal::Quiet);
    // Nobody is idling now.
    assert_eq!(server.idling(), 0);
    server.deliver(&mail("Grace", "In between", "x"));
    let started = Instant::now();
    let signal = backend
        .wait_for_push(Duration::from_secs(20), &CancelToken::new())
        .unwrap();
    assert_eq!(signal, PushSignal::Changed);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    // One connection was enough for both waits.
    assert_eq!(server.imap_connections_total(), 1);
}

#[test]
fn a_quiet_wait_times_out_and_can_be_cancelled() {
    let server = MockServer::gmail();
    let client = open(&server);

    let started = Instant::now();
    let signal = client
        .backend
        .wait_for_push(Duration::from_millis(400), &CancelToken::new())
        .unwrap();
    assert_eq!(signal, PushSignal::Quiet);
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(380) && took < Duration::from_secs(3),
        "{took:?}"
    );

    let cancel = CancelToken::new();
    let waiter = wait_in_background(
        client.backend.clone(),
        Duration::from_secs(60),
        cancel.clone(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle", || {
        server.idling() == 1
    });
    let cancelled_at = Instant::now();
    cancel.cancel();
    let (result, _) = waiter.join().unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert!(cancelled_at.elapsed() < Duration::from_secs(1));
    common::eventually(Duration::from_secs(2), "IDLE to end", || {
        server.idling() == 0
    });

    // Already cancelled: returns at once, without touching the network.
    let before = server.log().len();
    let result = client
        .backend
        .wait_for_push(Duration::from_secs(60), &cancel);
    assert!(matches!(result, Err(Error::Cancelled)));
    assert_eq!(server.log().len(), before);
}

#[test]
fn idle_is_renewed_before_the_server_would_end_it() {
    let server = MockServer::gmail();
    let quick = Tuning {
        idle_refresh: Duration::from_millis(150),
        ..tuning()
    };
    let client = open_with(&server, server.settings(), quick);
    let signal = client
        .backend
        .wait_for_push(Duration::from_millis(700), &CancelToken::new())
        .unwrap();
    assert_eq!(signal, PushSignal::Quiet);
    let idles = server.count("IDLE");
    assert!((3..=6).contains(&idles), "IDLE was issued {idles} times");
    assert_eq!(
        server.imap_connections_total(),
        1,
        "renewed on the same connection"
    );

    // Still listening after the renewals.
    let waiter = wait_in_background(
        client.backend.clone(),
        Duration::from_secs(20),
        CancelToken::new(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle", || {
        server.idling() == 1
    });
    std::thread::sleep(Duration::from_millis(200));
    server.deliver(&mail("Grace", "Late", "x"));
    assert_eq!(waiter.join().unwrap().0.unwrap(), PushSignal::Changed);
}

#[test]
fn a_connection_dropped_while_idling_is_reported_and_replaced() {
    let server = MockServer::gmail();
    server.seed(3, 2);
    let client = open(&server);
    let mut cache = Cache::new();
    cache.initial_sync(client.backend.as_ref()).unwrap();

    let waiter = wait_in_background(
        client.backend.clone(),
        Duration::from_secs(30),
        CancelToken::new(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle", || {
        server.idling() == 1
    });
    let dropped_at = Instant::now();
    server.drop_idle();
    let (result, _) = waiter.join().unwrap();
    let err = result.expect_err("the wait must not pretend to be quiet");
    assert!(matches!(err, Error::Network(_)), "{err}");
    assert!(err.is_transient());
    assert!(
        dropped_at.elapsed() < Duration::from_secs(1),
        "noticed after {:?}",
        dropped_at.elapsed()
    );

    // Mail that came while nobody listened is found by the sync the push
    // loop runs after a failure, and the next wait works again.
    let missed = server.deliver(&mail("Grace", "During the outage", "x"));
    let applied = cache.sync(client.backend.as_ref()).unwrap();
    assert_eq!(applied.added, [mid(missed)].into_iter().collect());

    let connections = server.imap_connections_total();
    let waiter = wait_in_background(
        client.backend.clone(),
        Duration::from_secs(30),
        CancelToken::new(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle again", || {
        server.idling() == 1
    });
    assert_eq!(
        server.imap_connections_total(),
        connections + 1,
        "a new push connection"
    );
    server.deliver(&mail("Kenji", "After the outage", "y"));
    assert_eq!(waiter.join().unwrap().0.unwrap(), PushSignal::Changed);
}

#[test]
fn the_server_going_away_entirely_is_a_network_error_until_it_is_back() {
    let server = MockServer::gmail();
    let client = open(&server);
    let waiter = wait_in_background(
        client.backend.clone(),
        Duration::from_secs(30),
        CancelToken::new(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle", || {
        server.idling() == 1
    });
    server.drop_connections();
    let err = waiter.join().unwrap().0.expect_err("dropped");
    assert!(err.is_transient(), "{err}");
    // Work connections were dropped too; the next call reconnects.
    assert!(client.backend.profile().is_ok() || client.backend.profile().is_ok());
    assert_eq!(
        client
            .backend
            .wait_for_push(Duration::from_millis(200), &CancelToken::new())
            .unwrap(),
        PushSignal::Quiet
    );
}

#[test]
fn closing_the_backend_ends_a_wait() {
    let server = MockServer::gmail();
    let client = open(&server);
    let waiter = wait_in_background(
        client.backend.clone(),
        Duration::from_secs(30),
        CancelToken::new(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle", || {
        server.idling() == 1
    });
    let closed_at = Instant::now();
    client.backend.close();
    let (result, _) = waiter.join().unwrap();
    assert!(closed_at.elapsed() < Duration::from_secs(1));
    assert!(
        matches!(result, Ok(PushSignal::Quiet) | Ok(PushSignal::Changed)),
        "{result:?}"
    );
    common::eventually(Duration::from_secs(2), "connections to close", || {
        server.imap_connections_open() == 0
    });
}

#[test]
fn a_server_without_idle_says_so_and_the_capabilities_agree() {
    let server = MockServer::start(MockConfig {
        idle: false,
        ..MockConfig::plain()
    });
    let client = open(&server);
    let err = client
        .backend
        .wait_for_push(Duration::from_secs(5), &CancelToken::new())
        .unwrap_err();
    assert!(err.is_unavailable(), "{err}");
    assert!(!client.backend.capabilities().push);
    assert_eq!(server.count("IDLE"), 0);

    let with_idle = MockServer::plain();
    let client = open(&with_idle);
    client.backend.profile().unwrap();
    assert!(client.backend.capabilities().push);
}

/// Run `wait_for_push` on a thread of its own and report how many of that
/// thread's waits ended without data from the server.
fn wait_counting_wakeups(
    backend: Arc<dyn MailBackend>,
    timeout: Duration,
    cancel: CancelToken,
) -> std::thread::JoinHandle<(rumomail_core::Result<PushSignal>, Duration, u64)> {
    std::thread::spawn(move || {
        // Connect first so only the wait itself is counted.
        backend.profile().unwrap();
        let before = rumomail_imap::net::thread_idle_wakeups();
        let started = Instant::now();
        let result = backend.wait_for_push(timeout, &cancel);
        let wakeups = rumomail_imap::net::thread_idle_wakeups() - before;
        (result, started.elapsed(), wakeups)
    })
}

#[test]
fn an_idle_account_costs_no_wakeups_until_its_timeout() {
    // Three accounts idling at once, as in the app; each wait sleeps in the
    // kernel for its whole length. With the old 100 ms polling slice each
    // would have woken about 15 times.
    let servers: Vec<MockServer> = (0..3).map(|_| MockServer::gmail()).collect();
    let clients: Vec<_> = servers.iter().map(open).collect();
    let window = Duration::from_millis(1500);
    let waiters: Vec<_> = clients
        .iter()
        .map(|c| wait_counting_wakeups(c.backend.clone(), window, CancelToken::new()))
        .collect();
    for waiter in waiters {
        let (result, took, wakeups) = waiter.join().unwrap();
        assert_eq!(result.unwrap(), PushSignal::Quiet);
        assert!(took >= Duration::from_millis(1450), "{took:?}");
        // The timeout itself is the only wake-up.
        assert!(wakeups <= 1, "{wakeups} wake-ups in {took:?}");
    }
}

#[test]
fn cancelling_a_wait_wakes_it_at_once() {
    let server = MockServer::gmail();
    let client = open(&server);
    let cancel = CancelToken::new();
    let waiter = wait_counting_wakeups(
        client.backend.clone(),
        Duration::from_secs(60),
        cancel.clone(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle", || {
        server.idling() == 1
    });
    // Let the wait settle into its sleep.
    std::thread::sleep(Duration::from_millis(300));
    let cancelled_at = Instant::now();
    cancel.cancel();
    let (result, _, wakeups) = waiter.join().unwrap();
    let latency = cancelled_at.elapsed();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    // No polling slice to sit out: the hook writes to the wait's pipe.
    assert!(
        latency < Duration::from_millis(50),
        "cancel took {latency:?}"
    );
    assert!(wakeups <= 1, "{wakeups} wake-ups");
}

#[test]
fn closing_the_backend_wakes_a_wait_at_once() {
    let server = MockServer::gmail();
    let client = open(&server);
    let waiter = wait_counting_wakeups(
        client.backend.clone(),
        Duration::from_secs(60),
        CancelToken::new(),
    );
    common::eventually(Duration::from_secs(5), "the client to idle", || {
        server.idling() == 1
    });
    std::thread::sleep(Duration::from_millis(200));
    let closed_at = Instant::now();
    client.backend.close();
    let (result, _, wakeups) = waiter.join().unwrap();
    assert!(
        matches!(result, Ok(PushSignal::Quiet) | Ok(PushSignal::Changed)),
        "{result:?}"
    );
    // One round trip for DONE, not a polling slice.
    let latency = closed_at.elapsed();
    assert!(
        latency < Duration::from_millis(100),
        "close took {latency:?}"
    );
    assert!(wakeups <= 1, "{wakeups} wake-ups");
}
