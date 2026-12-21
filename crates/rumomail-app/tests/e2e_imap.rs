//! End-to-end: an account connected the default way (e-mail address + app
//! password, IMAP + SMTP) on the app's real service stack: SQLite store,
//! the sync engine and outbox shared with the Gmail API backend, the
//! platform pipeline. The servers are `rumomail_imap::mock` (real TLS with a
//! throw-away CA, Gmail's IMAP extensions); nothing here touches a real
//! mailbox.
//!
//! add account (and every way it fails) → first sync → cached restart →
//! IDLE push → one-time-code pipeline → archive / label / star / trash →
//! compose, reply, send, drafts → snooze → local and server search →
//! offline queue replay → an IMAP account and a Gmail API account side by
//! side under one shared label.

mod stack;

use rumomail_core::account::{
    AppPassword, Capabilities, ConnectionErrorKind, ConnectionKind, ConnectionStage,
    password_secret_name,
};
use rumomail_core::config::AppConfig;
use rumomail_core::event::ServiceEvent;
use rumomail_core::model::ComposeMode;
use rumomail_core::mutation::{LabelDelta, MailAction};
use rumomail_core::platform::PlatformEvent;
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::syncpolicy::PollingPolicy;
use rumomail_core::{Account, AccountId, Address, CancelToken, ThreadKey, Timestamp};
use rumomail_gmail::mock::IncomingMail;
use rumomail_imap::mock::{MockAction, MockMail, MockMessage, MockServer};
use stack::{HOME, Stack, WAIT, wait_for, wait_until};
use std::path::Path;
use std::time::{Duration, Instant};

const INBOX: &str = "\\Inbox";
const TRASH_BOX: &str = "[Gmail]/Trash";
const DRAFTS_BOX: &str = "[Gmail]/Drafts";

fn open(imap: &MockServer, dir: &Path, tweak: impl FnOnce(&mut AppConfig)) -> Stack {
    let gmail = Stack::mock(0);
    Stack::open_trusting(&gmail, imap.trust(), dir, tweak)
}

/// Connect the mock's mailbox the way the add-account form does.
fn connect(app: &Stack, imap: &MockServer) -> Account {
    let outcome = app
        .service()
        .connect_account(1, &imap.request(), &CancelToken::new())
        .expect("connect_account");
    assert!(outcome.report.ok(), "{:?}", outcome.report.failure);
    outcome.account.expect("the account row")
}

fn mail(from: &str, subject: &str, body: &str) -> MockMail {
    let address = format!("{}@example.org", from.to_lowercase());
    MockMail::new((from, &address), "ada@gmail.com", subject, body)
}

fn find(app: &Stack, account: AccountId, subject: &str) -> Option<ThreadKey> {
    app.list(
        AccountScope::One(account),
        MailboxView::label(rumomail_core::model::system_labels::ALL_MAIL),
    )
    .into_iter()
    .chain(app.list(AccountScope::One(account), MailboxView::label("TRASH")))
    .find(|thread| thread.subject == subject)
    .map(|thread| thread.key)
}

fn subjects(app: &Stack, account: AccountId, label: &str) -> Vec<String> {
    let mut subjects: Vec<_> = app
        .list(AccountScope::One(account), MailboxView::label(label))
        .into_iter()
        .map(|thread| thread.subject)
        .collect();
    subjects.sort();
    subjects
}

fn on_server(imap: &MockServer, id: u64) -> MockMessage {
    imap.message(id).expect("the message is on the server")
}

/// Long polling intervals: whatever arrives quickly arrived through IDLE.
fn no_polling(config: &mut AppConfig) {
    config.sync.polling = PollingPolicy {
        active_secs: 600,
        recent_secs: 600,
        idle_secs: 600,
        max_idle_secs: 600,
        ..Default::default()
    };
}

#[test]
fn an_account_is_added_with_an_app_password_and_every_failure_is_named() {
    let imap = MockServer::gmail();
    imap.seed(12, 3);
    let dir = tempfile::tempdir().unwrap();
    let app = open(&imap, dir.path(), |_| {});
    let events = app.events();
    let try_connect = |password: Option<&str>| {
        let mut request = imap.request();
        if let Some(password) = password {
            request.password = Some(
                AppPassword::from_user_input(password, rumomail_core::account::MailProvider::Gmail)
                    .unwrap(),
            );
        }
        app.service()
            .connect_account(7, &request, &CancelToken::new())
            .expect("the call itself succeeds; the report carries the failure")
    };
    let kind_of = |password: Option<&str>| {
        let outcome = try_connect(password);
        assert!(outcome.account.is_none(), "a failed test adds nothing");
        let failure = outcome.report.failure.expect("a failure");
        (failure.stage, failure.kind)
    };

    // ---- each way it can go wrong, with the stage and the precise kind ----
    assert_eq!(
        kind_of(Some("not the password")),
        (
            ConnectionStage::ImapLogin,
            ConnectionErrorKind::WrongPassword
        )
    );
    for (server_says, kind) in [
        (
            "[ALERT] Application-specific password required: https://support.google.com/accounts/answer/185833 (Failure)",
            ConnectionErrorKind::AppPasswordRequired,
        ),
        (
            "[ALERT] Your account is not enabled for IMAP use. Please visit your Gmail settings page and enable your account for IMAP access. (Failure)",
            ConnectionErrorKind::ImapDisabled,
        ),
        (
            "[ALERT] IMAP access is disabled for your domain. Please contact your domain administrator for questions about this feature. (Failure)",
            ConnectionErrorKind::ImapDisabledByAdmin,
        ),
    ] {
        imap.set_login_failure(Some(server_says));
        assert_eq!(
            kind_of(None),
            (ConnectionStage::ImapLogin, kind),
            "{server_says}"
        );
    }
    imap.set_login_failure(None);
    // The network: nothing listens on the port.
    let mut unreachable = imap.request();
    unreachable.settings.imap.port = 1;
    let outcome = app
        .service()
        .connect_account(8, &unreachable, &CancelToken::new())
        .unwrap();
    let failure = outcome.report.failure.expect("unreachable");
    assert_eq!(failure.stage, ConnectionStage::ImapConnect);
    assert!(
        matches!(
            failure.kind,
            ConnectionErrorKind::Unreachable | ConnectionErrorKind::Timeout
        ),
        "{failure:?}"
    );
    // A certificate from a CA nobody trusts is refused, never waved through.
    let stranger = MockServer::gmail();
    let outcome = app
        .service()
        .connect_account(9, &stranger.request(), &CancelToken::new())
        .unwrap();
    assert_eq!(
        outcome.report.failure.map(|f| f.kind),
        Some(ConnectionErrorKind::CertificateInvalid)
    );
    // An app password pasted with its spaces is accepted as typed by Google.
    assert!(app.store().list_accounts().unwrap().is_empty());
    assert_eq!(imap.plaintext_auth_attempts(), 0, "never before TLS");

    // ---- and the way it goes right ----
    while events.try_recv().is_ok() {}
    let spaced = "mock mock mock mock";
    let outcome = try_connect(Some(spaced));
    assert!(outcome.report.ok(), "{:?}", outcome.report.failure);
    let account = outcome.account.expect("the account");
    assert_eq!(account.email, imap.email());
    assert_eq!(account.connection.kind(), ConnectionKind::ImapSmtp);
    assert!(account.authenticated);
    let mut seen = Vec::new();
    let mut stages = Vec::new();
    wait_for(&events, &mut seen, |event| match event {
        ServiceEvent::ConnectionTestProgress { test_id: 7, stage } => {
            stages.push(*stage);
            None
        }
        ServiceEvent::ConnectionTestFinished { test_id: 7, report } => Some(report.ok()),
        _ => None,
    })
    .expect("the test reports its progress");
    assert_eq!(stages.first(), Some(&ConnectionStage::ImapConnect));
    assert!(stages.contains(&ConnectionStage::SmtpLogin), "{stages:?}");

    // What an IMAP account can and cannot do is stated, not discovered by
    // failing.
    let capabilities: Capabilities = app.service().account_capabilities(account.id).unwrap();
    assert!(capabilities.push && capabilities.gmail_search);
    assert!(!capabilities.server_filters && !capabilities.vacation_responder);
    assert!(!capabilities.needs_reauthorization);
    assert!(
        app.service()
            .create_filter(account.id, &Default::default())
            .is_err(),
        "server-side filters are a Gmail API feature"
    );

    // The password lives in the secret store only.
    let secrets = std::fs::read_to_string(dir.path().join("secrets.json")).unwrap();
    assert!(secrets.contains(&password_secret_name(imap.email())));
    for file in std::fs::read_dir(dir.path()).unwrap().flatten() {
        let path = file.path();
        if path.is_file() && path.file_name().unwrap() != "secrets.json" {
            let bytes = std::fs::read(&path).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(imap.password()) && !text.contains(spaced),
                "{} holds the password",
                path.display()
            );
        }
    }
    let debug = format!("{account:?} {:?}", imap.request());
    assert!(!debug.contains(imap.password()));

    // ---- first sync, then a restart from the cache with the server gone ----
    app.sync(account.id);
    let state = app.store().sync_state(account.id).unwrap();
    assert!(state.initial_sync_done);
    let inbox = subjects(&app, account.id, "INBOX");
    assert!(!inbox.is_empty());
    let expected = imap
        .messages()
        .iter()
        .filter(|m| m.has_label(INBOX))
        .map(|m| m.thread_id)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    assert_eq!(
        inbox.len(),
        expected,
        "the cache mirrors the server's inbox"
    );
    let id = account.id;
    drop(app);

    imap.fail_next("LOGIN", 1000, MockAction::Drop);
    imap.fail_next("AUTHENTICATE", 1000, MockAction::Drop);
    let app = open(&imap, dir.path(), |_| {});
    let accounts = app.store().list_accounts().unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].connection.kind(), ConnectionKind::ImapSmtp);
    assert_eq!(subjects(&app, id, "INBOX"), inbox, "served from the cache");
    app.backend.start().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        subjects(&app, id, "INBOX"),
        inbox,
        "an outage loses nothing"
    );
    assert!(app.store().get_account(id).unwrap().unwrap().authenticated);

    // The server is back: mail that arrived meanwhile is picked up without
    // downloading the mailbox again.
    imap.clear_faults();
    imap.deliver(&mail("Grace", "While you were away", "Hello again."));
    app.service().sync_now(Some(id));
    assert!(wait_until(WAIT, || subjects(&app, id, "INBOX")
        .contains(&"While you were away".to_owned())));

    // Removing the account removes its password too.
    app.service().remove_account(id).unwrap();
    let secrets = std::fs::read_to_string(dir.path().join("secrets.json")).unwrap_or_default();
    assert!(!secrets.contains(&password_secret_name(imap.email())));
}

#[test]
fn idle_delivers_new_mail_and_a_sign_in_code_reaches_the_clipboard() {
    const CODE: &str = "481516";
    let imap = MockServer::gmail();
    imap.seed(5, 11);
    let dir = tempfile::tempdir().unwrap();
    let app = open(&imap, dir.path(), |config| {
        no_polling(config);
        config.otp.auto_clear_secs = 60;
    });
    let account = connect(&app, &imap);
    app.sync(account.id);
    app.backend.start().unwrap();
    assert!(
        wait_until(WAIT, || imap.idling() >= 1
            && app.service().sync_status(account.id).push_connected),
        "the account idles on its inbox"
    );

    let platform = app.fakes.events.subscribe();
    let service_events = app.events();
    let started = Instant::now();
    imap.deliver(
        &MockMail::new(
            ("GitHub", "noreply@github.com"),
            imap.email(),
            "[GitHub] Please verify your device",
            &format!("Hey!\n\nVerification code: {CODE}\n\nThanks,\nThe GitHub Team\n"),
        )
        .at(Timestamp::now().as_secs()),
    );
    let mut seen = Vec::new();
    wait_for(&platform, &mut seen, |event| {
        matches!(event, PlatformEvent::CodeCopied { .. }).then_some(())
    })
    .unwrap_or_else(|| {
        panic!(
            "the code is copied; saw {seen:?}; status {:?}; inbox {:?}; log tail {:?}",
            app.service().sync_status(account.id),
            subjects(&app, account.id, "INBOX"),
            imap.log().iter().rev().take(12).collect::<Vec<_>>()
        )
    });
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(8),
        "push, not the 10-minute poll: {took:?}"
    );
    assert_eq!(app.fakes.clipboard.text().as_deref(), Some(CODE));
    let mut service_seen = Vec::new();
    wait_for(&service_events, &mut service_seen, |event| {
        matches!(event, ServiceEvent::NewMail { account_id, .. } if *account_id == account.id)
            .then_some(())
    })
    .expect("NewMail for the IMAP account");
    assert!(
        wait_until(WAIT, || app
            .fakes
            .notch
            .shown()
            .iter()
            .any(|content| format!("{content:?}").contains("GitHub"))),
        "the popup names the sender"
    );
    // The code itself is on the clipboard and in the popup only.
    for notification in app.fakes.notifier.mail() {
        assert!(!format!("{notification:?}").contains(CODE));
    }
    assert!(app.fakes.clipboard.is_concealed());
}

#[test]
fn archive_label_star_read_and_trash_round_trip_over_imap() {
    let imap = MockServer::gmail();
    let ids: Vec<u64> = (0..4)
        .map(|n| imap.deliver(&mail("Grace", &format!("Topic {n}"), "Body text.").at(1_000 + n)))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let app = open(&imap, dir.path(), |_| {});
    let account = connect(&app, &imap);
    let id = account.id;
    app.sync(id);
    assert_eq!(subjects(&app, id, "INBOX").len(), 4);
    let key = |n: usize| find(&app, id, &format!("Topic {n}")).expect("cached");

    // Archive: instant locally, then on the server.
    let archived = app
        .service()
        .apply(&MailAction::Archive {
            threads: vec![key(0)],
        })
        .unwrap();
    assert!(!subjects(&app, id, "INBOX").contains(&"Topic 0".to_owned()));
    assert!(on_server(&imap, ids[0]).has_label(INBOX), "not pushed yet");
    app.flush(id);
    assert!(!on_server(&imap, ids[0]).has_label(INBOX));

    // Star and mark read.
    app.service()
        .apply(&MailAction::SetStarred {
            threads: vec![key(1)],
            starred: true,
        })
        .unwrap();
    app.service()
        .apply(&MailAction::SetRead {
            threads: vec![key(1)],
            read: true,
        })
        .unwrap();
    assert_eq!(subjects(&app, id, "STARRED"), ["Topic 1"]);
    app.flush(id);
    assert!(on_server(&imap, ids[1]).has_flag("\\Flagged"));
    assert!(on_server(&imap, ids[1]).has_flag("\\Seen"));

    // A new label, created and applied through the outbox.
    let label = app
        .service()
        .create_label(
            id,
            &rumomail_core::backend::LabelSpec {
                name: "Follow up".into(),
                color: None,
                show_in_sidebar: true,
            },
        )
        .unwrap();
    app.service()
        .apply(&MailAction::ModifyLabels {
            threads: vec![key(2)],
            delta: LabelDelta::new(&[label.id.as_str()], &[]),
        })
        .unwrap();
    app.flush(id);
    assert!(on_server(&imap, ids[2]).has_label("Follow up"));
    assert!(imap.mailboxes().contains(&"Follow up".to_owned()));

    // Trash, then undo both the trash and the archive.
    let trashed = app
        .service()
        .apply(&MailAction::Trash {
            threads: vec![key(3)],
        })
        .unwrap();
    assert_eq!(subjects(&app, id, "TRASH"), ["Topic 3"]);
    app.flush(id);
    assert!(
        imap.in_mailbox(TRASH_BOX)
            .iter()
            .any(|m| m.thread_id == on_server_thread(&imap, "Topic 3")),
        "moved to the server's Trash"
    );
    app.service().undo(&trashed).unwrap();
    app.service().undo(&archived).unwrap();
    app.flush(id);
    assert!(imap.in_mailbox(TRASH_BOX).is_empty());
    assert_eq!(app.outbox_len(id), 0);

    // Cache and server agree after a sync, and nothing was duplicated.
    app.sync(id);
    assert_eq!(
        subjects(&app, id, "INBOX").len(),
        4,
        "server: {:?}",
        imap.messages()
    );
    let label_now = app
        .store()
        .list_labels(id)
        .unwrap()
        .into_iter()
        .find(|l| l.name == "Follow up")
        .expect("the label survives the sync");
    assert_eq!(subjects(&app, id, label_now.id.as_str()), ["Topic 2"]);
    assert_eq!(subjects(&app, id, "STARRED"), ["Topic 1"]);

    // A change made in another client arrives.
    imap.set_labels(ids[1], &[], &[INBOX]);
    imap.set_flags(ids[2], &["\\Flagged"], &[]);
    app.sync(id);
    assert!(!subjects(&app, id, "INBOX").contains(&"Topic 1".to_owned()));
    assert_eq!(subjects(&app, id, "STARRED"), ["Topic 1", "Topic 2"]);
}

/// The server-side conversation that holds the mail with this subject.
fn on_server_thread(imap: &MockServer, subject: &str) -> u64 {
    imap.messages()
        .into_iter()
        .find(|m| {
            imap.raw(m.id)
                .is_some_and(|raw| String::from_utf8_lossy(&raw).contains(subject))
        })
        .map(|m| m.thread_id)
        .expect("on the server")
}

#[test]
fn compose_reply_send_and_drafts_over_smtp_and_imap() {
    let imap = MockServer::gmail();
    let incoming = mail("Grace", "Offsite agenda", "Here is the plan.\nThoughts?");
    imap.deliver(&incoming);
    let dir = tempfile::tempdir().unwrap();
    let app = open(&imap, dir.path(), |_| {});
    let account = connect(&app, &imap);
    let id = account.id;
    app.sync(id);
    app.backend.start().unwrap();

    // ---- a draft: local at once, then APPENDed to the server's Drafts ----
    let mut draft = app.service().new_draft(id).unwrap();
    draft.to = vec![Address::new("Kenji", "kenji@studio.example")];
    draft.subject = "Weekend".into();
    draft.body = "Are you around on Saturday?".into();
    app.service().save_draft(&draft).unwrap();
    assert_eq!(
        app.store()
            .list_drafts(AccountScope::One(id))
            .unwrap()
            .len(),
        1
    );
    assert!(wait_until(WAIT, || imap.in_mailbox(DRAFTS_BOX).len() == 1
        && app.outbox_len(id) == 0));
    // Saving again replaces the server copy instead of piling up drafts.
    draft.body = "Are you around on Sunday instead?".into();
    app.service().save_draft(&draft).unwrap();
    assert!(wait_until(WAIT, || {
        let drafts = imap.in_mailbox(DRAFTS_BOX);
        drafts.len() == 1
            && imap
                .raw(drafts[0].id)
                .is_some_and(|raw| String::from_utf8_lossy(&raw).contains("Sunday instead"))
    }));

    // ---- send it: SMTP once, the draft is gone, no second copy in Sent ----
    let events = app.events();
    app.service().send_draft(&draft).unwrap();
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, |event| {
        matches!(event, ServiceEvent::MessageSent { .. }).then_some(())
    })
    .expect("MessageSent");
    let sent = imap.sent();
    assert_eq!(sent.len(), 1, "submitted exactly once");
    assert_eq!(sent[0].recipients, ["kenji@studio.example"]);
    let text = String::from_utf8_lossy(&sent[0].data).into_owned();
    assert!(text.contains("Subject: Weekend") && text.contains("Sunday instead"));
    assert!(!text.to_lowercase().contains("bcc:"));
    assert!(wait_until(WAIT, || imap.in_mailbox(DRAFTS_BOX).is_empty()));
    let sent_copies = imap
        .messages()
        .into_iter()
        .filter(|m| m.has_label("\\Sent"))
        .count();
    assert_eq!(
        sent_copies, 1,
        "Gmail files the copy; RumoMail does not APPEND another"
    );
    app.service().sync_now(Some(id));
    assert!(wait_until(WAIT, || subjects(&app, id, "SENT") == ["Weekend"]));
    assert!(
        app.store()
            .list_drafts(AccountScope::One(id))
            .unwrap()
            .is_empty()
    );

    // ---- reply: threaded on the server, the conversation grows locally ----
    let thread = find(&app, id, "Offsite agenda").unwrap();
    let message = app.store().get_thread(&thread).unwrap().unwrap().messages[0]
        .message
        .id
        .clone();
    let mut reply = app
        .service()
        .new_reply(&thread, &message, ComposeMode::Reply)
        .unwrap();
    assert_eq!(reply.to[0].email, "grace@example.org");
    assert_eq!(reply.subject, "Re: Offsite agenda");
    reply.body = "Looks good to me.".into();
    app.service().save_draft(&reply).unwrap();
    app.service().send_draft(&reply).unwrap();
    assert!(wait_until(WAIT, || imap.sent().len() == 2));
    let answer = String::from_utf8_lossy(&imap.sent()[1].data).into_owned();
    assert!(answer.contains(&format!("In-Reply-To: {}", incoming.message_id)));
    assert!(answer.contains("Looks good to me."));
    app.service().sync_now(Some(id));
    assert!(wait_until(WAIT, || {
        app.store()
            .get_thread(&thread)
            .unwrap()
            .is_some_and(|t| t.messages.len() == 2)
    }));
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    assert_eq!(imap.sent().len(), 2, "nothing is sent twice");

    // ---- a discarded draft disappears from the server too ----
    let mut scrap = app.service().new_draft(id).unwrap();
    scrap.subject = "Never mind".into();
    scrap.body = "…".into();
    app.service().save_draft(&scrap).unwrap();
    assert!(wait_until(WAIT, || imap.in_mailbox(DRAFTS_BOX).len() == 1));
    let stored = app.store().list_drafts(AccountScope::One(id)).unwrap();
    app.service().discard_draft(id, &stored[0].id).unwrap();
    assert!(wait_until(WAIT, || imap.in_mailbox(DRAFTS_BOX).is_empty()
        && app.outbox_len(id) == 0));
}

#[test]
fn snooze_uses_a_label_other_clients_see_and_wakes_after_a_restart() {
    let imap = MockServer::gmail();
    let first = imap.deliver(&mail("Grace", "Renewal", "Due next month.").at(1_000));
    imap.deliver(&mail("Kenji", "Lunch", "Thursday?").at(2_000));
    let dir = tempfile::tempdir().unwrap();
    let id;
    {
        let app = open(&imap, dir.path(), |_| {});
        let account = connect(&app, &imap);
        id = account.id;
        app.sync(id);
        let key = find(&app, id, "Renewal").unwrap();
        let tomorrow = Timestamp::now().plus(Duration::from_secs(24 * 3600));
        app.service()
            .apply(&MailAction::Snooze {
                threads: vec![key.clone()],
                wake_at: tomorrow,
            })
            .unwrap();
        assert_eq!(subjects(&app, id, "INBOX"), ["Lunch"]);
        let snoozed = app.store().list_snoozes(AccountScope::One(id)).unwrap();
        assert_eq!(snoozed.len(), 1);
        assert_eq!(snoozed[0].wake_at, tomorrow);
        app.flush(id);
        let server = on_server(&imap, first);
        assert!(!server.has_label(INBOX), "out of the inbox everywhere");
        assert!(server.has_label("Romail/Snoozed"), "{:?}", server.labels);
        // The app stays closed past the wake time (the time is moved back
        // rather than waiting a day).
        let label = app
            .store()
            .reserved_label(id, rumomail_core::labels::ReservedLabel::Snoozed)
            .unwrap()
            .expect("the reserved label");
        let wake_at = Timestamp::now().minus(Duration::from_secs(60));
        app.store()
            .apply_local_mutation(
                id,
                &rumomail_core::mutation::Mutation::SnoozeThreads {
                    thread_ids: vec![key.thread_id.clone()],
                    label_id: label.id.clone(),
                    wake_at,
                },
                Timestamp::now(),
            )
            .unwrap();
        // Quit before the app notices.
    }

    // Restart: the wake time survived and fires (overdue or on time).
    let app = open(&imap, dir.path(), |_| {});
    assert_eq!(
        app.store()
            .list_snoozes(AccountScope::One(id))
            .unwrap()
            .len(),
        1
    );
    app.backend.start().unwrap();
    assert!(
        wait_until(WAIT, || subjects(&app, id, "INBOX").len() == 2),
        "the conversation is back"
    );
    let top = app.list(AccountScope::One(id), MailboxView::label("INBOX"));
    assert_eq!(top[0].subject, "Renewal", "resurfaced at the top");
    assert!(wait_until(WAIT, || {
        let server = on_server(&imap, first);
        server.has_label(INBOX) && !server.has_label("Romail/Snoozed")
    }));
    assert!(
        app.store()
            .list_snoozes(AccountScope::One(id))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn search_is_local_first_and_asks_the_server_with_gmail_syntax() {
    let imap = MockServer::gmail();
    imap.seed(30, 5);
    imap.deliver(&mail(
        "Tomás",
        "Pelican migration",
        "The zanzibar route is confirmed.",
    ));
    let dir = tempfile::tempdir().unwrap();
    let app = open(&imap, dir.path(), |config| {
        // Keep only part of the mailbox so the server has more than the cache.
        config.sync.initial_sync_threads = 10;
    });
    let account = connect(&app, &imap);
    let id = account.id;
    app.service().set_backfill_paused(id, true).unwrap();
    app.sync(id);

    // Local full-text search over what is cached.
    let local = |text: &str| {
        app.store()
            .list_threads(
                &ThreadQuery::new(AccountScope::One(id), MailboxView::Search(text.into())),
                &PageRequest::top(50),
            )
            .unwrap()
            .threads
    };
    let hits = local("zanzibar");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].subject, "Pelican migration");
    assert_eq!(local("from:tomás pelican").len(), 1);
    assert!(local("xylophone").is_empty());

    // The server search finds mail that is not cached yet (X-GM-RAW).
    let cached = app
        .store()
        .count_threads(&ThreadQuery::new(
            AccountScope::One(id),
            MailboxView::label(rumomail_core::model::system_labels::ALL_MAIL),
        ))
        .unwrap();
    let on_server = imap
        .messages()
        .iter()
        .map(|m| m.thread_id)
        .collect::<std::collections::BTreeSet<_>>()
        .len() as u64;
    assert!(cached < on_server, "{cached} cached of {on_server}");
    imap.clear_log();
    let remote = app
        .service()
        .search_remote(
            id,
            "subject:\"Quarterly plan\"",
            &PageRequest::top(20),
            None,
        )
        .unwrap()
        .0;
    assert!(imap.count("UID SEARCH") >= 1 || imap.count("SEARCH") >= 1);
    assert!(
        imap.log().iter().any(|line| line.contains("X-GM-RAW")),
        "Gmail search syntax goes to the server as typed"
    );
    assert!(!remote.threads.is_empty());
    assert!(
        remote
            .threads
            .iter()
            .all(|t| t.subject.contains("Quarterly plan")),
    );
    // What the server found is now cached and opens offline.
    let key = remote.threads[0].key.clone();
    assert!(app.store().get_thread(&key).unwrap().is_some());
}

#[test]
fn changes_made_offline_are_queued_and_replayed_once() {
    let imap = MockServer::gmail();
    let ids: Vec<u64> = (0..3)
        .map(|n| imap.deliver(&mail("Grace", &format!("Offline {n}"), "Body.").at(500 + n)))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let id;
    {
        let app = open(&imap, dir.path(), |_| {});
        let account = connect(&app, &imap);
        id = account.id;
        app.sync(id);
        let key = |n: usize| find(&app, id, &format!("Offline {n}")).unwrap();

        // The server stops answering; the user keeps working.
        imap.fail_next("", 10_000, MockAction::Drop);
        imap.drop_connections();
        app.service()
            .apply(&MailAction::Archive {
                threads: vec![key(0)],
            })
            .unwrap();
        app.service()
            .apply(&MailAction::SetStarred {
                threads: vec![key(1)],
                starred: true,
            })
            .unwrap();
        app.service()
            .apply(&MailAction::Trash {
                threads: vec![key(2)],
            })
            .unwrap();
        let mut draft = app.service().new_draft(id).unwrap();
        draft.to = vec![Address::new("Kenji", "kenji@studio.example")];
        draft.subject = "Written offline".into();
        draft.body = "Sent when the network is back.".into();
        app.service().save_draft(&draft).unwrap();
        app.service().send_draft(&draft).unwrap();

        // The cache shows the result at once; the server knows nothing.
        assert_eq!(subjects(&app, id, "INBOX"), ["Offline 1"]);
        assert!(app.service().flush_outbox_blocking(id).is_err() || app.outbox_len(id) >= 4);
        assert!(app.outbox_len(id) >= 4, "everything waits in the outbox");
        assert!(on_server(&imap, ids[0]).has_label(INBOX));
        assert!(imap.sent().is_empty());
        // Quit while offline.
    }

    // Next launch, network back: the queue drains in order, once.
    imap.clear_faults();
    let app = open(&imap, dir.path(), |_| {});
    assert!(app.outbox_len(id) >= 4, "the queue survived the restart");
    app.backend.start().unwrap();
    assert!(
        wait_until(WAIT, || app.outbox_len(id) == 0),
        "left in the outbox: {:?}",
        app.store().list_mutations(AccountScope::One(id)).unwrap()
    );
    assert!(!on_server(&imap, ids[0]).has_label(INBOX));
    assert!(on_server(&imap, ids[1]).has_flag("\\Flagged"));
    assert_eq!(imap.in_mailbox(TRASH_BOX).len(), 1);
    assert_eq!(imap.sent().len(), 1, "the message left exactly once");
    app.service().sync_now(Some(id));
    assert!(wait_until(WAIT, || subjects(&app, id, "SENT") == ["Written offline"]));
    assert_eq!(subjects(&app, id, "INBOX"), ["Offline 1"]);
    assert_eq!(app.service().sync_status(id).failed_mutations, 0);
}

#[test]
fn an_imap_account_and_a_gmail_api_account_share_a_label() {
    let imap = MockServer::gmail();
    let gmail = Stack::mock(0);
    let dir = tempfile::tempdir().unwrap();
    let app = Stack::open_trusting(&gmail, imap.trust(), dir.path(), |_| {});
    let api = app.sign_in(HOME);
    let pass = connect(&app, &imap);
    assert_eq!(api.connection.kind(), ConnectionKind::GmailApi);
    assert_eq!(pass.connection.kind(), ConnectionKind::ImapSmtp);

    // The same label name exists on both servers.
    let api_travel = gmail.create_label(HOME, "Travel");
    gmail.deliver(
        HOME,
        IncomingMail::new(
            stack::sender(),
            "Flight to Lisbon",
            "Boarding pass attached",
        )
        .labels(&["INBOX", "UNREAD", &api_travel]),
    );
    gmail.deliver(
        HOME,
        IncomingMail::new(stack::sender(), "Standup notes", "Nothing to report."),
    );
    imap.put_labelled(
        &mail("Airline", "Hotel in Porto", "Your reservation."),
        &[INBOX, "Travel"],
        &[],
    );
    let plain = imap.deliver(&mail("Kenji", "Train tickets", "Attached."));
    app.sync(api.id);
    app.sync(pass.id);

    // Isolation: each account sees only its own mail.
    assert_eq!(
        subjects(&app, api.id, "INBOX"),
        ["Flight to Lisbon", "Standup notes"]
    );
    assert_eq!(
        subjects(&app, pass.id, "INBOX"),
        ["Hotel in Porto", "Train tickets"]
    );

    // One shared label over both, suggested from the equal names.
    let suggestions = app.service().shared_label_suggestions().unwrap();
    let travel = suggestions
        .iter()
        .find(|s| s.name == "Travel")
        .expect("Travel is suggested");
    assert_eq!(travel.members.len(), 2, "{travel:?}");
    let shared = app
        .service()
        .accept_shared_label_suggestion(travel)
        .unwrap();
    let both = app.list(AccountScope::All, MailboxView::SharedLabel(shared.id));
    let mut names: Vec<_> = both.iter().map(|t| t.subject.clone()).collect();
    names.sort();
    assert_eq!(names, ["Flight to Lisbon", "Hotel in Porto"]);

    // Applying the shared label to mail of either account reaches its own
    // server in that server's terms.
    let api_thread = find(&app, api.id, "Standup notes").unwrap();
    let imap_thread = find(&app, pass.id, "Train tickets").unwrap();
    app.service()
        .apply(&MailAction::ModifySharedLabels {
            threads: vec![api_thread, imap_thread],
            add: vec![shared.id],
            remove: vec![],
        })
        .unwrap();
    app.flush(api.id);
    app.flush(pass.id);
    assert!(on_server(&imap, plain).has_label("Travel"));
    assert!(
        gmail
            .messages(HOME)
            .iter()
            .filter(|m| m.subject == "Standup notes")
            .all(|m| m.has_label(&api_travel))
    );
    assert_eq!(
        app.list(AccountScope::All, MailboxView::SharedLabel(shared.id))
            .len(),
        4
    );

    // Label colours are a Gmail API feature: on the IMAP account the colour
    // is kept locally and nothing fails.
    let capabilities = app.service().account_capabilities(pass.id).unwrap();
    assert!(!capabilities.remote_label_colors);
    assert!(
        app.service()
            .account_capabilities(api.id)
            .unwrap()
            .remote_label_colors
    );
}

/// A reply drafted elsewhere (or saved here and filed back by the server)
/// sits in the conversation as a `\Draft` message: "Edit draft" adopts it
/// under the IMAP message id, and saving replaces that copy on the server
/// instead of failing for want of the Gmail API.
#[test]
fn an_imap_draft_in_a_conversation_opens_for_editing() {
    let imap = MockServer::gmail();
    let incoming = mail("Grace", "Offsite agenda", "Here is the plan.\nThoughts?");
    imap.deliver(&incoming);
    let reply = MockMail::new(
        ("Me", HOME),
        "grace@example.org",
        "Re: Offsite agenda",
        "Count me in.",
    )
    .reply_to(&incoming);
    imap.put(DRAFTS_BOX, &reply, &["\\Draft", "\\Seen"]);
    let dir = tempfile::tempdir().unwrap();
    let app = open(&imap, dir.path(), |_| {});
    let account = connect(&app, &imap);
    let id = account.id;
    app.sync(id);
    app.backend.start().unwrap();

    let thread = find(&app, id, "Offsite agenda").expect("the conversation");
    let draft = app
        .backend
        .adopt_server_draft(&thread)
        .expect("no Gmail API needed")
        .expect("the conversation has a draft");
    assert!(!draft.id.is_local(), "adopted under the server copy's id");
    assert_eq!(draft.subject, "Re: Offsite agenda");
    assert_eq!(draft.body, "Count me in.");
    assert_eq!(draft.to[0].email, "grace@example.org");
    // Opening it again continues the same draft.
    let again = app.backend.adopt_server_draft(&thread).unwrap().unwrap();
    assert_eq!(again.id, draft.id);
    assert_eq!(
        app.store()
            .list_drafts(AccountScope::One(id))
            .unwrap()
            .len(),
        1
    );

    // Editing replaces the server copy: still one draft there.
    let mut edited = again;
    edited.body = "Count me in, I'll bring snacks.".into();
    app.service().save_draft(&edited).unwrap();
    assert!(wait_until(WAIT, || {
        let drafts = imap.in_mailbox(DRAFTS_BOX);
        drafts.len() == 1
            && imap
                .raw(drafts[0].id)
                .is_some_and(|raw| String::from_utf8_lossy(&raw).contains("bring snacks"))
    }));

    // A conversation without a draft has nothing to adopt.
    let other = mail("Kenji", "Lunch", "Noodles?");
    imap.deliver(&other);
    app.sync(id);
    let lunch = find(&app, id, "Lunch").expect("synced");
    assert!(app.backend.adopt_server_draft(&lunch).unwrap().is_none());
}
