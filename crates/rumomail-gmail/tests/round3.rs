//! Round-3 features of `GmailService` end to end against the mock server:
//! filters, the vacation responder, the settings scope and
//! re-authorisation, snooze, mute, scheduled send, unsubscribe, blocked
//! senders and rich-text sending.

mod common;

use common::*;
use rumomail_core::backend::TokenStore;
use rumomail_core::config::AppConfig;
use rumomail_core::filters::{FilterAction, FilterCriteria, FilterSpec, VacationSettings};
use rumomail_core::labels::ReservedLabel;
use rumomail_core::mutation::{MailAction, Mutation};
use rumomail_core::query::{AccountScope, MailboxView};
use rumomail_core::richtext::RichText;
use rumomail_core::service::MailService;
use rumomail_core::store::{MailStore, RemoteBatch};
use rumomail_core::syncpolicy::{ActivityEvent, BackfillPhase, BackfillPolicy, PollingPolicy};
use rumomail_core::unsubscribe::{
    ONE_CLICK_BODY, ONE_CLICK_CONTENT_TYPE, UnsubscribeInfo, UnsubscribeMethod, UnsubscribeOutcome,
};
use rumomail_core::{
    Account, AccountId, Address, BodyBlock, CancelToken, Error, LabelId, MessageId, NewAccount,
    ServiceEvent, SyncPhase, TextSpan, ThreadKey, Timestamp,
};
use rumomail_gmail::mock::{IncomingMail, MemoryStore, MockGmail, SeedOptions};
use rumomail_gmail::oauth::SCOPE_GMAIL_SETTINGS;
use rumomail_gmail::unsubscribe::one_click_post;
use rumomail_gmail::{GmailService, MemoryTokenStore};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, PartialEq)]
enum Grant {
    /// Everything this build asks for.
    Full,
    /// What an older build obtained: no `gmail.settings.basic`.
    Legacy,
    /// Legacy on the server, but the stored token does not say which scopes
    /// it has (only the server's refusal reveals it).
    LegacyUnrecorded,
}

struct App {
    mock: MockGmail,
    store: Arc<MemoryStore>,
    service: GmailService,
    account: Account,
    rx: async_channel::Receiver<ServiceEvent>,
    _dir: tempfile::TempDir,
}

impl App {
    /// One mailbox with an account that is already signed in, synced.
    fn start(threads: usize, grant: Grant, tweak: impl FnOnce(&mut AppConfig)) -> App {
        let mock = MockGmail::start().unwrap();
        if threads == 0 {
            mock.add_account(EMAIL, NAME);
        } else {
            mock.seed_account(
                EMAIL,
                NAME,
                &SeedOptions {
                    seed: 7,
                    threads,
                    ..SeedOptions::default()
                },
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let mut config = app_config(&mock, dir.path());
        tweak(&mut config);
        let store = Arc::new(MemoryStore::new());
        let account = store
            .insert_account(&NewAccount::gmail_api(EMAIL, NAME))
            .unwrap();
        let tokens = Arc::new(MemoryTokenStore::new());
        let mut granted = match grant {
            Grant::Full => mock.issue_tokens(EMAIL),
            Grant::Legacy | Grant::LegacyUnrecorded => mock.issue_legacy_tokens(EMAIL),
        };
        if grant == Grant::LegacyUnrecorded {
            granted.scope = String::new();
        }
        tokens.save(EMAIL, &granted).unwrap();
        let service = GmailService::new(store.clone(), config, tokens);
        service.set_tuning(fast_tuning());
        service.set_draft_upload_delay(Duration::from_millis(40));
        let rx = service.subscribe();
        service.start().unwrap();
        let app = App {
            mock,
            store,
            service,
            account,
            rx,
            _dir: dir,
        };
        app.wait_synced();
        app
    }

    fn id(&self) -> AccountId {
        self.account.id
    }

    fn wait_synced(&self) {
        assert!(
            wait_until(Duration::from_secs(40), || {
                self.store.sync_state(self.id()).unwrap().initial_sync_done
                    && self.service.sync_status(self.id()).phase == SyncPhase::Idle
            }),
            "initial sync did not finish: {:?}",
            self.service.sync_status(self.id())
        );
    }

    fn key(&self, thread: &str) -> ThreadKey {
        ThreadKey::new(self.id(), thread)
    }

    fn inbox(&self) -> Vec<String> {
        thread_ids(self.store.as_ref(), self.id(), "INBOX")
    }

    fn outbox_empty(&self) -> bool {
        self.store
            .list_mutations(AccountScope::All)
            .unwrap()
            .is_empty()
    }

    fn server_labels(&self, thread: &str) -> Vec<String> {
        let mut labels: Vec<String> = self
            .mock
            .thread(EMAIL, thread)
            .into_iter()
            .flat_map(|m| m.labels)
            .collect();
        labels.sort();
        labels.dedup();
        labels
    }

    /// Deliver a message and wait until the cache has it.
    fn receive(&self, mail: IncomingMail) -> (MessageId, String) {
        let (message, thread) = self.mock.deliver(EMAIL, mail);
        let id = MessageId::new(message);
        self.service.sync_now(None);
        assert!(
            wait_until(WAIT, || self
                .store
                .get_message(self.id(), &id)
                .unwrap()
                .is_some()),
            "the delivered message did not arrive"
        );
        (id, thread)
    }

    fn events(&self) -> Vec<ServiceEvent> {
        drain(&self.rx)
    }

    fn summary(&self, thread: &str) -> rumomail_core::ThreadSummary {
        self.store
            .get_thread_summaries(&[self.key(thread)])
            .unwrap()
            .pop()
            .expect("the thread is cached")
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.service.shutdown();
        self.mock.shutdown();
    }
}

fn label_filter(from: &str, label: &LabelId) -> FilterSpec {
    FilterSpec {
        criteria: FilterCriteria {
            from: Some(from.to_owned()),
            ..FilterCriteria::default()
        },
        action: FilterAction {
            add_label_ids: vec![label.clone()],
            remove_label_ids: vec![LabelId::new("INBOX")],
            forward: None,
        },
    }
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

// ---------------------------------------------------------------------------
// Filters
// ---------------------------------------------------------------------------

#[test]
fn filters_list_create_delete() {
    let app = App::start(12, Grant::Full, |_| {});
    let id = app.id();
    let capabilities = app.service.account_capabilities(id).unwrap();
    assert!(capabilities.server_filters && capabilities.vacation_responder);
    assert!(!capabilities.needs_reauthorization);

    // A filter made in Gmail's own settings is listed after the first sync.
    let work = app.mock.create_label(EMAIL, "Filed by filter");
    let theirs = app.mock.create_filter(
        EMAIL,
        json!({"criteria": {"subject": "invoice"}, "action": {"addLabelIds": [work]}}),
    );
    app.service.refresh_mail_settings(id).unwrap();
    let listed = app.store.list_filters(id).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id.as_str(), theirs);
    assert_eq!(listed[0].spec.criteria.subject.as_deref(), Some("invoice"));
    assert_eq!(
        listed[0].spec.action.add_label_ids,
        vec![LabelId::new(work.clone())]
    );

    // Validation happens before anything is queued.
    let empty = FilterSpec::default();
    assert!(matches!(
        app.service.create_filter(id, &empty),
        Err(Error::Invalid(_))
    ));
    assert!(app.outbox_empty());

    // Create: listed at once under a local id, then created on the server
    // exactly once even though the first two attempts fail.
    app.events();
    app.mock.fail_next("/settings/filters$", 503, 2);
    let spec = label_filter("newsletter@lists.example", &LabelId::new(work.clone()));
    let created = app.service.create_filter(id, &spec).unwrap();
    assert!(created.id.is_local());
    assert_eq!(created.spec, spec);
    assert_eq!(app.store.list_filters(id).unwrap().len(), 2);
    assert!(wait_until(WAIT, || app.outbox_empty()));
    let on_server = app.mock.filters(EMAIL);
    assert_eq!(on_server.len(), 2, "created once: {on_server:?}");
    let (remote_id, body) = on_server
        .iter()
        .find(|(id, _)| *id != theirs)
        .cloned()
        .unwrap();
    assert_eq!(body["criteria"]["from"], "newsletter@lists.example");
    assert_eq!(body["action"]["addLabelIds"], json!([work]));
    assert_eq!(body["action"]["removeLabelIds"], json!(["INBOX"]));
    // The local id was replaced by Gmail's everywhere.
    let listed = app.store.list_filters(id).unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|f| !f.id.is_local()));
    assert!(
        listed
            .iter()
            .any(|f| f.id.as_str() == remote_id && f.spec == spec)
    );
    let events = app.events();
    assert!(events.iter().any(
        |e| matches!(e, ServiceEvent::MailSettingsChanged { account_id } if *account_id == id)
    ));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServiceEvent::OutboxChanged { account_id } if *account_id == id))
    );

    // The server applies it to new mail.
    let (_, filed) = app.receive(IncomingMail::new(
        Address::new("The List", "newsletter@lists.example"),
        "This week",
        "News.",
    ));
    assert!(!app.inbox().contains(&filed));
    assert!(
        app.summary(&filed)
            .label_ids
            .contains(&LabelId::new(work.clone()))
    );

    // Delete: gone locally at once, then on the server. Deleting again (or
    // something already gone) is fine.
    let remote = rumomail_core::ids::FilterId::new(remote_id.clone());
    app.service.delete_filter(id, &remote).unwrap();
    assert_eq!(app.store.list_filters(id).unwrap().len(), 1);
    assert!(wait_until(WAIT, || app.outbox_empty()));
    let left = app.mock.filters(EMAIL);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].0, theirs);
    app.service.delete_filter(id, &remote).unwrap();
    assert!(app.outbox_empty());

    // Deleted in Gmail meanwhile: our delete still completes.
    assert!(app.mock.delete_filter(EMAIL, &theirs));
    app.service
        .delete_filter(id, &rumomail_core::ids::FilterId::new(theirs))
        .unwrap();
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(app.store.list_filters(id).unwrap().is_empty());
    assert!(app.mock.filters(EMAIL).is_empty());
    assert!(
        app.store
            .list_mutations(AccountScope::All)
            .unwrap()
            .iter()
            .all(|m| !m.is_failed())
    );

    // A filter created while offline and deleted again never reaches Gmail.
    app.mock.fail_next("/settings/filters$", 503, 50);
    let short_lived = app.service.create_filter(id, &spec).unwrap();
    app.service.delete_filter(id, &short_lived.id).unwrap();
    app.mock.clear_faults();
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(app.mock.filters(EMAIL).is_empty());
    assert!(app.store.list_filters(id).unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Vacation responder
// ---------------------------------------------------------------------------

#[test]
fn vacation_responder_get_and_update() {
    let app = App::start(6, Grant::Full, |_| {});
    let id = app.id();
    // The server's settings are in the cache after the first sync.
    assert!(wait_until(WAIT, || app
        .store
        .vacation(id)
        .unwrap()
        .is_some()));
    assert!(!app.store.vacation(id).unwrap().unwrap().enabled);

    // Invalid settings are refused before anything is queued.
    let invalid = VacationSettings {
        enabled: true,
        ..VacationSettings::default()
    };
    assert!(matches!(
        app.service.set_vacation(id, &invalid),
        Err(Error::Invalid(_))
    ));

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
    app.events();
    app.mock.fail_next("/settings/vacation$", 500, 1);
    app.service.set_vacation(id, &away).unwrap();
    // Shown at once.
    assert_eq!(
        app.store.vacation(id).unwrap().unwrap().subject,
        away.subject
    );
    assert!(wait_until(WAIT, || app.outbox_empty()));
    let server = app.mock.vacation(EMAIL);
    assert_eq!(server["enableAutoReply"], true);
    assert_eq!(server["responseSubject"], "Away until Monday");
    assert_eq!(server["restrictToContacts"], true);
    assert_eq!(server["startTime"], (start.as_millis()).to_string());
    assert!(
        server["responseBodyPlainText"]
            .as_str()
            .unwrap()
            .contains("Back on Monday.")
    );
    assert_eq!(app.store.vacation(id).unwrap().unwrap(), away);
    assert!(
        app.events()
            .iter()
            .any(|e| matches!(e, ServiceEvent::MailSettingsChanged { .. }))
    );

    // Several edits in a row: only the last one is what the server keeps.
    for subject in ["One", "Two", "Three"] {
        app.service
            .set_vacation(
                id,
                &VacationSettings {
                    subject: subject.into(),
                    ..away.clone()
                },
            )
            .unwrap();
    }
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert_eq!(app.mock.vacation(EMAIL)["responseSubject"], "Three");
    assert_eq!(app.store.vacation(id).unwrap().unwrap().subject, "Three");

    // Turned off in Gmail's own settings: a refresh shows it.
    app.mock.set_vacation(
        EMAIL,
        json!({"enableAutoReply": false, "responseSubject": "Three"}),
    );
    app.service.refresh_mail_settings(id).unwrap();
    assert!(!app.store.vacation(id).unwrap().unwrap().enabled);

    // A refresh that fails reports it and keeps what is cached.
    app.mock.fail_next("/settings/vacation$", 503, 5);
    let error = app.service.refresh_mail_settings(id).unwrap_err();
    assert!(error.is_transient(), "{error}");
    assert!(app.store.vacation(id).unwrap().is_some());
}

// ---------------------------------------------------------------------------
// The settings scope
// ---------------------------------------------------------------------------

#[test]
fn an_account_without_the_settings_scope_is_detected_and_can_be_reauthorised() {
    let app = App::start(8, Grant::Legacy, |_| {});
    let id = app.id();

    // Known from the stored grant, without asking the server.
    let capabilities = app.service.account_capabilities(id).unwrap();
    assert!(capabilities.needs_reauthorization);
    assert!(!capabilities.server_filters && !capabilities.vacation_responder);
    let spec = label_filter("a@b.example", &LabelId::new("STARRED"));
    for error in [
        app.service.create_filter(id, &spec).unwrap_err(),
        app.service
            .set_vacation(id, &VacationSettings::default())
            .unwrap_err(),
        app.service.refresh_mail_settings(id).unwrap_err(),
        app.service
            .delete_filter(id, &rumomail_core::ids::FilterId::new("x"))
            .unwrap_err(),
    ] {
        assert!(
            matches!(&error, Error::MissingScope(scope) if scope == SCOPE_GMAIL_SETTINGS),
            "{error}"
        );
        assert!(error.is_unavailable());
    }
    assert!(app.outbox_empty());
    assert_eq!(
        settings_calls(&app.mock),
        0,
        "the settings API is never called without the scope"
    );
    // Mail itself works as before.
    let (arrived, thread) = app.receive(IncomingMail::new(sender(), "Still syncing", "yes"));
    assert!(app.inbox().contains(&thread));
    assert_eq!(app.service.sync_status(id).phase, SyncPhase::Idle);
    let _ = arrived;

    // Re-authorising as somebody else is refused.
    app.mock
        .add_account("someone.else@example.com", "Someone Else");
    let flow = app.service.begin_reauthorize(id).unwrap();
    assert!(flow.authorize_url.contains("login_hint="));
    assert!(
        flow.authorize_url.contains("gmail.settings.basic"),
        "the new grant asks for the settings scope: {}",
        flow.authorize_url
    );
    // The hint only preselects the account; the user picks another one.
    let without_hint: String = flow
        .authorize_url
        .split('&')
        .filter(|part| !part.starts_with("login_hint="))
        .collect::<Vec<_>>()
        .join("&");
    app.mock
        .approve(&without_hint, "someone.else@example.com")
        .unwrap();
    let message = wait_for_event(&app.rx, WAIT, |e| match e {
        ServiceEvent::AuthFailed { flow_id, message } if *flow_id == flow.flow_id => {
            Some(message.clone())
        }
        _ => None,
    })
    .expect("the wrong account is refused");
    assert!(message.contains(EMAIL), "{message}");
    assert!(
        app.service
            .account_capabilities(id)
            .unwrap()
            .needs_reauthorization
    );
    assert_eq!(app.store.list_accounts().unwrap().len(), 1);

    // Re-authorising the account itself grants the scope.
    let flow = app.service.begin_reauthorize(id).unwrap();
    app.mock.approve(&flow.authorize_url, EMAIL).unwrap();
    let again = wait_for_event(&app.rx, WAIT, |e| match e {
        ServiceEvent::AccountAdded { flow_id, account } if *flow_id == flow.flow_id => {
            Some(account.clone())
        }
        ServiceEvent::AuthFailed { message, .. } => panic!("re-authorisation failed: {message}"),
        _ => None,
    })
    .expect("the flow completes");
    assert_eq!(again.id, id);
    assert!(wait_until(WAIT, || {
        let c = app.service.account_capabilities(id).unwrap();
        c.server_filters && c.vacation_responder && !c.needs_reauthorization
    }));
    let created = app.service.create_filter(id, &spec).unwrap();
    assert!(created.id.is_local());
    assert!(wait_until(WAIT, || app.mock.filters(EMAIL).len() == 1));
    assert!(wait_until(WAIT, || app.outbox_empty()));
}

#[test]
fn a_grant_of_unknown_scope_is_recognised_by_the_servers_refusal() {
    let app = App::start(4, Grant::LegacyUnrecorded, |_| {});
    let id = app.id();
    // The first sync tried to load the settings and was refused: that is
    // how the missing scope is learnt. Mail sync is not affected.
    assert!(wait_until(WAIT, || {
        app.service
            .account_capabilities(id)
            .unwrap()
            .needs_reauthorization
    }));
    assert!(settings_calls(&app.mock) >= 1);
    assert_eq!(app.service.sync_status(id).phase, SyncPhase::Idle);
    assert!(app.service.sync_status(id).error.is_none());
    assert!(app.events().iter().any(|e| matches!(
        e,
        ServiceEvent::CapabilitiesChanged { account_id } if *account_id == id
    )));
    let refused = settings_calls(&app.mock);
    assert!(matches!(
        app.service.refresh_mail_settings(id),
        Err(Error::MissingScope(_))
    ));
    assert_eq!(
        settings_calls(&app.mock),
        refused,
        "once known, the server is not asked again"
    );
    // There is nothing to re-authorise for an account that does not exist.
    assert!(matches!(
        app.service.begin_reauthorize(AccountId(999)),
        Err(Error::NotFound(_))
    ));
}

// ---------------------------------------------------------------------------
// Snooze
// ---------------------------------------------------------------------------

#[test]
fn snooze_hides_a_thread_and_brings_it_back_on_time() {
    let app = App::start(14, Grant::Full, |_| {});
    let id = app.id();
    let inbox = app.inbox();
    let (first, second) = (inbox[2].clone(), inbox[4].clone());

    // The wake time must be in the future.
    let soon = Timestamp::now().plus(Duration::from_secs(5));
    assert!(matches!(
        app.service.apply(&MailAction::Snooze {
            threads: vec![app.key(&first)],
            wake_at: soon,
        }),
        Err(Error::Invalid(_))
    ));
    assert!(app.outbox_empty());
    assert!(app.mock.label_named(EMAIL, "Romail/Snoozed").is_none());

    // Snooze two threads until tomorrow.
    app.events();
    let tomorrow = Timestamp::now().plus(Duration::from_secs(86_400));
    let receipt = app
        .service
        .apply(&MailAction::Snooze {
            threads: vec![app.key(&first), app.key(&second)],
            wake_at: tomorrow,
        })
        .unwrap();
    assert_eq!(receipt.affected, 2);
    assert_eq!(receipt.description, "Snoozed");
    // At once: out of the Inbox, listed under Snoozed with the wake time.
    assert!(!app.inbox().contains(&first) && !app.inbox().contains(&second));
    assert_eq!(app.summary(&first).local.snoozed_until, Some(tomorrow));
    let snoozed = app.store.list_snoozes(AccountScope::One(id)).unwrap();
    assert_eq!(snoozed.len(), 2);
    assert!(snoozed.iter().all(|s| s.wake_at == tomorrow));
    let view: Vec<String> = app
        .store
        .list_threads(
            &rumomail_core::query::ThreadQuery::new(
                AccountScope::One(id),
                MailboxView::Reserved(ReservedLabel::Snoozed),
            ),
            &rumomail_core::query::PageRequest::top(50),
        )
        .unwrap()
        .threads
        .into_iter()
        .map(|t| t.key.thread_id.as_str().to_owned())
        .collect();
    assert_eq!(view.len(), 2);
    assert!(view.contains(&first) && view.contains(&second));

    // On the server it is a hidden label, created on first use, and the
    // threads left the Inbox: every other client sees a consistent mailbox.
    assert!(wait_until(WAIT, || app.outbox_empty()));
    let label = app
        .mock
        .label_named(EMAIL, "Romail/Snoozed")
        .expect("the reserved label exists on the server");
    for thread in [&first, &second] {
        let labels = app.server_labels(thread);
        assert!(
            labels.contains(&label.id) && !labels.contains(&"INBOX".to_owned()),
            "{labels:?}"
        );
    }
    let local_label = app
        .store
        .reserved_label(id, ReservedLabel::Snoozed)
        .unwrap()
        .unwrap();
    assert_eq!(local_label.id.as_str(), label.id);
    assert!(!local_label.show_in_sidebar);
    // A sync later, the wake time is still known.
    app.service.sync_now(None);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(app.summary(&second).local.snoozed_until, Some(tomorrow));
    assert!(new_mail(&app.events()).is_empty());

    // Undo puts a thread back where it was.
    let one = app
        .service
        .apply(&MailAction::Snooze {
            threads: vec![app.key(&inbox[6])],
            wake_at: tomorrow,
        })
        .unwrap();
    assert!(!app.inbox().contains(&inbox[6]));
    app.service.undo(&one).unwrap();
    assert!(app.inbox().contains(&inbox[6]));
    assert_eq!(app.summary(&inbox[6]).local.snoozed_until, None);
    assert_eq!(app.inbox(), {
        let mut expected = inbox.clone();
        expected.retain(|t| *t != first && *t != second);
        expected
    });

    // Manual unsnooze: back at its normal position, no "woke up" event.
    let back = app
        .service
        .apply(&MailAction::Unsnooze {
            threads: vec![app.key(&second), app.key(&inbox[0])],
        })
        .unwrap();
    assert_eq!(back.affected, 1, "threads that are not snoozed are skipped");
    assert!(app.inbox().contains(&second));
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(app.server_labels(&second).contains(&"INBOX".to_owned()));
    assert!(!app.server_labels(&second).contains(&label.id));

    // The wake time passes (set directly: the service refuses times this
    // close). The worker wakes the thread on time, not at the next poll.
    app.events();
    let wake_at = Timestamp::now().plus(Duration::from_millis(900));
    app.store
        .apply_local_mutation(
            id,
            &Mutation::SnoozeThreads {
                thread_ids: vec![rumomail_core::ThreadId::new(first.clone())],
                label_id: local_label.id.clone(),
                wake_at,
            },
            Timestamp::now(),
        )
        .unwrap();
    app.service.sync_now(None);
    std::thread::sleep(Duration::from_millis(400));
    assert!(!app.inbox().contains(&first), "not before its time");
    let woke = wait_for_event(&app.rx, WAIT, |e| match e {
        ServiceEvent::SnoozeEnded {
            account_id,
            thread_ids,
        } if *account_id == id => Some(thread_ids.clone()),
        _ => None,
    })
    .expect("SnoozeEnded is published");
    assert_eq!(woke, vec![rumomail_core::ThreadId::new(first.clone())]);
    assert!(Timestamp::now() >= wake_at);
    assert!(
        Timestamp::now().since(wake_at) < Duration::from_millis(900),
        "woken on time, not at the next poll"
    );
    // It is at the top of the Inbox, although its mail is old.
    assert_eq!(app.inbox()[0], first);
    let summary = app.summary(&first);
    assert_eq!(summary.local.snoozed_until, None);
    assert!(summary.local.resurfaced_at.is_some());
    assert!(
        app.store
            .list_snoozes(AccountScope::One(id))
            .unwrap()
            .is_empty()
    );
    assert!(wait_until(WAIT, || app.outbox_empty()));
    let labels = app.server_labels(&first);
    assert!(labels.contains(&"INBOX".to_owned()) && !labels.contains(&label.id));
    // Still at the top after the server confirmed it.
    app.service.sync_now(None);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(app.inbox()[0], first);
    assert!(new_mail(&app.events()).is_empty(), "waking is not new mail");

    // Un-snoozed in another client: the wake time is forgotten here too.
    app.service
        .apply(&MailAction::Snooze {
            threads: vec![app.key(&second)],
            wake_at: tomorrow,
        })
        .unwrap();
    assert!(wait_until(WAIT, || app.outbox_empty()));
    app.mock
        .modify_thread(EMAIL, &second, &["INBOX"], &[label.id.as_str()]);
    app.service.sync_now(None);
    assert!(wait_until(WAIT, || app.inbox().contains(&second)));
    assert!(wait_until(WAIT, || {
        app.store
            .list_snoozes(AccountScope::One(id))
            .unwrap()
            .is_empty()
    }));
    assert_eq!(app.summary(&second).local.snoozed_until, None);
}

/// A snooze that came due while RumoMail was not running wakes at the next
/// start, before anything else.
#[test]
fn an_overdue_snooze_wakes_at_the_next_start() {
    let rig = Rig::new(10);
    // The label exists already (an earlier snooze created it).
    rig.mock.create_label(EMAIL, "Romail/Snoozed");
    let engine = rig.engine();
    engine.sync_once().unwrap();
    let thread = rig.inbox()[3].clone();
    let label = rig
        .store
        .reserved_label(rig.id(), ReservedLabel::Snoozed)
        .unwrap()
        .expect("the reserved label is known");
    rig.store
        .apply_local_mutation(
            rig.id(),
            &Mutation::SnoozeThreads {
                thread_ids: vec![rumomail_core::ThreadId::new(thread.clone())],
                label_id: label.id.clone(),
                wake_at: Timestamp::now().minus(Duration::from_secs(3600)),
            },
            Timestamp::now(),
        )
        .unwrap();
    assert!(!rig.inbox().contains(&thread));
    drop(engine);
    drain(&rig.rx);

    // The next start, offline: waking is local.
    rig.mock.fail_next("/", 503, 1000);
    let engine = rig.engine();
    assert!(engine.sync_once().is_err());
    assert_eq!(
        rig.inbox()[0],
        thread,
        "back at the top without the network"
    );
    assert!(drain(&rig.rx).iter().any(|e| matches!(
        e,
        ServiceEvent::SnoozeEnded { thread_ids, .. } if thread_ids[0].as_str() == thread
    )));
    // Online again: the server follows.
    rig.mock.clear_faults();
    assert!(wait_until(Duration::from_secs(10), || {
        let _ = engine.sync_once();
        rig.store
            .list_mutations(AccountScope::All)
            .unwrap()
            .is_empty()
    }));
    let labels: Vec<String> = rig
        .mock
        .thread(EMAIL, &thread)
        .into_iter()
        .flat_map(|m| m.labels)
        .collect();
    assert!(labels.contains(&"INBOX".to_owned()));
    assert!(!labels.contains(&label.id.as_str().to_owned()));
    assert_eq!(rig.inbox()[0], thread);
}

// ---------------------------------------------------------------------------
// Mute
// ---------------------------------------------------------------------------

#[test]
fn a_muted_thread_stays_out_of_the_inbox_when_replies_arrive() {
    let app = App::start(10, Grant::Full, |_| {});
    let id = app.id();
    let thread = app.inbox()[1].clone();
    let other = app.inbox()[2].clone();

    let receipt = app
        .service
        .apply(&MailAction::SetMuted {
            threads: vec![app.key(&thread)],
            muted: true,
        })
        .unwrap();
    assert_eq!(
        (receipt.affected, receipt.description.as_str()),
        (1, "Muted")
    );
    assert!(!app.inbox().contains(&thread));
    assert!(app.summary(&thread).local.muted);
    assert!(wait_until(WAIT, || app.outbox_empty()));
    let label = app
        .mock
        .label_named(EMAIL, "Romail/Muted")
        .expect("the reserved label exists on the server");
    let labels = app.server_labels(&thread);
    assert!(labels.contains(&label.id) && !labels.contains(&"INBOX".to_owned()));
    // Muting again changes nothing.
    assert_eq!(
        app.service
            .apply(&MailAction::SetMuted {
                threads: vec![app.key(&thread)],
                muted: true,
            })
            .unwrap()
            .affected,
        0
    );

    // A reply arrives in the muted thread (Gmail puts it in the Inbox), and
    // one in an ordinary thread.
    app.events();
    let (quiet, _) =
        app.receive(IncomingMail::new(sender(), "Re: muted", "Still talking").in_thread(&thread));
    let (loud, _) =
        app.receive(IncomingMail::new(sender(), "Re: other", "Hello").in_thread(&other));
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(!app.inbox().contains(&thread), "archived again locally");
    assert!(
        !app.server_labels(&thread).contains(&"INBOX".to_owned()),
        "and on the server"
    );
    assert_eq!(app.inbox()[0], other);
    let announced = new_mail(&app.events());
    assert!(announced.contains(&loud));
    assert!(
        !announced.contains(&quiet),
        "a muted thread does not notify"
    );
    // The message itself is there to read.
    assert!(app.store.get_message(id, &quiet).unwrap().is_some());
    assert!(app.summary(&thread).local.muted);

    // Undo of mute = unmute and back to the Inbox; then mute/unmute by hand.
    app.service.undo(&receipt).unwrap();
    assert!(app.inbox().contains(&thread));
    assert!(!app.summary(&thread).local.muted);
    app.service
        .apply(&MailAction::SetMuted {
            threads: vec![app.key(&thread)],
            muted: true,
        })
        .unwrap();
    let unmuted = app
        .service
        .apply(&MailAction::SetMuted {
            threads: vec![app.key(&thread), app.key(&other)],
            muted: false,
        })
        .unwrap();
    assert_eq!(
        (unmuted.affected, unmuted.description.as_str()),
        (1, "Unmuted")
    );
    assert!(
        !app.inbox().contains(&thread),
        "unmuting leaves it where it is"
    );
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(!app.server_labels(&thread).contains(&label.id));
    // New mail in it is announced again.
    app.events();
    let (heard, _) =
        app.receive(IncomingMail::new(sender(), "Re: muted", "Back").in_thread(&thread));
    assert!(wait_until(WAIT, || app.inbox().contains(&thread)));
    let mut announced = Vec::new();
    assert!(
        wait_until(Duration::from_secs(5), || {
            announced.extend(new_mail(&app.events()));
            announced.contains(&heard)
        }),
        "mail in an unmuted thread notifies again"
    );
}

// ---------------------------------------------------------------------------
// Scheduled send
// ---------------------------------------------------------------------------

#[test]
fn scheduled_send_is_queued_cancelled_rescheduled_and_sent() {
    let app = App::start(0, Grant::Full, |_| {});
    let id = app.id();
    let sent = |subject: &str| {
        app.mock
            .messages(EMAIL)
            .into_iter()
            .filter(|m| m.has_label("SENT") && m.subject == subject)
            .count()
    };
    let mut draft = app.service.new_draft(id).unwrap();
    draft.to = vec![Address::bare("priya.raman@northwind.example")];
    draft.subject = "Monday update".into();
    draft.body = "Numbers attached on Monday.".into();

    // The time must be at least a minute ahead; the draft must be sendable.
    let now = Timestamp::now();
    assert!(matches!(
        app.service
            .schedule_send(&draft, now.plus(Duration::from_secs(5))),
        Err(Error::Invalid(_))
    ));
    let mut nobody = draft.clone();
    nobody.to.clear();
    assert!(matches!(
        app.service
            .schedule_send(&nobody, now.plus(Duration::from_secs(600))),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        app.service
            .reschedule_send(id, &draft.id, now.plus(Duration::from_secs(600))),
        Err(Error::NotFound(_))
    ));
    assert!(!app.service.cancel_scheduled_send(id, &draft.id).unwrap());

    // Schedule: in the outbox, due at its time; the draft stays a draft.
    app.events();
    let in_an_hour = now.plus(Duration::from_secs(3600));
    let receipt = app.service.schedule_send(&draft, in_an_hour).unwrap();
    assert_eq!(receipt.sends_at, in_an_hour);
    let queued: Vec<_> = app
        .store
        .list_mutations(AccountScope::All)
        .unwrap()
        .into_iter()
        .filter(|m| m.mutation.is_send())
        .collect();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].id, receipt.mutation_id);
    assert_eq!(queued[0].mutation.sends_at(), Some(in_an_hour));
    assert!(queued[0].shows_in_outbox());
    assert!(
        app.store
            .get_draft(id, &receipt.draft_id)
            .unwrap()
            .is_some()
    );
    let events = app.events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServiceEvent::OutboxChanged { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServiceEvent::DraftsChanged { .. }))
    );
    // The worker keeps running without sending it.
    app.service.sync_now(None);
    std::thread::sleep(Duration::from_millis(1300));
    assert_eq!(sent("Monday update"), 0);

    // Reschedule: one entry, the new time.
    let in_two = now.plus(Duration::from_secs(7200));
    let moved = app
        .service
        .reschedule_send(id, &receipt.draft_id, in_two)
        .unwrap();
    assert_ne!(moved.mutation_id, receipt.mutation_id);
    let queued: Vec<_> = app
        .store
        .list_mutations(AccountScope::All)
        .unwrap()
        .into_iter()
        .filter(|m| m.mutation.is_send())
        .collect();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].mutation.sends_at(), Some(in_two));
    // Scheduling the same draft again also replaces the earlier time.
    let stored = app.store.get_draft(id, &receipt.draft_id).unwrap().unwrap();
    app.service.schedule_send(&stored, in_an_hour).unwrap();
    let sends = |app: &App| {
        app.store
            .list_mutations(AccountScope::All)
            .unwrap()
            .into_iter()
            .filter(|m| m.mutation.is_send())
            .count()
    };
    assert_eq!(sends(&app), 1);

    // Cancel: the draft stays and can be edited; cancelling twice is false.
    assert!(
        app.service
            .cancel_scheduled_send(id, &receipt.draft_id)
            .unwrap()
    );
    assert!(
        !app.service
            .cancel_scheduled_send(id, &receipt.draft_id)
            .unwrap()
    );
    assert_eq!(sends(&app), 0);
    assert!(
        app.store
            .get_draft(id, &receipt.draft_id)
            .unwrap()
            .is_some()
    );

    // "Send now" on a scheduled draft sends it once, not twice.
    let stored = app.store.get_draft(id, &receipt.draft_id).unwrap().unwrap();
    app.service.schedule_send(&stored, in_an_hour).unwrap();
    app.service.send_draft(&stored).unwrap();
    assert!(wait_until(WAIT, || sent("Monday update") == 1));
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert_eq!(sent("Monday update"), 1);

    // The time comes while RumoMail runs: it leaves then, once. (Queued
    // directly; the service refuses times this close.)
    let mut later = app.service.new_draft(id).unwrap();
    later.to = vec![Address::bare("priya.raman@northwind.example")];
    later.subject = "Right on time".into();
    later.body = "Sent by the schedule.".into();
    app.service.save_draft(&later).unwrap();
    let draft_id = app
        .store
        .list_drafts(AccountScope::One(id))
        .unwrap()
        .into_iter()
        .find(|d| d.subject == "Right on time")
        .unwrap()
        .id;
    let send_at = Timestamp::now().plus(Duration::from_millis(1500));
    app.store
        .apply_local_mutation(id, &Mutation::SendScheduled { draft_id, send_at }, send_at)
        .unwrap();
    app.service.sync_now(None);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(sent("Right on time"), 0, "not before its time");
    assert!(wait_until(WAIT, || sent("Right on time") == 1));
    assert!(Timestamp::now() >= send_at);
    assert!(
        Timestamp::now().since(send_at) < Duration::from_millis(900),
        "sent when due, not at the next poll"
    );
    assert!(wait_until(WAIT, || app.outbox_empty()));
    app.service.sync_now(None);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(sent("Right on time"), 1);
    assert!(
        app.store
            .list_drafts(AccountScope::One(id))
            .unwrap()
            .iter()
            .all(|d| d.subject != "Right on time")
    );
}

// ---------------------------------------------------------------------------
// Unsubscribe
// ---------------------------------------------------------------------------

#[test]
fn unsubscribe_headers_are_parsed_at_sync_and_never_acted_on_by_themselves() {
    let app = App::start(0, Grant::Full, |_| {});
    let id = app.id();
    let list = Address::new("Weekly Digest", "digest@lists.example");

    let (one_click, t1) = app.receive(
        IncomingMail::new(list.clone(), "Digest 1", "News")
            .list_unsubscribe(
                "<https://lists.example/u/abc?x=1,2>,\r\n <mailto:leave@lists.example?subject=Unsubscribe%20me&body=stop>",
            )
            .one_click(),
    );
    let (mail_only, t2) = app.receive(
        IncomingMail::new(list.clone(), "Digest 2", "News")
            .list_unsubscribe("<mailto:leave@lists.example?subject=Unsubscribe%20me>"),
    );
    let (page_only, t3) = app.receive(
        IncomingMail::new(list.clone(), "Digest 3", "News")
            .list_unsubscribe("<https://lists.example/preferences?id=42>"),
    );
    let (hostile, t4) = app.receive(
        IncomingMail::new(list.clone(), "Digest 4", "News")
            .list_unsubscribe("<javascript:alert(1)>, <file:///etc/passwd>, <ftp://x/y>"),
    );
    let (plain, t5) = app.receive(IncomingMail::new(sender(), "A letter", "Hi"));

    let info = |message: &MessageId| {
        app.store
            .get_message(id, message)
            .unwrap()
            .unwrap()
            .unsubscribe
    };
    let first = info(&one_click).expect("parsed at sync time");
    assert_eq!(
        first.url.as_deref(),
        Some("https://lists.example/u/abc?x=1,2")
    );
    assert!(first.one_click);
    assert_eq!(first.mailto.as_ref().unwrap().to, "leave@lists.example");
    assert_eq!(
        first.method(),
        Some(UnsubscribeMethod::OneClick {
            url: "https://lists.example/u/abc?x=1,2".into()
        })
    );
    let second = info(&mail_only).unwrap();
    assert!(!second.one_click && second.url.is_none());
    assert_eq!(
        second.mailto.as_ref().unwrap().subject.as_deref(),
        Some("Unsubscribe me")
    );
    let third = info(&page_only).unwrap();
    assert!(
        !third.one_click,
        "a page without the Post header is not one-click"
    );
    assert_eq!(info(&hostile), None, "only https, http and mailto survive");
    assert_eq!(info(&plain), None);

    // Syncing, opening and rendering contact nobody.
    for (thread, message) in [(&t1, &one_click), (&t2, &mail_only), (&t3, &page_only)] {
        let detail = app.service.load_thread(&app.key(thread)).unwrap();
        let body = detail.messages[0].body.clone().unwrap();
        let _ = app.service.render_body(&body);
        assert!(app.store.get_message(id, message).unwrap().is_some());
    }
    assert!(app.mock.unsubscribe_requests().is_empty());
    assert!(app.outbox_empty());

    // Nothing offered: a clear error, nothing sent.
    let cancel = CancelToken::new();
    for (thread, message) in [(&t4, &hostile), (&t5, &plain)] {
        assert!(matches!(
            app.service.unsubscribe(&app.key(thread), message, &cancel),
            Err(Error::Invalid(_))
        ));
    }
    // A page only: handed back for the browser, nothing requested.
    assert_eq!(
        app.service
            .unsubscribe(&app.key(&t3), &page_only, &cancel)
            .unwrap(),
        UnsubscribeOutcome::OpenPage {
            url: "https://lists.example/preferences?id=42".into()
        }
    );
    assert!(app.mock.unsubscribe_requests().is_empty());

    // mailto: an ordinary message through the outbox.
    assert_eq!(
        app.service
            .unsubscribe(&app.key(&t2), &mail_only, &cancel)
            .unwrap(),
        UnsubscribeOutcome::MailQueued
    );
    assert!(wait_until(WAIT, || {
        app.mock.messages(EMAIL).iter().any(|m| {
            m.has_label("SENT")
                && m.subject == "Unsubscribe me"
                && m.to.iter().any(|a| a.email == "leave@lists.example")
        })
    }));
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(app.mock.unsubscribe_requests().is_empty());
}

#[test]
fn one_click_unsubscribe_is_anonymous_https_only_and_follows_no_redirect() {
    let app = App::start(0, Grant::Full, |_| {});
    let id = app.id();
    let base = app.mock.base_url().to_owned();
    let cancel = CancelToken::new();

    // Production rule: https only. Refused before any request is made.
    let plain_http = format!("{base}/unsubscribe/plain");
    assert!(matches!(
        one_click_post(&plain_http, false, &cancel),
        Err(Error::Invalid(_))
    ));
    for bad in [
        "http://lists.example/u",
        "https://user:secret@lists.example/u",
        "ftp://lists.example/u",
    ] {
        assert!(matches!(
            one_click_post(bad, true, &cancel),
            Err(Error::Invalid(_))
        ));
    }
    assert!(app.mock.unsubscribe_requests().is_empty());

    // The request itself, against the mock (loopback http is a test seam).
    one_click_post(&format!("{base}/unsubscribe/abc?list=7"), true, &cancel).unwrap();
    let seen = app.mock.unsubscribe_requests();
    assert_eq!(seen.len(), 1);
    let request = &seen[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/unsubscribe/abc");
    assert_eq!(request.query, "list=7");
    assert_eq!(request.body, ONE_CLICK_BODY);
    assert_eq!(request.content_type, ONE_CLICK_CONTENT_TYPE);
    assert!(!request.had_cookie && !request.had_authorization);
    let agent = request.user_agent.to_ascii_lowercase();
    assert!(
        !agent.contains("rumomail") && !agent.contains("gmail"),
        "{agent}"
    );
    // The server set a cookie; the next request does not bring it back.
    one_click_post(&format!("{base}/unsubscribe/again"), true, &cancel).unwrap();
    let seen = app.mock.unsubscribe_requests();
    assert_eq!(seen.len(), 2);
    assert!(!seen[1].had_cookie && !seen[1].had_authorization);

    // A redirect is not followed: the target never hears from us.
    let error =
        one_click_post(&format!("{base}/unsubscribe-redirect/r1"), true, &cancel).unwrap_err();
    assert!(matches!(error, Error::Http { status: 302, .. }), "{error}");
    let seen = app.mock.unsubscribe_requests();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2].path, "/unsubscribe-redirect/r1");
    assert!(seen.iter().all(|r| !r.path.contains("followed")));

    // A refusal by the sender's server is reported.
    app.mock.set_unsubscribe_status(500);
    let error = one_click_post(&format!("{base}/unsubscribe/down"), true, &cancel).unwrap_err();
    assert!(matches!(error, Error::Http { status: 500, .. }), "{error}");
    app.mock.set_unsubscribe_status(200);
    // Cancelled before it starts: nothing is sent.
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let before = app.mock.unsubscribe_requests().len();
    assert!(matches!(
        one_click_post(&format!("{base}/unsubscribe/x"), true, &cancelled),
        Err(Error::Cancelled)
    ));
    assert_eq!(app.mock.unsubscribe_requests().len(), before);

    // Through the service: a message whose one-click target is the mock.
    // (A real header cannot produce an http one-click target; the stored
    // message is edited to point at the mock.)
    let (message, thread) = app.receive(
        IncomingMail::new(
            Address::new("Digest", "digest@lists.example"),
            "Digest",
            "News",
        )
        .list_unsubscribe("<https://lists.example/u/1>")
        .one_click(),
    );
    let mut stored = app.store.get_message(id, &message).unwrap().unwrap();
    stored.unsubscribe = Some(UnsubscribeInfo {
        url: Some(format!("{base}/unsubscribe/service")),
        mailto: None,
        one_click: true,
    });
    app.store
        .apply_remote_batch(
            id,
            &RemoteBatch {
                messages: vec![rumomail_core::backend::RemoteMessage {
                    message: stored,
                    body: None,
                    attachments_known: false,
                }],
                ..Default::default()
            },
        )
        .unwrap();
    // Without the seam the service refuses the http target outright.
    assert!(matches!(
        app.service
            .unsubscribe(&app.key(&thread), &message, &cancel),
        Err(Error::Invalid(_))
    ));
    assert_eq!(app.mock.unsubscribe_requests().len(), before);
    app.service.allow_loopback_unsubscribe(true);
    assert_eq!(
        app.service
            .unsubscribe(&app.key(&thread), &message, &cancel)
            .unwrap(),
        UnsubscribeOutcome::Requested
    );
    let seen = app.mock.unsubscribe_requests();
    let last = seen.last().unwrap();
    assert_eq!(last.path, "/unsubscribe/service");
    assert!(!last.had_cookie && !last.had_authorization);
    assert_eq!(last.body, ONE_CLICK_BODY);
    assert!(app.outbox_empty(), "one-click sends no mail");
}

/// **(Round 4)** One-click requests go only to public addresses: a target
/// that is, or resolves to, this machine or a private network is refused
/// before any connection, also over https and also when the name looks
/// public, and every DNS answer is checked once and pinned (see the unit
/// tests in `rumomail_gmail::unsubscribe` for the rebinding case).
#[test]
fn one_click_unsubscribe_never_reaches_a_local_or_private_address() {
    use rumomail_gmail::unsubscribe::one_click_post_via;
    use std::net::SocketAddr;
    let app = App::start(0, Grant::Full, |_| {});
    let cancel = CancelToken::new();
    let port = app
        .mock
        .base_url()
        .rsplit(':')
        .next()
        .unwrap()
        .trim_end_matches('/')
        .parse::<u16>()
        .unwrap();
    for url in [
        format!("https://127.0.0.1:{port}/unsubscribe/a"),
        format!("https://localhost:{port}/unsubscribe/b"),
        format!("https://[::1]:{port}/unsubscribe/c"),
        format!("https://[::ffff:127.0.0.1]:{port}/unsubscribe/d"),
        format!("https://printer.local:{port}/unsubscribe/e"),
        "https://169.254.169.254/latest/meta-data".to_owned(),
        "https://10.0.0.8/u".to_owned(),
        "https://100.64.0.1/u".to_owned(),
        "https://[fd00::8]/u".to_owned(),
    ] {
        let error = one_click_post(&url, false, &cancel).unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{url}: {error}");
    }
    // A public-looking name whose DNS answer is the mock (loopback).
    let to_the_mock = move |_: &str, _: u16| -> std::io::Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
    };
    let error = one_click_post_via(
        "https://lists.example.com/unsubscribe/f",
        false,
        &cancel,
        &to_the_mock,
    )
    .unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    assert!(
        app.mock.unsubscribe_requests().is_empty(),
        "nothing reached the local server"
    );
    // The loopback test seam still reaches the mock, through the same
    // checked-and-pinned path.
    one_click_post_via(
        "http://localhost/unsubscribe/seam",
        true,
        &cancel,
        &to_the_mock,
    )
    .unwrap();
    assert_eq!(app.mock.unsubscribe_requests()[0].path, "/unsubscribe/seam");
}

// ---------------------------------------------------------------------------
// Blocked senders
// ---------------------------------------------------------------------------

#[test]
fn blocking_a_sender_creates_a_gmail_filter_and_a_local_rule() {
    let app = App::start(6, Grant::Full, |_| {});
    let id = app.id();
    assert!(matches!(
        app.service.block_sender(id, "not an address"),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        app.service.block_sender(id, EMAIL),
        Err(Error::Invalid(_))
    ));

    app.events();
    let outcome = app
        .service
        .block_sender(id, "Loud Marketing <Promo@Shouty.example>")
        .unwrap();
    assert!(outcome.server_filter);
    assert_eq!(outcome.sender.email, "promo@shouty.example");
    assert!(
        app.store
            .is_sender_blocked(id, "PROMO@shouty.example")
            .unwrap()
    );
    assert!(
        app.events()
            .iter()
            .any(|e| matches!(e, ServiceEvent::MailSettingsChanged { .. }))
    );
    assert!(wait_until(WAIT, || app.outbox_empty()));
    let filters = app.mock.filters(EMAIL);
    assert_eq!(filters.len(), 1);
    assert_eq!(filters[0].1["criteria"]["from"], "promo@shouty.example");
    assert_eq!(filters[0].1["action"]["addLabelIds"], json!(["TRASH"]));
    // The rule knows its filter by Gmail's id now.
    let blocked = app
        .store
        .list_blocked_senders(AccountScope::One(id))
        .unwrap();
    assert_eq!(blocked.len(), 1);
    assert_eq!(
        blocked[0].filter_id.as_ref().map(|f| f.as_str().to_owned()),
        Some(filters[0].0.clone())
    );
    // Blocking again is a no-op.
    let again = app
        .service
        .block_sender(id, "promo@shouty.example")
        .unwrap();
    assert!(again.server_filter);
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert_eq!(app.mock.filters(EMAIL).len(), 1);

    // Mail from the sender goes to Trash and is not announced.
    app.events();
    let (blocked_mail, blocked_thread) = app.receive(IncomingMail::new(
        Address::new("Loud Marketing", "promo@shouty.example"),
        "BUY NOW",
        "!!!",
    ));
    let (wanted, wanted_thread) = app.receive(IncomingMail::new(sender(), "Lunch?", "Noon?"));
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(!app.inbox().contains(&blocked_thread));
    assert!(app.inbox().contains(&wanted_thread));
    assert!(
        app.server_labels(&blocked_thread)
            .contains(&"TRASH".to_owned())
    );
    let announced = new_mail(&app.events());
    assert!(announced.contains(&wanted) && !announced.contains(&blocked_mail));

    // Unblock: rule and filter go; mail arrives again.
    assert!(
        app.service
            .unblock_sender(id, "promo@shouty.example")
            .unwrap()
    );
    assert!(
        !app.service
            .unblock_sender(id, "promo@shouty.example")
            .unwrap()
    );
    assert!(
        !app.store
            .is_sender_blocked(id, "promo@shouty.example")
            .unwrap()
    );
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(app.mock.filters(EMAIL).is_empty());
    let (_, back) = app.receive(IncomingMail::new(
        Address::new("Loud Marketing", "promo@shouty.example"),
        "We miss you",
        "...",
    ));
    assert!(app.inbox().contains(&back));
}

/// A18: "Block" on the contact card blocks the address (rule + Gmail
/// filter) **and** moves its Inbox conversations to Trash in one step;
/// undo reverses both, and unblocking later removes the rule only.
#[test]
fn blocking_a_contact_trashes_their_inbox_mail_and_undo_reverses_it() {
    let app = App::start(4, Grant::Full, |_| {});
    let id = app.id();
    let loud = || Address::new("Loud Marketing", "Promo@Shouty.example");
    let (_, first) = app.receive(IncomingMail::new(loud(), "BUY NOW", "!!!"));
    let (_, second) = app.receive(IncomingMail::new(loud(), "LAST CHANCE", "!!!"));
    // Theirs, but no longer in the Inbox: left where it is.
    let (_, filed) =
        app.receive(IncomingMail::new(loud(), "Receipt", "Thanks").labels(&["UNREAD"]));
    let (_, wanted) = app.receive(IncomingMail::new(sender(), "Lunch?", "Noon?"));
    assert!(app.inbox().contains(&first) && app.inbox().contains(&second));
    assert!(!app.inbox().contains(&filed));

    assert!(app.service.block_contact("nobody", &[id]).is_err());
    assert!(
        app.service.block_contact(EMAIL, &[id]).is_err(),
        "never your own address"
    );
    let block = app
        .service
        .block_contact("promo@shouty.example", &[id, id])
        .unwrap();
    assert_eq!(block.email, "promo@shouty.example");
    assert_eq!(block.blocked, [id]);
    assert_eq!(block.accounts, [id]);
    assert!(block.server_filter);
    assert_eq!(block.trashed_count(), 2);
    assert!(
        app.store
            .is_sender_blocked(id, "promo@shouty.example")
            .unwrap()
    );
    let inbox = app.inbox();
    assert!(!inbox.contains(&first) && !inbox.contains(&second));
    assert!(inbox.contains(&wanted), "other mail stays");
    assert!(
        !app.summary(&filed)
            .label_ids
            .iter()
            .any(|l| l.as_str() == "TRASH")
    );
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(app.server_labels(&first).contains(&"TRASH".to_owned()));
    assert_eq!(
        app.mock.filters(EMAIL).len(),
        1,
        "the Gmail filter is there"
    );

    // Undo: the rule, its filter and the two conversations come back.
    app.service.undo_block_contact(&block).unwrap();
    assert!(
        !app.store
            .is_sender_blocked(id, "promo@shouty.example")
            .unwrap()
    );
    let inbox = app.inbox();
    assert!(inbox.contains(&first) && inbox.contains(&second));
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(app.mock.filters(EMAIL).is_empty());
    assert!(!app.server_labels(&first).contains(&"TRASH".to_owned()));

    // A block that existed already is not undone by the card's undo.
    app.service
        .block_sender(id, "promo@shouty.example")
        .unwrap();
    let again = app
        .service
        .block_contact("promo@shouty.example", &[id])
        .unwrap();
    assert!(again.blocked.is_empty());
    assert_eq!(again.trashed_count(), 2);
    app.service.undo_block_contact(&again).unwrap();
    assert!(
        app.store
            .is_sender_blocked(id, "promo@shouty.example")
            .unwrap()
    );
    assert!(app.inbox().contains(&first));

    // Unblock removes the rule; nothing else moves.
    assert_eq!(
        app.service
            .unblock_contact("PROMO@shouty.example", &[id])
            .unwrap(),
        1
    );
    assert!(
        !app.store
            .is_sender_blocked(id, "promo@shouty.example")
            .unwrap()
    );
    assert_eq!(
        app.service
            .unblock_contact("promo@shouty.example", &[id])
            .unwrap(),
        0
    );
    assert!(app.inbox().contains(&first));
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(app.mock.filters(EMAIL).is_empty());
}

/// A18: VIPs go through the service to the store, normalised.
#[test]
fn vips_are_set_through_the_service() {
    let app = App::start(0, Grant::Full, |_| {});
    let rx = app.service.subscribe();
    assert!(
        app.service
            .set_vip("Ada <Ada@Person.example>", true)
            .unwrap()
    );
    assert!(!app.service.set_vip("ada@person.example", true).unwrap());
    // The change is announced once, for the normalised address.
    let announced: Vec<Vec<String>> = drain(&rx)
        .into_iter()
        .filter_map(|e| match e {
            ServiceEvent::ContactsChanged { emails } => Some(emails),
            _ => None,
        })
        .collect();
    assert_eq!(announced, vec![vec!["ada@person.example".to_string()]]);
    assert!(app.service.set_vip("not an address", true).is_err());
    assert!(app.store.is_vip("ADA@person.example").unwrap());
    assert_eq!(app.store.list_vips().unwrap(), ["ada@person.example"]);
    assert!(app.service.set_vip("ada@person.example", false).unwrap());
    assert!(app.store.list_vips().unwrap().is_empty());
}

/// Without server-side filters (here: the grant lacks the settings scope)
/// the block still works: the worker trashes the mail itself.
#[test]
fn blocking_works_without_server_filters() {
    let app = App::start(6, Grant::Legacy, |_| {});
    let id = app.id();
    let outcome = app
        .service
        .block_sender(id, "promo@shouty.example")
        .unwrap();
    assert!(!outcome.server_filter);
    assert!(outcome.sender.filter_id.is_none());
    assert!(app.outbox_empty(), "no filter is queued");
    assert_eq!(settings_calls(&app.mock), 0);

    app.events();
    let (blocked_mail, blocked_thread) = app.receive(IncomingMail::new(
        Address::new("Loud Marketing", "Promo@Shouty.example"),
        "BUY NOW",
        "!!!",
    ));
    let (wanted, _) = app.receive(IncomingMail::new(sender(), "Lunch?", "Noon?"));
    // The server delivered it to the Inbox; the worker moves it to Trash
    // through the outbox.
    assert!(wait_until(WAIT, || {
        app.server_labels(&blocked_thread)
            .contains(&"TRASH".to_owned())
    }));
    assert!(wait_until(WAIT, || app.outbox_empty()));
    assert!(
        !app.server_labels(&blocked_thread)
            .contains(&"INBOX".to_owned())
    );
    assert!(!app.inbox().contains(&blocked_thread));
    assert!(
        thread_ids(app.store.as_ref(), id, "TRASH").contains(&blocked_thread),
        "it can still be found in Trash"
    );
    let announced = new_mail(&app.events());
    assert!(announced.contains(&wanted) && !announced.contains(&blocked_mail));

    // A blocked sender writing into an existing conversation: only that
    // message goes, the conversation stays.
    let thread = app.inbox()[0].clone();
    let before = app.mock.thread(EMAIL, &thread).len();
    let (intruder, _) = app.receive(
        IncomingMail::new(
            Address::new("Loud Marketing", "promo@shouty.example"),
            "Re: hello",
            "spam",
        )
        .in_thread(&thread),
    );
    assert!(wait_until(WAIT, || {
        app.mock
            .message(EMAIL, intruder.as_str())
            .is_some_and(|m| m.has_label("TRASH"))
    }));
    assert!(wait_until(WAIT, || app.outbox_empty()));
    let after = app.mock.thread(EMAIL, &thread);
    assert_eq!(after.len(), before + 1);
    assert_eq!(after.iter().filter(|m| m.has_label("TRASH")).count(), 1);
    assert!(app.inbox().contains(&thread));

    assert!(
        app.service
            .unblock_sender(id, "promo@shouty.example")
            .unwrap()
    );
    assert!(app.outbox_empty());
}

// ---------------------------------------------------------------------------
// Rich text
// ---------------------------------------------------------------------------

#[test]
fn a_formatted_draft_is_sent_as_multipart_alternative_with_clean_html() {
    let app = App::start(0, Grant::Full, |_| {});
    let id = app.id();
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
                    TextSpan::plain(". <script>alert(1)</script> & <img src=x onerror=alert(2)>"),
                ],
            },
            BodyBlock::ListItem {
                depth: 1,
                ordinal: None,
                spans: vec![TextSpan::plain("First point")],
            },
        ],
    };
    let mut draft = app.service.new_draft(id).unwrap();
    draft.to = vec![Address::bare("priya.raman@northwind.example")];
    draft.subject = "Formatted".into();
    draft.body = rich.to_plain();
    draft.rich = Some(rich);
    app.service.send_draft(&draft).unwrap();
    assert!(wait_until(WAIT, || {
        app.mock
            .messages(EMAIL)
            .iter()
            .any(|m| m.has_label("SENT") && m.subject == "Formatted")
    }));
    let sent = app
        .mock
        .messages(EMAIL)
        .into_iter()
        .find(|m| m.has_label("SENT") && m.subject == "Formatted")
        .unwrap();
    // Both parts, saying the same thing.
    let plain = sent.plain.expect("a text/plain part");
    let html = sent.html.expect("a text/html part");
    assert!(plain.contains("Hello Priya, see the report"));
    assert!(plain.contains("First point"));
    assert!(html.contains("Priya") && html.contains("First point"));
    assert!(
        html.contains("<b>Priya</b>") || html.contains("<strong>Priya</strong>"),
        "{html}"
    );
    assert!(
        html.contains("href=\"https://example.com/report?a=1&amp;b=2\""),
        "{html}"
    );
    // Nothing executable or remote: the text is escaped, the bad link is
    // dropped (its words stay).
    let lower = html.to_ascii_lowercase();
    assert!(
        !lower.contains("<script") && !lower.contains("javascript:"),
        "{html}"
    );
    assert!(!lower.contains("<img"), "{html}");
    assert!(
        html.contains("&lt;img src=x onerror=alert(2)&gt;"),
        "{html}"
    );
    assert!(
        html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{html}"
    );
    assert!(html.contains("this"));
    assert!(!lower.contains("<style") && !lower.contains("<link") && !lower.contains("<iframe"));

    // Read back through the reader's sanitiser: the formatting survives,
    // nothing else does.
    assert!(wait_until(WAIT, || app.outbox_empty()));
    app.service.sync_now(None);
    assert!(wait_until(WAIT, || {
        thread_ids(app.store.as_ref(), id, "SENT").contains(&sent.thread_id)
    }));
    let detail = app.service.load_thread(&app.key(&sent.thread_id)).unwrap();
    let body = detail.messages[0].body.clone().expect("the body is loaded");
    assert!(body.plain.is_some() && body.html.is_some());
    // (The reader shows the plain part when there is one; the HTML part is
    // what other clients show, so that is the one put through the reader's
    // sanitiser here.)
    assert!(
        app.service
            .render_body(&body)
            .to_plain_text()
            .contains("Hello Priya")
    );
    let rendered = app.service.render_body(&rumomail_core::MessageBody {
        plain: None,
        html: body.html.clone(),
    });
    assert_eq!(rendered.blocked_remote_images, 0);
    let spans: Vec<&TextSpan> = rendered
        .blocks
        .iter()
        .flat_map(|b| match b {
            BodyBlock::Paragraph { spans }
            | BodyBlock::Heading { spans, .. }
            | BodyBlock::Quote { spans, .. }
            | BodyBlock::ListItem { spans, .. } => spans.iter().collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    assert!(spans.iter().any(|s| s.bold && s.text.contains("Priya")));
    assert!(spans.iter().any(|s| {
        s.link.as_deref() == Some("https://example.com/report?a=1&b=2")
            && s.text.contains("the report")
    }));
    assert!(spans.iter().all(|s| {
        s.link
            .as_deref()
            .is_none_or(|l| l.starts_with("https://") || l.starts_with("mailto:"))
    }));
    assert!(
        rendered
            .to_plain_text()
            .contains("<script>alert(1)</script>")
    );
    assert!(
        rendered
            .blocks
            .iter()
            .any(|b| matches!(b, BodyBlock::ListItem { .. }))
    );

    // A draft without formatting is still plain text only.
    let mut simple = app.service.new_draft(id).unwrap();
    simple.to = vec![Address::bare("priya.raman@northwind.example")];
    simple.subject = "Plain".into();
    simple.body = "Just text.".into();
    simple.rich = Some(RichText::from_plain("Just text."));
    app.service.send_draft(&simple).unwrap();
    assert!(wait_until(WAIT, || {
        app.mock
            .messages(EMAIL)
            .iter()
            .any(|m| m.has_label("SENT") && m.subject == "Plain")
    }));
    let sent = app
        .mock
        .messages(EMAIL)
        .into_iter()
        .find(|m| m.has_label("SENT") && m.subject == "Plain")
        .unwrap();
    assert_eq!(sent.plain.as_deref().map(str::trim), Some("Just text."));
    assert_eq!(sent.html, None);
}

// ---------------------------------------------------------------------------
// Service-level backfill and activity
// ---------------------------------------------------------------------------

#[test]
fn the_service_backfills_in_the_background_and_follows_policy_and_activity() {
    let app = App::start(160, Grant::Full, |config| {
        config.sync.page_size = 20;
        config.sync.initial_sync_threads = 20;
        config.sync.backfill_pause_ms = 30;
        config.sync.polling = PollingPolicy {
            active_secs: 1,
            recent_secs: 1,
            idle_secs: 300,
            max_idle_secs: 600,
            ..PollingPolicy::default()
        };
    });
    let id = app.id();
    let total = app.mock.thread_count(EMAIL);
    assert_eq!(
        app.service.backfill_policy(id).unwrap(),
        BackfillPolicy::default()
    );

    // The default policy (a year) covers the whole seeded mailbox: it all
    // arrives without anyone asking, between polls.
    assert!(
        wait_until(Duration::from_secs(40), || {
            app.service.sync_status(id).backfill.phase == BackfillPhase::Complete
        }),
        "{:?}",
        app.service.sync_status(id)
    );
    assert_eq!(app.store.stats().unwrap().threads as usize, total);
    assert_eq!(
        app.mock.request_count("/history"),
        0,
        "the backfill does not poll; the idle interval is minutes"
    );
    assert!(new_mail(&app.events()).is_empty());
    let next = app
        .service
        .sync_status(id)
        .next_poll_at
        .expect("a next poll is planned");
    assert!(next.since(Timestamp::now()) > Duration::from_secs(200));

    // Idle: new mail waits. Waking the Mac (or a network change, or focus)
    // syncs at once.
    let (message, _) = app
        .mock
        .deliver(EMAIL, IncomingMail::new(sender(), "While asleep", "zzz"));
    let message = MessageId::new(message);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(app.store.get_message(id, &message).unwrap().is_none());
    app.service.note_activity(ActivityEvent::Woke);
    assert!(wait_until(Duration::from_secs(5), || {
        app.store.get_message(id, &message).unwrap().is_some()
    }));
    // In use: polls come every second without being asked for.
    app.service.note_activity(ActivityEvent::Focused);
    app.service.note_activity(ActivityEvent::UserInput);
    let (message, _) = app
        .mock
        .deliver(EMAIL, IncomingMail::new(sender(), "While working", "hi"));
    let message = MessageId::new(message);
    assert!(wait_until(Duration::from_secs(4), || {
        app.store.get_message(id, &message).unwrap().is_some()
    }));

    // Narrowing the policy prunes the cache on the worker; pausing and
    // widening are remembered.
    app.events();
    app.service
        .set_backfill_policy(id, BackfillPolicy::Conversations(100))
        .unwrap();
    assert_eq!(
        app.service.backfill_policy(id).unwrap(),
        BackfillPolicy::Conversations(100)
    );
    assert!(wait_until(WAIT, || {
        (app.store.stats().unwrap().threads as usize) < total
            && app.service.sync_status(id).backfill.phase == BackfillPhase::Done
    }));
    assert!(app.store.stats().unwrap().threads >= 100);
    assert_eq!(
        app.mock.thread_count(EMAIL),
        total + 2,
        "the server keeps everything"
    );
    assert!(new_mail(&app.events()).is_empty());

    app.service.set_backfill_paused(id, true).unwrap();
    app.service
        .set_backfill_policy(id, BackfillPolicy::Everything)
        .unwrap();
    app.service.sync_now(None);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(
        app.service.sync_status(id).backfill.phase,
        BackfillPhase::Paused
    );
    assert!((app.store.stats().unwrap().threads as usize) < total);
    assert!(app.store.sync_state(id).unwrap().backfill.paused);
    app.service.set_backfill_paused(id, false).unwrap();
    assert!(wait_until(Duration::from_secs(40), || {
        app.service.sync_status(id).backfill.phase == BackfillPhase::Complete
    }));
    assert_eq!(app.store.stats().unwrap().threads as usize, total + 2);
    assert!(new_mail(&app.events()).is_empty());
}

/// Requests to the settings that need `gmail.settings.basic` (filters and
/// the vacation responder; `sendAs.list` only needs `gmail.modify`).
fn settings_calls(mock: &MockGmail) -> usize {
    mock.request_count("/settings/filters") + mock.request_count("/settings/vacation")
}
