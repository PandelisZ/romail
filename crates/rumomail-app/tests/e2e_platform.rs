//! End-to-end: new mail to the Mac. The mock server delivers mail, the real
//! sync engine picks it up, and the platform pipeline handles one-time
//! codes, notifications, the notch popup, the Dock badge and the widget
//! snapshot. Clipboard, notch, notification centre and widget writer are
//! recording fakes; everything before them is production code.

mod stack;

use rumomail_app::ui::ai_panel::context::{CodeGuard, ai_thread};
use rumomail_core::event::ServiceEvent;
use rumomail_core::mutation::MailAction;
use rumomail_core::notify::{NotificationAction, NotificationResponse, NotifyRule};
use rumomail_core::otp::OtpPostAction;
use rumomail_core::platform::{NotchContent, PlatformEvent};
use rumomail_core::service::MailService;
use rumomail_core::{AccountId, Address, Timestamp};
use rumomail_gmail::mock::IncomingMail;
use rumomail_platform::fake::NotifierCall;
use stack::{HOME, Stack, WAIT, WORK, drain, sender, wait_for, wait_until};
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const CODE: &str = "584213";

// ---- log capture: everything any crate logs in this test binary ------------

#[derive(Clone)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;
    fn make_writer(&'a self) -> LogBuffer {
        self.clone()
    }
}

/// Capture every log line at TRACE level from every thread.
fn logs() -> &'static LogBuffer {
    static LOGS: OnceLock<LogBuffer> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buffer = LogBuffer(Arc::new(Mutex::new(Vec::new())));
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(buffer.clone())
            .with_ansi(false)
            // No timestamps: their microseconds could spell the code's six
            // digits by chance and fail the leak check for nothing.
            .without_time()
            .init();
        buffer
    })
}

fn log_text() -> String {
    String::from_utf8_lossy(&logs().0.lock().unwrap()).into_owned()
}

// ---- fixtures ---------------------------------------------------------------

fn code_mail() -> IncomingMail {
    IncomingMail::new(
        Address::new("GitHub", "noreply@github.com"),
        "[GitHub] Please verify your device",
        &format!(
            "Hey alex!\n\nA sign in attempt requires further verification because we did not \
             recognize your device. To complete the sign in, enter the verification code on \
             the unrecognized device.\n\nVerification code: {CODE}\n\nIf you did not attempt \
             to sign in to your account, your password may be compromised.\n\nThanks,\nThe \
             GitHub Team\n"
        ),
    )
    .html(&format!(
        "<html><body><p>Hey alex!</p><p>Enter the verification code on the unrecognized \
         device.</p><p>Verification code: <b>{CODE}</b></p></body></html>"
    ))
}

/// A stack with one signed-in, fully synced account and running workers.
fn live(
    tweak: impl FnOnce(&mut rumomail_core::config::AppConfig),
) -> (Stack, AccountId, tempfile::TempDir) {
    logs();
    let mock = Stack::mock(0);
    let dir = tempfile::tempdir().unwrap();
    let app = Stack::open(&mock, dir.path(), tweak);
    let account = app.sign_in(HOME);
    app.sync(account.id);
    app.backend.start().unwrap();
    (app, account.id, dir)
}

fn platform_events(app: &Stack) -> async_channel::Receiver<PlatformEvent> {
    app.fakes.events.subscribe()
}

/// Deliver and wait until the sync engine announced it.
fn deliver_live(
    app: &Stack,
    account: AccountId,
    email: &str,
    mail: IncomingMail,
) -> (String, String) {
    let events = app.events();
    let ids = app.mock.deliver(email, mail);
    app.service().sync_now(Some(account));
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, |event| {
        matches!(event, ServiceEvent::NewMail { .. }).then_some(())
    })
    .expect("NewMail");
    ids
}

// ---- tests --------------------------------------------------------------------

#[test]
fn a_two_factor_mail_is_detected_copied_and_announced() {
    let (app, id, _dir) = live(|config| {
        config.otp.auto_clear_secs = 1;
    });
    let platform = platform_events(&app);
    let (message, thread) = deliver_live(&app, id, HOME, code_mail());

    // ---- the events, in order ----
    let mut seen = Vec::new();
    wait_for(&platform, &mut seen, |event| {
        matches!(event, PlatformEvent::CodeNotificationPosted { .. }).then_some(())
    })
    .expect("CodeNotificationPosted");
    let position = |pick: fn(&PlatformEvent) -> bool| seen.iter().position(pick);
    let detected = position(|e| matches!(e, PlatformEvent::CodeDetected { .. })).expect("detected");
    let copied = position(|e| matches!(e, PlatformEvent::CodeCopied { .. })).expect("copied");
    let shown = position(|e| matches!(e, PlatformEvent::NotchShown { .. })).expect("notch");
    let posted =
        position(|e| matches!(e, PlatformEvent::CodeNotificationPosted { .. })).expect("posted");
    assert!(
        detected < copied && copied < shown && shown < posted,
        "{seen:?}"
    );
    match &seen[detected] {
        PlatformEvent::CodeDetected {
            account_id,
            thread_id,
            message_id,
            service,
            confidence,
        } => {
            assert_eq!(*account_id, id);
            assert_eq!(thread_id.as_str(), thread);
            assert_eq!(message_id.as_str(), message);
            assert_eq!(service.as_deref(), Some("GitHub"));
            assert!(*confidence >= 75);
        }
        _ => unreachable!(),
    }

    // ---- the clipboard holds the code, concealed ----
    assert_eq!(app.fakes.clipboard.text().as_deref(), Some(CODE));
    assert!(app.fakes.clipboard.is_concealed());
    assert_eq!(app.fakes.clipboard.write_count(), 1);

    // ---- the notch shows service and code, marked as copied ----
    let notch = app.fakes.notch.shown();
    assert_eq!(notch.len(), 1);
    match &notch[0].content {
        NotchContent::OneTimeCode { code, copied } => {
            assert_eq!(code.code, CODE);
            assert_eq!(code.service.as_deref(), Some("GitHub"));
            assert!(*copied);
        }
        other => panic!("unexpected notch content {other:?}"),
    }
    assert_eq!(notch[0].thread, app.key(id, &thread));
    assert_eq!(notch[0].account_label, "alex.morgan");

    // ---- one OS notification, without the code; no new-mail notification ----
    let codes = app.fakes.notifier.codes();
    assert_eq!(codes.len(), 1);
    assert_eq!(codes[0].service, "GitHub");
    assert_eq!(
        codes[0].code, None,
        "the code is not shown unless asked for"
    );
    assert!(codes[0].copied);
    assert!(app.fakes.notifier.mail().is_empty());

    // ---- the widget never sees the code ----
    assert!(wait_until(WAIT, || app.fakes.widget.last().is_some_and(
        |s| { s.accounts.iter().any(|a| !a.threads.is_empty()) }
    )));
    let json = app.fakes.widget.last_json().unwrap();
    assert!(!json.contains(CODE), "{json}");
    let snapshot = app.fakes.widget.last().unwrap();
    let row = &snapshot.accounts[0].threads[0];
    assert_eq!(row.thread_id.as_str(), thread);
    assert_eq!(row.snippet, "", "the snippet of a code mail is blank");
    assert_eq!(snapshot.total_unread, 1);

    // ---- the assistant never sees the code ----
    let detail = app.service().load_thread(&app.key(id, &thread)).unwrap();
    let guard = CodeGuard::new(
        app.backend.pipeline.scanner(),
        Some(rumomail_platform::otp::redact),
    );
    let for_ai = ai_thread(app.service(), &detail, Some(&guard));
    let prompt_material = format!("{for_ai:?}");
    assert!(!prompt_material.contains(CODE), "{prompt_material}");
    assert!(prompt_material.contains("unrecognized device"));

    // ---- "copy the last code" works after the clipboard moved on ----
    app.fakes.clipboard.user_copies("something else");
    assert_eq!(
        app.backend.pipeline.copy_last_code().unwrap().as_deref(),
        Some("GitHub")
    );
    assert_eq!(app.fakes.clipboard.text().as_deref(), Some(CODE));

    // ---- auto-clear: the clipboard is emptied because it still holds it ----
    let cleared = wait_for(&platform, &mut seen, |event| match event {
        PlatformEvent::ClipboardAutoClear { cleared: true } => Some(()),
        _ => None,
    });
    assert!(cleared.is_some(), "auto-clear fired");
    assert_eq!(app.fakes.clipboard.text(), None);

    // ---- nothing was logged, by any crate, at any level ----
    let logged = log_text();
    let leaks: Vec<&str> = logged.lines().filter(|line| line.contains(CODE)).collect();
    assert!(
        leaks.is_empty(),
        "the code leaked into the logs: {leaks:#?}"
    );
    assert!(
        !format!("{seen:?}").contains(CODE),
        "events carry no code text"
    );
    // The audit trail has nothing either (no agent was involved).
    assert!(app.store().list_mcp_audit(None, 100).unwrap().is_empty());
}

#[test]
fn auto_clear_leaves_the_clipboard_alone_once_the_user_copied_something_else() {
    let (app, id, _dir) = live(|config| config.otp.auto_clear_secs = 1);
    let platform = platform_events(&app);
    deliver_live(&app, id, HOME, code_mail());
    let mut seen = Vec::new();
    wait_for(&platform, &mut seen, |event| {
        matches!(event, PlatformEvent::CodeCopied { .. }).then_some(())
    })
    .expect("copied");
    app.fakes.clipboard.user_copies("my own text");
    let outcome = wait_for(&platform, &mut seen, |event| match event {
        PlatformEvent::ClipboardAutoClear { cleared } => Some(*cleared),
        _ => None,
    });
    assert_eq!(outcome, Some(false));
    assert_eq!(app.fakes.clipboard.text().as_deref(), Some("my own text"));
}

#[test]
fn a_code_mail_already_there_during_the_first_sync_triggers_nothing() {
    logs();
    let mock = Stack::mock(0);
    let dir = tempfile::tempdir().unwrap();
    // The mail is in the mailbox *before* the account is added: backfill.
    mock.deliver(HOME, code_mail());
    let app = Stack::open(&mock, dir.path(), |_| {});
    let platform = platform_events(&app);
    let service_events = app.events();
    let account = app.sign_in(HOME);
    app.backend.start().unwrap();
    assert!(wait_until(WAIT, || app
        .store()
        .sync_state(account.id)
        .unwrap()
        .initial_sync_done));
    // A couple of incremental passes later, still nothing.
    app.service().sync_now(Some(account.id));
    let requests = mock.request_count("/history");
    assert!(wait_until(WAIT, || mock.request_count("/history") > requests));
    std::thread::sleep(Duration::from_millis(300));

    assert_eq!(
        app.label_ids(account.id, "INBOX").len(),
        1,
        "the mail is cached"
    );
    assert!(
        !drain(&service_events)
            .iter()
            .any(|e| matches!(e, ServiceEvent::NewMail { .. }))
    );
    assert_eq!(app.fakes.clipboard.text(), None);
    assert_eq!(app.fakes.clipboard.write_count(), 0);
    assert!(app.fakes.notch.shown().is_empty());
    assert!(app.fakes.notifier.codes().is_empty());
    assert!(app.fakes.notifier.mail().is_empty());
    assert!(!drain(&platform).iter().any(|e| matches!(
        e,
        PlatformEvent::CodeDetected { .. } | PlatformEvent::CodeCopied { .. }
    )));
    // It still counts as unread mail, and the widget still hides the code.
    assert!(wait_until(WAIT, || app.fakes.notifier.badge() == 1));
    assert!(wait_until(WAIT, || app.fakes.widget.last().is_some()));
    assert!(!app.fakes.widget.last_json().unwrap().contains(CODE));
}

#[test]
fn old_or_ordinary_mail_is_not_treated_as_a_code() {
    let (app, id, _dir) = live(|_| {});
    // A code mail dated an hour ago that only now shows up (a delayed
    // delivery): too old to act on, an ordinary notification instead.
    let stale = code_mail().at(Timestamp::now().minus(Duration::from_secs(3600)));
    deliver_live(&app, id, HOME, stale);
    assert!(wait_until(WAIT, || app.fakes.notifier.mail().len() == 1));
    assert_eq!(app.fakes.clipboard.write_count(), 0);
    assert!(app.fakes.notch.shown().is_empty());

    // Numbers that are not codes: an order, a price, a year, a phone number.
    deliver_live(
        &app,
        id,
        HOME,
        IncomingMail::new(
            Address::new("Parcelway", "tracking@parcelway.example"),
            "Your order 4821973 has shipped",
            "Order 4821973 placed in 2026 for EUR 129.00 is on its way. Tracking number \
             1Z999AA10123456784. Questions? Call 020 7946 0123.",
        ),
    );
    assert!(wait_until(WAIT, || app.fakes.notifier.mail().len() == 2));
    assert_eq!(app.fakes.clipboard.write_count(), 0);
    assert!(app.fakes.notch.shown().is_empty());
    assert!(app.fakes.notifier.codes().is_empty());
}

#[test]
fn code_settings_are_honoured() {
    // Auto-copy off, code in the notification, archive afterwards.
    let (app, id, _dir) = live(|config| {
        config.otp.auto_copy = false;
        config.otp.show_code_in_notification = true;
        config.otp.post_action = OtpPostAction::Archive;
    });
    let (_, thread) = deliver_live(&app, id, HOME, code_mail());
    assert!(wait_until(WAIT, || app.fakes.notifier.codes().len() == 1));
    assert_eq!(app.fakes.clipboard.write_count(), 0, "auto-copy is off");
    match &app.fakes.notch.shown()[0].content {
        NotchContent::OneTimeCode { copied, .. } => assert!(!copied),
        other => panic!("{other:?}"),
    }
    assert!(app.fakes.notifier.codes()[0].code.is_some());
    // The post-action went through the outbox to the server.
    assert!(wait_until(WAIT, || !app.mock.thread(HOME, &thread)[0]
        .has_label("INBOX")));
    assert!(!app.label_ids(id, "INBOX").contains(&thread));

    // Changing settings at runtime takes effect for the next mail: codes off.
    let mut config = app.backend.config();
    config.otp.enabled = false;
    config.notch.enabled = false;
    app.backend.reconfigure(&config);
    deliver_live(&app, id, HOME, code_mail());
    assert!(wait_until(WAIT, || app.fakes.notifier.mail().len() == 1));
    assert_eq!(
        app.fakes.notifier.codes().len(),
        1,
        "no second code notification"
    );
    assert_eq!(app.fakes.notch.shown().len(), 1, "no second popup");
    assert_eq!(app.fakes.clipboard.write_count(), 0);
}

#[test]
fn notifications_follow_rules_quiet_hours_and_batching() {
    let (app, home, _dir) = live(|config| {
        config.notifications.max_per_sync = 3;
        config.notifications.notch_for_new_mail = true;
    });
    let work = app.sign_in(WORK);
    assert!(wait_until(WAIT, || app
        .store()
        .sync_state(work.id)
        .unwrap()
        .initial_sync_done));
    let mut tagged = app.store().get_account(home).unwrap().unwrap();
    tagged.alias = Some("Personal".into());
    app.service().update_account(&tagged).unwrap();

    // ---- an ordinary mail: sender, subject, snippet, alias; notch popup ----
    let (message, thread) = deliver_live(
        &app,
        home,
        HOME,
        IncomingMail::new(sender(), "Lunch on Friday?", "Are you free at noon?"),
    );
    assert!(wait_until(WAIT, || app.fakes.notifier.mail().len() == 1));
    let posted = &app.fakes.notifier.mail()[0];
    assert_eq!(posted.sender, "Priya Raman");
    assert_eq!(posted.subject, "Lunch on Friday?");
    assert!(posted.snippet.contains("free at noon"));
    assert_eq!(posted.account_label, "Personal");
    assert_eq!(posted.message_id.as_str(), message);
    assert_eq!(posted.group_identifier(), format!("{home}/{thread}"));
    let notch = app.fakes.notch.shown();
    assert!(
        matches!(&notch[0].content, NotchContent::NewMail { sender, .. } if sender == "Priya Raman")
    );
    assert!(wait_until(WAIT, || app.fakes.notifier.badge() == 1));

    // ---- reading it elsewhere withdraws the notification, clears the badge ----
    app.mock.modify_thread(HOME, &thread, &[], &["UNREAD"]);
    app.service().sync_now(Some(home));
    assert!(wait_until(WAIT, || app
        .fakes
        .notifier
        .calls()
        .contains(&NotifierCall::Withdraw(app.key(home, &thread)))));
    assert!(wait_until(WAIT, || app.fakes.notifier.badge() == 0));

    // ---- the Archive button on a notification goes through the outbox ----
    let (_, second) = deliver_live(
        &app,
        home,
        HOME,
        IncomingMail::new(sender(), "Invoice", "Attached."),
    );
    assert!(wait_until(WAIT, || app.fakes.notifier.mail().len() == 2));
    app.fakes
        .events
        .publish(PlatformEvent::NotificationActivated {
            response: NotificationResponse {
                action: NotificationAction::Archive,
                thread: app.key(home, &second),
                message_id: None,
            },
        });
    assert!(wait_until(WAIT, || !app.mock.thread(HOME, &second)[0]
        .has_label("INBOX")));

    // ---- a per-account rule: the work account notifies about nothing ----
    let mut silent = app.store().get_account(work.id).unwrap().unwrap();
    silent.notify = NotifyRule::None;
    app.service().update_account(&silent).unwrap();
    deliver_live(
        &app,
        work.id,
        WORK,
        IncomingMail::new(sender(), "Status", "All green."),
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        app.fakes.notifier.mail().len(),
        2,
        "no notification for work"
    );

    // ---- mail that skips the inbox is not announced under "inbox only" ----
    deliver_live(
        &app,
        home,
        HOME,
        IncomingMail::new(sender(), "Filed away", "Skipped the inbox.").labels(&["UNREAD"]),
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(app.fakes.notifier.mail().len(), 2);

    // ---- more than max_per_sync at once collapses into one summary ----
    let events = app.events();
    for n in 0..5 {
        app.mock.deliver(
            HOME,
            IncomingMail::new(
                Address::new(format!("Sender {n}"), format!("s{n}@example.org")),
                &format!("Burst {n}"),
                "x",
            ),
        );
    }
    app.service().sync_now(Some(home));
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, |event| match event {
        ServiceEvent::NewMail { message_ids, .. } if message_ids.len() == 5 => Some(()),
        _ => None,
    })
    .expect("one batch of five");
    assert!(wait_until(WAIT, || app.fakes.notifier.mail().len() == 3));
    let summary = &app.fakes.notifier.mail()[2];
    assert_eq!(summary.sender, "5 new messages");
    assert!(
        summary.subject.starts_with("From Sender"),
        "{}",
        summary.subject
    );

    // ---- quiet hours (all day): nothing is posted, but codes still pop up ----
    let mut config = app.backend.config();
    config.notifications.quiet_hours.enabled = true;
    config.notifications.quiet_hours.start_minute = 0;
    config.notifications.quiet_hours.end_minute = 0;
    app.backend.reconfigure(&config);
    deliver_live(
        &app,
        home,
        HOME,
        IncomingMail::new(sender(), "Late night", "zzz"),
    );
    deliver_live(&app, home, HOME, code_mail());
    assert!(wait_until(WAIT, || app.fakes.clipboard.text().as_deref() == Some(CODE)));
    assert!(
        wait_until(WAIT, || app
            .fakes
            .notch
            .shown()
            .iter()
            .any(|r| matches!(r.content, NotchContent::OneTimeCode { .. }))),
        "the popup ignores quiet hours"
    );
    // The pipeline is past its notification step once the code is kept for
    // "copy again"; only then does "nothing was posted" mean something.
    assert!(wait_until(WAIT, || app
        .backend
        .pipeline
        .copy_last_code()
        .is_ok_and(|code| code.is_some())));
    assert_eq!(
        app.fakes.notifier.mail().len(),
        3,
        "quiet hours hold mail back"
    );
    assert!(
        app.fakes.notifier.codes().is_empty(),
        "and the code notification"
    );

    // ---- an action applied by the user is reflected in the widget ----
    let unread_in_store = || -> u32 {
        app.store()
            .list_accounts()
            .unwrap()
            .iter()
            .map(|account| {
                app.store()
                    .get_label(account.id, &rumomail_core::LabelId::new("INBOX"))
                    .unwrap()
                    .map_or(0, |label| label.threads_unread)
            })
            .sum()
    };
    let before = unread_in_store();
    assert!(before >= 2);
    assert!(wait_until(WAIT, || app
        .fakes
        .widget
        .last()
        .is_some_and(|s| s.total_unread == before)));
    assert_eq!(app.fakes.notifier.badge(), before);
    let unread: Vec<_> = app
        .list(
            rumomail_core::query::AccountScope::One(home),
            rumomail_core::query::MailboxView::inbox(),
        )
        .into_iter()
        .filter(|t| t.unread)
        .map(|t| t.key)
        .collect();
    assert!(!unread.is_empty());
    app.service()
        .apply(&MailAction::SetRead {
            threads: unread,
            read: true,
        })
        .unwrap();
    let after = unread_in_store();
    assert!(after < before);
    assert!(wait_until(WAIT, || app
        .fakes
        .widget
        .last()
        .is_some_and(|s| s.total_unread == after)));
    assert!(wait_until(WAIT, || app.fakes.notifier.badge() == after));
    let snapshot = app.fakes.widget.last().unwrap();
    assert_eq!(snapshot.accounts.len(), 2);
    assert_eq!(snapshot.accounts[0].label, "Personal");
    assert!(snapshot.accounts[0].color.starts_with('#'));
    assert!(
        snapshot.accounts[0].threads[0]
            .url
            .starts_with("rumomail://thread/alex.morgan%40example.com/")
    );
    assert_eq!(snapshot.compose_url, "rumomail://compose");
    assert!(!app.fakes.widget.last_json().unwrap().contains(CODE));
}

/// A18: a VIP's mail is announced although the account's rule would stay
/// silent (here: notifications "None", and mail that skips the Inbox
/// under "Inbox only"), while everybody else's stays silent; the flag
/// survives a restart.
#[test]
fn a_vip_sender_is_announced_when_the_rules_would_suppress_the_mail() {
    let (app, home, dir) = live(|_| {});
    let vip = || Address::new("Ada Lovelace", "Ada@Engine.example");
    let mut silent = app.store().get_account(home).unwrap().unwrap();
    silent.notify = NotifyRule::None;
    app.service().update_account(&silent).unwrap();

    // Not a VIP yet: nothing.
    deliver_live(
        &app,
        home,
        HOME,
        IncomingMail::new(vip(), "Before", "Not yet a VIP."),
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(app.fakes.notifier.mail().is_empty());

    assert!(app.service().set_vip("ada@engine.example", true).unwrap());
    let (message, _) = deliver_live(
        &app,
        home,
        HOME,
        IncomingMail::new(vip(), "Analytical engine", "The notes are ready."),
    );
    assert!(wait_until(WAIT, || app.fakes.notifier.mail().len() == 1));
    let posted = &app.fakes.notifier.mail()[0];
    assert_eq!(posted.sender, "Ada Lovelace");
    assert_eq!(posted.message_id.as_str(), message);

    // Somebody else: still silent under "None".
    deliver_live(
        &app,
        home,
        HOME,
        IncomingMail::new(sender(), "Status", "All green."),
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(app.fakes.notifier.mail().len(), 1);

    // "Inbox only": a VIP's mail that skipped the Inbox is announced too.
    silent.notify = NotifyRule::InboxOnly;
    app.service().update_account(&silent).unwrap();
    deliver_live(
        &app,
        home,
        HOME,
        IncomingMail::new(vip(), "Filed away", "Skipped the inbox.").labels(&["UNREAD"]),
    );
    assert!(wait_until(WAIT, || app.fakes.notifier.mail().len() == 2));

    // The flag survives a restart of the app on the same directory.
    let mock = app.mock.clone();
    drop(app);
    let again = Stack::open(&mock, dir.path(), |_| {});
    assert!(again.store().is_vip("ADA@engine.example").unwrap());
    assert_eq!(again.store().list_vips().unwrap(), ["ada@engine.example"]);
}
