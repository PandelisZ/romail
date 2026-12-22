//! Window-level tests of the reader, driven through GPUI's test harness.
//!
//! The demo provider has no attachment bytes and only plain-text bodies, so
//! these tests wrap it in a [`MailService`] that can serve a rich body, hand
//! out attachment files and fail on demand. Quick Look and "open with the
//! default app" are replaced by a recorder.

mod hang_guard;

use gpui::{Entity, TestAppContext, VisualTestContext, px, size};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::state::{AppState, Services};
use rumomail_app::ui::reader::attachments::AttachmentOpener;
use rumomail_app::ui::reader::extras::{Choice, unsubscribe_target};
use rumomail_app::ui::reader::{Reader, default_expanded, sample, set_printer};
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};
use rumomail_app::ui::thread_list::label_picker::PickerKind;
use rumomail_app::ui::thread_list::views::{MailViews, ViewsEvent};
use rumomail_core::backend::LabelSpec;
use rumomail_core::labels::ReservedLabel;
use rumomail_core::mutation::{ActionReceipt, MailAction};
use rumomail_core::mutation::{LabelDelta, Mutation, MutationState, PendingMutation};
use rumomail_core::platform::{PrintDocument, Printer};
use rumomail_core::query::MailboxView;
use rumomail_core::query::{AccountScope, PageRequest, ThreadPage, ThreadQuery};
use rumomail_core::service::BlockOutcome;
use rumomail_core::service::{AuthFlow, MailService, SendReceipt};
use rumomail_core::store::MailStore;
use rumomail_core::unsubscribe::{MailtoTarget, UnsubscribeInfo, UnsubscribeOutcome};
use rumomail_core::{
    Account, AccountId, Attachment, CancelToken, ComposeMode, Draft, DraftId, Error, Label,
    LabelId, MessageBody, MessageId, MutationId, RenderedBody, Result, ServiceEvent, SyncStatus,
    ThreadDetail, ThreadKey,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Counts the bytes this test binary has allocated, for the large-mail
/// measurement (V1). Everything else is the system allocator.
struct CountingAlloc;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged to the system allocator.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: `pointer` came from `alloc` above with this layout.
        unsafe { System.dealloc(pointer, layout) };
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged to the system allocator.
        let new = unsafe { System.realloc(pointer, layout, new_size) };
        if !new.is_null() {
            if new_size >= layout.size() {
                let grown = new_size - layout.size();
                let live = LIVE_BYTES.fetch_add(grown, Ordering::Relaxed) + grown;
                PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh empty directory for one test's files.
fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rumomail-reader-test-{}-{}-{name}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The demo service with the parts the demo cannot do.
struct TestService {
    inner: DemoProvider,
    /// Serve [`sample::rich_body`] for every message.
    rich_bodies: bool,
    /// Serve a body of this many paragraphs for every message.
    huge_bodies: Option<usize>,
    /// Add a file that would run code to every message with attachments.
    add_risky_attachment: bool,
    /// Where `fetch_attachment` writes files (`None`: fail like the demo).
    attachments_dir: Option<PathBuf>,
    fail_loads: AtomicBool,
    /// Serve a cached copy without bodies (as a real cache holds a thread
    /// whose bodies have not been downloaded yet).
    cached_without_bodies: AtomicBool,
    fetched: Mutex<Vec<String>>,
    /// Serve this HTML as the body of every message, converted by the real
    /// sanitising renderer.
    html_body: Option<Arc<String>>,
    /// The only conversation that gets `html_body` (`None`: none does).
    html_thread: Mutex<Option<ThreadKey>>,
    /// Give `html_thread` one unread message per entry (copies of its last
    /// one), each with its own HTML (over `html_body`).
    html_bodies: Option<Vec<Arc<String>>>,
    /// Every conversation gets `html_body` (on its newest message).
    html_everywhere: bool,
    /// Every `load_thread`, in order.
    loads: Mutex<Vec<ThreadKey>>,
    /// Give `html_thread` this many unread messages (copies of its last
    /// one), each with `html_body`: a long conversation.
    thread_messages: Option<usize>,
    /// How long the last `render_body` of an HTML body took.
    render_time: Mutex<Option<Duration>>,
    /// Serve this rendered body for every message (corpus mail).
    display_body: Option<RenderedBody>,
    /// Scheduled sends moved with `reschedule_send` ("Send now").
    rescheduled: Mutex<Vec<DraftId>>,
    /// Give every message these parts (a corpus message's attachments);
    /// `fetch_attachment` serves their real bytes.
    corpus_parts: Option<Vec<rumomail_gmail::mime::parse::RawAttachment>>,
    /// Give every message this body (a corpus message's), rendered by the
    /// production renderer (`render_body_with`).
    corpus_body: Option<MessageBody>,
}

impl TestService {
    fn new(inner: &DemoProvider) -> Self {
        Self {
            inner: inner.clone(),
            rich_bodies: false,
            huge_bodies: None,
            add_risky_attachment: false,
            attachments_dir: None,
            fail_loads: AtomicBool::new(false),
            cached_without_bodies: AtomicBool::new(false),
            fetched: Mutex::new(Vec::new()),
            html_body: None,
            html_thread: Mutex::new(None),
            html_bodies: None,
            html_everywhere: false,
            loads: Mutex::new(Vec::new()),
            thread_messages: None,
            render_time: Mutex::new(None),
            display_body: None,
            rescheduled: Mutex::new(Vec::new()),
            corpus_parts: None,
            corpus_body: None,
        }
    }
}

impl MailService for TestService {
    fn subscribe(&self) -> rumomail_core::async_channel::Receiver<ServiceEvent> {
        self.inner.subscribe()
    }
    fn store(&self) -> Arc<dyn MailStore> {
        MailService::store(&self.inner)
    }
    fn start(&self) -> Result<()> {
        self.inner.start()
    }
    fn shutdown(&self) {
        self.inner.shutdown();
    }
    fn begin_add_account(&self) -> Result<AuthFlow> {
        self.inner.begin_add_account()
    }
    fn cancel_add_account(&self, flow_id: u64) {
        self.inner.cancel_add_account(flow_id);
    }
    fn remove_account(&self, account: AccountId) -> Result<()> {
        self.inner.remove_account(account)
    }
    fn update_account(&self, account: &Account) -> Result<()> {
        MailService::update_account(&self.inner, account)
    }
    fn sync_now(&self, account: Option<AccountId>) {
        self.inner.sync_now(account);
    }
    fn sync_status(&self, account: AccountId) -> SyncStatus {
        self.inner.sync_status(account)
    }
    fn load_thread(&self, key: &ThreadKey) -> Result<ThreadDetail> {
        if self.fail_loads.load(Ordering::SeqCst) {
            return Err(Error::Config("the network is unreachable".into()));
        }
        self.loads.lock().unwrap().push(key.clone());
        let mut detail = self.inner.load_thread(key)?;
        if let Some(parts) = &self.corpus_parts {
            for entry in &mut detail.messages {
                entry.message.attachments = parts.iter().map(|p| p.meta.clone()).collect();
            }
        }
        if let Some(body) = &self.corpus_body {
            for entry in &mut detail.messages {
                entry.body = Some(body.clone());
            }
        }
        if self.add_risky_attachment {
            for entry in &mut detail.messages {
                if !entry.message.attachments.is_empty() {
                    entry.message.attachments.push(Attachment {
                        id: "risky".into(),
                        part_id: "9".into(),
                        filename: "invoice viewer.html".into(),
                        mime_type: "text/html".into(),
                        size: 2_048,
                        content_id: None,
                        inline: false,
                    });
                }
            }
        }
        if let Some(html) = &self.html_body
            && (self.html_everywhere || self.html_thread.lock().unwrap().as_ref() == Some(key))
            && let Some(last) = detail.messages.last_mut()
        {
            last.body = Some(MessageBody {
                plain: None,
                html: Some(html.as_ref().clone()),
            });
            if let Some(count) = self.thread_messages {
                let template = last.clone();
                detail.messages = (0..count)
                    .map(|n| {
                        let mut entry = template.clone();
                        entry.message.id = MessageId::new(format!("{}-{n}", template.message.id));
                        if !entry.message.is_unread() {
                            entry.message.label_ids.push(LabelId::new("UNREAD"));
                        }
                        entry
                    })
                    .collect();
            }
        }
        if let Some(bodies) = &self.html_bodies
            && self.html_thread.lock().unwrap().as_ref() == Some(key)
            && let Some(template) = detail.messages.last().cloned()
        {
            detail.messages = bodies
                .iter()
                .enumerate()
                .map(|(n, html)| {
                    let mut entry = template.clone();
                    entry.message.id = MessageId::new(format!("{}-{n}", template.message.id));
                    if !entry.message.is_unread() {
                        entry.message.label_ids.push(LabelId::new("UNREAD"));
                    }
                    entry.body = Some(MessageBody {
                        plain: None,
                        html: Some(html.as_ref().clone()),
                    });
                    entry
                })
                .collect();
        }
        Ok(detail)
    }
    fn render_body_with(
        &self,
        body: &MessageBody,
        options: &rumomail_core::RenderOptions,
    ) -> RenderedBody {
        if self.corpus_body.is_some() {
            return rumomail_gmail::mime::render_body_with(body, options);
        }
        self.render_body(body)
    }
    fn load_thread_cached(&self, key: &ThreadKey) -> Result<Option<ThreadDetail>> {
        if !self.cached_without_bodies.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let mut detail = self.inner.load_thread(key)?;
        for entry in &mut detail.messages {
            entry.body = None;
        }
        Ok(Some(detail))
    }
    fn render_body(&self, body: &MessageBody) -> RenderedBody {
        if let Some(display) = &self.display_body {
            return display.clone();
        }
        if (self.html_body.is_some() || self.html_bodies.is_some()) && body.html.is_some() {
            // The production path: sanitise and convert the HTML.
            let started = Instant::now();
            let rendered = rumomail_gmail::mime::render::render_body(body);
            *self.render_time.lock().unwrap() = Some(started.elapsed());
            return rendered;
        }
        if let Some(paragraphs) = self.huge_bodies {
            RenderedBody {
                blocks: (0..paragraphs)
                    .map(|n| rumomail_core::BodyBlock::Paragraph {
                        spans: vec![rumomail_core::TextSpan::plain(format!(
                            "Section {n}. The quarterly figures are attached, with the notes \
                             from finance and the open questions for the next review."
                        ))],
                    })
                    .collect(),
                ..Default::default()
            }
        } else if self.rich_bodies {
            sample::rich_body()
        } else {
            self.inner.render_body(body)
        }
    }
    fn fetch_attachment(
        &self,
        account: AccountId,
        message: &MessageId,
        part_id: &str,
        cancel: &CancelToken,
    ) -> Result<PathBuf> {
        let Some(dir) = &self.attachments_dir else {
            return self
                .inner
                .fetch_attachment(account, message, part_id, cancel);
        };
        self.fetched.lock().unwrap().push(part_id.to_owned());
        let path = dir.join(format!("part-{part_id}.bin"));
        let corpus_part = self
            .corpus_parts
            .as_ref()
            .and_then(|parts| parts.iter().find(|p| p.meta.part_id == part_id));
        match corpus_part {
            Some(part) => std::fs::write(&path, &part.data),
            None => std::fs::write(&path, format!("bytes of part {part_id}")),
        }
        .map_err(Error::from)?;
        Ok(path)
    }
    fn search_remote(
        &self,
        account: AccountId,
        query: &str,
        page: &PageRequest,
        page_token: Option<&str>,
    ) -> Result<(ThreadPage, Option<String>)> {
        self.inner.search_remote(account, query, page, page_token)
    }
    fn apply(&self, action: &MailAction) -> Result<ActionReceipt> {
        self.inner.apply(action)
    }
    fn undo(&self, receipt: &ActionReceipt) -> Result<()> {
        self.inner.undo(receipt)
    }
    fn cancel_mutation(&self, id: MutationId) -> Result<bool> {
        MailService::cancel_mutation(&self.inner, id)
    }
    fn create_label(&self, account: AccountId, spec: &LabelSpec) -> Result<Label> {
        self.inner.create_label(account, spec)
    }
    fn update_label(&self, account: AccountId, id: &LabelId, spec: &LabelSpec) -> Result<Label> {
        self.inner.update_label(account, id, spec)
    }
    fn delete_label(&self, account: AccountId, id: &LabelId) -> Result<()> {
        MailService::delete_label(&self.inner, account, id)
    }
    fn new_draft(&self, account: AccountId) -> Result<Draft> {
        self.inner.new_draft(account)
    }
    fn new_reply(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
        mode: ComposeMode,
    ) -> Result<Draft> {
        self.inner.new_reply(thread, message, mode)
    }
    fn save_draft(&self, draft: &Draft) -> Result<()> {
        MailService::save_draft(&self.inner, draft)
    }
    fn discard_draft(&self, account: AccountId, id: &DraftId) -> Result<()> {
        self.inner.discard_draft(account, id)
    }
    fn send_draft(&self, draft: &Draft) -> Result<SendReceipt> {
        self.inner.send_draft(draft)
    }
    fn undo_send(&self, receipt: &SendReceipt) -> Result<bool> {
        self.inner.undo_send(receipt)
    }
    fn retry_mutation(&self, id: MutationId) -> Result<bool> {
        MailService::retry_mutation(&self.inner, id)
    }
    fn retry_all_failed(&self, scope: AccountScope) -> Result<u32> {
        self.inner.retry_all_failed(scope)
    }
    fn cancel_scheduled_send(&self, account: AccountId, draft: &DraftId) -> Result<bool> {
        self.inner.cancel_scheduled_send(account, draft)
    }
    fn reschedule_send(
        &self,
        _account: AccountId,
        draft: &DraftId,
        _send_at: rumomail_core::Timestamp,
    ) -> Result<SendReceipt> {
        self.rescheduled.lock().unwrap().push(draft.clone());
        Err(Error::Config("recorded".into()))
    }
    fn unsubscribe(
        &self,
        thread: &ThreadKey,
        message: &MessageId,
        cancel: &CancelToken,
    ) -> Result<UnsubscribeOutcome> {
        self.inner.unsubscribe(thread, message, cancel)
    }
    fn block_sender(&self, account: AccountId, email: &str) -> Result<BlockOutcome> {
        MailService::block_sender(&self.inner, account, email)
    }
    fn unblock_sender(&self, account: AccountId, email: &str) -> Result<bool> {
        MailService::unblock_sender(&self.inner, account, email)
    }
}

/// Records what would have been handed to Quick Look / `open`.
#[derive(Default)]
struct RecordingOpener {
    previewed: Mutex<Vec<PathBuf>>,
    opened: Mutex<Vec<PathBuf>>,
}

impl AttachmentOpener for RecordingOpener {
    fn preview(&self, path: &Path) -> std::io::Result<()> {
        self.previewed.lock().unwrap().push(path.to_owned());
        Ok(())
    }
    fn open(&self, path: &Path) -> std::io::Result<()> {
        self.opened.lock().unwrap().push(path.to_owned());
        Ok(())
    }
}

struct Fixture {
    shell: Entity<Shell>,
    reader: Entity<Reader>,
    provider: DemoProvider,
    service: Arc<TestService>,
    opener: Arc<RecordingOpener>,
    _engine: EngineUse,
}

/// The layout engine is process-wide and every layout now has a budget: a
/// test that holds it on purpose (a mail too slow to lay out) runs alone,
/// so the others' layouts never find it busy past their budgets.
static ENGINE: std::sync::RwLock<()> = std::sync::RwLock::new(());

enum EngineUse {
    Shared(#[allow(dead_code)] std::sync::RwLockReadGuard<'static, ()>),
    Alone(#[allow(dead_code)] std::sync::RwLockWriteGuard<'static, ()>),
    /// A second fixture of the same test: the first one holds it.
    Again,
}

thread_local! {
    static ENGINE_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl EngineUse {
    fn take(alone: bool) -> EngineUse {
        if ENGINE_HELD.with(|held| held.replace(true)) {
            return EngineUse::Again;
        }
        if alone {
            EngineUse::Alone(
                ENGINE
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            )
        } else {
            EngineUse::Shared(
                ENGINE
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            )
        }
    }
}

impl Drop for EngineUse {
    fn drop(&mut self) {
        if !matches!(self, EngineUse::Again) {
            ENGINE_HELD.with(|held| held.set(false));
        }
    }
}

fn open_with(
    configure: impl FnOnce(&mut TestService),
    cx: &mut TestAppContext,
) -> (Fixture, &mut VisualTestContext) {
    open_with_saved(configure, None, false, cx)
}

/// [`open_with`], with `saved` as the `ui-state.json` read at launch (kept
/// in memory); `alone`: no other test lays mail out meanwhile.
fn open_with_saved(
    configure: impl FnOnce(&mut TestService),
    saved: Option<rumomail_app::persist::UiState>,
    alone: bool,
    cx: &mut TestAppContext,
) -> (Fixture, &mut VisualTestContext) {
    let engine = EngineUse::take(alone);
    // No window test may run for ever (T1).
    hang_guard::arm();
    let provider = DemoProvider::with_size(60);
    let mut service = TestService::new(&provider);
    configure(&mut service);
    let service = Arc::new(service);
    cx.update(|cx| {
        let mut services = Services::from_demo(&provider, DemoAi::instant());
        services.service = service.clone();
        // HTML mail opens as designed by default; most of these tests are
        // about the readable renderer, the full-HTML ones turn it back on.
        services.config.reading.full_html = false;
        AppState::install(services, cx);
        app::init(
            &LaunchOptions {
                dark: Some(true),
                ..Default::default()
            },
            cx,
        );
        if let Some(saved) = saved {
            rumomail_app::persist::install(None, saved, cx);
        }
    });
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    let reader = shell.read_with(cx, |shell, _| shell.reader().clone());
    let opener = Arc::new(RecordingOpener::default());
    reader.update(cx, |reader, _| reader.set_opener(opener.clone()));
    (
        Fixture {
            shell,
            reader,
            provider,
            service,
            opener,
            _engine: engine,
        },
        cx,
    )
}

fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

fn type_text(cx: &mut VisualTestContext, text: &str) {
    for ch in text.chars() {
        cx.simulate_keystrokes(&ch.to_string());
    }
    cx.run_until_parked();
}

fn toasts(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Vec<String> {
    shell.read_with(cx, |shell, cx| {
        shell
            .toasts()
            .read(cx)
            .messages()
            .iter()
            .map(ToString::to_string)
            .collect()
    })
}

fn focused_pane(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<Pane> {
    let shell = shell.clone();
    cx.update(|window, cx| shell.read(cx).focused_pane(window, cx))
}

/// Inbox threads with their details, newest first.
fn inbox_details(provider: &DemoProvider) -> Vec<ThreadDetail> {
    provider
        .list_threads(
            &ThreadQuery::inbox(AccountScope::All),
            &PageRequest::top(200),
        )
        .unwrap()
        .threads
        .iter()
        .map(|thread| provider.load_thread(&thread.key).unwrap())
        .collect()
}

/// Show `key` in the reader and put the keyboard there.
fn read_thread(fixture: &Fixture, key: &ThreadKey, cx: &mut VisualTestContext) {
    fixture.shell.update_in(cx, |shell, window, cx| {
        shell.mailbox().update(cx, |mailbox, cx| {
            mailbox.set_open_thread(Some(key.clone()), cx)
        });
        shell.focus_pane(Pane::Reader, window, cx);
    });
    cx.run_until_parked();
    let shown = fixture.reader.read_with(cx, |reader, _| {
        reader
            .thread()
            .map(|thread| thread.detail.summary.key.clone())
    });
    assert_eq!(shown.as_ref(), Some(key), "the reader shows the thread");
    assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::Reader));
}

fn summary_unread(provider: &DemoProvider, key: &ThreadKey) -> bool {
    provider
        .get_thread_summaries(std::slice::from_ref(key))
        .unwrap()[0]
        .unread
}

#[gpui::test]
fn read_messages_start_collapsed_and_n_p_walk_the_conversation(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let key = inbox_details(&fixture.provider)
        .into_iter()
        .find(|detail| detail.messages.len() >= 3)
        .expect("a conversation with several messages")
        .summary
        .key;
    // Read it elsewhere first, so only the newest message opens.
    fixture
        .provider
        .apply(&MailAction::SetRead {
            threads: vec![key.clone()],
            read: true,
        })
        .unwrap();
    cx.run_until_parked();
    let detail = fixture.provider.load_thread(&key).unwrap();
    assert!(detail.messages.iter().all(|m| !m.message.is_unread()));
    let count = detail.messages.len();
    read_thread(&fixture, &detail.summary.key, cx);
    let reader = &fixture.reader;

    reader.read_with(cx, |reader, _| {
        let thread = reader.thread().unwrap();
        assert_eq!(thread.messages.len(), count);
        assert_eq!(thread.messages.len(), count);
        assert_eq!(reader.expanded(), default_expanded(&detail).as_slice());
        // Only the newest is open, and that is where the cursor starts.
        assert_eq!(reader.expanded().iter().filter(|open| **open).count(), 1);
        assert_eq!(reader.message_cursor(), count - 1);
        // Collapsed cards have a one-line preview ready.
        for message in &thread.messages {
            assert!(!message.from_name.is_empty());
            assert!(message.recipients.starts_with("to "));
            assert!(!message.snippet.contains('\n'));
        }
    });

    // `p` goes back one message and opens it; the others stay as they were.
    keys(cx, "p");
    reader.read_with(cx, |reader, _| {
        assert_eq!(reader.message_cursor(), count - 2);
        assert!(reader.expanded()[count - 2] && reader.expanded()[count - 1]);
        assert!(!reader.expanded()[0]);
    });
    // Back to the first message (one more `p` would go on to the
    // previous conversation: see `palette_search.rs`).
    for _ in 0..count - 2 {
        keys(cx, "p");
    }
    assert_eq!(reader.read_with(cx, |reader, _| reader.message_cursor()), 0);
    keys(cx, "n");
    assert_eq!(reader.read_with(cx, |reader, _| reader.message_cursor()), 1);
    for _ in 1..count - 1 {
        keys(cx, "n");
    }
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.message_cursor()),
        count - 1,
        "`n` walks to the newest message"
    );
    assert!(reader.read_with(cx, |reader, _| reader.expanded().iter().all(|open| *open)));

    // `enter` folds the current message away and brings it back.
    keys(cx, "enter");
    assert!(!reader.read_with(cx, |reader, _| reader.expanded()[count - 1]));
    keys(cx, "o");
    assert!(reader.read_with(cx, |reader, _| reader.expanded()[count - 1]));

    // `:` collapses everything, `;` expands everything.
    keys(cx, ":");
    assert!(reader.read_with(cx, |reader, _| reader.expanded().iter().all(|open| !*open)));
    keys(cx, ";");
    assert!(reader.read_with(cx, |reader, _| reader.expanded().iter().all(|open| *open)));

    // A change to the thread (star) refreshes it in place: nothing folds.
    keys(cx, ": p enter");
    let before = reader.read_with(cx, |reader, _| {
        (reader.expanded().to_vec(), reader.message_cursor())
    });
    keys(cx, "s");
    reader.read_with(cx, |reader, _| {
        assert_ne!(
            reader.thread().unwrap().detail.summary.starred,
            detail.summary.starred
        );
        assert_eq!(
            (reader.expanded().to_vec(), reader.message_cursor()),
            before
        );
    });
}

#[gpui::test]
fn unread_messages_open_expanded_and_reading_marks_the_thread_read(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let detail = inbox_details(&fixture.provider)
        .into_iter()
        .find(|detail| detail.summary.unread)
        .expect("an unread conversation");
    let key = detail.summary.key.clone();
    assert!(summary_unread(&fixture.provider, &key));

    // In the background, a preview is not looked at: still unread.
    fixture.shell.update(cx, |shell, cx| {
        shell.mailbox().update(cx, |mailbox, cx| {
            mailbox.set_open_thread(Some(key.clone()), cx)
        });
    });
    cx.run_until_parked();
    assert!(
        summary_unread(&fixture.provider, &key),
        "a preview in a background window is not marked read"
    );

    // Shown in the preview without focus, window in front: looking at it
    // marks it read.
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    fixture.shell.update(cx, |shell, cx| {
        shell.mailbox().update(cx, |mailbox, cx| {
            mailbox.set_open_thread(Some(key.clone()), cx)
        });
    });
    cx.run_until_parked();
    assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::ThreadList));
    assert!(
        !summary_unread(&fixture.provider, &key),
        "a conversation seen in the preview is marked read"
    );
    fixture.reader.read_with(cx, |reader, _| {
        assert_eq!(reader.expanded(), default_expanded(&detail).as_slice());
        let first_unread = detail
            .messages
            .iter()
            .position(|m| m.message.is_unread())
            .unwrap();
        assert!(reader.expanded()[first_unread]);
        assert_eq!(
            reader.message_cursor(),
            first_unread,
            "starts at the first new message"
        );
    });

    // Moving into the reader marks it read, without an undo toast.
    read_thread(&fixture, &key, cx);
    assert!(!summary_unread(&fixture.provider, &key));
    assert!(toasts(&fixture.shell, cx).is_empty());
    // The messages that were new stay open while it is on screen.
    let open_before = default_expanded(&detail);
    fixture.reader.read_with(cx, |reader, _| {
        assert_eq!(reader.expanded(), open_before.as_slice());
    });

    // "Mark unread" from the reader sticks: it is not marked read again.
    keys(cx, "shift-u");
    cx.run_until_parked();
    assert!(summary_unread(&fixture.provider, &key));
}

#[gpui::test]
fn recipient_details_slide_open_and_closed(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let detail = inbox_details(&fixture.provider).remove(0);
    read_thread(&fixture, &detail.summary.key, cx);
    let reader = &fixture.reader;
    let cursor = reader.read_with(cx, |reader, _| reader.message_cursor());
    let settle = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..40 {
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(16));
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
    };

    // Opening: the state flips at once, the panel then slides in.
    keys(cx, "i");
    reader.read_with(cx, |reader, _| {
        assert!(reader.details_shown(cursor));
        let progress = reader.details_sliding(cursor).expect("sliding open");
        assert!(progress < 1., "starts closed, got {progress}");
    });
    settle(cx);
    reader.read_with(cx, |reader, _| {
        assert!(reader.details_shown(cursor));
        assert_eq!(reader.details_sliding(cursor), None, "at rest, open");
    });

    // Closing slides back out the same way.
    keys(cx, "i");
    reader.read_with(cx, |reader, _| {
        assert!(!reader.details_shown(cursor));
        assert!(reader.details_sliding(cursor).is_some_and(|p| p > 0.));
    });
    settle(cx);
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.details_sliding(cursor)),
        None
    );
}

#[gpui::test]
fn details_quotes_links_and_copy_work_from_the_keyboard(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|service| service.rich_bodies = true, cx);
    let detail = inbox_details(&fixture.provider).remove(0);
    read_thread(&fixture, &detail.summary.key, cx);
    let reader = &fixture.reader;
    let cursor = reader.read_with(cx, |reader, _| reader.message_cursor());

    reader.read_with(cx, |reader, _| {
        let message = &reader.thread().unwrap().messages[cursor];
        assert_eq!(message.body.folds.len(), 1, "the trailing quote folds");
        assert_eq!(message.body.blocked_remote_images, 3);
        assert_eq!(message.body.links.len(), 3);
        assert!(!reader.quotes_shown(cursor) && !reader.details_shown(cursor));
    });

    // `i`: recipient details; `q`: the quoted text.
    keys(cx, "i");
    assert!(reader.read_with(cx, |reader, _| reader.details_shown(cursor)));
    keys(cx, "i q");
    reader.read_with(cx, |reader, _| {
        assert!(!reader.details_shown(cursor));
        assert!(reader.quotes_shown(cursor));
    });
    keys(cx, "q");
    assert!(!reader.read_with(cx, |reader, _| reader.quotes_shown(cursor)));

    // Copy the message as text, quoted part included.
    keys(cx, if cfg!(windows) { "ctrl-c" } else { "cmd-c" });
    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap();
    assert!(copied.contains("Launch checklist"), "{copied}");
    assert!(copied.contains("cargo test --workspace"));
    assert!(copied.contains("> "), "quotes are marked: {copied}");
    assert!(!copied.contains('<'), "no markup: {copied}");

    // Nothing opened so far: links need an explicit choice.
    assert_eq!(cx.opened_url(), None);

    // `w` lists the links by text and real destination.
    keys(cx, "w");
    let picker = reader
        .read_with(cx, |reader, _| reader.link_picker().cloned())
        .expect("`w` opens the link picker");
    assert_eq!(
        focused_pane(&fixture.shell, cx),
        None,
        "focus is in the picker"
    );
    let items = picker.read_with(cx, |picker, _| {
        picker
            .items()
            .iter()
            .map(|item| (item.title.to_string(), item.detail.to_string()))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        items,
        vec![
            ("the rollout doc".to_owned(), "docs.example.com".to_owned()),
            (
                "status.example.com".to_owned(),
                "status.example.com".to_owned()
            ),
            (
                "accounts.example.com".to_owned(),
                "goes to login.example-accounts.test".to_owned()
            ),
        ]
    );
    // Escape opens nothing.
    keys(cx, "escape");
    assert!(reader.read_with(cx, |reader, _| reader.link_picker().is_none()));
    assert_eq!(cx.opened_url(), None);
    assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::Reader));

    // Typing filters (letters are not mail shortcuts here); enter opens.
    keys(cx, "w");
    type_text(cx, "status");
    keys(cx, "enter");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://status.example.com/rumomail")
    );
    assert!(reader.read_with(cx, |reader, _| reader.link_picker().is_none()));
    assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::Reader));
    // The thread is still here: nothing was archived or starred by typing.
    let after = fixture
        .provider
        .get_thread_summaries(std::slice::from_ref(&detail.summary.key))
        .unwrap()
        .remove(0);
    assert!(after.in_inbox());
    assert_eq!(after.starred, detail.summary.starred);
}

#[gpui::test]
fn attachments_are_previewed_opened_and_saved_on_request(cx: &mut TestAppContext) {
    let files = temp_dir("attachments");
    let downloads = temp_dir("downloads");
    let (fixture, cx) = open_with(
        |service| {
            service.attachments_dir = Some(files.clone());
            service.add_risky_attachment = true;
        },
        cx,
    );
    let detail = inbox_details(&fixture.provider)
        .into_iter()
        .find(|detail| {
            detail
                .messages
                .last()
                .is_some_and(|m| !m.message.attachments.is_empty())
        })
        .expect("a conversation whose newest message has an attachment");
    let last = detail.messages.len() - 1;
    let real = detail.messages[last].message.attachments[0].clone();
    read_thread(&fixture, &detail.summary.key, cx);
    let reader = &fixture.reader;

    reader.read_with(cx, |reader, _| {
        let shown = &reader.thread().unwrap().messages[last].attachments;
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0].name.as_ref(), real.filename);
        assert!(!shown[0].risky);
        assert!(shown[1].risky, "an HTML file runs script when opened");
        assert_eq!(reader.attachment_cursor(), None);
    });
    // Showing the thread downloads nothing.
    assert!(fixture.service.fetched.lock().unwrap().is_empty());

    // `.` selects the first attachment; `enter` previews it.
    keys(cx, ".");
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.attachment_cursor()),
        Some((last, 0))
    );
    keys(cx, "enter");
    let fetched_path = files.join(format!("part-{}.bin", real.part_id));
    assert_eq!(
        *fixture.opener.previewed.lock().unwrap(),
        vec![fetched_path.clone()]
    );
    assert!(fixture.opener.opened.lock().unwrap().is_empty());
    assert!(
        reader.read_with(cx, |reader, _| reader.expanded()[last]),
        "enter acted on the attachment, not on the message"
    );

    // `shift-o` opens it in its default application.
    keys(cx, "shift-o");
    assert_eq!(
        *fixture.opener.opened.lock().unwrap(),
        vec![fetched_path.clone()]
    );

    // `d` asks where to save, then copies the file there.
    cx.simulate_keystrokes("d");
    cx.run_until_parked();
    assert!(cx.did_prompt_for_new_path());
    let destination = downloads.join("saved copy.pdf");
    cx.simulate_new_path_selection(|_| Some(destination.clone()));
    cx.run_until_parked();
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        format!("bytes of part {}", real.part_id)
    );
    assert!(
        toasts(&fixture.shell, cx)
            .iter()
            .any(|toast| toast.starts_with("Saved") && toast.contains(&real.filename)),
        "{:?}",
        toasts(&fixture.shell, cx)
    );

    // Dismissing the save dialog saves nothing.
    cx.simulate_keystrokes("d");
    cx.run_until_parked();
    cx.simulate_new_path_selection(|_| None);
    cx.run_until_parked();
    assert_eq!(std::fs::read_dir(&downloads).unwrap().count(), 1);

    // The risky file: never previewed or opened, only saved.
    keys(cx, ".");
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.attachment_cursor()),
        Some((last, 1))
    );
    let fetched_before = fixture.service.fetched.lock().unwrap().len();
    keys(cx, "enter shift-o");
    assert_eq!(fixture.opener.previewed.lock().unwrap().len(), 1);
    assert_eq!(fixture.opener.opened.lock().unwrap().len(), 1);
    assert_eq!(
        fixture.service.fetched.lock().unwrap().len(),
        fetched_before,
        "refused before downloading"
    );
    assert!(
        toasts(&fixture.shell, cx)
            .iter()
            .any(|toast| toast.contains("can run code")),
        "{:?}",
        toasts(&fixture.shell, cx)
    );
    cx.simulate_keystrokes("d");
    cx.run_until_parked();
    let risky_destination = downloads.join("viewer.html");
    cx.simulate_new_path_selection(|_| Some(risky_destination.clone()));
    cx.run_until_parked();
    assert_eq!(
        std::fs::read_to_string(&risky_destination).unwrap(),
        "bytes of part 9"
    );

    // `,` goes back; it wraps around the conversation's attachments.
    keys(cx, ",");
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.attachment_cursor()),
        Some((last, 0))
    );

    let _ = std::fs::remove_dir_all(&files);
    let _ = std::fs::remove_dir_all(&downloads);
}

#[gpui::test]
fn a_failed_download_is_reported_and_nothing_is_opened(cx: &mut TestAppContext) {
    // The plain demo service cannot fetch attachment bytes.
    let (fixture, cx) = open_with(|_| {}, cx);
    let detail = inbox_details(&fixture.provider)
        .into_iter()
        .find(|detail| {
            detail
                .messages
                .last()
                .is_some_and(|m| !m.message.attachments.is_empty())
        })
        .expect("a conversation with an attachment");
    read_thread(&fixture, &detail.summary.key, cx);

    // No attachment selected: the keys act on the message's first one.
    keys(cx, "shift-o");
    assert!(fixture.opener.opened.lock().unwrap().is_empty());
    let name = &detail.messages.last().unwrap().message.attachments[0].filename;
    assert!(
        toasts(&fixture.shell, cx)
            .iter()
            .any(|toast| toast.starts_with("Could not download") && toast.contains(name)),
        "{:?}",
        toasts(&fixture.shell, cx)
    );

    // A message without attachments says so.
    let bare = inbox_details(&fixture.provider)
        .into_iter()
        .find(|detail| {
            detail
                .messages
                .iter()
                .all(|m| m.message.attachments.is_empty())
        })
        .expect("a conversation without attachments");
    read_thread(&fixture, &bare.summary.key, cx);
    keys(cx, "d .");
    assert!(!cx.did_prompt_for_new_path());
    assert_eq!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.attachment_cursor()),
        None
    );
}

#[gpui::test]
fn space_and_shift_space_scroll_the_conversation(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|service| service.rich_bodies = true, cx);
    cx.simulate_resize(size(px(1100.), px(520.)));
    let detail = inbox_details(&fixture.provider)
        .into_iter()
        .find(|detail| detail.messages.len() >= 3)
        .expect("a long conversation");
    read_thread(&fixture, &detail.summary.key, cx);
    let reader = &fixture.reader;
    // Everything open: several screens of text.
    keys(cx, "; g g");
    let top = |cx: &mut VisualTestContext| reader.read_with(cx, |reader, _| reader.scroll_top());
    assert_eq!(top(cx), 0.);

    keys(cx, "space");
    let one_page = top(cx);
    assert!(
        one_page > 150.,
        "space scrolls most of a screen, got {one_page}"
    );
    keys(cx, "space");
    let two_pages = top(cx);
    assert!(two_pages > one_page);
    keys(cx, "shift-space");
    assert!(
        (top(cx) - one_page).abs() < 1.,
        "shift-space goes back a page"
    );

    // The arrows nudge by a few lines (`j` / `k` change conversation).
    keys(cx, "down");
    let nudged = top(cx);
    assert!(nudged > one_page && nudged - one_page < 100.);
    keys(cx, "up");
    assert!((top(cx) - one_page).abs() < 1.);

    // Ends: `shift-g` to the bottom (and no further), `g g` to the top.
    keys(cx, "shift-g");
    let bottom = top(cx);
    assert!(bottom > two_pages);
    keys(cx, "space space");
    assert!((top(cx) - bottom).abs() < 1., "scrolling stops at the end");
    keys(cx, "g g");
    assert_eq!(top(cx), 0.);
    keys(cx, "shift-space k");
    assert_eq!(top(cx), 0.);

    // `n` brings the next message to the top of the pane.
    keys(cx, "n");
    assert!(top(cx) > 0., "the second message was scrolled to");
}

#[gpui::test]
fn l_and_v_act_on_the_open_conversation(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let details = inbox_details(&fixture.provider);
    // Something else is checked in the list: the reader's pickers still act
    // on the conversation being read... unless rows are checked, in which
    // case the shared rule (selection first) would surprise; so the reader
    // always passes its own thread.
    let detail = &details[3];
    let key = detail.summary.key.clone();
    read_thread(&fixture, &key, cx);
    let before = fixture
        .provider
        .count_threads(&ThreadQuery::inbox(AccountScope::All))
        .unwrap();

    keys(cx, "l");
    let picker = fixture
        .reader
        .read_with(cx, |reader, _| reader.label_picker().cloned())
        .expect("`l` opens the label picker");
    picker.read_with(cx, |picker, cx| {
        assert_eq!(picker.kind(), PickerKind::Label);
        assert_eq!(picker.targets(), std::slice::from_ref(&key));
        assert_eq!(picker.rows(cx)[0].0, "Travel", "shared labels first");
    });
    keys(cx, "escape");
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.label_picker().is_none())
    );
    assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::Reader));

    // `v` then "trash": the conversation leaves the inbox; `z` restores it.
    keys(cx, "v");
    let picker = fixture
        .reader
        .read_with(cx, |reader, _| reader.label_picker().cloned())
        .expect("`v` opens the move picker");
    assert_eq!(
        picker.read_with(cx, |picker, _| picker.kind()),
        PickerKind::Move
    );
    type_text(cx, "trash");
    keys(cx, "enter");
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.label_picker().is_none())
    );
    assert_eq!(
        fixture
            .provider
            .count_threads(&ThreadQuery::inbox(AccountScope::All))
            .unwrap(),
        before - 1
    );
    let trashed = fixture
        .provider
        .get_thread_summaries(std::slice::from_ref(&key))
        .unwrap()
        .remove(0);
    assert!(!trashed.in_inbox());
    keys(cx, "z");
    assert_eq!(
        fixture
            .provider
            .count_threads(&ThreadQuery::inbox(AccountScope::All))
            .unwrap(),
        before
    );
}

#[gpui::test]
fn reply_keys_open_the_composer_for_the_conversation(cx: &mut TestAppContext) {
    for key in ["r", "a", "f"] {
        let (fixture, cx) = open_with(|_| {}, cx);
        let detail = inbox_details(&fixture.provider).remove(2);
        read_thread(&fixture, &detail.summary.key, cx);
        assert_eq!(
            fixture.shell.read_with(cx, |shell, _| shell.overlay()),
            None
        );
        keys(cx, key);
        assert_eq!(
            fixture.shell.read_with(cx, |shell, _| shell.overlay()),
            Some(OverlayKind::Composer),
            "`{key}` opens the composer"
        );
    }
}

#[gpui::test]
fn shift_r_replies_inline_below_the_conversation(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let details = inbox_details(&fixture.provider);
    let detail = &details[2];
    read_thread(&fixture, &detail.summary.key, cx);
    assert!(
        !fixture
            .reader
            .read_with(cx, |reader, _| reader.has_inline_reply())
    );

    keys(cx, "shift-r");
    // Docked in the reader, not the overlay; the conversation stays.
    assert_eq!(
        fixture.shell.read_with(cx, |shell, _| shell.overlay()),
        None
    );
    fixture.reader.read_with(cx, |reader, _| {
        assert!(reader.has_inline_reply());
        assert!(reader.thread().is_some());
    });

    // Another conversation: the half-written reply does not follow it.
    let other = details[4].summary.key.clone();
    read_thread(&fixture, &other, cx);
    assert!(
        !fixture
            .reader
            .read_with(cx, |reader, _| reader.has_inline_reply())
    );
}

#[gpui::test]
fn a_thread_that_cannot_be_loaded_shows_an_error_and_retries(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let details = inbox_details(&fixture.provider);
    let key = details[4].summary.key.clone();
    fixture.service.fail_loads.store(true, Ordering::SeqCst);
    fixture.shell.update_in(cx, |shell, window, cx| {
        shell.mailbox().update(cx, |mailbox, cx| {
            mailbox.set_open_thread(Some(key.clone()), cx)
        });
        shell.focus_pane(Pane::Reader, window, cx);
    });
    cx.run_until_parked();
    fixture.reader.read_with(cx, |reader, _| {
        assert!(
            reader.thread().is_none(),
            "the previous thread is not shown as this one"
        );
        assert!(!reader.is_loading());
        assert!(
            reader
                .error()
                .is_some_and(|error| error.contains("unreachable"))
        );
    });
    // Keys that need a thread do nothing harmful.
    keys(cx, "n p q i . d w space cmd-c");
    assert!(!cx.did_prompt_for_new_path());

    // `enter` retries.
    keys(cx, "enter");
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.error().is_some())
    );
    fixture.service.fail_loads.store(false, Ordering::SeqCst);
    keys(cx, "enter");
    fixture.reader.read_with(cx, |reader, _| {
        assert!(reader.error().is_none());
        assert_eq!(
            reader
                .thread()
                .map(|thread| thread.detail.summary.key.clone()),
            Some(key.clone())
        );
    });

    // A refresh that fails keeps the conversation on screen.
    fixture.service.fail_loads.store(true, Ordering::SeqCst);
    keys(cx, "s");
    fixture.reader.read_with(cx, |reader, _| {
        assert!(
            reader.thread().is_some(),
            "stale content beats a blank pane"
        );
        assert!(reader.error().is_some());
    });
}

#[gpui::test]
fn the_cached_conversation_shows_while_its_bodies_download(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let details = inbox_details(&fixture.provider);
    let key = details[4].summary.key.clone();
    // The bodies are not cached and the download fails: the headers the
    // cache does have are drawn rather than a blank pane.
    fixture
        .service
        .cached_without_bodies
        .store(true, Ordering::SeqCst);
    fixture.service.fail_loads.store(true, Ordering::SeqCst);
    fixture.shell.update_in(cx, |shell, window, cx| {
        shell.mailbox().update(cx, |mailbox, cx| {
            mailbox.set_open_thread(Some(key.clone()), cx)
        });
        shell.focus_pane(Pane::Reader, window, cx);
    });
    cx.run_until_parked();
    fixture.reader.read_with(cx, |reader, _| {
        let thread = reader.thread().expect("the cached conversation is drawn");
        assert_eq!(thread.detail.summary.key, key);
        assert!(thread.messages.iter().all(|m| m.body_missing));
        assert!(reader.error().is_some());
    });

    // Once the download works the bodies replace the placeholders.
    fixture.service.fail_loads.store(false, Ordering::SeqCst);
    keys(cx, "s");
    fixture.reader.read_with(cx, |reader, _| {
        let thread = reader.thread().expect("still drawn");
        assert!(reader.error().is_none());
        assert!(thread.messages.iter().any(|m| !m.body_missing));
    });
}

#[gpui::test]
fn a_view_without_conversations_empties_the_reader(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let detail = inbox_details(&fixture.provider).remove(0);
    read_thread(&fixture, &detail.summary.key, cx);
    fixture.shell.update(cx, |shell, cx| {
        shell
            .mailbox()
            .update(cx, |mailbox, cx| mailbox.search("zzzqqqxxnomatch", cx));
    });
    cx.run_until_parked();
    fixture.reader.read_with(cx, |reader, _| {
        assert!(reader.thread().is_none());
        assert!(reader.error().is_none() && !reader.is_loading());
        assert!(reader.expanded().is_empty() || reader.thread().is_none());
    });
    // Keys on the empty reader are harmless.
    keys(cx, "n p enter q i ; : . , d shift-o w cmd-c space l v");
    assert!(fixture.reader.read_with(cx, |reader, _| {
        reader.label_picker().is_none() && reader.link_picker().is_none()
    }));
}

/// A very long body costs what is on screen, not what is in the message:
/// the conversation is a virtualised list of rows.
#[gpui::test]
fn a_huge_body_only_builds_the_rows_on_screen(cx: &mut TestAppContext) {
    const PARAGRAPHS: usize = 20_000;
    let (fixture, cx) = open_with(|service| service.huge_bodies = Some(PARAGRAPHS), cx);
    cx.simulate_resize(size(px(1100.), px(700.)));
    let detail = inbox_details(&fixture.provider)
        .into_iter()
        .next()
        .expect("a conversation");
    read_thread(&fixture, &detail.summary.key, cx);
    let reader = &fixture.reader;
    let drawn = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        reader.read_with(cx, |reader, _| (reader.rows().len(), reader.rows_drawn()))
    };

    let (rows, built) = drawn(cx);
    assert!(rows > PARAGRAPHS, "one row per block, got {rows}");
    assert!(
        (1..200).contains(&built),
        "the first frame builds a screenful, not {built} rows"
    );
    // The raw text is not kept next to the prepared one.
    reader.read_with(cx, |reader, _| {
        let thread = reader.thread().unwrap();
        assert!(thread.detail.messages.iter().all(|m| m.body.is_none()));
        assert!(
            thread
                .messages
                .iter()
                .any(|m| m.body.blocks.len() >= PARAGRAPHS)
        );
    });

    // Scrolling, jumping to the end and back: still a screenful per frame.
    for keystrokes in ["space", "space", "j", "shift-g", "shift-space", "g g"] {
        keys(cx, keystrokes);
        let (_, built) = drawn(cx);
        assert!(
            (1..200).contains(&built),
            "{keystrokes}: built {built} rows for one frame"
        );
    }
    assert_eq!(reader.read_with(cx, |reader, _| reader.scroll_top()), 0.);

    // The end really is the end: the reply buttons are among the rows drawn.
    keys(cx, "shift-g");
    let top = reader.read_with(cx, |reader, _| reader.scroll_top());
    assert!(top > 1_000., "jumped far down, got {top}");

    // Collapsing the message removes its rows; expanding brings them back.
    keys(cx, "enter");
    let (rows, _) = drawn(cx);
    assert!(rows < 20, "a collapsed message is one row, got {rows} rows");
    keys(cx, "enter");
    let (rows, built) = drawn(cx);
    assert!(rows > PARAGRAPHS && built < 200);
}

// ---------------------------------------------------------------------------
// Snooze, mute, failed changes
// ---------------------------------------------------------------------------

fn inbox_len(provider: &DemoProvider) -> u64 {
    provider
        .count_threads(&ThreadQuery::inbox(AccountScope::All))
        .unwrap()
}

#[gpui::test]
fn h_m_and_shift_h_act_on_the_open_conversation(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let detail = inbox_details(&fixture.provider).remove(2);
    let key = detail.summary.key.clone();
    read_thread(&fixture, &key, cx);
    let before = inbox_len(&fixture.provider);

    // m mutes; the reader says so under the subject.
    keys(cx, "m");
    assert!(fixture.provider.thread_local(&key).unwrap().muted);
    assert_eq!(
        inbox_len(&fixture.provider),
        before - 1,
        "muting takes it out of the Inbox"
    );
    // It left the Inbox, so the reader moved on: open it again to unmute
    // (which puts it back, like Undo would).
    read_thread(&fixture, &key, cx);
    fixture.reader.read_with(cx, |reader, _| {
        assert!(reader.thread().unwrap().detail.summary.local.muted);
    });
    keys(cx, "m");
    assert!(!fixture.provider.thread_local(&key).unwrap().muted);
    fixture.shell.update(cx, |shell, cx| {
        shell.mailbox().update(cx, |mailbox, cx| {
            mailbox.dispatch(
                MailAction::Unarchive {
                    threads: vec![key.clone()],
                },
                cx,
            );
        });
    });
    cx.run_until_parked();
    read_thread(&fixture, &key, cx);
    let before = inbox_len(&fixture.provider);

    // h opens the picker over the reader; enter takes the first preset.
    keys(cx, "h");
    let picker = fixture
        .reader
        .read_with(cx, |reader, _| reader.snooze_picker().cloned())
        .expect("h opens the snooze picker");
    let targets = picker.read_with(cx, |picker, _| picker.targets().to_vec());
    assert_eq!(targets, vec![key.clone()]);
    // Reader keys do not fire while the picker has the keyboard.
    keys(cx, "e");
    assert_eq!(
        inbox_len(&fixture.provider),
        before,
        "e went into the field"
    );
    keys(cx, "backspace");
    // "Later today" counts from now: read the time offered at this moment.
    let wake = picker.read_with(cx, |picker, _| picker.choices()[0].wake_at);
    keys(cx, "enter");
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.snooze_picker().is_none())
    );
    assert_eq!(
        fixture.provider.thread_local(&key).unwrap().snoozed_until,
        Some(wake)
    );
    assert_eq!(inbox_len(&fixture.provider), before - 1);
    assert!(
        fixture
            .provider
            .has_reserved_label(key.account_id, ReservedLabel::Snoozed)
    );

    // Open it from Snoozed and bring it back.
    fixture.shell.update(cx, |shell, cx| {
        shell.mailbox().update(cx, |mailbox, cx| {
            let scope = mailbox.scope();
            mailbox.set_query(
                ThreadQuery::new(scope, MailboxView::Reserved(ReservedLabel::Snoozed)),
                cx,
            );
        });
    });
    cx.run_until_parked();
    read_thread(&fixture, &key, cx);
    fixture.reader.read_with(cx, |reader, _| {
        let local = &reader.thread().unwrap().detail.summary.local;
        assert_eq!(
            local.snoozed_until,
            Some(wake),
            "the reader knows the wake time"
        );
    });
    keys(cx, "shift-h");
    assert_eq!(
        fixture.provider.thread_local(&key).unwrap().snoozed_until,
        None
    );
    assert_eq!(inbox_len(&fixture.provider), before);
}

#[gpui::test]
fn a_failed_change_is_shown_in_the_reader_and_alt_r_retries_it(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let detail = inbox_details(&fixture.provider).remove(1);
    let key = detail.summary.key.clone();
    read_thread(&fixture, &key, cx);
    let views = cx.update(|_, cx| MailViews::global(cx));
    assert_eq!(
        views.read_with(cx, |views, _| views.failure(&key).map(|f| f.0)),
        None
    );

    fixture.provider.inject_outbox(PendingMutation {
        id: MutationId(7001),
        account_id: key.account_id,
        mutation: Mutation::ModifyThreads {
            thread_ids: vec![key.thread_id.clone()],
            delta: LabelDelta {
                add: vec![LabelId::new("Label_gone")],
                remove: Vec::new(),
            },
        },
        state: MutationState::Failed,
        created_at: rumomail_core::Timestamp::now(),
        attempts: 5,
        next_attempt_at: rumomail_core::Timestamp::now(),
        last_error: Some("The label no longer exists".into()),
        failure: None,
    });
    cx.run_until_parked();
    assert_eq!(
        views.read_with(cx, |views, _| views.failure(&key).map(|f| f.0)),
        Some(MutationId(7001))
    );
    keys(cx, "alt-r");
    assert_eq!(fixture.provider.retried_mutations(), vec![MutationId(7001)]);
    assert_eq!(
        views.read_with(cx, |views, _| views.failure(&key).map(|f| f.0)),
        None
    );
    assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::Reader));
}

// ---------------------------------------------------------------------------
// Unsubscribe and block
// ---------------------------------------------------------------------------

#[gpui::test]
fn unsubscribing_asks_first_and_escape_sends_nothing(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let details = inbox_details(&fixture.provider);
    let list_mail = details[1].summary.key.clone();
    let plain_mail = details[2].summary.key.clone();
    fixture.provider.set_unsubscribe(
        &list_mail,
        UnsubscribeInfo {
            url: Some("https://lists.example.com/u/abc123".into()),
            mailto: None,
            one_click: true,
        },
    );

    // A conversation without the header offers nothing.
    read_thread(&fixture, &plain_mail, cx);
    fixture.reader.read_with(cx, |reader, _| {
        assert!(unsubscribe_target(reader.thread().unwrap()).is_none());
    });
    cx.dispatch_action(rumomail_app::keymap::Unsubscribe);
    cx.run_until_parked();
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.choice_picker().is_none())
    );
    assert!(
        toasts(&fixture.shell, cx)
            .iter()
            .any(|toast| toast.contains("does not offer a way to unsubscribe")),
        "{:?}",
        toasts(&fixture.shell, cx)
    );

    // With the header: the reader knows, and asks before doing anything.
    read_thread(&fixture, &list_mail, cx);
    let message = fixture.reader.read_with(cx, |reader, _| {
        let thread = reader.thread().unwrap();
        let (index, method) = unsubscribe_target(thread).expect("the list offers one-click");
        assert_eq!(method.destination(), "lists.example.com");
        thread.detail.messages[index].message.id.clone()
    });
    cx.dispatch_action(rumomail_app::keymap::Unsubscribe);
    cx.run_until_parked();
    let (picker, choices) = fixture.reader.read_with(cx, |reader, _| {
        let (picker, choices) = reader.choice_picker().expect("a confirmation is open");
        (picker.clone(), choices.to_vec())
    });
    assert_eq!(
        choices,
        vec![
            Choice::Unsubscribe {
                message: message.clone()
            },
            Choice::Cancel
        ]
    );
    picker.read_with(cx, |picker, _| {
        let items = picker.items();
        assert_eq!(items[0].title.as_ref(), "Unsubscribe");
        assert_eq!(
            items[0].detail.as_ref(),
            "Sends an unsubscribe request to lists.example.com",
            "the dialog names who is contacted"
        );
    });
    assert!(
        fixture.provider.unsubscribe_calls().is_empty(),
        "nothing yet"
    );

    // escape: nothing is sent.
    keys(cx, "escape");
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.choice_picker().is_none())
    );
    assert!(fixture.provider.unsubscribe_calls().is_empty());
    assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::Reader));

    // The Cancel row: nothing is sent either.
    cx.dispatch_action(rumomail_app::keymap::Unsubscribe);
    cx.run_until_parked();
    keys(cx, "down enter");
    assert!(fixture.provider.unsubscribe_calls().is_empty());

    // enter on "Unsubscribe": one request, for this message.
    cx.dispatch_action(rumomail_app::keymap::Unsubscribe);
    cx.run_until_parked();
    keys(cx, "enter");
    assert_eq!(
        fixture.provider.unsubscribe_calls(),
        vec![(list_mail.clone(), message)]
    );
    assert!(
        toasts(&fixture.shell, cx)
            .iter()
            .any(|toast| toast.contains("Unsubscribe request sent")),
        "{:?}",
        toasts(&fixture.shell, cx)
    );
}

#[gpui::test]
fn a_mailto_unsubscribe_is_explained_as_an_email(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let key = inbox_details(&fixture.provider)[0].summary.key.clone();
    fixture.provider.set_unsubscribe(
        &key,
        UnsubscribeInfo {
            url: None,
            mailto: Some(MailtoTarget {
                to: "leave@lists.example.org".into(),
                subject: Some("unsubscribe".into()),
                body: None,
            }),
            one_click: false,
        },
    );
    read_thread(&fixture, &key, cx);
    cx.dispatch_action(rumomail_app::keymap::Unsubscribe);
    cx.run_until_parked();
    let detail = fixture.reader.read_with(cx, |reader, cx| {
        let (picker, _) = reader.choice_picker().expect("a confirmation is open");
        picker.read(cx).items()[0].detail.to_string()
    });
    assert_eq!(
        detail,
        "Sends an unsubscribe email to leave@lists.example.org"
    );
    keys(cx, "enter");
    assert_eq!(fixture.provider.unsubscribe_calls().len(), 1);
    assert!(
        toasts(&fixture.shell, cx)
            .iter()
            .any(|toast| toast.contains("Unsubscribe email queued")),
        "{:?}",
        toasts(&fixture.shell, cx)
    );
}

#[gpui::test]
fn b_shows_the_sender_and_blocking_asks_nothing(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let me: Vec<String> = fixture
        .provider
        .list_accounts()
        .unwrap()
        .iter()
        .map(|account| account.email.to_lowercase())
        .collect();
    // A conversation whose newest message is from somebody else.
    let detail = inbox_details(&fixture.provider)
        .into_iter()
        .find(|detail| {
            detail
                .messages
                .last()
                .is_some_and(|entry| !me.contains(&entry.message.from.email.to_lowercase()))
        })
        .expect("mail from somebody else");
    let key = detail.summary.key.clone();
    let sender = detail
        .messages
        .last()
        .unwrap()
        .message
        .from
        .email
        .to_lowercase();
    let sender_name = detail
        .messages
        .last()
        .unwrap()
        .message
        .from
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| sender.clone());
    let blocked = |provider: &DemoProvider| -> Vec<String> {
        provider
            .list_blocked_senders(AccountScope::All)
            .unwrap()
            .into_iter()
            .map(|sender| sender.email)
            .collect()
    };
    read_thread(&fixture, &key, cx);
    keys(cx, "shift-g");

    keys(cx, "b");
    let choices = fixture.reader.read_with(cx, |reader, _| {
        reader
            .choice_picker()
            .expect("b opens the sender card")
            .1
            .to_vec()
    });
    assert_eq!(
        choices,
        vec![
            Choice::ShowConversations {
                email: sender.clone()
            },
            // The contact sheet: details, then a dated note.
            Choice::EditContact {
                email: sender.clone(),
                name: sender_name.clone(),
                note: false
            },
            Choice::EditContact {
                email: sender.clone(),
                name: sender_name.clone(),
                note: true
            },
            Choice::CopyAddress {
                email: sender.clone()
            },
            Choice::Block {
                account: key.account_id,
                email: sender.clone()
            },
        ]
    );
    // "Block sender" on the card blocks at once; `z` undoes it.
    type_text(cx, "block");
    keys(cx, "enter");
    assert_eq!(blocked(&fixture.provider), vec![sender.clone()]);
    assert!(
        toasts(&fixture.shell, cx)
            .iter()
            .any(|toast| toast.starts_with("Blocked")),
        "{:?}",
        toasts(&fixture.shell, cx)
    );
    fixture.shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx)
    });
    keys(cx, "z");
    assert!(blocked(&fixture.provider).is_empty(), "z unblocks");

    // The palette's "Block sender" (`B`) in the reader: no question either.
    read_thread(&fixture, &key, cx);
    keys(cx, "shift-g");
    cx.dispatch_action(rumomail_app::keymap::BlockSender);
    cx.run_until_parked();
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.choice_picker().is_none()),
        "nothing to answer"
    );
    assert_eq!(blocked(&fixture.provider), vec![sender.clone()]);

    // The card now offers to unblock (the conversation went to Trash, and
    // the reader on to the next one: back to it).
    read_thread(&fixture, &key, cx);
    keys(cx, "shift-g");
    keys(cx, "b");
    let choices = fixture.reader.read_with(cx, |reader, _| {
        reader.choice_picker().expect("the sender card").1.to_vec()
    });
    assert_eq!(
        choices.last(),
        Some(&Choice::Unblock {
            account: key.account_id,
            email: sender.clone()
        })
    );
    type_text(cx, "unblock");
    keys(cx, "enter");
    assert!(blocked(&fixture.provider).is_empty());

    // "Show conversations" lists the correspondent's mail.
    keys(cx, "b");
    keys(cx, "enter");
    let view = fixture.shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).query().view.clone()
    });
    assert_eq!(view, MailboxView::Contact(sender));
}

/// A18: "VIP" from the palette in the reader marks the sender of the
/// current message; the header then carries the VIP marker, and the same
/// command takes it away.
#[gpui::test]
fn the_palette_makes_the_sender_a_vip_and_the_header_marks_them(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let me: Vec<String> = fixture
        .provider
        .list_accounts()
        .unwrap()
        .iter()
        .map(|account| account.email.to_lowercase())
        .collect();
    let detail = inbox_details(&fixture.provider)
        .into_iter()
        .find(|detail| {
            detail.messages.len() == 1
                && !me.contains(&detail.messages[0].message.from.email.to_lowercase())
        })
        .expect("a one-message conversation from somebody else");
    let sender = detail.messages[0].message.from.email.to_lowercase();
    read_thread(&fixture, &detail.summary.key, cx);
    assert!(cx.debug_bounds("message-vip").is_none());

    cx.dispatch_action(rumomail_app::keymap::ToggleVip);
    cx.run_until_parked();
    assert_eq!(
        fixture.provider.list_vips().unwrap(),
        std::slice::from_ref(&sender)
    );
    assert!(
        cx.debug_bounds("message-vip").is_some(),
        "the header marks a VIP"
    );

    cx.dispatch_action(rumomail_app::keymap::ToggleVip);
    cx.run_until_parked();
    assert!(fixture.provider.list_vips().unwrap().is_empty());
    assert!(cx.debug_bounds("message-vip").is_none());
}

/// The palette leaves the keyboard in the list after `j`/`k`: "Block this
/// sender…" and "Unsubscribe from this list…" run from there too, on the
/// conversation the reader shows, and say why when there is nothing to do.
#[gpui::test]
fn block_and_unsubscribe_also_run_from_the_list(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let me: Vec<String> = fixture
        .provider
        .list_accounts()
        .unwrap()
        .iter()
        .map(|account| account.email.to_lowercase())
        .collect();
    let details = inbox_details(&fixture.provider);
    let theirs = details
        .iter()
        .find(|detail| {
            detail
                .messages
                .iter()
                .all(|entry| !me.contains(&entry.message.from.email.to_lowercase()))
        })
        .expect("mail from somebody else")
        .summary
        .key
        .clone();
    fixture.provider.set_unsubscribe(
        &theirs,
        UnsubscribeInfo {
            url: Some("https://lists.example.com/u/abc123".into()),
            mailto: None,
            one_click: true,
        },
    );
    let to_list = |cx: &mut VisualTestContext| {
        fixture.shell.update_in(cx, |shell, window, cx| {
            shell.focus_pane(Pane::ThreadList, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::ThreadList));
    };
    read_thread(&fixture, &theirs, cx);
    to_list(cx);

    // Unsubscribe: the confirmation opens; escape sends nothing and the
    // keyboard is back in the list.
    cx.dispatch_action(rumomail_app::keymap::Unsubscribe);
    cx.run_until_parked();
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.choice_picker().is_some()),
        "the confirmation opened from the list"
    );
    keys(cx, "escape");
    assert!(fixture.provider.unsubscribe_calls().is_empty());
    assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::ThreadList));

    // Block (`B`): no question; the sender of the conversation under the
    // cursor is blocked and the keyboard stays in the list.
    cx.dispatch_action(rumomail_app::keymap::BlockSender);
    cx.run_until_parked();
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.choice_picker().is_none()),
        "nothing to answer"
    );
    assert_eq!(
        fixture
            .provider
            .list_blocked_senders(AccountScope::All)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::ThreadList));

    // A conversation without the header: said so, from the list as well.
    let plain = details
        .iter()
        .map(|detail| detail.summary.key.clone())
        .find(|key| *key != theirs)
        .unwrap();
    read_thread(&fixture, &plain, cx);
    to_list(cx);
    cx.dispatch_action(rumomail_app::keymap::Unsubscribe);
    cx.run_until_parked();
    assert!(
        toasts(&fixture.shell, cx)
            .iter()
            .any(|toast| toast.contains("does not offer a way to unsubscribe")),
        "{:?}",
        toasts(&fixture.shell, cx)
    );
}

// ---------------------------------------------------------------------------
// Print
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RecordingPrinter {
    printed: Mutex<Vec<PrintDocument>>,
}

impl Printer for RecordingPrinter {
    fn print(&self, document: &PrintDocument) -> Result<()> {
        self.printed.lock().unwrap().push(document.clone());
        Ok(())
    }
}

#[gpui::test]
fn cmd_shift_p_hands_the_conversation_to_the_printer(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|service| service.rich_bodies = true, cx);
    let printer = Arc::new(RecordingPrinter::default());
    cx.update(|_, cx| set_printer(cx, printer.clone()));
    let detail = inbox_details(&fixture.provider)
        .into_iter()
        .find(|detail| detail.messages.len() > 1)
        .expect("a conversation with several messages");
    let key = detail.summary.key.clone();
    read_thread(&fixture, &key, cx);

    keys(cx, "cmd-shift-p");
    let printed = printer.printed.lock().unwrap().clone();
    assert_eq!(printed.len(), 1, "one print job");
    let document = &printed[0];
    assert_eq!(document.title, detail.summary.subject.trim());
    let account = fixture
        .provider
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|account| account.id == key.account_id)
        .unwrap();
    assert_eq!(document.account, account.email);
    // Every message, collapsed or not, in order, with its text.
    assert_eq!(document.messages.len(), detail.messages.len());
    for (printed, entry) in document.messages.iter().zip(&detail.messages) {
        assert!(printed.from.contains(&entry.message.from.email));
        assert!(!printed.date.is_empty());
        assert_eq!(printed.body, sample::rich_body());
        assert_eq!(
            printed.attachments.len(),
            entry
                .message
                .attachments
                .iter()
                .filter(|attachment| !attachment.inline)
                .count()
        );
    }

    // From the list: the conversation under the cursor.
    fixture.shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx);
    });
    cx.run_until_parked();
    keys(cx, "cmd-shift-p");
    assert_eq!(printer.printed.lock().unwrap().len(), 2);
}

// ---------------------------------------------------------------------------
// V1: opening a very large HTML mail
// ---------------------------------------------------------------------------

/// A newsletter-shaped HTML document of about `bytes` bytes: nested layout
/// tables, inline styles, links, remote images, lists, quotes, and things
/// that must never be shown or run.
fn big_html(bytes: usize) -> String {
    let mut html = String::with_capacity(bytes + 4096);
    html.push_str(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>\
         body{font-family:Helvetica;margin:0}.h{color:#123}td{padding:8px}</style>\
         <script>document.title='never runs'</script></head><body>\
         <table width=\"600\" cellpadding=\"0\" cellspacing=\"0\" align=\"center\">",
    );
    let mut section = 0usize;
    while html.len() < bytes {
        section += 1;
        html.push_str(&format!(
            "<tr><td style=\"padding:12px 24px;border-bottom:1px solid #eee\">\
             <h2 class=\"h\" style=\"font-size:18px;margin:0 0 8px\">Section {section}: \
             quarterly figures</h2>\
             <p style=\"font-size:14px;line-height:21px;color:#333\">The figures for region \
             {section} are <b>attached</b>, with the notes from <i>finance</i> and the open \
             questions for the next review. Read the <a href=\"https://example.com/report/\
             {section}?utm_source=mail&amp;id={section}\">full report</a> or \
             <a href=\"javascript:alert({section})\">click here</a>.</p>\
             <img src=\"https://tracker.example.net/open.gif?m={section}\" width=\"1\" \
             height=\"1\" alt=\"\"><img src=\"https://cdn.example.net/chart-{section}.png\" \
             width=\"552\" alt=\"Chart {section}\">\
             <ul><li>Revenue up {section} percent</li><li>Costs flat</li>\
             <li><span style=\"color:#090\">Margin</span> improved</li></ul>\
             <blockquote style=\"margin:0 0 0 12px;border-left:2px solid #ccc\">\
             <p>On the previous call we agreed to revisit item {section}.</p></blockquote>\
             <table><tr><td>Q1</td><td>{section}00</td></tr><tr><td>Q2</td>\
             <td>{section}50</td></tr></table></td></tr>\n"
        ));
    }
    html.push_str("</table><iframe src=\"https://evil.example/\"></iframe></body></html>");
    html
}

fn megabytes(bytes: usize) -> f64 {
    bytes as f64 / (1024. * 1024.)
}

/// V1: time and memory of opening a very large HTML mail in the virtualised
/// reader. Prints its measurements (`--nocapture`); run it alone for clean
/// memory numbers (`--exact`), since the allocator counts the whole test
/// binary. `RUMOMAIL_BIG_HTML_MB` sets the size (default 5). The sanitising
/// renderer converts at most the first 2 MB of an HTML part
/// (`MAX_INPUT_BYTES` in `rumomail-gmail`), so beyond that only the raw size
/// that is loaded and dropped grows, not what is kept or drawn.
#[gpui::test]
fn opening_a_very_large_html_mail_is_bounded_in_time_and_memory(cx: &mut TestAppContext) {
    let megabytes_wanted: usize = rumomail_core::config::env::var_result("RUMOMAIL_BIG_HTML_MB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);
    let html = Arc::new(big_html(megabytes_wanted * 1024 * 1024));
    let html_bytes = html.len();
    let (fixture, cx) = open_with(|service| service.html_body = Some(html.clone()), cx);
    cx.simulate_resize(size(px(1100.), px(700.)));
    // The list previews its cursor row (an ordinary small mail); the large
    // one is another conversation, so the difference is the large mail.
    let detail = inbox_details(&fixture.provider).remove(3);
    let key = detail.summary.key.clone();
    *fixture.service.html_thread.lock().unwrap() = Some(key.clone());
    cx.run_until_parked();

    let live_before = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(live_before, Ordering::Relaxed);
    let started = Instant::now();
    read_thread(&fixture, &key, cx);
    let open_time = started.elapsed();
    let peak = PEAK_BYTES
        .load(Ordering::Relaxed)
        .saturating_sub(live_before);
    let retained = LIVE_BYTES
        .load(Ordering::Relaxed)
        .saturating_sub(live_before);
    let render_time = fixture
        .service
        .render_time
        .lock()
        .unwrap()
        .expect("the HTML went through the sanitising renderer");

    let reader = &fixture.reader;
    let (rows, built, text, blocks, links, largest_row) = reader.read_with(cx, |reader, _| {
        let thread = reader.thread().unwrap();
        let body = &thread.messages.last().unwrap().body;
        let largest_row = body
            .rows(true)
            .into_iter()
            .map(|row| body.row_text_bytes(row))
            .max()
            .unwrap_or(0);
        (
            reader.rows().len(),
            reader.rows_drawn(),
            reader.text_bytes_drawn(),
            body.blocks.len(),
            body.links.len(),
            largest_row,
        )
    });

    // Frames while reading: a page down, and the jump to the very end.
    let frame = |cx: &mut VisualTestContext, keystrokes: &str| {
        let started = Instant::now();
        keys(cx, keystrokes);
        let (built, text) = reader.read_with(cx, |reader, _| {
            (reader.rows_drawn(), reader.text_bytes_drawn())
        });
        (started.elapsed(), built, text)
    };
    let (page_time, page_built, page_text) = frame(cx, "space");
    let (end_time, end_built, end_text) = frame(cx, "shift-g");
    let retained_after_scroll = LIVE_BYTES
        .load(Ordering::Relaxed)
        .saturating_sub(live_before);

    eprintln!(
        "V1 large HTML mail ({} build): html {:.2} MB -> {blocks} blocks, {links} links, \
         {rows} list rows\n\
         V1   sanitise + convert (background): {:.0} ms\n\
         V1   open to first frame (load + prepare + draw): {:.0} ms, {built} rows built\n\
         V1   memory: peak +{:.1} MB while opening, +{:.1} MB retained ({:.1}x the HTML), \
         +{:.1} MB after scrolling to the end\n\
         V1   page down: {:.1} ms ({page_built} rows built); jump to end: {:.1} ms \
         ({end_built} rows built)",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        megabytes(html_bytes),
        render_time.as_secs_f64() * 1000.,
        open_time.as_secs_f64() * 1000.,
        megabytes(peak),
        megabytes(retained),
        retained as f64 / html_bytes as f64,
        megabytes(retained_after_scroll),
        page_time.as_secs_f64() * 1000.,
        end_time.as_secs_f64() * 1000.,
    );

    // What is drawn is safe and complete.
    reader.read_with(cx, |reader, _| {
        let thread = reader.thread().unwrap();
        assert!(
            thread.detail.messages.iter().all(|m| m.body.is_none()),
            "the raw HTML is not kept once it is prepared"
        );
        let body = &thread.messages.last().unwrap().body;
        let text = body.to_plain_text();
        assert!(text.contains("Section 1: quarterly figures"));
        assert!(!text.contains("never runs"), "script text is dropped");
        assert!(
            body.links.iter().all(|(_, link)| {
                link.url.starts_with("https://") || link.url.starts_with("http://")
            }),
            "only http(s) links survive"
        );
    });
    // Virtualised: a frame builds a screenful whatever the size of the mail.
    assert!(blocks > 1_000, "{blocks} blocks");
    assert!(rows >= blocks, "{rows} rows for {blocks} blocks");
    for (what, built, text) in [
        ("open", built, text),
        ("page down", page_built, page_text),
        ("end", end_built, end_text),
    ] {
        assert!(
            (1..200).contains(&built),
            "{what}: built {built} rows for one frame"
        );
        assert!(
            (1..=FRAME_TEXT_BUDGET).contains(&text),
            "{what}: laid out {text} B of text for one frame"
        );
    }
    assert!(largest_row <= ROW_TEXT_BUDGET, "a row of {largest_row} B");
    // Generous ceilings (a loaded machine, a debug build): they catch a
    // return to "lay the whole mail out" or "keep every copy", not jitter.
    assert!(
        open_time < Duration::from_secs(20),
        "opening took {open_time:?}"
    );
    assert!(
        page_time < Duration::from_secs(2) && end_time < Duration::from_secs(5),
        "page down {page_time:?}, jump to end {end_time:?}"
    );
    assert!(
        retained < html_bytes * 12,
        "{:.1} MB retained for {:.1} MB of HTML",
        megabytes(retained),
        megabytes(html_bytes)
    );
}

/// A long data table is drawn in pieces of a few rows, each a row of the
/// virtualised list, so a frame lays out only the part on screen (before:
/// all 200 x 6 cells in one element, 18 - 27 ms to open and 5 ms for every
/// frame it was on screen). Nothing of the table is lost on the way.
#[gpui::test]
fn a_long_data_table_is_laid_out_piece_by_piece(cx: &mut TestAppContext) {
    use rumomail_app::ui::reader::body::{PreparedBlock, TABLE_PIECE_ROWS};
    let html = Arc::new(big_table_html(160 * 1024));
    let (fixture, cx) = open_with(|service| service.html_body = Some(html.clone()), cx);
    cx.simulate_resize(size(px(1100.), px(700.)));
    let key = inbox_details(&fixture.provider).remove(3).summary.key;
    *fixture.service.html_thread.lock().unwrap() = Some(key.clone());
    read_thread(&fixture, &key, cx);
    let reader = &fixture.reader;
    let (pieces, rows, links) = reader.read_with(cx, |reader, _| {
        let body = &reader.thread().unwrap().messages.last().unwrap().body;
        let pieces: Vec<_> = body
            .blocks
            .iter()
            .filter_map(|block| match block {
                PreparedBlock::Table(table) => Some(table.clone()),
                _ => None,
            })
            .collect();
        let rows: usize = pieces.iter().map(|piece| piece.rows.len()).sum();
        (pieces, rows, body.links.len())
    });
    assert_eq!(
        rows,
        rumomail_core::TABLE_MAX_ROWS,
        "the table is capped, not lost"
    );
    assert!(
        pieces.len() >= rows / TABLE_PIECE_ROWS,
        "{} pieces",
        pieces.len()
    );
    assert_eq!(pieces[0].header.len(), 6, "the first piece has the header");
    assert!(
        pieces[1..]
            .iter()
            .all(|p| p.continued && p.header.is_empty())
    );
    assert!(
        pieces.last().unwrap().truncated,
        "\"Table shortened\" ends it"
    );
    assert!(pieces.iter().all(|p| p.widths == pieces[0].widths));
    assert_eq!(links, rows, "every order number stays a link");

    for keystrokes in ["", "space", "space", "space", "shift-g", "g g"] {
        if !keystrokes.is_empty() {
            keys(cx, keystrokes);
        }
        let (built, text) = reader.read_with(cx, |reader, _| {
            (reader.rows_drawn(), reader.text_bytes_drawn())
        });
        assert!((1..200).contains(&built), "{keystrokes:?}: {built} rows");
        assert!(
            (1..=FRAME_TEXT_BUDGET / 2).contains(&text),
            "{keystrokes:?}: {text} B of text in one frame"
        );
    }
}

// ---------------------------------------------------------------------------
// V2: large HTML mail with real text shaping (CoreText), stage by stage
// ---------------------------------------------------------------------------

/// A ~`bytes` HTML mail that is mostly one long data table (an exported
/// report): a header row and thousands of rows of short cells, some linked.
fn big_table_html(bytes: usize) -> String {
    let mut html = String::with_capacity(bytes + 4096);
    html.push_str(
        "<!DOCTYPE html><html><body><p>Your monthly export is below.</p>\
         <table border=\"1\" cellpadding=\"4\" style=\"border-collapse:collapse\">\
         <tr><th>Date</th><th>Order</th><th>Customer</th><th>Item</th>\
         <th>Qty</th><th>Amount</th></tr>",
    );
    let mut row = 0usize;
    while html.len() < bytes {
        row += 1;
        html.push_str(&format!(
            "<tr><td style=\"padding:4px\">2026-{:02}-{:02}</td>\
             <td><a href=\"https://shop.example.com/orders/{row}?ref=export\">#{row:06}</a></td>\
             <td style=\"color:#333\">Customer number {row} of the northern region, \
             account manager Maya Lindqvist</td>\
             <td>Widget, size {} with the extended warranty, delivered to the warehouse \
             in the harbour district; invoice sent by post and by mail</td>\
             <td align=\"right\">{}</td><td align=\"right\">{}.{:02}</td></tr>\n",
            row % 12 + 1,
            row % 28 + 1,
            row % 7,
            row % 9 + 1,
            row * 7 % 1000,
            row % 100
        ));
    }
    html.push_str("</table><p>Questions? Reply to this mail.</p></body></html>");
    html
}

/// One message of a long conversation: a reply of a few paragraphs with
/// the history quoted below it, about `bytes` of HTML.
fn thread_reply_html(bytes: usize) -> String {
    let mut html = String::with_capacity(bytes + 1024);
    html.push_str(
        "<div dir=\"ltr\"><p>Thanks, that works for me. Two small points on the \
         <a href=\"https://docs.example.com/plan\">plan</a> below.</p></div>\
         <div class=\"gmail_quote\"><div class=\"gmail_attr\">On Tue, 3 Mar 2026 at 10:02, \
         Maya &lt;maya@example.com&gt; wrote:</div><blockquote class=\"gmail_quote\" \
         style=\"margin:0 0 0 .8ex;border-left:1px #ccc solid;padding-left:1ex\">",
    );
    let mut n = 0;
    while html.len() < bytes {
        n += 1;
        html.push_str(&format!(
            "<p>Point {n}: the figures for the region are attached, with the notes from \
             finance and the <b>open questions</b> for the next review. See \
             <a href=\"https://tracker.example.com/issue/{n}\">issue {n}</a>.</p>"
        ));
    }
    html.push_str("</blockquote></div>");
    html
}

/// A ~`bytes` right-to-left newsletter (Arabic and Hebrew paragraphs with
/// Latin product names and links), laid out word by word (R8).
fn rtl_html(bytes: usize) -> String {
    let mut html = String::with_capacity(bytes + 1024);
    html.push_str("<!DOCTYPE html><html><body dir=\"rtl\">");
    let mut n = 0;
    while html.len() < bytes {
        n += 1;
        html.push_str(&format!(
            "<h2>القسم {n}: الأرقام الفصلية</h2>\
             <p>مرحبا بكم في النشرة الإخبارية الأسبوعية. هذا الأسبوع نقدم لكم أحدث الأخبار \
             عن منتج RumoMail Pro {n} والتحديثات الجديدة. اقرأ <a href=\"https://example.com/ar/{n}\">\
             التقرير الكامل</a> أو تواصل معنا. שלום לכולם, זהו עדכון שבועי על המוצר \
             והשינויים האחרונים במערכת, כולל גרסה {n} ותיקונים רבים.</p>"
        ));
    }
    html.push_str("</body></html>");
    html
}

/// The shortest of `runs` timings of `work` (the least disturbed by other
/// load on the machine), and the result of the last run.
fn fastest<R>(runs: usize, mut work: impl FnMut() -> R) -> (Duration, R) {
    let mut best = Duration::MAX;
    let mut out = None;
    for _ in 0..runs.max(1) {
        let started = Instant::now();
        let result = work();
        best = best.min(started.elapsed());
        out = Some(result);
    }
    (best, out.expect("at least one run"))
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.
}

/// Most message text one frame of the reader may lay out (V1, V2): a
/// screenful of rows plus the overdraw. A long body drawn as one element
/// (a 200-row table is ~45 KB) breaks it.
const FRAME_TEXT_BUDGET: usize = 32 * 1024;
/// Most text in one list row: a block is cut at
/// `body::MAX_BLOCK_BYTES` (6,000), a link is never cut in two.
const ROW_TEXT_BUDGET: usize = 8 * 1024;

/// Work and time of one phase of reading (opening, paging, the wheel).
#[derive(Default)]
struct Phase {
    report: rumomail_app::ui::components::perf::PerfReport,
    /// Most rows and most message text built for one frame.
    rows: usize,
    text_bytes: usize,
}

/// What one large-mail scenario measured.
struct LargeMailRun {
    name: &'static str,
    html_bytes: usize,
    messages: usize,
    convert: Duration,
    prepare: Duration,
    blocks: usize,
    /// The most text in any one row of the prepared bodies.
    largest_row: usize,
    open: Phase,
    page: Phase,
    wheel: Phase,
}

impl std::fmt::Display for LargeMailRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let build = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        writeln!(
            f,
            "V2 {} ({build}): {:.2} MB HTML in {} message(s) -> {} blocks, largest row {} B",
            self.name,
            megabytes(self.html_bytes),
            self.messages,
            self.blocks,
            self.largest_row
        )?;
        writeln!(
            f,
            "V2   background: html -> blocks {:.1} ms, reader preparation {:.1} ms",
            ms(self.convert),
            ms(self.prepare)
        )?;
        for (what, phase) in [
            ("open", &self.open),
            ("page/jump", &self.page),
            ("wheel", &self.wheel),
        ] {
            writeln!(
                f,
                "V2   {what}: {}; per frame at most {} rows, {} B of text",
                phase.report, phase.rows, phase.text_bytes
            )?;
        }
        Ok(())
    }
}

/// Open a large HTML mail in the real reader and measure each stage:
/// HTML -> blocks and the reader's preparation (background work, timed
/// directly, as `prepare_thread` runs them), and the frames on the UI
/// thread while opening it, paging through it and scrolling it with the
/// wheel (the shell's frame monitor: render + layout + prepaint + paint),
/// with the rows and text each frame built.
fn run_large_mail(
    cx: &mut TestAppContext,
    name: &'static str,
    html: String,
    messages: Option<usize>,
) -> LargeMailRun {
    use rumomail_app::ui::reader::body::PreparedBody;
    use rumomail_core::MessageBody;

    let runs = if cfg!(debug_assertions) { 1 } else { 5 };
    let html = Arc::new(html);
    let body = MessageBody {
        plain: None,
        html: Some(html.as_ref().clone()),
    };
    let options = rumomail_core::RenderOptions::default();
    let count = messages.unwrap_or(1);
    let (convert, rendered) = fastest(runs, || {
        (0..count)
            .map(|_| rumomail_gmail::mime::render_body_with(&body, &options))
            .collect::<Vec<_>>()
    });
    let (prepare, prepared) = fastest(runs, || {
        rendered
            .iter()
            .map(|rendered| {
                let body = PreparedBody::new(rendered);
                let rows = body.rows(true);
                (body, rows)
            })
            .collect::<Vec<_>>()
    });
    let blocks = prepared.iter().map(|(body, _)| body.blocks.len()).sum();
    let largest_row = prepared
        .iter()
        .flat_map(|(body, rows)| rows.iter().map(|row| body.row_text_bytes(*row)))
        .max()
        .unwrap_or(0);
    drop((prepared, rendered));

    let (fixture, cx) = open_with(
        |service| {
            service.html_body = Some(html.clone());
            service.thread_messages = messages;
        },
        cx,
    );
    cx.simulate_resize(size(px(1440.), px(900.)));
    let details = inbox_details(&fixture.provider);
    let key = details[3].summary.key.clone();
    *fixture.service.html_thread.lock().unwrap() = Some(key.clone());
    let perf = fixture.shell.update(cx, |shell, cx| {
        shell.set_perf_overlay_visible(true, cx);
        shell.perf().clone()
    });
    // Reading an ordinary mail first: the window and the fonts are warm,
    // as in the app.
    read_thread(&fixture, &details[5].summary.key, cx);
    let reader = fixture.reader.clone();
    let mut phase = Phase::default();
    let note = |phase: &mut Phase, cx: &mut VisualTestContext| {
        let (rows, text) = reader.read_with(cx, |r, _| (r.rows_drawn(), r.text_bytes_drawn()));
        phase.rows = phase.rows.max(rows);
        phase.text_bytes = phase.text_bytes.max(text);
    };

    perf.keep_everything();
    read_thread(&fixture, &key, cx);
    note(&mut phase, cx);
    phase.report = perf.report();
    let open = std::mem::take(&mut phase);

    perf.keep_everything();
    for _ in 0..30 {
        keys(cx, "space");
        note(&mut phase, cx);
    }
    keys(cx, "shift-g");
    note(&mut phase, cx);
    for _ in 0..10 {
        keys(cx, "shift-space");
        note(&mut phase, cx);
    }
    keys(cx, "g g");
    phase.report = perf.report();
    let page = std::mem::take(&mut phase);

    // A trackpad: many small steps, each bringing a little new text in.
    let pane = reader.read_with(cx, |r, _| r.pane_width());
    let position = gpui::point(px(1440. - pane / 2.), px(450.));
    perf.keep_everything();
    let steps = if cfg!(debug_assertions) { 60 } else { 200 };
    for _ in 0..steps {
        cx.simulate_event(gpui::ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-45.))),
            ..Default::default()
        });
        cx.run_until_parked();
        note(&mut phase, cx);
    }
    phase.report = perf.report();
    let wheel = phase;
    let scrolled = reader.read_with(cx, |r, _| r.scroll_top());
    assert!(
        scrolled > 25. * steps as f32,
        "the wheel scrolled the reader: {scrolled}"
    );

    LargeMailRun {
        name,
        html_bytes: html.len() * count,
        messages: count,
        convert,
        prepare,
        blocks,
        largest_row,
        open,
        page,
        wheel,
    }
}

/// Run `test` in a GPUI test context that shapes text with the platform's
/// real text system (CoreText on macOS) instead of the no-op one, so that
/// layout costs what it costs in the app.
fn with_real_text_system(name: &'static str, test: fn(&mut TestAppContext)) {
    gpui::run_test_once(
        0,
        Box::new(move |dispatcher: gpui::TestDispatcher| {
            let mut cx = TestAppContext::build_with_text_system(
                dispatcher.clone(),
                Some(name),
                gpui_platform::current_text_system(),
            );
            test(&mut cx);
            cx.run_until_parked();
            cx.executor().forbid_parking();
            cx.quit();
            cx.run_until_parked();
            drop(cx);
            dispatcher.drain_tasks();
        }),
    );
}

/// V2: the stages of opening and reading about 1 MB of HTML, in the shapes
/// large mail comes in: a newsletter (nested layout tables, inline styles,
/// many links), one long data table, a right-to-left newsletter (laid out
/// word by word), and a long conversation of quoted replies. Text is laid
/// out by CoreText. Prints its measurements (`--nocapture`); judge them in
/// a release build:
///
/// ```text
/// cargo test -p rumomail-app --release --test reader large_html -- --nocapture
/// ```
///
/// The guard is the work per frame (rows and text built), which does not
/// depend on the machine; the time limits are generous (a loaded machine)
/// and only checked in release builds.
#[test]
fn large_html_mail_stages_with_real_text_layout() {
    with_real_text_system("large_html_mail_stages_with_real_text_layout", |cx| {
        let runs = [
            run_large_mail(cx, "newsletter", big_html(1024 * 1024), None),
            run_large_mail(cx, "data table", big_table_html(1024 * 1024), None),
            run_large_mail(cx, "right to left", rtl_html(1024 * 1024), None),
            run_large_mail(cx, "conversation", thread_reply_html(20 * 1024), Some(50)),
        ];
        for run in &runs {
            eprint!("{run}");
        }
        for run in &runs {
            let name = run.name;
            assert!(run.blocks > 15, "{name}: {} blocks", run.blocks);
            assert!(
                run.largest_row <= ROW_TEXT_BUDGET,
                "{name}: a row of {} B of text",
                run.largest_row
            );
            for (what, phase) in [
                ("open", &run.open),
                ("page", &run.page),
                ("wheel", &run.wheel),
            ] {
                assert!(phase.report.frames > 0, "{name} {what}: no frames");
                assert!(
                    (1..200).contains(&phase.rows),
                    "{name} {what}: {} rows in a frame",
                    phase.rows
                );
                assert!(
                    phase.text_bytes <= FRAME_TEXT_BUDGET,
                    "{name} {what}: {} B of text in a frame",
                    phase.text_bytes
                );
                if !cfg!(debug_assertions) {
                    // Targets: 8.3 ms a frame, well under 100 ms of
                    // background work; the limits leave room for load and
                    // for a font's first use (Arabic and Hebrew fallback
                    // fonts cost ~20 ms in the first frame that uses them).
                    assert!(
                        phase.report.median_ms < 8.3 && phase.report.max_ms < 100.,
                        "{name} {what}: {}",
                        phase.report
                    );
                }
            }
            if !cfg!(debug_assertions) {
                assert!(
                    run.convert + run.prepare < Duration::from_millis(250),
                    "{name}: {:.0} + {:.0} ms of background work",
                    ms(run.convert),
                    ms(run.prepare)
                );
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Readable mail (R1-R20): the mail corpus through the production parser and
// renderer, and the reading layout in a window
// ---------------------------------------------------------------------------

fn corpus_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mail_corpus")
        .join(name)
}

/// A corpus message as the reader renders it (R1: HTML preferred).
fn corpus(name: &str) -> (rumomail_gmail::mime::parse::ParsedRaw, RenderedBody) {
    let raw = std::fs::read(corpus_path(name)).unwrap();
    let parsed = rumomail_gmail::mime::parse_rfc822(&raw).unwrap();
    let rendered = rumomail_gmail::mime::render_body_with(
        &parsed.body,
        &rumomail_core::RenderOptions::default(),
    );
    (parsed, rendered)
}

fn kinds(body: &RenderedBody) -> Vec<&'static str> {
    use rumomail_core::BodyBlock as B;
    body.blocks
        .iter()
        .map(|b| match b.parts().1 {
            B::Paragraph { .. } => "P",
            B::Heading { .. } => "H",
            B::Quote { .. } => "Q",
            B::ListItem { .. } => "LI",
            B::Preformatted { .. } => "PRE",
            B::Rule => "HR",
            B::Table(_) => "TABLE",
            B::Button { .. } => "BUTTON",
            B::Image(_) | B::ImagePlaceholder { .. } => "IMG",
            B::Forwarded(_) => "FWD",
            _ => "?",
        })
        .collect()
}

/// Every link target of a body, buttons and linked images included.
fn corpus_links(body: &RenderedBody) -> Vec<(String, String)> {
    use rumomail_core::BodyBlock as B;
    let mut out = Vec::new();
    for block in &body.blocks {
        match block.parts().1 {
            B::Button { label, link } => out.push((label.clone(), link.clone())),
            B::Image(image) => {
                if let Some(link) = &image.link {
                    out.push((image.alt.clone(), link.clone()));
                }
            }
            B::Table(table) => out.extend(
                table
                    .rows
                    .iter()
                    .flatten()
                    .chain(&table.header)
                    .flat_map(|c| &c.spans)
                    .filter_map(|s| s.link.clone().map(|l| (s.text.clone(), l))),
            ),
            other => out.extend(
                other
                    .spans()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|s| s.link.clone().map(|l| (s.text.clone(), l))),
            ),
        }
    }
    out
}

/// R1: commercial mail renders from its HTML part; quoting and AI context
/// keep the plain part; "prefer plain text" and degenerate HTML fall back.
#[test]
fn corpus_html_mail_keeps_its_structure() {
    for name in [
        "01-newsletter-substack.eml",
        "02-receipt-alternative.eml",
        "03-github-pr-review-request.eml",
        "06-calendar-invite.eml",
        "11-german-umlauts.eml",
    ] {
        let (parsed, display) = corpus(name);
        assert!(
            parsed.body.plain.is_some() && parsed.body.html.is_some(),
            "{name}"
        );
        let from_html = rumomail_gmail::mime::html_to_blocks(parsed.body.html.as_deref().unwrap());
        assert_eq!(display, from_html, "{name} renders from HTML");
        // Quoting and AI context use the plain part.
        let plain = rumomail_gmail::mime::render_body(&parsed.body);
        assert_eq!(
            plain,
            rumomail_gmail::mime::plain_to_blocks(parsed.body.plain.as_deref().unwrap()),
            "{name}"
        );
        let preferred = rumomail_gmail::mime::render_body_with(
            &parsed.body,
            &rumomail_core::RenderOptions { prefer_plain: true },
        );
        assert_eq!(preferred, plain, "{name} with prefer plain text");
    }
    let (_, newsletter) = corpus("01-newsletter-substack.eml");
    let k = kinds(&newsletter);
    assert!(
        k.contains(&"H") && k.contains(&"LI") && k.contains(&"BUTTON"),
        "{k:?}"
    );
    // A degenerate HTML part (image only) falls back to the plain text.
    let body = MessageBody {
        plain: Some("The whole message, readable.".into()),
        html: Some(r#"<img src="https://x.example/all-of-it.png" alt="">"#.into()),
    };
    let shown =
        rumomail_gmail::mime::render_body_with(&body, &rumomail_core::RenderOptions::default());
    assert_eq!(shown.to_plain_text(), "The whole message, readable.\n");
}

/// R4, R19: data tables are grids, tracker steps are separate blocks,
/// placeholders are few, statuses sit on their job's line.
#[test]
fn corpus_tables_trackers_and_statuses() {
    for name in ["24-html-edge-cases.eml", "02b-receipt-html-only.eml"] {
        let (_, body) = corpus(name);
        assert!(
            kinds(&body).contains(&"TABLE"),
            "{name}: {:?}",
            kinds(&body)
        );
    }
    let (_, statement) = corpus("24-html-edge-cases.eml");
    let table = statement
        .blocks
        .iter()
        .find_map(|b| match b.parts().1 {
            rumomail_core::BodyBlock::Table(t) => Some(t),
            _ => None,
        })
        .unwrap();
    assert_eq!(table.header.len(), 4);
    assert_eq!(table.align.last(), Some(&rumomail_core::CellAlign::End));

    let (_, shipping) = corpus("07-shipping-update-html.eml");
    let text: Vec<String> = shipping.blocks.iter().map(|b| b.plain_text()).collect();
    for step in ["Ordered", "Shipped", "Out for delivery", "Delivered"] {
        let holders: Vec<&String> = text.iter().filter(|t| t.contains(step)).collect();
        assert_eq!(holders.len(), 1, "{step}: {text:?}");
        for other in ["Ordered", "Shipped", "Out for delivery", "Delivered"] {
            if other != step {
                assert!(
                    !holders[0].contains(other),
                    "{step} and {other} share a block"
                );
            }
        }
    }
    // At most three placeholder rows once neighbouring images share one.
    let prepared = rumomail_app::ui::reader::body::PreparedBody::new(&shipping);
    let image_rows = prepared
        .blocks
        .iter()
        .filter(|b| matches!(b, rumomail_app::ui::reader::body::PreparedBlock::Images(_)))
        .count();
    assert!(image_rows <= 3, "{image_rows} placeholder rows");
    // The social icons are one row of links.
    assert!(
        text.iter()
            .any(|t| t == "Facebook · Instagram · Pinterest · TikTok"),
        "{text:?}"
    );

    let (_, ci) = corpus("04-ci-run-failed-html.eml");
    let text: Vec<String> = ci.blocks.iter().map(|b| b.plain_text()).collect();
    assert!(
        text.iter()
            .any(|t| t.starts_with("✕ failed · test (macos-14, stable)")),
        "{text:?}"
    );
    assert!(
        text.iter().any(|t| t.starts_with("✓ succeeded · clippy")),
        "{text:?}"
    );
    assert!(!text.iter().any(|t| t.contains("Image not loaded")));
}

/// R5, R12, R17, R18: prices, struck prices, block spans, list items with
/// several paragraphs, styled headlines, fine print, linkified text URLs.
#[test]
fn corpus_inline_styles_lists_and_headlines() {
    let (_, edge) = corpus("24-html-edge-cases.eml");
    let text = edge.to_plain_text();
    assert!(
        text.contains("$19.99 /mo") && text.contains("Footnote¹"),
        "{text}"
    );
    assert!(text.contains("Order #A-1001\nPlaced Dec 3\n"), "{text}");
    assert!(
        text.contains("First block link\nSecond block link\n"),
        "{text}"
    );
    assert!(matches!(
        edge.blocks[0].parts().1,
        rumomail_core::BodyBlock::Heading { level: 1, .. }
    ));
    // "1. First" then a marker-less continuation, then "2. Second".
    let items: Vec<(Option<u32>, bool, String)> = edge
        .blocks
        .iter()
        .filter_map(|b| match b.parts() {
            (attrs, rumomail_core::BodyBlock::ListItem { ordinal, .. }) => {
                Some((*ordinal, attrs.continuation, b.plain_text()))
            }
            _ => None,
        })
        .collect();
    let first = items.iter().position(|i| i.2 == "First").unwrap();
    assert_eq!(items[first].0, Some(1));
    assert_eq!(items[first + 1], (None, true, "still first".into()));
    assert_eq!(items[first + 2].0, Some(2));
    let links: Vec<String> = corpus_links(&edge).into_iter().map(|(_, l)| l).collect();
    assert!(
        links
            .iter()
            .any(|l| l.starts_with("https://example.com/a/really/long/path")),
        "{links:?}"
    );

    let (_, marketing) = corpus("10-marketing-heavy-tables-html.eml");
    let parka = marketing
        .blocks
        .iter()
        .find(|b| b.plain_text().starts_with("$189.99"))
        .expect("the sale price");
    assert!(
        parka
            .spans()
            .unwrap()
            .iter()
            .any(|s| s.strikethrough && s.text.contains("$199.00"))
    );
    assert!(
        marketing
            .blocks
            .iter()
            .any(|b| matches!(b.parts().1, rumomail_core::BodyBlock::Heading { .. }))
    );
    let fine_print = marketing
        .blocks
        .iter()
        .find(|b| b.plain_text().starts_with("*Offer valid"))
        .unwrap();
    assert!(fine_print.parts().0.small && fine_print.parts().0.muted);
    for name in ["02b-receipt-html-only.eml", "07-shipping-update-html.eml"] {
        let (_, body) = corpus(name);
        assert!(
            kinds(&body).contains(&"H")
                || body
                    .blocks
                    .iter()
                    .any(|b| b.plain_text().starts_with("Receipt from")),
            "{name}"
        );
    }
    let (_, outlook) = corpus("19-outlook-html-reply.eml");
    let disclaimer = outlook.blocks.last().unwrap();
    assert!(disclaimer.parts().0.small && disclaimer.parts().0.history);
}

/// R3, R6, R14, R15, R17: links are reachable, labelled and checked.
#[test]
fn corpus_links_buttons_and_phishing() {
    // 14: image-only mail exposes its links.
    let (_, image_only) = corpus("14-image-only-html.eml");
    let links = corpus_links(&image_only);
    assert!(
        links.len() >= 3 && links.iter().all(|(_, l)| l.starts_with("https://")),
        "{links:?}"
    );
    let prepared = rumomail_app::ui::reader::body::PreparedBody::new(&image_only);
    assert!(prepared.mostly_images.is_some());
    // Buttons in 04, 06, 07, 10.
    for (name, label) in [
        ("04-ci-run-failed-html.eml", "View workflow run"),
        ("06-calendar-invite.eml", "Join with Google Meet"),
        ("07-shipping-update-html.eml", "Track package"),
        ("10-marketing-heavy-tables-html.eml", "SHOP NOW"),
    ] {
        let (_, body) = corpus(name);
        assert!(
            body.blocks.iter().any(|b| matches!(b.parts().1, rumomail_core::BodyBlock::Button { label: l, .. } if l == label)),
            "{name}: {label}"
        );
    }
    // 03: file names are not domains: no warnings.
    let (_, github) = corpus("03-github-pr-review-request.eml");
    for (label, url) in corpus_links(&github) {
        assert!(
            !rumomail_core::links::link_mismatch(&label, &url),
            "{label} -> {url}"
        );
    }
    // 16: every deceptive link is flagged, with the badge in the prepared
    // text, and nothing unsafe survives.
    let (_, phishing) = corpus("16-mismatched-links-phishing-html.eml");
    let flagged: Vec<String> = corpus_links(&phishing)
        .into_iter()
        .filter(|(label, url)| rumomail_core::links::link_mismatch(label, url))
        .map(|(label, _)| label)
        .collect();
    assert!(
        flagged.iter().any(|l| l.contains("paypal.com/signin")),
        "{flagged:?}"
    );
    assert!(
        flagged.iter().any(|l| l.contains("paypal.com/myaccount")),
        "{flagged:?}"
    );
    assert!(
        flagged.iter().any(|l| l.contains("Visit paypal.com today")),
        "{flagged:?}"
    );
    assert!(
        !flagged.iter().any(|l| l.contains("northwind.example/help")),
        "{flagged:?}"
    );
    let prepared = rumomail_app::ui::reader::body::PreparedBody::new(&phishing);
    assert!(prepared.links.iter().filter(|(_, l)| l.mismatch).count() >= 3);
    // 15: wrapped URLs are joined, bare domains linked, redirects unwrapped
    // for display; no label is longer than a line.
    let (_, tracking) = corpus("15-long-urls-tracking-plain.eml");
    let links: Vec<String> = corpus_links(&tracking)
        .into_iter()
        .map(|(_, l)| l)
        .collect();
    assert!(
        links
            .iter()
            .any(|l| l.ends_with("Mail+Migration+Runbook+2026+Cutover+Plan")
                || l.contains("Runbook+2026+Cutover")),
        "{links:?}"
    );
    assert!(
        links.contains(&"https://northwind.example/onboarding".to_owned()),
        "{links:?}"
    );
    let prepared = rumomail_app::ui::reader::body::PreparedBody::new(&tracking);
    let max = rumomail_app::ui::reader::body::LINK_LABEL_CHARS;
    for (visible, link) in &prepared.links {
        assert!(visible.chars().count() <= max, "{visible}");
        assert!(!link.host.is_empty());
    }
    // (R3) Every redirect shows where it really goes: in the label, in the
    // picker's host and in the tooltip, which also keeps the full link. A
    // click still opens the link as written. The corpus redirectors live
    // under `.example`, so none is a well-known service: each is named
    // next to its link.
    for (destination, label, via) in [
        (
            "docs.northwind.example",
            "docs.northwind.example/document/d/",
            "google.example",
        ),
        (
            "grafana.northwind.example",
            "grafana.northwind.example/d/mail-sync/",
            "nam12.safelinks.protection.outlook.example",
        ),
        (
            "vendor.example",
            "vendor.example/pricing/enterprise",
            "urldefense.example",
        ),
    ] {
        let (visible, link) = prepared
            .links
            .iter()
            .find(|(_, l)| l.host.as_ref() == destination)
            .unwrap_or_else(|| panic!("{destination}: {:?}", prepared.links));
        assert!(visible.starts_with(label), "{visible}");
        assert_eq!(link.via.as_deref(), Some(via));
        assert!(!link.mismatch, "{visible}");
        assert!(
            link.tooltip
                .starts_with(&format!("Goes to {destination} through {via}")),
            "{}",
            link.tooltip
        );
        assert!(
            link.tooltip.ends_with(link.url.as_ref()),
            "{}",
            link.tooltip
        );
        assert!(link.url.contains(via), "the original is what a click opens");
        assert!(
            link.destination
                .as_deref()
                .is_some_and(|d| d.starts_with(&format!("https://{destination}/"))),
            "{:?}",
            link.destination
        );
    }
    // The marketing tracker's opaque id does not decode: it stays itself.
    assert!(
        prepared
            .links
            .iter()
            .any(|(v, l)| v.starts_with("click.mlsend.example/link/c/") && l.destination.is_none()),
        "{:?}",
        prepared.links
    );
    // "6. In angle brackets: <URL>": the intro is not the label and the
    // brackets are gone.
    let (visible, _) = prepared
        .links
        .iter()
        .find(|(_, l)| l.host.as_ref() == "status.northwind.example")
        .unwrap();
    assert!(
        visible.starts_with("status.northwind.example/incidents/"),
        "{visible}"
    );
    assert!(
        !prepared.links.iter().any(|(v, _)| v.contains("brackets")),
        "{:?}",
        prepared.links
    );
    let text = prepared.to_plain_text();
    assert!(
        text.contains("6. In angle brackets: status.northwind.example/incidents/"),
        "{text}"
    );
    let (_, newsletter) = corpus("01-newsletter-substack.eml");
    let prepared = rumomail_app::ui::reader::body::PreparedBody::new(&newsletter);
    for (visible, _) in &prepared.links {
        assert!(visible.chars().count() <= 60, "{visible}");
    }
}

/// R3: no link label in corpus 01 or 15 wraps. Every text of the body is
/// shaped at the reading measure (the column a 1320 pt window gets) and no
/// line break falls inside a link. The test text system gives every
/// character 0.6 em, wider than the system font's URL text, word joiners
/// included, so this is the pessimistic case.
#[gpui::test]
fn corpus_link_labels_stay_on_one_line(cx: &mut TestAppContext) {
    use rumomail_app::ui::reader::body::{BODY_SIZE, PreparedBlock, PreparedBody, READING_MEASURE};
    let cx = cx.add_empty_window();
    for name in [
        "15-long-urls-tracking-plain.eml",
        "01-newsletter-substack.eml",
        "16-mismatched-links-phishing-html.eml",
    ] {
        let (_, body) = corpus(name);
        let prepared = PreparedBody::new(&body);
        let mut texts = Vec::new();
        for block in &prepared.blocks {
            match block {
                PreparedBlock::Paragraph(text)
                | PreparedBlock::Heading { text, .. }
                | PreparedBlock::Quote { text, .. }
                | PreparedBlock::ListItem { text, .. } => texts.push(text.clone()),
                PreparedBlock::Table(table) => texts.extend(
                    table
                        .header
                        .iter()
                        .chain(table.rows.iter().flatten())
                        .cloned(),
                ),
                _ => {}
            }
        }
        let mut checked = 0;
        for text in texts.iter().filter(|t| !t.links.is_empty()) {
            let lines = cx.update(|window, _| {
                let run = gpui::TextRun {
                    len: text.text.len(),
                    font: gpui::font(".SystemUIFont"),
                    color: gpui::black(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let runs: Vec<gpui::TextRun> = text
                    .text
                    .split('\n')
                    .map(|line| gpui::TextRun {
                        len: line.len(),
                        ..run.clone()
                    })
                    .collect();
                window
                    .text_system()
                    .shape_text(
                        text.text.clone(),
                        BODY_SIZE,
                        &runs,
                        Some(READING_MEASURE),
                        None,
                    )
                    .unwrap()
            });
            // Byte offsets (in the whole text) at which a wrapped row starts.
            let mut breaks = Vec::new();
            let mut offset = 0;
            for line in &lines {
                for boundary in &line.wrap_boundaries {
                    let glyph =
                        &line.unwrapped_layout.runs[boundary.run_ix].glyphs[boundary.glyph_ix];
                    breaks.push(offset + glyph.index);
                }
                offset += line.text.len() + 1;
            }
            for link in text.links.iter() {
                let label = &text.text[link.range.clone()];
                assert!(
                    !breaks
                        .iter()
                        .any(|at| link.range.start < *at && *at < link.range.end),
                    "{name}: the label {label:?} wraps"
                );
                checked += 1;
            }
        }
        assert!(checked >= 4, "{name}: {checked} links checked");
    }
}

/// R3: the `w` picker names the real host of a redirect and offers it as
/// a choice of its own; a plain choice opens the link as written.
#[gpui::test]
fn the_link_picker_shows_and_offers_the_real_destination(cx: &mut TestAppContext) {
    let (_, tracking) = corpus("15-long-urls-tracking-plain.eml");
    let (fixture, cx) = open_with(|service| service.display_body = Some(tracking.clone()), cx);
    let detail = inbox_details(&fixture.provider).into_iter().next().unwrap();
    read_thread(&fixture, &detail.summary.key, cx);
    cx.run_until_parked();
    let reader = &fixture.reader;
    keys(cx, "w");
    let picker = reader
        .read_with(cx, |reader, _| reader.link_picker().cloned())
        .expect("`w` opens the link picker");
    let items = picker.read_with(cx, |picker, _| {
        picker
            .items()
            .iter()
            .map(|item| (item.title.to_string(), item.detail.to_string()))
            .collect::<Vec<_>>()
    });
    let find = |title: &str| {
        items
            .iter()
            .find(|(t, _)| t.starts_with(title))
            .unwrap_or_else(|| panic!("{title}: {items:?}"))
            .1
            .clone()
    };
    assert_eq!(
        find("docs.northwind.example/document"),
        "docs.northwind.example via google.example"
    );
    assert_eq!(
        find("vendor.example/pricing"),
        "vendor.example via urldefense.example"
    );
    assert!(
        items.iter().any(|(t, d)| t
            .starts_with("vendor.example/pricing/enterprise (real destination)")
            && d == "vendor.example, skipping urldefense.example"),
        "{items:?}"
    );
    assert!(
        !items.iter().any(|(_, d)| d.contains("brackets")),
        "{items:?}"
    );
    keys(cx, "escape");

    // Enter on a plain row opens the link as written (the redirector) ...
    keys(cx, "w");
    type_text(cx, "vendor");
    keys(cx, "enter");
    let opened = cx.opened_url().unwrap();
    assert!(
        opened.starts_with("https://urldefense.example/v3/__https://vendor.example/"),
        "{opened}"
    );
    // ... the "real destination" row, right below it, opens the
    // destination itself.
    keys(cx, "w");
    type_text(cx, "vendor");
    keys(cx, "down enter");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://vendor.example/pricing/enterprise?plan=annual&seats=50")
    );
}

/// R10, R11, R13, R16, R20: plain-text structure, forwarded cards,
/// attached messages, reply history, invitations.
#[test]
fn corpus_plain_text_replies_and_forwards() {
    let (_, flowed) = corpus("21-format-flowed-plain.eml");
    let first = flowed.blocks[0].plain_text();
    assert!(
        first.contains("a few thoughts that I want to share"),
        "{first}"
    );
    assert!(flowed.blocks.last().unwrap().parts().0.signature);
    let (_, patch) = corpus("22-dev-list-patch-plain.eml");
    let k = kinds(&patch);
    assert!(k.iter().filter(|k| **k == "PRE").count() >= 2, "{k:?}");
    let (_, newsletter) = corpus("23-plain-text-newsletter.eml");
    let k = kinds(&newsletter);
    assert!(
        k.contains(&"H") && k.contains(&"LI") && k.contains(&"PRE") && k.contains(&"HR"),
        "{k:?}"
    );
    let (_, thread) = corpus("08-long-plain-thread.eml");
    assert!(thread.blocks.iter().any(|b| b.parts().0.signature));
    for name in [
        "08-long-plain-thread.eml",
        "20-apple-mail-reply.eml",
        "20b-apple-mail-reply-html-only.eml",
        "19-outlook-html-reply.eml",
    ] {
        let (_, body) = corpus(name);
        let prepared = rumomail_app::ui::reader::body::PreparedBody::new(&body);
        assert!(!prepared.folds.is_empty(), "{name} folds its history");
    }
    let (_, newsletter) = corpus("01-newsletter-substack.eml");
    let prepared = rumomail_app::ui::reader::body::PreparedBody::new(&newsletter);
    assert!(prepared.folds.is_empty(), "the pull-quote is not folded");
    let (_, apple) = corpus("20b-apple-mail-reply-html-only.eml");
    assert_eq!(
        apple
            .blocks
            .iter()
            .filter(|b| matches!(b.parts().1, rumomail_core::BodyBlock::ListItem { .. }))
            .count(),
        3
    );
    for name in [
        "09-forwarded-chain.eml",
        "09b-forwarded-chain-html-only.eml",
    ] {
        let (_, body) = corpus(name);
        assert_eq!(
            kinds(&body).iter().filter(|k| **k == "FWD").count(),
            2,
            "{name}"
        );
    }
    for name in [
        "18-attachments-and-forwarded-eml.eml",
        "18b-forward-as-inline-rfc822.eml",
    ] {
        let (parsed, _) = corpus(name);
        assert!(
            parsed
                .attachments
                .iter()
                .any(|a| a.meta.mime_type == "message/rfc822"
                    && a.meta.filename == "Revised offer.eml"),
            "{name}: {:?}",
            parsed
                .attachments
                .iter()
                .map(|a| &a.meta.filename)
                .collect::<Vec<_>>()
        );
        assert!(
            parsed
                .attachments
                .iter()
                .all(|a| a.meta.filename != "noname")
        );
    }
    let (parsed, _) = corpus("06-calendar-invite.eml");
    assert!(
        !parsed
            .body
            .plain
            .as_deref()
            .unwrap_or("")
            .contains("BEGIN:VCALENDAR")
    );
    let names: Vec<&str> = parsed
        .attachments
        .iter()
        .map(|a| a.meta.filename.as_str())
        .collect();
    assert_eq!(names, ["invite.ics"]);
    let (parsed, _) = corpus("12-japanese-iso2022jp.eml");
    assert!(
        parsed
            .body
            .plain
            .as_deref()
            .unwrap()
            .contains("いつもお世話になっております")
    );
    assert!(
        !parsed.fields.from.display().contains('$'),
        "{}",
        parsed.fields.from.display()
    );
    let (_, rtl) = corpus("13-rtl-arabic-hebrew-html.eml");
    assert!(rtl.blocks.iter().filter(|b| b.parts().0.rtl).count() >= 5);
}

/// R2: the body keeps a reading measure in a wide window, in the reader's
/// virtualised rows and in the one-piece renderer; text is 15/24.
#[gpui::test]
fn the_body_keeps_a_reading_measure_in_a_wide_window(cx: &mut TestAppContext) {
    let (_, newsletter) = corpus("01-newsletter-substack.eml");
    let (fixture, cx) = open_with(
        |service| service.display_body = Some(newsletter.clone()),
        cx,
    );
    cx.simulate_resize(size(px(1800.), px(900.)));
    let detail = inbox_details(&fixture.provider).into_iter().next().unwrap();
    read_thread(&fixture, &detail.summary.key, cx);
    cx.run_until_parked();
    let paragraph = cx
        .debug_bounds("body-row-paragraph")
        .expect("a paragraph row is drawn");
    let measure = f32::from(rumomail_app::ui::reader::body::READING_MEASURE);
    assert!(
        f32::from(paragraph.size.width) <= measure + 0.5,
        "{:?}",
        paragraph.size
    );
    let pane = fixture
        .reader
        .read_with(cx, |reader, _| reader.pane_width());
    assert!(
        pane > measure + 100.,
        "the pane ({pane}) is wider than the measure"
    );
    assert_eq!(f32::from(rumomail_app::ui::reader::body::BODY_SIZE), 15.);
    assert_eq!(f32::from(rumomail_app::ui::reader::body::BODY_LINE), 24.);
    assert_eq!(f32::from(rumomail_app::ui::reader::body::CODE_SIZE), 13.);

    // The one-piece renderer (previews) keeps the same column.
    struct Preview(RenderedBody);
    impl gpui::Render for Preview {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            use gpui::{ParentElement as _, Styled as _};
            gpui::div()
                .w(px(1500.))
                .child(rumomail_app::ui::reader::render_body(&self.0, 7, cx))
        }
    }
    let preview = cx.cx.add_window(|_, _| Preview(newsletter.clone()));
    let mut preview_cx = VisualTestContext::from_window(preview.into(), &cx.cx);
    preview_cx.run_until_parked();
    let row = preview_cx
        .debug_bounds("body-row-paragraph")
        .expect("drawn in the preview");
    assert!(f32::from(row.size.width) <= measure + 0.5, "{:?}", row.size);
}

/// A horizontal rule keeps its spacing inside its row of the message card:
/// a margin there collapsed through the card's block wrappers and left a
/// strip of the card without background or side borders.
#[gpui::test]
fn a_rule_keeps_its_spacing_inside_the_message_card(cx: &mut TestAppContext) {
    let (_, newsletter) = corpus("23-plain-text-newsletter.eml");
    assert!(kinds(&newsletter).contains(&"HR"));
    let (fixture, cx) = open_with(
        |service| service.display_body = Some(newsletter.clone()),
        cx,
    );
    cx.simulate_resize(size(px(1320.), px(4000.)));
    let detail = inbox_details(&fixture.provider).into_iter().next().unwrap();
    read_thread(&fixture, &detail.summary.key, cx);
    cx.run_until_parked();
    let row = cx
        .debug_bounds("body-row-rule")
        .expect("a rule row is drawn");
    let line = cx
        .debug_bounds("body-rule-line")
        .expect("the rule is drawn");
    assert_eq!(f32::from(line.size.height), 1.);
    let gap = f32::from(rumomail_app::theme::space::S1);
    assert!(
        f32::from(row.bottom() - line.bottom()) >= gap - 0.5,
        "the space below the rule is part of the row: row {row:?}, line {line:?}"
    );
    assert!(
        f32::from(line.top() - row.top()) >= gap - 0.5,
        "and the space above: row {row:?}, line {line:?}"
    );
}

/// A8: at every window size every toolbar action is reachable (a button or
/// an item of the "…" menu) and no two controls overlap; a narrow window
/// gets a back button.
#[gpui::test]
fn every_toolbar_action_is_reachable_at_every_window_size(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    let detail = inbox_details(&fixture.provider).into_iter().next().unwrap();
    const IDS: [&str; 13] = [
        "reader-archive",
        "reader-trash",
        "reader-unread",
        "reader-star",
        "reader-label",
        "reader-move",
        "reader-snooze",
        "reader-reply",
        "reader-reply-all",
        "reader-forward",
        "reader-summarize",
        "reader-sender",
        "reader-print",
    ];
    const SELECTORS: [&str; 13] = [
        "reader-archive-icon",
        "reader-trash-icon",
        "reader-unread-icon",
        "reader-star-icon",
        "reader-label-icon",
        "reader-move-icon",
        "reader-snooze-icon",
        "reader-reply-icon",
        "reader-reply-all-icon",
        "reader-forward-icon",
        "reader-summarize-icon",
        "reader-sender-icon",
        "reader-print-icon",
    ];
    for (width, height) in [(760., 520.), (1000., 700.), (1320., 820.)] {
        cx.simulate_resize(size(px(width), px(height)));
        read_thread(&fixture, &detail.summary.key, cx);
        cx.run_until_parked();
        cx.run_until_parked();
        let hidden = fixture
            .reader
            .read_with(cx, |reader, _| reader.hidden_toolbar_actions());
        let mut boxes = Vec::new();
        for (id, selector) in IDS.iter().zip(SELECTORS) {
            match cx.debug_bounds(selector) {
                Some(bounds) => {
                    assert!(
                        f32::from(bounds.origin.x + bounds.size.width) <= width,
                        "{id} is off screen at {width}"
                    );
                    boxes.push((*id, bounds));
                }
                None => assert!(
                    !hidden.is_empty(),
                    "{id} is neither shown nor in the menu at {width}x{height}"
                ),
            }
        }
        assert_eq!(
            boxes.len() + hidden.len(),
            IDS.len(),
            "at {width}: {hidden:?}"
        );
        if !hidden.is_empty() {
            assert!(
                cx.debug_bounds("reader-more-icon").is_some(),
                "the … button at {width}"
            );
        }
        for (a, (id_a, box_a)) in boxes.iter().enumerate() {
            for (id_b, box_b) in &boxes[a + 1..] {
                assert!(
                    !box_a.intersects(box_b),
                    "{id_a} overlaps {id_b} at {width}"
                );
            }
        }
        let list_hidden = fixture
            .reader
            .read_with(cx, |reader, _| reader.list_hidden());
        assert_eq!(
            cx.debug_bounds("reader-back-label").is_some(),
            list_hidden,
            "back button iff the list is hidden at {width}"
        );
    }
    // The narrowest window hides the list: the back button returns to it.
    cx.simulate_resize(size(px(760.), px(520.)));
    read_thread(&fixture, &detail.summary.key, cx);
    if fixture
        .reader
        .read_with(cx, |reader, _| reader.list_hidden())
    {
        let back = cx.debug_bounds("reader-back-label").unwrap();
        cx.simulate_click(back.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::ThreadList));
    }
}

fn failed_send(
    id: i64,
    account: AccountId,
    draft: &str,
    failure: rumomail_core::mutation::FailureKind,
) -> PendingMutation {
    PendingMutation {
        id: MutationId(id),
        account_id: account,
        mutation: Mutation::SendDraft {
            draft_id: DraftId::new(draft),
            not_before: rumomail_core::Timestamp::now(),
        },
        state: MutationState::Failed,
        created_at: rumomail_core::Timestamp::now(),
        attempts: 5,
        next_attempt_at: rumomail_core::Timestamp::now(),
        last_error: Some("550 5.7.1 Message rejected".into()),
        failure: Some(failure),
    }
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
}

/// A10: Outbox and Scheduled entries have real buttons; the primary one
/// follows why the send failed.
#[gpui::test]
fn outbox_and_scheduled_entries_have_buttons(cx: &mut TestAppContext) {
    use rumomail_app::ui::thread_list::views::AuxKind;
    use rumomail_core::mutation::FailureKind;
    let (fixture, cx) = open_with(|_| {}, cx);
    cx.simulate_resize(size(px(1320.), px(820.)));
    let account = fixture.provider.list_accounts().unwrap()[0].id;
    fixture.provider.inject_outbox(failed_send(
        9401,
        account,
        "local:transient",
        FailureKind::Transient,
    ));
    cx.run_until_parked();
    cx.update(|_, cx| MailViews::show(AuxKind::Outbox, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("reader-entry-retry-label").is_some());
    assert!(
        cx.debug_bounds("reader-entry-edit-label").is_none(),
        "transient: no edit"
    );
    click(cx, "reader-entry-retry-label");
    assert_eq!(fixture.provider.retried_mutations(), vec![MutationId(9401)]);

    // A refused message: "Edit message" first, "Try again" still there.
    fixture.provider.inject_outbox(failed_send(
        9402,
        account,
        "local:permanent",
        FailureKind::Permanent,
    ));
    cx.run_until_parked();
    let views = cx.update(|_, cx| MailViews::global(cx));
    let index = views.read_with(cx, |views, _| {
        views
            .outbox()
            .iter()
            .position(|row| row.entry.id == MutationId(9402))
            .unwrap()
    });
    views.update(cx, |views, cx| views.move_cursor(index, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("reader-entry-edit-label").is_some());
    let edit = cx.debug_bounds("reader-entry-edit-label").unwrap();
    let retry = cx.debug_bounds("reader-entry-retry-label").unwrap();
    assert!(
        edit.origin.x < retry.origin.x,
        "the primary button comes first"
    );
    // `enter` does what the primary button does: edit, not send the
    // refused message again. The hint sits on that button.
    assert!(cx.debug_bounds("reader-entry-edit-key").is_some());
    assert!(cx.debug_bounds("reader-entry-retry-key").is_none());
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    cx.update(|_, cx| {
        let events = events.clone();
        cx.subscribe(&views, move |_, event: &ViewsEvent, _| {
            events.borrow_mut().push(event.clone())
        })
        .detach();
    });
    views.update(cx, |views, cx| views.activate(cx));
    cx.run_until_parked();
    assert_eq!(
        events.borrow().clone(),
        vec![ViewsEvent::EditScheduled {
            account,
            draft: DraftId::new("local:permanent"),
        }],
        "enter opens the message for editing"
    );
    assert_eq!(
        fixture.provider.retried_mutations(),
        vec![MutationId(9401)],
        "and does not send it again"
    );
    assert_eq!(
        fixture.shell.read_with(cx, |shell, _| shell.overlay()),
        Some(OverlayKind::Composer),
        "the composer has the message"
    );
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert_eq!(
        fixture.shell.read_with(cx, |shell, _| shell.overlay()),
        None
    );
    click(cx, "reader-entry-discard-label");
    assert!(
        views.read_with(cx, |views, _| views
            .outbox()
            .iter()
            .all(|row| row.entry.id != MutationId(9402))),
        "discarded"
    );

    // Scheduled: Edit, Send now, Cancel sending.
    let mut draft = Draft::new(DraftId::new("local:later"), account);
    draft.subject = "Happy new year".into();
    fixture.provider.inject_scheduled(
        &draft,
        rumomail_core::Timestamp::now().plus(Duration::from_secs(48 * 3600)),
    );
    cx.update(|_, cx| MailViews::show(AuxKind::Scheduled, cx));
    cx.run_until_parked();
    for selector in [
        "reader-entry-edit-label",
        "reader-entry-send-now-label",
        "reader-entry-discard-label",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
    click(cx, "reader-entry-send-now-label");
    assert_eq!(
        fixture.service.rescheduled.lock().unwrap().clone(),
        vec![DraftId::new("local:later")]
    );
    click(cx, "reader-entry-discard-label");
    assert!(
        views.read_with(cx, |views, _| views.scheduled().is_empty()),
        "cancelled"
    );
}

/// A15: several checked conversations get a summary with labelled
/// actions instead of a conversation; the toolbar is hidden.
#[gpui::test]
fn a_multi_selection_shows_a_summary_with_actions(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|_| {}, cx);
    cx.simulate_resize(size(px(1320.), px(820.)));
    let details = inbox_details(&fixture.provider);
    read_thread(&fixture, &details[0].summary.key, cx);
    assert!(cx.debug_bounds("reader-archive-icon").is_some());
    let keys: Vec<ThreadKey> = details
        .iter()
        .take(3)
        .map(|d| d.summary.key.clone())
        .collect();
    fixture.shell.update(cx, |shell, cx| {
        shell
            .mailbox()
            .update(cx, |mailbox, cx| mailbox.set_selection(keys.clone(), cx))
    });
    cx.run_until_parked();
    let summary = fixture
        .reader
        .read_with(cx, |reader, _| reader.selection_summary().cloned())
        .expect("a summary");
    assert_eq!(summary.count, 3);
    assert_eq!(summary.cards.len(), 3);
    assert_eq!(
        summary.cards[0].0.as_ref(),
        details[0].summary.subject.trim()
    );
    assert!(
        cx.debug_bounds("reader-archive-icon").is_none(),
        "no per-thread toolbar"
    );
    for selector in [
        "reader-selection-archive-label",
        "reader-selection-trash-label",
        "reader-selection-read-label",
        "reader-selection-label-label",
        "reader-selection-move-label",
        "reader-selection-snooze-label",
        "reader-selection-clear-label",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
    // Archive acts on all three.
    let before = inbox_len(&fixture.provider);
    click(cx, "reader-selection-archive-label");
    assert_eq!(inbox_len(&fixture.provider), before - 3);
    // Clearing the selection brings the conversation back.
    fixture.shell.update(cx, |shell, cx| {
        shell.mailbox().update(cx, |mailbox, cx| {
            mailbox.set_selection(keys[..2].to_vec(), cx)
        })
    });
    cx.run_until_parked();
    click(cx, "reader-selection-clear-label");
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.selection_summary().is_none())
    );
}

/// R7: the `cid:` images of corpus 17b are drawn from the message's own
/// parts, decoded off the UI thread, only for expanded messages, at their
/// declared size; nothing else is fetched.
#[gpui::test]
fn inline_cid_images_are_drawn_from_the_message_itself(cx: &mut TestAppContext) {
    let (parsed, _) = corpus("17b-inline-cid-images-html-only.eml");
    let image_parts: Vec<String> = parsed
        .attachments
        .iter()
        .filter(|p| p.meta.content_id.is_some())
        .map(|p| p.meta.part_id.clone())
        .collect();
    assert_eq!(image_parts.len(), 3, "the fixture has three cid parts");
    let dir = temp_dir("inline-images");
    let (fixture, cx) = open_with(
        |service| {
            service.corpus_body = Some(parsed.body.clone());
            service.corpus_parts = Some(parsed.attachments.clone());
            service.attachments_dir = Some(dir.clone());
        },
        cx,
    );
    cx.simulate_resize(size(px(1400.), px(900.)));
    // A conversation of several messages: the older ones start collapsed.
    let detail = inbox_details(&fixture.provider)
        .into_iter()
        .find(|d| d.messages.len() >= 2 && !d.messages[0].message.is_unread())
        .expect("a demo conversation with an older read message");
    read_thread(&fixture, &detail.summary.key, cx);
    cx.run_until_parked();

    let newest = detail.messages.last().unwrap().message.id.clone();
    let oldest = detail.messages[0].message.id.clone();
    let counts = |cx: &mut VisualTestContext, id: &rumomail_core::MessageId| {
        fixture.reader.read_with(cx, |reader, _| {
            reader
                .inline_pictures(id)
                .map(|p| (p.ready_count(), p.failed_count(), p.pending_count()))
        })
    };
    assert_eq!(counts(cx, &newest), Some((3, 0, 0)));
    // The collapsed message fetched nothing yet.
    assert_eq!(counts(cx, &oldest), None);
    let fetched = fixture.service.fetched.lock().unwrap().clone();
    assert_eq!(fetched.len(), 3, "{fetched:?}");
    assert!(fetched.iter().all(|part| image_parts.contains(part)));

    // Drawn as pictures, the chart at its declared 480x240.
    let picture = cx
        .debug_bounds("body-picture")
        .expect("an inline picture is drawn");
    assert_eq!(
        (
            f32::from(picture.size.width),
            f32::from(picture.size.height)
        ),
        (480., 240.)
    );

    // Opening the older message fetches its images too.
    keys(cx, ";");
    cx.run_until_parked();
    assert_eq!(counts(cx, &oldest), Some((3, 0, 0)));

    // Leaving the conversation (a view without any) releases them.
    fixture.shell.update(cx, |shell, cx| {
        shell
            .mailbox()
            .update(cx, |mailbox, cx| mailbox.search("zzzqqqxxnomatch", cx));
    });
    cx.run_until_parked();
    assert!(fixture.reader.read_with(cx, |r, _| r.thread().is_none()));
    assert_eq!(counts(cx, &newest), None);
}

/// R7: an inline part that is not a picture, or is corrupt, stays a
/// placeholder; the reader does not panic and nothing remote is fetched.
#[gpui::test]
fn broken_inline_parts_stay_placeholders(cx: &mut TestAppContext) {
    let (mut parsed, _) = corpus("17b-inline-cid-images-html-only.eml");
    // First part: corrupt bytes. Second: not an image type at all.
    parsed.attachments[0].data = b"\x89PNG\r\n\x1a\nnot really".to_vec();
    parsed.attachments[1].meta.mime_type = "text/html".into();
    parsed.attachments[1].data = b"<script>alert(1)</script>".to_vec();
    let dir = temp_dir("inline-broken");
    let (fixture, cx) = open_with(
        |service| {
            service.corpus_body = Some(parsed.body.clone());
            service.corpus_parts = Some(parsed.attachments.clone());
            service.attachments_dir = Some(dir.clone());
        },
        cx,
    );
    let detail = inbox_details(&fixture.provider).into_iter().next().unwrap();
    read_thread(&fixture, &detail.summary.key, cx);
    cx.run_until_parked();
    let newest = detail.messages.last().unwrap().message.id.clone();
    let counts = fixture.reader.read_with(cx, |reader, _| {
        reader
            .inline_pictures(&newest)
            .map(|p| (p.ready_count(), p.failed_count(), p.pending_count()))
    });
    // One good picture, one failed decode; the text/html part is never
    // requested.
    assert_eq!(counts, Some((1, 1, 0)));
    let fetched = fixture.service.fetched.lock().unwrap().clone();
    assert!(
        !fetched.contains(&parsed.attachments[1].meta.part_id),
        "{fetched:?}"
    );
    assert!(
        cx.debug_bounds("body-image").is_some(),
        "placeholders remain"
    );
}

/// R11: a message attached as `message/rfc822` (corpus 18) is named after
/// its Subject and opens in place with Enter, sanitised like any body;
/// Enter again closes it. Nothing is handed to Quick Look.
#[gpui::test]
fn an_attached_message_is_read_in_place(cx: &mut TestAppContext) {
    let (parsed, _) = corpus("18-attachments-and-forwarded-eml.eml");
    let rfc822 = parsed
        .attachments
        .iter()
        .position(|p| p.meta.mime_type == "message/rfc822")
        .expect("corpus 18 forwards a message as an attachment");
    assert_eq!(
        parsed.attachments[rfc822].meta.filename,
        "Revised offer.eml"
    );
    let part_id = parsed.attachments[rfc822].meta.part_id.clone();
    let dir = temp_dir("nested");
    let (fixture, cx) = open_with(
        |service| {
            service.corpus_body = Some(parsed.body.clone());
            service.corpus_parts = Some(parsed.attachments.clone());
            service.attachments_dir = Some(dir.clone());
        },
        cx,
    );
    let detail = inbox_details(&fixture.provider).into_iter().next().unwrap();
    let last = detail.messages.len() - 1;
    let newest = detail.messages[last].message.id.clone();
    read_thread(&fixture, &detail.summary.key, cx);
    let chip = fixture.reader.read_with(cx, |reader, _| {
        reader.thread().unwrap().messages[last]
            .attachments
            .iter()
            .position(|a| a.index == rfc822)
            .expect("the attached message has a chip")
    });
    for _ in 0..=chip {
        keys(cx, ".");
    }
    assert_eq!(
        fixture.reader.read_with(cx, |r, _| r.attachment_cursor()),
        Some((last, chip))
    );
    keys(cx, "enter");
    cx.run_until_parked();
    let state = fixture
        .reader
        .read_with(cx, |r, _| r.nested_message(&newest, &part_id).cloned());
    let Some(rumomail_app::ui::reader::nested::NestedState::Ready(message)) = state else {
        panic!("the attached message opened in place: {state:?}");
    };
    assert_eq!(message.subject.as_ref(), "Revised offer");
    assert!(message.from.contains("sales@vendor.example"));
    assert!(
        message
            .body
            .to_plain_text()
            .contains("Please find our revised offer below")
    );
    assert!(cx.debug_bounds("nested-message").is_some());
    assert!(fixture.opener.previewed.lock().unwrap().is_empty());
    // The message stays expanded: Enter acted on the chip.
    assert!(fixture.reader.read_with(cx, |r, _| r.expanded()[last]));

    keys(cx, "enter");
    cx.run_until_parked();
    assert!(
        fixture
            .reader
            .read_with(cx, |r, _| r.nested_message(&newest, &part_id).is_none())
    );
    assert!(cx.debug_bounds("nested-message").is_none());
}

// ---------------------------------------------------------------------------
// Full HTML ("Show emails as designed"): litehtml layout, drawn by GPUI
// ---------------------------------------------------------------------------

use rumomail_app::ui::reader::designed::images::{ImageState, RemoteFetch, install_remote};

const DESIGNED_HTML: &str = "<!doctype html><html><head><style>.b{color:#fff}</style>\
     <link rel=stylesheet href=https://tracker.example/style.css></head><body>\
     <h1>Spring sale</h1><p>Everything is <b>half price</b>.</p>\
     <img src=\"http://tracker.example/pixel.gif\" width=1 height=1>\
     <img src=\"https://cdn.example/banner.png\" alt=\"Banner\">\
     <p><a href=\"https://shop.example/sale\">Shop now</a></p>\
     <script>document.title = 'ran'</script></body></html>";

/// A 4x2 PNG.
const TINY_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 2, 8, 6, 0,
    0, 0, 127, 168, 125, 99, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 56, 33, 39, 247, 31, 25,
    51, 160, 11, 0, 0, 15, 53, 16, 25, 155, 168, 7, 244, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
    130,
];

/// Remote images served from memory; remembers every URL asked for.
#[derive(Default)]
struct FakeRemote {
    asked: Mutex<Vec<String>>,
    /// Asked for ahead of time (`fetch_background`: warming).
    early: Mutex<Vec<String>>,
}

impl RemoteFetch for FakeRemote {
    fn fetch(
        &self,
        url: &str,
    ) -> rumomail_core::async_channel::Receiver<rumomail_core::Result<Vec<u8>>> {
        self.asked.lock().unwrap().push(url.to_owned());
        let (reply, receiver) = rumomail_core::async_channel::bounded(1);
        reply.try_send(Ok(TINY_PNG.to_vec())).ok();
        receiver
    }

    fn fetch_background(
        &self,
        url: &str,
    ) -> rumomail_core::async_channel::Receiver<rumomail_core::Result<Vec<u8>>> {
        self.early.lock().unwrap().push(url.to_owned());
        self.fetch(url)
    }
}

impl FakeRemote {
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    fn early(&self) -> Vec<String> {
        self.early.lock().unwrap().clone()
    }
}

fn set_reading(
    cx: &mut VisualTestContext,
    change: impl FnOnce(&mut rumomail_core::config::ReadingConfig),
) {
    cx.update(|_, cx| {
        change(&mut cx.global_mut::<AppState>().config.reading);
        cx.refresh_windows();
    });
    cx.run_until_parked();
}

/// The thread whose last message is [`DESIGNED_HTML`], open in the reader,
/// with remote images served by a [`FakeRemote`].
fn open_designed(
    cx: &mut TestAppContext,
) -> (
    Fixture,
    Arc<FakeRemote>,
    ThreadKey,
    usize,
    &mut VisualTestContext,
) {
    open_designed_with(DESIGNED_HTML, cx)
}

fn open_designed_with<'a>(
    html: &str,
    cx: &'a mut TestAppContext,
) -> (
    Fixture,
    Arc<FakeRemote>,
    ThreadKey,
    usize,
    &'a mut VisualTestContext,
) {
    let html = Arc::new(html.to_owned());
    let (fixture, cx) = open_with(|service| service.html_body = Some(html.clone()), cx);
    let remote = Arc::new(FakeRemote::default());
    cx.update(|_, cx| install_remote(remote.clone(), cx));
    cx.simulate_resize(size(px(1200.), px(800.)));
    let key = inbox_details(&fixture.provider)
        .remove(3)
        .summary
        .key
        .clone();
    *fixture.service.html_thread.lock().unwrap() = Some(key.clone());
    read_thread(&fixture, &key, cx);
    let last = fixture
        .reader
        .read_with(cx, |reader, _| reader.thread().unwrap().messages.len() - 1);
    (fixture, remote, key, last, cx)
}

/// The text runs of a laid-out message, in drawing order.
fn designed_words(layout: &rumomail_html::Layout) -> Vec<String> {
    layout
        .items
        .iter()
        .filter_map(|item| match item {
            rumomail_html::Item::Text { text, .. } if !text.trim().is_empty() => {
                Some(text.trim().to_owned())
            }
            _ => None,
        })
        .collect()
}

/// Where a document point of message `index` is in the window.
fn designed_point(
    reader: &Entity<Reader>,
    index: usize,
    x: f32,
    y: f32,
    cx: &mut VisualTestContext,
) -> gpui::Point<gpui::Pixels> {
    let page = cx
        .debug_bounds("message-designed")
        .expect("the page is drawn");
    let scale = reader.read_with(cx, |reader, _| reader.designed_layout(index).unwrap().scale);
    gpui::point(page.origin.x + px(x * scale), page.origin.y + px(y * scale))
}

#[gpui::test]
fn the_toolbar_switch_flips_the_conversation_between_designed_and_readable(
    cx: &mut TestAppContext,
) {
    let (fixture, _remote, _key, last, cx) = open_designed(cx);
    let reader = fixture.reader.clone();
    // The fixture starts readable; the switch is there for its HTML mail.
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.conversation_designed()),
        Some(false)
    );
    assert!(cx.debug_bounds("reader-view-designed").is_some());

    let at = cx.debug_bounds("reader-view-designed").unwrap().center();
    // At rest over Readable, where the fixture starts.
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.view_switch_at()),
        1.
    );
    cx.simulate_click(at, gpui::Modifiers::none());
    cx.run_until_parked();
    reader.read_with(cx, |reader, _| {
        assert_eq!(reader.conversation_designed(), Some(true));
        assert!(reader.shows_designed(last));
    });
    // Remembered: every conversation opens designed from now on.
    assert!(cx.read(|cx| {
        rumomail_app::state::AppState::get(cx)
            .config
            .reading
            .full_html
    }));
    // The highlight slides across rather than jumping.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(32));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let mid = reader.read_with(cx, |reader, _| reader.view_switch_at());
    assert!(mid > 0. && mid < 1., "sliding, got {mid}");
    for _ in 0..40 {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(16));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.view_switch_at()),
        0.
    );

    let at = cx.debug_bounds("reader-view-readable").unwrap().center();
    cx.simulate_click(at, gpui::Modifiers::none());
    cx.run_until_parked();
    reader.read_with(cx, |reader, _| {
        assert_eq!(reader.conversation_designed(), Some(false));
        assert!(!reader.shows_designed(last));
    });
    assert!(!cx.read(|cx| {
        rumomail_app::state::AppState::get(cx)
            .config
            .reading
            .full_html
    }));
}

#[gpui::test]
fn full_html_is_laid_out_and_drawn_natively_and_each_message_can_switch(cx: &mut TestAppContext) {
    let (fixture, remote, _key, last, cx) = open_designed(cx);
    let reader = fixture.reader.clone();

    // The fixture starts readable: nothing laid out or fetched, but the
    // switch is offered on the HTML message.
    reader.read_with(cx, |reader, _| {
        assert!(!reader.shows_designed(last));
        assert!(reader.can_show_designed(last));
        assert!(reader.designed_layout(last).is_none());
    });
    assert!(remote.asked().is_empty());

    // "Show as designed" on this message only.
    reader.update(cx, |reader, cx| reader.toggle_designed(last, cx));
    cx.run_until_parked();
    let layout = reader.read_with(cx, |reader, _| {
        assert!(reader.shows_designed(last));
        reader.designed_layout(last).expect("laid out")
    });
    let words = designed_words(&layout).join(" ");
    assert!(words.contains("Spring"), "{words}");
    assert!(words.contains("half"), "{words}");
    assert!(words.contains("Shop"), "{words}");
    assert!(
        !words.contains("document.title"),
        "scripts are removed: {words}"
    );
    // The row is as tall as the laid-out page.
    let page = cx
        .debug_bounds("message-designed")
        .expect("the page is drawn");
    assert!(
        (f32::from(page.size.height) - layout.height).abs() <= 1.,
        "{page:?} vs {}",
        layout.height
    );
    assert!(layout.height > 100.);

    // Remote images load by default: over HTTPS (`http` upgraded), never
    // the style sheet.
    let mut asked = remote.asked();
    asked.sort();
    assert_eq!(
        asked,
        [
            "https://cdn.example/banner.png",
            "https://tracker.example/pixel.gif"
        ]
    );
    let images = reader.read_with(cx, |reader, _| reader.designed_images(last));
    assert!(
        matches!(
            images.get("https://cdn.example/banner.png"),
            Some(ImageState::Ready(_))
        ),
        "{images:?}"
    );
    // The banner arrived and the page was laid out again with its size.
    let layout = reader.read_with(cx, |reader, _| reader.designed_layout(last).unwrap());
    let banner = layout
        .items
        .iter()
        .find_map(|item| match item {
            rumomail_html::Item::Image { src, rect, .. } if src.contains("banner") => Some(*rect),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the banner is drawn: {:#?}", layout.items));
    assert_eq!((banner.width, banner.height), (4., 2.));

    // A click on the link opens it through the reader's link path; a
    // click on plain text opens nothing.
    let link = layout
        .links
        .iter()
        .find(|link| link.href == "https://shop.example/sale")
        .expect("the link is found");
    let rect = link.rects[0];
    let text_rect = layout
        .items
        .iter()
        .find_map(|item| match item {
            rumomail_html::Item::Text { text, rect, .. } if text.contains("Everything") => {
                Some(*rect)
            }
            _ => None,
        })
        .unwrap();
    let plain = designed_point(&reader, last, text_rect.x + 2., text_rect.y + 2., cx);
    cx.simulate_click(plain, gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(cx.opened_url(), None);
    let on_link = designed_point(
        &reader,
        last,
        rect.x + rect.width / 2.,
        rect.y + rect.height / 2.,
        cx,
    );
    cx.simulate_mouse_move(on_link, None, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.simulate_click(on_link, gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://shop.example/sale")
    );

    // Back to the readable view: the document is dropped.
    reader.update(cx, |reader, cx| reader.toggle_designed(last, cx));
    cx.run_until_parked();
    reader.read_with(cx, |reader, _| {
        assert!(!reader.shows_designed(last));
        assert!(reader.designed_layout(last).is_none());
    });
    assert!(cx.debug_bounds("message-designed").is_none());
}

#[gpui::test]
fn the_setting_shows_html_mail_as_designed_and_remote_images_can_be_blocked(
    cx: &mut TestAppContext,
) {
    let (fixture, remote, key, last, cx) = open_designed(cx);
    let reader = fixture.reader.clone();

    set_reading(cx, |reading| reading.full_html = true);
    reader.read_with(cx, |reader, _| {
        assert!(reader.shows_designed(last));
        assert!(reader.designed_layout(last).is_some());
    });
    assert_eq!(remote.asked().len(), 2);
    // Messages without an HTML part stay readable.
    for index in 0..last {
        reader.read_with(cx, |reader, _| {
            assert!(!reader.shows_designed(index));
            assert!(!reader.can_show_designed(index));
        });
    }

    // "Load remote images" off: laid out again, nothing remote fetched,
    // the images say they were blocked.
    set_reading(cx, |reading| reading.load_remote_images = false);
    let images = reader.read_with(cx, |reader, _| {
        assert!(reader.designed_layout(last).is_some());
        reader.designed_images(last)
    });
    assert_eq!(remote.asked().len(), 2, "nothing more was fetched");
    assert_eq!(images.len(), 2, "{images:?}");
    assert!(
        images
            .values()
            .all(|state| matches!(state, ImageState::Blocked)),
        "{images:?}"
    );

    // The message's own "Readable view" wins over the setting.
    reader.update(cx, |reader, cx| reader.toggle_designed(last, cx));
    cx.run_until_parked();
    reader.read_with(cx, |reader, _| {
        assert!(!reader.shows_designed(last));
        assert!(reader.designed_layout(last).is_none());
    });
    reader.update(cx, |reader, cx| reader.toggle_designed(last, cx));
    cx.run_until_parked();
    reader.read_with(cx, |reader, _| {
        assert!(reader.designed_layout(last).is_some())
    });

    // Collapsing the message drops its document; expanding lays it out.
    keys(cx, ":");
    reader.read_with(cx, |reader, _| {
        assert!(!reader.expanded()[last]);
        assert!(reader.designed_layout(last).is_none());
    });
    keys(cx, ";");
    reader.read_with(cx, |reader, _| {
        assert!(reader.designed_layout(last).is_some())
    });

    // Another conversation: the per-message choice does not follow.
    let other = inbox_details(&fixture.provider)
        .remove(5)
        .summary
        .key
        .clone();
    assert_ne!(other, key);
    read_thread(&fixture, &other, cx);

    // Setting off again: readable everywhere.
    read_thread(&fixture, &key, cx);
    reader.read_with(cx, |reader, _| {
        assert!(reader.designed_layout(last).is_some())
    });
    set_reading(cx, |reading| reading.full_html = false);
    reader.read_with(cx, |reader, _| {
        assert!(!reader.shows_designed(last));
        assert!(reader.designed_layout(last).is_none());
    });
}

// ---------------------------------------------------------------------------
// Dark mode: mail shown as designed is darkened
// ---------------------------------------------------------------------------

/// The colours of the text runs of a laid-out message, in drawing order.
fn designed_text_colors(layout: &rumomail_html::Layout) -> Vec<rumomail_html::Rgba> {
    layout
        .items
        .iter()
        .filter_map(|item| match item {
            rumomail_html::Item::Text { text, color, .. } if !text.trim().is_empty() => {
                Some(*color)
            }
            _ => None,
        })
        .collect()
}

fn redraw(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

#[gpui::test]
fn dark_mode_darkens_designed_mail_unless_the_setting_is_off(cx: &mut TestAppContext) {
    let (fixture, _remote, _key, last, cx) = open_designed(cx);
    let reader = fixture.reader.clone();
    set_reading(cx, |reading| reading.full_html = true);
    redraw(cx);
    // On by default in dark mode: the page is drawn on the card's colour
    // with its black text made light; the layout itself is untouched.
    let surface = cx.update(|_, cx| {
        rumomail_app::ui::reader::designed::dark_palette(rumomail_app::theme::Theme::get(cx))
            .surface
    });
    let (painted, page, original) = reader.read_with(cx, |reader, _| {
        assert!(reader.designed_darkened(last));
        assert_eq!(reader.conversation_darkened(), Some(true));
        let (painted, page) = reader.designed_painted(last).expect("drawn");
        (painted, page, reader.designed_layout(last).unwrap())
    });
    assert_eq!(page, surface);
    assert!(!Arc::ptr_eq(&painted, &original));
    let dark_text = designed_text_colors(&painted);
    assert!(!dark_text.is_empty());
    for (before, after) in designed_text_colors(&original).iter().zip(&dark_text) {
        assert!(rumomail_html::dark::luminance(*before) < 0.1, "{before:?}");
        assert!(
            rumomail_html::dark::contrast(*after, surface) >= 4.5,
            "{after:?} on {surface:?}"
        );
    }
    assert!(cx.debug_bounds("reader-dark-toggle-icon").is_some());

    // The setting off: the original, and no toggle.
    set_reading(cx, |reading| reading.darken_emails = false);
    redraw(cx);
    reader.read_with(cx, |reader, _| {
        assert!(!reader.designed_darkened(last));
        assert_eq!(reader.conversation_darkened(), None);
        let (painted, page) = reader.designed_painted(last).unwrap();
        assert!(Arc::ptr_eq(
            &painted,
            &reader.designed_layout(last).unwrap()
        ));
        assert_eq!(page, rumomail_html::dark::CANVAS);
    });
    assert!(cx.debug_bounds("reader-dark-toggle-icon").is_none());
}

#[gpui::test]
fn a_senders_original_colours_are_remembered(cx: &mut TestAppContext) {
    let (fixture, _remote, key, last, cx) = open_designed(cx);
    // A store for `ui-state.json`, kept in memory.
    cx.update(|_, cx| rumomail_app::persist::install(None, Default::default(), cx));
    let reader = fixture.reader.clone();
    set_reading(cx, |reading| reading.full_html = true);
    redraw(cx);
    let sender = reader.read_with(cx, |reader, _| {
        reader.thread().unwrap().detail.messages[last]
            .message
            .from
            .email
            .to_lowercase()
    });
    assert!(reader.read_with(cx, |reader, _| reader.designed_darkened(last)));

    // The moon button: this sender's mail in its original colours.
    let at = cx
        .debug_bounds("reader-dark-toggle-icon")
        .expect("the dark-mode button")
        .center();
    cx.simulate_click(at, gpui::Modifiers::none());
    redraw(cx);
    reader.read_with(cx, |reader, _| {
        assert!(reader.sender_shows_original(last));
        assert!(!reader.designed_darkened(last));
        assert_eq!(reader.conversation_darkened(), Some(false));
        let (painted, page) = reader.designed_painted(last).unwrap();
        assert!(Arc::ptr_eq(
            &painted,
            &reader.designed_layout(last).unwrap()
        ));
        assert_eq!(page, rumomail_html::dark::CANVAS);
    });
    assert!(
        cx.update(|_, cx| rumomail_app::persist::get(cx).original_colors)
            .contains(&sender)
    );
    assert!(
        toasts(&fixture.shell, cx)
            .iter()
            .any(|toast| toast.contains("original colours")),
        "{:?}",
        toasts(&fixture.shell, cx)
    );

    // Remembered across conversations.
    let other = inbox_details(&fixture.provider)
        .remove(5)
        .summary
        .key
        .clone();
    read_thread(&fixture, &other, cx);
    read_thread(&fixture, &key, cx);
    redraw(cx);
    reader.read_with(cx, |reader, _| {
        assert!(reader.shows_designed(last));
        assert!(reader.sender_shows_original(last));
        assert!(!reader.designed_darkened(last));
    });

    // `shift-d` darkens it again.
    keys(cx, "shift-d");
    redraw(cx);
    reader.read_with(cx, |reader, _| {
        assert!(!reader.sender_shows_original(last));
        assert!(reader.designed_darkened(last));
    });
    assert!(
        !cx.update(|_, cx| rumomail_app::persist::get(cx).original_colors)
            .contains(&sender)
    );
}

#[gpui::test]
fn light_mode_shows_designed_mail_as_it_is(cx: &mut TestAppContext) {
    let (fixture, _remote, _key, last, cx) = open_designed(cx);
    let reader = fixture.reader.clone();
    set_reading(cx, |reading| reading.full_html = true);
    cx.update(|_, cx| {
        rumomail_app::theme::Theme::set_mode(rumomail_app::theme::ThemeMode::Light, cx)
    });
    redraw(cx);
    reader.read_with(cx, |reader, _| {
        assert!(reader.shows_designed(last));
        assert!(!reader.designed_darkened(last));
        assert_eq!(reader.conversation_darkened(), None);
        let (painted, page) = reader.designed_painted(last).unwrap();
        assert!(Arc::ptr_eq(
            &painted,
            &reader.designed_layout(last).unwrap()
        ));
        assert_eq!(page, rumomail_html::dark::CANVAS);
    });
    assert!(cx.debug_bounds("reader-dark-toggle-icon").is_none());
    // `shift-d` does nothing in light mode.
    keys(cx, "shift-d");
    assert!(!reader.read_with(cx, |reader, _| reader.sender_shows_original(last)));
}

#[gpui::test]
fn printing_a_darkened_message_uses_its_original_colours(cx: &mut TestAppContext) {
    let (fixture, _remote, key, last, cx) = open_designed(cx);
    let reader = fixture.reader.clone();
    let printer = Arc::new(RecordingPrinter::default());
    cx.update(|_, cx| set_printer(cx, printer.clone()));
    set_reading(cx, |reading| reading.full_html = true);
    redraw(cx);
    assert!(reader.read_with(cx, |reader, _| reader.designed_darkened(last)));
    keys(cx, "cmd-shift-p");
    // The same conversation printed from light mode, with nothing darkened.
    cx.update(|_, cx| {
        rumomail_app::theme::Theme::set_mode(rumomail_app::theme::ThemeMode::Light, cx)
    });
    redraw(cx);
    assert!(!reader.read_with(cx, |reader, _| reader.designed_darkened(last)));
    keys(cx, "cmd-shift-p");
    let printed = printer.printed.lock().unwrap().clone();
    assert_eq!(printed.len(), 2);
    // The print-out is built from the message itself, never from the
    // darkened page: dark mode changes nothing in it.
    assert_eq!(printed[0], printed[1]);
    let detail = fixture.service.load_thread(&key).unwrap();
    let body = detail.messages[last].body.as_ref().unwrap();
    assert_eq!(
        printed[0].messages[last].body,
        fixture.service.render_body(body)
    );
}

#[gpui::test]
fn text_dragged_over_in_the_page_is_selected_and_copied(cx: &mut TestAppContext) {
    let (fixture, _remote, _key, last, cx) = open_designed(cx);
    let reader = fixture.reader.clone();
    set_reading(cx, |reading| reading.full_html = true);
    cx.update(|window, _| window.activate_window());
    let layout = reader.read_with(cx, |reader, _| reader.designed_layout(last).unwrap());
    let rect_of = |word: &str| {
        layout
            .items
            .iter()
            .find_map(|item| match item {
                rumomail_html::Item::Text { text, rect, .. } if text.contains(word) => Some(*rect),
                _ => None,
            })
            .unwrap()
    };
    let (from, to) = (rect_of("Spring"), rect_of("price"));
    let start = designed_point(&reader, last, from.x + 0.5, from.y + from.height / 2., cx);
    let end = designed_point(&reader, last, to.right() - 0.5, to.y + to.height / 2., cx);
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(
        end,
        Some(gpui::MouseButton::Left),
        gpui::Modifiers::default(),
    );
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.run_until_parked();
    let selected = reader
        .read_with(cx, |reader, _| reader.designed_selection(last))
        .expect("text is selected");
    assert!(selected.starts_with("Spring sale"), "{selected:?}");
    assert!(selected.contains("half price"), "{selected:?}");
    assert!(selected.contains('\n'), "lines stay apart: {selected:?}");
    assert_eq!(cx.opened_url(), None, "a drag is not a click");

    // The copy shortcut copies the selection, not the whole message.
    keys(cx, if cfg!(windows) { "ctrl-c" } else { "cmd-c" });
    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap();
    assert_eq!(copied, selected);

    // A click elsewhere clears it.
    cx.simulate_click(start, gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.designed_selection(last)),
        None
    );
}

/// A link printed in full wraps in the page, and copies as one word.
#[gpui::test]
fn a_long_link_wraps_in_the_page_and_copies_whole(cx: &mut TestAppContext) {
    let url = format!("https://app.example/verify/{}", "Qa1vw%2Bq6RCzI".repeat(40));
    let html = format!(
        "<table width=\"100%\"><tr><td align=\"center\"><table><tr><td>\
         <p>Paste this link:<br><a href=\"{url}\">{url}</a></p>\
         </td></tr></table></td></tr></table>"
    );
    let (fixture, _remote, _key, last, cx) = open_designed_with(&html, cx);
    let reader = fixture.reader.clone();
    set_reading(cx, |reading| reading.full_html = true);
    let layout = reader.read_with(cx, |reader, _| reader.designed_layout(last).unwrap());
    assert_eq!(layout.scale, 1.);
    let pieces: Vec<_> = layout
        .items
        .iter()
        .filter_map(|item| match item {
            rumomail_html::Item::Text {
                rect,
                link: Some(_),
                ..
            } => Some(*rect),
            _ => None,
        })
        .collect();
    assert!(pieces.iter().all(|rect| rect.right() <= layout.width + 0.5));
    let (from, to) = (pieces[0], *pieces.last().unwrap());
    assert!(to.y > from.y, "it wraps");
    let start = designed_point(&reader, last, from.x + 0.5, from.y + from.height / 2., cx);
    let end = designed_point(&reader, last, to.right() - 0.5, to.y + to.height / 2., cx);
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(
        end,
        Some(gpui::MouseButton::Left),
        gpui::Modifiers::default(),
    );
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.designed_selection(last)),
        Some(url)
    );
}

#[gpui::test]
fn keys_keep_working_after_a_click_in_the_page(cx: &mut TestAppContext) {
    let long = format!(
        "<html><body>{}</body></html>",
        "<p>A paragraph of the long newsletter, with <a href=\"https://x.example/\">a link</a>.</p>"
            .repeat(200)
    );
    let (fixture, _remote, _key, last, cx) = open_designed_with(&long, cx);
    let reader = fixture.reader.clone();
    set_reading(cx, |reading| reading.full_html = true);
    cx.update(|window, _| window.activate_window());
    let reader_focus = reader.read_with(cx, gpui::Focusable::focus_handle);
    assert!(cx.update(|window, _| reader_focus.is_focused(window)));

    // A click in the page leaves the keyboard with the reader.
    let inside = designed_point(&reader, last, 20., 20., cx);
    cx.simulate_click(inside, gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(cx.update(|window, _| reader_focus.is_focused(window)));
    let before = reader.read_with(cx, |reader, _| reader.scroll_top());
    keys(cx, "down down down");
    let after = reader.read_with(cx, |reader, _| reader.scroll_top());
    assert!(after > before, "down scrolled: {before} -> {after}");
    keys(cx, "up");
    assert!(reader.read_with(cx, |reader, _| reader.scroll_top()) < after);
}

/// HTML mail opens as designed by default, laid out with the thread: it is
/// on screen laid out at once (no placeholder, no readable view first) and
/// at the width it is drawn at (no second layout).
#[gpui::test]
fn html_mail_opens_as_designed_by_default_already_laid_out(cx: &mut TestAppContext) {
    let html = Arc::new(DESIGNED_HTML.to_owned());
    let (fixture, cx) = open_with(|service| service.html_body = Some(html.clone()), cx);
    cx.update(|_, cx| install_remote(Arc::new(FakeRemote::default()), cx));
    cx.simulate_resize(size(px(1200.), px(800.)));
    set_reading(cx, |reading| {
        *reading = rumomail_core::config::ReadingConfig::default()
    });
    assert!(cx.update(|_, cx| AppState::get(cx).config.reading.full_html));
    let details = inbox_details(&fixture.provider);
    // Something read first: the pane has its width.
    read_thread(&fixture, &details[5].summary.key, cx);
    let key = details[3].summary.key.clone();
    *fixture.service.html_thread.lock().unwrap() = Some(key.clone());
    read_thread(&fixture, &key, cx);
    let reader = fixture.reader.clone();
    let (prelaid, shown, last) = reader.read_with(cx, |reader, _| {
        let thread = reader.thread().unwrap();
        let last = thread.messages.len() - 1;
        assert!(reader.shows_designed(last));
        (
            thread.prelaid[last]
                .clone()
                .expect("laid out with the thread"),
            reader.designed_layout(last).unwrap(),
            last,
        )
    });
    // The banner arrived after: that is the only new layout.
    let page = cx.debug_bounds("message-designed").expect("drawn");
    assert!(
        (f32::from(page.size.width) - prelaid.layout().width).abs() <= 0.5,
        "laid out at {} for a page {} wide",
        prelaid.layout().width,
        page.size.width
    );
    assert_eq!(shown.width, prelaid.layout().width);
    // Its open time is the time laying it out with the thread took (a
    // refresh of the thread lays it out again; the page keeps its first).
    let open = reader.read_with(cx, |reader, _| reader.designed_open_time(last));
    assert!(open.is_some_and(|open| open < Duration::from_secs(5)));
    // "Readable view" is one click away.
    reader.update(cx, |reader, cx| reader.toggle_designed(last, cx));
    cx.run_until_parked();
    reader.read_with(cx, |reader, _| assert!(!reader.shows_designed(last)));
}

/// A phone number in mail shown as designed is a link, opened by the
/// system's handler (as a web link is) on a click.
#[gpui::test]
fn a_phone_number_link_opens_through_the_system(cx: &mut TestAppContext) {
    let html = Arc::new(
        "<p>Questions? Call <a href=\"tel:+14155550142\">+1 415-555-0142</a>.</p>".to_owned(),
    );
    let (fixture, cx) = open_with(|service| service.html_body = Some(html.clone()), cx);
    cx.update(|_, cx| install_remote(Arc::new(FakeRemote::default()), cx));
    cx.simulate_resize(size(px(1200.), px(800.)));
    set_reading(cx, |reading| reading.full_html = true);
    let key = inbox_details(&fixture.provider)[3].summary.key.clone();
    *fixture.service.html_thread.lock().unwrap() = Some(key.clone());
    read_thread(&fixture, &key, cx);
    let reader = fixture.reader.clone();
    let (last, layout) = reader.read_with(cx, |reader, _| {
        let last = reader.thread().unwrap().messages.len() - 1;
        (last, reader.designed_layout(last).expect("laid out"))
    });
    let link = layout
        .links
        .iter()
        .find(|link| link.href == "tel:+14155550142")
        .expect("the phone link");
    let rect = link.rects[0];
    let on_link = designed_point(
        &reader,
        last,
        rect.x + rect.width / 2.,
        rect.y + rect.height / 2.,
        cx,
    );
    cx.simulate_click(on_link, gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(cx.opened_url().as_deref(), Some("tel:+14155550142"));
}

/// Fixture 10's navigation bar: four links spread over the 600 px
/// column, not bunched together on its left (litehtml gives a row of
/// one-word cells' spare width to the last cell; `rumomail_html::cells`).
#[gpui::test]
fn a_navigation_bar_of_one_word_links_is_spread_out(cx: &mut TestAppContext) {
    let (parsed, _) = corpus("10-marketing-heavy-tables-html.eml");
    let (fixture, cx) = open_with(
        |service| service.corpus_body = Some(parsed.body.clone()),
        cx,
    );
    cx.update(|_, cx| install_remote(Arc::new(FakeRemote::default()), cx));
    cx.simulate_resize(size(px(1400.), px(900.)));
    set_reading(cx, |reading| reading.full_html = true);
    let key = inbox_details(&fixture.provider)[3].summary.key.clone();
    read_thread(&fixture, &key, cx);
    let layout = fixture.reader.read_with(cx, |reader, _| {
        let last = reader.thread().unwrap().messages.len() - 1;
        reader.designed_layout(last).expect("laid out")
    });
    let mut nav: Vec<(f32, f32)> = ["/men", "/women", "/kids", "/gear"]
        .iter()
        .map(|end| {
            let link = layout
                .links
                .iter()
                .find(|link| link.href.ends_with(end))
                .unwrap_or_else(|| panic!("the {end} link"));
            (link.rects[0].x, link.rects[0].right())
        })
        .collect();
    nav.sort_by(|a, b| a.0.total_cmp(&b.0));
    for pair in nav.windows(2) {
        assert!(
            pair[1].0 - pair[0].1 > 40.,
            "the links touch or bunch up: {nav:?}"
        );
    }
    // Over most of the 600 px column.
    assert!(nav[3].1 - nav[0].0 > 350., "{nav:?}");
}

/// Every message of the mail corpus with an HTML part lays out and draws
/// as designed (no panic, a page with text), `cid:` images from its own
/// parts included.
#[gpui::test]
fn every_corpus_mail_with_html_is_laid_out_and_drawn_as_designed(cx: &mut TestAppContext) {
    let mut names: Vec<String> = std::fs::read_dir(corpus_path(""))
        .unwrap()
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            name.ends_with(".eml").then_some(name)
        })
        .collect();
    names.sort();
    let mut laid_out = 0;
    for name in names {
        let (parsed, _) = corpus(&name);
        if parsed
            .body
            .html
            .as_deref()
            .is_none_or(|html| html.trim().is_empty())
        {
            continue;
        }
        let dir = temp_dir("designed-corpus");
        let mut cx = TestAppContext::build(cx.dispatcher.clone(), None);
        let (fixture, vcx) = open_with(
            |service| {
                service.corpus_body = Some(parsed.body.clone());
                service.corpus_parts = Some(parsed.attachments.clone());
                service.attachments_dir = Some(dir.clone());
            },
            &mut cx,
        );
        vcx.update(|_, cx| install_remote(Arc::new(FakeRemote::default()), cx));
        vcx.simulate_resize(size(px(1200.), px(900.)));
        set_reading(vcx, |reading| {
            reading.full_html = true;
            reading.prefer_plain_text = false;
        });
        let key = inbox_details(&fixture.provider)[3].summary.key.clone();
        read_thread(&fixture, &key, vcx);
        let last = fixture
            .reader
            .read_with(vcx, |reader, _| reader.thread().unwrap().messages.len() - 1);
        let (layout, images) = fixture.reader.read_with(vcx, |reader, _| {
            assert!(reader.shows_designed(last), "{name}");
            (reader.designed_layout(last), reader.designed_images(last))
        });
        let layout = layout.unwrap_or_else(|| panic!("{name}: not laid out"));
        assert!(layout.height > 20., "{name}: {}", layout.height);
        let pictures = layout
            .items
            .iter()
            .any(|item| matches!(item, rumomail_html::Item::Image { .. }));
        assert!(
            !designed_words(&layout).is_empty() || pictures,
            "{name}: nothing drawn"
        );
        assert!(
            vcx.debug_bounds("message-designed").is_some(),
            "{name}: not drawn"
        );
        if name.starts_with("17") {
            let cids: Vec<_> = images
                .iter()
                .filter(|(src, _)| src.starts_with("cid:"))
                .collect();
            assert!(!cids.is_empty(), "{name}: {images:?}");
            assert!(
                cids.iter()
                    .all(|(_, state)| matches!(state, ImageState::Ready(_))),
                "{name}: {images:?}"
            );
        }
        // Scroll through it: every part of the page is drawn once.
        keys(vcx, "shift-g");
        keys(vcx, "g g");
        laid_out += 1;
        vcx.update(|window, _| window.remove_window());
        cx.run_until_parked();
    }
    assert!(laid_out >= 15, "{laid_out} corpus mails with HTML");
}

/// Open time of a ~1 MB HTML mail shown as designed, text measured by
/// CoreText (the large-HTML perf fixture). Prints its numbers:
///
/// ```text
/// cargo test -p rumomail-app --release --test reader designed_open_time -- --nocapture --ignored
/// ```
#[test]
#[ignore = "a measurement; run by hand"]
fn designed_open_time_of_a_large_html_mail() {
    with_real_text_system("designed_open_time_of_a_large_html_mail", |cx| {
        let html = Arc::new(big_html(1024 * 1024));
        let (fixture, cx) = open_with(|service| service.html_body = Some(html.clone()), cx);
        cx.update(|_, cx| install_remote(Arc::new(FakeRemote::default()), cx));
        cx.simulate_resize(size(px(1440.), px(900.)));
        set_reading(cx, |reading| reading.full_html = true);
        let details = inbox_details(&fixture.provider);
        read_thread(&fixture, &details[5].summary.key, cx);
        let key = details[3].summary.key.clone();
        *fixture.service.html_thread.lock().unwrap() = Some(key.clone());
        let perf = fixture.shell.update(cx, |shell, cx| {
            shell.set_perf_overlay_visible(true, cx);
            shell.perf().clone()
        });
        perf.keep_everything();
        let started = Instant::now();
        read_thread(&fixture, &key, cx);
        let wall = started.elapsed();
        let report = perf.report();
        let reader = fixture.reader.clone();
        let last = reader.read_with(cx, |r, _| r.thread().unwrap().messages.len() - 1);
        let (open, layout) = reader.read_with(cx, |r, _| {
            (r.designed_open_time(last), r.designed_layout(last).unwrap())
        });
        eprintln!(
            "designed 1 MB: {} B html, first layout {:.0} ms after asked, open (wall) {:.0} ms, \
             {} items, {} links, height {:.0}, frames {report}",
            html.len(),
            ms(open.unwrap()),
            ms(wall),
            layout.items.len(),
            layout.links.len(),
            layout.height,
        );
        perf.keep_everything();
        for _ in 0..30 {
            keys(cx, "space");
        }
        eprintln!("designed 1 MB paging: {}", perf.report());
    });
}

/// Open time of typical corpus mail (a newsletter, a receipt, a marketing
/// mail of nested tables) as designed and readable, text measured by
/// CoreText. Prints its numbers:
///
/// ```text
/// cargo test -p rumomail-app --release --test reader corpus_open_time -- --nocapture --ignored
/// ```
#[test]
#[ignore = "a measurement; run by hand"]
fn corpus_open_time_designed_and_readable() {
    fn run(cx: &mut TestAppContext, name: &'static str) {
        let (parsed, _) = corpus(name);
        let (fixture, cx) = open_with(
            |service| service.corpus_body = Some(parsed.body.clone()),
            cx,
        );
        cx.update(|_, cx| install_remote(Arc::new(FakeRemote::default()), cx));
        cx.simulate_resize(size(px(1440.), px(900.)));
        let details = inbox_details(&fixture.provider);
        let reader = fixture.reader.clone();
        let mut readable = Vec::new();
        let mut designed = Vec::new();
        let mut layout = Vec::new();
        // Alternate between conversations (each opened fresh), after one
        // to warm the fonts.
        read_thread(&fixture, &details[0].summary.key, cx);
        for round in 0..6 {
            for full_html in [false, true] {
                set_reading(cx, |reading| reading.full_html = full_html);
                let key = details[1 + round * 2 + usize::from(full_html)]
                    .summary
                    .key
                    .clone();
                let started = Instant::now();
                read_thread(&fixture, &key, cx);
                let wall = started.elapsed();
                if full_html {
                    designed.push(wall);
                    let last = reader.read_with(cx, |r, _| r.thread().unwrap().messages.len() - 1);
                    if let Some(open) = reader.read_with(cx, |r, _| r.designed_open_time(last)) {
                        layout.push(open);
                    }
                } else {
                    readable.push(wall);
                }
            }
        }
        let median = |times: &mut Vec<Duration>| {
            times.sort();
            times.get(times.len() / 2).map_or(f64::NAN, |t| ms(*t))
        };
        eprintln!(
            "{name}: open readable {:.1} ms, designed {:.1} ms (of which prepare + layout {:.1} ms), median of {}",
            median(&mut readable),
            median(&mut designed),
            median(&mut layout),
            readable.len()
        );
    }
    with_real_text_system("corpus_open_time_newsletter", |cx| {
        run(cx, "01-newsletter-substack.eml")
    });
    with_real_text_system("corpus_open_time_receipt", |cx| {
        run(cx, "02b-receipt-html-only.eml")
    });
    with_real_text_system("corpus_open_time_marketing", |cx| {
        run(cx, "10-marketing-heavy-tables-html.eml")
    });
}

// ---------------------------------------------------------------------------
// Mail too slow to lay out as designed (the 0.2.4 hang): budgets, the note,
// "Show designed anyway"
// ---------------------------------------------------------------------------

/// Tables nested 16 deep with a float and inline words in every cell: hours
/// of litehtml layout without a deadline (the shape of the 0.2.4 hang).
fn pathological_html() -> String {
    let mut html = String::from("<html><body><p>Too slow to lay out</p>");
    for _ in 0..16 {
        html.push_str("<table><tr><td><div style=\"float:left\">a</div>word <span>w</span> ");
    }
    html.push_str("innermost");
    for _ in 0..16 {
        html.push_str("</td></tr></table>");
    }
    html.push_str("</body></html>");
    html
}

/// 30 unclosed tables in a row: nested 30 deep to the preflight's byte
/// scan (past `MAX_TABLE_DEPTH`), siblings to the parser (a `<table>` after
/// a row closes the table before it), so quick to lay out when asked to
/// anyway.
fn too_deep_html() -> String {
    format!(
        "<p>Deep but quick</p>{}",
        "<table><tr><td>cell</td></tr>".repeat(30)
    )
}

fn small_html(words: &str) -> String {
    format!("<html><body><p>{words} <b>designed</b>.</p></body></html>")
}

/// A conversation of one unread message per body, each with its own HTML,
/// shown as designed; the pane has its width. Not opened yet.
fn designed_bodies(
    bodies: Vec<String>,
    saved: Option<rumomail_app::persist::UiState>,
    cx: &mut TestAppContext,
) -> (Fixture, ThreadKey, &mut VisualTestContext) {
    // A mail that holds the layout engine to its deadline: alone.
    let alone = bodies.iter().any(|html| *html == pathological_html());
    let bodies = bodies.into_iter().map(Arc::new).collect();
    let saved = Some(saved.unwrap_or_default());
    let (fixture, cx) = open_with_saved(
        |service| service.html_bodies = Some(bodies),
        saved,
        alone,
        cx,
    );
    cx.update(|_, cx| install_remote(Arc::new(FakeRemote::default()), cx));
    cx.simulate_resize(size(px(1200.), px(800.)));
    set_reading(cx, |reading| reading.full_html = true);
    let details = inbox_details(&fixture.provider);
    // Something read first: the pane has its width.
    read_thread(&fixture, &details[5].summary.key, cx);
    let key = details[3].summary.key.clone();
    *fixture.service.html_thread.lock().unwrap() = Some(key.clone());
    (fixture, key, cx)
}

#[gpui::test]
fn a_message_too_slow_to_lay_out_opens_readable_with_a_note_and_others_stay_designed(
    cx: &mut TestAppContext,
) {
    let (fixture, key, cx) = designed_bodies(
        vec![
            small_html("First"),
            pathological_html(),
            small_html("Third"),
        ],
        None,
        cx,
    );
    // Tall enough for all three on screen (the readable one is long).
    cx.simulate_resize(size(px(1200.), px(2400.)));
    let reader = fixture.reader.clone();
    let started = Instant::now();
    read_thread(&fixture, &key, cx);
    redraw(cx);
    let opened = started.elapsed();
    reader.read_with(cx, |reader, _| {
        let thread = reader.thread().unwrap();
        assert_eq!(thread.messages.len(), 3);
        // The thread opened without waiting for it: laying out with the
        // thread gave up on it within its budget, and the first message was
        // ready with the thread (not behind the slow one's two seconds).
        assert!(thread.prelaid.get(1).cloned().flatten().is_none());
        let first = reader.designed_open_time(0).expect("laid out");
        assert!(first < Duration::from_secs(1), "{first:?}");
        // Its layout on demand ran out of time: readable, remembered.
        assert!(!reader.shows_designed(1));
        assert!(reader.designed_too_slow(1));
        assert!(reader.designed_layout(1).is_none());
        // The others are designed.
        for index in [0, 2] {
            assert!(reader.shows_designed(index), "message {index}");
            assert!(!reader.designed_too_slow(index));
            assert!(reader.designed_layout(index).is_some(), "message {index}");
        }
    });
    // Budgets: about 0.3 s with the thread, 2 s on demand (generous margin
    // for a loaded machine; without them this never ends).
    assert!(opened < Duration::from_secs(8), "opening took {opened:?}");
    assert!(
        cx.debug_bounds("message-slow-layout-1").is_some(),
        "the note"
    );
    assert!(cx.debug_bounds("message-show-designed-anyway-1").is_some());
    assert!(cx.debug_bounds("message-slow-layout-0").is_none());
    assert!(cx.debug_bounds("message-slow-layout-2").is_none());
    let saved = cx.update(|_, cx| rumomail_app::persist::get(cx).slow_layouts);
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert!(saved[0].ends_with("-1"), "{saved:?}");

    // Remembered for the session: another conversation and back, and it is
    // not tried again (no budget spent, nothing laid out).
    read_thread(
        &fixture,
        &inbox_details(&fixture.provider)[5].summary.key,
        cx,
    );
    let started = Instant::now();
    read_thread(&fixture, &key, cx);
    redraw(cx);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    reader.read_with(cx, |reader, _| {
        let thread = reader.thread().unwrap();
        assert!(thread.prelaid.get(1).cloned().flatten().is_none());
        assert!(!reader.shows_designed(1));
        assert!(reader.designed_layout(1).is_none());
        assert!(reader.shows_designed(0) && reader.shows_designed(2));
    });
    assert!(cx.debug_bounds("message-slow-layout-1").is_some());
}

#[gpui::test]
fn a_message_saved_as_too_slow_opens_readable_and_can_be_shown_designed_anyway(
    cx: &mut TestAppContext,
) {
    // The message as the service will serve it (the first copy of the
    // conversation's last message).
    let provider = DemoProvider::with_size(60);
    let details = inbox_details(&provider);
    let key = details[3].summary.key.clone();
    let template = provider
        .load_thread(&key)
        .unwrap()
        .messages
        .last()
        .unwrap()
        .message
        .clone();
    let slow_key = format!("{}/{}-0", template.account_id, template.id);
    let saved = rumomail_app::persist::UiState {
        slow_layouts: vec![slow_key.clone()],
        ..Default::default()
    };
    let (fixture, key, cx) = designed_bodies(vec![small_html("Saved")], Some(saved), cx);
    let reader = fixture.reader.clone();
    read_thread(&fixture, &key, cx);
    redraw(cx);
    reader.read_with(cx, |reader, _| {
        let thread = reader.thread().unwrap();
        assert_eq!(
            thread.detail.messages[0].message.id.as_str(),
            format!("{}-0", template.id)
        );
        // Not even tried: neither with the thread nor on demand.
        assert!(thread.prelaid.first().cloned().flatten().is_none());
        assert!(reader.designed_too_slow(0));
        assert!(!reader.shows_designed(0));
        assert!(reader.designed_layout(0).is_none());
        // The switch reads Readable: this conversation shows text.
        assert_eq!(reader.conversation_designed(), Some(false));
    });
    assert!(cx.debug_bounds("message-slow-layout-0").is_some());

    // "Show designed anyway".
    click(cx, "message-show-designed-anyway-0");
    redraw(cx);
    reader.read_with(cx, |reader, _| {
        assert!(reader.shows_designed(0));
        assert!(!reader.designed_too_slow(0));
        let layout = reader.designed_layout(0).expect("laid out");
        assert!(designed_words(&layout).join(" ").contains("Saved"));
    });
    assert!(cx.debug_bounds("message-slow-layout-0").is_none());
    assert!(cx.debug_bounds("message-designed").is_some());
    assert!(
        cx.update(|_, cx| rumomail_app::persist::get(cx).slow_layouts)
            .is_empty(),
        "forgotten"
    );
}

#[gpui::test]
fn mail_nested_too_deep_is_readable_until_the_designed_switch_asks_for_it(cx: &mut TestAppContext) {
    let (fixture, key, cx) = designed_bodies(vec![too_deep_html()], None, cx);
    let reader = fixture.reader.clone();
    let started = Instant::now();
    read_thread(&fixture, &key, cx);
    redraw(cx);
    // The preflight's byte scan says no at once: no deadline is waited for.
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    reader.read_with(cx, |reader, _| {
        assert!(reader.designed_too_slow(0));
        assert!(!reader.shows_designed(0));
        assert_eq!(reader.conversation_designed(), Some(false));
    });
    assert!(cx.debug_bounds("message-slow-layout-0").is_some());
    assert_eq!(
        cx.update(|_, cx| rumomail_app::persist::get(cx).slow_layouts.len()),
        1
    );

    // The toolbar's Designed: shown as designed anyway (no depth limit).
    click(cx, "reader-view-designed");
    redraw(cx);
    reader.read_with(cx, |reader, _| {
        assert!(reader.shows_designed(0));
        assert!(!reader.designed_too_slow(0));
        let layout = reader.designed_layout(0).expect("laid out");
        assert!(designed_words(&layout).join(" ").contains("Deep"));
    });
    assert!(cx.debug_bounds("message-slow-layout-0").is_none());
    assert!(
        cx.update(|_, cx| rumomail_app::persist::get(cx).slow_layouts)
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// Warming: the conversations next to the open one are made ready to show
// ---------------------------------------------------------------------------

use rumomail_app::ui::reader::warm::{SETTLE, WARM_AHEAD};

/// A newsletter: two images the mail sizes (fetched ahead of time when
/// remote images are on); a tracking pixel, an image of no size and two
/// sized ones that are not seen (never fetched ahead); and a `data:` image.
fn warm_html() -> String {
    use base64::Engine as _;
    let data = base64::engine::general_purpose::STANDARD.encode(TINY_PNG);
    format!(
        "<!doctype html><html><body><h1>Weekly news</h1><p>Read all about it.</p>\
         <img src=\"{HERO}\" width=\"300\" height=\"150\" alt=\"Hero\">\
         <img src=\"{WIDE}\" width=\"400\" alt=\"Wide\">\
         <img src=\"{PIXEL}\" width=\"1\" height=\"1\">\
         <img src=\"{BARE}\">\
         <img src=\"{HIDDEN}\" width=\"300\" height=\"150\" style=\"display:none\">\
         <div style=\"width:0;height:0;overflow:hidden\"><img src=\"{TUCKED}\" width=\"300\" height=\"150\"></div>\
         <img src=\"data:image/png;base64,{data}\" width=\"8\" height=\"4\">\
         <p><a href=\"https://shop.example/\">Shop</a></p></body></html>"
    )
}

const HERO: &str = "https://cdn.example/hero.png";
const WIDE: &str = "https://cdn.example/wide.png";
const PIXEL: &str = "https://tracker.example/open.gif";
const BARE: &str = "https://tracker.example/bare.gif";
/// Sized, but hidden.
const HIDDEN: &str = "https://tracker.example/hidden.gif";
/// Sized, inside a box of no size.
const TUCKED: &str = "https://tracker.example/tucked.gif";

/// HTML mail in every conversation, shown as designed (dark appearance:
/// darkened), the keyboard in the list on its first row.
fn open_warming(
    configure: impl FnOnce(&mut TestService),
    cx: &mut TestAppContext,
) -> (
    Fixture,
    Arc<FakeRemote>,
    Vec<ThreadKey>,
    &mut VisualTestContext,
) {
    open_warming_saved(configure, None, cx)
}

/// [`open_warming`], with `saved` as the `ui-state.json` read at launch.
fn open_warming_saved(
    configure: impl FnOnce(&mut TestService),
    saved: Option<rumomail_app::persist::UiState>,
    cx: &mut TestAppContext,
) -> (
    Fixture,
    Arc<FakeRemote>,
    Vec<ThreadKey>,
    &mut VisualTestContext,
) {
    let html = Arc::new(warm_html());
    let (fixture, cx) = open_with_saved(
        |service| {
            service.html_body = Some(html.clone());
            service.html_everywhere = true;
            configure(service);
        },
        saved,
        // Warming never waits for the layout engine (another layout holding
        // it means "not now"), so no other test may lay out meanwhile.
        true,
        cx,
    );
    let remote = Arc::new(FakeRemote::default());
    cx.update(|_, cx| install_remote(remote.clone(), cx));
    cx.simulate_resize(size(px(1200.), px(800.)));
    set_reading(cx, |reading| {
        *reading = rumomail_core::config::ReadingConfig::default()
    });
    let inbox: Vec<ThreadKey> = inbox_details(&fixture.provider)
        .iter()
        .map(|detail| detail.summary.key.clone())
        .collect();
    fixture.shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(open_key(&fixture.reader, cx).as_ref(), Some(&inbox[0]));
    (fixture, remote, inbox, cx)
}

/// The cursor rests: warming runs to the end.
fn settle(cx: &mut VisualTestContext) {
    cx.executor()
        .advance_clock(SETTLE + Duration::from_millis(10));
    cx.run_until_parked();
}

fn open_key(reader: &Entity<Reader>, cx: &mut VisualTestContext) -> Option<ThreadKey> {
    reader.read_with(cx, |reader, _| {
        reader
            .thread()
            .map(|thread| thread.detail.summary.key.clone())
    })
}

/// Press `key` and draw the frame it causes, and nothing else: no
/// background work runs (`keys` would run everything to the end).
fn press_only(cx: &mut VisualTestContext, key: &'static str) {
    cx.update(|window, cx| {
        window.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), cx);
    });
}

/// The index of the newest message of conversation `key`.
fn last_of(fixture: &Fixture, key: &ThreadKey) -> usize {
    fixture.provider.load_thread(key).unwrap().messages.len() - 1
}

fn loads_of(service: &TestService, key: &ThreadKey) -> usize {
    service
        .loads
        .lock()
        .unwrap()
        .iter()
        .filter(|loaded| *loaded == key)
        .count()
}

fn image_rect(layout: &rumomail_html::Layout, wanted: &str) -> Option<rumomail_html::Rect> {
    layout.items.iter().find_map(|item| match item {
        rumomail_html::Item::Image { src, rect, .. } if src == wanted => Some(*rect),
        _ => None,
    })
}

/// The next conversations down the list (and the one just left) are made
/// ready while the cursor rests; moving to one shows it finished in the
/// very next frame: loaded, laid out with its images' sizes, images
/// decoded, darkened, drawn at its height. Nothing is loaded again.
#[gpui::test]
fn moving_to_a_warmed_conversation_shows_it_finished_in_the_first_frame(cx: &mut TestAppContext) {
    let (fixture, remote, inbox, cx) = open_warming(|_| {}, cx);
    let reader = fixture.reader.clone();
    keys(cx, "j");
    assert_eq!(open_key(&reader, cx).as_ref(), Some(&inbox[1]));
    // Nothing is warmed while the cursor moves.
    assert!(remote.early().is_empty());
    settle(cx);

    // The next ten down the list, and the one just left.
    let warmed = reader.read_with(cx, |reader, _| reader.warmed());
    assert_eq!(warmed.len(), WARM_AHEAD + 1, "{warmed:?}");
    assert_eq!(warmed[0], inbox[2]);
    assert!(warmed.contains(&inbox[0]));
    assert!(warmed.contains(&inbox[11]));
    assert!(!warmed.contains(&inbox[12]));
    assert!(!reader.read_with(cx, |reader, _| reader.is_warming()));
    // Ahead of time only the images the mail sizes: never the pixel, nor
    // the image of no size, and each conversation loaded once.
    let early = remote.early();
    assert!(early.iter().any(|url| url == HERO), "{early:?}");
    assert!(early.iter().any(|url| url == WIDE), "{early:?}");
    assert!(
        !early
            .iter()
            .any(|url| [PIXEL, BARE, HIDDEN, TUCKED].contains(&url.as_str())),
        "{early:?}"
    );
    assert_eq!(loads_of(&fixture.service, &inbox[2]), 1);
    let last = last_of(&fixture, &inbox[2]);
    let (warm_layout, warm_dark) = reader.read_with(cx, |reader, _| {
        let (layout, dark) = reader
            .warmed_layout(&inbox[2], last)
            .expect("its page is warmed");
        (layout, dark)
    });
    let warm_dark = warm_dark.expect("darkened ahead of time");

    // `j`: the first frame is the finished one.
    let asked_before = remote.asked().len();
    press_only(cx, "j");
    let (shown, loading, layout, images, painted) = reader.read_with(cx, |reader, _| {
        (
            reader
                .thread()
                .map(|thread| thread.detail.summary.key.clone()),
            reader.is_loading(),
            reader.designed_layout(last),
            reader.designed_images(last),
            reader.designed_painted(last),
        )
    });
    assert_eq!(shown.as_ref(), Some(&inbox[2]));
    assert!(!loading, "no loading state");
    let layout = layout.expect("laid out in the first frame");
    // The warmed page itself, laid out with the images' sizes: `wide.png`
    // (400 wide, no height) has its bitmap's 2:1 shape.
    assert!(Arc::ptr_eq(&layout, &warm_layout));
    let wide = image_rect(&layout, WIDE).expect("wide.png is drawn");
    assert_eq!((wide.width, wide.height), (400., 200.));
    for src in [HERO, WIDE] {
        assert!(
            matches!(images.get(src), Some(ImageState::Ready(_))),
            "{src}: {images:?}"
        );
    }
    assert!(
        images
            .iter()
            .any(|(src, state)| src.starts_with("data:") && matches!(state, ImageState::Ready(_))),
        "{images:?}"
    );
    // Darkened ahead of time, not in this frame.
    let (painted, _) = painted.expect("painted");
    assert!(Arc::ptr_eq(&painted, &warm_dark));
    // Drawn as tall as its layout: no placeholder.
    let page = cx
        .debug_bounds("message-designed")
        .expect("drawn in the first frame");
    assert!(
        (f32::from(page.size.height) - layout.height).abs() <= 1.,
        "{page:?} vs {}",
        layout.height
    );
    assert!((f32::from(page.size.width) - layout.width).abs() <= 0.5);
    assert_eq!(loads_of(&fixture.service, &inbox[2]), 1, "not loaded again");
    assert_eq!(reader.read_with(cx, |reader, _| reader.warm_hits()), 1);

    // Opened: what was left for opening (the pixel, the image of no size)
    // loads now, as on any open.
    cx.run_until_parked();
    let asked = remote.asked();
    assert!(
        asked[asked_before..].iter().any(|url| url == PIXEL),
        "{asked:?}"
    );
    assert!(
        asked[asked_before..].iter().any(|url| url == BARE),
        "{asked:?}"
    );

    // Back up: the one just left was kept, and is instant too.
    press_only(cx, "k");
    assert_eq!(open_key(&reader, cx).as_ref(), Some(&inbox[1]));
    assert!(!reader.read_with(cx, |reader, _| reader.is_loading()));
    let back = last_of(&fixture, &inbox[1]);
    assert!(reader.read_with(cx, |reader, _| reader.designed_layout(back).is_some()));
    assert_eq!(reader.read_with(cx, |reader, _| reader.warm_hits()), 2);
}

/// With "Load remote images" off nothing remote is fetched ahead of time
/// (nor on opening); the message's own `data:` image is still ready.
#[gpui::test]
fn nothing_remote_is_fetched_ahead_when_remote_images_are_off(cx: &mut TestAppContext) {
    let (fixture, remote, inbox, cx) = open_warming(|_| {}, cx);
    let reader = fixture.reader.clone();
    set_reading(cx, |reading| reading.load_remote_images = false);
    // (The first conversation was shown with remote images on.)
    let asked = remote.asked().len();
    keys(cx, "j");
    settle(cx);
    assert!(reader.read_with(cx, |reader, _| reader.warmed().contains(&inbox[2])));
    assert!(remote.early().is_empty(), "{:?}", remote.early());
    assert_eq!(remote.asked().len(), asked, "{:?}", remote.asked());

    press_only(cx, "j");
    let last = last_of(&fixture, &inbox[2]);
    let images = reader.read_with(cx, |reader, _| reader.designed_images(last));
    assert!(
        images
            .iter()
            .any(|(src, state)| src.starts_with("data:") && matches!(state, ImageState::Ready(_))),
        "{images:?}"
    );
    for src in [HERO, WIDE, PIXEL, BARE] {
        assert!(
            matches!(images.get(src), Some(ImageState::Blocked)),
            "{src}: {images:?}"
        );
    }
    cx.run_until_parked();
    assert_eq!(remote.asked().len(), asked, "{:?}", remote.asked());

    // Turned back on: what was warmed under the old setting is not used.
    set_reading(cx, |reading| reading.load_remote_images = true);
    let hits = reader.read_with(cx, |reader, _| reader.warm_hits());
    keys(cx, "j");
    assert_eq!(reader.read_with(cx, |reader, _| reader.warm_hits()), hits);
}

/// Warming marks nothing read and logs nothing as seen: only what the
/// reader shows counts.
#[gpui::test]
fn warming_marks_nothing_read_and_logs_no_views(cx: &mut TestAppContext) {
    use rumomail_app::integration::learning::LearningStack;
    use rumomail_core::learn::{ActivityFilter, ActivityKind, LearningStore as _};

    let (fixture, _remote, inbox, cx) = open_warming(|_| {}, cx);
    let dir = tempfile::tempdir().unwrap();
    let mut config = rumomail_core::config::AppConfig {
        paths: rumomail_core::config::Paths::at(dir.path()),
        ..Default::default()
    };
    config.learning.record = true;
    let learn = Arc::new(rumomail_learn::memstore::MemoryLearningStore::new());
    let stack = Arc::new(LearningStack::new(
        learn.clone(),
        fixture.provider.store(),
        fixture.provider.service(),
        None,
        Arc::new(parking_lot::RwLock::new(config)),
        None,
        Arc::new(|| false),
    ));
    cx.update(|_, cx| {
        rumomail_app::ui::learn::install(
            rumomail_app::ui::learn::LearnDeps {
                stack: stack.clone(),
                notify: Arc::new(|_| false),
                clock: Arc::new(rumomail_core::Timestamp::now),
                launch_delay: Duration::from_secs(3600),
            },
            cx,
        );
    });
    // In front, as when the user reads (seeing counts only then).
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let unread_before: Vec<bool> = inbox
        .iter()
        .map(|key| summary_unread(&fixture.provider, key))
        .collect();
    assert!(
        unread_before[2..12].iter().any(|unread| *unread),
        "the warmed conversations include unread ones"
    );

    keys(cx, "j");
    // Long enough on it to count as seen once left.
    cx.executor().advance_clock(Duration::from_secs(2));
    settle(cx);
    let warmed = fixture.reader.read_with(cx, |reader, _| reader.warmed());
    assert!(warmed.len() >= WARM_AHEAD, "{warmed:?}");
    for (index, key) in inbox.iter().enumerate().skip(2).take(WARM_AHEAD) {
        assert!(warmed.contains(key));
        assert_eq!(
            summary_unread(&fixture.provider, key),
            unread_before[index],
            "warming {index} changed whether it is read"
        );
    }
    // Leave inbox[1] for inbox[2]: inbox[1] was seen.
    keys(cx, "j");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    stack.recorder.flush();
    let seen: Vec<rumomail_core::ThreadId> = learn
        .list_activity(&ActivityFilter {
            kind: Some(ActivityKind::Seen),
            limit: 1000,
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .filter_map(|record| record.thread)
        .collect();
    assert!(
        seen.contains(&inbox[1].thread_id),
        "what was shown counts: {seen:?}"
    );
    for key in &inbox[3..12] {
        assert!(
            !seen.contains(&key.thread_id),
            "a warmed conversation was logged as seen: {seen:?}"
        );
        assert_eq!(
            summary_unread(&fixture.provider, key),
            unread_before[inbox.iter().position(|k| k == key).unwrap()]
        );
    }
}

/// Warmed conversations stay within their budget: the farthest go first,
/// and only conversations near the cursor are kept.
#[gpui::test]
fn warmed_conversations_stay_within_their_budget(cx: &mut TestAppContext) {
    let (fixture, _remote, inbox, cx) = open_warming(|_| {}, cx);
    let reader = fixture.reader.clone();
    keys(cx, "j");
    settle(cx);
    let (all, count) =
        reader.read_with(cx, |reader, _| (reader.warm_bytes(), reader.warmed().len()));
    assert!(all > 0 && count == WARM_AHEAD + 1);
    let budget = all * 4 / count;
    reader.update(cx, |reader, _| reader.set_warm_budget(budget));
    let nearest = |cx: &mut VisualTestContext| {
        let upcoming = fixture
            .shell
            .read_with(cx, |shell, cx| shell.mailbox().read(cx).upcoming().to_vec());
        let warmed = reader.read_with(cx, |reader, _| reader.warmed());
        assert_eq!(warmed[..], upcoming[..warmed.len()], "the nearest are kept");
        warmed
    };
    assert!(reader.read_with(cx, |reader, _| reader.warm_bytes()) <= budget);
    let kept = nearest(cx);
    assert!(kept.len() < count && kept.len() >= 2, "{kept:?}");

    // On down the list: still within it, the nearest kept, nothing far
    // behind.
    for _ in 0..3 {
        keys(cx, "j");
        settle(cx);
        assert!(reader.read_with(cx, |reader, _| reader.warm_bytes()) <= budget);
        nearest(cx);
    }
    let kept = nearest(cx);
    assert_eq!(open_key(&reader, cx).as_ref(), Some(&inbox[4]));
    assert!(!kept.contains(&inbox[0]) && !kept.contains(&inbox[1]));
    // Room for nothing: nothing is kept.
    reader.update(cx, |reader, _| reader.set_warm_budget(0));
    keys(cx, "j");
    settle(cx);
    assert!(reader.read_with(cx, |reader, _| reader.warmed().is_empty()));
    assert_eq!(reader.read_with(cx, |reader, _| reader.warm_bytes()), 0);
}

/// A new pane width lays the open conversation out again first and the
/// warmed ones once the pane has settled; moving then still shows a page
/// laid out at the width it is drawn at.
#[gpui::test]
fn warmed_pages_follow_the_pane_width(cx: &mut TestAppContext) {
    let (fixture, _remote, inbox, cx) = open_warming(|_| {}, cx);
    let reader = fixture.reader.clone();
    keys(cx, "j");
    settle(cx);
    let last = last_of(&fixture, &inbox[2]);
    let before = reader
        .read_with(cx, |reader, _| reader.warmed_layout(&inbox[2], last))
        .unwrap()
        .0
        .width;
    cx.simulate_resize(size(px(1500.), px(800.)));
    settle(cx);
    let after = reader
        .read_with(cx, |reader, _| reader.warmed_layout(&inbox[2], last))
        .unwrap()
        .0
        .width;
    assert!(after > before + 100., "{before} -> {after}");
    press_only(cx, "j");
    let layout = reader
        .read_with(cx, |reader, _| reader.designed_layout(last))
        .expect("laid out in the first frame");
    let page = cx.debug_bounds("message-designed").expect("drawn");
    assert!(
        (f32::from(page.size.width) - layout.width).abs() <= 0.5,
        "laid out at {} for a page {} wide",
        layout.width,
        page.size.width
    );
}

/// Key press to the finished reader (laid out, images decoded) for a
/// warmed conversation and a cold one, corpus mail shown as designed in
/// every conversation, text measured by CoreText. Remote images come from
/// memory, so "cold" leaves out the network entirely. Prints its numbers:
///
/// ```text
/// cargo test -p rumomail-app --release --test reader warm_switch_time -- --nocapture --ignored
/// ```
#[test]
#[ignore = "a measurement; run by hand"]
fn warm_switch_time_of_designed_mail() {
    fn run(cx: &mut TestAppContext, name: &'static str) {
        let (parsed, _) = corpus(name);
        let dir = temp_dir("warm-switch");
        let (fixture, cx) = open_with(
            |service| {
                service.corpus_body = Some(parsed.body.clone());
                service.corpus_parts = Some(parsed.attachments.clone());
                service.attachments_dir = Some(dir.clone());
            },
            cx,
        );
        let remote = Arc::new(FakeRemote::default());
        cx.update(|_, cx| install_remote(remote.clone(), cx));
        cx.simulate_resize(size(px(1440.), px(900.)));
        set_reading(cx, |reading| {
            *reading = rumomail_core::config::ReadingConfig::default()
        });
        fixture.shell.update_in(cx, |shell, window, cx| {
            shell.focus_pane(Pane::ThreadList, window, cx)
        });
        cx.run_until_parked();
        let reader = fixture.reader.clone();
        // Laid out, nothing loading (images left for opening aside: the
        // ones warming never fetches early).
        let finished = |cx: &mut VisualTestContext| {
            reader.read_with(cx, |reader, _| {
                let Some(thread) = reader.thread() else {
                    return (false, 0);
                };
                let last = thread.messages.len() - 1;
                let laid = reader.designed_layout(last).is_some();
                let loading = reader
                    .designed_images(last)
                    .values()
                    .filter(|state| matches!(state, ImageState::Loading))
                    .count();
                (laid && !reader.is_loading(), loading)
            })
        };
        let median = |times: &mut Vec<Duration>| {
            times.sort();
            ms(times[times.len() / 2])
        };
        // Cold: nothing warmed; the key press, then everything it starts.
        reader.update(cx, |reader, _| reader.set_warm_budget(0));
        keys(cx, "j");
        let mut cold = Vec::new();
        let mut cold_first = 0;
        for _ in 0..8 {
            let started = Instant::now();
            press_only(cx, "j");
            if !finished(cx).0 {
                cold_first += 1;
            }
            cx.run_until_parked();
            cold.push(started.elapsed());
            assert!(finished(cx).0, "{name}: cold");
        }
        // Warm: the cursor rests between presses (as when reading).
        reader.update(cx, |reader, _| {
            reader.set_warm_budget(rumomail_app::ui::reader::warm::BUDGET_BYTES)
        });
        keys(cx, "j");
        settle(cx);
        let mut warm = Vec::new();
        let mut left = 0;
        for _ in 0..8 {
            let started = Instant::now();
            press_only(cx, "j");
            warm.push(started.elapsed());
            let (done, loading) = finished(cx);
            assert!(done, "{name}: warm, first frame");
            left = left.max(loading);
            cx.run_until_parked();
            settle(cx);
        }
        let hits = reader.read_with(cx, |reader, _| reader.warm_hits());
        eprintln!(
            "{name}: key to finished frame, cold {:.1} ms (unfinished first frames {cold_first}/8), \
             warm {:.1} ms (finished in the first frame, {hits} hits, at most {left} images \
             left for opening), median of 8",
            median(&mut cold),
            median(&mut warm),
        );
    }
    with_real_text_system("warm_switch_marketing", |cx| {
        run(cx, "10-marketing-heavy-tables-html.eml")
    });
    with_real_text_system("warm_switch_newsletter", |cx| {
        run(cx, "01-newsletter-substack.eml")
    });
    with_real_text_system("warm_switch_cid", |cx| {
        run(cx, "17b-inline-cid-images-html-only.eml")
    });
}

/// In the readable view too: a warmed conversation's inline (`cid:`)
/// pictures are decoded ahead of time and drawn in the first frame.
#[gpui::test]
fn the_readable_views_inline_pictures_are_warmed_too(cx: &mut TestAppContext) {
    let (parsed, _) = corpus("17b-inline-cid-images-html-only.eml");
    let dir = temp_dir("warm-inline-images");
    let (fixture, cx) = open_with(
        |service| {
            service.corpus_body = Some(parsed.body.clone());
            service.corpus_parts = Some(parsed.attachments.clone());
            service.attachments_dir = Some(dir.clone());
        },
        cx,
    );
    cx.simulate_resize(size(px(1400.), px(900.)));
    fixture.shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx)
    });
    cx.run_until_parked();
    let inbox: Vec<ThreadKey> = inbox_details(&fixture.provider)
        .iter()
        .map(|detail| detail.summary.key.clone())
        .collect();
    keys(cx, "j");
    settle(cx);
    let fetched = fixture.service.fetched.lock().unwrap().len();
    assert!(
        fixture
            .reader
            .read_with(cx, |reader, _| reader.warmed().contains(&inbox[2]))
    );

    press_only(cx, "j");
    let newest = fixture
        .provider
        .load_thread(&inbox[2])
        .unwrap()
        .messages
        .last()
        .unwrap()
        .message
        .id
        .clone();
    let counts = fixture.reader.read_with(cx, |reader, _| {
        assert!(!reader.is_loading());
        assert!(!reader.shows_designed(last_of(&fixture, &inbox[2])));
        reader
            .inline_pictures(&newest)
            .map(|p| (p.ready_count(), p.failed_count(), p.pending_count()))
    });
    assert_eq!(counts, Some((3, 0, 0)), "decoded before the key press");
    assert!(cx.debug_bounds("body-picture").is_some(), "drawn");
    cx.run_until_parked();
    assert_eq!(
        fixture.service.fetched.lock().unwrap().len(),
        fetched,
        "nothing fetched again"
    );
}

#[gpui::test]
fn a_message_known_to_be_too_slow_is_not_warmed(cx: &mut TestAppContext) {
    // The newest message of the second conversation down the list was too
    // slow to lay out in an earlier session.
    let provider = DemoProvider::with_size(60);
    let slow_thread = inbox_details(&provider)[2].summary.key.clone();
    let newest = provider
        .load_thread(&slow_thread)
        .unwrap()
        .messages
        .last()
        .unwrap()
        .message
        .clone();
    let saved = rumomail_app::persist::UiState {
        slow_layouts: vec![format!("{}/{}", newest.account_id, newest.id)],
        ..Default::default()
    };
    let (fixture, _remote, inbox, cx) = open_warming_saved(|_| {}, Some(saved), cx);
    assert_eq!(inbox[2], slow_thread);
    let reader = fixture.reader.clone();
    keys(cx, "j");
    settle(cx);
    let (warmed, slow, next) = reader.read_with(cx, |reader, _| {
        (
            reader.warmed(),
            reader
                .warmed_layout(&inbox[2], last_of(&fixture, &inbox[2]))
                .is_some(),
            reader
                .warmed_layout(&inbox[3], last_of(&fixture, &inbox[3]))
                .is_some(),
        )
    });
    // The conversation is warmed (its body is ready), but not that
    // message's page: no layout is spent on it.
    assert!(warmed.contains(&inbox[2]), "{warmed:?}");
    assert!(!slow, "a page too slow to lay out is not laid out ahead");
    assert!(next, "the others are");

    press_only(cx, "j");
    reader.read_with(cx, |reader, _| {
        assert!(!reader.is_loading());
        let last = last_of(&fixture, &inbox[2]);
        assert!(!reader.shows_designed(last));
        assert!(reader.designed_too_slow(last));
        assert!(reader.designed_layout(last).is_none());
    });
}

#[gpui::test]
fn a_pathological_message_near_the_cursor_is_found_slow_ahead_and_opens_readable_at_once(
    cx: &mut TestAppContext,
) {
    let (fixture, _remote, inbox, cx) = open_warming_saved(
        |service| service.html_bodies = Some(vec![Arc::new(pathological_html())]),
        // Saved state kept in memory.
        Some(Default::default()),
        cx,
    );
    // The second conversation down: one message, too slow to lay out.
    *fixture.service.html_thread.lock().unwrap() = Some(inbox[2].clone());
    let newest = fixture
        .provider
        .load_thread(&inbox[2])
        .unwrap()
        .messages
        .last()
        .unwrap()
        .message
        .clone();
    let slow_key = format!("{}/{}-0", newest.account_id, newest.id);
    let reader = fixture.reader.clone();
    keys(cx, "j");
    // Warming spends the layout's budget on it, in the background.
    settle(cx);
    assert_eq!(
        cx.update(|_, cx| rumomail_app::persist::get(cx).slow_layouts),
        vec![slow_key],
        "remembered as too slow, as a layout on demand would"
    );
    // And goes on past it.
    let warmed = reader.read_with(cx, |reader, _| reader.warmed());
    assert!(warmed.contains(&inbox[2]), "{warmed:?}");
    assert!(warmed.contains(&inbox[3]), "{warmed:?}");

    // Opening it does not spend the two seconds: readable with the note in
    // the first frame.
    let started = Instant::now();
    press_only(cx, "j");
    let elapsed = started.elapsed();
    reader.read_with(cx, |reader, _| {
        assert_eq!(
            reader
                .thread()
                .map(|thread| thread.detail.summary.key.clone()),
            Some(inbox[2].clone())
        );
        assert!(!reader.is_loading());
        assert!(!reader.shows_designed(0));
        assert!(reader.designed_too_slow(0));
        assert!(reader.designed_layout(0).is_none());
    });
    assert!(
        cx.debug_bounds("message-slow-layout-0").is_some(),
        "the note"
    );
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    cx.run_until_parked();
    assert!(
        reader.read_with(cx, |reader, _| reader.designed_layout(0).is_none()),
        "not laid out on open either"
    );

    // The next one is ready as usual.
    let started = Instant::now();
    press_only(cx, "j");
    let elapsed = started.elapsed();
    let last = last_of(&fixture, &inbox[3]);
    reader.read_with(cx, |reader, _| {
        assert!(!reader.is_loading());
        assert!(reader.designed_layout(last).is_some(), "finished");
    });
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
}

#[gpui::test]
fn a_warm_layout_running_when_a_conversation_opens_never_delays_it(cx: &mut TestAppContext) {
    let (fixture, _remote, inbox, cx) = open_warming(|_| {}, cx);
    let reader = fixture.reader.clone();
    // A warm layout of mail that would take its whole budget (and more)
    // holds the engine when the user moves on.
    let measure =
        cx.update(|_, cx| rumomail_app::ui::reader::designed::measure::GpuiMeasure::new(cx));
    let background = std::thread::spawn(move || {
        let prepared = rumomail_html::prepare(&pathological_html());
        let started = Instant::now();
        let result = rumomail_html::layout(
            &prepared,
            600.,
            &measure,
            &|_| None,
            rumomail_html::Budget {
                run: Duration::from_secs(10),
                ..rumomail_app::ui::reader::warm::layout_budget(prepared.html.len())
            },
        )
        .map(|_| ());
        (result, started.elapsed())
    });
    std::thread::sleep(Duration::from_millis(150));
    let started = Instant::now();
    keys(cx, "j");
    let elapsed = started.elapsed();
    let last = last_of(&fixture, &inbox[1]);
    reader.read_with(cx, |reader, _| {
        assert_eq!(
            reader
                .thread()
                .map(|thread| thread.detail.summary.key.clone()),
            Some(inbox[1].clone())
        );
        assert!(!reader.is_loading());
        assert!(reader.shows_designed(last));
        assert!(reader.designed_layout(last).is_some(), "laid out");
        assert!(!reader.designed_too_slow(last));
    });
    // Not behind the warm layout's ten seconds: it gave way at once.
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    let (result, ran) = background.join().unwrap();
    assert!(
        matches!(result, Err(rumomail_html::Error::GaveWay)),
        "{result:?}"
    );
    assert!(ran < Duration::from_secs(3), "{ran:?}");
}
