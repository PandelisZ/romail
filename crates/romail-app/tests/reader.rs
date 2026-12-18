//! Window-level tests of the reader, driven through GPUI's test harness.
//!
//! The demo provider has no attachment bytes and only plain-text bodies, so
//! these tests wrap it in a [`MailService`] that can serve a rich body, hand
//! out attachment files and fail on demand. Quick Look and "open with the
//! default app" are replaced by a recorder.

use gpui::{Entity, TestAppContext, VisualTestContext, px, size};
use romail_app::app::{self, LaunchOptions};
use romail_app::demo::{DemoAi, DemoProvider};
use romail_app::state::{AppState, Services};
use romail_app::ui::reader::attachments::AttachmentOpener;
use romail_app::ui::reader::{Reader, default_expanded, sample};
use romail_app::ui::shell::{OverlayKind, Pane, Shell};
use romail_app::ui::thread_list::label_picker::PickerKind;
use romail_core::backend::LabelSpec;
use romail_core::mutation::{ActionReceipt, MailAction};
use romail_core::query::{AccountScope, PageRequest, ThreadPage, ThreadQuery};
use romail_core::service::{AuthFlow, MailService, SendReceipt};
use romail_core::store::MailStore;
use romail_core::{
    Account, AccountId, Attachment, CancelToken, ComposeMode, Draft, DraftId, Error, Label,
    LabelId, MessageBody, MessageId, MutationId, RenderedBody, Result, ServiceEvent, SyncStatus,
    ThreadDetail, ThreadKey,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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
    fetched: Mutex<Vec<String>>,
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
            fetched: Mutex::new(Vec::new()),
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
        Ok(detail)
    }
    fn render_body(&self, body: &MessageBody) -> RenderedBody {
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
