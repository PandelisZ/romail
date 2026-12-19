//! What must survive a bad network: queued changes during a long outage,
//! a send whose answer never arrived, and old mail that is merely
//! downloaded late. The real `GmailClient` and `SyncEngine` run against the
//! mock server; `Line` sits between them and plays the network.

mod common;

use common::*;
use romail_core::backend::{
    HistoryPage, LabelSpec, ListThreadsRequest, MailBackend, MessageFormat, Profile,
    RemoteDraftRef, RemoteLabel, RemoteMessage, RemoteThread, SentMessage, ThreadIdPage,
};
use romail_core::config::SyncConfig;
use romail_core::mutation::{LabelDelta, MailAction, Mutation, MutationState};
use romail_core::query::AccountScope;
use romail_core::service::MailService;
use romail_core::store::MailStore;
use romail_core::{
    AccountId, Address, AttachmentId, Draft, DraftId, Error, HistoryId, LabelId, MessageId,
    MutationId, Result, ServiceEvent, SyncPhase, ThreadId, ThreadKey, Timestamp,
};
use romail_gmail::http::Http;
use romail_gmail::mock::IncomingMail;
use romail_gmail::sync::{EngineTuning, SyncEngine};
use romail_gmail::{ClientOptions, GmailClient, GmailService, MemoryTokenStore, RetryPolicy};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The network between the engine and Gmail.
struct Line {
    inner: Arc<GmailClient>,
    /// Nothing gets through; every call is a network error.
    down: AtomicBool,
    /// The next `messages.send` reaches Gmail but its answer is lost.
    lose_send_answer: AtomicBool,
    sends_attempted: AtomicUsize,
}

impl Line {
    fn new(inner: Arc<GmailClient>) -> Arc<Line> {
        Arc::new(Line {
            inner,
            down: AtomicBool::new(false),
            lose_send_answer: AtomicBool::new(false),
            sends_attempted: AtomicUsize::new(0),
        })
    }

    fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    fn up(&self) -> Result<()> {
        if self.down.load(Ordering::SeqCst) {
            Err(Error::Network("request timed out".into()))
        } else {
            Ok(())
        }
    }
}

impl MailBackend for Line {
    fn account_id(&self) -> AccountId {
        self.inner.account_id()
    }
    fn profile(&self) -> Result<Profile> {
        self.up()?;
        self.inner.profile()
    }
    fn list_labels(&self) -> Result<Vec<RemoteLabel>> {
        self.up()?;
        self.inner.list_labels()
    }
    fn create_label(&self, spec: &LabelSpec) -> Result<RemoteLabel> {
        self.up()?;
        self.inner.create_label(spec)
    }
    fn update_label(&self, id: &LabelId, spec: &LabelSpec) -> Result<RemoteLabel> {
        self.up()?;
        self.inner.update_label(id, spec)
    }
    fn delete_label(&self, id: &LabelId) -> Result<()> {
        self.up()?;
        self.inner.delete_label(id)
    }
    fn list_thread_ids(&self, request: &ListThreadsRequest) -> Result<ThreadIdPage> {
        self.up()?;
        self.inner.list_thread_ids(request)
    }
    fn get_threads(&self, ids: &[ThreadId], format: MessageFormat) -> Result<Vec<RemoteThread>> {
        self.up()?;
        self.inner.get_threads(ids, format)
    }
    fn get_messages(&self, ids: &[MessageId], format: MessageFormat) -> Result<Vec<RemoteMessage>> {
        self.up()?;
        self.inner.get_messages(ids, format)
    }
    fn history(&self, start: HistoryId, page_token: Option<&str>) -> Result<HistoryPage> {
        self.up()?;
        self.inner.history(start, page_token)
    }
    fn modify_threads(&self, ids: &[ThreadId], delta: &LabelDelta) -> Result<()> {
        self.up()?;
        self.inner.modify_threads(ids, delta)
    }
    fn modify_messages(&self, ids: &[MessageId], delta: &LabelDelta) -> Result<()> {
        self.up()?;
        self.inner.modify_messages(ids, delta)
    }
    fn trash_threads(&self, ids: &[ThreadId]) -> Result<()> {
        self.up()?;
        self.inner.trash_threads(ids)
    }
    fn untrash_threads(&self, ids: &[ThreadId]) -> Result<()> {
        self.up()?;
        self.inner.untrash_threads(ids)
    }
    fn send_message(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<SentMessage> {
        self.up()?;
        self.sends_attempted.fetch_add(1, Ordering::SeqCst);
        let sent = self.inner.send_message(rfc822, thread_id)?;
        if self.lose_send_answer.swap(false, Ordering::SeqCst) {
            return Err(Error::Network("connection reset while reading".into()));
        }
        Ok(sent)
    }
    fn create_draft(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<RemoteDraftRef> {
        self.up()?;
        self.inner.create_draft(rfc822, thread_id)
    }
    fn update_draft(
        &self,
        id: &DraftId,
        rfc822: &[u8],
        thread_id: Option<&ThreadId>,
    ) -> Result<RemoteDraftRef> {
        self.up()?;
        self.inner.update_draft(id, rfc822, thread_id)
    }
    fn delete_draft(&self, id: &DraftId) -> Result<()> {
        self.up()?;
        self.inner.delete_draft(id)
    }
    fn send_draft(&self, id: &DraftId) -> Result<SentMessage> {
        self.up()?;
        self.inner.send_draft(id)
    }
    fn get_attachment(
        &self,
        message_id: &MessageId,
        attachment_id: &AttachmentId,
    ) -> Result<Vec<u8>> {
        self.up()?;
        self.inner.get_attachment(message_id, attachment_id)
    }
}

fn engine_on(rig: &Rig, line: &Arc<Line>, tuning: EngineTuning) -> SyncEngine {
    SyncEngine::new(
        rig.id(),
        line.clone(),
        rig.store.clone(),
        rig.bus.clone(),
        SyncConfig::default(),
    )
    .with_tuning(tuning)
}

fn queue(rig: &Rig, mutation: &Mutation) -> MutationId {
    rig.store
        .apply_local_mutation(rig.id(), mutation, Timestamp::now())
        .unwrap()
        .mutation_id
}

fn archive(thread: &str) -> Mutation {
    Mutation::ModifyThreads {
        thread_ids: vec![ThreadId::new(thread)],
        delta: LabelDelta {
            add: vec![],
            remove: vec![LabelId::new("INBOX")],
        },
    }
}

fn outgoing(rig: &Rig, id: &str, subject: &str) -> Draft {
    let mut draft = Draft::new(DraftId::new(id), rig.id());
    draft.to = vec![Address::bare("priya.raman@northwind.example")];
    draft.subject = subject.to_owned();
    draft.body = "See you on Thursday.\n\nAlex".to_owned();
    rig.store.save_draft(&draft).unwrap();
    draft
}

fn send(rig: &Rig, draft: &Draft) -> MutationId {
    queue(
        rig,
        &Mutation::SendDraft {
            draft_id: draft.id.clone(),
            not_before: Timestamp::now(),
        },
    )
}

fn outbox(rig: &Rig) -> Vec<romail_core::mutation::PendingMutation> {
    rig.store.list_mutations(AccountScope::All).unwrap()
}

/// Messages in SENT on the server with this subject.
fn sent_copies(rig: &Rig, subject: &str) -> Vec<romail_gmail::mock::MessageSnapshot> {
    rig.mock
        .messages(EMAIL)
        .into_iter()
        .filter(|m| m.has_label("SENT") && m.subject == subject)
        .collect()
}

fn in_server_inbox(rig: &Rig, thread: &str) -> bool {
    rig.mock
        .thread(EMAIL, thread)
        .iter()
        .any(|m| m.has_label("INBOX"))
}

fn failures(rig: &Rig) -> usize {
    drain(&rig.rx)
        .iter()
        .filter(|e| matches!(e, ServiceEvent::MutationFailed { .. }))
        .count()
}

// ---------------------------------------------------------------------------
// Outages
// ---------------------------------------------------------------------------

/// An outage far longer than `max_attempts` retries used to mark every
/// queued change (and queued mail) as failed for good and revert the cache.
#[test]
fn an_outage_longer_than_the_retry_budget_loses_nothing() {
    let rig = Rig::new(30);
    let line = Line::new(rig.client());
    // The strictest budget there is: two attempts, no grace period. Being
    // offline must not use it up.
    let engine = engine_on(
        &rig,
        &line,
        EngineTuning {
            backoff_base: Duration::from_millis(15),
            backoff_max: Duration::from_secs(20),
            max_attempts: 2,
            give_up_after: Duration::ZERO,
            ..EngineTuning::default()
        },
    );
    engine.sync_once().unwrap();
    let thread = rig.inbox()[0].clone();
    drain(&rig.rx);

    line.set_down(true);
    let archived = queue(&rig, &archive(&thread));
    let draft = outgoing(&rig, "local:offline-1", "Thursday");
    let mail = send(&rig, &draft);
    assert!(!rig.inbox().contains(&thread), "archived at once, locally");

    // Keep trying well past the old budget.
    let outage = Instant::now();
    assert!(
        wait_until(Duration::from_secs(20), || {
            let result = engine.sync_once();
            assert!(matches!(result, Err(Error::Network(_))), "{result:?}");
            outbox(&rig)[0].attempts >= 6
        }),
        "the head of the queue keeps being retried: {:?}",
        outbox(&rig)
    );
    assert_eq!(engine.status().phase, SyncPhase::Offline);
    let queued = outbox(&rig);
    assert_eq!(
        queued.iter().map(|m| (m.id, m.state)).collect::<Vec<_>>(),
        vec![
            (archived, MutationState::Pending),
            (mail, MutationState::Pending)
        ],
        "nothing failed, nothing reordered"
    );
    assert_eq!(queued[1].attempts, 0, "the send waits behind the archive");
    assert!(
        queued[0]
            .last_error
            .as_deref()
            .unwrap()
            .contains("timed out")
    );
    assert_eq!(
        failures(&rig),
        0,
        "no failure is reported for being offline"
    );
    assert_eq!(engine.status().pending_mutations, 2);
    assert!(
        !rig.inbox().contains(&thread),
        "the change is still shown, not reverted"
    );
    assert!(rig.store.get_draft(rig.id(), &draft.id).unwrap().is_some());
    assert!(in_server_inbox(&rig, &thread));
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 0);

    // Back online. The head of the queue is scheduled seconds from now
    // (sixth backoff step); the first sync that gets through must not wait
    // for that.
    let next = outbox(&rig)[0].next_attempt_at.since(Timestamp::now());
    assert!(
        next > Duration::from_millis(250),
        "test premise: the retry is not due yet ({next:?} after {:?} offline)",
        outage.elapsed()
    );
    line.set_down(false);
    engine.sync_once().unwrap();
    assert!(outbox(&rig).is_empty(), "{:?}", outbox(&rig));
    assert!(!in_server_inbox(&rig, &thread), "the archive reached Gmail");
    assert_eq!(
        sent_copies(&rig, "Thursday").len(),
        1,
        "the mail went out once"
    );
    assert!(rig.store.get_draft(rig.id(), &draft.id).unwrap().is_none());
    assert_eq!(failures(&rig), 0);
    assert_eq!(engine.status().phase, SyncPhase::Idle);
    assert_eq!(engine.status().pending_mutations, 0);
    assert!(!rig.inbox().contains(&thread));
}

/// The same after quitting while offline: the next run sends what the last
/// one could not, as soon as it gets through.
#[test]
fn changes_queued_offline_go_out_after_a_restart() {
    let rig = Rig::new(20);
    let line = Line::new(rig.client());
    let tuning = EngineTuning {
        backoff_base: Duration::from_secs(30),
        backoff_max: Duration::from_secs(300),
        max_attempts: 2,
        give_up_after: Duration::ZERO,
        ..EngineTuning::default()
    };
    let engine = engine_on(&rig, &line, tuning.clone());
    engine.sync_once().unwrap();
    let thread = rig.inbox()[0].clone();

    line.set_down(true);
    queue(&rig, &archive(&thread));
    let draft = outgoing(&rig, "local:offline-2", "Before the flight");
    send(&rig, &draft);
    assert!(engine.sync_once().is_err());
    assert!(engine.sync_once().is_err());
    drop(engine);
    let queued = outbox(&rig);
    assert_eq!(queued.len(), 2);
    assert!(queued[0].next_attempt_at.since(Timestamp::now()) > Duration::from_secs(20));

    // Still offline at the next launch: nothing is lost, nothing fails.
    let engine = engine_on(&rig, &line, tuning);
    assert!(engine.sync_once().is_err());
    assert_eq!(outbox(&rig).len(), 2);
    assert!(
        outbox(&rig)
            .iter()
            .all(|m| m.state == MutationState::Pending)
    );

    line.set_down(false);
    engine.sync_once().unwrap();
    assert!(outbox(&rig).is_empty(), "{:?}", outbox(&rig));
    assert!(!in_server_inbox(&rig, &thread));
    assert_eq!(sent_copies(&rig, "Before the flight").len(), 1);
    assert_eq!(failures(&rig), 0);
}

/// Rate limiting is the server asking for patience, not a refusal; and a
/// burst of 5xx answers is only given up once it has lasted.
#[test]
fn throttling_never_fails_an_entry_and_server_errors_only_after_a_while() {
    let rig = Rig::new(20);
    let engine = rig.engine_with(
        SyncConfig::default(),
        EngineTuning {
            backoff_base: Duration::from_millis(5),
            backoff_max: Duration::from_millis(20),
            max_attempts: 2,
            give_up_after: Duration::from_millis(600),
            ..EngineTuning::default()
        },
    );
    engine.sync_once().unwrap();
    let inbox = rig.inbox();
    drain(&rig.rx);

    let throttled = queue(&rig, &archive(&inbox[0]));
    rig.mock.rate_limit_next("/modify", 0, 6);
    for _ in 0..6 {
        let report = engine.outbox_once().unwrap();
        assert_eq!((report.completed, report.failed), (0, 0));
        assert_eq!(outbox(&rig)[0].state, MutationState::Pending);
    }
    assert_eq!(outbox(&rig)[0].attempts, 6);
    assert_eq!(engine.outbox_once().unwrap().completed, 1);
    assert!(!outbox(&rig).iter().any(|m| m.id == throttled));
    assert!(!in_server_inbox(&rig, &inbox[0]));

    // 5xx: more answers than `max_attempts` in quick succession do not fail
    // the entry while the trouble is younger than `give_up_after`...
    let stubborn = queue(&rig, &archive(&inbox[1]));
    rig.mock.fail_next("/modify", 503, 1000);
    let started = Instant::now();
    for _ in 0..4 {
        assert!(wait_until(Duration::from_secs(2), || {
            outbox(&rig)[0].next_attempt_at <= Timestamp::now()
        }));
        engine.outbox_once().unwrap();
    }
    assert!(
        started.elapsed() < Duration::from_millis(600),
        "test premise"
    );
    assert_eq!(
        (outbox(&rig)[0].state, outbox(&rig)[0].attempts),
        (MutationState::Pending, 4)
    );
    assert_eq!(failures(&rig), 0);
    // ...and it is given up once the server has refused for that long.
    assert!(wait_until(Duration::from_secs(10), || {
        engine.outbox_once().unwrap();
        outbox(&rig)[0].state == MutationState::Failed
    }));
    assert!(started.elapsed() >= Duration::from_millis(600));
    assert_eq!(outbox(&rig)[0].id, stubborn);
    assert_eq!(failures(&rig), 1);
    rig.mock.clear_faults();
}

// ---------------------------------------------------------------------------
// Sending exactly once
// ---------------------------------------------------------------------------

/// Gmail accepted the message but the answer never arrived. The retry used
/// to send a second copy under a new Message-ID.
#[test]
fn a_send_whose_answer_was_lost_is_not_repeated() {
    let rig = Rig::new(0);
    let line = Line::new(rig.client());
    let engine = engine_on(&rig, &line, fast_tuning());
    engine.sync_once().unwrap();
    drain(&rig.rx);

    let draft = outgoing(&rig, "local:once-1", "Contract attached");
    send(&rig, &draft);
    line.lose_send_answer.store(true, Ordering::SeqCst);
    let report = engine.outbox_once().unwrap();
    assert_eq!(
        (report.completed, report.failed, report.deferred),
        (0, 0, true)
    );
    let delivered = sent_copies(&rig, "Contract attached");
    assert_eq!(delivered.len(), 1, "Gmail has it; we just do not know");
    // The draft is still there, marked with the id it was sent under.
    let marked = rig
        .store
        .get_draft(rig.id(), &draft.id)
        .unwrap()
        .expect("kept until the send is confirmed");
    let message_id = marked
        .send_message_id
        .clone()
        .expect("marked before sending");
    assert_eq!(delivered[0].message_id, format!("<{message_id}>"));

    rig.mock.clear_requests();
    assert!(wait_until(Duration::from_secs(5), || {
        engine.outbox_once().unwrap();
        outbox(&rig).is_empty()
    }));
    assert_eq!(
        sent_copies(&rig, "Contract attached").len(),
        1,
        "not sent a second time"
    );
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 1);
    assert_eq!(rig.mock.request_count("/messages/send"), 0);
    let lookup = rig
        .mock
        .requests()
        .into_iter()
        .find(|r| r.path.ends_with("/threads") && r.query.contains("rfc822msgid"))
        .expect("the retry asks Gmail for the message first");
    assert_eq!(lookup.status, 200);
    // The bookkeeping of a normal send still happens, with the real id.
    assert!(rig.store.get_draft(rig.id(), &draft.id).unwrap().is_none());
    let sent_id = drain(&rig.rx)
        .into_iter()
        .find_map(|e| match e {
            ServiceEvent::MessageSent { message_id, .. } => Some(message_id),
            _ => None,
        })
        .expect("MessageSent is published");
    assert_eq!(sent_id.as_str(), delivered[0].id);
    assert_eq!(
        thread_ids(rig.store(), rig.id(), "SENT"),
        vec![delivered[0].thread_id.clone()]
    );
}

/// Reconnecting retries queued work at once, but a send that may have
/// reached Gmail is not looked up in the same instant it failed.
#[test]
fn a_possibly_delivered_send_is_not_rechecked_immediately() {
    let rig = Rig::new(0);
    let line = Line::new(rig.client());
    let engine = engine_on(
        &rig,
        &line,
        EngineTuning {
            backoff_base: Duration::from_secs(2),
            backoff_max: Duration::from_secs(2),
            ..fast_tuning()
        },
    );
    engine.sync_once().unwrap();
    let draft = outgoing(&rig, "local:once-5", "Invoice");
    send(&rig, &draft);
    line.lose_send_answer.store(true, Ordering::SeqCst);
    // One cycle: the send fails on the way back, the download then works.
    rig.mock.clear_requests();
    engine.sync_once().unwrap();
    engine.sync_once().unwrap();
    let queued = outbox(&rig);
    assert_eq!((queued.len(), queued[0].attempts), (1, 1));
    assert!(
        !rig.mock
            .requests()
            .iter()
            .any(|r| r.query.contains("rfc822msgid")),
        "no lookup yet"
    );
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 1);
    // Once the pause is over the next sync settles it, without a resend.
    assert!(wait_until(Duration::from_secs(10), || {
        engine.sync_once().unwrap();
        outbox(&rig).is_empty()
    }));
    assert_eq!(sent_copies(&rig, "Invoice").len(), 1);
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 1);
}

/// The same when the app dies between `messages.send` and its bookkeeping:
/// a new engine finds the queued send with zero recorded attempts.
#[test]
fn a_send_interrupted_by_a_crash_is_not_repeated() {
    let rig = Rig::new(0);
    let line = Line::new(rig.client());
    let engine = engine_on(&rig, &line, fast_tuning());
    engine.sync_once().unwrap();
    let draft = outgoing(&rig, "local:once-2", "Offer letter");
    let entry = send(&rig, &draft);
    line.lose_send_answer.store(true, Ordering::SeqCst);
    engine.outbox_once().unwrap();
    drop(engine);
    // What a crash right after the request leaves behind: the entry as it
    // was queued (no attempt recorded) and the marked draft.
    let marked = rig.store.get_draft(rig.id(), &draft.id).unwrap().unwrap();
    assert!(marked.send_message_id.is_some());
    rig.store.cancel_mutation(entry).unwrap();
    send(&rig, &draft);
    assert_eq!(outbox(&rig)[0].attempts, 0);

    let engine = engine_on(&rig, &line, fast_tuning());
    assert_eq!(engine.outbox_once().unwrap().completed, 1);
    assert_eq!(sent_copies(&rig, "Offer letter").len(), 1);
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 1);
    assert!(rig.store.get_draft(rig.id(), &draft.id).unwrap().is_none());
}

/// The lookup must not mistake anything else for the sent message: when
/// the first attempt never left the machine, the retry really sends, once,
/// even though Gmail holds a draft copy of the same message.
#[test]
fn a_send_that_never_left_is_sent_once_on_retry() {
    let rig = Rig::new(0);
    let line = Line::new(rig.client());
    let engine = engine_on(&rig, &line, fast_tuning());
    engine.sync_once().unwrap();

    let draft = outgoing(&rig, "local:once-3", "Minutes");
    queue(
        &rig,
        &Mutation::SaveDraft {
            draft_id: draft.id.clone(),
        },
    );
    engine.outbox_once().unwrap();
    let remote = DraftId::new(rig.mock.drafts(EMAIL)[0].0.clone());

    line.set_down(true);
    queue(
        &rig,
        &Mutation::SendDraft {
            draft_id: remote.clone(),
            not_before: Timestamp::now(),
        },
    );
    assert!(engine.outbox_once().unwrap().deferred);
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 0);
    let marked = rig.store.get_draft(rig.id(), &remote).unwrap().unwrap();
    let message_id = marked.send_message_id.clone().expect("marked");

    // The draft is uploaded again while marked (an autosave racing the
    // send): the server's draft copy must not carry the send id.
    line.set_down(false);
    queue(
        &rig,
        &Mutation::SaveDraft {
            draft_id: remote.clone(),
        },
    );
    assert!(wait_until(Duration::from_secs(5), || {
        engine.outbox_once().unwrap();
        outbox(&rig).is_empty()
    }));
    assert!(
        rig.mock
            .messages(EMAIL)
            .iter()
            .filter(|m| m.has_label("DRAFT"))
            .all(|m| !m.message_id.contains(&message_id)),
        "no draft on the server carries the id"
    );
    let delivered = sent_copies(&rig, "Minutes");
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].message_id, format!("<{message_id}>"));
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 1);
    assert!(
        rig.mock.drafts(EMAIL).is_empty(),
        "the server draft is gone"
    );
}

/// The reviewer's original reproduction, on the real HTTP client with its
/// production retry policy: the server is slower than the client's timeout
/// for the first attempt only.
#[test]
fn a_timed_out_send_is_neither_retried_by_the_client_nor_repeated_by_the_outbox() {
    let rig = Rig::new(0);
    let slow_client = Arc::new(GmailClient::new(
        rig.id(),
        EMAIL,
        &rig.mock.google_config(),
        rig.tokens.clone(),
        Http::with_timeout(Duration::from_millis(400)),
        ClientOptions {
            retry: RetryPolicy::standard(),
            ..ClientOptions::default()
        },
    ));
    let engine = SyncEngine::new(
        rig.id(),
        slow_client,
        rig.store.clone(),
        rig.bus.clone(),
        SyncConfig::default(),
    )
    .with_tuning(fast_tuning());
    engine.sync_once().unwrap();

    let draft = outgoing(&rig, "local:once-4", "Slow line");
    send(&rig, &draft);
    rig.mock.clear_requests();
    rig.mock.set_latency(Duration::from_millis(1200));
    let report = engine.outbox_once().unwrap();
    assert_eq!((report.completed, report.deferred), (0, true));
    rig.mock.set_latency(Duration::ZERO);
    // The slow answer is produced after the client gave up.
    assert!(wait_until(Duration::from_secs(10), || {
        sent_copies(&rig, "Slow line").len() == 1
    }));
    assert_eq!(
        rig.mock.request_count("/messages/send"),
        1,
        "the client does not repeat a send on its own"
    );
    assert!(wait_until(Duration::from_secs(10), || {
        engine.outbox_once().unwrap();
        outbox(&rig).is_empty()
    }));
    assert_eq!(rig.mock.request_count("/messages/send"), 1);
    assert_eq!(sent_copies(&rig, "Slow line").len(), 1);
}

// ---------------------------------------------------------------------------
// New mail
// ---------------------------------------------------------------------------

/// A label change on a message outside the cache (older than the initial
/// sync cap) makes the engine download it. That is not mail arriving.
#[test]
fn old_mail_downloaded_late_is_not_announced_as_new() {
    let rig = Rig::new(60);
    let engine = rig.engine_with(
        SyncConfig {
            page_size: 10,
            initial_sync_threads: 10,
            ..SyncConfig::default()
        },
        fast_tuning(),
    );
    // Older mail stays on the server for this test.
    engine.set_backfill_paused(true).unwrap();
    engine.sync_once().unwrap();
    drain(&rig.rx);

    let old = rig
        .mock
        .messages(EMAIL)
        .into_iter()
        .filter(|m| !m.has_label("SENT") && !m.has_label("DRAFT") && !m.has_label("SPAM"))
        .filter(|m| !m.has_label("TRASH"))
        .find(|m| {
            rig.store
                .get_message(rig.id(), &MessageId::new(m.id.clone()))
                .unwrap()
                .is_none()
        })
        .expect("a message beyond the cap");
    // Another client stars it and marks it unread.
    rig.mock
        .modify_message(EMAIL, &old.id, &["STARRED", "UNREAD"], &[]);
    let (_, fresh) = rig.mock.deliver(
        EMAIL,
        IncomingMail::new(sender(), "Lunch on Friday?", "Are you free at noon?"),
    );

    engine.sync_once().unwrap();
    let old_cached = rig
        .store
        .get_message(rig.id(), &MessageId::new(old.id.clone()))
        .unwrap()
        .expect("the old message is downloaded");
    assert!(old_cached.is_unread());
    let announced: Vec<Vec<MessageId>> = drain(&rig.rx)
        .into_iter()
        .filter_map(|e| match e {
            ServiceEvent::NewMail { message_ids, .. } => Some(message_ids),
            _ => None,
        })
        .collect();
    assert_eq!(
        announced,
        vec![vec![MessageId::new(fresh)]],
        "only the message that arrived is new mail"
    );
}

// ---------------------------------------------------------------------------
// Service: retrying a refused change, and the send marker
// ---------------------------------------------------------------------------

struct App {
    mock: romail_gmail::mock::MockGmail,
    store: Arc<romail_gmail::mock::MemoryStore>,
    service: GmailService,
    account: AccountId,
    _dir: tempfile::TempDir,
}

impl App {
    fn ready(threads: usize) -> App {
        let mock = romail_gmail::mock::MockGmail::start().unwrap();
        mock.seed_account(
            EMAIL,
            NAME,
            &romail_gmail::mock::SeedOptions {
                seed: 5,
                threads,
                ..Default::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let config = app_config(&mock, dir.path());
        let store = Arc::new(romail_gmail::mock::MemoryStore::new());
        let service = GmailService::new(store.clone(), config, Arc::new(MemoryTokenStore::new()));
        service.set_tuning(fast_tuning());
        service.set_draft_upload_delay(Duration::from_millis(20));
        service.start().unwrap();
        let rx = service.subscribe();
        let flow = service.begin_add_account().unwrap();
        mock.approve(&flow.authorize_url, EMAIL).unwrap();
        let account = wait_for_event(&rx, Duration::from_secs(20), |e| match e {
            ServiceEvent::AccountAdded { account, .. } => Some(account.id),
            _ => None,
        })
        .expect("signed in");
        assert!(wait_until(Duration::from_secs(40), || {
            store.sync_state(account).unwrap().initial_sync_done
                && service.sync_status(account).phase == SyncPhase::Idle
        }));
        App {
            mock,
            store,
            service,
            account,
            _dir: dir,
        }
    }

    fn outbox(&self) -> Vec<romail_core::mutation::PendingMutation> {
        self.store.list_mutations(AccountScope::All).unwrap()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.service.shutdown();
    }
}

#[test]
fn a_refused_change_can_be_retried() {
    let app = App::ready(12);
    let id = app.account;
    let thread = thread_ids(app.store.as_ref(), id, "INBOX")[0].clone();
    let key = ThreadKey::new(id, thread.as_str());
    let rx = app.service.subscribe();

    // Gmail refuses the archive once (a 400), as it does for a request it
    // cannot apply at that moment.
    app.mock.fail_next("/modify", 400, 1);
    app.service
        .apply(&MailAction::Archive {
            threads: vec![key.clone()],
        })
        .unwrap();
    let failed = wait_for_event(&rx, Duration::from_secs(20), |e| match e {
        ServiceEvent::MutationFailed { mutation_id, .. } => Some(*mutation_id),
        _ => None,
    })
    .expect("the refusal is reported");
    // Reconciliation puts the thread back.
    assert!(wait_until(Duration::from_secs(20), || {
        thread_ids(app.store.as_ref(), id, "INBOX").contains(&thread)
    }));
    assert_eq!(app.outbox()[0].state, MutationState::Failed);

    assert!(app.service.retry_mutation(failed).unwrap());
    // Applied again at once, then accepted by the server.
    assert!(!thread_ids(app.store.as_ref(), id, "INBOX").contains(&thread));
    assert!(wait_until(Duration::from_secs(20), || app
        .outbox()
        .is_empty()));
    assert!(
        app.mock
            .thread(EMAIL, &thread)
            .iter()
            .all(|m| !m.has_label("INBOX"))
    );
    assert!(!thread_ids(app.store.as_ref(), id, "INBOX").contains(&thread));
    // Nothing left to retry.
    assert!(!app.service.retry_mutation(failed).unwrap());
}

#[test]
fn a_refused_send_can_be_retried_and_an_edited_draft_is_a_new_message() {
    let app = App::ready(3);
    let id = app.account;
    let rx = app.service.subscribe();

    let mut draft = app.service.new_draft(id).unwrap();
    draft.to = vec![Address::bare("priya.raman@northwind.example")];
    draft.subject = "Agenda".into();
    draft.body = "First version".into();
    app.mock.fail_next("/messages/send", 400, 1);
    app.service.send_draft(&draft).unwrap();
    let failed = wait_for_event(&rx, Duration::from_secs(20), |e| match e {
        ServiceEvent::MutationFailed { mutation_id, .. } => Some(*mutation_id),
        _ => None,
    })
    .expect("the refusal is reported");
    let sent = |subject: &str| {
        app.mock
            .messages(EMAIL)
            .into_iter()
            .filter(|m| m.has_label("SENT") && m.subject == subject)
            .collect::<Vec<_>>()
    };
    assert!(sent("Agenda").is_empty());
    let stored = app
        .store
        .list_drafts(AccountScope::One(id))
        .unwrap()
        .into_iter()
        .find(|d| d.subject == "Agenda")
        .expect("the draft is kept after a failed send");
    let first_id = stored
        .send_message_id
        .clone()
        .expect("marked by the attempt");

    // Saving the same content (a composer that does not carry the marker)
    // keeps the id; the retry goes out under it.
    let mut same = stored.clone();
    same.send_message_id = None;
    app.service.save_draft(&same).unwrap();
    assert!(app.service.retry_mutation(failed).unwrap());
    assert!(wait_until(Duration::from_secs(20), || sent("Agenda").len() == 1));
    assert_eq!(sent("Agenda")[0].message_id, format!("<{first_id}>"));
    assert!(wait_until(Duration::from_secs(20), || app
        .outbox()
        .is_empty()));

    // An edited draft loses the marker: it is a different message.
    let mut second = app.service.new_draft(id).unwrap();
    second.to = vec![Address::bare("priya.raman@northwind.example")];
    second.subject = "Agenda v2".into();
    second.body = "Draft".into();
    second.send_message_id = Some(first_id.clone());
    app.service.save_draft(&second).unwrap();
    let stored = app
        .store
        .list_drafts(AccountScope::One(id))
        .unwrap()
        .into_iter()
        .find(|d| d.subject == "Agenda v2")
        .unwrap();
    assert_eq!(stored.send_message_id, None, "callers cannot plant an id");
    app.service.send_draft(&stored).unwrap();
    assert!(wait_until(Duration::from_secs(20), || sent("Agenda v2")
        .len()
        == 1));
    assert_ne!(sent("Agenda v2")[0].message_id, format!("<{first_id}>"));
    assert_eq!(sent("Agenda").len(), 1);
}

// ---------------------------------------------------------------------------
// Scheduled send
// ---------------------------------------------------------------------------

fn schedule(rig: &Rig, draft: &Draft, send_at: Timestamp) -> MutationId {
    rig.store
        .apply_local_mutation(
            rig.id(),
            &Mutation::SendScheduled {
                draft_id: draft.id.clone(),
                send_at,
            },
            send_at,
        )
        .unwrap()
        .mutation_id
}

/// A scheduled send stays in the outbox until its time, through a restart,
/// and then leaves exactly once.
#[test]
fn a_scheduled_send_leaves_at_its_time_and_only_once() {
    let rig = Rig::new(0);
    let line = Line::new(rig.client());
    let engine = engine_on(&rig, &line, fast_tuning());
    engine.sync_once().unwrap();
    drain(&rig.rx);

    let draft = outgoing(&rig, "local:later-1", "Quarterly numbers");
    let send_at = Timestamp::now().plus(Duration::from_millis(1200));
    schedule(&rig, &draft, send_at);
    // However often the outbox runs, it does not leave early.
    for _ in 0..4 {
        assert_eq!(engine.outbox_once().unwrap().completed, 0);
        std::thread::sleep(Duration::from_millis(60));
    }
    assert!(sent_copies(&rig, "Quarterly numbers").is_empty());
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 0);
    assert_eq!(engine.next_outbox_due(), Some(send_at));
    let entry = &outbox(&rig)[0];
    assert!(entry.shows_in_outbox() && entry.mutation.is_send());
    assert_eq!(entry.mutation.sends_at(), Some(send_at));
    assert!(rig.store.get_draft(rig.id(), &draft.id).unwrap().is_some());

    // Quit and relaunch before it is due: still queued, still not sent.
    drop(engine);
    let engine = engine_on(&rig, &line, fast_tuning());
    engine.sync_once().unwrap();
    assert!(Timestamp::now() < send_at, "the test ran too slowly");
    assert!(sent_copies(&rig, "Quarterly numbers").is_empty());
    assert_eq!(outbox(&rig).len(), 1);

    assert!(wait_until(Duration::from_secs(5), || {
        engine.outbox_once().unwrap();
        outbox(&rig).is_empty()
    }));
    assert!(Timestamp::now() >= send_at);
    let delivered = sent_copies(&rig, "Quarterly numbers");
    assert_eq!(delivered.len(), 1);
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 1);
    assert!(rig.store.get_draft(rig.id(), &draft.id).unwrap().is_none());
    assert!(drain(&rig.rx).iter().any(|e| matches!(
        e,
        ServiceEvent::MessageSent { message_id, .. } if message_id.as_str() == delivered[0].id
    )));
    // Running on changes nothing.
    engine.sync_once().unwrap();
    assert_eq!(sent_copies(&rig, "Quarterly numbers").len(), 1);
}

/// The duplicate-send protection of ordinary sends covers scheduled ones:
/// an overdue message (the Mac was off) whose answer is lost is looked up,
/// not sent again, also across a crash.
#[test]
fn an_overdue_scheduled_send_whose_answer_was_lost_is_not_repeated() {
    let rig = Rig::new(0);
    let line = Line::new(rig.client());
    let draft = outgoing(&rig, "local:later-2", "Overdue report");
    let overdue = Timestamp::now().minus(Duration::from_secs(3600));
    let entry = schedule(&rig, &draft, overdue);

    // First start after the scheduled time: it is sent right away.
    let engine = engine_on(&rig, &line, fast_tuning());
    line.lose_send_answer.store(true, Ordering::SeqCst);
    // (The cycle itself succeeds or reports the lost answer; either way the
    // message reached Gmail.)
    let _ = engine.sync_once();
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 1);
    assert_eq!(sent_copies(&rig, "Overdue report").len(), 1);
    let marked = rig.store.get_draft(rig.id(), &draft.id).unwrap().unwrap();
    assert!(marked.send_message_id.is_some(), "marked before sending");

    // A crash right then: the entry is back as it was queued.
    drop(engine);
    rig.store.cancel_mutation(entry).unwrap();
    schedule(&rig, &draft, overdue);
    assert_eq!(outbox(&rig)[0].attempts, 0);

    let engine = engine_on(&rig, &line, fast_tuning());
    assert!(wait_until(Duration::from_secs(5), || {
        engine.outbox_once().unwrap();
        outbox(&rig).is_empty()
    }));
    assert_eq!(sent_copies(&rig, "Overdue report").len(), 1, "sent once");
    assert_eq!(line.sends_attempted.load(Ordering::SeqCst), 1);
    assert!(rig.store.get_draft(rig.id(), &draft.id).unwrap().is_none());
}

/// Every upload of one draft carries the same `Message-ID`, whatever the
/// composer round-trips and however often the text changes: that is what
/// lets a backend whose upload answer was lost (IMAP `APPEND`) recognise
/// the copy the server already has instead of leaving a second draft.
#[test]
fn every_upload_of_a_draft_carries_the_same_message_id() {
    let app = App::ready(3);
    let id = app.account;
    let uploaded = |subject: &str, body: &str| {
        app.mock
            .drafts(EMAIL)
            .into_iter()
            .map(|(_, m)| m)
            .find(|m| m.subject == subject && m.plain.as_deref().is_some_and(|p| p.contains(body)))
    };
    let wait_for = |subject: &str, body: &str| {
        assert!(
            wait_until(Duration::from_secs(20), || uploaded(subject, body)
                .is_some()),
            "{subject} / {body} was not uploaded"
        );
        uploaded(subject, body).unwrap().message_id
    };

    // The composer keeps its own copy of the draft and saves that; it never
    // sees what the service stored alongside.
    let mut composer = app.service.new_draft(id).unwrap();
    composer.to = vec![Address::bare("priya.raman@northwind.example")];
    composer.subject = "Stable".into();
    composer.body = "First version".into();
    app.service.save_draft(&composer).unwrap();
    let first = wait_for("Stable", "First version");
    let domain = format!("@{}>", EMAIL.rsplit('@').next().unwrap());
    assert!(
        first.starts_with("<draft-") && first.ends_with(&domain),
        "{first}"
    );

    composer.body = "Second version".into();
    composer.upload_message_id = None;
    app.service.save_draft(&composer).unwrap();
    assert_eq!(wait_for("Stable", "Second version"), first);
    // A caller cannot swap the id either: what is stored wins.
    composer.body = "Third version".into();
    composer.upload_message_id = Some("planted@example.com".into());
    app.service.save_draft(&composer).unwrap();
    assert_eq!(wait_for("Stable", "Third version"), first);
    let stable: Vec<_> = app
        .mock
        .drafts(EMAIL)
        .into_iter()
        .filter(|(_, m)| m.subject == "Stable")
        .collect();
    assert_eq!(stable.len(), 1, "one draft on the server");

    // Another draft has another id.
    let mut other = app.service.new_draft(id).unwrap();
    other.to = composer.to.clone();
    other.subject = "Other".into();
    other.body = "Something else".into();
    app.service.save_draft(&other).unwrap();
    assert_ne!(wait_for("Other", "Something else"), first);

    // The message is sent under an id of its own.
    app.service.send_draft(&composer).unwrap();
    let sent = || {
        app.mock
            .messages(EMAIL)
            .into_iter()
            .find(|m| m.has_label("SENT") && m.subject == "Stable")
    };
    assert!(wait_until(Duration::from_secs(20), || sent().is_some()));
    let sent = sent().unwrap();
    assert_ne!(sent.message_id, first);
    assert!(
        !sent.message_id.starts_with("<draft-"),
        "{}",
        sent.message_id
    );
}
