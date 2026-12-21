//! End-to-end: sender identities on the app's real service stack (SQLite
//! store, the Gmail service and the outbox shared by Gmail and IMAP)
//! against the mock Gmail API and the mock IMAP/SMTP server.
//!
//! Gmail "Send mail as" aliases are imported on sync, a reply to mail sent
//! to an alias goes out as the alias with its Reply-To, and an alias counts
//! as the user (Waiting, contacts). An IMAP account sends a manual identity
//! through its own SMTP server; a server that refuses it fails the send
//! with the server's words.

mod stack;

use rumomail_core::Address;
use rumomail_core::config::AppConfig;
use rumomail_core::identity::{Identity, IdentitySource};
use rumomail_core::model::ComposeMode;
use rumomail_core::mutation::MutationState;
use rumomail_core::query::{AccountScope, MailboxView};
use rumomail_core::service::MailService;
use rumomail_core::{Account, CancelToken};
use rumomail_gmail::mock::IncomingMail;
use rumomail_imap::mock::{MockAction, MockMail, MockServer};
use stack::{HOME, Stack, WAIT, wait_until};
use std::path::Path;

const SALES: &str = "sales@example.com";

#[test]
fn a_gmail_alias_is_imported_replied_from_and_counts_as_me() {
    let mock = Stack::mock(0);
    mock.add_send_as(
        HOME,
        SALES,
        "Alex (Sales)",
        "team@example.com",
        false,
        false,
    );
    let dir = tempfile::tempdir().unwrap();
    let app = Stack::open(&mock, dir.path(), |_| {});
    let account = app.sign_in(HOME);
    let id = account.id;
    app.sync(id);
    assert!(
        wait_until(WAIT, || app
            .store()
            .list_identities(AccountScope::One(id))
            .unwrap()
            .iter()
            .any(|i| i.email == SALES)),
        "the alias was imported on sync"
    );
    let identities = app.store().list_identities(AccountScope::One(id)).unwrap();
    let sales = identities.iter().find(|i| i.email == SALES).unwrap();
    assert_eq!(sales.source, IdentitySource::Gmail);
    assert!(!sales.is_editable(), "Gmail's aliases are changed in Gmail");

    // Mail to the alias: the reply starts from it.
    let (message, thread) = mock.deliver(
        HOME,
        IncomingMail::new(
            Address::new("Priya Raman", "priya@northwind.example"),
            "Pricing",
            "What does the team plan cost?",
        )
        .to(Address::bare(SALES)),
    );
    app.sync(id);
    let key = app.key(id, &thread);
    let mut reply = app
        .service()
        .new_reply(
            &key,
            &rumomail_core::MessageId::new(message),
            ComposeMode::Reply,
        )
        .unwrap();
    assert_eq!(reply.from.as_ref().unwrap().email, SALES);
    assert_eq!(reply.reply_to.as_ref().unwrap().email, "team@example.com");
    reply.body = format!("It is $8 a seat.\n{}", reply.body);
    app.service().save_draft(&reply).unwrap();
    app.service().send_draft(&reply).unwrap();
    app.flush(id);
    assert!(wait_until(WAIT, || mock
        .messages(HOME)
        .iter()
        .any(|m| m.has_label("SENT") && m.subject == "Re: Pricing")));
    let sent = mock
        .messages(HOME)
        .into_iter()
        .find(|m| m.has_label("SENT") && m.subject == "Re: Pricing")
        .unwrap();
    assert_eq!(sent.from.email, SALES);
    assert_eq!(sent.reply_to, vec![Address::bare("team@example.com")]);
    assert_eq!(sent.thread_id, thread);

    // The conversation the alias answered last is not "Waiting" on the
    // user, and the alias is not a contact.
    app.sync(id);
    assert!(wait_until(WAIT, || app.outbox_len(id) == 0));
    let waiting = app.list(
        AccountScope::One(id),
        MailboxView::Waiting { older_than_days: 0 },
    );
    assert!(
        waiting.iter().any(|t| t.subject.contains("Pricing")),
        "the user (as the alias) answered last: waiting for Priya"
    );
    let contacts = app
        .store()
        .list_contacts(&rumomail_core::contacts::ContactQuery::top(
            AccountScope::All,
            100,
        ))
        .unwrap();
    assert!(
        contacts.iter().all(|c| c.email != SALES),
        "an alias is never a contact"
    );
}

fn open_imap(imap: &MockServer, dir: &Path, tweak: impl FnOnce(&mut AppConfig)) -> Stack {
    let gmail = Stack::mock(0);
    Stack::open_trusting(&gmail, imap.trust(), dir, tweak)
}

fn connect(app: &Stack, imap: &MockServer) -> Account {
    let outcome = app
        .service()
        .connect_account(1, &imap.request(), &CancelToken::new())
        .expect("connect_account");
    assert!(outcome.report.ok(), "{:?}", outcome.report.failure);
    outcome.account.expect("the account row")
}

#[test]
fn an_imap_identity_is_sent_through_the_account_smtp_server_and_a_refusal_is_reported() {
    let imap = MockServer::gmail();
    imap.deliver(&MockMail::new(
        ("Grace", "grace@example.org"),
        "ada@gmail.com",
        "Hello",
        "Hi",
    ));
    let dir = tempfile::tempdir().unwrap();
    let app = open_imap(&imap, dir.path(), |_| {});
    let account = connect(&app, &imap);
    let id = account.id;
    app.sync(id);
    app.backend.start().unwrap();

    let mut lab = Identity::manual(id, "ada@lab.example", "Ada (Lab)");
    lab.reply_to = Some("desk@lab.example".into());
    app.service().save_identity(&lab).unwrap();

    let mut draft = app.service().new_draft(id).unwrap();
    assert_eq!(
        draft.from.as_ref().map(|a| a.email.as_str()),
        Some(account.email.as_str()),
        "new mail starts from the account's default identity"
    );
    draft.set_identity(
        Some(Address::new("Ada (Lab)", "ada@lab.example")),
        Some(Address::bare("desk@lab.example")),
    );
    draft.to = vec![Address::bare("kenji@studio.example")];
    draft.subject = "Samples".into();
    draft.body = "They are ready.".into();
    app.service().save_draft(&draft).unwrap();
    app.service().send_draft(&draft).unwrap();
    assert!(wait_until(WAIT, || imap.sent().len() == 1));
    let sent = &imap.sent()[0];
    assert_eq!(
        sent.from, account.email,
        "the envelope sender stays the signed-in account"
    );
    let text = String::from_utf8_lossy(&sent.data).into_owned();
    assert!(
        text.contains("From: \"Ada (Lab)\" <ada@lab.example>")
            || text.contains("From: Ada (Lab) <ada@lab.example>"),
        "{text}"
    );
    assert!(text.contains("Reply-To: <desk@lab.example>"), "{text}");

    // A server that refuses to send as the identity: the send fails and
    // says why, nothing is retried for ever.
    imap.smtp_fail_next(
        "BODY",
        100,
        MockAction::Reply("553 5.7.1 Sender address rejected: not owned by user".into()),
    );
    let mut second = app.service().new_draft(id).unwrap();
    second.set_identity(Some(Address::new("Ada (Lab)", "ada@lab.example")), None);
    second.to = vec![Address::bare("kenji@studio.example")];
    second.subject = "Refused".into();
    second.body = "…".into();
    app.service().save_draft(&second).unwrap();
    app.service().send_draft(&second).unwrap();
    assert!(
        wait_until(WAIT, || app
            .store()
            .list_mutations(AccountScope::One(id))
            .unwrap()
            .iter()
            .any(|m| m.state == MutationState::Failed)),
        "the refused send is marked failed"
    );
    let failed = app
        .store()
        .list_mutations(AccountScope::One(id))
        .unwrap()
        .into_iter()
        .find(|m| m.state == MutationState::Failed)
        .unwrap();
    let error = failed.last_error.unwrap_or_default();
    assert!(error.contains("not owned by user"), "{error}");
}
