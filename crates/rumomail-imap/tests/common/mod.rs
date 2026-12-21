//! Shared by the integration tests: the real client against the in-process
//! mock servers, and a small in-memory stand-in for the app's mail cache
//! that applies the backend's answers the way the sync engine does.
#![allow(dead_code)]

use rumomail_core::Account;
use rumomail_core::account::{
    BackendProvider, Connection, ConnectionReport, ConnectionRequest, ConnectionStage,
    ServerSettings, SyncCursor,
};
use rumomail_core::backend::{
    HistoryChange, ListThreadsRequest, MailBackend, MessageFormat, RemoteMessage,
};
use rumomail_core::config::SyncConfig;
use rumomail_core::ids::{AccountId, LabelId, MessageId, ThreadId};
use rumomail_core::mcp::MemorySecretStore;
use rumomail_core::model::system_labels as sys;
use rumomail_core::notify::NotifyRule;
use rumomail_core::time::Timestamp;
use rumomail_core::{CancelToken, Error, Result};
use rumomail_imap::mock::{MockMail, MockMessage, MockServer};
use rumomail_imap::{ImapProvider, Tuning};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

pub const ALL: &str = "[Gmail]/All Mail";
pub const TRASH: &str = "[Gmail]/Trash";
pub const SPAM: &str = "[Gmail]/Spam";
pub const DRAFTS: &str = "[Gmail]/Drafts";
pub const SENT: &str = "[Gmail]/Sent Mail";

/// Timeouts short enough for tests that wait for one.
pub fn tuning() -> Tuning {
    Tuning {
        connect_timeout: Duration::from_secs(5),
        io_timeout: Duration::from_secs(5),
        sent_lookup_attempts: 3,
        sent_lookup_pause: Duration::from_millis(20),
        ..Tuning::default()
    }
}

pub fn account(email: &str, settings: ServerSettings) -> Account {
    Account {
        id: AccountId(7),
        email: email.into(),
        display_name: "Ada".into(),
        position: 0,
        color_index: 0,
        alias: None,
        color: None,
        notify: NotifyRule::default(),
        signature: String::new(),
        authenticated: true,
        created_at: Timestamp(0),
        connection: Connection::ImapSmtp { settings },
    }
}

pub fn provider(server: &MockServer, tuning: Tuning) -> ImapProvider {
    ImapProvider::new(Arc::new(MemorySecretStore::new()), SyncConfig::default())
        .with_trust_roots(server.trust())
        .with_tuning(tuning)
}

/// A provider with the account's password stored, and the opened backend.
pub struct Client {
    pub provider: ImapProvider,
    pub account: Account,
    pub backend: Arc<dyn MailBackend>,
}

pub fn open_with(server: &MockServer, settings: ServerSettings, tuning: Tuning) -> Client {
    let provider = provider(server, tuning);
    let mut request = server.request();
    request.settings = settings.clone();
    provider
        .store_credentials(&request)
        .expect("store the password");
    let account = account(server.email(), settings);
    let backend = provider.open(&account).expect("open the backend");
    Client {
        provider,
        account,
        backend,
    }
}

pub fn open(server: &MockServer) -> Client {
    open_with(server, server.settings(), tuning())
}

pub fn test_connection(
    provider: &ImapProvider,
    request: &ConnectionRequest,
) -> (ConnectionReport, Vec<ConnectionStage>) {
    let mut stages = Vec::new();
    let report = provider.test_connection(request, &CancelToken::new(), &mut |s| stages.push(s));
    (report, stages)
}

pub fn mail(from: &str, subject: &str, body: &str) -> MockMail {
    MockMail::new(
        (from, &format!("{}@example.com", from.to_lowercase())),
        "ada@gmail.com",
        subject,
        body,
    )
}

pub fn hex(id: u64) -> String {
    format!("{id:x}")
}

pub fn mid(id: u64) -> MessageId {
    MessageId::new(hex(id))
}

pub fn tid(id: u64) -> ThreadId {
    ThreadId::new(hex(id))
}

/// The labels the client should report for a Gmail mock message.
pub fn gmail_labels(m: &MockMessage) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for label in &m.labels {
        out.insert(match label.as_str() {
            "\\Inbox" => sys::INBOX.to_owned(),
            "\\Sent" => sys::SENT.to_owned(),
            "\\Draft" => sys::DRAFT.to_owned(),
            "\\Important" => sys::IMPORTANT.to_owned(),
            other => other.to_owned(),
        });
    }
    if m.in_mailbox(TRASH) {
        out.insert(sys::TRASH.into());
    }
    if m.in_mailbox(SPAM) {
        out.insert(sys::SPAM.into());
    }
    if m.has_flag("\\Draft") {
        out.insert(sys::DRAFT.into());
    }
    if m.has_flag("\\Flagged") {
        out.insert(sys::STARRED.into());
    }
    if !m.has_flag("\\Seen") {
        out.insert(sys::UNREAD.into());
    }
    out
}

pub fn label_set(labels: &[LabelId]) -> BTreeSet<String> {
    labels.iter().map(|l| l.as_str().to_owned()).collect()
}

/// What one incremental sync did to the cache.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub added: BTreeSet<MessageId>,
    pub deleted: BTreeSet<MessageId>,
    pub relabelled: BTreeSet<MessageId>,
    /// The cursor was refused and everything was fetched again.
    pub resynced: bool,
}

/// The in-memory fake of the app's cache: messages by id and the cursor,
/// filled and updated only through the `MailBackend` contract, in the
/// order the sync engine applies things.
#[derive(Default)]
pub struct Cache {
    pub messages: BTreeMap<MessageId, RemoteMessage>,
    pub cursor: Option<SyncCursor>,
    /// Pages of `list_thread_ids` the last initial sync took.
    pub pages: usize,
    pub page_size: u32,
}

impl Cache {
    pub fn new() -> Self {
        Cache {
            page_size: 25,
            ..Default::default()
        }
    }

    /// Cursor first (so nothing that arrives during the listing is
    /// missed), then every thread, newest first.
    pub fn initial_sync(&mut self, backend: &dyn MailBackend) -> Result<()> {
        self.messages.clear();
        self.pages = 0;
        let cursor = backend.current_cursor()?;
        let mut token: Option<String> = None;
        loop {
            let page = backend.list_thread_ids(&ListThreadsRequest {
                label_ids: Vec::new(),
                query: None,
                page_token: token.clone(),
                max_results: self.page_size,
                include_spam_trash: true,
            })?;
            self.pages += 1;
            if page.thread_ids.is_empty() {
                break;
            }
            for thread in backend.get_threads(&page.thread_ids, MessageFormat::Metadata)? {
                for message in thread.messages {
                    self.messages.insert(message.message.id.clone(), message);
                }
            }
            match page.next_page_token {
                Some(next) => token = Some(next),
                None => break,
            }
        }
        self.cursor = Some(cursor);
        Ok(())
    }

    /// One incremental sync, applied as the engine does: a deletion drops
    /// a pending fetch and an addition drops a pending deletion; label
    /// replacements are applied in place; the cursor is stored last.
    pub fn sync(&mut self, backend: &dyn MailBackend) -> Result<Applied> {
        let cursor = self.cursor.clone().expect("initial sync first");
        let page = match backend.changes_since(&cursor, None) {
            Ok(page) => page,
            Err(Error::HistoryExpired) => {
                self.initial_sync(backend)?;
                return Ok(Applied {
                    resynced: true,
                    ..Default::default()
                });
            }
            Err(e) => return Err(e),
        };
        assert!(page.next_page_token.is_none());
        let mut applied = Applied::default();
        let mut fetch: BTreeSet<MessageId> = BTreeSet::new();
        for change in &page.changes {
            match change {
                HistoryChange::MessageAdded { message_id, .. } => {
                    applied.deleted.remove(message_id);
                    fetch.insert(message_id.clone());
                }
                HistoryChange::MessageDeleted { message_id, .. } => {
                    fetch.remove(message_id);
                    applied.deleted.insert(message_id.clone());
                }
                HistoryChange::LabelsReplaced {
                    message_id,
                    label_ids,
                    ..
                } => {
                    if let Some(known) = self.messages.get_mut(message_id) {
                        known.message.label_ids = label_ids.clone();
                        applied.relabelled.insert(message_id.clone());
                    } else {
                        fetch.insert(message_id.clone());
                    }
                }
                other => panic!("unexpected change {other:?}"),
            }
        }
        for id in &applied.deleted {
            self.messages.remove(id);
        }
        let ids: Vec<MessageId> = fetch.iter().cloned().collect();
        for message in backend.get_messages(&ids, MessageFormat::Metadata)? {
            applied.added.insert(message.message.id.clone());
            self.messages.insert(message.message.id.clone(), message);
        }
        self.cursor = Some(page.cursor);
        Ok(applied)
    }

    pub fn labels(&self, id: &MessageId) -> BTreeSet<String> {
        label_set(&self.messages[id].message.label_ids)
    }

    pub fn subjects(&self) -> BTreeSet<String> {
        self.messages
            .values()
            .map(|m| m.message.subject.clone())
            .collect()
    }

    /// The cache holds exactly the Gmail mock's messages, with the labels
    /// the server has now.
    pub fn assert_matches_gmail(&self, server: &MockServer) {
        let on_server: BTreeMap<MessageId, BTreeSet<String>> = server
            .messages()
            .iter()
            .map(|m| (mid(m.id), gmail_labels(m)))
            .collect();
        let cached: BTreeMap<MessageId, BTreeSet<String>> = self
            .messages
            .iter()
            .map(|(id, m)| (id.clone(), label_set(&m.message.label_ids)))
            .collect();
        assert_eq!(cached, on_server);
    }
}

/// Wait until `condition` holds (polling), failing after `within`.
pub fn eventually(within: Duration, what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + within;
    while !condition() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The labels the client should report for a message of the plain mock:
/// its folder as a label, plus the flag labels.
pub fn plain_labels(m: &MockMessage) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for mailbox in &m.mailboxes {
        out.insert(match mailbox.as_str() {
            "INBOX" => sys::INBOX.to_owned(),
            "Sent" => sys::SENT.to_owned(),
            "Drafts" => sys::DRAFT.to_owned(),
            "Trash" => sys::TRASH.to_owned(),
            "Junk" => sys::SPAM.to_owned(),
            other => other.to_owned(),
        });
    }
    if m.has_flag("\\Draft") {
        out.insert(sys::DRAFT.into());
    }
    if m.has_flag("\\Flagged") {
        out.insert(sys::STARRED.into());
    }
    if !m.has_flag("\\Seen") {
        out.insert(sys::UNREAD.into());
    }
    out
}

impl Cache {
    /// The cache holds exactly the plain mock's messages (told apart by
    /// their Message-ID header and labels: plain-server ids change when a
    /// message moves).
    pub fn assert_matches_plain(&self, server: &MockServer) {
        let mut on_server: Vec<(Option<String>, BTreeSet<String>)> = server
            .messages()
            .iter()
            .map(|m| (m.message_id.clone(), plain_labels(m)))
            .collect();
        let mut cached: Vec<(Option<String>, BTreeSet<String>)> = self
            .messages
            .values()
            .map(|m| {
                (
                    m.message.rfc822_message_id.clone(),
                    label_set(&m.message.label_ids),
                )
            })
            .collect();
        on_server.sort();
        cached.sort();
        assert_eq!(cached, on_server);
    }

    /// The cached message with this Message-ID header.
    pub fn by_header(&self, message_id: &str) -> &RemoteMessage {
        let mut found = self
            .messages
            .values()
            .filter(|m| m.message.rfc822_message_id.as_deref() == Some(message_id));
        let first = found
            .next()
            .unwrap_or_else(|| panic!("{message_id} is not cached"));
        assert!(found.next().is_none(), "{message_id} is cached twice");
        first
    }
}
