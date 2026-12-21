//! Accounts of another connection kind: the service builds their backend
//! through the registered `BackendProvider`, runs the same engine over it,
//! and listens for push where the backend offers it.
//!
//! The provider here is a stand-in for the IMAP one: its backend talks to
//! the mock Gmail server (the engine cannot tell), reports IMAP
//! capabilities, and has a push channel the test controls.

mod common;

use common::*;
use rumomail_core::account::{
    BackendProvider, Capabilities, Connection, ConnectionErrorKind, ConnectionFailure,
    ConnectionKind, ConnectionReport, ConnectionRequest, ConnectionStage, MailProvider,
};
use rumomail_core::backend::{
    HistoryPage, LabelSpec, ListThreadsRequest, MailBackend, MessageFormat, Profile, PushSignal,
    RemoteDraftRef, RemoteLabel, RemoteMessage, RemoteThread, SentMessage, ThreadIdPage,
    TokenStore,
};
use rumomail_core::filters::VacationSettings;
use rumomail_core::mutation::{LabelDelta, MailAction};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::syncpolicy::PollingPolicy;
use rumomail_core::{
    Account, AccountId, AttachmentId, CancelToken, DraftId, Error, HistoryId, LabelId, MessageId,
    Result, ServiceEvent, SyncPhase, ThreadId, ThreadKey,
};
use rumomail_gmail::http::Http;
use rumomail_gmail::mock::{IncomingMail, MemoryStore, MockGmail, SeedOptions};
use rumomail_gmail::{ClientOptions, GmailClient, GmailService, MemoryTokenStore, RetryPolicy};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);
const IMAP_EMAIL: &str = "jo@fastmail.example";

/// A backend with IMAP's capabilities and a push channel.
struct Wire {
    inner: Arc<GmailClient>,
    push: async_channel::Receiver<()>,
    closed: Arc<AtomicUsize>,
}

impl MailBackend for Wire {
    fn account_id(&self) -> AccountId {
        self.inner.account_id()
    }
    fn profile(&self) -> Result<Profile> {
        self.inner.profile()
    }
    fn list_labels(&self) -> Result<Vec<RemoteLabel>> {
        self.inner.list_labels()
    }
    fn create_label(&self, spec: &LabelSpec) -> Result<RemoteLabel> {
        self.inner.create_label(spec)
    }
    fn update_label(&self, id: &LabelId, spec: &LabelSpec) -> Result<RemoteLabel> {
        self.inner.update_label(id, spec)
    }
    fn delete_label(&self, id: &LabelId) -> Result<()> {
        self.inner.delete_label(id)
    }
    fn list_thread_ids(&self, request: &ListThreadsRequest) -> Result<ThreadIdPage> {
        self.inner.list_thread_ids(request)
    }
    fn get_threads(&self, ids: &[ThreadId], format: MessageFormat) -> Result<Vec<RemoteThread>> {
        self.inner.get_threads(ids, format)
    }
    fn get_messages(&self, ids: &[MessageId], format: MessageFormat) -> Result<Vec<RemoteMessage>> {
        self.inner.get_messages(ids, format)
    }
    fn history(&self, start: HistoryId, page_token: Option<&str>) -> Result<HistoryPage> {
        self.inner.history(start, page_token)
    }
    fn modify_threads(&self, ids: &[ThreadId], delta: &LabelDelta) -> Result<()> {
        self.inner.modify_threads(ids, delta)
    }
    fn modify_messages(&self, ids: &[MessageId], delta: &LabelDelta) -> Result<()> {
        self.inner.modify_messages(ids, delta)
    }
    fn trash_threads(&self, ids: &[ThreadId]) -> Result<()> {
        self.inner.trash_threads(ids)
    }
    fn untrash_threads(&self, ids: &[ThreadId]) -> Result<()> {
        self.inner.untrash_threads(ids)
    }
    fn send_message(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<SentMessage> {
        self.inner.send_message(rfc822, thread_id)
    }
    fn create_draft(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<RemoteDraftRef> {
        self.inner.create_draft(rfc822, thread_id)
    }
    fn update_draft(
        &self,
        id: &DraftId,
        rfc822: &[u8],
        thread_id: Option<&ThreadId>,
    ) -> Result<RemoteDraftRef> {
        self.inner.update_draft(id, rfc822, thread_id)
    }
    fn delete_draft(&self, id: &DraftId) -> Result<()> {
        self.inner.delete_draft(id)
    }
    fn send_draft(&self, id: &DraftId) -> Result<SentMessage> {
        self.inner.send_draft(id)
    }
    fn get_attachment(
        &self,
        message_id: &MessageId,
        attachment_id: &AttachmentId,
    ) -> Result<Vec<u8>> {
        self.inner.get_attachment(message_id, attachment_id)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::imap(MailProvider::Other)
    }

    fn wait_for_push(&self, timeout: Duration, cancel: &CancelToken) -> Result<PushSignal> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            cancel.check()?;
            match self.push.try_recv() {
                Ok(()) => return Ok(PushSignal::Changed),
                Err(async_channel::TryRecvError::Closed) => {
                    return Err(Error::Network("push connection closed".into()));
                }
                Err(async_channel::TryRecvError::Empty) => {}
            }
            if std::time::Instant::now() >= deadline {
                return Ok(PushSignal::Quiet);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn close(&self) {
        self.closed.fetch_add(1, Ordering::SeqCst);
    }
}

struct FakeImapProvider {
    mock_config: rumomail_core::config::GoogleConfig,
    tokens: Arc<MemoryTokenStore>,
    push: async_channel::Receiver<()>,
    /// The password the "server" accepts.
    accept: &'static str,
    stored: AtomicUsize,
    forgotten: AtomicUsize,
    opened: AtomicUsize,
    closed: Arc<AtomicUsize>,
    saw_cancel: AtomicBool,
}

impl BackendProvider for FakeImapProvider {
    fn kind(&self) -> ConnectionKind {
        ConnectionKind::ImapSmtp
    }

    fn capabilities(&self, account: &Account) -> Capabilities {
        Capabilities::of(&account.connection)
    }

    fn open(&self, account: &Account) -> Result<Arc<dyn MailBackend>> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(Wire {
            inner: Arc::new(GmailClient::new(
                account.id,
                &account.email,
                &self.mock_config,
                self.tokens.clone(),
                Http::new(),
                ClientOptions {
                    retry: RetryPolicy::none(),
                    ..ClientOptions::default()
                },
            )),
            push: self.push.clone(),
            closed: self.closed.clone(),
        }))
    }

    fn test_connection(
        &self,
        request: &ConnectionRequest,
        cancel: &CancelToken,
        on_stage: &mut dyn FnMut(ConnectionStage),
    ) -> ConnectionReport {
        self.saw_cancel
            .store(cancel.is_cancelled(), Ordering::SeqCst);
        on_stage(ConnectionStage::ImapConnect);
        let right = request
            .password
            .as_ref()
            .is_some_and(|p| p.expose() == self.accept);
        if !right {
            return ConnectionReport::failed(
                vec![ConnectionStage::ImapConnect],
                ConnectionFailure::new(
                    ConnectionStage::ImapLogin,
                    ConnectionErrorKind::WrongPassword,
                    "[AUTHENTICATIONFAILED] Invalid credentials",
                ),
            );
        }
        for stage in &ConnectionStage::ALL[1..] {
            on_stage(*stage);
        }
        ConnectionReport {
            passed: ConnectionStage::ALL.to_vec(),
            failure: None,
            server: None,
        }
    }

    fn store_credentials(&self, _request: &ConnectionRequest) -> Result<()> {
        self.stored.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn forget(&self, _account: &Account) -> Result<()> {
        self.forgotten.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn request(email: &str, password: &str) -> ConnectionRequest {
    let mut request = ConnectionRequest::with_password(email, password).unwrap();
    request.display_name = "Jo".into();
    request
}

#[test]
fn an_account_of_another_kind_runs_on_its_providers_backend() {
    let mock = MockGmail::start().unwrap();
    mock.seed_account(
        IMAP_EMAIL,
        "Jo",
        &SeedOptions {
            seed: 3,
            threads: 30,
            ..SeedOptions::default()
        },
    );
    mock.seed_account(
        EMAIL,
        NAME,
        &SeedOptions {
            seed: 4,
            threads: 5,
            ..SeedOptions::default()
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let mut config = app_config(&mock, dir.path());
    // Polls are minutes apart: only push (or an explicit sync) brings mail.
    config.sync.polling = PollingPolicy {
        active_secs: 300,
        recent_secs: 300,
        idle_secs: 300,
        max_idle_secs: 600,
        push_reconcile_secs: 600,
        ..PollingPolicy::default()
    };
    let store = Arc::new(MemoryStore::new());
    // The stand-in backend authenticates against the mock with a token.
    let wire_tokens = Arc::new(MemoryTokenStore::new());
    wire_tokens
        .save(IMAP_EMAIL, &mock.issue_tokens(IMAP_EMAIL))
        .unwrap();
    let (push_tx, push_rx) = async_channel::unbounded();
    let provider = Arc::new(FakeImapProvider {
        mock_config: mock.google_config(),
        tokens: wire_tokens,
        push: push_rx,
        accept: "abcdefghijklmnop",
        stored: AtomicUsize::new(0),
        forgotten: AtomicUsize::new(0),
        opened: AtomicUsize::new(0),
        closed: Arc::new(AtomicUsize::new(0)),
        saw_cancel: AtomicBool::new(true),
    });
    let service_tokens = Arc::new(MemoryTokenStore::new());
    let service = GmailService::new(store.clone(), config, service_tokens.clone());

    // Without a provider the kind is unsupported, and says so.
    let cancel = CancelToken::new();
    assert!(matches!(
        service.test_connection(1, &request(IMAP_EMAIL, "abcd efgh ijkl mnop"), &cancel),
        Err(Error::Unsupported(_))
    ));
    let service = service.with_provider(provider.clone());
    service.set_tuning(fast_tuning());
    let rx = service.subscribe();
    service.start().unwrap();

    // A request that cannot be tried at all is an error, not a report.
    let mut invalid = request(IMAP_EMAIL, "abcd efgh ijkl mnop");
    invalid.email = "not an address".into();
    assert!(matches!(
        service.test_connection(2, &invalid, &cancel),
        Err(Error::Invalid(_))
    ));

    // A wrong password: reported, announced, nothing stored.
    let outcome = service
        .connect_account(7, &request(IMAP_EMAIL, "wrong wrong wrong wr"), &cancel)
        .unwrap();
    assert!(!outcome.report.ok() && outcome.account.is_none());
    let failure = outcome.report.failure.clone().unwrap();
    assert_eq!(failure.stage, ConnectionStage::ImapLogin);
    assert_eq!(failure.kind, ConnectionErrorKind::WrongPassword);
    assert!(store.list_accounts().unwrap().is_empty());
    assert_eq!(provider.stored.load(Ordering::SeqCst), 0);
    assert!(!provider.saw_cancel.load(Ordering::SeqCst));
    let events = drain(&rx);
    assert!(events.iter().any(|e| matches!(
        e,
        ServiceEvent::ConnectionTestProgress {
            test_id: 7,
            stage: ConnectionStage::ImapConnect
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        ServiceEvent::ConnectionTestFinished { test_id: 7, report } if !report.ok()
    )));
    // Nothing in any event carries the password.
    let dump = format!("{events:?}");
    assert!(!dump.contains("wrong wrong") && !dump.contains("wrongwrong"));

    // The right one: every stage passes, the credential is stored, the
    // account exists and syncs through the provider's backend.
    let outcome = service
        .connect_account(8, &request(IMAP_EMAIL, "abcd efgh ijkl mnop"), &cancel)
        .unwrap();
    assert!(outcome.report.ok());
    let account = outcome.account.expect("the account was added");
    assert_eq!(account.email, IMAP_EMAIL);
    assert_eq!(account.display_name, "Jo");
    assert_eq!(account.connection.kind(), ConnectionKind::ImapSmtp);
    assert!(matches!(account.connection, Connection::ImapSmtp { .. }));
    assert_eq!(provider.stored.load(Ordering::SeqCst), 1);
    let events = drain(&rx);
    let stages: Vec<ConnectionStage> = events
        .iter()
        .filter_map(|e| match e {
            ServiceEvent::ConnectionTestProgress { test_id: 8, stage } => Some(*stage),
            _ => None,
        })
        .collect();
    assert_eq!(stages, ConnectionStage::ALL.to_vec());
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServiceEvent::AccountsChanged))
    );
    assert!(format!("{events:?}").find("abcdefghijklmnop").is_none());
    let id = account.id;
    assert!(
        wait_until(Duration::from_secs(40), || {
            store.sync_state(id).unwrap().initial_sync_done
                && service.sync_status(id).phase == SyncPhase::Idle
        }),
        "{:?}",
        service.sync_status(id)
    );
    assert_eq!(provider.opened.load(Ordering::SeqCst), 1);
    assert_eq!(
        thread_ids(store.as_ref(), id, "INBOX"),
        mock.thread_ids(IMAP_EMAIL, "INBOX")
    );
    assert!(
        service_tokens.load(IMAP_EMAIL).unwrap().is_none(),
        "no OAuth tokens are involved"
    );

    // What the account can do follows from its kind.
    let capabilities = service.account_capabilities(id).unwrap();
    assert_eq!(capabilities.kind, ConnectionKind::ImapSmtp);
    assert!(!capabilities.server_filters && !capabilities.vacation_responder);
    assert!(matches!(
        service.set_vacation(id, &VacationSettings::default()),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        service.refresh_mail_settings(id),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        service.begin_reauthorize(id),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(service.client(id), Err(Error::Unsupported(_))));
    // Blocking still works: the local rule, no server filter.
    let blocked = service.block_sender(id, "noise@spam.example").unwrap();
    assert!(!blocked.server_filter);

    // Push: the server announces a change and the mail is here at once,
    // although the next poll is minutes away.
    assert!(wait_until(WAIT, || service.sync_status(id).push_connected));
    let polls = mock.request_count("/history");
    let (message, thread) = mock.deliver(
        IMAP_EMAIL,
        IncomingMail::new(sender(), "Pushed to you", "No polling needed"),
    );
    let message = MessageId::new(message);
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        store.get_message(id, &message).unwrap().is_none(),
        "nothing polls in the meantime"
    );
    assert_eq!(mock.request_count("/history"), polls);
    push_tx.send_blocking(()).unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        store.get_message(id, &message).unwrap().is_some()
    }));
    assert!(service.sync_status(id).push_connected);
    assert!(drain(&rx).iter().any(|e| matches!(
        e,
        ServiceEvent::NewMail { account_id, message_ids } if *account_id == id && message_ids.contains(&message)
    )));
    // Actions go out through the same backend.
    service
        .apply(&MailAction::Archive {
            threads: vec![ThreadKey::new(id, thread.as_str())],
        })
        .unwrap();
    assert!(wait_until(WAIT, || {
        mock.thread(IMAP_EMAIL, &thread)
            .iter()
            .all(|m| !m.has_label("INBOX"))
    }));
    // Opening a thread fetches its body through it too.
    let detail = service
        .load_thread(&ThreadKey::new(id, thread.as_str()))
        .unwrap();
    assert!(detail.messages.iter().all(|m| m.body.is_some()));

    // The same address cannot be added twice under different kinds.
    store
        .insert_account(&rumomail_core::NewAccount::gmail_api(EMAIL, NAME))
        .unwrap();
    assert!(matches!(
        service.connect_account(9, &request(EMAIL, "abcd efgh ijkl mnop"), &cancel),
        Err(Error::Invalid(_))
    ));

    // "Change password": tested again, credential replaced, worker
    // restarted on a fresh backend; a failing test changes nothing.
    let failed = service
        .update_connection(id, 10, &request(IMAP_EMAIL, "nope nope nope nope"), &cancel)
        .unwrap();
    assert!(!failed.report.ok() && failed.account.is_none());
    assert_eq!(provider.stored.load(Ordering::SeqCst), 1);
    assert!(matches!(
        service.update_connection(
            id,
            11,
            &request("other@fastmail.example", "abcd efgh ijkl mnop"),
            &cancel
        ),
        Err(Error::Invalid(_))
    ));
    let updated = service
        .update_connection(id, 12, &request(IMAP_EMAIL, "abcd efgh ijkl mnop"), &cancel)
        .unwrap();
    assert_eq!(updated.account.unwrap().id, id);
    assert_eq!(provider.stored.load(Ordering::SeqCst), 2);
    assert_eq!(store.list_accounts().unwrap().len(), 2);
    assert!(wait_until(WAIT, || provider.opened.load(Ordering::SeqCst) == 2));
    assert!(provider.closed.load(Ordering::SeqCst) >= 1);
    assert!(wait_until(WAIT, || service.sync_status(id).phase == SyncPhase::Idle));

    // Removing the account deletes its credential through the provider.
    service.remove_account(id).unwrap();
    assert_eq!(provider.forgotten.load(Ordering::SeqCst), 1);
    assert!(store.get_account(id).unwrap().is_none());
    service.shutdown();
    mock.shutdown();
}
