//! Sync against the Gmail personality of the mock server: initial sync
//! from All Mail, incremental sync after changes made by "another client",
//! the fallbacks when the cursor cannot be continued, and the backfill.

mod common;

use common::{ALL, Cache, SENT, TRASH, gmail_labels, hex, mail, mid, open, open_with, tid, tuning};
use rumomail_core::Error;
use rumomail_core::account::BackendProvider;
use rumomail_core::backend::{ListThreadsRequest, MailBackend, MessageFormat};
use rumomail_core::ids::LabelId;
use rumomail_core::model::system_labels as sys;
use rumomail_imap::mock::{MockAction, MockMail, MockServer};
use rumomail_imap::{ImapCursor, Tuning};
use std::collections::BTreeSet;

fn list(
    labels: &[&str],
    query: Option<&str>,
    max: u32,
    token: Option<String>,
) -> ListThreadsRequest {
    ListThreadsRequest {
        label_ids: labels.iter().map(|l| LabelId::new(*l)).collect(),
        query: query.map(str::to_owned),
        page_token: token,
        max_results: max,
        include_spam_trash: false,
    }
}

#[test]
fn initial_sync_reads_everything_from_all_mail_newest_first() {
    let server = MockServer::gmail();
    server.seed(30, 3);
    let in_trash = server.put(TRASH, &mail("Spammy", "Deleted thing", "bye"), &["\\Seen"]);
    let client = open(&server);
    let backend = client.backend.as_ref();

    let profile = backend.profile().unwrap();
    assert_eq!(profile.email, "ada@gmail.com");
    assert_eq!(profile.messages_total, server.in_mailbox(ALL).len() as u64);

    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    cache.assert_matches_gmail(&server);
    assert!(cache.labels(&mid(in_trash)).contains(sys::TRASH));
    assert!(cache.pages >= 2, "30 conversations at 25 a page");

    // The first page is the newest conversations, in order.
    let page = backend.list_thread_ids(&list(&[], None, 10, None)).unwrap();
    assert_eq!(page.thread_ids.len(), 10);
    assert!(page.next_page_token.is_some());
    let newest: Vec<String> = (0..10)
        .map(|t| {
            let id = format!("<seed-3-{t}-0@mock.example>");
            hex(server.by_message_id(&id)[0].thread_id)
        })
        .collect();
    let got: Vec<String> = page
        .thread_ids
        .iter()
        .map(|t| t.as_str().to_owned())
        .collect();
    assert_eq!(got, newest);

    // Ids are Gmail's own, printed as the Gmail API prints them.
    let any = server.messages()[0].clone();
    let fetched = backend
        .get_messages(&[mid(any.id)], MessageFormat::Metadata)
        .unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].message.thread_id, tid(any.thread_id));
    assert_eq!(fetched[0].message.rfc822_message_id, any.message_id);
    assert_eq!(fetched[0].message.account_id, client.account.id);

    // Everything came from All Mail (+ Trash/Spam), never from a label
    // folder: one copy per message.
    let selected: BTreeSet<String> = server
        .log()
        .iter()
        .filter(|l| l.starts_with("SELECT"))
        .cloned()
        .collect();
    assert!(
        selected
            .iter()
            .all(|l| l.contains("All Mail") || l.contains("Trash") || l.contains("Spam")),
        "{selected:?}"
    );
    assert!(selected.iter().any(|l| l.contains("All Mail")));
}

#[test]
fn metadata_and_full_formats_carry_what_the_ui_needs() {
    let server = MockServer::gmail();
    let rich = MockMail::new(
        ("Élodie Marchand", "elodie@atelier.example"),
        "ada@gmail.com",
        "Café menu — spring",
        "Bonjour Ada,\n\nvoilà the menu for next week.\n> quoted earlier text\n\nÉlodie\n",
    )
    .with_html("<html><body><p>Bonjour <b>Ada</b>,</p><p>voilà the menu.</p></body></html>")
    .with_attachment(
        "menu é.pdf",
        "application/pdf",
        &[0x25, 0x50, 0x44, 0x46, 1, 2, 3, 0, 255],
    )
    .at(1_790_000_000);
    let mut listed = rich.clone();
    listed.list_unsubscribe =
        Some("<https://atelier.example/u?x=1>, <mailto:off@atelier.example>".into());
    let id = server.put_labelled(&listed, &["\\Inbox", "Work"], &[]);
    let client = open(&server);
    let backend = client.backend.as_ref();

    let meta = backend
        .get_messages(&[mid(id)], MessageFormat::Metadata)
        .unwrap()
        .remove(0);
    let m = &meta.message;
    assert_eq!(m.subject, "Café menu — spring");
    assert_eq!(m.from.email, "elodie@atelier.example");
    assert_eq!(m.from.name.as_deref(), Some("Élodie Marchand"));
    assert_eq!(m.to[0].email, "ada@gmail.com");
    assert_eq!(m.date.as_secs(), 1_790_000_000);
    assert!(
        m.snippet
            .starts_with("Bonjour Ada, voilà the menu for next week."),
        "{}",
        m.snippet
    );
    assert!(!m.snippet.contains("quoted earlier"), "{}", m.snippet);
    assert_eq!(
        common::label_set(&m.label_ids),
        gmail_labels(&server.message(id).unwrap())
    );
    assert!(m.size_estimate > 300);
    assert!(meta.body.is_none());
    assert!(meta.attachments_known);
    assert_eq!(m.attachments.len(), 1);
    let attachment = &m.attachments[0];
    assert_eq!(attachment.filename, "menu é.pdf");
    assert_eq!(attachment.mime_type, "application/pdf");
    let unsubscribe = m.unsubscribe.as_ref().expect("List-Unsubscribe");
    assert!(format!("{unsubscribe:?}").contains("atelier.example"));

    // Reading metadata must not download the attachment or the full text.
    assert!(!server.log().iter().any(|l| l.contains("BODY.PEEK[2]")));
    assert!(
        !server.log().iter().any(|l| l.contains("BODY[")),
        "never without PEEK"
    );

    let full = backend
        .get_messages(&[mid(id)], MessageFormat::Full)
        .unwrap()
        .remove(0);
    let body = full.body.expect("body");
    assert!(
        body.plain
            .as_deref()
            .unwrap()
            .contains("voilà the menu for next week.")
    );
    assert!(body.html.as_deref().unwrap().contains("<b>Ada</b>"));
    assert!(
        !server.log().iter().any(|l| l.contains("BODY.PEEK[2]")),
        "attachments stay on the server"
    );

    let data = backend.get_attachment(&mid(id), &attachment.id).unwrap();
    assert_eq!(data, vec![0x25, 0x50, 0x44, 0x46, 1, 2, 3, 0, 255]);
    let missing = backend
        .get_attachment(&mid(id), &rumomail_core::ids::AttachmentId::new("9"))
        .unwrap_err();
    assert!(matches!(missing, Error::NotFound(_)), "{missing}");
    // Nothing was marked read by looking at it.
    assert!(!server.message(id).unwrap().has_flag("\\Seen"));
}

#[test]
fn threads_group_messages_and_include_trashed_members() {
    let server = MockServer::gmail();
    let first = mail("Grace", "Compiler", "first").with_id("<c1@x>").at(100);
    let reply = MockMail::new(
        ("Ada", "ada@gmail.com"),
        "grace@example.com",
        "Re: Compiler",
        "second",
    )
    .with_id("<c2@x>")
    .at(200)
    .reply_to(&first);
    let third = mail("Grace", "Re: Compiler", "third")
        .with_id("<c3@x>")
        .at(300)
        .reply_to(&reply);
    let a = server.put_labelled(&first, &["\\Inbox"], &["\\Seen"]);
    let b = server.put_labelled(&reply, &["\\Sent"], &["\\Seen"]);
    let c = server.put_labelled(&third, &["\\Inbox"], &[]);
    server.trash(c);
    let client = open(&server);
    let threads = client
        .backend
        .get_threads(
            &[tid(server.message(a).unwrap().thread_id)],
            MessageFormat::Metadata,
        )
        .unwrap();
    assert_eq!(threads.len(), 1);
    let ids: Vec<_> = threads[0]
        .messages
        .iter()
        .map(|m| m.message.id.clone())
        .collect();
    assert_eq!(ids, vec![mid(a), mid(b), mid(c)], "oldest first");
    assert!(threads[0].messages[2].message.has_label(sys::TRASH));
    assert_eq!(
        threads[0].messages[1].message.in_reply_to.as_deref(),
        Some("<c1@x>")
    );
    assert_eq!(
        threads[0].messages[2].message.references,
        vec!["<c1@x>", "<c2@x>"]
    );
}

#[test]
fn incremental_sync_follows_flags_labels_arrivals_and_removals() {
    let server = MockServer::gmail();
    let ids = server.seed(20, 5);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    cache.assert_matches_gmail(&server);

    // Nothing happened: nothing reported, and it costs no FETCH.
    server.clear_log();
    let applied = cache.sync(backend).unwrap();
    assert_eq!(applied, common::Applied::default());
    assert_eq!(server.count("UID FETCH"), 0);
    assert_eq!(server.count("UID SEARCH"), 0);
    assert!(
        server.count("SELECT") <= 1,
        "one look at the selected mailbox at most"
    );

    // Another client reads one message, stars another, labels a third.
    let unread = server
        .messages()
        .into_iter()
        .find(|m| !m.has_flag("\\Seen"))
        .expect("the seed has unread mail");
    server.set_flags(unread.id, &["\\Seen"], &[]);
    server.set_flags(ids[1], &["\\Flagged"], &[]);
    server.set_labels(ids[2], &["Projects/Apollo"], &["\\Inbox"]);
    let applied = cache.sync(backend).unwrap();
    assert!(!applied.resynced);
    assert_eq!(
        applied.relabelled,
        [mid(unread.id), mid(ids[1]), mid(ids[2])]
            .into_iter()
            .collect()
    );
    assert!(applied.added.is_empty() && applied.deleted.is_empty());
    assert!(!cache.labels(&mid(unread.id)).contains(sys::UNREAD));
    assert!(cache.labels(&mid(ids[1])).contains(sys::STARRED));
    assert!(cache.labels(&mid(ids[2])).contains("Projects/Apollo"));
    cache.assert_matches_gmail(&server);

    // New mail and a message deleted for good, in one sync.
    let fresh = server.deliver(&mail("Kenji", "Fresh", "just arrived"));
    server.expunge(ids[3]);
    let applied = cache.sync(backend).unwrap();
    assert!(!applied.resynced);
    assert_eq!(applied.added, [mid(fresh)].into_iter().collect());
    assert_eq!(applied.deleted, [mid(ids[3])].into_iter().collect());
    cache.assert_matches_gmail(&server);
    assert!(cache.subjects().contains("Fresh"));

    // Moved to the Trash by the other client: leaves All Mail, appears in
    // Trash. The cache must end up with the message, labelled TRASH.
    server.trash(ids[4]);
    let applied = cache.sync(backend).unwrap();
    assert!(!applied.resynced);
    assert!(applied.deleted.is_empty(), "{applied:?}");
    assert!(cache.labels(&mid(ids[4])).contains(sys::TRASH));
    cache.assert_matches_gmail(&server);

    // Emptied from the Trash.
    server.expunge(ids[4]);
    let applied = cache.sync(backend).unwrap();
    assert_eq!(applied.deleted, [mid(ids[4])].into_iter().collect());
    cache.assert_matches_gmail(&server);

    // Several syncs with nothing new do not repeat old removals.
    assert_eq!(cache.sync(backend).unwrap(), common::Applied::default());
}

#[test]
fn a_removal_is_reported_again_until_the_engine_commits_the_cursor() {
    let server = MockServer::gmail();
    let ids = server.seed(6, 9);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let before = cache.cursor.clone().unwrap();

    server.expunge(ids[0]);
    // The engine asks, then crashes before storing the answer: twice.
    for _ in 0..2 {
        let page = backend.changes_since(&before, None).unwrap();
        let deleted: Vec<_> = page
            .changes
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    rumomail_core::backend::HistoryChange::MessageDeleted { .. }
                )
            })
            .map(|c| c.message_id().clone())
            .collect();
        assert_eq!(deleted, vec![mid(ids[0])]);
    }
    // Then it commits.
    let applied = cache.sync(backend).unwrap();
    assert_eq!(applied.deleted, [mid(ids[0])].into_iter().collect());
    assert_eq!(cache.sync(backend).unwrap(), common::Applied::default());
    cache.assert_matches_gmail(&server);
}

#[test]
fn removals_while_the_app_was_closed_are_found_with_the_persisted_index() {
    let server = MockServer::gmail();
    let ids = server.seed(15, 11);
    let dir = tempfile::tempdir().unwrap();
    let persistent = || Tuning {
        state_dir: Some(dir.path().to_path_buf()),
        ..tuning()
    };
    let mut cache = Cache::new();
    {
        let client = open_with(&server, server.settings(), persistent());
        cache.initial_sync(client.backend.as_ref()).unwrap();
        client.backend.close();
    }
    // While nothing is running.
    server.expunge(ids[2]);
    server.expunge(ids[7]);
    let fresh = server.deliver(&mail("Priya", "While you were away", "hello"));
    server.set_flags(ids[5], &["\\Flagged"], &[]);

    let client = open_with(&server, server.settings(), persistent());
    let applied = cache.sync(client.backend.as_ref()).unwrap();
    assert!(!applied.resynced, "the index on disk names what is gone");
    assert_eq!(
        applied.deleted,
        [mid(ids[2]), mid(ids[7])].into_iter().collect()
    );
    assert_eq!(applied.added, [mid(fresh)].into_iter().collect());
    assert!(applied.relabelled.contains(&mid(ids[5])));
    cache.assert_matches_gmail(&server);

    // The file holds ids only.
    let mut found = false;
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        found = true;
        let text = String::from_utf8_lossy(&bytes);
        for secret in [server.password(), "ada@gmail.com", "While you were away"] {
            assert!(!text.contains(secret), "the index file contains {secret:?}");
        }
    }
    assert!(found, "an index file was written");
}

#[test]
fn without_a_persisted_index_a_removal_forces_a_resync_but_quiet_restarts_do_not() {
    let server = MockServer::gmail();
    let ids = server.seed(10, 13);
    let mut cache = Cache::new();
    {
        let client = open(&server);
        cache.initial_sync(client.backend.as_ref()).unwrap();
        client.backend.close();
    }
    // Restart with nothing removed: flags and arrivals still sync.
    server.set_flags(ids[1], &["\\Flagged"], &[]);
    let fresh = server.deliver(&mail("Tomas", "Hola", "que tal"));
    let client = open(&server);
    let applied = cache.sync(client.backend.as_ref()).unwrap();
    assert!(!applied.resynced);
    assert_eq!(applied.added, [mid(fresh)].into_iter().collect());
    cache.assert_matches_gmail(&server);
    // From here on this process knows the mailbox: removals are named.
    server.expunge(ids[0]);
    let applied = cache.sync(client.backend.as_ref()).unwrap();
    assert!(!applied.resynced);
    assert_eq!(applied.deleted, [mid(ids[0])].into_iter().collect());
    client.backend.close();

    // Restart again, and this time something is gone that nobody saw go.
    server.expunge(ids[3]);
    let client = open(&server);
    let err = client
        .backend
        .changes_since(cache.cursor.as_ref().unwrap(), None)
        .unwrap_err();
    assert!(matches!(err, Error::HistoryExpired), "{err}");
    let applied = cache.sync(client.backend.as_ref()).unwrap();
    assert!(applied.resynced);
    cache.assert_matches_gmail(&server);
}

#[test]
fn a_changed_uidvalidity_expires_the_cursor_and_a_resync_recovers() {
    let server = MockServer::gmail();
    server.seed(12, 17);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let old = ImapCursor::decode(cache.cursor.as_ref().unwrap()).unwrap();

    server.renumber(ALL);
    let fresh = server.deliver(&mail("Linus", "After the rebuild", "new uid space"));
    // The server hung up on everyone; the first call may see that.
    let mut outcome = backend.changes_since(cache.cursor.as_ref().unwrap(), None);
    if matches!(outcome, Err(Error::Network(_))) {
        outcome = backend.changes_since(cache.cursor.as_ref().unwrap(), None);
    }
    assert!(matches!(outcome, Err(Error::HistoryExpired)), "{outcome:?}");

    let applied = cache.sync(backend).unwrap();
    assert!(applied.resynced);
    cache.assert_matches_gmail(&server);
    assert!(cache.messages.contains_key(&mid(fresh)));
    let new = ImapCursor::decode(cache.cursor.as_ref().unwrap()).unwrap();
    assert_ne!(
        old.position(ALL).unwrap().uid_validity,
        new.position(ALL).unwrap().uid_validity
    );
    // Gmail ids do not depend on UIDs: the same messages, the same ids.
    assert_eq!(cache.sync(backend).unwrap(), common::Applied::default());

    // A cursor from somewhere else is refused, not guessed at.
    let foreign =
        rumomail_core::account::SyncCursor::gmail_history(rumomail_core::ids::HistoryId(5));
    assert!(matches!(
        backend.changes_since(&foreign, None),
        Err(Error::HistoryExpired)
    ));
}

#[test]
fn a_large_mailbox_is_backfilled_in_pages_and_resumes_after_interruptions() {
    let server = MockServer::gmail();
    server.seed(400, 23);
    let expected: BTreeSet<String> = server
        .in_mailbox(ALL)
        .iter()
        .map(|m| hex(m.thread_id))
        .collect();
    assert_eq!(expected.len(), 400);

    let mut seen: Vec<String> = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0;
    let mut client = open(&server);
    loop {
        // A connection dies in the middle of an answer every few pages,
        // and the app restarts once: the token is all that is kept.
        if pages % 3 == 1 {
            server.fail_next("UID FETCH", 1, MockAction::DropMidResponse);
        }
        if pages == 4 {
            client.backend.close();
            client = open(&server);
        }
        let request = list(&[], None, 50, token.clone());
        let page = match client.backend.list_thread_ids(&request) {
            Ok(page) => page,
            Err(e) => {
                assert!(matches!(e, Error::Network(_)), "{e}");
                assert!(e.is_transient());
                // Same token again.
                client.backend.list_thread_ids(&request).unwrap()
            }
        };
        pages += 1;
        assert!(page.thread_ids.len() <= 50);
        seen.extend(page.thread_ids.iter().map(|t| t.as_str().to_owned()));
        match page.next_page_token {
            Some(next) => {
                assert!(
                    !page.thread_ids.is_empty(),
                    "a page with a token is never empty"
                );
                token = Some(next);
            }
            None => break,
        }
        assert!(pages < 40, "the listing does not end");
    }
    // Eight full pages; a ninth, empty one is allowed when the eighth
    // ended exactly at the page size.
    assert!((8..=9).contains(&pages), "{pages} pages");
    let unique: BTreeSet<String> = seen.iter().cloned().collect();
    assert_eq!(unique.len(), seen.len(), "no conversation is listed twice");
    assert_eq!(unique, expected);
    // Newest first throughout: conversation 0 first, 399 last.
    assert_eq!(
        seen[0],
        hex(server.by_message_id("<seed-23-0-0@mock.example>")[0].thread_id)
    );
    assert_eq!(
        seen[399],
        hex(server.by_message_id("<seed-23-399-0@mock.example>")[0].thread_id)
    );
    assert!(
        server.imap_connections_peak() <= 3,
        "peak {}",
        server.imap_connections_peak()
    );
}

#[test]
fn listing_by_label_and_gmail_search_run_on_the_server() {
    let server = MockServer::gmail();
    // Stored oldest first, as a mailbox fills up.
    let sent = server.put(
        SENT,
        &MockMail::new(
            ("Ada", "ada@gmail.com"),
            "grace@example.com",
            "Budget reply",
            "ok",
        )
        .at(100),
        &["\\Seen"],
    );
    let d = server.put(
        TRASH,
        &mail("Grace", "Old budget", "obsolete").at(200),
        &["\\Seen"],
    );
    let c = server.put_labelled(
        &mail("Priya", "Budget review", "see attached").at(300),
        &["Work"],
        &["\\Seen", "\\Flagged"],
    );
    let b = server.put_labelled(
        &mail("Kenji", "Lunch", "noodles?").at(400),
        &["\\Inbox"],
        &["\\Seen"],
    );
    let a = server.put_labelled(
        &mail("Grace", "Budget 2027", "numbers").at(500),
        &["\\Inbox", "Work"],
        &[],
    );
    let t = |id: u64| tid(server.message(id).unwrap().thread_id);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let ids = |request: ListThreadsRequest| backend.list_thread_ids(&request).unwrap().thread_ids;

    assert_eq!(ids(list(&[sys::INBOX], None, 50, None)), vec![t(a), t(b)]);
    assert_eq!(ids(list(&["Work"], None, 50, None)), vec![t(a), t(c)]);
    assert_eq!(
        ids(list(&[sys::INBOX, sys::UNREAD], None, 50, None)),
        vec![t(a)]
    );
    assert_eq!(ids(list(&[sys::STARRED], None, 50, None)), vec![t(c)]);
    assert_eq!(ids(list(&[sys::SENT], None, 50, None)), vec![t(sent)]);
    assert_eq!(ids(list(&[sys::TRASH], None, 50, None)), vec![t(d)]);
    // Trash is left out unless asked for.
    assert_eq!(
        ids(list(&[], None, 50, None)),
        vec![t(a), t(b), t(c), t(sent)]
    );
    let mut everything = list(&[], None, 50, None);
    everything.include_spam_trash = true;
    assert_eq!(ids(everything), vec![t(a), t(b), t(c), t(sent), t(d)]);

    // Gmail's own search language, evaluated by the server.
    server.clear_log();
    assert_eq!(
        ids(list(&[], Some("budget"), 50, None)),
        vec![t(a), t(c), t(sent)]
    );
    assert!(
        server
            .log()
            .iter()
            .any(|l| l.contains("X-GM-RAW \"budget\"")),
        "{:?}",
        server.log()
    );
    assert_eq!(
        ids(list(&[], Some("from:grace is:unread"), 50, None)),
        vec![t(a)]
    );
    assert_eq!(
        ids(list(&[sys::INBOX], Some("budget"), 50, None)),
        vec![t(a)]
    );
    assert_eq!(
        ids(list(&[], Some("nothing-matches-this"), 50, None)),
        vec![]
    );
    // Non-ASCII search text travels as a UTF-8 literal.
    let e = server.put_labelled(
        &mail("Elodie", "Café menu", "voilà").at(600),
        &["\\Inbox"],
        &[],
    );
    assert_eq!(ids(list(&[], Some("café"), 50, None)), vec![t(e)]);
    assert!(server.log().iter().any(|l| l.contains("CHARSET UTF-8")));

    // A search is paged like a listing.
    let first = backend
        .list_thread_ids(&list(&[], Some("budget"), 2, None))
        .unwrap();
    assert_eq!(first.thread_ids, vec![t(a), t(c)]);
    assert_eq!(first.result_size_estimate, 3);
    let second = backend
        .list_thread_ids(&list(&[], Some("budget"), 2, first.next_page_token.clone()))
        .unwrap();
    assert_eq!(second.thread_ids, vec![t(sent)]);
    assert!(second.next_page_token.is_none());

    // The engine's lookup of a sent message.
    let sent_id = server.message(sent).unwrap().message_id.unwrap();
    assert_eq!(
        ids(list(&[], Some(&format!("rfc822msgid:{sent_id}")), 5, None)),
        vec![t(sent)]
    );
}

#[test]
fn labels_are_listed_created_renamed_and_deleted() {
    let server = MockServer::gmail();
    let id = server.put_labelled(&mail("Grace", "Tagged", "x"), &["\\Inbox", "Receipts"], &[]);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let names = |backend: &dyn MailBackend| -> BTreeSet<String> {
        backend
            .list_labels()
            .unwrap()
            .into_iter()
            .map(|l| l.id.as_str().to_owned())
            .collect()
    };
    let labels = names(backend);
    for system in [
        sys::INBOX,
        sys::SENT,
        sys::DRAFT,
        sys::TRASH,
        sys::SPAM,
        sys::STARRED,
        sys::UNREAD,
    ] {
        assert!(labels.contains(system), "{system} in {labels:?}");
    }
    assert!(labels.contains("Receipts"));
    assert!(
        !labels.iter().any(|l| l.starts_with("[Gmail]")),
        "{labels:?}"
    );

    let spec = |name: &str| rumomail_core::backend::LabelSpec {
        name: name.into(),
        color: None,
        show_in_sidebar: true,
    };
    let created = backend.create_label(&spec("Reisen/Zürich")).unwrap();
    assert_eq!(created.name, "Reisen/Zürich");
    assert!(
        server.mailboxes().contains(&"Reisen/Zürich".to_owned()),
        "{:?}",
        server.mailboxes()
    );
    // Creating it again (a retried outbox entry) is not an error.
    backend.create_label(&spec("Reisen/Zürich")).unwrap();
    assert!(names(backend).contains("Reisen/Zürich"));

    let renamed = backend
        .update_label(&LabelId::new("Receipts"), &spec("Belege"))
        .unwrap();
    assert_eq!(renamed.id.as_str(), "Belege");
    assert!(server.message(id).unwrap().has_label("Belege"));
    assert!(!server.message(id).unwrap().has_label("Receipts"));

    backend.delete_label(&LabelId::new("Belege")).unwrap();
    assert!(!names(backend).contains("Belege"));
    let kept = server.message(id).expect("deleting a label keeps its mail");
    assert!(kept.labels.iter().all(|l| l != "Belege"));
    // Deleting what is not there is fine; system folders are refused.
    backend.delete_label(&LabelId::new("Belege")).unwrap();
    assert!(
        backend
            .delete_label(&LabelId::new("[Gmail]/Trash"))
            .is_err()
    );
    let _ = client.provider.forget(&client.account);
}

#[test]
fn opening_a_message_looks_only_in_all_mail_when_it_is_there() {
    let server = MockServer::gmail();
    server.seed(6, 2);
    let in_trash = server.put(TRASH, &mail("Spammy", "Deleted thing", "bye"), &["\\Seen"]);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();

    let id = server.by_message_id("<seed-2-0-0@mock.example>")[0].id;
    server.clear_log();
    let full = backend
        .get_messages(&[mid(id)], MessageFormat::Full)
        .unwrap();
    assert_eq!(full.len(), 1);
    assert!(full[0].body.is_some());
    let log = server.log();
    let selects: Vec<&String> = log
        .iter()
        .filter(|l| {
            l.to_ascii_uppercase().starts_with("SELECT")
                || l.to_ascii_uppercase().starts_with("EXAMINE")
        })
        .collect();
    assert!(
        selects
            .iter()
            .all(|l| !l.contains("Trash") && !l.contains("Spam")),
        "found in All Mail: Trash and Spam are not searched: {log:#?}"
    );
    assert!(selects.len() <= 1, "at most All Mail is selected: {log:#?}");

    // A message only in Trash is still found.
    let trashed = backend
        .get_messages(&[mid(in_trash)], MessageFormat::Full)
        .unwrap();
    assert_eq!(trashed.len(), 1);
}
