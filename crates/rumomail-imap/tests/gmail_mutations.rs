//! Every mutation the outbox performs, against the Gmail personality:
//! what the server holds afterwards, what the next sync reports, drafts,
//! sending, and the failures the outbox has to tell apart.

mod common;

use common::{
    ALL, Cache, DRAFTS, SENT, TRASH, gmail_labels, mail, mid, open, open_with, tid, tuning,
};
use rumomail_core::Error;
use rumomail_core::backend::{ListThreadsRequest, MailBackend, MessageFormat};
use rumomail_core::ids::{DraftId, LabelId, MessageId, ThreadId};
use rumomail_core::model::system_labels as sys;
use rumomail_core::mutation::LabelDelta;
use rumomail_imap::Tuning;
use rumomail_imap::mock::{MockAction, MockServer};
use std::collections::BTreeSet;

fn delta(add: &[&str], remove: &[&str]) -> LabelDelta {
    LabelDelta::new(add, remove)
}

/// A two-message conversation in the Inbox, unread.
fn conversation(server: &MockServer) -> (u64, u64, ThreadId) {
    let first = mail("Grace", "Compiler", "first").with_id("<m1@x>").at(100);
    let second = mail("Grace", "Re: Compiler", "second")
        .with_id("<m2@x>")
        .at(200)
        .reply_to(&first);
    let a = server.put_labelled(&first, &["\\Inbox"], &[]);
    let b = server.put_labelled(&second, &["\\Inbox"], &[]);
    let thread = tid(server.message(a).unwrap().thread_id);
    (a, b, thread)
}

#[test]
fn read_star_archive_and_labels_round_trip_through_the_server() {
    let server = MockServer::gmail();
    let (a, b, thread) = conversation(&server);
    let other = server.put_labelled(&mail("Kenji", "Untouched", "x").at(300), &["\\Inbox"], &[]);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let threads = std::slice::from_ref(&thread);
    let check = |cache: &mut Cache, what: &str| {
        let applied = cache.sync(backend).unwrap();
        assert!(!applied.resynced, "{what}");
        assert!(
            applied.added.is_empty() && applied.deleted.is_empty(),
            "{what}: {applied:?}"
        );
        cache.assert_matches_gmail(&server);
        applied
    };
    let has = |id: u64, flag: &str| server.message(id).unwrap().has_flag(flag);
    let labelled = |id: u64, label: &str| server.message(id).unwrap().has_label(label);

    // Mark the conversation read.
    backend
        .modify_threads(threads, &delta(&[], &[sys::UNREAD]))
        .unwrap();
    assert!(has(a, "\\Seen") && has(b, "\\Seen"));
    assert!(!has(other, "\\Seen"));
    let applied = check(&mut cache, "read");
    assert_eq!(applied.relabelled, [mid(a), mid(b)].into_iter().collect());

    // Mark one message unread again.
    backend
        .modify_messages(&[mid(b)], &delta(&[sys::UNREAD], &[]))
        .unwrap();
    assert!(has(a, "\\Seen") && !has(b, "\\Seen"));
    check(&mut cache, "unread");

    // Star and unstar.
    backend
        .modify_messages(&[mid(a)], &delta(&[sys::STARRED], &[]))
        .unwrap();
    assert!(has(a, "\\Flagged") && !has(b, "\\Flagged"));
    assert!(
        cache_after(&mut cache, backend)
            .labels(&mid(a))
            .contains(sys::STARRED)
    );
    backend
        .modify_threads(threads, &delta(&[], &[sys::STARRED]))
        .unwrap();
    assert!(!has(a, "\\Flagged"));
    check(&mut cache, "unstar");

    // Archive: out of the Inbox, still in All Mail, same ids.
    backend
        .modify_threads(threads, &delta(&[], &[sys::INBOX]))
        .unwrap();
    assert!(!labelled(a, "\\Inbox") && !labelled(b, "\\Inbox"));
    assert!(server.message(a).unwrap().in_mailbox(ALL));
    assert!(labelled(other, "\\Inbox"));
    check(&mut cache, "archive");
    assert!(!cache.labels(&mid(a)).contains(sys::INBOX));

    // Move back to the Inbox.
    backend
        .modify_threads(threads, &delta(&[sys::INBOX], &[]))
        .unwrap();
    assert!(labelled(a, "\\Inbox") && labelled(b, "\\Inbox"));
    check(&mut cache, "unarchive");

    // Add a user label that does not exist yet, plus the snooze label;
    // remove the Inbox in the same change (how snoozing is stored).
    backend
        .modify_threads(
            threads,
            &delta(&["Projects/Apollo", "Romail/Snoozed"], &[sys::INBOX]),
        )
        .unwrap();
    for id in [a, b] {
        let m = server.message(id).unwrap();
        assert!(
            m.has_label("Projects/Apollo") && m.has_label("Romail/Snoozed"),
            "{m:?}"
        );
        assert!(!m.has_label("\\Inbox"));
    }
    check(&mut cache, "label + snooze");
    assert!(cache.labels(&mid(b)).contains("Romail/Snoozed"));
    let listed: BTreeSet<String> = backend
        .list_labels()
        .unwrap()
        .into_iter()
        .map(|l| l.id.as_str().to_owned())
        .collect();
    assert!(
        listed.contains("Projects/Apollo") && listed.contains("Romail/Snoozed"),
        "{listed:?}"
    );

    // Un-snooze: label off, back in the Inbox, marked unread.
    backend
        .modify_threads(
            threads,
            &delta(&[sys::INBOX, sys::UNREAD], &["Romail/Snoozed"]),
        )
        .unwrap();
    let m = server.message(a).unwrap();
    assert!(m.has_label("\\Inbox") && !m.has_label("Romail/Snoozed") && !m.has_flag("\\Seen"));
    assert!(m.has_label("Projects/Apollo"), "other labels are untouched");
    check(&mut cache, "unsnooze");

    // Important is a label like any other.
    backend
        .modify_messages(&[mid(a)], &delta(&[sys::IMPORTANT], &[]))
        .unwrap();
    assert!(labelled(a, "\\Important"));
    check(&mut cache, "important");

    // Doing the same thing twice (a retried outbox entry) changes nothing.
    backend
        .modify_threads(threads, &delta(&[], &[sys::UNREAD]))
        .unwrap();
    backend
        .modify_threads(threads, &delta(&[], &[sys::UNREAD]))
        .unwrap();
    check(&mut cache, "idempotent");
    assert_eq!(
        gmail_labels(&server.message(other).unwrap()),
        cache.labels(&mid(other))
    );

    // Ids that no longer exist are not an error (the message may have been
    // deleted elsewhere while the change waited in the outbox).
    backend
        .modify_messages(&[MessageId::new("1234abcd")], &delta(&[], &[sys::UNREAD]))
        .unwrap();
    backend
        .modify_threads(
            &[ThreadId::new("local:not-a-server-id")],
            &delta(&[], &[sys::UNREAD]),
        )
        .unwrap();
}

fn cache_after<'a>(cache: &'a mut Cache, backend: &dyn MailBackend) -> &'a Cache {
    cache.sync(backend).unwrap();
    cache
}

#[test]
fn trash_untrash_and_spam_move_the_whole_conversation() {
    let server = MockServer::gmail();
    let (a, b, thread) = conversation(&server);
    server.set_labels(a, &["Work"], &[]);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let threads = std::slice::from_ref(&thread);

    backend.trash_threads(threads).unwrap();
    for id in [a, b] {
        let m = server.message(id).expect("trashing keeps the message");
        assert_eq!(m.mailboxes, vec![TRASH.to_owned()], "{m:?}");
    }
    let applied = cache.sync(backend).unwrap();
    assert!(!applied.resynced);
    assert!(
        applied.deleted.is_empty(),
        "moved, not deleted: {applied:?}"
    );
    assert!(cache.labels(&mid(a)).contains(sys::TRASH));
    cache.assert_matches_gmail(&server);
    // Same ids before and after: nothing the UI holds went stale.
    assert!(cache.messages.contains_key(&mid(a)) && cache.messages.contains_key(&mid(b)));

    // The Trash view lists it; the normal listing does not.
    let page = |labels: &[&str], spam_trash: bool| {
        backend
            .list_thread_ids(&ListThreadsRequest {
                label_ids: labels.iter().map(|l| LabelId::new(*l)).collect(),
                query: None,
                page_token: None,
                max_results: 20,
                include_spam_trash: spam_trash,
            })
            .unwrap()
            .thread_ids
    };
    assert_eq!(page(&[sys::TRASH], false), vec![thread.clone()]);
    assert!(page(&[], false).is_empty());

    backend.untrash_threads(threads).unwrap();
    for id in [a, b] {
        let m = server.message(id).unwrap();
        assert!(m.in_mailbox(ALL) && !m.in_mailbox(TRASH), "{m:?}");
    }
    assert!(
        server.message(a).unwrap().has_label("Work"),
        "labels survive the Trash"
    );
    let applied = cache.sync(backend).unwrap();
    assert!(
        !applied.resynced && applied.deleted.is_empty(),
        "{applied:?}"
    );
    assert!(!cache.labels(&mid(a)).contains(sys::TRASH));
    cache.assert_matches_gmail(&server);

    // Report as spam, then "not spam".
    backend
        .modify_threads(threads, &delta(&[sys::SPAM], &[sys::INBOX]))
        .unwrap();
    assert_eq!(
        server.message(a).unwrap().mailboxes,
        vec![common::SPAM.to_owned()]
    );
    cache.sync(backend).unwrap();
    assert!(cache.labels(&mid(b)).contains(sys::SPAM));
    cache.assert_matches_gmail(&server);
    backend
        .modify_threads(threads, &delta(&[sys::INBOX], &[sys::SPAM]))
        .unwrap();
    let m = server.message(a).unwrap();
    assert!(m.in_mailbox(ALL) && m.has_label("\\Inbox"), "{m:?}");
    cache.sync(backend).unwrap();
    cache.assert_matches_gmail(&server);

    // Trashing one message of a conversation leaves the other.
    backend
        .modify_messages(&[mid(b)], &delta(&[sys::TRASH], &[]))
        .unwrap();
    assert!(server.message(b).unwrap().in_mailbox(TRASH));
    assert!(server.message(a).unwrap().in_mailbox(ALL));
    cache.sync(backend).unwrap();
    cache.assert_matches_gmail(&server);
}

fn draft(subject: &str, body: &str, id: &str) -> Vec<u8> {
    format!(
        "From: Ada <ada@gmail.com>\r\nTo: grace@example.com\r\nSubject: {subject}\r\nMessage-ID: {id}\r\nDate: Sat, 19 Dec 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    )
    .into_bytes()
}

#[test]
fn drafts_are_saved_replaced_and_deleted_without_leaving_copies() {
    let server = MockServer::gmail();
    server.seed(4, 3);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let before = server.messages().len();

    let saved = backend
        .create_draft(&draft("Plan", "first version", "<d1@rumomail>"), None)
        .unwrap();
    let on_server = server.in_mailbox(DRAFTS);
    assert_eq!(on_server.len(), 1);
    assert_eq!(saved.message_id, mid(on_server[0].id));
    assert_eq!(saved.id.as_str(), saved.message_id.as_str());
    assert!(on_server[0].has_flag("\\Draft") && on_server[0].has_flag("\\Seen"));
    let applied = cache.sync(backend).unwrap();
    assert_eq!(
        applied.added,
        [saved.message_id.clone()].into_iter().collect()
    );
    assert!(cache.labels(&saved.message_id).contains(sys::DRAFT));
    assert!(!cache.labels(&saved.message_id).contains(sys::UNREAD));
    let fetched = backend
        .get_messages(std::slice::from_ref(&saved.message_id), MessageFormat::Full)
        .unwrap();
    assert_eq!(fetched[0].message.subject, "Plan");
    assert!(
        fetched[0]
            .body
            .as_ref()
            .unwrap()
            .plain
            .as_deref()
            .unwrap()
            .contains("first version")
    );

    // Saving again replaces it: one draft on the server, a new id, the old
    // one gone for good (not lingering in All Mail or the Trash).
    let updated = backend
        .update_draft(
            &saved.id,
            &draft("Plan", "second version", "<d1@rumomail>"),
            None,
        )
        .unwrap();
    assert_ne!(updated.message_id, saved.message_id);
    let on_server = server.in_mailbox(DRAFTS);
    assert_eq!(on_server.len(), 1, "{on_server:?}");
    assert_eq!(mid(on_server[0].id), updated.message_id);
    assert_eq!(server.messages().len(), before + 1);
    assert!(server.in_mailbox(TRASH).is_empty());
    let applied = cache.sync(backend).unwrap();
    assert!(!applied.resynced);
    assert_eq!(
        applied.added,
        [updated.message_id.clone()].into_iter().collect()
    );
    assert_eq!(
        applied.deleted,
        [saved.message_id.clone()].into_iter().collect()
    );
    cache.assert_matches_gmail(&server);
    let text = String::from_utf8(server.raw(on_server[0].id).unwrap()).unwrap();
    assert!(text.contains("second version") && !text.contains("first version"));

    // Updating a draft that vanished meanwhile still saves the new text.
    let again = backend
        .update_draft(
            &DraftId::new("deadbeef"),
            &draft("Other", "text", "<d2@rumomail>"),
            None,
        )
        .unwrap();
    assert_eq!(server.in_mailbox(DRAFTS).len(), 2);

    backend.delete_draft(&updated.id).unwrap();
    backend.delete_draft(&again.id).unwrap();
    assert!(server.in_mailbox(DRAFTS).is_empty());
    assert_eq!(server.messages().len(), before, "nothing left behind");
    // Deleting it twice is fine.
    backend.delete_draft(&updated.id).unwrap();
    let applied = cache.sync(backend).unwrap();
    assert!(applied.deleted.contains(&updated.message_id));
    cache.assert_matches_gmail(&server);

    // IMAP cannot send a stored draft; the engine sends the message itself.
    assert!(
        backend
            .send_draft(&updated.id)
            .unwrap_err()
            .is_unavailable()
    );
}

fn outgoing(id: &str) -> Vec<u8> {
    format!(
        "From: Ada <ada@gmail.com>\r\nTo: Grace Hopper <grace@example.com>, kenji@example.com\r\nCc: priya@example.com\r\nBcc: secret@example.com\r\nSubject: Launch\r\nMessage-ID: {id}\r\nDate: Sat, 19 Dec 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nWe launch on Monday.\r\n.\r\n.. two dots\r\nBye\r\n"
    )
    .into_bytes()
}

#[test]
fn sending_goes_through_smtp_and_gmail_files_the_only_sent_copy() {
    let server = MockServer::gmail();
    server.seed(3, 4);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    server.clear_log();

    let sent = backend
        .send_message(&outgoing("<launch-1@rumomail>"), None)
        .unwrap();

    // What the SMTP server got.
    let accepted = server.sent();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].from, "ada@gmail.com");
    assert_eq!(
        accepted[0].recipients,
        [
            "grace@example.com",
            "kenji@example.com",
            "priya@example.com",
            "secret@example.com"
        ]
    );
    let transmitted = String::from_utf8(accepted[0].data.clone()).unwrap();
    assert!(
        !transmitted.to_ascii_lowercase().contains("bcc"),
        "Bcc must not be transmitted"
    );
    assert!(!transmitted.contains("secret@example.com"));
    assert!(
        transmitted.contains("\r\n.\r\n.. two dots\r\nBye\r\n"),
        "dot-stuffing is undone intact"
    );
    assert!(transmitted.contains("Message-ID: <launch-1@rumomail>"));

    // Exactly one copy on the server, the one Gmail filed; the client
    // appended nothing.
    let copies = server.by_message_id("<launch-1@rumomail>");
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert!(copies[0].has_label("\\Sent"));
    assert_eq!(server.count("APPEND"), 0, "{:?}", server.log());
    assert_eq!(sent.id, mid(copies[0].id));
    assert_eq!(sent.thread_id, tid(copies[0].thread_id));
    assert!(sent.label_ids.iter().any(|l| l.as_str() == sys::SENT));

    // The next sync brings the sent copy with the same id.
    let applied = cache.sync(backend).unwrap();
    assert_eq!(applied.added, [sent.id.clone()].into_iter().collect());
    cache.assert_matches_gmail(&server);
    assert_eq!(server.in_mailbox(SENT).len(), 1);

    // The engine's own lookup finds it too.
    let found = backend
        .list_thread_ids(&ListThreadsRequest {
            label_ids: Vec::new(),
            query: Some("rfc822msgid:<launch-1@rumomail>".into()),
            page_token: None,
            max_results: 5,
            include_spam_trash: false,
        })
        .unwrap();
    assert_eq!(found.thread_ids, vec![sent.thread_id.clone()]);

    // A reply joins the conversation it answers.
    let incoming = mail("Grace", "Question", "when?").with_id("<q1@x>");
    let question = server.deliver(&incoming);
    let reply = b"From: ada@gmail.com\r\nTo: grace@example.com\r\nSubject: Re: Question\r\nMessage-ID: <a1@rumomail>\r\nIn-Reply-To: <q1@x>\r\nReferences: <q1@x>\r\n\r\nMonday.\r\n";
    let thread = tid(server.message(question).unwrap().thread_id);
    let sent = backend.send_message(reply, Some(&thread)).unwrap();
    assert_eq!(sent.thread_id, thread);
    assert_eq!(server.by_message_id("<a1@rumomail>").len(), 1);
}

#[test]
fn send_failures_tell_the_outbox_whether_to_retry() {
    let server = MockServer::gmail();
    let client = open(&server);
    let backend = client.backend.as_ref();
    let message = outgoing("<retry-1@rumomail>");

    // 4xx: try again later.
    server.smtp_fail_next(
        "BODY",
        1,
        MockAction::Reply("451 4.3.0 Temporary system problem. Try again later".into()),
    );
    let err = backend.send_message(&message, None).unwrap_err();
    assert!(err.is_transient(), "{err}");
    assert!(server.sent().is_empty());

    // 5xx: permanent, show the server's words.
    server.smtp_fail_next(
        "RCPT",
        1,
        MockAction::Reply(
            "550 5.1.1 The email account that you tried to reach does not exist.".into(),
        ),
    );
    let err = backend.send_message(&message, None).unwrap_err();
    assert!(!err.is_transient(), "{err}");
    assert!(
        matches!(&err, Error::Http { status: 400, message } if message.contains("does not exist")),
        "{err}"
    );
    assert!(server.sent().is_empty());

    // The password stopped working.
    server.set_smtp_login_failure(Some("535 5.7.8 Username and Password not accepted."));
    let err = backend.send_message(&message, None).unwrap_err();
    assert!(err.needs_reauth(), "{err}");
    assert!(!format!("{err} {err:?}").contains(server.password()));
    server.set_smtp_login_failure(None);

    // The connection dies before the server confirmed: not sent, retry.
    server.smtp_fail_next("DATA", 1, MockAction::Drop);
    let err = backend.send_message(&message, None).unwrap_err();
    assert!(err.is_transient(), "{err}");
    assert!(server.sent().is_empty());

    // No recipients: refused before any connection is made.
    let before = server.smtp_log().len();
    let err = backend
        .send_message(b"From: ada@gmail.com\r\nSubject: nobody\r\n\r\nx\r\n", None)
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err}");
    assert_eq!(server.smtp_log().len(), before);

    // And after all that, the retry goes through exactly once.
    backend.send_message(&message, None).unwrap();
    assert_eq!(server.sent().len(), 1);
    assert_eq!(server.by_message_id("<retry-1@rumomail>").len(), 1);
}

#[test]
fn a_sent_message_is_reported_even_when_the_stored_copy_cannot_be_found() {
    let server = MockServer::gmail();
    let client = open(&server);
    // IMAP is unreachable right after the SMTP server accepted the mail.
    server.fail_next("UID SEARCH", usize::MAX, MockAction::Drop);
    let sent = client
        .backend
        .send_message(&outgoing("<lost-copy@rumomail>"), None)
        .expect("the message was sent; failing now would send it twice");
    assert!(sent.id.as_str().starts_with("local:"), "{sent:?}");
    assert!(sent.label_ids.iter().any(|l| l.as_str() == sys::SENT));
    assert_eq!(server.sent().len(), 1);
}

#[test]
fn a_refused_command_is_an_error_and_the_connection_stays_usable() {
    let server = MockServer::gmail();
    let (a, _, thread) = conversation(&server);
    let client = open(&server);
    let backend = client.backend.as_ref();
    backend.profile().unwrap();
    let connections = server.imap_connections_total();

    server.fail_next(
        "UID STORE",
        1,
        MockAction::Reply("NO [UNAVAILABLE] Temporary System Error".into()),
    );
    let err = backend
        .modify_threads(std::slice::from_ref(&thread), &delta(&[], &[sys::UNREAD]))
        .unwrap_err();
    assert!(err.is_transient(), "{err}");
    assert!(!server.message(a).unwrap().has_flag("\\Seen"));

    server.fail_next(
        "UID STORE",
        1,
        MockAction::Reply("NO [OVERQUOTA] Quota exceeded".into()),
    );
    let err = backend
        .modify_threads(std::slice::from_ref(&thread), &delta(&[], &[sys::UNREAD]))
        .unwrap_err();
    assert!(!err.is_transient(), "{err}");

    backend
        .modify_threads(std::slice::from_ref(&thread), &delta(&[], &[sys::UNREAD]))
        .unwrap();
    assert!(server.message(a).unwrap().has_flag("\\Seen"));
    assert_eq!(
        server.imap_connections_total(),
        connections,
        "a refusal does not cost the connection"
    );
}

#[test]
fn a_connection_dropped_mid_fetch_is_a_retryable_error_and_the_retry_succeeds() {
    let server = MockServer::gmail();
    server.seed(25, 6);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let page = backend
        .list_thread_ids(&ListThreadsRequest {
            max_results: 20,
            ..Default::default()
        })
        .unwrap();

    for action in [MockAction::DropMidResponse, MockAction::Drop] {
        server.fail_next("UID FETCH", 1, action.clone());
        let err = backend
            .get_threads(&page.thread_ids, MessageFormat::Full)
            .unwrap_err();
        assert!(matches!(err, Error::Network(_)), "{action:?}: {err}");
        assert!(err.is_transient());
        let threads = backend
            .get_threads(&page.thread_ids, MessageFormat::Full)
            .unwrap();
        assert_eq!(threads.len(), 20, "{action:?}");
        assert!(
            threads
                .iter()
                .all(|t| t.messages.iter().all(|m| m.body.is_some()))
        );
    }
    // A server that stops answering is a timeout, also retryable.
    let impatient = open_with(
        &server,
        server.settings(),
        Tuning {
            io_timeout: std::time::Duration::from_millis(300),
            ..tuning()
        },
    );
    impatient.backend.profile().unwrap();
    server.fail_next("UID FETCH", 1, MockAction::Stall);
    let err = impatient
        .backend
        .get_threads(&page.thread_ids[..2], MessageFormat::Metadata)
        .unwrap_err();
    assert!(err.is_transient(), "{err}");
    assert_eq!(
        impatient
            .backend
            .get_threads(&page.thread_ids[..2], MessageFormat::Metadata)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn the_connection_pool_is_bounded_and_reused_under_concurrency() {
    let server = MockServer::gmail();
    server.seed(60, 8);
    let client = open(&server);
    let backend = client.backend.clone();
    let page = backend
        .list_thread_ids(&ListThreadsRequest {
            max_results: 60,
            ..Default::default()
        })
        .unwrap();
    let ids = std::sync::Arc::new(page.thread_ids);
    let workers: Vec<_> = (0..8)
        .map(|w| {
            let backend = backend.clone();
            let ids = ids.clone();
            std::thread::spawn(move || {
                for round in 0..6 {
                    let at = (w * 7 + round * 5) % 55;
                    let threads = backend
                        .get_threads(&ids[at..at + 5], MessageFormat::Metadata)
                        .unwrap();
                    assert_eq!(threads.len(), 5);
                }
            })
        })
        .collect();
    // Push runs at the same time on its own connection.
    let push = {
        let backend = backend.clone();
        std::thread::spawn(move || {
            backend
                .wait_for_push(
                    std::time::Duration::from_millis(300),
                    &rumomail_core::CancelToken::new(),
                )
                .unwrap()
        })
    };
    for worker in workers {
        worker.join().unwrap();
    }
    push.join().unwrap();
    // Default budget: three connections, one of them for IDLE.
    assert!(
        server.imap_connections_peak() <= 3,
        "peak {}",
        server.imap_connections_peak()
    );
    assert!(
        server.imap_connections_total() <= 3,
        "connections are reused, not reopened"
    );
    backend.close();
    common::eventually(
        std::time::Duration::from_secs(2),
        "connections to close",
        || server.imap_connections_open() == 0,
    );
}

#[test]
fn a_connection_the_server_closed_while_unused_is_replaced_quietly() {
    let server = MockServer::gmail();
    server.seed(5, 9);
    let client = open_with(
        &server,
        server.settings(),
        Tuning {
            // Probe every time, as after a long pause.
            probe_after: std::time::Duration::ZERO,
            ..tuning()
        },
    );
    let backend = client.backend.as_ref();
    let total = backend.profile().unwrap().messages_total;
    server.drop_connections();
    // No error reaches the caller.
    assert_eq!(backend.profile().unwrap().messages_total, total);
    assert_eq!(server.imap_connections_total(), 2);
}

/// The connection drops after the server stored the draft but before the
/// answer arrives: the retry must not leave the first copy behind, also
/// when the draft was edited in between (uploads of one draft share their
/// `Message-ID`).
#[test]
fn a_draft_upload_whose_answer_was_lost_leaves_one_draft_after_the_retry() {
    let server = MockServer::gmail();
    server.seed(4, 3);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let before = server.messages().len();

    // Creating.
    server.fail_next("APPEND", 1, MockAction::DropMidResponse);
    let lost = backend.create_draft(&draft("Plan", "first version", "<up1@rumomail>"), None);
    assert!(matches!(lost, Err(Error::Network(_))), "{lost:?}");
    assert_eq!(server.in_mailbox(DRAFTS).len(), 1, "the server stored it");
    let saved = backend
        .create_draft(
            &draft("Plan", "first version, edited", "<up1@rumomail>"),
            None,
        )
        .unwrap();
    let on_server = server.in_mailbox(DRAFTS);
    assert_eq!(on_server.len(), 1, "{on_server:?}");
    assert_eq!(mid(on_server[0].id), saved.message_id);
    assert_eq!(server.by_message_id("<up1@rumomail>").len(), 1);
    assert_eq!(server.messages().len(), before + 1);
    assert!(server.in_mailbox(TRASH).is_empty());
    let text = String::from_utf8(server.raw(on_server[0].id).unwrap()).unwrap();
    assert!(text.contains("first version, edited"));

    // Updating (APPEND the new version, then delete the old one).
    server.fail_next("APPEND", 1, MockAction::DropMidResponse);
    let lost = backend.update_draft(&saved.id, &draft("Plan", "second", "<up1@rumomail>"), None);
    assert!(matches!(lost, Err(Error::Network(_))), "{lost:?}");
    assert_eq!(server.in_mailbox(DRAFTS).len(), 2, "old version and orphan");
    let updated = backend
        .update_draft(&saved.id, &draft("Plan", "third", "<up1@rumomail>"), None)
        .unwrap();
    let on_server = server.in_mailbox(DRAFTS);
    assert_eq!(on_server.len(), 1, "{on_server:?}");
    assert_eq!(mid(on_server[0].id), updated.message_id);
    assert_eq!(server.messages().len(), before + 1);
    assert!(server.in_mailbox(TRASH).is_empty());
    let text = String::from_utf8(server.raw(on_server[0].id).unwrap()).unwrap();
    assert!(text.contains("third") && !text.contains("second"));

    // A different draft is never touched by this.
    let other = backend
        .create_draft(&draft("Other", "unrelated", "<up2@rumomail>"), None)
        .unwrap();
    backend
        .update_draft(
            &updated.id,
            &draft("Plan", "fourth", "<up1@rumomail>"),
            None,
        )
        .unwrap();
    let ids: BTreeSet<MessageId> = server
        .in_mailbox(DRAFTS)
        .iter()
        .map(|m| mid(m.id))
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&other.message_id));
    cache.sync(backend).unwrap();
    cache.assert_matches_gmail(&server);
}
