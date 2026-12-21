//! Sender identities of a Gmail API account against the mock server: the
//! send-as aliases are imported (with only the grant every RumoMail build has
//! asked for), a reply starts from the alias the mail was addressed to and
//! goes out with its From and Reply-To, reply-all leaves out every alias,
//! and an address the account can no longer send as fails the send loudly.

mod common;

use common::*;
use rumomail_core::backend::TokenStore;
use rumomail_core::identity::{Identity, IdentitySource};
use rumomail_core::mutation::MutationState;
use rumomail_core::query::AccountScope;
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{Account, Address, ComposeMode, NewAccount, ServiceEvent, ThreadKey};
use rumomail_gmail::mock::{IncomingMail, MemoryStore, MockGmail, SeedOptions};
use rumomail_gmail::{GmailService, MemoryTokenStore};
use std::sync::Arc;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);
const SALES: &str = "sales@example.com";

struct App {
    mock: MockGmail,
    store: Arc<MemoryStore>,
    service: GmailService,
    account: Account,
    rx: async_channel::Receiver<ServiceEvent>,
    _dir: tempfile::TempDir,
}

impl App {
    /// A synced account whose mailbox has the Sales alias (with its own
    /// Reply-To) and a pending one. `legacy`: the grant of a build before
    /// `gmail.settings.basic` was requested.
    fn start(legacy: bool) -> App {
        let mock = MockGmail::start().unwrap();
        mock.seed_account(
            EMAIL,
            NAME,
            &SeedOptions {
                seed: 3,
                threads: 4,
                ..SeedOptions::default()
            },
        );
        mock.add_send_as(
            EMAIL,
            SALES,
            "Alex (Sales)",
            "team@example.com",
            false,
            false,
        );
        mock.add_send_as(EMAIL, "unverified@else.example", "", "", false, true);
        let dir = tempfile::tempdir().unwrap();
        let config = app_config(&mock, dir.path());
        let store = Arc::new(MemoryStore::new());
        let account = store
            .insert_account(&NewAccount::gmail_api(EMAIL, NAME))
            .unwrap();
        let tokens = Arc::new(MemoryTokenStore::new());
        let granted = if legacy {
            mock.issue_legacy_tokens(EMAIL)
        } else {
            mock.issue_tokens(EMAIL)
        };
        tokens.save(EMAIL, &granted).unwrap();
        let service = GmailService::new(store.clone(), config, tokens);
        service.set_tuning(fast_tuning());
        service.set_draft_upload_delay(Duration::from_millis(40));
        let rx = service.subscribe();
        service.start().unwrap();
        App {
            mock,
            store,
            service,
            account,
            rx,
            _dir: dir,
        }
    }

    fn identities(&self) -> Vec<Identity> {
        self.store
            .list_identities(AccountScope::One(self.account.id))
            .unwrap()
    }

    fn wait_for_alias(&self) {
        assert!(
            wait_until(WAIT, || self.identities().iter().any(|i| i.email == SALES)),
            "the send-as aliases were not imported: {:?}",
            self.identities()
        );
    }

    fn receive(&self, mail: IncomingMail) -> (rumomail_core::MessageId, String) {
        let (message, thread) = self.mock.deliver(EMAIL, mail);
        let id = rumomail_core::MessageId::new(message);
        self.service.sync_now(None);
        assert!(wait_until(WAIT, || self
            .store
            .get_message(self.account.id, &id)
            .unwrap()
            .is_some()));
        (id, thread)
    }

    fn sent(&self, subject: &str) -> Option<rumomail_gmail::mock::MessageSnapshot> {
        self.mock
            .messages(EMAIL)
            .into_iter()
            .find(|m| m.has_label("SENT") && m.subject == subject)
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.service.shutdown();
        self.mock.shutdown();
    }
}

#[test]
fn send_as_aliases_are_imported_after_sync_and_on_refresh() {
    // The grant of an older build is enough: sendAs.list needs gmail.modify.
    let app = App::start(true);
    app.wait_for_alias();
    let list = app.identities();
    let emails: Vec<&str> = list.iter().map(|i| i.email.as_str()).collect();
    assert_eq!(emails, [EMAIL, SALES, "unverified@else.example"]);
    assert_eq!(
        list[0].source,
        IdentitySource::Gmail,
        "Gmail lists the primary"
    );
    assert!(list[0].is_default);
    let sales = &list[1];
    assert_eq!(sales.source, IdentitySource::Gmail);
    assert_eq!(sales.name, "Alex (Sales)");
    assert_eq!(sales.reply_to.as_deref(), Some("team@example.com"));
    assert!(sales.verified);
    assert!(!list[2].verified, "pending verification is shown as such");
    assert!(
        drain(&app.rx)
            .iter()
            .any(|e| matches!(e, ServiceEvent::AccountsChanged))
    );
    // A change in Gmail arrives with the next refresh, the default too.
    app.mock
        .add_send_as(EMAIL, "hello@example.com", "Hello", "", true, false);
    app.service.refresh_identities(app.account.id).unwrap();
    let list = app.identities();
    let default: Vec<&str> = list
        .iter()
        .filter(|i| i.is_default)
        .map(|i| i.email.as_str())
        .collect();
    assert_eq!(default, ["hello@example.com"]);
    // Manual identities live next to them and survive refreshes.
    app.service
        .save_identity(&Identity::manual(app.account.id, "me@own.example", "Own"))
        .unwrap();
    app.mock.clear_send_as(EMAIL);
    app.service.refresh_identities(app.account.id).unwrap();
    let emails: Vec<String> = app.identities().into_iter().map(|i| i.email).collect();
    assert_eq!(emails, [EMAIL, "me@own.example"]);
    // New mail starts from the account's default identity.
    app.service
        .set_default_identity(app.account.id, Some("me@own.example"))
        .unwrap();
    let draft = app.service.new_draft(app.account.id).unwrap();
    assert_eq!(draft.from.unwrap().email, "me@own.example");
}

#[test]
fn a_reply_to_the_alias_is_sent_as_the_alias_and_reply_all_leaves_out_every_alias() {
    let app = App::start(false);
    app.wait_for_alias();
    let (message, thread) = app.receive(
        IncomingMail::new(
            Address::new("Priya Raman", "priya.raman@northwind.example"),
            "Quote for Q3",
            "Could you send a quote?",
        )
        .to(Address::bare("Sales@Example.com"))
        .cc(Address::bare(EMAIL))
        .cc(Address::bare("dana@northwind.example")),
    );
    let key = ThreadKey::new(app.account.id, thread.as_str());
    let mut draft = app
        .service
        .new_reply(&key, &message, ComposeMode::ReplyAll)
        .unwrap();
    assert_eq!(draft.account_id, app.account.id);
    let from = draft
        .from
        .clone()
        .expect("the reply remembers its identity");
    assert_eq!(from.email, SALES);
    assert_eq!(from.name.as_deref(), Some("Alex (Sales)"));
    assert_eq!(draft.reply_to.as_ref().unwrap().email, "team@example.com");
    assert_eq!(
        draft.to,
        vec![Address::new("Priya Raman", "priya.raman@northwind.example")]
    );
    assert_eq!(draft.cc, vec![Address::bare("dana@northwind.example")]);
    draft.body = format!("Here it is.\n{}", draft.body);
    app.service.send_draft(&draft).unwrap();
    assert!(wait_until(WAIT, || app.sent("Re: Quote for Q3").is_some()));
    let sent = app.sent("Re: Quote for Q3").unwrap();
    assert_eq!(sent.from.email, SALES, "Gmail kept the alias as From");
    assert_eq!(sent.from.name.as_deref(), Some("Alex (Sales)"));
    assert_eq!(sent.reply_to, vec![Address::bare("team@example.com")]);
    assert_eq!(sent.thread_id, thread);
}

#[test]
fn an_address_the_account_can_no_longer_send_as_fails_the_send_clearly() {
    let app = App::start(false);
    app.wait_for_alias();
    let mut draft = app.service.new_draft(app.account.id).unwrap();
    draft.set_identity(Some(Address::new("Alex (Sales)", SALES)), None);
    draft.to = vec![Address::bare("priya.raman@northwind.example")];
    draft.subject = "Gone alias".into();
    app.service.save_draft(&draft).unwrap();
    // The alias is removed in Gmail before the message goes out.
    app.mock.clear_send_as(EMAIL);
    app.service.refresh_identities(app.account.id).unwrap();
    app.service.send_draft(&draft).unwrap();
    assert!(
        wait_until(WAIT, || {
            app.store
                .list_mutations(AccountScope::All)
                .unwrap()
                .iter()
                .any(|m| m.state == MutationState::Failed)
        }),
        "the send was not marked failed"
    );
    let failed = app
        .store
        .list_mutations(AccountScope::All)
        .unwrap()
        .into_iter()
        .find(|m| m.state == MutationState::Failed)
        .unwrap();
    let error = failed.last_error.unwrap_or_default();
    assert!(error.contains("no longer an address"), "{error}");
    assert!(
        app.sent("Gone alias").is_none(),
        "nothing was sent as someone else"
    );
}
