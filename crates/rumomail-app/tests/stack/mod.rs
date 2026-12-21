//! The real service stack for end-to-end tests: SQLite store on disk, the
//! Gmail service with its OAuth flow, sync engine and outbox, the platform
//! pipeline and the MCP runtime, all against the in-process mock Gmail
//! server. Only the macOS services (clipboard, notch, notifications, widget)
//! are recording fakes; everything else is production code.
#![allow(dead_code)]

use rumomail_app::integration::backend::{Backend, BackendParts, sign_in};
use rumomail_app::integration::pipeline::PlatformDeps;
use rumomail_core::config::{AppConfig, Paths};
use rumomail_core::event::{EventBus, ServiceEvent};
use rumomail_core::platform::PlatformEvent;
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{Account, AccountId, Address, ThreadId, ThreadKey, ThreadSummary};
use rumomail_gmail::FileTokenStore;
use rumomail_gmail::mock::{MockGmail, SeedOptions};
use rumomail_gmail::sync::EngineTuning;
use rumomail_platform::fake::{FakeClipboard, FakeNotch, FakeNotifier, FakeWidgetWriter};
use rumomail_platform::otp::Extractor;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const WORK: &str = "alex@northwind.example";
pub const HOME: &str = "alex.morgan@example.com";
pub const WAIT: Duration = Duration::from_secs(20);

pub fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

pub fn drain<T>(rx: &async_channel::Receiver<T>) -> Vec<T> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

/// Wait for an event matching `pick`; everything seen is appended to `seen`.
pub fn wait_for<T: Clone, R>(
    rx: &async_channel::Receiver<T>,
    seen: &mut Vec<T>,
    mut pick: impl FnMut(&T) -> Option<R>,
) -> Option<R> {
    let deadline = Instant::now() + WAIT;
    loop {
        while let Ok(event) = rx.try_recv() {
            seen.push(event.clone());
            if let Some(found) = pick(&event) {
                return Some(found);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn sender() -> Address {
    Address::new("Priya Raman", "priya.raman@northwind.example")
}

/// The recording fakes behind a [`Stack`]'s platform pipeline.
pub struct Fakes {
    pub clipboard: Arc<FakeClipboard>,
    pub notch: Arc<FakeNotch>,
    pub notifier: Arc<FakeNotifier>,
    pub widget: Arc<FakeWidgetWriter>,
    pub events: Arc<EventBus<PlatformEvent>>,
}

pub struct Stack {
    pub mock: Arc<MockGmail>,
    pub backend: Backend,
    pub fakes: Fakes,
}

impl Stack {
    /// A mock server with the two standard mailboxes (`threads` generated
    /// conversations each; 0 = empty mailboxes).
    pub fn mock(threads: usize) -> Arc<MockGmail> {
        let mock = MockGmail::start().expect("mock server");
        for (index, (email, name)) in [(HOME, "Alex Morgan"), (WORK, "Alex Morgan (Northwind)")]
            .into_iter()
            .enumerate()
        {
            if threads == 0 {
                mock.add_account(email, name);
            } else {
                mock.seed_account(
                    email,
                    name,
                    &SeedOptions {
                        seed: 7 + index as u64 * 101,
                        threads,
                        ..SeedOptions::default()
                    },
                );
            }
        }
        Arc::new(mock)
    }

    /// Open the stack on `dir` against `mock`. Opening the same directory
    /// again is a restart: the cache, the outbox and the tokens are kept.
    pub fn open(mock: &Arc<MockGmail>, dir: &Path, tweak: impl FnOnce(&mut AppConfig)) -> Stack {
        Self::open_trusting(mock, rumomail_imap::TrustRoots::Public, dir, tweak)
    }

    /// As [`Stack::open`], with IMAP / SMTP connections additionally
    /// trusting `trust` (a mock IMAP server's throw-away CA). The secret
    /// store (app passwords) is a file in `dir`, so it survives a restart.
    pub fn open_trusting(
        mock: &Arc<MockGmail>,
        trust: rumomail_imap::TrustRoots,
        dir: &Path,
        tweak: impl FnOnce(&mut AppConfig),
    ) -> Stack {
        let mut config = AppConfig {
            paths: Paths::at(dir),
            ..AppConfig::default()
        };
        mock.configure(&mut config);
        config.sync.poll_interval_secs = 1;
        config.sync.polling = rumomail_core::syncpolicy::PollingPolicy {
            active_secs: 1,
            recent_secs: 1,
            idle_secs: 1,
            max_idle_secs: 1,
            ..Default::default()
        };
        config.sync.undo_send_secs = 0;
        // The Canvas opens its engine at start and may begin a briefing at
        // once with whatever Roder is installed: off unless a test turns it
        // on with the scripted fake Roder (`tests/e2e_canvas.rs`).
        config.canvas.enabled = false;
        tweak(&mut config);

        let events = Arc::new(EventBus::new());
        let fakes = Fakes {
            clipboard: Arc::new(FakeClipboard::new()),
            notch: Arc::new(FakeNotch::new()),
            notifier: Arc::new(FakeNotifier::with_authorization(
                rumomail_core::notify::NotificationAuthorization::Authorized,
            )),
            widget: Arc::new(FakeWidgetWriter::new()),
            events: events.clone(),
        };
        let parts = BackendParts {
            tokens: Arc::new(FileTokenStore::new(config.paths.tokens_file())),
            secrets: Arc::new(rumomail_imap::FileSecretStore::new(
                config.paths.secrets_file(),
            )),
            imap_trust: trust,
            platform: PlatformDeps {
                scanner: Arc::new(Extractor::new()),
                clipboard: fakes.clipboard.clone(),
                notch: fakes.notch.clone(),
                notifier: fakes.notifier.clone(),
                widget: Some(fakes.widget.clone()),
                events,
                #[cfg(unix)]
                termination: None,
            },
        };
        let backend = Backend::open(config, parts).expect("backend opens");
        backend.service.set_tuning(EngineTuning {
            backoff_base: Duration::from_millis(40),
            backoff_max: Duration::from_millis(400),
            max_attempts: 4,
            ..EngineTuning::default()
        });
        backend
            .service
            .set_draft_upload_delay(Duration::from_millis(60));
        Stack {
            mock: mock.clone(),
            backend,
            fakes,
        }
    }

    pub fn service(&self) -> &rumomail_gmail::GmailService {
        &self.backend.service
    }

    pub fn store(&self) -> &dyn MailStore {
        self.backend.store.as_ref()
    }

    /// Sign `email` in through the real OAuth flow (the mock plays the
    /// browser).
    pub fn sign_in(&self, email: &str) -> Account {
        sign_in(&self.backend.service, &self.mock, email).expect("sign-in")
    }

    /// One full sync cycle on this thread.
    pub fn sync(&self, account: AccountId) {
        self.backend
            .service
            .sync_blocking(account)
            .expect("sync cycle");
    }

    /// Push the outbox on this thread.
    pub fn flush(&self, account: AccountId) {
        self.backend
            .service
            .flush_outbox_blocking(account)
            .expect("outbox flush");
    }

    pub fn outbox_len(&self, account: AccountId) -> usize {
        self.store()
            .list_mutations(AccountScope::One(account))
            .unwrap()
            .len()
    }

    pub fn list(&self, scope: AccountScope, view: MailboxView) -> Vec<ThreadSummary> {
        let query = ThreadQuery::new(scope, view);
        let mut rows = Vec::new();
        let mut page = self
            .store()
            .list_threads(&query, &PageRequest::top(200))
            .unwrap();
        loop {
            rows.extend(page.threads);
            match page.next {
                Some(cursor) => {
                    page = self
                        .store()
                        .list_threads(&query, &PageRequest::after(cursor, 200))
                        .unwrap()
                }
                None => return rows,
            }
        }
    }

    pub fn label_ids(&self, account: AccountId, label: &str) -> Vec<String> {
        self.list(AccountScope::One(account), MailboxView::label(label))
            .into_iter()
            .map(|t| t.key.thread_id.as_str().to_owned())
            .collect()
    }

    pub fn key(&self, account: AccountId, thread: &str) -> ThreadKey {
        ThreadKey::new(account, ThreadId::new(thread))
    }

    pub fn events(&self) -> async_channel::Receiver<ServiceEvent> {
        self.backend.service.subscribe()
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        self.backend.shutdown();
    }
}
