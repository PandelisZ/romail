//! End-to-end: the round-3 features on the app's real service stack (SQLite
//! store, Gmail service with its sync engine and outbox, platform pipeline,
//! MCP runtime) against the in-process mock Gmail server.
//!
//! snooze (incl. waking after a restart) → scheduled send (fires once after
//! a restart, can be cancelled) → mute → one-click unsubscribe → block
//! sender → filters → vacation responder → rich text as
//! multipart/alternative → backfill alongside new mail → a refused change
//! shown in the outbox and retried → a rebound shortcut that survives a
//! restart → the clipboard watchdog around a one-time code → an MCP client
//! through the stdio bridge binary.

mod stack;

mod hang_guard;
use rumomail_core::config::{AppConfig, Paths};
use rumomail_core::event::ServiceEvent;
use rumomail_core::filters::{FilterAction, FilterCriteria, FilterSpec, VacationSettings};
use rumomail_core::labels::ReservedLabel;
use rumomail_core::model::{BodyBlock, TextSpan};
use rumomail_core::mutation::{MailAction, Mutation, MutationState};
use rumomail_core::platform::PlatformEvent;
use rumomail_core::query::{AccountScope, MailboxView};
use rumomail_core::richtext::RichText;
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::syncpolicy::{BackfillPhase, BackfillPolicy};
use rumomail_core::unsubscribe::UnsubscribeOutcome;
use rumomail_core::{AccountId, Address, CancelToken, LabelId, MessageId, Timestamp};
use rumomail_gmail::mock::IncomingMail;
use serde_json::{Value, json};
use stack::{HOME, Stack, WAIT, sender, wait_for, wait_until};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

/// One signed-in, synced account with running workers.
fn live(
    threads: usize,
    tweak: impl FnOnce(&mut AppConfig),
) -> (Stack, AccountId, tempfile::TempDir) {
    let mock = Stack::mock(threads);
    let dir = tempfile::tempdir().unwrap();
    let app = Stack::open(&mock, dir.path(), tweak);
    let account = app.sign_in(HOME);
    app.sync(account.id);
    app.backend.start().unwrap();
    (app, account.id, dir)
}

fn inbox(app: &Stack, id: AccountId) -> Vec<String> {
    app.label_ids(id, "INBOX")
}

fn server_labels(app: &Stack, thread: &str) -> Vec<String> {
    app.mock
        .thread(HOME, thread)
        .into_iter()
        .flat_map(|m| m.labels)
        .collect()
}

fn sent(app: &Stack, subject: &str) -> usize {
    app.mock
        .messages(HOME)
        .into_iter()
        .filter(|m| m.has_label("SENT") && m.subject == subject)
        .count()
}

// ---------------------------------------------------------------------------
// Snooze, mute
// ---------------------------------------------------------------------------

#[test]
fn a_snoozed_conversation_leaves_everywhere_and_wakes_after_a_restart() {
    let mock = Stack::mock(8);
    let dir = tempfile::tempdir().unwrap();
    let (id, thread, other);
    {
        let app = Stack::open(&mock, dir.path(), |_| {});
        let account = app.sign_in(HOME);
        id = account.id;
        app.sync(id);
        let threads = inbox(&app, id);
        thread = threads[2].clone();
        other = threads[3].clone();
        let tomorrow = Timestamp::now().plus(Duration::from_secs(86_400));
        let receipt = app
            .service()
            .apply(&MailAction::Snooze {
                threads: vec![app.key(id, &thread), app.key(id, &other)],
                wake_at: tomorrow,
            })
            .unwrap();
        assert_eq!(receipt.affected, 2);
        assert!(!inbox(&app, id).contains(&thread));
        // The Snoozed view lists them, with their time.
        let snoozed = app.list(
            AccountScope::One(id),
            MailboxView::Reserved(ReservedLabel::Snoozed),
        );
        assert_eq!(snoozed.len(), 2);
        assert!(
            snoozed
                .iter()
                .all(|t| t.local.snoozed_until == Some(tomorrow))
        );
        // On the server: a hidden label, out of the Inbox, for every client.
        app.flush(id);
        let label = mock
            .label_named(HOME, "Romail/Snoozed")
            .expect("created on first use");
        let labels = server_labels(&app, &thread);
        assert!(labels.contains(&label.id) && !labels.contains(&"INBOX".to_owned()));

        // Bringing one back by hand restores it at its normal position.
        app.service()
            .apply(&MailAction::Unsnooze {
                threads: vec![app.key(id, &other)],
            })
            .unwrap();
        app.flush(id);
        assert!(inbox(&app, id).contains(&other));
        assert!(server_labels(&app, &other).contains(&"INBOX".to_owned()));

        // The app is closed past the wake time (the time is moved back
        // rather than waiting a day).
        app.store()
            .apply_local_mutation(
                id,
                &Mutation::SnoozeThreads {
                    thread_ids: vec![rumomail_core::ThreadId::new(thread.clone())],
                    label_id: LabelId::new(label.id.clone()),
                    wake_at: Timestamp::now().minus(Duration::from_secs(30)),
                },
                Timestamp::now(),
            )
            .unwrap();
    }

    let app = Stack::open(&mock, dir.path(), |_| {});
    let events = app.events();
    assert_eq!(
        app.store()
            .list_snoozes(AccountScope::One(id))
            .unwrap()
            .len(),
        1,
        "the wake time survived the restart"
    );
    app.backend.start().unwrap();
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, |event| {
        matches!(event, ServiceEvent::SnoozeEnded { thread_ids, .. }
            if thread_ids.iter().any(|t| t.as_str() == thread))
        .then_some(())
    })
    .expect("SnoozeEnded");
    assert_eq!(inbox(&app, id)[0], thread, "back at the top");
    assert!(wait_until(WAIT, || {
        let labels = server_labels(&app, &thread);
        labels.contains(&"INBOX".to_owned()) && app.outbox_len(id) == 0
    }));
    assert!(
        app.store()
            .list_snoozes(AccountScope::One(id))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_muted_conversation_stays_out_of_the_inbox_when_replies_arrive() {
    let (app, id, _dir) = live(6, |_| {});
    let threads = inbox(&app, id);
    let (muted, ordinary) = (threads[1].clone(), threads[2].clone());
    let receipt = app
        .service()
        .apply(&MailAction::SetMuted {
            threads: vec![app.key(id, &muted)],
            muted: true,
        })
        .unwrap();
    assert_eq!(receipt.affected, 1);
    assert!(!inbox(&app, id).contains(&muted));
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    let label = app
        .mock
        .label_named(HOME, "Romail/Muted")
        .expect("the reserved label");
    assert!(server_labels(&app, &muted).contains(&label.id));

    // Gmail files the reply in the Inbox; RumoMail archives it quietly and
    // raises no new-mail event for it.
    let events = app.events();
    let (quiet, _) = app.mock.deliver(
        HOME,
        IncomingMail::new(sender(), "Re: muted", "Still talking").in_thread(&muted),
    );
    let (loud, _) = app.mock.deliver(
        HOME,
        IncomingMail::new(sender(), "Re: other", "Hello").in_thread(&ordinary),
    );
    app.service().sync_now(Some(id));
    let mut seen = Vec::new();
    let announced = wait_for(&events, &mut seen, |event| match event {
        ServiceEvent::NewMail { message_ids, .. } => Some(message_ids.clone()),
        _ => None,
    })
    .expect("NewMail for the ordinary thread");
    assert!(announced.contains(&MessageId::new(loud)));
    assert!(!announced.contains(&MessageId::new(quiet)));
    assert!(wait_until(WAIT, || {
        app.outbox_len(id) == 0 && !server_labels(&app, &muted).contains(&"INBOX".to_owned())
    }));
    assert!(!inbox(&app, id).contains(&muted));
    assert!(inbox(&app, id).contains(&ordinary));

    // Unmuting takes the label off; the next reply shows up again.
    app.service()
        .apply(&MailAction::SetMuted {
            threads: vec![app.key(id, &muted)],
            muted: false,
        })
        .unwrap();
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    assert!(!server_labels(&app, &muted).contains(&label.id));
    app.mock.deliver(
        HOME,
        IncomingMail::new(sender(), "Re: muted", "Back").in_thread(&muted),
    );
    app.service().sync_now(Some(id));
    assert!(wait_until(WAIT, || inbox(&app, id).contains(&muted)));
}

// ---------------------------------------------------------------------------
// Send later
// ---------------------------------------------------------------------------

#[test]
fn a_scheduled_message_is_sent_once_after_a_restart_and_can_be_cancelled() {
    let mock = Stack::mock(0);
    let dir = tempfile::tempdir().unwrap();
    let id;
    {
        let app = Stack::open(&mock, dir.path(), |_| {});
        id = app.sign_in(HOME).id;
        app.sync(id);
        app.backend.start().unwrap();
        let compose = |subject: &str| {
            let mut draft = app.service().new_draft(id).unwrap();
            draft.to = vec![Address::bare("priya.raman@northwind.example")];
            draft.subject = subject.into();
            draft.body = "As scheduled.".into();
            draft
        };
        let in_an_hour = Timestamp::now().plus(Duration::from_secs(3600));
        // Too soon is refused before anything is queued.
        assert!(
            app.service()
                .schedule_send(
                    &compose("Too soon"),
                    Timestamp::now().plus(Duration::from_secs(5))
                )
                .is_err()
        );
        let keep = app
            .service()
            .schedule_send(&compose("Monday update"), in_an_hour)
            .unwrap();
        let cancel = app
            .service()
            .schedule_send(&compose("Changed my mind"), in_an_hour)
            .unwrap();
        let scheduled = app.service().list_scheduled(AccountScope::One(id)).unwrap();
        assert_eq!(scheduled.len(), 2);
        assert!(scheduled.iter().all(|s| s.send_at == in_an_hour));

        // Cancel one: the draft stays, nothing is sent.
        assert!(
            app.service()
                .cancel_scheduled_send(id, &cancel.draft_id)
                .unwrap()
        );
        assert_eq!(
            app.service()
                .list_scheduled(AccountScope::One(id))
                .unwrap()
                .len(),
            1
        );
        assert!(
            app.store()
                .list_drafts(AccountScope::One(id))
                .unwrap()
                .iter()
                .any(|d| d.subject == "Changed my mind")
        );

        // Move the other close to now (the service refuses times this near;
        // the outbox entry is rewritten directly), then quit before it is
        // due.
        assert!(
            app.service()
                .cancel_scheduled_send(id, &keep.draft_id)
                .unwrap()
        );
        let draft_id = app
            .store()
            .list_drafts(AccountScope::One(id))
            .unwrap()
            .into_iter()
            .find(|d| d.subject == "Monday update")
            .unwrap()
            .id;
        let send_at = Timestamp::now().plus(Duration::from_millis(1200));
        app.store()
            .apply_local_mutation(id, &Mutation::SendScheduled { draft_id, send_at }, send_at)
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(sent(&app, "Monday update"), 0, "not before its time");
    }

    // Closed while it came due.
    std::thread::sleep(Duration::from_millis(1300));
    let app = Stack::open(&mock, dir.path(), |_| {});
    assert_eq!(sent(&app, "Monday update"), 0);
    assert_eq!(
        app.service()
            .list_scheduled(AccountScope::One(id))
            .unwrap()
            .len(),
        1,
        "the schedule survived the restart"
    );
    app.backend.start().unwrap();
    assert!(wait_until(WAIT, || sent(&app, "Monday update") == 1));
    assert!(wait_until(WAIT, || app
        .service()
        .list_scheduled(AccountScope::One(id))
        .unwrap()
        .is_empty()));
    // Further cycles do not send it again, and the cancelled one never left.
    app.service().sync_now(Some(id));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(sent(&app, "Monday update"), 1);
    assert_eq!(sent(&app, "Changed my mind"), 0);
}

// ---------------------------------------------------------------------------
// Unsubscribe, block, filters, vacation
// ---------------------------------------------------------------------------

#[test]
fn one_click_unsubscribe_reaches_the_list_only_when_asked() {
    let (app, id, _dir) = live(0, |_| {});
    let base = app.mock.base_url().to_owned();
    let (message, thread) = app.mock.deliver(
        HOME,
        IncomingMail::new(
            Address::new("Weekly Digest", "digest@lists.example"),
            "Digest 41",
            "This week: nothing happened.",
        )
        .list_unsubscribe("<https://lists.example/u/abc?list=7>, <mailto:leave@lists.example>")
        .one_click(),
    );
    app.service().sync_now(Some(id));
    let key = app.key(id, &thread);
    assert!(wait_until(WAIT, || app
        .store()
        .get_thread(&key)
        .unwrap()
        .is_some()));
    let message = MessageId::new(message);

    // Syncing, notifying and opening the conversation contact nobody.
    let detail = app.service().load_thread(&key).unwrap();
    let info = detail.messages[0]
        .message
        .unsubscribe
        .clone()
        .expect("the header was parsed at sync");
    assert!(info.one_click);
    assert_eq!(
        info.url.as_deref(),
        Some("https://lists.example/u/abc?list=7")
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        app.mock.unsubscribe_requests().is_empty(),
        "nothing is sent until the user confirms"
    );

    // A real header cannot name an http target, and the mock has no TLS:
    // the cached message is pointed at the mock's endpoint instead.
    let mut stored = app.store().get_message(id, &message).unwrap().unwrap();
    stored.unsubscribe = Some(rumomail_core::unsubscribe::UnsubscribeInfo {
        url: Some(format!("{base}/unsubscribe/abc?list=7")),
        mailto: None,
        one_click: true,
    });
    app.store()
        .apply_remote_batch(
            id,
            &rumomail_core::store::RemoteBatch {
                messages: vec![rumomail_core::backend::RemoteMessage {
                    message: stored,
                    body: None,
                    attachments_known: false,
                }],
                ..Default::default()
            },
        )
        .unwrap();
    // The app never admits plain http (it does not set the seam).
    app.service().allow_loopback_unsubscribe(false);
    assert!(
        app.service()
            .unsubscribe(&key, &message, &CancelToken::new())
            .is_err()
    );
    assert!(app.mock.unsubscribe_requests().is_empty());
    app.service().allow_loopback_unsubscribe(true);

    // The user confirmed (the reader's dialog, tests/reader.rs): one POST,
    // with no cookie, no credentials and nothing naming the client.
    let outcome = app
        .service()
        .unsubscribe(&key, &message, &CancelToken::new())
        .unwrap();
    assert_eq!(outcome, UnsubscribeOutcome::Requested);
    let requests = app.mock.unsubscribe_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/unsubscribe/abc");
    assert_eq!(requests[0].body, "List-Unsubscribe=One-Click");
    assert!(!requests[0].had_cookie && !requests[0].had_authorization);
    assert!(
        !requests[0]
            .user_agent
            .to_ascii_lowercase()
            .contains("rumomail")
    );
    assert_eq!(app.outbox_len(id), 0, "no mail was queued besides");
}

#[test]
fn blocking_a_sender_creates_a_gmail_filter_and_filters_are_managed() {
    let (app, id, _dir) = live(4, |_| {});
    let capabilities = app.service().account_capabilities(id).unwrap();
    assert!(capabilities.server_filters && capabilities.vacation_responder);

    // ---- block: a local rule at once, a Gmail filter through the outbox ----
    let outcome = app
        .service()
        .block_sender(id, "Loud Marketing <Promo@Shouty.example>")
        .unwrap();
    assert!(outcome.server_filter);
    assert!(
        app.store()
            .is_sender_blocked(id, "promo@shouty.example")
            .unwrap()
    );
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    let filters = app.mock.filters(HOME);
    assert_eq!(filters.len(), 1);
    assert_eq!(filters[0].1["criteria"]["from"], "promo@shouty.example");
    // New mail from that address goes to the Trash, not the Inbox.
    let (_, blocked_thread) = app.mock.deliver(
        HOME,
        IncomingMail::new(
            Address::new("Loud Marketing", "promo@shouty.example"),
            "LAST CHANCE",
            "Buy now.",
        ),
    );
    app.service().sync_now(Some(id));
    assert!(wait_until(WAIT, || app
        .label_ids(id, "TRASH")
        .contains(&blocked_thread)));
    assert!(!inbox(&app, id).contains(&blocked_thread));

    // ---- filters: create, listed at once, on the server once ----
    let filed = app.mock.create_label(HOME, "Filed");
    let spec = FilterSpec {
        criteria: FilterCriteria {
            from: Some("newsletter@lists.example".into()),
            ..FilterCriteria::default()
        },
        action: FilterAction {
            add_label_ids: vec![LabelId::new(filed.clone())],
            remove_label_ids: vec![LabelId::new("INBOX")],
            forward: None,
        },
    };
    assert!(
        app.service()
            .create_filter(id, &FilterSpec::default())
            .is_err()
    );
    app.mock.fail_next("/settings/filters$", 503, 2);
    let created = app.service().create_filter(id, &spec).unwrap();
    assert!(created.id.is_local());
    assert_eq!(app.store().list_filters(id).unwrap().len(), 2);
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    assert_eq!(app.mock.filters(HOME).len(), 2, "created exactly once");
    let stored = app
        .store()
        .list_filters(id)
        .unwrap()
        .into_iter()
        .find(|f| f.spec == spec)
        .expect("listed");
    assert!(!stored.id.is_local(), "it carries Gmail's id now");

    // A filter made in Gmail's own settings appears after a refresh.
    app.mock.create_filter(
        HOME,
        json!({"criteria": {"subject": "invoice"}, "action": {"addLabelIds": [filed]}}),
    );
    app.service().refresh_mail_settings(id).unwrap();
    assert_eq!(app.store().list_filters(id).unwrap().len(), 3);

    // ---- delete ----
    app.service().delete_filter(id, &stored.id).unwrap();
    assert_eq!(app.store().list_filters(id).unwrap().len(), 2);
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    assert_eq!(app.mock.filters(HOME).len(), 2);
    assert!(
        app.mock
            .filters(HOME)
            .iter()
            .all(|(filter_id, _)| filter_id != stored.id.as_str())
    );

    // ---- unblock removes the rule and its filter ----
    assert!(
        app.service()
            .unblock_sender(id, "promo@shouty.example")
            .unwrap()
    );
    assert!(
        !app.store()
            .is_sender_blocked(id, "promo@shouty.example")
            .unwrap()
    );
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0
        && app.mock.filters(HOME).len() == 1));
}

/// A18 on the real stack (SQLite cache, outbox, mock Gmail): blocking a
/// contact moves their Inbox conversations to Trash and blocks the
/// address; undo brings both back, on the server too; unblocking later
/// removes the rule and its filter.
#[test]
fn blocking_a_contact_trashes_their_inbox_and_undo_restores_it() {
    let (app, id, _dir) = live(4, |_| {});
    let loud = || Address::new("Loud Marketing", "promo@shouty.example");
    let mut theirs = Vec::new();
    for subject in ["BUY NOW", "LAST CHANCE"] {
        let (_, thread) = app
            .mock
            .deliver(HOME, IncomingMail::new(loud(), subject, "!!!"));
        theirs.push(thread);
    }
    app.service().sync_now(Some(id));
    assert!(wait_until(WAIT, || theirs
        .iter()
        .all(|t| inbox(&app, id).contains(t))));
    let before = inbox(&app, id).len();

    let block = app
        .service()
        .block_contact("Promo@Shouty.example", &[id])
        .unwrap();
    assert_eq!(block.blocked, [id]);
    assert_eq!(block.trashed_count(), 2);
    assert!(
        app.store()
            .is_sender_blocked(id, "promo@shouty.example")
            .unwrap()
    );
    let now = inbox(&app, id);
    assert!(theirs.iter().all(|t| !now.contains(t)));
    assert_eq!(now.len(), before - 2, "nobody else's mail moved");
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    assert!(server_labels(&app, &theirs[0]).contains(&"TRASH".to_owned()));
    assert_eq!(app.mock.filters(HOME).len(), 1);

    app.service().undo_block_contact(&block).unwrap();
    assert!(
        !app.store()
            .is_sender_blocked(id, "promo@shouty.example")
            .unwrap()
    );
    let now = inbox(&app, id);
    assert!(theirs.iter().all(|t| now.contains(t)));
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0
        && app.mock.filters(HOME).is_empty()));
    assert!(!server_labels(&app, &theirs[0]).contains(&"TRASH".to_owned()));

    app.service()
        .block_contact("promo@shouty.example", &[id])
        .unwrap();
    assert_eq!(
        app.service()
            .unblock_contact("promo@shouty.example", &[id])
            .unwrap(),
        1
    );
    assert!(
        !app.store()
            .is_sender_blocked(id, "promo@shouty.example")
            .unwrap()
    );
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0
        && app.mock.filters(HOME).is_empty()));
}

#[test]
fn the_vacation_responder_is_updated_through_the_outbox() {
    let (app, id, _dir) = live(0, |_| {});
    assert!(wait_until(WAIT, || app
        .store()
        .vacation(id)
        .unwrap()
        .is_some()));
    assert!(!app.store().vacation(id).unwrap().unwrap().enabled);
    let invalid = VacationSettings {
        enabled: true,
        ..VacationSettings::default()
    };
    assert!(app.service().set_vacation(id, &invalid).is_err());

    let start = Timestamp::from_secs(1_800_000_000);
    let away = VacationSettings {
        enabled: true,
        subject: "Away until Monday".into(),
        body: "I am out of the office.\nBack on Monday.".into(),
        contacts_only: true,
        start: Some(start),
        end: Some(start.plus(Duration::from_secs(7 * 86_400))),
        ..VacationSettings::default()
    };
    app.mock.fail_next("/settings/vacation$", 500, 1);
    app.service().set_vacation(id, &away).unwrap();
    assert_eq!(
        app.store().vacation(id).unwrap().unwrap().subject,
        away.subject,
        "shown at once"
    );
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    let server = app.mock.vacation(HOME);
    assert_eq!(server["enableAutoReply"], true);
    assert_eq!(server["responseSubject"], "Away until Monday");
    assert_eq!(server["restrictToContacts"], true);

    // Switching it off again.
    let back = VacationSettings {
        enabled: false,
        ..away
    };
    app.service().set_vacation(id, &back).unwrap();
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0
        && app.mock.vacation(HOME)["enableAutoReply"] == false));
}

// ---------------------------------------------------------------------------
// Rich text
// ---------------------------------------------------------------------------

#[test]
fn a_formatted_message_leaves_as_multipart_alternative_with_clean_html() {
    let (app, id, _dir) = live(0, |_| {});
    let rich = RichText {
        blocks: vec![
            BodyBlock::Paragraph {
                spans: vec![
                    TextSpan::plain("Hello "),
                    TextSpan {
                        bold: true,
                        ..TextSpan::plain("Priya")
                    },
                    TextSpan::plain(", see "),
                    TextSpan {
                        link: Some("https://example.com/report?a=1&b=2".into()),
                        ..TextSpan::plain("the report")
                    },
                    TextSpan::plain(" and "),
                    TextSpan {
                        link: Some("javascript:alert(document.cookie)".into()),
                        italic: true,
                        ..TextSpan::plain("this")
                    },
                    TextSpan::plain(". <script>alert(1)</script> <img src=x onerror=alert(2)>"),
                ],
            },
            BodyBlock::ListItem {
                depth: 1,
                ordinal: None,
                spans: vec![TextSpan::plain("First point")],
            },
        ],
    };
    let mut draft = app.service().new_draft(id).unwrap();
    draft.to = vec![Address::bare("priya.raman@northwind.example")];
    draft.subject = "Formatted".into();
    draft.body = rich.to_plain();
    draft.rich = Some(rich);
    app.service().send_draft(&draft).unwrap();
    assert!(wait_until(WAIT, || sent(&app, "Formatted") == 1));
    let message = app
        .mock
        .messages(HOME)
        .into_iter()
        .find(|m| m.has_label("SENT") && m.subject == "Formatted")
        .unwrap();
    // Both alternatives, saying the same thing.
    let plain = message.plain.expect("a text/plain part");
    let html = message.html.expect("a text/html part");
    assert!(plain.contains("Hello Priya, see the report") && plain.contains("First point"));
    assert!(
        html.contains("<b>Priya</b>") || html.contains("<strong>Priya</strong>"),
        "{html}"
    );
    assert!(html.contains("href=\"https://example.com/report?a=1&amp;b=2\""));
    // Nothing executable or remote: text is escaped, the bad link is gone.
    let lower = html.to_ascii_lowercase();
    assert!(!lower.contains("<script") && !lower.contains("javascript:"));
    assert!(!lower.contains("<img") && !lower.contains("<style") && !lower.contains("<iframe"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));

    // Back through the cache and the reader's sanitiser.
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    app.service().sync_now(Some(id));
    assert!(wait_until(WAIT, || app
        .label_ids(id, "SENT")
        .contains(&message.thread_id)));
    let detail = app
        .service()
        .load_thread(&app.key(id, &message.thread_id))
        .unwrap();
    let body = detail.messages[0].body.clone().expect("the body is cached");
    assert!(body.plain.is_some() && body.html.is_some());
    let rendered = format!("{:?}", app.service().render_body(&body));
    assert!(rendered.contains("Priya") && !rendered.contains("javascript:"));
}

// ---------------------------------------------------------------------------
// Backfill, outbox
// ---------------------------------------------------------------------------

#[test]
fn older_mail_arrives_in_the_background_resumes_and_coexists_with_new_mail() {
    let mock = Stack::mock(150);
    let total = mock.thread_count(HOME) as u64;
    let dir = tempfile::tempdir().unwrap();
    let small = |config: &mut AppConfig| {
        config.sync.page_size = 20;
        config.sync.initial_sync_threads = 20;
        config.sync.backfill_pages_per_cycle = 1;
        config.sync.backfill_pause_ms = 120;
    };
    let cached = |app: &Stack| app.backend.store.stats().unwrap().threads;
    let id;
    let after_first_run;
    {
        let app = Stack::open(&mock, dir.path(), small);
        id = app.sign_in(HOME).id;
        app.service()
            .set_backfill_policy(id, BackfillPolicy::Everything)
            .unwrap();
        app.backend.start().unwrap();
        // The newest mail first: usable long before everything is there.
        assert!(wait_until(WAIT, || app
            .store()
            .sync_state(id)
            .unwrap()
            .initial_sync_done));
        assert!(cached(&app) < total, "the first sync is the newest part");
        assert!(wait_until(WAIT, || {
            let status = app.service().sync_status(id);
            status.backfill.phase == BackfillPhase::Running && status.backfill.threads_synced >= 40
        }));

        // New mail is not held up by the download of old mail.
        let events = app.events();
        let (message, _) = app.mock.deliver(
            HOME,
            IncomingMail::new(sender(), "Arrived during the backfill", "Hi"),
        );
        app.service().sync_now(Some(id));
        let mut seen = Vec::new();
        let announced = wait_for(&events, &mut seen, |event| match event {
            ServiceEvent::NewMail { message_ids, .. } => Some(message_ids.clone()),
            _ => None,
        })
        .expect("NewMail while backfilling");
        assert_eq!(announced, vec![MessageId::new(message)]);
        assert!(
            app.service().sync_status(id).backfill.phase != BackfillPhase::Complete,
            "the old mail is still coming"
        );

        // Pause: nothing more is fetched.
        app.service().set_backfill_paused(id, true).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        let paused_at = cached(&app);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(cached(&app), paused_at, "paused");
        assert_eq!(
            app.service().sync_status(id).backfill.phase,
            BackfillPhase::Paused
        );
        app.service().set_backfill_paused(id, false).unwrap();
        after_first_run = paused_at;
        assert!(after_first_run < total + 1);
        // Quit in the middle.
    }

    // The next launch carries on where it stopped; it does not start over.
    let app = Stack::open(&mock, dir.path(), small);
    assert!(cached(&app) >= after_first_run, "the cache was kept");
    mock.clear_requests();
    app.backend.start().unwrap();
    assert!(
        wait_until(Duration::from_secs(60), || {
            app.service().sync_status(id).backfill.phase == BackfillPhase::Complete
        }),
        "{:?}",
        app.service().sync_status(id)
    );
    assert_eq!(cached(&app), total + 1, "everything, once");
    let refetched = mock.request_count("/threads?") + mock.request_count("/threads/");
    assert!(
        (refetched as u64) < total + 1,
        "resumed, not restarted: {refetched} thread requests for {} remaining",
        total + 1 - after_first_run
    );
}

#[test]
fn a_refused_change_is_listed_in_the_outbox_and_retry_succeeds() {
    let (app, id, _dir) = live(6, |_| {});
    let thread = inbox(&app, id)[0].clone();
    let events = app.events();

    // Gmail refuses the archive (a 400): not an outage, a refusal.
    app.mock.fail_next("/modify", 400, 1);
    app.service()
        .apply(&MailAction::Archive {
            threads: vec![app.key(id, &thread)],
        })
        .unwrap();
    let mut seen = Vec::new();
    let failed = wait_for(&events, &mut seen, |event| match event {
        ServiceEvent::MutationFailed { mutation_id, .. } => Some(*mutation_id),
        _ => None,
    })
    .expect("the refusal is reported");

    // Visible: the entry is in the outbox listing as failed, with its
    // reason and attempt count; the status counts it; the thread is back.
    let entries = app.store().list_mutations(AccountScope::One(id)).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, failed);
    assert_eq!(entries[0].state, MutationState::Failed);
    assert!(entries[0].shows_in_outbox());
    assert!(
        entries[0]
            .last_error
            .as_deref()
            .is_some_and(|e| !e.is_empty())
    );
    assert!(entries[0].attempts >= 1);
    // `MutationFailed` is published before the worker recounts the status.
    assert!(wait_until(WAIT, || app
        .service()
        .sync_status(id)
        .failed_mutations
        == 1));
    assert!(wait_until(WAIT, || inbox(&app, id).contains(&thread)));

    // Retry: applied again at once, accepted by the server this time.
    assert!(app.service().retry_mutation(failed).unwrap());
    assert!(!inbox(&app, id).contains(&thread));
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    assert!(!server_labels(&app, &thread).contains(&"INBOX".to_owned()));
    // The status is recounted by the sync worker after the outbox entry is
    // gone (`refresh_pending_count`), so it can trail the store briefly.
    assert!(wait_until(WAIT, || app
        .service()
        .sync_status(id)
        .failed_mutations
        == 0));
    assert!(!app.service().retry_mutation(failed).unwrap());

    // Discarding instead of retrying drops the entry and keeps the server's
    // state.
    let other = inbox(&app, id)[0].clone();
    app.mock.fail_next("/modify", 400, 1);
    app.service()
        .apply(&MailAction::Archive {
            threads: vec![app.key(id, &other)],
        })
        .unwrap();
    let again = wait_for(&events, &mut seen, |event| match event {
        ServiceEvent::MutationFailed { mutation_id, .. } => Some(*mutation_id),
        _ => None,
    })
    .expect("the second refusal");
    assert!(app.service().cancel_mutation(again).unwrap());
    assert_eq!(app.outbox_len(id), 0);
    assert!(wait_until(WAIT, || inbox(&app, id).contains(&other)));
    assert!(server_labels(&app, &other).contains(&"INBOX".to_owned()));
}

// ---------------------------------------------------------------------------
// The clipboard watchdog around a one-time code (C1)
// ---------------------------------------------------------------------------

#[test]
fn a_copied_code_is_watched_until_cleared_and_gone_when_the_app_stops() {
    const CODE: &str = "902114";
    let (app, id, _dir) = live(0, |config| {
        config.otp.auto_clear_secs = 120;
    });
    let platform = app.fakes.events.subscribe();
    app.mock.deliver(
        HOME,
        IncomingMail::new(
            Address::new("GitHub", "noreply@github.com"),
            "[GitHub] Please verify your device",
            &format!("Verification code: {CODE}\n\nThe GitHub Team\n"),
        ),
    );
    app.service().sync_now(Some(id));
    let mut seen = Vec::new();
    wait_for(&platform, &mut seen, |event| {
        matches!(event, PlatformEvent::CodeCopied { .. }).then_some(())
    })
    .expect("CodeCopied");
    assert_eq!(app.fakes.clipboard.text().as_deref(), Some(CODE));

    // The detached watchdog is armed for this copy, with the clear time.
    assert!(wait_until(WAIT, || app
        .fakes
        .clipboard
        .watchdog()
        .is_some()));
    let (_, clear_at) = app.fakes.clipboard.watchdog().unwrap();
    let remaining = clear_at.since(Timestamp::now());
    assert!(
        remaining > Duration::from_secs(100) && remaining <= Duration::from_secs(120),
        "{remaining:?}"
    );
    assert_eq!(app.fakes.clipboard.arm_count(), 1);

    // Copying it again (cmd-shift-v, or the popup) watches the new copy.
    app.backend.pipeline.copy_last_code().unwrap();
    assert_eq!(app.fakes.clipboard.arm_count(), 2);

    // The app ends (quit, or SIGTERM via `Terminating`): the code is gone
    // from the clipboard and nothing is left watching.
    app.backend.pipeline.stop();
    assert_eq!(app.fakes.clipboard.text(), None);
    assert!(app.fakes.clipboard.watchdog().is_none());

    // And if the app had simply died, the watchdog would have cleared it:
    // a fresh copy, then death.
    let (app, id, _dir) = live(0, |config| {
        config.otp.auto_clear_secs = 120;
    });
    let platform = app.fakes.events.subscribe();
    app.mock.deliver(
        HOME,
        IncomingMail::new(
            Address::new("GitHub", "noreply@github.com"),
            "[GitHub] Please verify your device",
            &format!("Verification code: {CODE}\n\nThe GitHub Team\n"),
        ),
    );
    app.service().sync_now(Some(id));
    let mut seen = Vec::new();
    wait_for(&platform, &mut seen, |event| {
        matches!(event, PlatformEvent::CodeCopied { .. }).then_some(())
    })
    .expect("CodeCopied");
    assert!(wait_until(WAIT, || app
        .fakes
        .clipboard
        .watchdog()
        .is_some()));
    assert!(
        app.fakes.clipboard.simulate_app_death(),
        "the helper cleared it"
    );
    assert_eq!(app.fakes.clipboard.text(), None);

    // With auto-clear off the user wants the code to stay: nothing watches.
    let (app, id, _dir) = live(0, |config| {
        config.otp.auto_clear_secs = 0;
    });
    let platform = app.fakes.events.subscribe();
    app.mock.deliver(
        HOME,
        IncomingMail::new(
            Address::new("GitHub", "noreply@github.com"),
            "[GitHub] Please verify your device",
            &format!("Verification code: {CODE}\n\nThe GitHub Team\n"),
        ),
    );
    app.service().sync_now(Some(id));
    let mut seen = Vec::new();
    wait_for(&platform, &mut seen, |event| {
        matches!(event, PlatformEvent::CodeCopied { .. }).then_some(())
    })
    .expect("CodeCopied");
    std::thread::sleep(Duration::from_millis(100));
    assert!(app.fakes.clipboard.watchdog().is_none());
    assert_eq!(app.fakes.clipboard.arm_count(), 0);
}

// ---------------------------------------------------------------------------
// A rebound shortcut survives a restart
// ---------------------------------------------------------------------------

#[gpui::test]
fn a_rebound_shortcut_is_saved_to_config_and_works_after_a_restart(cx: &mut gpui::TestAppContext) {
    use rumomail_app::app::{LaunchOptions, init};
    use rumomail_app::demo::DemoProvider;
    use rumomail_app::keymap;
    use rumomail_app::state::{AppState, Services};
    use rumomail_app::ui::shell::Shell;
    use rumomail_app::ui::thread_list::views::{AuxKind, MailViews};

    // ---- first run: the user rebinds "Go to Outbox" and it is saved ----
    let dir = tempfile::tempdir().unwrap();
    let mut config = AppConfig {
        paths: Paths::at(dir.path()),
        ..AppConfig::default()
    };
    config
        .keymap
        .set(gpui::Action::name(&keymap::GoToOutbox), vec!["g b".into()]);
    config.save().unwrap();
    let text = std::fs::read_to_string(Paths::at(dir.path()).config_file()).unwrap();
    assert!(text.contains("[keymap") && text.contains("g b"), "{text}");

    // ---- next launch: read from disk, in effect before the first key ----
    let loaded = AppConfig::load_from(Paths::at(dir.path()), |_| None).unwrap();
    assert_eq!(
        loaded.keymap.get(gpui::Action::name(&keymap::GoToOutbox)),
        Some(&["g b".to_owned()][..])
    );
    let provider = DemoProvider::with_size(8);
    cx.update(|cx| {
        let mut services = Services::from_demo(&provider, rumomail_app::demo::DemoAi::new());
        services.config.keymap = loaded.keymap.clone();
        AppState::install(services, cx);
        init(&LaunchOptions::default(), cx);
    });
    hang_guard::arm();
    let (_shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    let aux =
        |cx: &mut gpui::VisualTestContext| cx.update(|_, cx| MailViews::global(cx).read(cx).kind());
    cx.simulate_keystrokes("g o");
    cx.run_until_parked();
    assert_eq!(aux(cx), None, "the old key no longer runs it");
    cx.simulate_keystrokes("g b");
    cx.run_until_parked();
    assert_eq!(aux(cx), Some(AuxKind::Outbox));
    assert_eq!(keymap::hint::<keymap::GoToOutbox>(), "g b");
    cx.update(|_, cx| keymap::apply_overrides(&Default::default(), cx));
}

// ---------------------------------------------------------------------------
// An MCP client over stdio, through the bridge binary, to the running app
// ---------------------------------------------------------------------------

/// The `rumomail-mcp` bridge the app ships next to its executable. Built on
/// demand when this test runs before the binary exists.
fn bridge_binary() -> std::path::PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let path = target.join(profile).join("rumomail-mcp");
    if !path.exists() {
        let mut build = Command::new(env!("CARGO"));
        build.args(["build", "-p", "rumomail-mcp", "--bin", "rumomail-mcp"]);
        if profile == "release" {
            build.arg("--release");
        }
        let status = build.status().expect("cargo runs");
        assert!(status.success(), "building the bridge failed");
    }
    path
}

struct Bridge {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl Bridge {
    fn start(url: &str, token: &str) -> Bridge {
        let mut child = Command::new(bridge_binary())
            .env_clear()
            .env("RUMOMAIL_MCP_URL", url)
            .env("RUMOMAIL_MCP_TOKEN", token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the bridge starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Bridge {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Send a request and read lines until its response arrives.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).expect("bridge output");
            assert!(read > 0, "the bridge closed its output");
            let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if message["id"] == json!(id) {
                return message;
            }
        }
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The JSON data block of a tool result.
fn tool_data(response: &Value) -> Value {
    let blocks = response["result"]["content"]
        .as_array()
        .unwrap_or_else(|| panic!("no content in {response}"));
    let text = blocks.last().unwrap()["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap_or_else(|_| json!({ "text": text }))
}

#[test]
fn an_agent_on_stdio_reaches_the_running_app_through_the_bridge() {
    let mock = Stack::mock(0);
    let dir = tempfile::tempdir().unwrap();
    let app = Stack::open(&mock, dir.path(), |config| {
        config.mcp.enabled = true;
        config.mcp.port = 0;
        config.mcp.confirmation_wait_secs = 20;
    });
    let account = app.sign_in(HOME);
    let id = account.id;
    let (_, thread) = mock.deliver(
        HOME,
        IncomingMail::new(
            sender(),
            "Offsite agenda",
            "Here is the plan. Your code is 482913.",
        ),
    );
    app.sync(id);
    app.backend.start().unwrap();
    assert!(wait_until(WAIT, || app.backend.mcp.port().is_some()));
    let token = app.backend.mcp.token().unwrap();
    let url = app.backend.mcp.url();

    // The snippet the app shows for stdio clients names this very binary.
    let snippets = app.backend.mcp.snippets(&token);
    assert!(
        snippets
            .iter()
            .any(|(_, text)| text.contains("rumomail-mcp")),
        "a stdio snippet is offered"
    );

    let mut bridge = Bridge::start(&url, &token);
    let hello = bridge.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "e2e-stdio", "version": "1.0"}
        }),
    );
    assert_eq!(hello["result"]["serverInfo"]["name"], "rumomail", "{hello}");
    bridge.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));

    // Every tool of the catalogue is offered, the round-3 ones included.
    let listed = bridge.request("tools/list", json!({}));
    let names: Vec<String> = listed["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names.len(), rumomail_mcp::tools::catalog::all().count());
    for tool in [
        "list_threads",
        "snooze",
        "list_outbox",
        "schedule_send",
        "unsubscribe",
    ] {
        assert!(names.iter().any(|name| name == tool), "{tool} in {names:?}");
    }

    // Read: the real store behind the real service. One-time codes are cut
    // out of what an agent sees.
    let accounts = tool_data(&bridge.call("list_accounts", json!({})));
    assert_eq!(accounts["accounts"][0]["email"], HOME);
    assert_eq!(accounts["accounts"][0]["connection"], "gmail_api");
    let read = bridge.call("get_thread", json!({"account": HOME, "thread_id": thread}));
    let text = read.to_string();
    assert!(text.contains("Offsite agenda"));
    assert!(!text.contains("482913"), "the code is hidden from agents");
    assert!(!text.contains(&token));

    // Write: snooze through the bridge is the same queued change the UI
    // makes, and reaches the server.
    let tomorrow = Timestamp::now().plus(Duration::from_secs(86_400));
    let snoozed = bridge.call(
        "snooze",
        json!({
            "account": HOME,
            "thread_ids": [thread],
            "until": chrono::DateTime::from_timestamp(tomorrow.as_secs(), 0)
                .unwrap()
                .to_rfc3339(),
        }),
    );
    assert!(snoozed["result"]["isError"] != true, "{snoozed}");
    assert!(!inbox(&app, id).contains(&thread));
    assert_eq!(
        app.store()
            .list_snoozes(AccountScope::One(id))
            .unwrap()
            .len(),
        1
    );
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0
        && !server_labels(&app, &thread).contains(&"INBOX".to_owned())));
    let outbox = tool_data(&bridge.call("list_outbox", json!({})));
    assert!(
        outbox.to_string().contains("[]")
            || outbox["entries"].as_array().is_some_and(Vec::is_empty)
    );

    // Guarded: sending asks in the app. Declined here, so nothing leaves.
    let broker = app.backend.mcp.broker();
    let asked = broker.subscribe();
    let decline = std::thread::spawn(move || {
        loop {
            match asked.recv_blocking() {
                Ok(rumomail_core::mcp::McpEvent::ConfirmationRequested { request }) => {
                    return broker.resolve(
                        &request.id,
                        rumomail_core::mcp::ConfirmationDecision::Denied,
                        Timestamp::now(),
                    );
                }
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    });
    let refused = bridge.call(
        "send_message",
        json!({
            "account": HOME,
            "to": ["priya.raman@northwind.example"],
            "subject": "From an agent",
            "body": "Hello."
        }),
    );
    assert!(decline.join().unwrap(), "the app was asked to confirm");
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert_eq!(sent(&app, "From an agent"), 0);

    // The audit trail names the client that came through the bridge.
    let audit = app.store().list_mcp_audit(None, 50).unwrap();
    assert!(audit.iter().any(|entry| entry.tool == "snooze"));
    assert!(audit.iter().any(|entry| {
        entry
            .client
            .as_deref()
            .is_some_and(|c| c.contains("e2e-stdio"))
    }));
}
