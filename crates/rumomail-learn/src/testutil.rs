//! Test helpers: a real in-memory mail cache, code scanners and a scripted
//! fake Roder (`AiEngine`).

use parking_lot::Mutex;
use rumomail_core::ai::{AiEngine, AiEvent, AiOutput, AiRequest, AiStatus, AiStream};
use rumomail_core::cancel::CancelToken;
use rumomail_core::ids::{AccountId, LabelId};
use rumomail_core::model::NewAccount;
use rumomail_core::otp::{OneTimeCode, OneTimeCodeScanner, OtpInput};
use rumomail_core::store::{MailStore, RemoteBatch};
use rumomail_core::time::Timestamp;
use rumomail_core::unsubscribe::UnsubscribeInfo;
use rumomail_store::SqliteStore;
use std::sync::Arc;

pub struct Mail {
    store: Arc<SqliteStore>,
}

impl Mail {
    pub fn new() -> Self {
        Self {
            store: Arc::new(SqliteStore::open_in_memory().unwrap()),
        }
    }

    pub fn store(&self) -> Arc<dyn MailStore> {
        self.store.clone()
    }

    pub fn sqlite(&self) -> Arc<SqliteStore> {
        self.store.clone()
    }

    pub fn account(&self) -> AccountId {
        let n = self.store.list_accounts().unwrap().len();
        self.store
            .insert_account(&NewAccount::gmail_api(format!("me{n}@example.com"), "Me"))
            .unwrap()
            .id
    }

    /// An Inbox message; `newsletter` gives it `List-Unsubscribe`.
    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &self,
        account: AccountId,
        id: &str,
        thread: &str,
        from: &str,
        subject: &str,
        date_ms: i64,
        newsletter: bool,
    ) {
        self.add_labeled(
            account,
            id,
            thread,
            from,
            subject,
            date_ms,
            newsletter,
            &["INBOX", "UNREAD"],
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_labeled(
        &self,
        account: AccountId,
        id: &str,
        thread: &str,
        from: &str,
        subject: &str,
        date_ms: i64,
        newsletter: bool,
        labels: &[&str],
    ) {
        let mut m =
            rumomail_store::testkit::message(account, id, thread, from, subject, date_ms, labels);
        if newsletter {
            let domain = from
                .rsplit_once('@')
                .map(|(_, d)| d.trim_end_matches('>').to_ascii_lowercase())
                .unwrap_or_default();
            m.message.unsubscribe = Some(UnsubscribeInfo {
                url: Some(format!("https://{domain}/unsubscribe")),
                mailto: None,
                one_click: true,
            });
        }
        self.store
            .apply_remote_batch(
                account,
                &RemoteBatch {
                    messages: vec![m],
                    ..RemoteBatch::default()
                },
            )
            .unwrap();
    }

    pub fn label(&self, account: AccountId, id: &str, name: &str) -> LabelId {
        use rumomail_core::backend::RemoteLabel;
        self.store
            .upsert_label(
                account,
                &RemoteLabel {
                    id: LabelId::new(id),
                    name: name.to_owned(),
                    kind: rumomail_core::model::LabelKind::User,
                    color: None,
                    show_in_sidebar: true,
                },
            )
            .unwrap();
        LabelId::new(id)
    }
}

/// Finds nothing.
pub struct NoCodes;

impl OneTimeCodeScanner for NoCodes {
    fn detect(&self, _: &OtpInput<'_>) -> Option<OneTimeCode> {
        None
    }
}

/// "Finds" a code when the subject contains "code".
pub struct CodesInSubject;

impl OneTimeCodeScanner for CodesInSubject {
    fn detect(&self, input: &OtpInput<'_>) -> Option<OneTimeCode> {
        input.subject.contains("code").then(|| OneTimeCode {
            code: "482913".into(),
            display: "482913".into(),
            service: None,
            confidence: 90,
        })
    }
}

/// A scripted Roder: answers every request with `answer` and remembers
/// the requests.
pub struct FakeAi {
    pub answer: Mutex<Result<String, String>>,
    pub requests: Mutex<Vec<AiRequest>>,
}

impl FakeAi {
    pub fn answering(text: &str) -> Arc<FakeAi> {
        Arc::new(FakeAi {
            answer: Mutex::new(Ok(text.to_owned())),
            requests: Mutex::new(Vec::new()),
        })
    }
}

impl AiEngine for FakeAi {
    fn status(&self) -> AiStatus {
        AiStatus::Available {
            version: "fake".into(),
        }
    }

    fn start(&self, request: AiRequest) -> rumomail_core::Result<AiStream> {
        self.requests.lock().push(request);
        let (tx, rx) = rumomail_core::async_channel::unbounded();
        let event = match self.answer.lock().clone() {
            Ok(text) => AiEvent::Done {
                output: AiOutput::Text { text },
            },
            Err(message) => AiEvent::Failed { message },
        };
        let _ = tx.send_blocking(AiEvent::Started);
        let _ = tx.send_blocking(event);
        Ok(AiStream::new(rx, CancelToken::new()))
    }
}

pub const DAY_MS: i64 = 24 * 3600 * 1000;

/// A fixed "now" well after the epoch (2026-12-20 12:00 UTC).
pub fn now() -> Timestamp {
    Timestamp(1_797_768_000_000)
}

/// Records what acting on suggestions would do to mail.
#[derive(Default)]
pub struct FakeActions {
    pub applied: Mutex<Vec<rumomail_core::mutation::MailAction>>,
    pub unsubscribed: Mutex<Vec<(rumomail_core::ids::ThreadKey, rumomail_core::ids::MessageId)>>,
    pub vips: Mutex<Vec<(String, bool)>>,
    pub labels_created: Mutex<Vec<String>>,
}

impl crate::rules::Actions for FakeActions {
    fn apply(
        &self,
        action: &rumomail_core::mutation::MailAction,
    ) -> rumomail_core::Result<rumomail_core::mutation::ActionReceipt> {
        self.applied.lock().push(action.clone());
        Ok(rumomail_core::mutation::ActionReceipt {
            description: String::new(),
            affected: action.threads().len(),
            undo: Vec::new(),
        })
    }
    fn unsubscribe(
        &self,
        thread: &rumomail_core::ids::ThreadKey,
        message: &rumomail_core::ids::MessageId,
    ) -> rumomail_core::Result<rumomail_core::unsubscribe::UnsubscribeOutcome> {
        self.unsubscribed
            .lock()
            .push((thread.clone(), message.clone()));
        Ok(rumomail_core::unsubscribe::UnsubscribeOutcome::Requested)
    }
    fn set_vip(&self, email: &str, on: bool) -> rumomail_core::Result<bool> {
        self.vips.lock().push((email.to_owned(), on));
        Ok(true)
    }
    fn create_label(
        &self,
        _account: rumomail_core::ids::AccountId,
        name: &str,
    ) -> rumomail_core::Result<rumomail_core::ids::LabelId> {
        let mut made = self.labels_created.lock();
        made.push(name.to_owned());
        Ok(rumomail_core::ids::LabelId::new(format!(
            "Label_new_{}",
            made.len()
        )))
    }
}

/// Collects activity notes.
#[derive(Default)]
pub struct Notes(pub Mutex<Vec<rumomail_core::learn::ActivityNote>>);

impl rumomail_core::learn::ActivitySink for Notes {
    fn note(&self, note: rumomail_core::learn::ActivityNote) {
        self.0.lock().push(note);
    }
}
