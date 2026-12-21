//! End-to-end: the app's service stack (SQLite store, Gmail service, sync
//! engine, outbox) against the mock Gmail server, below the views.
//!
//! first sync → cached restart → new mail → archive/star/label/trash round
//! trips → compose/reply/send → draft autosave → local and remote search →
//! offline mutations replayed → two isolated accounts, account tags, label
//! colours and shared labels.

mod stack;

use rumomail_core::backend::LabelSpec;
use rumomail_core::model::{ComposeMode, LabelColor, system_labels};
use rumomail_core::mutation::{LabelDelta, MailAction};
use rumomail_core::query::{AccountScope, MailboxView, PageRequest};
use rumomail_core::service::{ColorTarget, MailService};
use rumomail_core::shared::SharedLabelSpec;
use rumomail_core::{Address, LabelId, MessageId, ServiceEvent};
use rumomail_gmail::mock::IncomingMail;
use stack::{HOME, Stack, WAIT, WORK, drain, sender, wait_for, wait_until};

#[test]
fn first_sync_then_cached_restart_then_new_mail() {
    let mock = Stack::mock(60);
    let dir = tempfile::tempdir().unwrap();

    // ---- first run: sign in, download everything ----
    let (home_id, inbox_before, total_before) = {
        let app = Stack::open(&mock, dir.path(), |_| {});
        assert!(app.store().list_accounts().unwrap().is_empty());
        let home = app.sign_in(HOME);
        app.sync(home.id);
        let state = app.store().sync_state(home.id).unwrap();
        assert!(state.initial_sync_done && state.history_id.is_some());

        let inbox = app.label_ids(home.id, "INBOX");
        let mut on_server = mock.thread_ids(HOME, "INBOX");
        let mut cached = inbox.clone();
        on_server.sort();
        cached.sort();
        assert!(!cached.is_empty());
        assert_eq!(cached, on_server, "the cache mirrors the server's inbox");
        let total = app
            .store()
            .count_threads(&rumomail_core::query::ThreadQuery::new(
                AccountScope::One(home.id),
                MailboxView::label(system_labels::ALL_MAIL),
            ))
            .unwrap();
        assert!(total >= inbox.len() as u64);
        (home.id, inbox, total)
    };

    // ---- restart with the network down: everything comes from the cache ----
    mock.clear_requests();
    mock.fail_next("", 503, 10_000);
    {
        let app = Stack::open(&mock, dir.path(), |_| {});
        let accounts = app.store().list_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].email, HOME);
        assert!(accounts[0].authenticated);
        // Same rows, same order, and opening a thread needs no network.
        assert_eq!(app.label_ids(home_id, "INBOX"), inbox_before);
        let first = app.key(home_id, &inbox_before[0]);
        let detail = app.store().get_thread(&first).unwrap().expect("cached");
        assert!(!detail.messages.is_empty());
        assert_eq!(
            app.store()
                .count_threads(&rumomail_core::query::ThreadQuery::new(
                    AccountScope::One(home_id),
                    MailboxView::label(system_labels::ALL_MAIL),
                ))
                .unwrap(),
            total_before
        );
        assert!(
            mock.requests().is_empty(),
            "painting from the cache made {} requests",
            mock.requests().len()
        );

        // ---- network back: workers start, new mail arrives live ----
        mock.clear_faults();
        let events = app.events();
        app.backend.start().unwrap();
        // Let the first incremental pass finish so the delivery is "live".
        assert!(wait_until(WAIT, || mock.request_count("/history") > 0));
        let (message, thread) = mock.deliver(
            HOME,
            IncomingMail::new(sender(), "Lunch on Friday?", "Are you free at noon?"),
        );
        app.service().sync_now(Some(home_id));
        let mut seen = Vec::new();
        let new_mail = wait_for(&events, &mut seen, |event| match event {
            ServiceEvent::NewMail { message_ids, .. } => Some(message_ids.clone()),
            _ => None,
        })
        .expect("NewMail event");
        assert_eq!(new_mail, vec![MessageId::new(message)]);
        let inbox = app.label_ids(home_id, "INBOX");
        assert_eq!(inbox[0], thread, "newest first");
        assert_eq!(inbox.len(), inbox_before.len() + 1);
        let row = &app.list(AccountScope::One(home_id), MailboxView::inbox())[0];
        assert!(row.unread);
        assert_eq!(row.subject, "Lunch on Friday?");
        // The platform pipeline saw it too: one notification, badge updated.
        assert!(wait_until(WAIT, || app.fakes.notifier.mail().len() == 1));
        assert_eq!(app.fakes.notifier.mail()[0].subject, "Lunch on Friday?");
        assert!(wait_until(WAIT, || app.fakes.notifier.badge() > 0));
    }
}

#[test]
fn archive_star_label_trash_round_trip_to_the_server() {
    let mock = Stack::mock(0);
    let dir = tempfile::tempdir().unwrap();
    let app = Stack::open(&mock, dir.path(), |_| {});
    let account = app.sign_in(HOME);
    let id = account.id;
    let label = mock.create_label(HOME, "Follow up");
    let mut threads = Vec::new();
    for n in 0..4 {
        let (_, thread) = mock.deliver(
            HOME,
            IncomingMail::new(sender(), &format!("Topic {n}"), "Body text."),
        );
        threads.push(thread);
    }
    app.sync(id);
    assert_eq!(app.label_ids(id, "INBOX").len(), 4);
    let key = |n: usize| app.key(id, &threads[n]);
    let server_has = |n: usize, label: &str| {
        mock.thread(HOME, &threads[n])
            .iter()
            .all(|m| m.has_label(label))
    };

    // Archive: instant locally, then on the server.
    let archived = app
        .service()
        .apply(&MailAction::Archive {
            threads: vec![key(0)],
        })
        .unwrap();
    assert_eq!(archived.affected, 1);
    assert!(!app.label_ids(id, "INBOX").contains(&threads[0]));
    assert!(server_has(0, "INBOX"), "not pushed yet");
    app.flush(id);
    assert!(!server_has(0, "INBOX"));

    // Star.
    app.service()
        .apply(&MailAction::SetStarred {
            threads: vec![key(1)],
            starred: true,
        })
        .unwrap();
    assert_eq!(app.label_ids(id, "STARRED"), vec![threads[1].clone()]);
    app.flush(id);
    assert!(server_has(1, "STARRED"));

    // Label, and mark read.
    app.service()
        .apply(&MailAction::ModifyLabels {
            threads: vec![key(2)],
            delta: LabelDelta::new(&[&label], &[]),
        })
        .unwrap();
    app.service()
        .apply(&MailAction::SetRead {
            threads: vec![key(2)],
            read: true,
        })
        .unwrap();
    assert_eq!(app.label_ids(id, &label), vec![threads[2].clone()]);
    app.flush(id);
    assert!(server_has(2, &label));
    assert!(!server_has(2, "UNREAD"));

    // Trash.
    let trashed = app
        .service()
        .apply(&MailAction::Trash {
            threads: vec![key(3)],
        })
        .unwrap();
    assert_eq!(app.label_ids(id, "TRASH"), vec![threads[3].clone()]);
    assert!(!app.label_ids(id, "INBOX").contains(&threads[3]));
    app.flush(id);
    assert!(server_has(3, "TRASH"));

    // Undo the trash and the archive; both come back, here and there.
    app.service().undo(&trashed).unwrap();
    app.service().undo(&archived).unwrap();
    app.flush(id);
    assert!(server_has(3, "INBOX") && !server_has(3, "TRASH"));
    assert!(server_has(0, "INBOX"));
    assert_eq!(app.outbox_len(id), 0);

    // A sync afterwards changes nothing: cache and server agree.
    app.sync(id);
    let mut cached = app.label_ids(id, "INBOX");
    let mut remote = mock.thread_ids(HOME, "INBOX");
    cached.sort();
    remote.sort();
    assert_eq!(cached, remote);
    assert_eq!(cached.len(), 4);

    // A change made elsewhere (another client) arrives through history.
    mock.modify_thread(HOME, &threads[1], &[], &["INBOX"]);
    app.sync(id);
    assert!(!app.label_ids(id, "INBOX").contains(&threads[1]));
}

#[test]
fn compose_reply_send_and_draft_autosave() {
    let mock = Stack::mock(0);
    let dir = tempfile::tempdir().unwrap();
    let app = Stack::open(&mock, dir.path(), |_| {});
    let account = app.sign_in(HOME);
    let id = account.id;
    app.backend.start().unwrap();
    assert!(wait_until(WAIT, || app
        .store()
        .sync_state(id)
        .unwrap()
        .initial_sync_done));

    // ---- draft autosave: local at once, one coalesced upload ----
    let mut draft = app.service().new_draft(id).unwrap();
    assert!(draft.id.is_local());
    draft.to = vec![Address::new("Grace Okafor", "grace.okafor@example.org")];
    draft.subject = "Weekend".into();
    for text in ["Are", "Are you", "Are you around on Saturday?"] {
        draft.body = text.into();
        app.service().save_draft(&draft).unwrap();
        // Every save is in the local store immediately.
        let stored = app.store().list_drafts(AccountScope::One(id)).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].body, text);
    }
    assert!(wait_until(WAIT, || mock.drafts(HOME).len() == 1
        && app.outbox_len(id) == 0));
    assert_eq!(
        mock.drafts(HOME)[0].1.plain.as_deref().map(str::trim),
        Some("Are you around on Saturday?")
    );
    // The draft now carries Gmail's id; the composer's local id still works.
    let stored = app.store().list_drafts(AccountScope::One(id)).unwrap();
    assert!(!stored[0].id.is_local());

    // ---- send it ----
    let events = app.events();
    draft.body = "Are you around on Sunday instead?".into();
    app.service().save_draft(&draft).unwrap();
    app.service().send_draft(&draft).unwrap();
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, |event| {
        matches!(event, ServiceEvent::MessageSent { .. }).then_some(())
    })
    .expect("MessageSent");
    let sent: Vec<_> = mock
        .messages(HOME)
        .into_iter()
        .filter(|m| m.has_label("SENT"))
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].subject, "Weekend");
    assert_eq!(sent[0].to[0].email, "grace.okafor@example.org");
    assert!(sent[0].plain.as_deref().unwrap().contains("Sunday instead"));
    assert!(mock.drafts(HOME).is_empty(), "the draft became the message");
    assert!(wait_until(WAIT, || app
        .store()
        .list_drafts(AccountScope::All)
        .unwrap()
        .is_empty()));
    app.service().sync_now(Some(id));
    assert!(wait_until(WAIT, || app.label_ids(id, "SENT").len() == 1));

    // ---- reply to incoming mail ----
    let (message, thread) = mock.deliver(
        HOME,
        IncomingMail::new(sender(), "Offsite agenda", "Here is the plan.\nThoughts?"),
    );
    app.service().sync_now(Some(id));
    let thread_key = app.key(id, &thread);
    assert!(wait_until(WAIT, || app
        .store()
        .get_thread(&thread_key)
        .unwrap()
        .is_some()));
    let message = MessageId::new(message);
    let mut reply = app
        .service()
        .new_reply(&thread_key, &message, ComposeMode::Reply)
        .unwrap();
    assert_eq!(reply.to, vec![sender()]);
    assert_eq!(reply.subject, "Re: Offsite agenda");
    assert!(
        reply
            .quoted
            .as_deref()
            .unwrap()
            .contains("> Here is the plan.")
    );
    reply.body = "Looks good to me.".into();
    app.service().save_draft(&reply).unwrap();
    app.service().send_draft(&reply).unwrap();
    assert!(wait_until(WAIT, || {
        let messages = mock.thread(HOME, &thread);
        messages.len() == 2 && messages[1].has_label("SENT") && mock.drafts(HOME).is_empty()
    }));
    let in_thread = mock.thread(HOME, &thread);
    let answer = in_thread.last().unwrap();
    assert!(answer.has_label("SENT"));
    assert_eq!(answer.to[0].email, sender().email);
    assert!(answer.in_reply_to.is_some());
    assert!(
        answer
            .plain
            .as_deref()
            .unwrap()
            .starts_with("Looks good to me.")
    );
    // The conversation in the cache grows to two messages.
    app.service().sync_now(Some(id));
    assert!(wait_until(WAIT, || {
        app.store()
            .get_thread(&thread_key)
            .unwrap()
            .is_some_and(|t| t.messages.len() == 2)
    }));
    assert_eq!(app.outbox_len(id), 0);
}

#[test]
fn search_local_and_remote() {
    let mock = Stack::mock(40);
    let dir = tempfile::tempdir().unwrap();
    // Cache only part of the mailbox, so the server knows more than we do.
    let app = Stack::open(&mock, dir.path(), |config| {
        config.sync.page_size = 5;
        config.sync.initial_sync_threads = 5;
        config.sync.backfill_pages_per_cycle = 1;
        config.sync.backfill_pause_ms = 3_600_000;
    });
    let account = app.sign_in(HOME);
    let id = account.id;
    // The backfill would otherwise go on to cache the whole mailbox.
    app.backend.service.set_backfill_paused(id, true).unwrap();
    mock.deliver(
        HOME,
        IncomingMail::new(
            sender(),
            "Quarterly zeppelin maintenance",
            "The zeppelin hangar needs a new roof before winter.",
        ),
    );
    app.sync(id);
    let scope = AccountScope::One(id);

    // Local full-text search: subject and body words, operators.
    let hits = app.list(scope, MailboxView::Search("zeppelin".into()));
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].subject, "Quarterly zeppelin maintenance");
    let hits = app.list(scope, MailboxView::Search("hangar roof".into()));
    assert_eq!(hits.len(), 1, "body words are indexed");
    let from = app.list(
        scope,
        MailboxView::Search("from:priya.raman zeppelin".into()),
    );
    assert_eq!(from.len(), 1);
    assert!(
        app.list(scope, MailboxView::Search("zeppelin is:starred".into()))
            .is_empty()
    );
    let unread = app.list(scope, MailboxView::Search("is:unread in:inbox".into()));
    assert!(unread.iter().all(|t| t.unread && t.in_inbox()));
    assert!(
        app.list(scope, MailboxView::Search("xyzzyplugh".into()))
            .is_empty()
    );

    // Remote search finds mail the cache does not hold, and caches it.
    let cached_before = app
        .list(scope, MailboxView::label(system_labels::ALL_MAIL))
        .len();
    assert!(cached_before < mock.thread_count(HOME));
    let known: Vec<String> = app
        .list(scope, MailboxView::label(system_labels::ALL_MAIL))
        .into_iter()
        .map(|t| t.key.thread_id.as_str().to_owned())
        .collect();
    let unknown = mock
        .messages(HOME)
        .into_iter()
        .find(|m| !known.contains(&m.thread_id) && !m.has_label("TRASH") && !m.has_label("SPAM"))
        .expect("a thread outside the cache");
    let word = unknown
        .subject
        .split_whitespace()
        .max_by_key(|w| w.len())
        .unwrap()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_owned();
    let (page, _next) = app
        .service()
        .search_remote(id, &format!("subject:{word}"), &PageRequest::top(50), None)
        .unwrap();
    assert!(
        page.threads
            .iter()
            .any(|t| t.key.thread_id.as_str() == unknown.thread_id),
        "remote search for {word:?} found {:?}",
        page.threads.iter().map(|t| &t.subject).collect::<Vec<_>>()
    );
    assert!(
        app.store()
            .get_thread(&app.key(id, &unknown.thread_id))
            .unwrap()
            .is_some(),
        "remote results are cached"
    );
}

#[test]
fn offline_mutations_are_queued_then_replayed() {
    let mock = Stack::mock(0);
    let dir = tempfile::tempdir().unwrap();
    let (id, threads) = {
        let app = Stack::open(&mock, dir.path(), |_| {});
        let account = app.sign_in(HOME);
        let id = account.id;
        let mut threads = Vec::new();
        for n in 0..3 {
            threads.push(
                mock.deliver(
                    HOME,
                    IncomingMail::new(sender(), &format!("Item {n}"), "Text"),
                )
                .1,
            );
        }
        app.sync(id);

        // ---- the network goes away ----
        mock.fail_next("", 503, 10_000);
        mock.clear_requests();
        app.service()
            .apply(&MailAction::Archive {
                threads: vec![app.key(id, &threads[0])],
            })
            .unwrap();
        app.service()
            .apply(&MailAction::SetStarred {
                threads: vec![app.key(id, &threads[1])],
                starred: true,
            })
            .unwrap();
        let created = app
            .service()
            .create_label(
                id,
                &LabelSpec {
                    name: "Waiting".into(),
                    color: None,
                    show_in_sidebar: true,
                },
            )
            .unwrap();
        assert!(created.id.is_local(), "created offline");
        app.service()
            .apply(&MailAction::ModifyLabels {
                threads: vec![app.key(id, &threads[2])],
                delta: LabelDelta {
                    add: vec![created.id.clone()],
                    remove: vec![],
                },
            })
            .unwrap();
        // The UI state is already what the user asked for.
        assert!(!app.label_ids(id, "INBOX").contains(&threads[0]));
        assert_eq!(app.label_ids(id, "STARRED"), vec![threads[1].clone()]);
        assert_eq!(
            app.label_ids(id, created.id.as_str()),
            vec![threads[2].clone()]
        );
        assert_eq!(app.outbox_len(id), 4);
        // Pushing fails, nothing is lost, the server is untouched.
        let _ = app.service().flush_outbox_blocking(id);
        assert_eq!(app.outbox_len(id), 4);
        assert!(mock.thread(HOME, &threads[0])[0].has_label("INBOX"));
        assert!(mock.label_named(HOME, "Waiting").is_none());
        (id, threads)
    };

    // ---- the app is quit and started again while still offline ----
    let app = Stack::open(&mock, dir.path(), |_| {});
    assert_eq!(app.outbox_len(id), 4, "the outbox survives a restart");
    assert!(!app.label_ids(id, "INBOX").contains(&threads[0]));

    // ---- back online: the queue replays in order ----
    mock.clear_faults();
    let events = app.events();
    app.backend.start().unwrap();
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    assert!(!mock.thread(HOME, &threads[0])[0].has_label("INBOX"));
    assert!(mock.thread(HOME, &threads[1])[0].has_label("STARRED"));
    let waiting = mock.label_named(HOME, "Waiting").expect("label created");
    assert!(mock.thread(HOME, &threads[2])[0].has_label(&waiting.id));
    // The local label took Gmail's id, and the thread followed it.
    let assigned = drain(&events).into_iter().any(|event| {
        matches!(event, ServiceEvent::LabelIdAssigned { label_id, .. } if label_id.as_str() == waiting.id)
    });
    assert!(assigned, "LabelIdAssigned was published");
    assert_eq!(app.label_ids(id, &waiting.id), vec![threads[2].clone()]);
    assert!(
        app.store()
            .list_labels(id)
            .unwrap()
            .iter()
            .all(|label| !label.id.is_local())
    );
}

#[test]
fn two_accounts_tags_label_colours_and_shared_labels() {
    let mock = Stack::mock(0);
    let dir = tempfile::tempdir().unwrap();
    let app = Stack::open(&mock, dir.path(), |_| {});
    let home = app.sign_in(HOME);
    let work = app.sign_in(WORK);
    assert_ne!(home.id, work.id);

    // ---- account tags (A) ----
    let mut tagged = work.clone();
    tagged.alias = Some("  Work ".into());
    tagged.color = Some("#16A766".into());
    app.service().update_account(&tagged).unwrap();
    let stored = app.store().get_account(work.id).unwrap().unwrap();
    assert_eq!(stored.alias.as_deref(), Some("Work"));
    assert_eq!(stored.tag(), "Work");
    assert_eq!(stored.tag_color(), "#16a766");
    let mut bad = stored.clone();
    bad.color = Some("greenish".into());
    assert!(app.service().update_account(&bad).is_err());
    let untagged = app.store().get_account(home.id).unwrap().unwrap();
    assert_eq!(untagged.tag(), "alex.morgan");
    assert_ne!(untagged.tag_color(), stored.tag_color());

    // ---- isolation: each account sees only its own mail ----
    let home_travel = mock.create_colored_label(HOME, "Travel", "#16a765", "#ffffff");
    let work_travel = mock.create_label(WORK, "Travel");
    let (_, h1) = mock.deliver(
        HOME,
        IncomingMail::new(sender(), "Flight to Lisbon", "Boarding pass attached").labels(&[
            "INBOX",
            "UNREAD",
            &home_travel,
        ]),
    );
    let (_, h2) = mock.deliver(HOME, IncomingMail::new(sender(), "Dinner?", "Friday"));
    let (_, w1) = mock.deliver(
        WORK,
        IncomingMail::new(sender(), "Offsite in Porto", "Agenda").labels(&[
            "INBOX",
            "UNREAD",
            &work_travel,
        ]),
    );
    let (_, w2) = mock.deliver(
        WORK,
        IncomingMail::new(sender(), "Budget review", "Numbers"),
    );
    app.sync(home.id);
    app.sync(work.id);

    let mut home_inbox = app.label_ids(home.id, "INBOX");
    home_inbox.sort();
    let mut expected = vec![h1.clone(), h2.clone()];
    expected.sort();
    assert_eq!(home_inbox, expected);
    let mut work_inbox = app.label_ids(work.id, "INBOX");
    work_inbox.sort();
    let mut expected = vec![w1.clone(), w2.clone()];
    expected.sort();
    assert_eq!(work_inbox, expected);
    // The unified inbox is the union, newest first, each row tagged.
    let unified = app.list(AccountScope::All, MailboxView::inbox());
    assert_eq!(unified.len(), 4);
    assert!(unified.windows(2).all(|w| w[0].last_date >= w[1].last_date));
    assert_eq!(
        unified
            .iter()
            .filter(|t| t.key.account_id == work.id)
            .count(),
        2
    );
    // Per-account sync state and unread counts are separate.
    assert_ne!(app.store().sync_state(home.id).unwrap().history_id, None);
    let unread = |account| {
        app.store()
            .get_label(account, &LabelId::new("INBOX"))
            .unwrap()
            .unwrap()
            .threads_unread
    };
    assert_eq!((unread(home.id), unread(work.id)), (2, 2));
    // An action in one account never touches the other.
    app.service()
        .apply(&MailAction::Archive {
            threads: vec![app.key(home.id, &h2)],
        })
        .unwrap();
    app.flush(home.id);
    app.flush(work.id);
    assert_eq!(app.label_ids(work.id, "INBOX").len(), 2);
    assert_eq!(mock.thread_ids(WORK, "INBOX").len(), 2);
    assert_eq!(mock.thread_ids(HOME, "INBOX"), vec![h1.clone()]);
    // A thread id of one account is not reachable through the other.
    assert!(
        app.store()
            .get_thread(&app.key(work.id, &h1))
            .unwrap()
            .is_none()
    );
    // Search is scoped too.
    assert_eq!(
        app.list(
            AccountScope::One(work.id),
            MailboxView::Search("Lisbon".into())
        )
        .len(),
        0
    );
    assert_eq!(
        app.list(AccountScope::All, MailboxView::Search("Lisbon".into()))
            .len(),
        1
    );
    // Sending uses the chosen account.
    let mut draft = app.service().new_draft(work.id).unwrap();
    draft.to = vec![sender()];
    draft.subject = "From work".into();
    draft.body = "Sent from the work account.".into();
    app.service().save_draft(&draft).unwrap();
    app.service().send_draft(&draft).unwrap();
    assert!(wait_until(WAIT, || {
        let _ = app.service().flush_outbox_blocking(work.id);
        mock.messages(WORK).iter().any(|m| m.has_label("SENT"))
    }));
    assert!(mock.messages(HOME).iter().all(|m| !m.has_label("SENT")));
    let sent = mock
        .messages(WORK)
        .into_iter()
        .find(|m| m.has_label("SENT"))
        .unwrap();
    assert_eq!(sent.from.email, WORK);

    // ---- label colours (B) ----
    let home_label = LabelId::new(home_travel.clone());
    let synced = app
        .store()
        .get_label(home.id, &home_label)
        .unwrap()
        .unwrap();
    assert_eq!(
        synced.color.as_ref().map(|c| c.background.as_str()),
        Some("#16a765"),
        "Gmail's colour is shown by default"
    );
    // A local override wins for display and survives a label sync.
    let local = LabelColor {
        background: "#123456".into(),
        text: "#ffffff".into(),
    };
    app.service()
        .set_label_color(home.id, &home_label, Some(&local), ColorTarget::Local)
        .unwrap();
    app.sync(home.id);
    let shown = app
        .store()
        .get_label(home.id, &home_label)
        .unwrap()
        .unwrap();
    assert_eq!(shown.effective_color().unwrap().background, "#123456");
    assert_eq!(
        mock.label_named(HOME, "Travel")
            .unwrap()
            .color
            .map(|c| c.0)
            .as_deref(),
        Some("#16a765"),
        "a local override does not change Gmail"
    );
    // Pushing to Gmail is refused outside the palette and applied inside it.
    assert!(
        app.service()
            .set_label_color(home.id, &home_label, Some(&local), ColorTarget::Gmail)
            .is_err()
    );
    let palette = LabelColor {
        background: "#4986e7".into(),
        text: "#ffffff".into(),
    };
    let work_label = LabelId::new(work_travel.clone());
    app.service()
        .set_label_color(work.id, &work_label, Some(&palette), ColorTarget::Gmail)
        .unwrap();
    app.flush(work.id);
    assert_eq!(
        mock.label_named(WORK, "Travel")
            .unwrap()
            .color
            .map(|c| c.0)
            .as_deref(),
        Some("#4986e7")
    );

    // ---- shared labels across the two accounts (D) ----
    let suggestions = app.service().shared_label_suggestions().unwrap();
    let travel = suggestions
        .iter()
        .find(|s| s.name == "Travel")
        .expect("same-named labels are offered for merging");
    let shared = app
        .service()
        .accept_shared_label_suggestion(travel)
        .unwrap();
    assert_eq!(shared.links.len(), 2);
    // One merged list across both accounts.
    let merged = app.list(AccountScope::All, MailboxView::SharedLabel(shared.id));
    let mut merged_ids: Vec<String> = merged
        .iter()
        .map(|t| t.key.thread_id.as_str().to_owned())
        .collect();
    merged_ids.sort();
    let mut expected = vec![h1.clone(), w1.clone()];
    expected.sort();
    assert_eq!(merged_ids, expected);
    // label:name spans accounts in the unified scope.
    assert_eq!(
        app.list(
            AccountScope::All,
            MailboxView::Search("label:travel".into())
        )
        .len(),
        2
    );
    // Applying it to a thread applies the linked Gmail label in that
    // thread's own account.
    app.service()
        .apply(&MailAction::ModifySharedLabels {
            threads: vec![app.key(work.id, &w2)],
            add: vec![shared.id],
            remove: vec![],
        })
        .unwrap();
    app.flush(work.id);
    assert!(mock.thread(WORK, &w2)[0].has_label(&work_travel));
    assert_eq!(
        app.list(AccountScope::All, MailboxView::SharedLabel(shared.id))
            .len(),
        3
    );
    // A new shared label creates its Gmail label on first use in an account.
    let urgent = app
        .service()
        .create_shared_label(
            &SharedLabelSpec {
                name: "Urgent".into(),
                color: None,
            },
            &[home.id],
        )
        .unwrap();
    app.service()
        .apply(&MailAction::ModifySharedLabels {
            threads: vec![app.key(work.id, &w1)],
            add: vec![urgent.id],
            remove: vec![],
        })
        .unwrap();
    assert!(wait_until(WAIT, || {
        let _ = app.service().flush_outbox_blocking(home.id);
        let _ = app.service().flush_outbox_blocking(work.id);
        mock.label_named(WORK, "Urgent").is_some() && mock.label_named(HOME, "Urgent").is_some()
    }));
    let work_urgent = mock.label_named(WORK, "Urgent").unwrap();
    assert!(wait_until(WAIT, || {
        let _ = app.service().flush_outbox_blocking(work.id);
        mock.thread(WORK, &w1)[0].has_label(&work_urgent.id)
    }));
    let listed = app.store().list_shared_labels().unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|s| s.id == urgent.id)
            .unwrap()
            .links
            .len(),
        2
    );

    // ---- removing an account leaves the other intact ----
    app.service().remove_account(home.id).unwrap();
    assert_eq!(app.store().list_accounts().unwrap().len(), 1);
    assert_eq!(app.label_ids(work.id, "INBOX").len(), 2);
    assert!(
        app.list(AccountScope::All, MailboxView::inbox())
            .iter()
            .all(|t| t.key.account_id == work.id)
    );
}

/// A draft written in another client (it exists only on the server) can be
/// continued and sent: it is adopted under Gmail's draft id, so editing
/// updates that draft and sending leaves no copy behind in Drafts.
#[test]
fn a_draft_from_another_client_is_edited_and_sent() {
    let mock = Stack::mock(30);
    let dir = tempfile::tempdir().unwrap();
    let app = Stack::open(&mock, dir.path(), |_| {});
    let home = app.sign_in(HOME);
    let id = home.id;
    app.backend.start().unwrap();
    assert!(wait_until(WAIT, || app
        .store()
        .sync_state(id)
        .unwrap()
        .initial_sync_done));

    // The seeded mailbox has two server-side drafts; none is known locally.
    let on_server = mock.drafts(HOME);
    assert_eq!(on_server.len(), 2);
    assert!(
        app.store()
            .list_drafts(AccountScope::All)
            .unwrap()
            .is_empty()
    );
    let in_drafts = app.list(
        AccountScope::One(id),
        MailboxView::label(system_labels::DRAFT),
    );
    assert_eq!(in_drafts.len(), 2, "both show in the Drafts mailbox");
    let thread = in_drafts
        .iter()
        .find(|thread| thread.subject == "Re: Dinner on Saturday?")
        .expect("the dinner draft");
    let (server_id, original) = on_server
        .iter()
        .find(|(_, message)| message.subject == "Re: Dinner on Saturday?")
        .cloned()
        .unwrap();

    // ---- opening it in Drafts: adopted under the server's id ----
    let mut draft = app
        .backend
        .adopt_server_draft(&thread.key)
        .unwrap()
        .expect("the thread has a draft");
    assert_eq!(draft.id.as_str(), server_id);
    assert!(!draft.id.is_local());
    assert_eq!(draft.subject, "Re: Dinner on Saturday?");
    assert_eq!(draft.to.len(), 1);
    assert_eq!(draft.to[0].email, "tom.whitfield@example.org");
    assert_eq!(draft.body, original.plain.as_deref().unwrap().trim_end());
    assert_eq!(draft.thread_id, None, "its thread is only the draft itself");
    // Adopting again (opening it a second time) gives the same local draft.
    let stored = app.store().list_drafts(AccountScope::One(id)).unwrap();
    assert_eq!(stored.len(), 1);
    let again = app
        .backend
        .adopt_server_draft(&thread.key)
        .unwrap()
        .unwrap();
    assert_eq!(again.id, draft.id);
    assert_eq!(
        app.store()
            .list_drafts(AccountScope::One(id))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(app.outbox_len(id), 0, "adopting uploads nothing");

    // ---- editing it updates the same Gmail draft ----
    draft.body = "Saturday works! Shall I book the place on the corner for 7?".into();
    app.service().save_draft(&draft).unwrap();
    assert!(wait_until(WAIT, || {
        app.outbox_len(id) == 0
            && mock.drafts(HOME).iter().any(|(draft_id, message)| {
                *draft_id == server_id
                    && message
                        .plain
                        .as_deref()
                        .is_some_and(|text| text.contains("on the corner"))
            })
    }));
    assert_eq!(
        mock.drafts(HOME).len(),
        2,
        "updated in place, not duplicated"
    );

    // ---- sending it removes it from Drafts, here and on the server ----
    let events = app.events();
    app.service().send_draft(&draft).unwrap();
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, |event| {
        matches!(event, ServiceEvent::MessageSent { .. }).then_some(())
    })
    .expect("MessageSent");
    let sent: Vec<_> = mock
        .messages(HOME)
        .into_iter()
        .filter(|m| {
            m.has_label("SENT")
                && m.plain
                    .as_deref()
                    .is_some_and(|text| text.contains("on the corner"))
        })
        .collect();
    assert_eq!(sent.len(), 1, "sent once");
    assert_eq!(sent[0].subject, "Re: Dinner on Saturday?");
    assert!(!sent[0].has_label("DRAFT"));
    assert_eq!(sent[0].to[0].email, "tom.whitfield@example.org");
    let left = mock.drafts(HOME);
    assert_eq!(left.len(), 1, "only the other draft is left on the server");
    assert_ne!(left[0].0, server_id);
    assert!(wait_until(WAIT, || app
        .store()
        .list_drafts(AccountScope::All)
        .unwrap()
        .is_empty()));
    app.sync(id);
    assert!(wait_until(WAIT, || {
        app.list(
            AccountScope::One(id),
            MailboxView::label(system_labels::DRAFT),
        )
        .len()
            == 1
    }));

    // A conversation without a draft has nothing to adopt.
    let inbox = app.list(
        AccountScope::One(id),
        MailboxView::label(system_labels::INBOX),
    );
    assert!(
        app.backend
            .adopt_server_draft(&inbox[0].key)
            .unwrap()
            .is_none()
    );
}
