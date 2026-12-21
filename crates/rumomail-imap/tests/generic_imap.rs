//! A standard IMAP server (no Gmail extensions): folders as labels,
//! threads from `References`, QRESYNC, and the fallbacks for servers that
//! lack one extension after another.

mod common;

use common::{Cache, open, open_with, tuning};
use rumomail_core::backend::{ListThreadsRequest, MessageFormat};
use rumomail_core::ids::{LabelId, ThreadId};
use rumomail_core::model::system_labels as sys;
use rumomail_core::mutation::LabelDelta;
use rumomail_imap::mock::{MockConfig, MockMail, MockServer};
use std::collections::BTreeSet;

const ME: &str = "ada@example.org";

fn from(name: &str, subject: &str, body: &str, id: &str, at: i64) -> MockMail {
    MockMail::new(
        (name, &format!("{}@example.com", name.to_lowercase())),
        ME,
        subject,
        body,
    )
    .with_id(id)
    .at(at)
}

/// Inbox: a conversation (two incoming, one reply in Sent), a lone
/// message; a folder "Work" with one message; one in the Trash.
fn populate(server: &MockServer) {
    let first = from("Grace", "Compiler", "first", "<c1@x>", 100);
    let reply = MockMail::new(("Ada", ME), "grace@example.com", "Re: Compiler", "second")
        .with_id("<c2@x>")
        .at(200)
        .reply_to(&first);
    let third = from("Grace", "Re: Compiler", "third", "<c3@x>", 300).reply_to(&reply);
    server.put("INBOX", &first, &["\\Seen"]);
    server.put("Sent", &reply, &["\\Seen"]);
    server.put("INBOX", &third, &[]);
    server.put(
        "INBOX",
        &from("Kenji", "Lunch", "noodles?", "<l1@x>", 400),
        &[],
    );
    server.put(
        "Work",
        &from("Priya", "Budget", "numbers", "<w1@x>", 500),
        &["\\Seen", "\\Flagged"],
    );
    server.put(
        "Trash",
        &from("Spammy", "Old", "gone", "<t1@x>", 50),
        &["\\Seen"],
    );
}

fn thread_of(cache: &Cache, header: &str) -> ThreadId {
    cache.by_header(header).message.thread_id.clone()
}

fn delta(add: &[&str], remove: &[&str]) -> LabelDelta {
    LabelDelta::new(add, remove)
}

fn list(labels: &[&str], query: Option<&str>) -> ListThreadsRequest {
    ListThreadsRequest {
        label_ids: labels.iter().map(|l| LabelId::new(*l)).collect(),
        query: query.map(str::to_owned),
        page_token: None,
        max_results: 50,
        include_spam_trash: false,
    }
}

#[test]
fn folders_become_labels_and_references_become_threads() {
    let server = MockServer::plain();
    populate(&server);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    cache.assert_matches_plain(&server);
    assert_eq!(cache.messages.len(), 6);

    // One conversation across Inbox and Sent.
    let thread = thread_of(&cache, "<c1@x>");
    assert_eq!(thread_of(&cache, "<c2@x>"), thread);
    assert_eq!(thread_of(&cache, "<c3@x>"), thread);
    assert_ne!(thread_of(&cache, "<l1@x>"), thread);
    let fetched = backend
        .get_threads(std::slice::from_ref(&thread), MessageFormat::Full)
        .unwrap();
    assert_eq!(fetched.len(), 1);
    let subjects: Vec<&str> = fetched[0]
        .messages
        .iter()
        .map(|m| m.message.subject.as_str())
        .collect();
    assert_eq!(
        subjects,
        ["Compiler", "Re: Compiler", "Re: Compiler"],
        "oldest first"
    );
    assert!(fetched[0].messages[1].message.has_label(sys::SENT));
    assert!(
        fetched[0].messages[1]
            .body
            .as_ref()
            .unwrap()
            .plain
            .as_deref()
            .unwrap()
            .contains("second")
    );

    // Labels: system folders by role, the rest by name.
    let labels: BTreeSet<String> = backend
        .list_labels()
        .unwrap()
        .into_iter()
        .map(|l| l.id.as_str().to_owned())
        .collect();
    for expected in [
        sys::INBOX,
        sys::SENT,
        sys::DRAFT,
        sys::TRASH,
        sys::SPAM,
        sys::UNREAD,
        sys::STARRED,
        "Work",
    ] {
        assert!(labels.contains(expected), "{expected} in {labels:?}");
    }
    assert!(!labels.contains(sys::IMPORTANT));
    let capabilities = backend.capabilities();
    assert!(!capabilities.multiple_labels && !capabilities.gmail_search);
    assert!(capabilities.push);

    // Listing per folder; each conversation once.
    let ids = |request: ListThreadsRequest| backend.list_thread_ids(&request).unwrap().thread_ids;
    assert_eq!(
        ids(list(&[sys::INBOX], None)),
        vec![thread_of(&cache, "<l1@x>"), thread.clone()]
    );
    assert_eq!(
        ids(list(&["Work"], None)),
        vec![thread_of(&cache, "<w1@x>")]
    );
    assert_eq!(ids(list(&[sys::INBOX, sys::UNREAD], None)).len(), 2);
    assert_eq!(
        ids(list(&[sys::STARRED], None)),
        vec![thread_of(&cache, "<w1@x>")]
    );
    assert_eq!(
        ids(list(&[sys::TRASH], None)),
        vec![thread_of(&cache, "<t1@x>")]
    );
    let everything: BTreeSet<ThreadId> = ids(list(&[], None)).into_iter().collect();
    assert_eq!(
        everything.len(),
        3,
        "three conversations outside the Trash: {everything:?}"
    );

    // Gmail-style search text is translated to IMAP SEARCH.
    assert_eq!(
        ids(list(&[], Some("from:kenji"))),
        vec![thread_of(&cache, "<l1@x>")]
    );
    assert_eq!(
        ids(list(&[], Some("subject:budget"))),
        vec![thread_of(&cache, "<w1@x>")]
    );
    assert_eq!(
        ids(list(&[], Some("rfc822msgid:<c2@x>"))),
        vec![thread.clone()]
    );
    assert_eq!(
        ids(list(&[], Some("noodles"))),
        vec![thread_of(&cache, "<l1@x>")]
    );
    assert_eq!(
        ids(list(&[sys::INBOX], Some("is:unread from:grace"))),
        vec![thread]
    );
    assert!(ids(list(&[], Some("no-such-word"))).is_empty());
    assert_eq!(
        server.count("UID SEARCH X-GM"),
        0,
        "no Gmail keys on a plain server"
    );
    assert!(
        !server.log().iter().any(|l| l.contains("X-GM-")),
        "{:?}",
        server.log()
    );
}

#[test]
fn incremental_sync_uses_qresync_and_follows_moves_between_folders() {
    let server = MockServer::plain();
    populate(&server);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    assert!(server.log().iter().any(|l| l == "ENABLE QRESYNC"));
    let find = |header: &str| server.by_message_id(header)[0].clone();

    assert_eq!(cache.sync(backend).unwrap(), common::Applied::default());

    // Another client: reads, deletes, receives, and files into a folder.
    server.set_flags(find("<c3@x>").id, &["\\Seen"], &[]);
    server.expunge(find("<l1@x>").id);
    server.deliver(&from("Tomas", "Hola", "que tal", "<n1@x>", 600));
    let old_id = cache.by_header("<w1@x>").message.id.clone();
    let work = find("<w1@x>");
    server.set_flags(work.id, &[], &["\\Flagged"]);
    server.clear_log();
    let applied = cache.sync(backend).unwrap();
    assert!(!applied.resynced);
    assert_eq!(applied.deleted.len(), 1);
    assert_eq!(applied.added.len(), 1);
    assert_eq!(applied.relabelled.len(), 2);
    cache.assert_matches_plain(&server);
    assert!(
        server.log().iter().any(|l| l.contains("(QRESYNC (")),
        "{:?}",
        server.log()
    );
    assert_eq!(server.count("UID SEARCH"), 0, "VANISHED names what is gone");
    assert_eq!(
        cache.by_header("<w1@x>").message.id,
        old_id,
        "flags do not change ids"
    );

    // A move by another client: gone from one folder, new in the other,
    // and still in its conversation.
    let thread = thread_of(&cache, "<c1@x>");
    server.trash(find("<c1@x>").id);
    let applied = cache.sync(backend).unwrap();
    assert!(!applied.resynced);
    assert_eq!((applied.deleted.len(), applied.added.len()), (1, 1));
    cache.assert_matches_plain(&server);
    assert!(cache.by_header("<c1@x>").message.has_label(sys::TRASH));
    assert_eq!(thread_of(&cache, "<c1@x>"), thread);
}

#[test]
fn mutations_map_to_flags_and_moves() {
    let server = MockServer::plain();
    populate(&server);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let find = |header: &str| server.by_message_id(header)[0].clone();
    let resync = |cache: &mut Cache| {
        let applied = cache.sync(backend).unwrap();
        assert!(!applied.resynced);
        cache.assert_matches_plain(&server);
        applied
    };

    // Read and star: flags, in place.
    let lunch = cache.by_header("<l1@x>").message.id.clone();
    backend
        .modify_messages(
            std::slice::from_ref(&lunch),
            &delta(&[sys::STARRED], &[sys::UNREAD]),
        )
        .unwrap();
    let m = find("<l1@x>");
    assert!(m.has_flag("\\Seen") && m.has_flag("\\Flagged") && m.in_mailbox("INBOX"));
    let applied = resync(&mut cache);
    assert_eq!(applied.relabelled, [lunch.clone()].into_iter().collect());

    // Read the whole conversation: Inbox and Sent members alike.
    let thread = thread_of(&cache, "<c1@x>");
    backend
        .modify_threads(std::slice::from_ref(&thread), &delta(&[], &[sys::UNREAD]))
        .unwrap();
    assert!(find("<c3@x>").has_flag("\\Seen"));
    resync(&mut cache);

    // Archive: there is no Archive folder yet; it is created. The reply in
    // Sent stays in Sent.
    assert!(!server.mailboxes().contains(&"Archive".to_owned()));
    backend
        .modify_threads(std::slice::from_ref(&thread), &delta(&[], &[sys::INBOX]))
        .unwrap();
    assert!(find("<c1@x>").in_mailbox("Archive") && find("<c3@x>").in_mailbox("Archive"));
    assert!(find("<c2@x>").in_mailbox("Sent"));
    let applied = resync(&mut cache);
    assert_eq!(
        (applied.deleted.len(), applied.added.len()),
        (2, 2),
        "moved messages get new ids"
    );
    assert_eq!(
        thread_of(&cache, "<c1@x>"),
        thread,
        "and keep their conversation"
    );

    // Back to the Inbox.
    backend
        .modify_threads(
            std::slice::from_ref(&thread),
            &delta(&[sys::INBOX], &["Archive"]),
        )
        .unwrap();
    assert!(find("<c1@x>").in_mailbox("INBOX") && find("<c2@x>").in_mailbox("Sent"));
    resync(&mut cache);

    // "Label" = move into a folder; a new one is created on first use.
    let lunch = cache.by_header("<l1@x>").message.id.clone();
    backend
        .modify_messages(&[lunch], &delta(&["Projects/Apollo"], &[sys::INBOX]))
        .unwrap();
    assert!(find("<l1@x>").in_mailbox("Projects/Apollo"));
    assert!(
        find("<l1@x>").has_flag("\\Flagged"),
        "flags travel with the message"
    );
    resync(&mut cache);
    assert!(
        cache
            .by_header("<l1@x>")
            .message
            .has_label("Projects/Apollo")
    );

    // Trash and restore.
    let budget = thread_of(&cache, "<w1@x>");
    backend
        .trash_threads(std::slice::from_ref(&budget))
        .unwrap();
    assert!(find("<w1@x>").in_mailbox("Trash"));
    resync(&mut cache);
    backend
        .untrash_threads(std::slice::from_ref(&budget))
        .unwrap();
    assert!(find("<w1@x>").in_mailbox("INBOX"));
    resync(&mut cache);

    // Spam.
    backend
        .modify_threads(
            std::slice::from_ref(&budget),
            &delta(&[sys::SPAM], &[sys::INBOX]),
        )
        .unwrap();
    assert!(find("<w1@x>").in_mailbox("Junk"));
    resync(&mut cache);

    // Label management is folder management.
    let spec = |name: &str| rumomail_core::backend::LabelSpec {
        name: name.into(),
        color: None,
        show_in_sidebar: true,
    };
    backend.create_label(&spec("Clients")).unwrap();
    backend
        .update_label(&LabelId::new("Clients"), &spec("Kunden"))
        .unwrap();
    assert!(server.mailboxes().contains(&"Kunden".to_owned()));
    backend.delete_label(&LabelId::new("Kunden")).unwrap();
    assert!(!server.mailboxes().contains(&"Kunden".to_owned()));
    assert!(backend.delete_label(&LabelId::new(sys::INBOX)).is_err());
    resync(&mut cache);
}

fn rfc822(subject: &str, body: &str, id: &str, extra: &str) -> Vec<u8> {
    format!(
        "From: Ada <{ME}>\r\nTo: grace@example.com\r\n{extra}Subject: {subject}\r\nMessage-ID: {id}\r\nDate: Sat, 19 Dec 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    )
    .into_bytes()
}

#[test]
fn drafts_and_sending_on_a_plain_server() {
    let server = MockServer::plain();
    populate(&server);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let before = server.messages().len();

    let saved = backend
        .create_draft(&rfc822("Plan", "v1", "<d1@rumomail>", ""), None)
        .unwrap();
    assert_eq!(server.in_mailbox("Drafts").len(), 1);
    let updated = backend
        .update_draft(&saved.id, &rfc822("Plan", "v2", "<d1@rumomail>", ""), None)
        .unwrap();
    let drafts = server.in_mailbox("Drafts");
    assert_eq!(drafts.len(), 1, "{drafts:?}");
    assert!(
        String::from_utf8(server.raw(drafts[0].id).unwrap())
            .unwrap()
            .contains("v2")
    );
    assert!(drafts[0].has_flag("\\Draft"));
    assert_ne!(saved.message_id, updated.message_id);
    let applied = cache.sync(backend).unwrap();
    assert!(!applied.resynced);
    cache.assert_matches_plain(&server);
    assert!(
        cache.messages[&updated.message_id]
            .message
            .has_label(sys::DRAFT)
    );
    backend.delete_draft(&updated.id).unwrap();
    backend.delete_draft(&updated.id).unwrap();
    assert!(server.in_mailbox("Drafts").is_empty());
    assert_eq!(server.messages().len(), before);
    cache.sync(backend).unwrap();
    cache.assert_matches_plain(&server);

    // Sending: this server does not file sent mail, so the client appends
    // exactly one copy to Sent, and that copy keeps the Bcc line.
    let message = rfc822(
        "Re: Compiler",
        "fourth",
        "<c4@rumomail>",
        "Bcc: hidden@example.com\r\nIn-Reply-To: <c3@x>\r\nReferences: <c1@x> <c2@x> <c3@x>\r\n",
    );
    let thread = thread_of(&cache, "<c1@x>");
    server.clear_log();
    let sent = backend.send_message(&message, Some(&thread)).unwrap();
    assert_eq!(server.sent().len(), 1);
    assert_eq!(
        server.sent()[0].recipients,
        ["grace@example.com", "hidden@example.com"]
    );
    assert!(!String::from_utf8_lossy(&server.sent()[0].data).contains("hidden@example.com"));
    let copies = server.by_message_id("<c4@rumomail>");
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert!(copies[0].in_mailbox("Sent") && copies[0].has_flag("\\Seen"));
    assert!(
        String::from_utf8_lossy(&server.raw(copies[0].id).unwrap())
            .contains("Bcc: hidden@example.com")
    );
    assert_eq!(server.count("APPEND"), 1);
    assert_eq!(
        sent.thread_id, thread,
        "the reply is part of the conversation"
    );
    assert!(sent.label_ids.iter().any(|l| l.as_str() == sys::SENT));
    let applied = cache.sync(backend).unwrap();
    assert_eq!(applied.added, [sent.id.clone()].into_iter().collect());
    cache.assert_matches_plain(&server);
    let fetched = backend
        .get_threads(&[thread], MessageFormat::Metadata)
        .unwrap();
    assert_eq!(fetched[0].messages.len(), 4);
}

/// On a plain server the folder is the only copy of its mail, and IMAP
/// `DELETE` destroys the messages with the folder: deleting a label must
/// move them to the archive first.
#[test]
fn deleting_a_label_keeps_the_mail_that_was_in_the_folder() {
    for config in [
        MockConfig::plain(),
        MockConfig {
            uidplus: false,
            move_ext: false,
            ..MockConfig::plain()
        },
        MockConfig::bare(),
    ] {
        let server = MockServer::start(config);
        populate(&server);
        server.put(
            "Projects",
            &from("Priya", "Roadmap", "q3", "<p1@x>", 600),
            &["\\Seen"],
        );
        server.put(
            "Projects",
            &from("Kenji", "Offsite", "dates", "<p2@x>", 700),
            &[],
        );
        let client = open(&server);
        let backend = client.backend.as_ref();
        let mut cache = Cache::new();
        cache.initial_sync(backend).unwrap();
        let before = server.messages().len();

        backend.delete_label(&LabelId::new("Projects")).unwrap();

        assert!(!server.mailboxes().iter().any(|m| m == "Projects"));
        assert_eq!(server.messages().len(), before, "no message was lost");
        for (id, unread) in [("<p1@x>", false), ("<p2@x>", true)] {
            let copies = server.by_message_id(id);
            assert_eq!(copies.len(), 1, "{copies:?}");
            assert!(copies[0].in_mailbox("Archive"), "{copies:?}");
            assert_eq!(copies[0].has_flag("\\Seen"), !unread);
        }
        // The cache follows: same subjects, now without the label.
        cache.sync(backend).unwrap();
        cache.assert_matches_plain(&server);
        assert!(cache.subjects().contains("Roadmap") && cache.subjects().contains("Offsite"));

        // An empty folder is simply deleted; a missing one is not an error.
        backend
            .create_label(&rumomail_core::backend::LabelSpec {
                name: "Empty".into(),
                color: None,
                show_in_sidebar: true,
            })
            .unwrap();
        backend.delete_label(&LabelId::new("Empty")).unwrap();
        backend.delete_label(&LabelId::new("Empty")).unwrap();
        assert!(!server.mailboxes().iter().any(|m| m == "Empty"));

        // The archive folder itself is refused while it holds mail.
        let refused = backend.delete_label(&LabelId::new("Archive"));
        assert!(
            matches!(refused, Err(rumomail_core::Error::Invalid(_))),
            "{refused:?}"
        );
        assert_eq!(server.messages().len(), before);
        // System folders stay refused.
        for id in [sys::TRASH, "Trash", sys::INBOX, "INBOX"] {
            let _ = backend.delete_label(&LabelId::new(id));
        }
        assert!(backend.delete_label(&LabelId::new("Trash")).is_err());
        for kept in ["Trash", "INBOX"] {
            assert!(server.mailboxes().iter().any(|m| m == kept), "{kept}");
        }
        assert_eq!(server.messages().len(), before);
    }
}

/// As on Gmail: a draft upload whose answer was lost is replaced by the
/// retry instead of staying behind as a second draft.
#[test]
fn a_lost_draft_upload_is_replaced_by_the_retry_on_a_plain_server() {
    for config in [
        MockConfig::plain(),
        MockConfig {
            uidplus: false,
            ..MockConfig::plain()
        },
    ] {
        let server = MockServer::start(config);
        populate(&server);
        let client = open(&server);
        let backend = client.backend.as_ref();
        let before = server.messages().len();

        server.fail_next(
            "APPEND",
            1,
            rumomail_imap::mock::MockAction::DropMidResponse,
        );
        let lost = backend.create_draft(&rfc822("Plan", "v1", "<up1@rumomail>", ""), None);
        assert!(
            matches!(lost, Err(rumomail_core::Error::Network(_))),
            "{lost:?}"
        );
        assert_eq!(server.in_mailbox("Drafts").len(), 1, "the server stored it");
        let saved = backend
            .create_draft(&rfc822("Plan", "v2", "<up1@rumomail>", ""), None)
            .unwrap();
        assert_eq!(server.in_mailbox("Drafts").len(), 1);

        server.fail_next(
            "APPEND",
            1,
            rumomail_imap::mock::MockAction::DropMidResponse,
        );
        assert!(
            backend
                .update_draft(&saved.id, &rfc822("Plan", "v3", "<up1@rumomail>", ""), None)
                .is_err()
        );
        assert_eq!(server.in_mailbox("Drafts").len(), 2);
        backend
            .update_draft(&saved.id, &rfc822("Plan", "v4", "<up1@rumomail>", ""), None)
            .unwrap();
        let drafts = server.in_mailbox("Drafts");
        assert_eq!(drafts.len(), 1, "{drafts:?}");
        assert!(
            String::from_utf8(server.raw(drafts[0].id).unwrap())
                .unwrap()
                .contains("v4")
        );
        assert_eq!(server.messages().len(), before + 1);
    }
}

#[test]
fn everything_works_over_starttls() {
    let server = MockServer::plain();
    populate(&server);
    let client = open_with(&server, server.starttls_settings(), tuning());
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    cache.assert_matches_plain(&server);
    backend
        .send_message(&rfc822("Hello", "over STARTTLS", "<s1@rumomail>", ""), None)
        .unwrap();
    assert_eq!(server.sent().len(), 1);
    assert_eq!(server.by_message_id("<s1@rumomail>").len(), 1);
    assert_eq!(server.plaintext_auth_attempts(), 0);
    assert!(server.smtp_log().iter().any(|l| l == "STARTTLS"));
}

/// The same scenario on servers that lack more and more.
fn scenario(config: MockConfig, name: &str) {
    let server = MockServer::start(config);
    populate(&server);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    cache.assert_matches_plain(&server);
    let find = |header: &str| server.by_message_id(header)[0].clone();

    // Changes by another client.
    server.set_flags(find("<c3@x>").id, &["\\Seen", "\\Flagged"], &[]);
    server.expunge(find("<t1@x>").id);
    server.deliver(&from("Tomas", "Hola", "que tal", "<n1@x>", 600));
    let applied = cache.sync(backend).unwrap();
    assert!(!applied.resynced, "{name}");
    assert_eq!(
        (applied.added.len(), applied.deleted.len()),
        (1, 1),
        "{name}: {applied:?}"
    );
    assert_eq!(applied.relabelled.len(), 1, "{name}: {applied:?}");
    cache.assert_matches_plain(&server);
    assert_eq!(
        cache.sync(backend).unwrap(),
        common::Applied::default(),
        "{name}"
    );

    // Our own changes.
    let thread = thread_of(&cache, "<c1@x>");
    backend
        .modify_threads(std::slice::from_ref(&thread), &delta(&[], &[sys::UNREAD]))
        .unwrap();
    backend
        .trash_threads(&[thread_of(&cache, "<l1@x>")])
        .unwrap();
    assert!(find("<l1@x>").in_mailbox("Trash"), "{name}");
    assert!(
        server
            .in_mailbox("INBOX")
            .iter()
            .all(|m| m.message_id.as_deref() != Some("<l1@x>")),
        "{name}"
    );
    let draft = backend
        .create_draft(&rfc822("Plan", "v1", "<d1@rumomail>", ""), None)
        .unwrap();
    assert_eq!(server.in_mailbox("Drafts").len(), 1, "{name}");
    let applied = cache.sync(backend).unwrap();
    assert!(!applied.resynced, "{name}");
    cache.assert_matches_plain(&server);
    assert!(cache.messages.contains_key(&draft.message_id), "{name}");
    backend.delete_draft(&draft.id).unwrap();
    assert!(server.in_mailbox("Drafts").is_empty(), "{name}");
    backend
        .send_message(&rfc822("Hi", "there", "<s1@rumomail>", ""), None)
        .unwrap();
    assert_eq!(server.by_message_id("<s1@rumomail>").len(), 1, "{name}");
    cache.sync(backend).unwrap();
    cache.assert_matches_plain(&server);
}

#[test]
fn servers_missing_extensions_still_sync_and_mutate() {
    scenario(MockConfig::plain(), "everything");
    scenario(
        MockConfig {
            qresync: false,
            ..MockConfig::plain()
        },
        "CONDSTORE without QRESYNC",
    );
    scenario(
        MockConfig {
            qresync: false,
            condstore: false,
            ..MockConfig::plain()
        },
        "no mod-sequences",
    );
    scenario(
        MockConfig {
            uidplus: false,
            move_ext: false,
            ..MockConfig::plain()
        },
        "no UIDPLUS, no MOVE",
    );
    scenario(
        MockConfig {
            esearch: false,
            literal_plus: false,
            qresync: false,
            ..MockConfig::plain()
        },
        "no ESEARCH, synchronising literals",
    );
    scenario(
        MockConfig {
            omit_uidnext: true,
            ..MockConfig::plain()
        },
        "SELECT without UIDNEXT",
    );
    scenario(MockConfig::bare(), "bare IMAP4rev1");
}

#[test]
fn a_bare_server_is_driven_with_the_basic_commands_only() {
    let server = MockServer::start(MockConfig::bare());
    populate(&server);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    backend
        .trash_threads(&[thread_of(&cache, "<l1@x>")])
        .unwrap();
    backend
        .send_message(&rfc822("Hi", "there", "<s1@rumomail>", ""), None)
        .unwrap();
    cache.sync(backend).unwrap();
    let log = server.log();
    for forbidden in [
        "UID MOVE",
        "UID EXPUNGE",
        "ENABLE",
        "IDLE",
        "CHANGEDSINCE",
        "RETURN (",
        "QRESYNC",
        "CONDSTORE",
        "AUTHENTICATE",
        "X-GM",
    ] {
        assert!(
            !log.iter().any(|l| l.contains(forbidden)),
            "{forbidden} was sent: {log:?}"
        );
    }
    assert!(log.iter().any(|l| l.starts_with("UID COPY")));
    assert!(log.iter().any(|l| l == "EXPUNGE"));
    // Folders were recognised by their names (no SPECIAL-USE).
    assert!(server.by_message_id("<l1@x>")[0].in_mailbox("Trash"));
    assert!(server.by_message_id("<s1@rumomail>")[0].in_mailbox("Sent"));
}

#[test]
fn a_changed_uidvalidity_on_a_plain_server_forces_a_resync() {
    let server = MockServer::plain();
    populate(&server);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let old = cache.by_header("<l1@x>").message.id.clone();
    server.renumber("INBOX");
    let applied = match cache.sync(backend) {
        Ok(applied) => applied,
        // The server hung up while renumbering.
        Err(e) if e.is_transient() => cache.sync(backend).unwrap(),
        Err(e) => panic!("{e}"),
    };
    assert!(applied.resynced);
    cache.assert_matches_plain(&server);
    assert_ne!(
        cache.by_header("<l1@x>").message.id,
        old,
        "ids carry the UIDVALIDITY"
    );
    // The old id no longer names anything.
    assert!(
        backend
            .get_messages(&[old], MessageFormat::Metadata)
            .unwrap()
            .is_empty()
    );
}

/// The plain-SMTP lost answer: the server took the whole message and the
/// connection died before its final reply. The client cannot know whether
/// it was accepted, so it neither retries nor files a Sent copy: it says
/// "may have been sent" and the outbox leaves the choice to the user.
#[test]
fn a_lost_final_smtp_reply_is_may_have_been_sent_and_never_retried() {
    use rumomail_imap::mock::MockAction;
    let server = MockServer::plain();
    populate(&server);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let message = rfc822("Lost", "hello", "<lost-1@rumomail>", "");

    server.smtp_fail_next("BODY", 1, MockAction::DropMidResponse);
    let err = backend.send_message(&message, None).unwrap_err();
    assert!(
        matches!(&err, rumomail_core::Error::MaybeSent(text) if text.contains("may have been sent")),
        "{err:?}"
    );
    assert!(!err.is_transient(), "never retried automatically");
    // It did leave, exactly once, and nothing was filed under Sent.
    assert_eq!(server.sent().len(), 1);
    assert!(server.by_message_id("<lost-1@rumomail>").is_empty());
    assert_eq!(server.count("APPEND"), 0);

    // The connection dying before the end of the message is not that: the
    // server cannot have accepted it, so the outbox may retry.
    server.smtp_fail_next("DATA", 1, MockAction::Drop);
    let err = backend.send_message(&message, None).unwrap_err();
    assert!(err.is_transient(), "{err:?}");
    assert_eq!(server.sent().len(), 1);
}

/// A change addressed by message ids of a mailbox that was renumbered
/// (UIDVALIDITY changed) must not silently touch nothing.
#[test]
fn a_change_to_renumbered_messages_is_a_stale_target_not_a_silent_no_op() {
    let server = MockServer::plain();
    populate(&server);
    let client = open(&server);
    let backend = client.backend.as_ref();
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let old = cache.by_header("<l1@x>").message.id.clone();
    server.renumber("INBOX");
    let err = loop {
        match backend.modify_messages(std::slice::from_ref(&old), &delta(&[sys::STARRED], &[])) {
            // The server hung up while renumbering.
            Err(e) if e.is_transient() => continue,
            other => break other.unwrap_err(),
        }
    };
    assert!(
        matches!(&err, rumomail_core::Error::StaleTarget(mailbox) if mailbox == "INBOX"),
        "{err:?}"
    );
    assert!(!err.is_transient());
    assert!(
        !server.by_message_id("<l1@x>")[0].has_flag("\\Flagged"),
        "nothing changed"
    );
    // The outbox can find it again by its Message-ID, in the same folder,
    // and the change then lands.
    let renumbered = backend
        .find_renumbered(&old, "<l1@x>")
        .unwrap()
        .expect("still in the Inbox");
    assert_ne!(renumbered, old);
    assert!(
        backend
            .find_renumbered(&old, "<nobody@x>")
            .unwrap()
            .is_none()
    );
    backend
        .modify_messages(
            std::slice::from_ref(&renumbered),
            &delta(&[sys::STARRED], &[]),
        )
        .unwrap();
    assert!(server.by_message_id("<l1@x>")[0].has_flag("\\Flagged"));
    backend
        .modify_messages(
            std::slice::from_ref(&renumbered),
            &delta(&[], &[sys::STARRED]),
        )
        .unwrap();
    // After a sync the new id works.
    let applied = match cache.sync(backend) {
        Ok(applied) => applied,
        Err(e) if e.is_transient() => cache.sync(backend).unwrap(),
        Err(e) => panic!("{e}"),
    };
    assert!(applied.resynced);
    let new = cache.by_header("<l1@x>").message.id.clone();
    assert_eq!(new, renumbered, "the id the resync reports");
    backend
        .modify_messages(&[new], &delta(&[sys::STARRED], &[]))
        .unwrap();
    assert!(server.by_message_id("<l1@x>")[0].has_flag("\\Flagged"));
}
