//! Labels, label colours, shared labels and "new mail" semantics
//! (requirements A-D) through the real service, client and sync engine
//! against the mock Gmail server.

mod common;

use common::*;
use rumomail_core::backend::{LabelSpec, MailBackend, TokenStore};
use rumomail_core::config::AppConfig;
use rumomail_core::model::{LabelColor, LabelPrefs};
use rumomail_core::mutation::{LabelDelta, MailAction, Mutation};
use rumomail_core::notify::NotifyRule;
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::service::{ColorTarget, MailService};
use rumomail_core::shared::SharedLabelSpec;
use rumomail_core::store::MailStore;
use rumomail_core::{
    Account, AccountId, Error, LabelId, LabelKind, MessageId, NewAccount, ServiceEvent, ThreadKey,
};
use rumomail_gmail::mock::{IncomingMail, MemoryStore, MockGmail, SeedOptions};
use rumomail_gmail::{GmailService, MemoryTokenStore, gmail_label_color};
use std::sync::Arc;

const OTHER: &str = "alex@northwind.example";

/// Two signed-in mock mailboxes and a service whose workers are **not**
/// running: nothing reaches the server until a test calls `push`/`sync`,
/// which is exactly "offline, then back online".
struct App {
    mock: MockGmail,
    store: Arc<MemoryStore>,
    service: GmailService,
    a: AccountId,
    b: AccountId,
    rx: async_channel::Receiver<ServiceEvent>,
    _dir: tempfile::TempDir,
}

impl App {
    fn new(threads: usize) -> App {
        let mock = MockGmail::start().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config: AppConfig = app_config(&mock, dir.path());
        let store = Arc::new(MemoryStore::new());
        let tokens = Arc::new(MemoryTokenStore::new());
        let mut ids = Vec::new();
        for (index, (email, name)) in [(EMAIL, NAME), (OTHER, "Alex at Northwind")]
            .iter()
            .enumerate()
        {
            if threads == 0 {
                mock.add_account(email, name);
            } else {
                mock.seed_account(
                    email,
                    name,
                    &SeedOptions {
                        seed: 21 + index as u64,
                        threads,
                        ..SeedOptions::default()
                    },
                );
            }
            tokens.save(email, &mock.issue_tokens(email)).unwrap();
            let account = store
                .insert_account(&NewAccount {
                    connection: Default::default(),
                    email: (*email).into(),
                    display_name: (*name).into(),
                })
                .unwrap();
            ids.push(account.id);
        }
        let service = GmailService::new(store.clone(), config, tokens);
        service.set_tuning(fast_tuning());
        let rx = service.subscribe();
        let app = App {
            mock,
            store,
            service,
            a: ids[0],
            b: ids[1],
            rx,
            _dir: dir,
        };
        app.sync(app.a);
        app.sync(app.b);
        drain(&app.rx);
        app
    }

    fn email(&self, account: AccountId) -> &'static str {
        if account == self.a { EMAIL } else { OTHER }
    }

    fn sync(&self, account: AccountId) {
        self.service.sync_blocking(account).unwrap();
    }

    /// Replay the outbox of `account` now.
    fn push(&self, account: AccountId) {
        self.service.flush_outbox_blocking(account).unwrap();
    }

    fn label(&self, account: AccountId, id: &LabelId) -> rumomail_core::Label {
        self.store
            .get_label(account, id)
            .unwrap()
            .unwrap_or_else(|| panic!("label {id} is cached"))
    }

    fn label_named(&self, account: AccountId, name: &str) -> Option<rumomail_core::Label> {
        self.store
            .list_labels(account)
            .unwrap()
            .into_iter()
            .find(|l| l.name == name)
    }

    fn pending(&self, account: AccountId) -> Vec<Mutation> {
        self.store
            .list_mutations(AccountScope::One(account))
            .unwrap()
            .into_iter()
            .map(|m| m.mutation)
            .collect()
    }

    fn inbox(&self, account: AccountId) -> Vec<String> {
        thread_ids(self.store.as_ref(), account, "INBOX")
    }

    fn key(&self, account: AccountId, thread: &str) -> ThreadKey {
        ThreadKey::new(account, thread)
    }

    fn server_has(&self, account: AccountId, thread: &str, label: &str) -> bool {
        self.mock
            .thread(self.email(account), thread)
            .iter()
            .any(|m| m.has_label(label))
    }

    fn cached_has(&self, account: AccountId, thread: &str, label: &str) -> bool {
        self.store
            .get_thread(&self.key(account, thread))
            .unwrap()
            .unwrap()
            .summary
            .has_label(label)
    }

    fn rows(&self, scope: AccountScope, view: MailboxView) -> Vec<ThreadKey> {
        self.store
            .list_threads(&ThreadQuery { scope, view }, &PageRequest::top(500))
            .unwrap()
            .threads
            .into_iter()
            .map(|t| t.key)
            .collect()
    }
}

fn spec(name: &str) -> LabelSpec {
    LabelSpec {
        name: name.into(),
        color: None,
        show_in_sidebar: true,
    }
}

fn color(background: &str, text: &str) -> LabelColor {
    LabelColor {
        background: background.into(),
        text: text.into(),
    }
}

fn add_label(app: &App, account: AccountId, thread: &str, label: &LabelId) {
    app.service
        .apply(&MailAction::ModifyLabels {
            threads: vec![app.key(account, thread)],
            delta: LabelDelta {
                add: vec![label.clone()],
                remove: vec![],
            },
        })
        .unwrap();
}

// ---------------------------------------------------------------------------
// Label CRUD through the outbox
// ---------------------------------------------------------------------------

#[test]
fn label_edits_are_optimistic_and_reach_gmail_through_the_outbox() {
    let app = App::new(12);
    let id = app.a;

    // Create: usable at once under a local id, nothing on the server yet.
    let label = app.service.create_label(id, &spec(" Clients ")).unwrap();
    assert!(label.id.is_local());
    assert_eq!(
        (label.name.as_str(), label.kind, label.threads_total),
        ("Clients", LabelKind::User, 0)
    );
    assert!(app.mock.label_named(EMAIL, "Clients").is_none());
    let events = drain(&app.rx);
    assert!(
        events.iter().any(
            |e| matches!(e, ServiceEvent::LabelEdited { label_id, .. } if *label_id == label.id)
        )
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServiceEvent::LabelsChanged { account_id } if *account_id == id))
    );

    // Bad names never get queued.
    for bad in ["  ", "a//b", "/a", "Inbox", "clients"] {
        assert!(
            matches!(
                app.service.create_label(id, &spec(bad)),
                Err(Error::Invalid(_))
            ),
            "{bad:?} must be refused"
        );
    }
    assert_eq!(app.pending(id).len(), 1);

    // Online again: Gmail assigns the id and every reference follows.
    app.push(id);
    let remote = app.mock.label_named(EMAIL, "Clients").expect("created");
    let remote_id = LabelId::new(remote.id.clone());
    let assigned = drain(&app.rx)
        .into_iter()
        .find_map(|e| match e {
            ServiceEvent::LabelIdAssigned {
                local_id, label_id, ..
            } => Some((local_id, label_id)),
            _ => None,
        })
        .expect("LabelIdAssigned");
    assert_eq!(assigned, (label.id.clone(), remote_id.clone()));
    assert!(app.store.get_label(id, &label.id).unwrap().is_none());
    assert_eq!(app.label(id, &remote_id).name, "Clients");
    assert!(app.pending(id).is_empty());

    // Rename + hide (one label; the spec replaces name, colour, visibility).
    let thread = app.inbox(id)[0].clone();
    add_label(&app, id, &thread, &remote_id);
    let renamed = app
        .service
        .update_label(
            id,
            &remote_id,
            &LabelSpec {
                name: "Clients/Active".into(),
                color: None,
                show_in_sidebar: false,
            },
        )
        .unwrap();
    assert_eq!(
        (
            renamed.name.as_str(),
            renamed.show_in_sidebar,
            renamed.threads_total
        ),
        ("Clients/Active", false, 1)
    );
    assert_eq!(
        app.mock.label_named(EMAIL, "Clients").unwrap().id,
        remote.id
    );
    app.push(id);
    let server = app.mock.label_named(EMAIL, "Clients/Active").unwrap();
    assert_eq!(
        (server.id.as_str(), server.show_in_sidebar),
        (remote.id.as_str(), false)
    );
    assert!(app.server_has(id, &thread, &remote.id));

    // A sync with the edit already applied changes nothing.
    app.sync(id);
    assert_eq!(app.label(id, &remote_id).name, "Clients/Active");

    // Delete: gone locally at once (also from threads), then on the server.
    app.service.delete_label(id, &remote_id).unwrap();
    assert!(app.store.get_label(id, &remote_id).unwrap().is_none());
    assert!(!app.cached_has(id, &thread, &remote.id));
    assert!(app.mock.label_named(EMAIL, "Clients/Active").is_some());
    // A label sync while the delete is still queued must not bring it back.
    let engine_labels = app.service.client(id).unwrap().list_labels().unwrap();
    app.store.replace_labels(id, &engine_labels).unwrap();
    assert!(app.store.get_label(id, &remote_id).unwrap().is_none());
    app.push(id);
    assert!(app.mock.label_named(EMAIL, "Clients/Active").is_none());
    assert!(!app.server_has(id, &thread, &remote.id));
    app.service.delete_label(id, &remote_id).unwrap(); // already gone: fine
    assert!(app.pending(id).is_empty());
    app.sync(id);
    assert!(app.store.get_label(id, &remote_id).unwrap().is_none());

    // System labels are protected.
    let inbox = LabelId::new("INBOX");
    assert!(matches!(
        app.service.delete_label(id, &inbox),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        app.service.rename_label(id, &inbox, "Mail"),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        app.service.update_label(id, &inbox, &spec("Mail")),
        Err(Error::Invalid(_))
    ));
    assert!(app.pending(id).is_empty());
}

#[test]
fn a_label_created_offline_can_be_applied_before_gmail_knows_it() {
    let app = App::new(12);
    let id = app.a;
    let threads = app.inbox(id);
    let (first, second) = (threads[0].clone(), threads[1].clone());

    let label = app
        .service
        .create_label(id, &spec("Follow up/Today"))
        .unwrap();
    add_label(&app, id, &first, &label.id);
    // Hide it, then label another thread: four entries, replayed in order.
    app.service
        .update_label(
            id,
            &label.id,
            &LabelSpec {
                show_in_sidebar: false,
                ..spec("Follow up/Today")
            },
        )
        .unwrap();
    add_label(&app, id, &second, &label.id);
    assert_eq!(app.pending(id).len(), 4);
    assert!(app.cached_has(id, &first, label.id.as_str()));
    assert_eq!(app.label(id, &label.id).threads_total, 2);
    assert!(app.mock.label_named(EMAIL, "Follow up/Today").is_none());

    // A sync pass in between must keep the local label and its threads.
    let labels = app.service.client(id).unwrap().list_labels().unwrap();
    app.store.replace_labels(id, &labels).unwrap();
    assert_eq!(app.label(id, &label.id).threads_total, 2);

    app.mock.clear_requests();
    app.push(id);
    let server = app.mock.label_named(EMAIL, "Follow up/Today").unwrap();
    assert!(
        !server.show_in_sidebar,
        "the queued update followed the new id"
    );
    assert!(app.server_has(id, &first, &server.id));
    assert!(app.server_has(id, &second, &server.id));
    assert!(app.pending(id).is_empty());

    // No request carried a local id: the mock answers 400 to label ids it
    // does not know, and nothing was refused.
    let requests = app.mock.requests();
    assert!(
        requests
            .iter()
            .all(|r| r.status < 400 && !r.path.contains("local")),
        "{requests:?}"
    );
    assert!(
        !drain(&app.rx)
            .iter()
            .any(|e| matches!(e, ServiceEvent::MutationFailed { .. }))
    );

    // The cache now speaks the server's id.
    let remote = LabelId::new(server.id.clone());
    assert!(app.store.get_label(id, &label.id).unwrap().is_none());
    assert_eq!(app.label(id, &remote).threads_total, 2);
    assert!(app.cached_has(id, &first, &server.id));
    assert!(!app.cached_has(id, &first, label.id.as_str()));
    app.sync(id);
    assert_eq!(app.label(id, &remote).threads_total, 2);
    assert!(!app.label(id, &remote).show_in_sidebar);
}

#[test]
fn creating_a_label_that_already_exists_on_the_server_adopts_it() {
    let app = App::new(8);
    let id = app.a;
    let thread = app.inbox(id)[0].clone();

    let label = app.service.create_label(id, &spec("Clients")).unwrap();
    add_label(&app, id, &thread, &label.id);
    // Meanwhile another client creates the same label (different case).
    let theirs = app.mock.create_label(EMAIL, "clients");

    app.push(id);
    let events = drain(&app.rx);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ServiceEvent::MutationFailed { .. })),
        "{events:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        ServiceEvent::LabelIdAssigned { label_id, .. } if label_id.as_str() == theirs
    )));
    assert_eq!(
        app.mock
            .label_details(EMAIL)
            .iter()
            .filter(|l| l.name.eq_ignore_ascii_case("clients"))
            .count(),
        1
    );
    assert!(app.server_has(id, &thread, &theirs));
    assert!(app.cached_has(id, &thread, &theirs));
    assert!(app.pending(id).is_empty());
}

#[test]
fn a_refused_label_creation_is_reported_and_rolled_back() {
    let app = App::new(8);
    let id = app.a;
    let thread = app.inbox(id)[0].clone();

    let label = app.service.create_label(id, &spec("Doomed")).unwrap();
    add_label(&app, id, &thread, &label.id);
    app.mock.clear_requests();
    app.mock.fail_next("/labels", 400, 1);
    app.push(id);

    let events = drain(&app.rx);
    let message = events
        .iter()
        .find_map(|e| match e {
            ServiceEvent::MutationFailed { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("MutationFailed");
    assert!(
        message.starts_with("Could not create the label"),
        "{message}"
    );
    assert!(app.store.get_label(id, &label.id).unwrap().is_none());
    assert!(!app.cached_has(id, &thread, label.id.as_str()));
    assert!(app.mock.label_named(EMAIL, "Doomed").is_none());
    // The dependent label change was dropped instead of sending a local id
    // (which the server would have refused with a second 400).
    let refused: Vec<_> = app
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.status >= 400)
        .collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].path.ends_with("/labels"));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ServiceEvent::MutationFailed { .. }))
            .count(),
        1
    );
    // Only the failed entry is left, for the user to dismiss.
    let left = app.store.list_mutations(AccountScope::One(id)).unwrap();
    assert_eq!(left.len(), 1);
    assert!(app.service.cancel_mutation(left[0].id).unwrap());
}

#[test]
fn cancelling_a_queued_label_creation_removes_the_label() {
    let app = App::new(8);
    let id = app.a;
    let label = app.service.create_label(id, &spec("Maybe")).unwrap();
    let entry = app.store.list_mutations(AccountScope::One(id)).unwrap()[0].id;
    assert!(app.service.cancel_mutation(entry).unwrap());
    assert!(app.store.get_label(id, &label.id).unwrap().is_none());
    app.push(id);
    assert!(app.mock.label_named(EMAIL, "Maybe").is_none());
}

#[test]
fn renaming_and_nesting_takes_the_subtree_along() {
    let app = App::new(8);
    let id = app.a;
    for name in [
        "Team",
        "Team/Design",
        "Team/Design/Reviews",
        "Teamwork",
        "Archive",
    ] {
        app.mock.create_label(EMAIL, name);
    }
    app.sync(id);
    let team = app.label_named(id, "Team").unwrap();

    // A clash anywhere in the subtree refuses the whole rename.
    app.mock.create_label(EMAIL, "Crew/Design");
    app.sync(id);
    assert!(matches!(
        app.service.rename_label(id, &team.id, "Crew"),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        app.service.rename_label(id, &team.id, "Team/Sub"),
        Err(Error::Invalid(_))
    ));
    assert!(app.pending(id).is_empty());

    // Rename: three labels move, the look-alike sibling does not.
    let renamed = app.service.rename_label(id, &team.id, "Squad").unwrap();
    assert_eq!(renamed.name, "Squad");
    assert_eq!(app.pending(id).len(), 3);
    app.push(id);
    let names = |app: &App| -> Vec<String> {
        let mut names: Vec<String> = app
            .mock
            .label_details(EMAIL)
            .into_iter()
            .filter(|l| !l.system)
            .map(|l| l.name)
            .collect();
        names.sort();
        names
    };
    let server = names(&app);
    for expected in ["Squad", "Squad/Design", "Squad/Design/Reviews", "Teamwork"] {
        assert!(server.contains(&expected.to_owned()), "{server:?}");
    }
    assert!(!server.iter().any(|n| n == "Team" || n.starts_with("Team/")));

    // Nest below another label, then un-nest one child.
    app.service
        .rename_label(id, &team.id, "Archive/Squad")
        .unwrap();
    let design = app.label_named(id, "Archive/Squad/Design").unwrap();
    app.service.rename_label(id, &design.id, "Design").unwrap();
    app.push(id);
    let server = names(&app);
    for expected in ["Archive/Squad", "Design", "Design/Reviews"] {
        assert!(server.contains(&expected.to_owned()), "{server:?}");
    }
    app.sync(id);
    assert!(app.label_named(id, "Design/Reviews").is_some());
    assert!(app.label_named(id, "Archive/Squad/Design").is_none());
}

#[test]
fn system_label_visibility_is_a_local_choice_that_survives_sync() {
    let app = App::new(6);
    let id = app.a;
    let important = LabelId::new("IMPORTANT");
    assert!(app.label(id, &important).show_in_sidebar);
    let hidden = app
        .service
        .update_label(
            id,
            &important,
            &LabelSpec {
                name: "IMPORTANT".into(),
                color: None,
                show_in_sidebar: false,
            },
        )
        .unwrap();
    assert!(!hidden.show_in_sidebar);
    assert!(app.pending(id).is_empty(), "nothing is sent to Gmail");
    app.sync(id);
    assert!(!app.label(id, &important).show_in_sidebar);
    // The other account is unaffected.
    assert!(app.label(app.b, &important).show_in_sidebar);
}

// ---------------------------------------------------------------------------
// Colours
// ---------------------------------------------------------------------------

#[test]
fn gmail_label_colours_are_synced_and_pushed_within_the_palette() {
    let app = App::new(6);
    let id = app.a;

    // Colours set in Gmail arrive with the label list.
    let theirs = app
        .mock
        .create_colored_label(EMAIL, "Finance", "#16a766", "#ffffff");
    app.sync(id);
    let finance = app.label(id, &LabelId::new(theirs.clone()));
    assert_eq!(finance.color, Some(color("#16a766", "#ffffff")));
    assert_eq!(finance.effective_color(), finance.color.as_ref());

    // Outside the palette: refused before anything is queued.
    let err = app
        .service
        .set_label_color(
            id,
            &finance.id,
            Some(&color("#123456", "#ffffff")),
            ColorTarget::Gmail,
        )
        .unwrap_err();
    assert!(
        matches!(&err, Error::Invalid(m) if m.contains("#123456")),
        "{err}"
    );
    assert!(matches!(
        app.service.create_label(
            id,
            &LabelSpec {
                color: Some(color("#123456", "#ffffff")),
                ..spec("Odd")
            }
        ),
        Err(Error::Invalid(_))
    ));
    assert!(app.pending(id).is_empty());

    // A palette colour goes to Gmail (text colour fixed up to the palette).
    let changed = app
        .service
        .set_label_color(
            id,
            &finance.id,
            Some(&LabelColor::from_background("#FB4C2F").unwrap()),
            ColorTarget::Gmail,
        )
        .unwrap();
    let pushed = changed.color.clone().unwrap();
    assert_eq!(pushed.background, "#fb4c2f");
    assert!(rumomail_gmail::is_gmail_label_color(&pushed.text));
    app.push(id);
    let server = app.mock.label_named(EMAIL, "Finance").unwrap();
    assert_eq!(
        server.color,
        Some((pushed.background.clone(), pushed.text.clone()))
    );

    // A new label can be created with a colour.
    let created = app
        .service
        .create_label(
            id,
            &LabelSpec {
                color: Some(color("#4a86e8", "#ffffff")),
                ..spec("Blue")
            },
        )
        .unwrap();
    assert_eq!(created.color, Some(color("#4a86e8", "#ffffff")));
    app.push(id);
    assert_eq!(
        app.mock.label_named(EMAIL, "Blue").unwrap().color,
        Some(("#4a86e8".into(), "#ffffff".into()))
    );

    // Clearing the Gmail colour.
    let cleared = app
        .service
        .set_label_color(id, &finance.id, None, ColorTarget::Gmail)
        .unwrap();
    assert_eq!(cleared.color, None);
    app.push(id);
    assert_eq!(app.mock.label_named(EMAIL, "Finance").unwrap().color, None);
    app.sync(id);
    assert_eq!(app.label(id, &finance.id).color, None);

    // Not for system labels.
    assert!(matches!(
        app.service.set_label_color(
            id,
            &LabelId::new("INBOX"),
            Some(&color("#4a86e8", "#ffffff")),
            ColorTarget::Gmail
        ),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn local_colour_overrides_stay_local_and_survive_label_sync() {
    let app = App::new(6);
    let id = app.a;
    let theirs = app
        .mock
        .create_colored_label(EMAIL, "Finance", "#16a766", "#ffffff");
    app.sync(id);
    let finance = LabelId::new(theirs);

    // Any colour works locally, on user and system labels alike.
    let custom = LabelColor::from_background("#123456").unwrap();
    let label = app
        .service
        .set_label_color(id, &finance, Some(&custom), ColorTarget::Local)
        .unwrap();
    assert_eq!(label.local.color_override.as_ref(), Some(&custom));
    assert_eq!(label.effective_color(), Some(&custom));
    assert_eq!(
        label.color,
        Some(color("#16a766", "#ffffff")),
        "Gmail's colour is kept"
    );
    let inbox = app
        .service
        .set_label_color(
            id,
            &LabelId::new("INBOX"),
            Some(&custom),
            ColorTarget::Local,
        )
        .unwrap();
    assert_eq!(inbox.effective_color(), Some(&custom));
    assert!(matches!(
        app.service.set_label_color(
            id,
            &finance,
            Some(&color("teal", "#fff")),
            ColorTarget::Local
        ),
        Err(Error::Invalid(_))
    ));
    assert!(app.pending(id).is_empty(), "nothing is sent to Gmail");

    // A rename in Gmail and a label sync keep the override.
    app.mock.rename_label(EMAIL, finance.as_str(), "Money");
    app.sync(id);
    let label = app.label(id, &finance);
    assert_eq!(label.name, "Money");
    assert_eq!(label.effective_color(), Some(&custom));
    assert_eq!(
        app.mock.label_named(EMAIL, "Money").unwrap().color,
        Some(("#16a766".into(), "#ffffff".into()))
    );

    // Notification rule and colour travel together in the prefs.
    let prefs = LabelPrefs {
        color_override: Some(custom.clone()),
        notify: Some(NotifyRule::None),
    };
    let label = app.service.set_label_prefs(id, &finance, &prefs).unwrap();
    assert_eq!(label.local, prefs);

    // Pushing a colour to Gmail drops the override.
    let label = app
        .service
        .set_label_color(
            id,
            &finance,
            Some(&color("#4a86e8", "#ffffff")),
            ColorTarget::Gmail,
        )
        .unwrap();
    assert_eq!(label.local.color_override, None);
    assert_eq!(label.local.notify, Some(NotifyRule::None));
    assert_eq!(label.effective_color(), Some(&color("#4a86e8", "#ffffff")));

    // Clearing a local override shows Gmail's colour again.
    app.service
        .set_label_color(id, &finance, Some(&custom), ColorTarget::Local)
        .unwrap();
    let label = app
        .service
        .set_label_color(id, &finance, None, ColorTarget::Local)
        .unwrap();
    assert_eq!(label.effective_color(), Some(&color("#4a86e8", "#ffffff")));
}

#[test]
fn the_mock_server_enforces_gmails_palette_and_name_rules() {
    let app = App::new(0);
    let client = app.service.client(app.a).unwrap();
    let odd = LabelSpec {
        color: Some(color("#123456", "#ffffff")),
        ..spec("Odd")
    };
    assert!(matches!(
        client.create_label(&odd),
        Err(Error::Http { status: 400, .. })
    ));
    let fine = client
        .create_label(&LabelSpec {
            color: Some(gmail_label_color(&color("#a479e2", "#ffffff")).unwrap()),
            ..spec("Fine")
        })
        .unwrap();
    assert_eq!(fine.color, Some(color("#a479e2", "#ffffff")));
    assert!(matches!(
        client.create_label(&spec("fine")),
        Err(Error::Http { status: 409, .. })
    ));
    assert!(matches!(
        client.update_label(&fine.id, &odd),
        Err(Error::Http { status: 400, .. })
    ));
    let other = client.create_label(&spec("Other")).unwrap();
    assert!(matches!(
        client.update_label(&other.id, &spec("Fine")),
        Err(Error::Http { status: 409, .. })
    ));
    // Listing reports colours; a full update without one clears it.
    let listed = client.list_labels().unwrap();
    assert_eq!(
        listed.iter().find(|l| l.id == fine.id).unwrap().color,
        Some(color("#a479e2", "#ffffff"))
    );
    assert_eq!(
        client.update_label(&fine.id, &spec("Fine")).unwrap().color,
        None
    );
    // Every seeded demo label colour is a real Gmail colour.
    let seeded = App::new(4);
    for label in seeded.mock.label_details(EMAIL) {
        if let Some((background, text)) = label.color {
            assert!(
                rumomail_gmail::is_gmail_label_color(&background),
                "{background}"
            );
            assert!(rumomail_gmail::is_gmail_label_color(&text), "{text}");
        }
    }
}

// ---------------------------------------------------------------------------
// Account tags
// ---------------------------------------------------------------------------

#[test]
fn account_alias_and_colour_are_cleaned_and_stored() {
    let app = App::new(0);
    let rx = app.service.subscribe();
    let mut account: Account = app.store.get_account(app.a).unwrap().unwrap();
    account.alias = Some("  Work\u{7} ".into());
    account.color = Some("FA0".into());
    account.notify = NotifyRule::InboxOnly;
    app.service.update_account(&account).unwrap();
    let stored = app.store.get_account(app.a).unwrap().unwrap();
    assert_eq!(stored.alias.as_deref(), Some("Work"));
    assert_eq!(stored.color.as_deref(), Some("#ffaa00"));
    assert_eq!(stored.notify, NotifyRule::InboxOnly);
    assert_eq!(stored.tag(), "Work");
    assert_eq!(stored.tag_color(), "#ffaa00");
    assert!(
        drain(&rx)
            .iter()
            .any(|e| matches!(e, ServiceEvent::AccountsChanged))
    );

    account.color = Some("not a colour".into());
    assert!(matches!(
        app.service.update_account(&account),
        Err(Error::Invalid(_))
    ));
    account.alias = Some("   ".into());
    account.color = None;
    app.service.update_account(&account).unwrap();
    let stored = app.store.get_account(app.a).unwrap().unwrap();
    assert_eq!((stored.alias, stored.color), (None, None));
}

// ---------------------------------------------------------------------------
// Shared labels
// ---------------------------------------------------------------------------

#[test]
fn same_named_labels_are_offered_for_merging_and_list_as_one() {
    let app = App::new(40);
    // Both seeded mailboxes have "Travel", "Work", ... as user labels.
    let suggestions = app.service.shared_label_suggestions().unwrap();
    let travel = suggestions
        .iter()
        .find(|s| s.name == "Travel")
        .expect("Travel is offered")
        .clone();
    assert_eq!(travel.existing, None);
    assert_eq!(travel.members.len(), 2);

    let shared = app.service.accept_shared_label_suggestion(&travel).unwrap();
    assert_eq!(shared.name, "Travel");
    assert_eq!(shared.links.len(), 2);
    assert!(shared.color.is_some(), "takes the labels' colour");
    assert!(
        drain(&app.rx).iter().any(
            |e| matches!(e, ServiceEvent::SharedLabelsChanged { id } if *id == Some(shared.id))
        )
    );
    assert!(
        !app.service
            .shared_label_suggestions()
            .unwrap()
            .iter()
            .any(|s| s.name == "Travel")
    );
    assert!(app.pending(app.a).is_empty() && app.pending(app.b).is_empty());

    // The merged list is the union of both accounts' label views.
    let in_a = app.rows(
        AccountScope::One(app.a),
        MailboxView::Label(shared.label_in(app.a).unwrap().clone()),
    );
    let in_b = app.rows(
        AccountScope::One(app.b),
        MailboxView::Label(shared.label_in(app.b).unwrap().clone()),
    );
    assert!(
        !in_a.is_empty() && !in_b.is_empty(),
        "seeded mail carries Travel"
    );
    let merged = app.rows(AccountScope::All, MailboxView::SharedLabel(shared.id));
    assert_eq!(merged.len(), in_a.len() + in_b.len());
    for key in in_a.iter().chain(&in_b) {
        assert!(merged.contains(key));
    }
    assert_eq!(
        app.rows(
            AccountScope::One(app.b),
            MailboxView::SharedLabel(shared.id)
        ),
        in_b
    );
    assert_eq!(shared.threads_total as usize, merged.len());
    assert_eq!(
        app.store
            .count_threads(&ThreadQuery {
                scope: AccountScope::All,
                view: MailboxView::SharedLabel(shared.id)
            })
            .unwrap() as usize,
        merged.len()
    );

    // `label:` search spans accounts in unified scope.
    let found = app.rows(
        AccountScope::All,
        MailboxView::Search("label:travel".into()),
    );
    assert_eq!(found.len(), merged.len());

    // Unlinking leaves the Gmail label and its threads alone.
    let after = app.service.unlink_shared_label(shared.id, app.b).unwrap();
    assert_eq!(after.links.len(), 1);
    assert_eq!(
        app.rows(AccountScope::All, MailboxView::SharedLabel(shared.id)),
        in_a
    );
    assert!(app.mock.label_named(OTHER, "Travel").is_some());
    assert!(app.pending(app.b).is_empty());
}

#[test]
fn a_shared_label_is_created_in_each_account_on_first_use() {
    let app = App::new(12);
    let (a, b) = (app.a, app.b);
    let shared = app
        .service
        .create_shared_label(
            &SharedLabelSpec {
                name: "Urgent".into(),
                color: LabelColor::from_background("#ff0066"),
            },
            &[a],
        )
        .unwrap();
    assert_eq!(shared.links.len(), 1);
    assert!(shared.label_in(a).unwrap().is_local());
    assert!(matches!(
        app.service.create_shared_label(
            &SharedLabelSpec {
                name: "urgent".into(),
                color: None
            },
            &[]
        ),
        Err(Error::Invalid(_))
    ));

    // Apply it to one thread in each account, all still offline.
    let ta = app.inbox(a)[0].clone();
    let tb = app.inbox(b)[0].clone();
    let receipt = app
        .service
        .apply(&MailAction::ModifySharedLabels {
            threads: vec![app.key(a, &ta), app.key(b, &tb)],
            add: vec![shared.id],
            remove: vec![],
        })
        .unwrap();
    assert_eq!(receipt.affected, 2);
    let linked = app.store.get_shared_label(shared.id).unwrap().unwrap();
    assert_eq!(linked.links.len(), 2, "account B was linked on first use");
    assert_eq!(linked.threads_total, 2);
    let merged = app.rows(AccountScope::All, MailboxView::SharedLabel(shared.id));
    assert_eq!(merged.len(), 2);
    assert!(merged.contains(&app.key(a, &ta)) && merged.contains(&app.key(b, &tb)));
    assert!(app.mock.label_named(EMAIL, "Urgent").is_none());

    // Online: each account gets its own Gmail label, the links follow.
    app.push(a);
    app.push(b);
    let la = app.mock.label_named(EMAIL, "Urgent").unwrap();
    let lb = app.mock.label_named(OTHER, "Urgent").unwrap();
    assert!(app.server_has(a, &ta, &la.id));
    assert!(app.server_has(b, &tb, &lb.id));
    let linked = app.store.get_shared_label(shared.id).unwrap().unwrap();
    assert_eq!(linked.label_in(a).unwrap().as_str(), la.id);
    assert_eq!(linked.label_in(b).unwrap().as_str(), lb.id);
    assert_eq!(
        app.rows(AccountScope::All, MailboxView::SharedLabel(shared.id))
            .len(),
        2
    );
    assert_eq!(
        app.rows(
            AccountScope::All,
            MailboxView::Search("label:urgent".into())
        )
        .len(),
        2
    );
    // The shared label's colour is local; Gmail got no colour.
    assert_eq!(la.color, None);

    // Undo removes the labels again, per account.
    app.service.undo(&receipt).unwrap();
    assert!(
        app.rows(AccountScope::All, MailboxView::SharedLabel(shared.id))
            .is_empty()
    );
    app.push(a);
    app.push(b);
    assert!(!app.server_has(a, &ta, &la.id));
    assert!(!app.server_has(b, &tb, &lb.id));

    // Removing through the shared label works the same way.
    app.service
        .apply(&MailAction::ModifySharedLabels {
            threads: vec![app.key(a, &ta), app.key(b, &tb)],
            add: vec![shared.id],
            remove: vec![],
        })
        .unwrap();
    app.service
        .apply(&MailAction::ModifySharedLabels {
            threads: vec![app.key(b, &tb)],
            add: vec![],
            remove: vec![shared.id],
        })
        .unwrap();
    app.push(a);
    app.push(b);
    assert!(app.server_has(a, &ta, &la.id));
    assert!(!app.server_has(b, &tb, &lb.id));
}

#[test]
fn shared_labels_can_be_promoted_renamed_recoloured_and_deleted() {
    let app = App::new(12);
    let (a, b) = (app.a, app.b);
    let work_a = app.label_named(a, "Work").unwrap();

    // Promote keeps name and colour and links the other account by name.
    let shared = app
        .service
        .promote_label_to_shared(a, &work_a.id, &[b])
        .unwrap();
    assert_eq!(shared.name, "Work");
    assert_eq!(shared.color.as_ref(), work_a.effective_color());
    assert_eq!(shared.links.len(), 2);
    assert_eq!(
        shared.label_in(b),
        Some(&app.label_named(b, "Work").unwrap().id)
    );
    // Promoting again is a no-op that returns the same shared label.
    assert_eq!(
        app.service
            .promote_label_to_shared(a, &work_a.id, &[])
            .unwrap()
            .id,
        shared.id
    );
    assert!(matches!(
        app.service
            .promote_label_to_shared(a, &LabelId::new("INBOX"), &[]),
        Err(Error::Invalid(_))
    ));

    // A second shared label, for ordering.
    let second = app
        .service
        .create_shared_label(
            &SharedLabelSpec {
                name: "Receipts".into(),
                color: None,
            },
            &[a, b],
        )
        .unwrap();
    assert!(
        !second.label_in(a).unwrap().is_local(),
        "existing labels are reused"
    );
    app.service
        .reorder_shared_labels(&[second.id, shared.id])
        .unwrap();
    let order: Vec<_> = app
        .store
        .list_shared_labels()
        .unwrap()
        .into_iter()
        .map(|s| (s.id, s.position))
        .collect();
    assert_eq!(order, vec![(second.id, 0), (shared.id, 1)]);

    // Rename renames the linked Gmail labels; a clash in one account is
    // skipped and that label stays linked under its old name.
    app.mock.create_label(OTHER, "Office");
    app.sync(b);
    let renamed = app
        .service
        .update_shared_label(
            shared.id,
            &SharedLabelSpec {
                name: "Office".into(),
                color: Some(color("#4a86e8", "#ffffff")),
            },
            true,
        )
        .unwrap();
    assert_eq!(renamed.name, "Office");
    assert_eq!(renamed.links.len(), 2);
    app.push(a);
    app.push(b);
    let server_a = app.mock.label_named(EMAIL, "Office").expect("renamed in A");
    assert_eq!(server_a.id, work_a.id.as_str());
    assert_eq!(server_a.color, Some(("#4a86e8".into(), "#ffffff".into())));
    let server_b = app.mock.label_named(OTHER, "Work").expect("kept in B");
    assert_eq!(server_b.color, Some(("#4a86e8".into(), "#ffffff".into())));
    // The shared name still finds both accounts' threads.
    let merged = app.rows(AccountScope::All, MailboxView::SharedLabel(shared.id));
    let by_name = app.rows(
        AccountScope::All,
        MailboxView::Search("label:office".into()),
    );
    assert!(!merged.is_empty());
    for key in &merged {
        assert!(by_name.contains(key), "{key:?} is found by the shared name");
    }

    // A colour outside Gmail's palette stays local even when pushing.
    app.service
        .update_shared_label(
            shared.id,
            &SharedLabelSpec {
                name: "Office".into(),
                color: LabelColor::from_background("#123456"),
            },
            true,
        )
        .unwrap();
    assert!(app.pending(a).is_empty() && app.pending(b).is_empty());

    // A label deleted in Gmail drops its link at the next sync.
    app.mock.delete_label(OTHER, &server_b.id);
    app.sync(b);
    let now = app.store.get_shared_label(shared.id).unwrap().unwrap();
    assert_eq!(now.links.len(), 1);
    assert!(now.includes_account(a));

    // Deleting keeps the Gmail labels by default...
    app.service.delete_shared_label(second.id, false).unwrap();
    assert!(app.store.get_shared_label(second.id).unwrap().is_none());
    assert!(app.label_named(a, "Receipts").is_some());
    assert!(app.pending(a).is_empty());
    // ...and removes them on request.
    app.service.delete_shared_label(shared.id, true).unwrap();
    assert!(app.label_named(a, "Office").is_none());
    app.push(a);
    assert!(app.mock.label_named(EMAIL, "Office").is_none());
    assert!(app.store.list_shared_labels().unwrap().is_empty());
}

#[test]
fn deleting_a_linked_label_or_its_account_drops_the_link() {
    let app = App::new(8);
    let (a, b) = (app.a, app.b);
    let shared = app
        .service
        .create_shared_label(
            &SharedLabelSpec {
                name: "Travel".into(),
                color: None,
            },
            &[a, b],
        )
        .unwrap();
    assert_eq!(shared.links.len(), 2);
    let label_a = shared.label_in(a).unwrap().clone();

    // An explicit link to a differently named label replaces the old link.
    let other = app.label_named(a, "Receipts").unwrap();
    let relinked = app
        .service
        .link_shared_label(shared.id, a, Some(&other.id))
        .unwrap();
    assert_eq!(relinked.label_in(a), Some(&other.id));
    // A label belongs to at most one shared label.
    let second = app
        .service
        .create_shared_label(
            &SharedLabelSpec {
                name: "Second".into(),
                color: None,
            },
            &[],
        )
        .unwrap();
    assert!(matches!(
        app.service.link_shared_label(second.id, a, Some(&other.id)),
        Err(Error::Invalid(_))
    ));
    app.service
        .link_shared_label(shared.id, a, Some(&label_a))
        .unwrap();

    drain(&app.rx);
    app.service.delete_label(a, &label_a).unwrap();
    assert!(
        drain(&app.rx)
            .iter()
            .any(|e| matches!(e, ServiceEvent::SharedLabelsChanged { .. }))
    );
    let now = app.store.get_shared_label(shared.id).unwrap().unwrap();
    assert!(!now.includes_account(a) && now.includes_account(b));

    app.service.remove_account(b).unwrap();
    let now = app.store.get_shared_label(shared.id).unwrap().unwrap();
    assert!(now.links.is_empty(), "the shared label itself stays");
}

// ---------------------------------------------------------------------------
// New mail
// ---------------------------------------------------------------------------

fn new_mail_ids(events: &[ServiceEvent]) -> Vec<MessageId> {
    events
        .iter()
        .filter_map(|e| match e {
            ServiceEvent::NewMail { message_ids, .. } => Some(message_ids.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

#[test]
fn new_mail_means_just_arrived_unread_and_not_mine_or_junk() {
    let rig = Rig::new(10);
    let engine = rig.engine();

    // Mail that is already there when the account is first synced is old
    // mail: no signal, even though much of it is unread.
    rig.mock.deliver(
        EMAIL,
        IncomingMail::new(sender(), "Before the first sync", "old"),
    );
    engine.sync_once().unwrap();
    assert!(new_mail_ids(&drain(&rig.rx)).is_empty());

    let label = rig.mock.create_label(EMAIL, "Filtered");
    let deliver = |subject: &str, labels: &[&str]| {
        rig.mock
            .deliver(
                EMAIL,
                IncomingMail::new(sender(), subject, "body").labels(labels),
            )
            .0
    };
    let inbox = deliver("Inbox", &["INBOX", "UNREAD"]);
    let filtered = deliver("Skipped the inbox", &[&label, "UNREAD"]);
    let promo = deliver("Sale", &["CATEGORY_PROMOTIONS", "UNREAD"]);
    let read = deliver("Already read elsewhere", &["INBOX"]);
    let sent = deliver("Sent from my phone", &["SENT", "UNREAD"]);
    let draft = deliver("A draft", &["DRAFT", "UNREAD"]);
    let spam = deliver("You won", &["SPAM", "UNREAD"]);
    let trash = deliver("Filtered to trash", &["TRASH", "UNREAD"]);

    engine.sync_once().unwrap();
    let mut got = new_mail_ids(&drain(&rig.rx));
    got.sort();
    let mut want = vec![
        MessageId::new(inbox.clone()),
        MessageId::new(filtered),
        MessageId::new(promo),
    ];
    want.sort();
    assert_eq!(got, want);
    for quiet in [read, sent, draft, spam, trash] {
        assert!(!got.contains(&MessageId::new(quiet)));
    }

    // A label change on known mail is not new mail, and nothing repeats.
    rig.mock.modify_message(EMAIL, &inbox, &["STARRED"], &[]);
    engine.sync_once().unwrap();
    assert!(new_mail_ids(&drain(&rig.rx)).is_empty());

    // A full resync after history expiry is a backfill, not arrival.
    deliver("During the gap", &["INBOX", "UNREAD"]);
    rig.mock.expire_history(EMAIL);
    engine.sync_once().unwrap();
    assert!(new_mail_ids(&drain(&rig.rx)).is_empty());

    // After the resync, arrivals are announced again.
    deliver("Arrives next", &["INBOX", "UNREAD"]);
    engine.sync_once().unwrap();
    assert_eq!(new_mail_ids(&drain(&rig.rx)).len(), 1);
}
