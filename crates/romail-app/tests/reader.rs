//! Window-level tests of the reader, driven through GPUI's test harness.
//!
//! The demo provider has no attachment bytes and only plain-text bodies, so
//! these tests wrap it in a [`MailService`] that can serve a rich body, hand
//! out attachment files and fail on demand. Quick Look and "open with the
//! default app" are replaced by a recorder.

mod hang_guard;

use gpui::{Entity, TestAppContext, VisualTestContext, px, size};
use romail_app::app::{self, LaunchOptions};
use romail_app::demo::{DemoAi, DemoProvider};
use romail_app::state::{AppState, Services};
use romail_app::ui::reader::attachments::AttachmentOpener;
use romail_app::ui::reader::extras::{Choice, unsubscribe_target};
use romail_app::ui::reader::{Reader, default_expanded, sample, set_printer};
use romail_app::ui::shell::{OverlayKind, Pane, Shell};
use romail_app::ui::thread_list::label_picker::PickerKind;
use romail_app::ui::thread_list::views::MailViews;
use romail_core::backend::LabelSpec;
use romail_core::labels::ReservedLabel;
use romail_core::mutation::{ActionReceipt, MailAction};
use romail_core::mutation::{LabelDelta, Mutation, MutationState, PendingMutation};
use romail_core::platform::{PrintDocument, Printer};
use romail_core::query::MailboxView;
use romail_core::query::{AccountScope, PageRequest, ThreadPage, ThreadQuery};
use romail_core::service::BlockOutcome;
use romail_core::service::{AuthFlow, MailService, SendReceipt};
use romail_core::store::MailStore;
use romail_core::unsubscribe::{MailtoTarget, UnsubscribeInfo, UnsubscribeOutcome};
use romail_core::{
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
        "romail-reader-test-{}-{}-{name}",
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
    /// How long the last `render_body` of an HTML body took.
    render_time: Mutex<Option<Duration>>,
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
            render_time: Mutex::new(None),
        }
    }
}

impl MailService for TestService {
    fn subscribe(&self) -> romail_core::async_channel::Receiver<ServiceEvent> {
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
        let mut detail = self.inner.load_thread(key)?;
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
            && self.html_thread.lock().unwrap().as_ref() == Some(key)
            && let Some(last) = detail.messages.last_mut()
        {
            last.body = Some(MessageBody {
                plain: None,
                html: Some(html.as_ref().clone()),
            });
        }
        Ok(detail)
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
        if self.html_body.is_some() && body.html.is_some() {
            // The production path: sanitise and convert the HTML.
            let started = Instant::now();
            let rendered = romail_gmail::mime::render::render_body(body);
            *self.render_time.lock().unwrap() = Some(started.elapsed());
            return rendered;
        }
        if let Some(paragraphs) = self.huge_bodies {
            RenderedBody {
                blocks: (0..paragraphs)
                    .map(|n| romail_core::BodyBlock::Paragraph {
                        spans: vec![romail_core::TextSpan::plain(format!(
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
        std::fs::write(&path, format!("bytes of part {part_id}")).map_err(Error::from)?;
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
}

fn open_with(
    configure: impl FnOnce(&mut TestService),
    cx: &mut TestAppContext,
) -> (Fixture, &mut VisualTestContext) {
    // No window test may run for ever (T1).
    hang_guard::arm();
    let provider = DemoProvider::with_size(60);
    let mut service = TestService::new(&provider);
    configure(&mut service);
    let service = Arc::new(service);
    cx.update(|cx| {
        let mut services = Services::from_demo(&provider, DemoAi::instant());
        services.service = service.clone();
        AppState::install(services, cx);
        app::init(
            &LaunchOptions {
                dark: Some(true),
                ..Default::default()
            },
            cx,
        );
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
    keys(cx, "p p p p p p p p");
    assert_eq!(reader.read_with(cx, |reader, _| reader.message_cursor()), 0);
    keys(cx, "n");
    assert_eq!(reader.read_with(cx, |reader, _| reader.message_cursor()), 1);
    for _ in 0..count + 2 {
        keys(cx, "n");
    }
    assert_eq!(
        reader.read_with(cx, |reader, _| reader.message_cursor()),
        count - 1,
        "`n` stops at the newest message"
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

    // Shown in the preview without focus: still unread.
    fixture.shell.update(cx, |shell, cx| {
        shell.mailbox().update(cx, |mailbox, cx| {
            mailbox.set_open_thread(Some(key.clone()), cx)
        });
    });
    cx.run_until_parked();
    assert_eq!(focused_pane(&fixture.shell, cx), Some(Pane::ThreadList));
    assert!(
        summary_unread(&fixture.provider, &key),
        "previewing does not mark read"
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

    // `cmd-c` copies the message as text, quoted part included.
    keys(cx, "cmd-c");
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
        Some("https://status.example.com/romail")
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

    // `j` / `k` nudge by a few lines.
    keys(cx, "j");
    let nudged = top(cx);
    assert!(nudged > one_page && nudged - one_page < 100.);
    keys(cx, "k");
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
        created_at: romail_core::Timestamp::now(),
        attempts: 5,
        next_attempt_at: romail_core::Timestamp::now(),
        last_error: Some("The label no longer exists".into()),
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
    cx.dispatch_action(romail_app::keymap::Unsubscribe);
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
    cx.dispatch_action(romail_app::keymap::Unsubscribe);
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
    cx.dispatch_action(romail_app::keymap::Unsubscribe);
    cx.run_until_parked();
    keys(cx, "down enter");
    assert!(fixture.provider.unsubscribe_calls().is_empty());

    // enter on "Unsubscribe": one request, for this message.
    cx.dispatch_action(romail_app::keymap::Unsubscribe);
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
    cx.dispatch_action(romail_app::keymap::Unsubscribe);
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
fn b_shows_the_sender_and_blocking_asks_first(cx: &mut TestAppContext) {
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
            Choice::CopyAddress {
                email: sender.clone()
            },
            Choice::AskBlock {
                account: key.account_id,
                email: sender.clone()
            },
        ]
    );
    // "Block sender…" only asks.
    type_text(cx, "block");
    keys(cx, "enter");
    assert!(blocked(&fixture.provider).is_empty(), "not blocked yet");
    let choices = fixture.reader.read_with(cx, |reader, _| {
        reader
            .choice_picker()
            .expect("the confirmation opened")
            .1
            .to_vec()
    });
    assert_eq!(
        choices,
        vec![
            Choice::Block {
                account: key.account_id,
                email: sender.clone()
            },
            Choice::Cancel
        ]
    );
    keys(cx, "escape");
    assert!(
        blocked(&fixture.provider).is_empty(),
        "escape blocks nobody"
    );

    // The palette's "Block sender" goes straight to the confirmation.
    cx.dispatch_action(romail_app::keymap::BlockSender);
    cx.run_until_parked();
    keys(cx, "enter");
    assert_eq!(blocked(&fixture.provider), vec![sender.clone()]);
    assert!(
        toasts(&fixture.shell, cx)
            .iter()
            .any(|toast| toast.contains("Blocked") && toast.contains("on this Mac")),
        "{:?}",
        toasts(&fixture.shell, cx)
    );

    // The card now offers to unblock.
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
    cx.dispatch_action(romail_app::keymap::Unsubscribe);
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

    // Block: the same, and enter blocks.
    cx.dispatch_action(romail_app::keymap::BlockSender);
    cx.run_until_parked();
    let choices = fixture.reader.read_with(cx, |reader, _| {
        reader
            .choice_picker()
            .map(|(_, choices)| choices.to_vec())
            .unwrap_or_default()
    });
    assert!(
        matches!(choices.first(), Some(Choice::Block { .. })),
        "{choices:?}"
    );
    keys(cx, "enter");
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
    cx.dispatch_action(romail_app::keymap::Unsubscribe);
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
fn cmd_p_hands_the_conversation_to_the_printer(cx: &mut TestAppContext) {
    let (fixture, cx) = open_with(|service| service.rich_bodies = true, cx);
    let printer = Arc::new(RecordingPrinter::default());
    cx.update(|_, cx| set_printer(cx, printer.clone()));
    let detail = inbox_details(&fixture.provider)
        .into_iter()
        .find(|detail| detail.messages.len() > 1)
        .expect("a conversation with several messages");
    let key = detail.summary.key.clone();
    read_thread(&fixture, &key, cx);

    keys(cx, "cmd-p");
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
    keys(cx, "cmd-p");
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
/// binary. `ROMAIL_BIG_HTML_MB` sets the size (default 5). The sanitising
/// renderer converts at most the first 2 MB of an HTML part
/// (`MAX_INPUT_BYTES` in `romail-gmail`), so beyond that only the raw size
/// that is loaded and dropped grows, not what is kept or drawn.
#[gpui::test]
fn opening_a_very_large_html_mail_is_bounded_in_time_and_memory(cx: &mut TestAppContext) {
    let megabytes_wanted: usize = std::env::var("ROMAIL_BIG_HTML_MB")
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
    let (rows, built, blocks, links) = reader.read_with(cx, |reader, _| {
        let thread = reader.thread().unwrap();
        let body = &thread.messages.last().unwrap().body;
        (
            reader.rows().len(),
            reader.rows_drawn(),
            body.blocks.len(),
            body.links.len(),
        )
    });

    // Frames while reading: a page down, and the jump to the very end.
    let frame = |cx: &mut VisualTestContext, keystrokes: &str| {
        let started = Instant::now();
        keys(cx, keystrokes);
        let built = reader.read_with(cx, |reader, _| reader.rows_drawn());
        (started.elapsed(), built)
    };
    let (page_time, page_built) = frame(cx, "space");
    let (end_time, end_built) = frame(cx, "shift-g");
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
    for (what, built) in [
        ("open", built),
        ("page down", page_built),
        ("end", end_built),
    ] {
        assert!(
            (1..200).contains(&built),
            "{what}: built {built} rows for one frame"
        );
    }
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
