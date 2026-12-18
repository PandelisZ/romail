//! Window-level tests of the thread list, driven through GPUI's test harness
//! against the in-memory demo provider: display data, multi-select, the
//! label and move pickers, cursor behaviour when rows shift, the view cache
//! and the loading / empty / error states.

use gpui::{Entity, TestAppContext, VisualTestContext};
use romail_app::app::{self, LaunchOptions};
use romail_app::demo::{DemoAi, DemoProvider};
use romail_app::state::{AppState, Services};
use romail_app::ui::shell::{Pane, Shell};
use romail_app::ui::thread_list::label_picker::PickerKind;
use romail_app::ui::thread_list::picker::Mark;
use romail_app::ui::thread_list::{ListState, MAX_PAGES, PAGE_SIZE, ThreadList, ThreadSource};
use romail_core::mutation::MailAction;
use romail_core::query::{AccountScope, MailboxView, PageRequest, ThreadPage, ThreadQuery};
use romail_core::service::MailService;
use romail_core::store::MailStore;
use romail_core::{AccountId, Error, SharedLabelId, ThreadKey, ThreadSummary, system_labels};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn open_with(
    provider: DemoProvider,
    cx: &mut TestAppContext,
) -> (Entity<Shell>, DemoProvider, &mut VisualTestContext) {
    cx.update(|cx| {
        AppState::install(Services::from_demo(&provider, DemoAi::instant()), cx);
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
    (shell, provider, cx)
}

fn open_shell(cx: &mut TestAppContext) -> (Entity<Shell>, DemoProvider, &mut VisualTestContext) {
    open_with(DemoProvider::with_size(60), cx)
}

fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

/// Type text one key at a time, the way a keyboard would.
fn type_text(cx: &mut VisualTestContext, text: &str) {
    for ch in text.chars() {
        if ch == ' ' {
            cx.simulate_keystrokes("space");
        } else {
            cx.simulate_keystrokes(&ch.to_string());
        }
    }
    cx.run_until_parked();
}

fn list(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<ThreadList> {
    shell.read_with(cx, |shell, _| shell.thread_list().clone())
}

fn selected(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> usize {
    shell.read_with(cx, |shell, cx| {
        shell.thread_list().read(cx).selected_index()
    })
}

fn row(shell: &Entity<Shell>, cx: &mut VisualTestContext, index: usize) -> ThreadSummary {
    shell.read_with(cx, |shell, cx| {
        shell
            .thread_list()
            .read(cx)
            .row(index)
            .cloned()
            .unwrap_or_else(|| panic!("row {index} is loaded"))
    })
}

fn cursor_thread(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> ThreadSummary {
    let index = selected(shell, cx);
    row(shell, cx, index)
}

fn selection(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Vec<ThreadKey> {
    shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).selection().to_vec()
    })
}

fn focused_pane(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<Pane> {
    let shell = shell.clone();
    cx.update(|window, cx| shell.read(cx).focused_pane(window, cx))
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

fn inbox_count(provider: &DemoProvider) -> usize {
    provider
        .count_threads(&ThreadQuery::inbox(AccountScope::All))
        .unwrap() as usize
}

fn summary(provider: &DemoProvider, key: &ThreadKey) -> ThreadSummary {
    provider
        .get_thread_summaries(std::slice::from_ref(key))
        .unwrap()
        .remove(0)
}

/// Whether `thread` carries the Gmail label the shared label is linked to in
/// its account.
fn has_shared(provider: &DemoProvider, thread: &ThreadSummary, shared: SharedLabelId) -> bool {
    provider
        .list_shared_labels()
        .unwrap()
        .iter()
        .find(|s| s.id == shared)
        .and_then(|s| s.label_in(thread.key.account_id).cloned())
        .is_some_and(|label| thread.has_label(label.as_str()))
}

#[gpui::test]
fn rows_carry_precomputed_display_data(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let accounts = provider.list_accounts().unwrap();
    assert!(accounts.len() > 1);

    // Unified inbox: every loaded row has ready-made strings and shows whose
    // mail it is (alias + the account's tag colour).
    let len = shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).len());
    let aliases = shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        (0..len.min(PAGE_SIZE))
            .map(|index| {
                let thread = list.row(index).expect("loaded");
                let display = list.row_display(index).expect("prepared with the page");
                assert!(!display.who.is_empty());
                assert!(!display.subject.is_empty());
                assert!(!display.date.is_empty());
                assert!(!display.subject.contains('\n') && !display.snippet.contains('\n'));
                assert_eq!(display.unread, thread.unread);
                assert_eq!(display.starred, thread.starred);
                assert_eq!(display.has_attachments, thread.has_attachments);
                assert_eq!(display.count.is_empty(), thread.message_count <= 1);
                let (alias, _) = display.account.clone().expect("unified rows are tagged");
                (thread.key.account_id, alias.to_string())
            })
            .collect::<Vec<_>>()
    });
    for (account_id, alias) in &aliases {
        let account = accounts.iter().find(|a| a.id == *account_id).unwrap();
        assert_eq!(alias, account.tag());
    }

    // One account: the tag would repeat on every row, so it is left out.
    keys(cx, "cmd-1");
    shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        assert!(!list.is_empty());
        assert!(list.row_display(0).expect("loaded").account.is_none());
    });

    // Renaming the account's alias re-tags the rows without a reload.
    keys(cx, "cmd-0");
    let mut account = accounts[0].clone();
    account.alias = Some("Northwind".into());
    MailService::update_account(&provider, &account).unwrap();
    cx.run_until_parked();
    let retagged = shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        (0..list.len().min(PAGE_SIZE))
            .filter(|index| list.row(*index).unwrap().key.account_id == account.id)
            .map(|index| list.row_display(index).unwrap().account.clone().unwrap().0)
            .collect::<Vec<_>>()
    });
    assert!(!retagged.is_empty());
    assert!(retagged.iter().all(|tag| tag.as_ref() == "Northwind"));
}

#[gpui::test]
fn label_chips_follow_labels_and_shared_labels(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_with(DemoProvider::with_size(200), cx);
    let shared = provider.list_shared_labels().unwrap();
    let travel = shared.iter().find(|s| s.name == "Travel").expect("seeded");

    // In the unified inbox a thread carrying a linked label shows the shared
    // label's chip.
    let tagged = shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        (0..list.len().min(PAGE_SIZE)).find(|index| {
            let thread = list.row(*index).unwrap();
            travel
                .label_in(thread.key.account_id)
                .is_some_and(|label| thread.has_label(label.as_str()))
        })
    });
    let index = tagged.expect("some inbox thread carries the Travel label");
    let chips = shell.read_with(cx, |shell, cx| {
        let display = shell.thread_list().read(cx).row_display(index).unwrap();
        (display.chips.len() + usize::from(!display.more_chips.is_empty()) > 0).then(|| {
            display
                .chips
                .iter()
                .map(|chip| (chip.text.to_string(), chip.tooltip.to_string()))
                .collect::<Vec<_>>()
        })
    });
    let chips = chips.expect("the row shows label chips");
    // Travel is among the labels; when it fits it is drawn as the shared label.
    if let Some((_, tooltip)) = chips.iter().find(|(text, _)| text == "Travel") {
        assert_eq!(tooltip, "Shared label: Travel");
    }

    // In the shared label's own merged view the chip would be noise.
    shell.update(cx, |shell, cx| {
        shell
            .mailbox()
            .update(cx, |mailbox, cx| mailbox.go_to_shared_label(travel.id, cx));
    });
    cx.run_until_parked();
    shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        assert!(list.len() >= 2);
        let mut accounts = std::collections::HashSet::new();
        for index in 0..list.len().min(PAGE_SIZE) {
            let display = list.row_display(index).unwrap();
            assert!(
                display
                    .chips
                    .iter()
                    .all(|chip| chip.text.as_ref() != "Travel"),
                "row {index} repeats the viewed shared label"
            );
            // The merged list spans accounts and says whose each row is.
            assert!(display.account.is_some());
            accounts.insert(list.row(index).unwrap().key.account_id);
        }
        assert!(accounts.len() >= 2, "the merged view spans accounts");
    });
}

#[gpui::test]
fn shift_j_and_k_extend_and_shrink_the_checked_range(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let before = inbox_count(&provider);
    let rows: Vec<ThreadKey> = (0..6).map(|ix| row(&shell, cx, ix).key).collect();

    keys(cx, "j shift-j shift-j");
    assert_eq!(selected(&shell, cx), 3);
    assert_eq!(selection(&shell, cx), rows[1..=3].to_vec());

    // Going back shrinks the range instead of growing a second one.
    keys(cx, "shift-k");
    assert_eq!(selected(&shell, cx), 2);
    assert_eq!(selection(&shell, cx), rows[1..=2].to_vec());

    // Past the anchor the range flips to the other side.
    keys(cx, "shift-up shift-up");
    assert_eq!(selected(&shell, cx), 0);
    assert_eq!(selection(&shell, cx), rows[0..=1].to_vec());

    // A plain move keeps what is checked; `x` adds a single row to it, and a
    // new range builds on top of that.
    keys(cx, "j j j j x");
    assert_eq!(selected(&shell, cx), 4);
    assert_eq!(
        selection(&shell, cx),
        vec![rows[0].clone(), rows[1].clone(), rows[4].clone()]
    );
    keys(cx, "shift-down");
    assert_eq!(
        selection(&shell, cx),
        vec![
            rows[0].clone(),
            rows[1].clone(),
            rows[4].clone(),
            rows[5].clone()
        ]
    );

    // One key acts on all of them, one undo restores all of them.
    keys(cx, "e");
    assert_eq!(inbox_count(&provider), before - 4);
    assert!(selection(&shell, cx).is_empty());
    assert!(
        toasts(&shell, cx)
            .iter()
            .any(|toast| toast.contains("(4 conversations)"))
    );
    keys(cx, "z");
    assert_eq!(inbox_count(&provider), before);
}

#[gpui::test]
fn cmd_a_checks_the_whole_view_not_just_the_loaded_pages(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_with(DemoProvider::with_size(400), cx);
    let total = inbox_count(&provider);
    assert!(total > 3 * PAGE_SIZE, "need several pages, got {total}");
    let loaded = shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).loaded_pages());
    assert!(
        loaded * PAGE_SIZE < total,
        "only part of the view is loaded"
    );

    keys(cx, "cmd-a");
    let checked = selection(&shell, cx);
    assert_eq!(checked.len(), total);
    let distinct: std::collections::HashSet<_> = checked.iter().collect();
    assert_eq!(distinct.len(), total, "no thread is checked twice");
    // Checking everything did not pull the whole mailbox into the list.
    let after = shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).loaded_pages());
    assert_eq!(after, loaded);

    // Bulk action on everything, then undo.
    keys(cx, "shift-i");
    let unread = provider
        .count_threads(&ThreadQuery::new(
            AccountScope::All,
            MailboxView::Search("in:inbox is:unread".into()),
        ))
        .unwrap();
    assert_eq!(unread, 0, "every inbox thread was marked read");
    keys(cx, "z");
    cx.run_until_parked();

    // `cmd-a` twice: check all, then uncheck all.
    keys(cx, "cmd-a");
    assert_eq!(selection(&shell, cx).len(), total);
    keys(cx, "cmd-a");
    assert!(selection(&shell, cx).is_empty());

    // A view that fits one page needs no extra read.
    keys(cx, "g s");
    let starred = shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).len());
    assert!(starred > 0 && starred <= PAGE_SIZE, "{starred} starred");
    keys(cx, "cmd-a");
    assert_eq!(selection(&shell, cx).len(), starred);
}

#[gpui::test]
fn l_opens_the_label_picker_and_applies_a_shared_label(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let before = inbox_count(&provider);
    let thread = cursor_thread(&shell, cx);
    let travel = SharedLabelId(1);
    let had = has_shared(&provider, &thread, travel);

    keys(cx, "l");
    let picker = list(&shell, cx)
        .read_with(cx, |list, _| list.label_picker().cloned())
        .expect("`l` opens the picker");
    let (kind, targets, rows) = picker.read_with(cx, |picker, cx| {
        (picker.kind(), picker.targets().to_vec(), picker.rows(cx))
    });
    assert_eq!(kind, PickerKind::Label);
    assert_eq!(targets, vec![thread.key.clone()]);
    // Shared labels come first, with the thread's current state.
    assert_eq!(
        rows[0],
        (
            "Travel".to_owned(),
            if had { Mark::All } else { Mark::None }
        )
    );
    assert!(rows.len() > 1, "the account's own labels follow");
    // Focus is in the picker's text field, outside the mail panes.
    assert_eq!(focused_pane(&shell, cx), None);

    // Typing filters; letters are text here, not mail shortcuts (`e` would
    // archive, `#` would trash).
    type_text(cx, "trave");
    assert_eq!(inbox_count(&provider), before, "nothing was archived");
    let visible = picker.read_with(cx, |picker, cx| picker.picker().read(cx).visible_titles());
    assert_eq!(visible.first().map(String::as_str), Some("Travel"));
    assert!(
        visible
            .iter()
            .all(|title| title.to_lowercase().contains("trave"))
    );

    keys(cx, "enter");
    assert!(
        list(&shell, cx).read_with(cx, |list, _| list.label_picker().is_none()),
        "choosing closes the picker"
    );
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    let after = summary(&provider, &thread.key);
    assert_eq!(
        has_shared(&provider, &after, travel),
        !had,
        "the label was toggled"
    );
    assert_eq!(inbox_count(&provider), before, "labelling does not archive");

    // It went through the mailbox, so `z` undoes it.
    keys(cx, "z");
    let undone = summary(&provider, &thread.key);
    assert_eq!(has_shared(&provider, &undone, travel), had);
}

#[gpui::test]
fn the_label_picker_stays_open_with_cmd_enter_and_closes_with_escape(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "cmd-1");
    let account = AccountId(1);
    // Two rows checked: the picker acts on both.
    keys(cx, "x j x");
    let targets = selection(&shell, cx);
    assert_eq!(targets.len(), 2);
    let shared = provider.list_shared_labels().unwrap();
    let label = provider
        .list_labels(account)
        .unwrap()
        .into_iter()
        .find(|label| {
            !label.is_system()
                && !shared.iter().any(|s| s.links_label(account, &label.id))
                && targets
                    .iter()
                    .all(|key| !summary(&provider, key).has_label(label.id.as_str()))
                && label.name.chars().all(|c| c.is_ascii_alphanumeric())
        })
        .expect("a plain user label neither thread carries");

    keys(cx, "l");
    let picker = list(&shell, cx)
        .read_with(cx, |list, _| list.label_picker().cloned())
        .expect("picker");
    assert_eq!(
        picker.read_with(cx, |picker, _| picker.targets().to_vec()),
        targets
    );
    type_text(cx, &label.name.to_lowercase());
    let mark_of = |cx: &mut VisualTestContext| {
        picker.read_with(cx, |picker, cx| {
            picker
                .rows(cx)
                .into_iter()
                .find(|(title, _)| *title == label.name)
                .map(|(_, mark)| mark)
        })
    };
    assert_eq!(mark_of(cx), Some(Mark::None));

    // `cmd-enter` applies and keeps the picker open; the check column
    // follows the mail.
    keys(cx, "cmd-enter");
    assert!(list(&shell, cx).read_with(cx, |list, _| list.label_picker().is_some()));
    for key in &targets {
        assert!(summary(&provider, key).has_label(label.id.as_str()));
    }
    assert_eq!(mark_of(cx), Some(Mark::All));

    // Again: fully applied, so the same row now removes it.
    keys(cx, "cmd-enter");
    for key in &targets {
        assert!(!summary(&provider, key).has_label(label.id.as_str()));
    }
    assert_eq!(mark_of(cx), Some(Mark::None));

    keys(cx, "escape");
    assert!(list(&shell, cx).read_with(cx, |list, _| list.label_picker().is_none()));
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

#[gpui::test]
fn v_moves_the_thread_out_of_the_inbox_into_a_label(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "cmd-1");
    let account = AccountId(1);
    let query = ThreadQuery::inbox(AccountScope::One(account));
    let before = provider.count_threads(&query).unwrap();
    let thread = cursor_thread(&shell, cx);
    let shared = provider.list_shared_labels().unwrap();
    let label = provider
        .list_labels(account)
        .unwrap()
        .into_iter()
        .find(|label| {
            !label.is_system()
                && !shared.iter().any(|s| s.links_label(account, &label.id))
                && !thread.has_label(label.id.as_str())
                && label.name.chars().all(|c| c.is_ascii_alphanumeric())
        })
        .expect("a plain user label the thread does not carry");

    keys(cx, "v");
    let picker = list(&shell, cx)
        .read_with(cx, |list, _| list.label_picker().cloned())
        .expect("`v` opens the picker");
    let rows = picker.read_with(cx, |picker, cx| {
        assert_eq!(picker.kind(), PickerKind::Move);
        picker.rows(cx)
    });
    assert_eq!(rows.first().map(|(title, _)| title.as_str()), Some("Inbox"));
    assert_eq!(rows.last().map(|(title, _)| title.as_str()), Some("Spam"));
    assert!(rows.iter().all(|(_, mark)| *mark == Mark::Hidden));

    type_text(cx, &label.name.to_lowercase());
    keys(cx, "enter");
    let moved = summary(&provider, &thread.key);
    assert!(moved.has_label(label.id.as_str()));
    assert!(!moved.in_inbox());
    assert_eq!(provider.count_threads(&query).unwrap(), before - 1);
    // The list moved on to the next conversation.
    assert_ne!(cursor_thread(&shell, cx).key, thread.key);

    keys(cx, "z");
    let back = summary(&provider, &thread.key);
    assert!(back.in_inbox() && !back.has_label(label.id.as_str()));

    // Moving to Trash from the picker is the ordinary trash action.
    keys(cx, "v");
    type_text(cx, "trash");
    keys(cx, "enter");
    // Undo put the thread back under the cursor (row 0).
    let trashed = summary(&provider, &thread.key);
    assert!(trashed.has_label(system_labels::TRASH));
}

#[gpui::test]
fn the_cursor_follows_its_conversation_when_rows_shift(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let first = row(&shell, cx, 0);
    keys(cx, "j j j");
    let reading = cursor_thread(&shell, cx);
    assert_eq!(selected(&shell, cx), 3);

    // Something above the cursor leaves the list (another client archived
    // it): the cursor stays on the same conversation, one row up.
    let receipt = provider
        .apply(&MailAction::Archive {
            threads: vec![first.key.clone()],
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(selected(&shell, cx), 2);
    assert_eq!(cursor_thread(&shell, cx).key, reading.key);
    let open = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).open_thread().cloned()
    });
    assert_eq!(
        open,
        Some(reading.key.clone()),
        "the reader was not switched"
    );

    // New mail arrives above it: still the same conversation, one row down.
    provider.undo(&receipt).unwrap();
    cx.run_until_parked();
    assert_eq!(selected(&shell, cx), 3);
    assert_eq!(cursor_thread(&shell, cx).key, reading.key);

    // The cursor's own conversation goes away: the next one takes its place.
    let next = row(&shell, cx, 4);
    keys(cx, "e");
    assert_eq!(selected(&shell, cx), 3);
    assert_eq!(cursor_thread(&shell, cx).key, next.key);
}

#[gpui::test]
fn switching_mailboxes_restores_the_cursor_from_the_view_cache(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "j j j j j");
    let reading = cursor_thread(&shell, cx);

    keys(cx, "g s");
    assert_eq!(
        selected(&shell, cx),
        0,
        "a view seen for the first time starts at the top"
    );
    keys(cx, "j");
    let starred = cursor_thread(&shell, cx);

    keys(cx, "g i");
    assert_eq!(selected(&shell, cx), 5);
    assert_eq!(cursor_thread(&shell, cx).key, reading.key);
    let open = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).open_thread().cloned()
    });
    assert_eq!(open, Some(reading.key), "the reader shows the restored row");

    keys(cx, "g s");
    assert_eq!(cursor_thread(&shell, cx).key, starred.key);

    // Scope is part of the view: another account starts fresh.
    keys(cx, "cmd-2");
    assert_eq!(selected(&shell, cx), 0);
}

#[gpui::test]
fn scrolling_a_large_mailbox_keeps_a_bounded_number_of_pages(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_with(DemoProvider::with_size(2000), cx);
    let list = list(&shell, cx);
    let len = list.read_with(cx, |list, _| list.len());
    assert!(len > (MAX_PAGES + 4) * PAGE_SIZE, "{len} rows");
    for page in 0..len.div_ceil(PAGE_SIZE) {
        list.update(cx, |list, cx| list.select(page * PAGE_SIZE + 7, cx));
        cx.run_until_parked();
        let (loaded, row_loaded) = list.read_with(cx, |list, _| {
            (list.loaded_pages(), list.selected_thread().is_some())
        });
        assert!(loaded <= MAX_PAGES, "{loaded} pages in memory");
        assert!(row_loaded, "the cursor row of page {page} is loaded");
    }
    // Coming back to the top reloads what was dropped.
    keys(cx, "g g");
    assert_eq!(selected(&shell, cx), 0);
    assert!(list.read_with(cx, |list, _| list.selected_thread().is_some()));
}

/// A source that can be made to fail, and counts reads.
struct FlakySource {
    store: Arc<dyn MailStore>,
    failing: AtomicBool,
    page_reads: AtomicUsize,
}

impl ThreadSource for FlakySource {
    fn count(&self, query: &ThreadQuery) -> romail_core::Result<u64> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(Error::Config("the database is locked".into()));
        }
        self.store.count_threads(query)
    }
    fn page(&self, query: &ThreadQuery, request: &PageRequest) -> romail_core::Result<ThreadPage> {
        self.page_reads.fetch_add(1, Ordering::SeqCst);
        if self.failing.load(Ordering::SeqCst) {
            return Err(Error::Config("the database is locked".into()));
        }
        self.store.list_threads(query, request)
    }
}

#[gpui::test]
fn loading_errors_are_shown_and_can_be_retried(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let list = list(&shell, cx);
    let total = inbox_count(&provider);
    let source = Arc::new(FlakySource {
        store: provider.store(),
        failing: AtomicBool::new(true),
        page_reads: AtomicUsize::new(0),
    });

    // Nothing to show and the store fails: the error state, not a spinner
    // and not an empty mailbox.
    list.update(cx, |list, cx| list.set_source(source.clone(), cx));
    cx.run_until_parked();
    let state = list.read_with(cx, |list, _| list.state());
    assert!(
        matches!(&state, ListState::Error(message) if message.contains("locked")),
        "{state:?}"
    );
    // Drawing the error does not hammer the store with retries.
    let reads = source.page_reads.load(Ordering::SeqCst);
    cx.run_until_parked();
    keys(cx, "j k");
    assert_eq!(source.page_reads.load(Ordering::SeqCst), reads);

    // `enter` on the error retries; still failing.
    keys(cx, "enter");
    assert!(matches!(
        list.read_with(cx, |list, _| list.state()),
        ListState::Error(_)
    ));
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // The store recovers: retry shows the mailbox.
    source.failing.store(false, Ordering::SeqCst);
    keys(cx, "enter");
    list.read_with(cx, |list, _| {
        assert_eq!(list.state(), ListState::Rows);
        assert_eq!(list.len(), total);
        assert!(list.error().is_none());
        assert!(list.selected_thread().is_some());
    });

    // A refresh that fails keeps the rows on screen and says so.
    source.failing.store(true, Ordering::SeqCst);
    let first = row(&shell, cx, 0);
    provider
        .apply(&MailAction::SetStarred {
            threads: vec![first.key.clone()],
            starred: !first.starred,
        })
        .unwrap();
    cx.run_until_parked();
    list.read_with(cx, |list, _| {
        assert_eq!(list.state(), ListState::Rows, "stale rows stay visible");
        assert_eq!(list.len(), total);
        assert!(list.error().is_some_and(|error| error.contains("locked")));
        assert_eq!(
            list.row(0).map(|row| row.key.clone()),
            Some(first.key.clone())
        );
    });
    source.failing.store(false, Ordering::SeqCst);
    list.update(cx, |list, cx| list.retry(cx));
    cx.run_until_parked();
    list.read_with(cx, |list, _| {
        assert!(list.error().is_none());
        assert_eq!(list.row(0).map(|row| row.starred), Some(!first.starred));
    });
}

#[gpui::test]
fn empty_views_say_so(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let list = list(&shell, cx);
    shell.update(cx, |shell, cx| {
        shell
            .mailbox()
            .update(cx, |mailbox, cx| mailbox.search("zzzqqqxxnomatch", cx));
    });
    cx.run_until_parked();
    list.read_with(cx, |list, _| {
        assert_eq!(list.state(), ListState::Empty);
        assert!(list.is_empty() && !list.is_loading());
    });
    let open = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).open_thread().cloned()
    });
    assert_eq!(open, None, "nothing to preview");
    // Keys on an empty list do nothing harmful.
    keys(cx, "j k x enter shift-j cmd-a l");
    assert!(list.read_with(cx, |list, _| list.label_picker().is_none()));
    assert!(selection(&shell, cx).is_empty());

    // Escape leaves the search; the inbox comes back from the view cache.
    keys(cx, "escape");
    list.read_with(cx, |list, _| {
        assert_eq!(list.state(), ListState::Rows);
        assert!(list.selected_thread().is_some());
    });
}

/// A mailbox with nothing in it, counting how often it is read.
#[derive(Default)]
struct EmptySource {
    counts: AtomicUsize,
    page_reads: AtomicUsize,
}

impl ThreadSource for EmptySource {
    fn count(&self, _: &ThreadQuery) -> romail_core::Result<u64> {
        self.counts.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }
    fn page(&self, _: &ThreadQuery, _: &PageRequest) -> romail_core::Result<ThreadPage> {
        self.page_reads.fetch_add(1, Ordering::SeqCst);
        Ok(ThreadPage {
            threads: Vec::new(),
            next: None,
        })
    }
}

/// At start-up the accounts are loaded while the first page is being read.
/// That used to throw the read away and start over (the list was read twice
/// before anything was shown).
#[gpui::test]
fn accounts_arriving_during_the_first_read_do_not_restart_it(cx: &mut TestAppContext) {
    use romail_app::state::MailboxEvent;
    let (shell, _provider, cx) = open_shell(cx);
    let list = list(&shell, cx);
    let mailbox = cx.update(|_, cx| AppState::mailbox(cx));
    let source = Arc::new(EmptySource::default());

    list.update(cx, |list, cx| list.set_source(source.clone(), cx));
    // The read is in flight; the accounts arrive.
    mailbox.update(cx, |_, cx| cx.emit(MailboxEvent::AccountsChanged));
    cx.run_until_parked();
    assert_eq!(source.counts.load(Ordering::SeqCst), 1, "counted once");
    assert_eq!(source.page_reads.load(Ordering::SeqCst), 1, "read once");
    assert_eq!(list.read_with(cx, |list, _| list.state()), ListState::Empty);

    // Once the list is known to be empty, new accounts do reload it (the
    // first account is added from the empty onboarding state).
    mailbox.update(cx, |_, cx| cx.emit(MailboxEvent::AccountsChanged));
    cx.run_until_parked();
    assert_eq!(source.page_reads.load(Ordering::SeqCst), 2);
}
