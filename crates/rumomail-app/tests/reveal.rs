//! Window-level tests of bringing a conversation opened from elsewhere
//! into the list (`ThreadList::reveal_conversation`): from the Canvas,
//! Home, a notification, a deep link and search results; rows beyond the
//! loaded pages; conversations filed outside the current view.

mod support;

use gpui::{Entity, TestAppContext, VisualTestContext};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::state::{AppState, MailboxEvent, Services};
use rumomail_app::ui::canvas::{self, CanvasViewEvent, demo};
use rumomail_app::ui::reader::home::HomeRow;
use rumomail_app::ui::shell::{Pane, Shell};
use rumomail_app::ui::thread_list::{DAY_HEADER_HEIGHT, PAGE_SIZE, ThreadList};
use rumomail_canvas::blocks::Block;
use rumomail_core::labels::{is_user_label, label_depth};
use rumomail_core::mutation::MailAction;
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{ThreadKey, ThreadSummary, system_labels};
use std::cell::Cell;
use std::rc::Rc;
use support::keys;

fn open<'a>(
    provider: &DemoProvider,
    cx: &'a mut TestAppContext,
) -> (Entity<Shell>, &'a mut VisualTestContext) {
    support::open_services(Services::from_demo(provider, DemoAi::instant()), cx)
}

/// The shell with the demo Canvas installed.
fn open_with_canvas<'a>(
    provider: &DemoProvider,
    cx: &'a mut TestAppContext,
) -> (Entity<Shell>, &'a mut VisualTestContext) {
    support::hang_guard::arm();
    let services = Services::from_demo(provider, DemoAi::instant());
    cx.update(|cx| {
        AppState::install(services, cx);
        rumomail_app::app::init(
            &rumomail_app::app::LaunchOptions {
                dark: Some(true),
                ..Default::default()
            },
            cx,
        );
        demo::install_demo_blocking(cx);
    });
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    (shell, cx)
}

fn list(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<ThreadList> {
    shell.read_with(cx, |shell, _| shell.thread_list().clone())
}

fn selected(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> usize {
    list(shell, cx).read_with(cx, |list, _| list.selected_index())
}

fn open_thread(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<ThreadKey> {
    shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).open_thread().cloned()
    })
}

fn query(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> ThreadQuery {
    shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).query().clone())
}

/// Counts the reader's reasons to load a conversation.
fn count_reader_loads(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Rc<Cell<usize>> {
    let count = Rc::new(Cell::new(0));
    let sink = count.clone();
    let mailbox = shell.read_with(cx, |shell, _| shell.mailbox().clone());
    cx.update(|_, cx| {
        cx.subscribe(&mailbox, move |_, event: &MailboxEvent, _| {
            if matches!(event, MailboxEvent::OpenThreadChanged) {
                sink.set(sink.get() + 1);
            }
        })
        .detach();
    });
    count
}

/// Open `key` the way a notification click does.
fn open_from_outside(shell: &Entity<Shell>, key: &ThreadKey, cx: &mut VisualTestContext) {
    let key = key.clone();
    shell.update_in(cx, |shell, window, cx| {
        shell.open_thread(key, false, window, cx)
    });
    cx.run_until_parked();
}

fn row_at(provider: &DemoProvider, query: &ThreadQuery, index: usize) -> ThreadSummary {
    provider
        .list_threads(query, &PageRequest::offset(index as u64, 1))
        .unwrap()
        .threads
        .remove(0)
}

fn summary(provider: &DemoProvider, key: &ThreadKey) -> ThreadSummary {
    provider
        .get_thread_summaries(std::slice::from_ref(key))
        .unwrap()
        .remove(0)
}

/// The list is on `key`: its cursor, the mailbox's cursor and the reader
/// agree, and the row is drawn inside the list, not under the sticky day
/// header. Returns the row's index.
fn assert_revealed(shell: &Entity<Shell>, key: &ThreadKey, cx: &mut VisualTestContext) -> usize {
    let list = list(shell, cx);
    let (index, row, cursor, revealing) = list.read_with(cx, |list, cx| {
        let index = list.selected_index();
        (
            index,
            list.row(index).map(|row| row.key.clone()),
            AppState::mailbox(cx).read(cx).cursor().cloned(),
            list.revealing().cloned(),
        )
    });
    assert_eq!(
        row.as_ref(),
        Some(key),
        "the cursor row is the conversation"
    );
    assert_eq!(cursor.as_ref(), Some(key), "the mailbox cursor is on it");
    assert_eq!(
        open_thread(shell, cx).as_ref(),
        Some(key),
        "the reader shows it"
    );
    assert_eq!(revealing, None, "the reveal has settled");
    let viewport = list.read_with(cx, |list, _| list.viewport());
    let bounds = cx
        .debug_bounds(Box::leak(format!("thread-row-{index}").into_boxed_str()))
        .unwrap_or_else(|| panic!("row {index} is drawn"));
    assert!(
        bounds.top() >= viewport.top() && bounds.bottom() <= viewport.bottom() + gpui::px(0.5),
        "row {index} ({bounds:?}) is inside the list ({viewport:?})"
    );
    if let Some(sticky) = cx.debug_bounds("day-header-sticky") {
        assert!(
            bounds.top() >= sticky.bottom() - gpui::px(0.5),
            "row {index} ({bounds:?}) is not under the sticky header ({sticky:?})"
        );
    }
    index
}

fn row_center_ratio(shell: &Entity<Shell>, index: usize, cx: &mut VisualTestContext) -> f32 {
    let viewport = list(shell, cx).read_with(cx, |list, _| list.viewport());
    let bounds = cx
        .debug_bounds(Box::leak(format!("thread-row-{index}").into_boxed_str()))
        .unwrap();
    (bounds.center().y - viewport.top()) / viewport.size.height
}

#[gpui::test]
fn opening_from_the_canvas_selects_the_row_and_scrolls_the_list_to_it(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(60);
    let (shell, cx) = open_with_canvas(&provider, cx);
    // The list is far from the top when the Canvas is opened.
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx)
    });
    keys(cx, "shift-g");
    let bottom = selected(&shell, cx);
    assert!(bottom > 40);
    shell.update_in(cx, |shell, window, cx| shell.open_canvas(true, window, cx));
    cx.run_until_parked();
    let view = shell.read_with(cx, |shell, _| shell.canvas().cloned().unwrap());
    let opened = Rc::new(Cell::new(false));
    let sink = opened.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &CanvasViewEvent, _| {
            if matches!(event, CanvasViewEvent::OpenThread(_)) {
                sink.set(true);
            }
        })
        .detach();
    });
    // Walk to the first conversation card and press enter.
    let embed = view.read_with(cx, |v, _| {
        v.doc()
            .unwrap()
            .blocks
            .iter()
            .position(|n| n.block.kind() == "thread_embed")
            .expect("the briefing has a conversation card")
    });
    let mut guard = 0;
    while view.read_with(cx, |v, _| v.cursor()) != embed && guard < 80 {
        let current = view.read_with(cx, |v, _| v.cursor());
        keys(cx, if embed > current { "j" } else { "k" });
        guard += 1;
    }
    let key = view.read_with(cx, |v, cx| {
        let accounts = AppState::mailbox(cx).read(cx).accounts().to_vec();
        match &v.cursor_block().unwrap().block {
            Block::ThreadEmbed { thread, .. } => {
                canvas::model::thread_key(thread, &accounts).unwrap()
            }
            _ => unreachable!(),
        }
    });
    let loads = count_reader_loads(&shell, cx);
    keys(cx, "enter");
    assert!(opened.get(), "the card asked to open its conversation");
    assert!(
        !shell.read_with(cx, |shell, _| shell.is_canvas_open()),
        "the list and reader are back"
    );
    let index = assert_revealed(&shell, &key, cx);
    assert_ne!(index, bottom);
    assert!(
        loads.get() <= 1,
        "the reader loaded it once ({} times)",
        loads.get()
    );
}

#[gpui::test]
fn opening_from_home_switches_from_an_empty_search_to_the_inbox(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(60);
    let (shell, cx) = open_with_canvas(&provider, cx);
    let mailbox = shell.read_with(cx, |shell, _| shell.mailbox().clone());
    mailbox.update(cx, |mailbox, cx| {
        mailbox.set_query(
            ThreadQuery::new(
                AccountScope::All,
                MailboxView::Search("subject:zzqqxxnothing".into()),
            ),
            cx,
        )
    });
    cx.run_until_parked();
    let home = shell.read_with(cx, |shell, cx| shell.reader().read(cx).home().clone());
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::Reader, window, cx)
    });
    cx.run_until_parked();
    keys(cx, "j");
    assert_eq!(
        home.read_with(cx, |home, cx| home.cursor(cx)),
        Some(HomeRow::Need(0))
    );
    let key = home.read_with(cx, |home, _| home.needs()[0].key.clone());
    let loads = count_reader_loads(&shell, cx);
    keys(cx, "enter");
    assert!(summary(&provider, &key).in_inbox());
    assert_eq!(query(&shell, cx), ThreadQuery::inbox(AccountScope::All));
    assert_revealed(&shell, &key, cx);
    assert_eq!(loads.get(), 1, "the reader loaded it once");
}

#[gpui::test]
fn a_conversation_beyond_the_loaded_pages_is_found_and_brought_to_the_middle(
    cx: &mut TestAppContext,
) {
    let provider = DemoProvider::with_size(2000);
    let (shell, cx) = open(&provider, cx);
    let inbox = ThreadQuery::inbox(AccountScope::All);
    let total = provider.count_threads(&inbox).unwrap() as usize;
    let far = total - 400;
    assert!(far > 4 * PAGE_SIZE, "{total} rows");
    let target = row_at(&provider, &inbox, far);
    let next = row_at(&provider, &inbox, far + 1);
    let loads = count_reader_loads(&shell, cx);

    open_from_outside(&shell, &target.key, cx);
    assert_eq!(query(&shell, cx), inbox, "the view is kept");
    let index = assert_revealed(&shell, &target.key, cx);
    assert_eq!(index, far);
    assert_eq!(loads.get(), 1, "the reader loaded it once");
    let pages = list(&shell, cx).read_with(cx, |list, _| list.loaded_pages());
    assert!(pages <= 3, "only the pages around it were read ({pages})");
    let ratio = row_center_ratio(&shell, index, cx);
    assert!(
        (0.3..0.7).contains(&ratio),
        "the row is in the middle ({ratio})"
    );

    // The keyboard goes on from it.
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx)
    });
    keys(cx, "j");
    assert_eq!(selected(&shell, cx), far + 1);
    assert_eq!(open_thread(&shell, cx), Some(next.key.clone()));
    keys(cx, "k k");
    assert_eq!(selected(&shell, cx), far - 1);
}

#[gpui::test]
fn a_row_just_above_the_top_scrolls_the_least_and_clears_the_sticky_header(
    cx: &mut TestAppContext,
) {
    let provider = DemoProvider::with_size(60);
    let (shell, cx) = open(&provider, cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx)
    });
    keys(cx, "shift-g");
    let top = list(&shell, cx).read_with(cx, |list, _| list.top_row());
    assert!(top > 5, "the list is scrolled ({top})");
    let inbox = ThreadQuery::inbox(AccountScope::All);
    let target = row_at(&provider, &inbox, top - 2);

    open_from_outside(&shell, &target.key, cx);
    let index = assert_revealed(&shell, &target.key, cx);
    assert_eq!(index, top - 2);
    let viewport = list(&shell, cx).read_with(cx, |list, _| list.viewport());
    let bounds = cx
        .debug_bounds(Box::leak(format!("thread-row-{index}").into_boxed_str()))
        .unwrap();
    assert!(
        bounds.top() - viewport.top() <= DAY_HEADER_HEIGHT * 2.,
        "a near row goes to the top, below the header ({bounds:?} in {viewport:?})"
    );
}

#[gpui::test]
fn an_archived_conversation_switches_to_its_label_or_all_mail(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(60);
    let (shell, cx) = open(&provider, cx);
    let inbox = ThreadQuery::inbox(AccountScope::All);
    let total = provider.count_threads(&inbox).unwrap() as usize;
    let rows = provider
        .list_threads(&inbox, &PageRequest::offset(0, total as u32))
        .unwrap()
        .threads;
    let user_label = |thread: &ThreadSummary| {
        let labels = provider.list_labels(thread.key.account_id).unwrap();
        labels
            .into_iter()
            .filter(|label| is_user_label(label) && thread.has_label(label.id.as_str()))
            .max_by_key(|label| label_depth(&label.name))
    };
    let labelled = rows
        .iter()
        .skip(10)
        .find(|thread| user_label(thread).is_some())
        .expect("a labelled conversation")
        .clone();
    let plain = rows
        .iter()
        .skip(10)
        .find(|thread| user_label(thread).is_none())
        .expect("a conversation without labels")
        .clone();
    let label = user_label(&labelled).unwrap();
    provider
        .apply(&MailAction::Archive {
            threads: vec![labelled.key.clone(), plain.key.clone()],
        })
        .unwrap();
    cx.run_until_parked();

    let loads = count_reader_loads(&shell, cx);
    open_from_outside(&shell, &labelled.key, cx);
    assert_eq!(
        query(&shell, cx),
        ThreadQuery::new(
            AccountScope::One(labelled.key.account_id),
            MailboxView::Label(label.id)
        ),
        "its most nested label"
    );
    assert_revealed(&shell, &labelled.key, cx);
    assert_eq!(loads.get(), 1, "the reader loaded it once");

    open_from_outside(&shell, &plain.key, cx);
    assert_eq!(
        query(&shell, cx).view,
        MailboxView::label(system_labels::ALL_MAIL),
        "no label: All Mail"
    );
    assert_revealed(&shell, &plain.key, cx);
    assert_eq!(loads.get(), 2, "once more for the second conversation");
}

#[gpui::test]
fn a_conversation_in_trash_shows_trash(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(60);
    let (shell, cx) = open(&provider, cx);
    let inbox = ThreadQuery::inbox(AccountScope::All);
    let target = row_at(&provider, &inbox, 12);
    provider
        .apply(&MailAction::Trash {
            threads: vec![target.key.clone()],
        })
        .unwrap();
    cx.run_until_parked();
    open_from_outside(&shell, &target.key, cx);
    assert_eq!(
        query(&shell, cx).view,
        MailboxView::label(system_labels::TRASH)
    );
    assert_revealed(&shell, &target.key, cx);
}

#[gpui::test]
fn a_deep_link_to_another_accounts_conversation_widens_the_scope(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(60);
    let (shell, cx) = open(&provider, cx);
    let accounts = provider.list_accounts().unwrap();
    assert!(accounts.len() > 1);
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx)
    });
    keys(cx, "cmd-2");
    let other = accounts[1].clone();
    let target = row_at(
        &provider,
        &ThreadQuery::inbox(AccountScope::One(other.id)),
        20,
    );
    let link = rumomail_core::deeplink::DeepLink::Thread {
        account: other.email.clone(),
        thread_id: target.key.thread_id.as_str().to_owned(),
    };
    shell.update_in(cx, |shell, window, cx| {
        shell.open_deep_link(link, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(query(&shell, cx), ThreadQuery::inbox(AccountScope::All));
    assert_revealed(&shell, &target.key, cx);
}

#[gpui::test]
fn a_search_result_never_switches_the_view(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(60);
    let (shell, cx) = open(&provider, cx);
    let inbox = ThreadQuery::inbox(AccountScope::All);
    let target = row_at(&provider, &inbox, 3);
    let search = ThreadQuery::new(
        AccountScope::All,
        MailboxView::Search("subject:zzqqxxnothing".into()),
    );
    let mailbox = shell.read_with(cx, |shell, _| shell.mailbox().clone());
    mailbox.update(cx, |mailbox, cx| mailbox.set_query(search.clone(), cx));
    cx.run_until_parked();
    let key = target.key.clone();
    cx.update(|window, cx| {
        rumomail_app::ui::command_palette::open_search_result(&mailbox, key, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(query(&shell, cx), search, "the results stay");
    assert_eq!(open_thread(&shell, cx), Some(target.key.clone()));

    // From the palette (anywhere else), the same conversation brings its
    // inbox back.
    let key = target.key.clone();
    cx.update(|window, cx| {
        rumomail_app::ui::command_palette::open_thread(&mailbox, key, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(query(&shell, cx), inbox);
    assert_revealed(&shell, &target.key, cx);
}
