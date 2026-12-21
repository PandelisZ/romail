//! Shared fixtures: a mock Gmail server, an in-memory store, and the real
//! client / sync engine / service wired to them.
#![allow(dead_code)]

use rumomail_core::backend::TokenStore;
use rumomail_core::config::{AppConfig, Paths, SyncConfig};
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::store::MailStore;
use rumomail_core::{
    Account, AccountId, Address, EventBus, NewAccount, ServiceEvent, ThreadSummary,
};
use rumomail_gmail::http::Http;
use rumomail_gmail::mock::{MemoryStore, MockGmail, SeedOptions};
use rumomail_gmail::sync::{EngineTuning, SyncEngine};
use rumomail_gmail::{ClientOptions, GmailClient, MemoryTokenStore, RetryPolicy};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const EMAIL: &str = "alex.morgan@example.com";
pub const NAME: &str = "Alex Morgan";

pub fn fast_tuning() -> EngineTuning {
    EngineTuning {
        backoff_base: Duration::from_millis(40),
        backoff_max: Duration::from_millis(400),
        max_attempts: 4,
        give_up_after: Duration::ZERO,
        ..EngineTuning::default()
    }
}

pub fn sender() -> Address {
    Address::new("Priya Raman", "priya.raman@northwind.example")
}

/// Poll `condition` until it holds or `timeout` passes.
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

/// Everything received so far on `rx`.
pub fn drain(rx: &async_channel::Receiver<ServiceEvent>) -> Vec<ServiceEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

/// Wait for an event matching `pick`; other events are discarded.
pub fn wait_for_event<T>(
    rx: &async_channel::Receiver<ServiceEvent>,
    timeout: Duration,
    mut pick: impl FnMut(&ServiceEvent) -> Option<T>,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        while let Ok(event) = rx.try_recv() {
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

pub fn list(store: &dyn MailStore, account: AccountId, label: &str) -> Vec<ThreadSummary> {
    let query = ThreadQuery::new(AccountScope::One(account), MailboxView::label(label));
    let mut rows = Vec::new();
    let mut page = store.list_threads(&query, &PageRequest::top(500)).unwrap();
    loop {
        rows.extend(page.threads);
        match page.next {
            Some(cursor) => {
                page = store
                    .list_threads(&query, &PageRequest::after(cursor, 500))
                    .unwrap()
            }
            None => return rows,
        }
    }
}

pub fn thread_ids(store: &dyn MailStore, account: AccountId, label: &str) -> Vec<String> {
    list(store, account, label)
        .into_iter()
        .map(|t| t.key.thread_id.as_str().to_owned())
        .collect()
}

/// The real client and engine against a mock mailbox, with tokens issued
/// directly (the OAuth flow has its own tests).
pub struct Rig {
    pub mock: MockGmail,
    pub store: Arc<MemoryStore>,
    pub tokens: Arc<MemoryTokenStore>,
    pub bus: Arc<EventBus<ServiceEvent>>,
    pub rx: async_channel::Receiver<ServiceEvent>,
    pub account: Account,
}

impl Rig {
    /// A mailbox with `threads` generated threads (0 = empty).
    pub fn new(threads: usize) -> Rig {
        let mock = MockGmail::start().unwrap();
        if threads == 0 {
            mock.add_account(EMAIL, NAME);
        } else {
            mock.seed_account(
                EMAIL,
                NAME,
                &SeedOptions {
                    seed: 42,
                    threads,
                    ..SeedOptions::default()
                },
            );
        }
        let store = Arc::new(MemoryStore::new());
        let account = store
            .insert_account(&NewAccount {
                connection: Default::default(),
                email: EMAIL.into(),
                display_name: NAME.into(),
            })
            .unwrap();
        let tokens = Arc::new(MemoryTokenStore::new());
        tokens.save(EMAIL, &mock.issue_tokens(EMAIL)).unwrap();
        let bus = Arc::new(EventBus::new());
        let rx = bus.subscribe();
        Rig {
            mock,
            store,
            tokens,
            bus,
            rx,
            account,
        }
    }

    pub fn id(&self) -> AccountId {
        self.account.id
    }

    pub fn client_with(&self, options: ClientOptions) -> Arc<GmailClient> {
        Arc::new(GmailClient::new(
            self.account.id,
            EMAIL,
            &self.mock.google_config(),
            self.tokens.clone(),
            Http::new(),
            options,
        ))
    }

    /// A client that does not retry (the `MailBackend` contract default).
    pub fn client(&self) -> Arc<GmailClient> {
        self.client_with(ClientOptions {
            retry: RetryPolicy::none(),
            ..ClientOptions::default()
        })
    }

    pub fn engine_with(&self, config: SyncConfig, tuning: EngineTuning) -> SyncEngine {
        SyncEngine::new(
            self.account.id,
            self.client(),
            self.store.clone(),
            self.bus.clone(),
            config,
        )
        .with_tuning(tuning)
    }

    pub fn engine(&self) -> SyncEngine {
        self.engine_with(SyncConfig::default(), fast_tuning())
    }

    pub fn store(&self) -> &dyn MailStore {
        self.store.as_ref()
    }

    pub fn inbox(&self) -> Vec<String> {
        thread_ids(self.store(), self.account.id, "INBOX")
    }
}

/// An `AppConfig` pointing at `mock`, with data under `dir`.
pub fn app_config(mock: &MockGmail, dir: &std::path::Path) -> AppConfig {
    let mut config = AppConfig {
        paths: Paths::at(dir),
        ..AppConfig::default()
    };
    mock.configure(&mut config);
    // Poll every second whatever the app is doing (the adaptive policy's
    // floor), so tests need not simulate activity to see new mail.
    config.sync.polling = rumomail_core::syncpolicy::PollingPolicy {
        active_secs: 1,
        recent_secs: 1,
        idle_secs: 1,
        max_idle_secs: 1,
        ..Default::default()
    };
    config.sync.backfill_pause_ms = 50;
    config.sync.undo_send_secs = 0;
    config
}
