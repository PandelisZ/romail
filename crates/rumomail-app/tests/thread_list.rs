//! Window-level tests of the thread list, driven through GPUI's test harness
//! against the in-memory demo provider: display data, multi-select, the
//! label and move pickers, cursor behaviour when rows shift, the view cache
//! and the loading / empty / error states.

mod hang_guard;

use gpui::{Entity, TestAppContext, VisualTestContext};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::state::{AppState, Services};
use rumomail_app::ui::shell::{Pane, Shell};
use rumomail_app::ui::sidebar::{SideView, SidebarRow};
use rumomail_app::ui::thread_list::label_picker::PickerKind;
use rumomail_app::ui::thread_list::picker::Mark;
use rumomail_app::ui::thread_list::views::{AuxKind, MailViews};
use rumomail_app::ui::thread_list::{
    ListState, MAX_IDLE_PAGE_LOADS, MAX_PAGES, PAGE_SIZE, ThreadList, ThreadListEvent, ThreadSource,
};
use rumomail_core::labels::ReservedLabel;
use rumomail_core::mutation::MailAction;
use rumomail_core::mutation::{LabelDelta, Mutation, MutationState, PendingMutation};
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadPage, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{
    AccountId, DraftId, Error, LabelId, MutationId, SharedLabelId, ThreadKey, ThreadSummary,
    Timestamp, system_labels,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

fn open_with(
    provider: DemoProvider,
    cx: &mut TestAppContext,
) -> (Entity<Shell>, DemoProvider, &mut VisualTestContext) {
    // No window test may run for ever (T1).
    hang_guard::arm();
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
    keys(cx, "cmd-2");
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

/// A name no label has yet offers to create it, on the spot.
#[gpui::test]
fn the_label_picker_creates_the_label_typed(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let thread = cursor_thread(&shell, cx);
    keys(cx, "l");
    let picker = list(&shell, cx)
        .read_with(cx, |list, _| list.label_picker().cloned())
        .expect("`l` opens the picker");
    type_text(cx, "Taxes 2027");
    let visible = picker.read_with(cx, |picker, cx| picker.picker().read(cx).visible_titles());
    assert_eq!(visible, ["Create label “Taxes 2027”"]);
    keys(cx, "enter");
    let labels = provider.list_labels(thread.key.account_id).unwrap();
    let made = labels.iter().find(|label| label.name == "Taxes 2027");
    let made = made.expect("the label exists").id.clone();
    let has = |provider: &DemoProvider| summary(provider, &thread.key).has_label(made.as_str());
    assert!(has(&provider), "and is on the conversation");
    keys(cx, "z");
    assert!(!has(&provider), "`z` takes it off again");
}

/// A click reads the mail; the cursor keys only look.
#[gpui::test]
fn a_click_marks_the_conversation_read(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let unread: Vec<usize> = (1..8).filter(|ix| row(&shell, cx, *ix).unread).collect();
    let ix = unread[0];
    let key = row(&shell, cx, ix).key;
    keys(cx, &vec!["j"; ix].join(" "));
    assert!(summary(&provider, &key).unread, "`j` leaves it unread");
    let at = row_centre(cx, format!("thread-row-{ix}").leak());
    cx.simulate_click(at, gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(!summary(&provider, &key).unread);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

#[gpui::test]
fn the_label_picker_stays_open_with_cmd_enter_and_closes_with_escape(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "cmd-2");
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
    keys(cx, "cmd-2");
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
    keys(cx, "cmd-3");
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
    fn count(&self, query: &ThreadQuery) -> rumomail_core::Result<u64> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(Error::Config("the database is locked".into()));
        }
        self.store.count_threads(query)
    }
    fn page(
        &self,
        query: &ThreadQuery,
        request: &PageRequest,
    ) -> rumomail_core::Result<ThreadPage> {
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
    fn count(&self, _: &ThreadQuery) -> rumomail_core::Result<u64> {
        self.counts.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }
    fn page(&self, _: &ThreadQuery, _: &PageRequest) -> rumomail_core::Result<ThreadPage> {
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
    use rumomail_app::state::MailboxEvent;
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

// ---------------------------------------------------------------------------
// T1: no endless reload, and no test that runs for ever
// ---------------------------------------------------------------------------

/// A source that counts page reads.
struct CountingSource {
    store: Arc<dyn MailStore>,
    page_reads: AtomicUsize,
}

impl ThreadSource for CountingSource {
    fn count(&self, query: &ThreadQuery) -> rumomail_core::Result<u64> {
        self.store.count_threads(query)
    }
    fn page(
        &self,
        query: &ThreadQuery,
        request: &PageRequest,
    ) -> rumomail_core::Result<ThreadPage> {
        self.page_reads.fetch_add(1, Ordering::SeqCst);
        self.store.list_threads(query, request)
    }
}

/// The livelock behind a test that never returns is "a frame loads a page,
/// the page is dropped, the next frame loads it again". Whatever drops the
/// page, frames alone may reload it only a bounded number of times.
#[gpui::test]
fn a_page_that_keeps_vanishing_is_not_reloaded_for_ever(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_with(DemoProvider::with_size(200), cx);
    let list = list(&shell, cx);
    let source = Arc::new(CountingSource {
        store: provider.store(),
        page_reads: AtomicUsize::new(0),
    });
    list.update(cx, |list, cx| list.set_source(source.clone(), cx));
    cx.run_until_parked();
    assert_eq!(list.read_with(cx, |list, _| list.state()), ListState::Rows);
    let baseline = source.page_reads.load(Ordering::SeqCst);

    // Something keeps dropping the page on screen, with no user activity.
    for _ in 0..12 {
        list.update(cx, |list, cx| {
            list.forget_page(0, cx);
        });
        cx.run_until_parked();
    }
    let reads = source.page_reads.load(Ordering::SeqCst) - baseline;
    assert!(
        reads <= usize::from(MAX_IDLE_PAGE_LOADS),
        "{reads} reloads of a page nothing asked to change"
    );
    assert!(reads >= 1, "a dropped page does come back");
    // The pane says what happened instead of spinning.
    let error = list.read_with(cx, |list, _| list.error().map(ToString::to_string));
    assert!(
        error.is_some_and(|error| error.contains("kept restarting")),
        "the list reports the stopped reload"
    );

    // Moving the cursor is a reason to load again.
    keys(cx, "j");
    list.update(cx, |list, cx| list.retry(cx));
    cx.run_until_parked();
    list.read_with(cx, |list, _| {
        assert!(list.selected_thread().is_some(), "rows are back");
        assert_eq!(list.error(), None);
    });
}

#[test]
fn the_hang_guard_arms_a_test_and_lets_go_when_it_ends() {
    let (armed_tx, armed_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let test = std::thread::Builder::new()
        .name("a_window_test".into())
        .spawn(move || {
            hang_guard::arm_for(Duration::from_secs(3600));
            // Arming again restarts the clock, it does not add an entry.
            hang_guard::arm_for(Duration::from_secs(3600));
            let me = std::thread::current().id();
            armed_tx.send((me, hang_guard::is_armed(me))).unwrap();
            done_rx.recv().ok();
        })
        .unwrap();
    let (test_id, during) = armed_rx.recv().unwrap();
    assert!(during, "the test thread is watched");
    assert!(hang_guard::armed() >= 1);
    done_tx.send(()).unwrap();
    test.join().unwrap();
    // The entry goes away with the thread (other tests of this binary run
    // in parallel, so the count itself is not asserted on).
    assert!(
        !hang_guard::is_armed(test_id),
        "a finished test is not watched"
    );
}

// ---------------------------------------------------------------------------
// Snooze and mute
// ---------------------------------------------------------------------------

/// Activate a row of the sidebar's views section, then put the keyboard in
/// the list (as `tab` / `right` would).
fn show_view(shell: &Entity<Shell>, view: SideView, cx: &mut VisualTestContext) {
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let row = sidebar
        .read_with(cx, |sidebar, cx| {
            sidebar
                .rows(cx)
                .into_iter()
                .find(|row| matches!(row, SidebarRow::View { view: found, .. } if *found == view))
        })
        .expect("the sidebar has the row");
    sidebar.update(cx, |sidebar, cx| sidebar.activate(&row, cx));
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx);
    });
    cx.run_until_parked();
}

fn views(cx: &mut VisualTestContext) -> Entity<MailViews> {
    cx.update(|_, cx| MailViews::global(cx))
}

fn view_of(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> MailboxView {
    shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).query().view.clone()
    })
}

fn position_of(
    shell: &Entity<Shell>,
    cx: &mut VisualTestContext,
    key: &ThreadKey,
) -> Option<usize> {
    shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        (0..list.len()).find(|ix| list.row(*ix).is_some_and(|row| &row.key == key))
    })
}

#[gpui::test]
fn h_snoozes_with_a_preset_and_the_thread_comes_back_on_top_with_a_marker(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "j j");
    let thread = cursor_thread(&shell, cx);
    let before = inbox_count(&provider);

    keys(cx, "h");
    let picker = list(&shell, cx)
        .read_with(cx, |list, _| list.snooze_picker().cloned())
        .expect("h opens the snooze picker");
    let (titles, first) = picker.read_with(cx, |picker, _| {
        (
            picker
                .choices()
                .iter()
                .map(|choice| choice.title.clone())
                .collect::<Vec<_>>(),
            picker.choices()[0].wake_at,
        )
    });
    assert!(titles.contains(&"Tomorrow".to_owned()), "{titles:?}");
    // "Next week" is left out when it wakes with "Tomorrow" (a Sunday).
    assert!(titles.len() >= 3, "{titles:?}");
    assert!(first > Timestamp::now());
    // Mail keys do not reach the list while the picker is open.
    assert_eq!(inbox_count(&provider), before);

    keys(cx, "enter");
    assert!(
        list(&shell, cx).read_with(cx, |list, _| list.snooze_picker().is_none()),
        "choosing closes the picker"
    );
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    assert_eq!(inbox_count(&provider), before - 1, "it left the Inbox");
    assert_eq!(position_of(&shell, cx, &thread.key), None);
    let local = provider.thread_local(&thread.key).unwrap();
    assert_eq!(local.snoozed_until, Some(first));
    assert!(
        provider.has_reserved_label(thread.key.account_id, ReservedLabel::Snoozed),
        "the reserved label exists once something is snoozed"
    );
    assert!(
        toasts(&shell, cx)
            .iter()
            .any(|toast| toast.contains("nooze")),
        "{:?}",
        toasts(&shell, cx)
    );

    // `g z`: the Snoozed view lists it, with its wake time.
    keys(cx, "g z");
    assert_eq!(
        view_of(&shell, cx),
        MailboxView::Reserved(ReservedLabel::Snoozed)
    );
    let at = position_of(&shell, cx, &thread.key).expect("listed under Snoozed");
    let display = shell.read_with(cx, |shell, cx| {
        shell
            .thread_list()
            .read(cx)
            .row_display(at)
            .cloned()
            .unwrap()
    });
    assert!(display.snoozed.starts_with("until "), "{}", display.snoozed);

    // Its time comes: back in the Inbox, at the very top, marked.
    keys(cx, "g i");
    let woken = provider.wake_due_snoozes(Timestamp(first.as_millis() + 1));
    assert_eq!(woken, vec![thread.key.clone()]);
    cx.run_until_parked();
    assert_eq!(inbox_count(&provider), before);
    assert_eq!(position_of(&shell, cx, &thread.key), Some(0));
    let display = shell.read_with(cx, |shell, cx| {
        shell
            .thread_list()
            .read(cx)
            .row_display(0)
            .cloned()
            .unwrap()
    });
    assert!(display.resurfaced, "the row says why it is on top");
    assert!(display.snoozed.is_empty());
}

#[gpui::test]
fn a_typed_time_snoozes_until_exactly_then_and_shift_h_brings_it_back(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let thread = cursor_thread(&shell, cx);
    let before = inbox_count(&provider);
    keys(cx, "h");
    let picker = list(&shell, cx)
        .read_with(cx, |list, _| list.snooze_picker().cloned())
        .unwrap();
    let presets = picker.read_with(cx, |picker, _| picker.choices().len());

    // Nonsense offers nothing; enter does nothing.
    type_text(cx, "zzz");
    assert_eq!(
        picker.read_with(cx, |picker, _| picker.choices().len()),
        presets
    );
    keys(cx, "enter");
    assert_eq!(inbox_count(&provider), before);
    keys(cx, "backspace backspace backspace");

    let earliest = Timestamp::now().plus(Duration::from_secs(3 * 3600));
    type_text(cx, "in 3h");
    let typed = picker.read_with(cx, |picker, _| picker.choices().to_vec());
    assert_eq!(typed.len(), presets + 1, "the typed time is offered");
    let wake = typed.last().unwrap().wake_at;
    let latest = Timestamp::now().plus(Duration::from_secs(3 * 3600));
    assert!(wake >= earliest && wake <= latest, "three hours from now");
    keys(cx, "enter");
    assert_eq!(
        provider.thread_local(&thread.key).unwrap().snoozed_until,
        Some(wake)
    );
    assert_eq!(inbox_count(&provider), before - 1);

    // `shift-h` in the Snoozed view brings it back now.
    keys(cx, "g z");
    let at = position_of(&shell, cx, &thread.key).expect("listed under Snoozed");
    list(&shell, cx).update(cx, |list, cx| list.select(at, cx));
    cx.run_until_parked();
    keys(cx, "shift-h");
    assert_eq!(
        provider.thread_local(&thread.key).unwrap().snoozed_until,
        None
    );
    assert_eq!(inbox_count(&provider), before);
    assert_eq!(
        position_of(&shell, cx, &thread.key),
        None,
        "gone from Snoozed"
    );

    // Escape closes the picker without snoozing anything.
    keys(cx, "g i h");
    assert!(list(&shell, cx).read_with(cx, |list, _| list.snooze_picker().is_some()));
    keys(cx, "escape");
    assert!(list(&shell, cx).read_with(cx, |list, _| list.snooze_picker().is_none()));
    assert_eq!(inbox_count(&provider), before);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

#[gpui::test]
fn m_mutes_and_unmutes(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let thread = cursor_thread(&shell, cx);
    assert!(!provider.thread_local(&thread.key).unwrap().muted);
    keys(cx, "m");
    assert!(provider.thread_local(&thread.key).unwrap().muted);
    assert!(provider.has_reserved_label(thread.key.account_id, ReservedLabel::Muted));
    // A muted conversation is listed under All Mail, marked.
    keys(cx, "g a");
    let at = position_of(&shell, cx, &thread.key).expect("still in All Mail");
    let display = shell.read_with(cx, |shell, cx| {
        shell
            .thread_list()
            .read(cx)
            .row_display(at)
            .cloned()
            .unwrap()
    });
    assert!(display.muted);
    list(&shell, cx).update(cx, |list, cx| list.select(at, cx));
    cx.run_until_parked();
    keys(cx, "m");
    assert!(!provider.thread_local(&thread.key).unwrap().muted);
}

// ---------------------------------------------------------------------------
// Failed changes, the Outbox, Scheduled, Contacts
// ---------------------------------------------------------------------------

fn failed_entry(id: i64, thread: &ThreadSummary, error: &str) -> PendingMutation {
    PendingMutation {
        id: MutationId(id),
        account_id: thread.key.account_id,
        mutation: Mutation::ModifyThreads {
            thread_ids: vec![thread.key.thread_id.clone()],
            delta: LabelDelta {
                add: vec![LabelId::new(system_labels::STARRED)],
                remove: Vec::new(),
            },
        },
        state: MutationState::Failed,
        created_at: Timestamp::now(),
        attempts: 5,
        next_attempt_at: Timestamp::now(),
        last_error: Some(error.to_owned()),
        failure: None,
    }
}

#[gpui::test]
fn a_failed_change_marks_its_thread_and_alt_r_retries_it(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "j");
    let thread = cursor_thread(&shell, cx);
    let other = row(&shell, cx, 3);
    let views = views(cx);
    assert!(views.read_with(cx, |views, _| !views.has_failures()));

    provider.inject_outbox(failed_entry(9001, &thread, "The label no longer exists"));
    let mut waiting = failed_entry(9002, &other, "timeout");
    waiting.state = MutationState::Pending;
    waiting.next_attempt_at = Timestamp::now().plus(Duration::from_secs(60));
    provider.inject_outbox(waiting);
    cx.run_until_parked();

    views.read_with(cx, |views, _| {
        let (id, error) = views.failure(&thread.key).expect("the thread is marked");
        assert_eq!(id, MutationId(9001));
        assert_eq!(error.as_ref(), "The label no longer exists");
        assert!(!views.is_waiting(&thread.key));
        assert!(
            views.is_waiting(&other.key),
            "a retry in waiting is marked too"
        );
        assert_eq!(views.failure(&other.key), None);
        assert_eq!(views.failed_count(), 1);
    });
    // The sidebar's Outbox row counts both and raises the alarm.
    let outbox = shell.read_with(cx, |shell, cx| {
        shell
            .sidebar()
            .read(cx)
            .rows(cx)
            .into_iter()
            .find(|row| {
                matches!(
                    row,
                    SidebarRow::View {
                        view: SideView::Outbox,
                        ..
                    }
                )
            })
            .expect("the sidebar has an Outbox row")
    });
    assert!(
        matches!(
            outbox,
            SidebarRow::View {
                count: 2,
                alert: true,
                ..
            }
        ),
        "{outbox:?}"
    );

    // `alt-r` on the thread retries its change.
    keys(cx, "alt-r");
    assert_eq!(provider.retried_mutations(), vec![MutationId(9001)]);
    views.read_with(cx, |views, _| {
        assert_eq!(views.failure(&thread.key), None, "the mark is gone");
        assert!(views.is_waiting(&other.key));
    });
    // On a thread with nothing failed it says so and retries nothing.
    keys(cx, "alt-r");
    assert_eq!(provider.retried_mutations().len(), 1);
    assert!(
        toasts(&shell, cx)
            .iter()
            .any(|toast| toast.contains("No change")),
        "{:?}",
        toasts(&shell, cx)
    );
}

#[gpui::test]
fn the_outbox_view_lists_retries_and_discards(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let first = row(&shell, cx, 0);
    let second = row(&shell, cx, 1);
    provider.inject_outbox(failed_entry(9101, &first, "Quota exceeded"));
    provider.inject_outbox(failed_entry(9102, &second, "Quota exceeded"));
    cx.run_until_parked();
    let views = views(cx);
    let list = list(&shell, cx);
    let open_before = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).open_thread().cloned()
    });
    assert!(open_before.is_some());

    show_view(&shell, SideView::Outbox, cx);
    assert_eq!(
        list.read_with(cx, |list, _| list.aux_view()),
        Some(AuxKind::Outbox)
    );
    views.read_with(cx, |views, _| {
        let rows = views.outbox();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].subject.as_ref(), first.subject.trim());
        assert_eq!(rows[0].state.as_ref(), "Failed");
        assert_eq!(views.cursor(), 0);
    });
    // No conversation is "current" behind the Outbox: thread keys are inert.
    shell.read_with(cx, |shell, cx| {
        let mailbox = shell.mailbox().read(cx);
        assert_eq!(mailbox.open_thread(), None);
        assert!(mailbox.action_targets().is_empty());
    });
    let inbox = inbox_count(&provider);
    keys(cx, "e s x");
    assert_eq!(inbox_count(&provider), inbox, "e archives nothing here");
    assert!(selection(&shell, cx).is_empty());

    // j / k move, enter retries the failed entry under the cursor.
    keys(cx, "j");
    assert_eq!(views.read_with(cx, |views, _| views.cursor()), 1);
    keys(cx, "j");
    assert_eq!(
        views.read_with(cx, |views, _| views.cursor()),
        1,
        "stops at the end"
    );
    keys(cx, "enter");
    assert_eq!(provider.retried_mutations(), vec![MutationId(9102)]);
    views.read_with(cx, |views, _| {
        assert_eq!(views.outbox().len(), 1);
        assert_eq!(views.cursor(), 0, "the cursor stays on a row");
    });

    // `#` gives up on the other one.
    keys(cx, "#");
    assert!(views.read_with(cx, |views, _| views.outbox().is_empty()));
    assert_eq!(
        provider.retried_mutations().len(),
        1,
        "discarding is not a retry"
    );
    assert_eq!(
        inbox_count(&provider),
        inbox,
        "# trashes no conversation here"
    );

    // `g i` goes back to conversations even though the query never changed.
    keys(cx, "g i");
    assert_eq!(list.read_with(cx, |list, _| list.aux_view()), None);
    assert_eq!(list.read_with(cx, |list, _| list.state()), ListState::Rows);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    assert!(cursor_thread(&shell, cx).key == first.key || selected(&shell, cx) < 60);
}

#[gpui::test]
fn every_failed_change_can_be_retried_at_once(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    for (n, ix) in [0usize, 1, 2].into_iter().enumerate() {
        let thread = row(&shell, cx, ix);
        provider.inject_outbox(failed_entry(9200 + n as i64, &thread, "Server said no"));
    }
    cx.run_until_parked();
    let views = views(cx);
    assert_eq!(views.read_with(cx, |views, _| views.failed_count()), 3);
    views.update(cx, |views, cx| views.retry_all(cx));
    cx.run_until_parked();
    assert_eq!(provider.retried_mutations().len(), 3);
    assert_eq!(views.read_with(cx, |views, _| views.failed_count()), 0);
    assert!(
        toasts(&shell, cx)
            .iter()
            .any(|toast| toast.contains("Trying 3 changes again")),
        "{:?}",
        toasts(&shell, cx)
    );
}

#[gpui::test]
fn the_sidebar_opens_scheduled_and_enter_edits_while_hash_cancels(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let account = provider.list_accounts().unwrap()[0].id;
    let mut draft = rumomail_core::Draft::new(DraftId::new("local:scheduled-1"), account);
    draft.subject = "Quarterly numbers".into();
    draft.to = vec![rumomail_core::Address::new(
        "Priya Raman",
        "priya@example.com",
    )];
    draft.body = "Here are the\nnumbers for Q4.".into();
    let send_at = Timestamp::now().plus(Duration::from_secs(26 * 3600));
    provider.inject_scheduled(&draft, send_at);
    let mut later = rumomail_core::Draft::new(DraftId::new("local:scheduled-2"), account);
    later.subject = "Happy new year".into();
    provider.inject_scheduled(
        &later,
        Timestamp::now().plus(Duration::from_secs(300 * 3600)),
    );
    cx.run_until_parked();

    // Scheduled messages are not "in the outbox"; the sidebar counts them.
    let views = views(cx);
    views.read_with(cx, |views, _| {
        assert!(views.outbox().is_empty());
        assert_eq!(views.scheduled().len(), 2);
        assert_eq!(views.failed_count(), 0);
    });
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let scheduled_row = sidebar
        .read_with(cx, |sidebar, cx| {
            sidebar.rows(cx).into_iter().find(|row| {
                matches!(
                    row,
                    SidebarRow::View {
                        view: SideView::Scheduled,
                        ..
                    }
                )
            })
        })
        .expect("the sidebar has a Scheduled row");
    assert!(
        matches!(
            scheduled_row,
            SidebarRow::View {
                count: 2,
                alert: false,
                ..
            }
        ),
        "{scheduled_row:?}"
    );
    sidebar.update(cx, |sidebar, cx| sidebar.activate(&scheduled_row, cx));
    cx.run_until_parked();
    let list = list(&shell, cx);
    assert_eq!(
        list.read_with(cx, |list, _| list.aux_view()),
        Some(AuxKind::Scheduled)
    );
    views.read_with(cx, |views, _| {
        let rows = views.scheduled();
        assert_eq!(
            rows[0].subject.as_ref(),
            "Quarterly numbers",
            "soonest first"
        );
        assert!(rows[0].state.starts_with("Sends "), "{}", rows[0].state);
        // Who it goes to and how it starts, not "Send scheduled message".
        assert_eq!(
            rows[0].detail.as_ref(),
            "To Priya Raman — Here are the numbers for Q4."
        );
        assert_eq!(rows[1].detail.as_ref(), "No recipients");
    });

    // enter asks for the draft to be edited.
    let edits: Arc<parking_lot::Mutex<Vec<(AccountId, DraftId)>>> = Arc::default();
    let seen = edits.clone();
    let subscription = cx.update(|_, cx| {
        cx.subscribe(&list, move |_, event: &ThreadListEvent, _| {
            if let ThreadListEvent::EditScheduled { account, draft } = event {
                seen.lock().push((*account, draft.clone()));
            }
        })
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx);
    });
    keys(cx, "enter");
    assert_eq!(
        edits.lock().clone(),
        vec![(account, DraftId::new("local:scheduled-1"))]
    );
    drop(subscription);
    // The shell opens it in the composer, which takes it off the schedule
    // first (a message being edited must not leave by itself); the draft
    // stays a draft.
    assert_eq!(
        shell.read_with(cx, |shell, _| shell.overlay()),
        Some(rumomail_app::ui::shell::OverlayKind::Composer)
    );
    views.read_with(cx, |views, _| {
        let rows = views.scheduled();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].subject.as_ref(), "Happy new year");
    });
    assert!(
        provider
            .get_draft(account, &DraftId::new("local:scheduled-1"))
            .unwrap()
            .is_some(),
        "editing a scheduled message keeps the draft"
    );
    shell.update_in(cx, |shell, window, cx| {
        shell.close_overlay(window, cx);
        shell.focus_pane(Pane::ThreadList, window, cx);
    });
    cx.run_until_parked();

    // `#` cancels the other send; its draft stays a draft too.
    keys(cx, "#");
    views.read_with(cx, |views, _| assert!(views.scheduled().is_empty()));
    assert_eq!(
        provider
            .list_drafts(AccountScope::One(account))
            .unwrap()
            .iter()
            .filter(|draft| draft.subject == "Happy new year")
            .count(),
        1,
        "cancelling a scheduled send keeps the draft"
    );
    assert!(
        toasts(&shell, cx)
            .iter()
            .any(|toast| toast.contains("Send cancelled")),
        "{:?}",
        toasts(&shell, cx)
    );

    // Activating a mailbox in the sidebar leaves the view, also when it is
    // the mailbox the query already names.
    let inbox_row = sidebar
        .read_with(cx, |sidebar, cx| {
            sidebar.rows(cx).into_iter().find(
                |row| matches!(row, SidebarRow::Mailbox { id, .. } if *id == system_labels::INBOX),
            )
        })
        .unwrap();
    sidebar.update(cx, |sidebar, cx| sidebar.activate(&inbox_row, cx));
    cx.run_until_parked();
    assert_eq!(list.read_with(cx, |list, _| list.aux_view()), None);
}

#[gpui::test]
fn the_contacts_row_lists_contacts_and_enter_shows_their_conversations(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let list = list(&shell, cx);
    show_view(&shell, SideView::Contacts, cx);
    assert_eq!(
        list.read_with(cx, |list, _| list.aux_view()),
        Some(AuxKind::Contacts)
    );
    let views = views(cx);
    let contacts = views.read_with(cx, |views, _| views.contacts().to_vec());
    assert!(contacts.len() > 2, "{} contacts", contacts.len());
    // Ranked: the store's order is kept (the people list, CRM included).
    let expected = provider
        .list_crm(&rumomail_app::ui::thread_list::views::contacts_query(
            AccountScope::All,
        ))
        .unwrap();
    assert_eq!(contacts, expected);

    keys(cx, "j");
    let chosen = contacts[1].contact.clone();
    keys(cx, "enter");
    assert_eq!(list.read_with(cx, |list, _| list.aux_view()), None);
    assert_eq!(
        view_of(&shell, cx),
        MailboxView::Contact(chosen.email.clone())
    );
    let len = list.read_with(cx, |list, _| list.len());
    assert!(len > 0, "the contact has conversations");
    let expected = provider
        .count_threads(&ThreadQuery::new(
            AccountScope::All,
            MailboxView::Contact(chosen.email.clone()),
        ))
        .unwrap() as usize;
    assert_eq!(len, expected);

    // A18: while their mail is shown, Contacts stays the current sidebar
    // entry, and a breadcrumb leads back to the list.
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let current_views = |cx: &mut VisualTestContext| {
        sidebar.read_with(cx, |sidebar, cx| {
            sidebar
                .rows(cx)
                .into_iter()
                .filter(|row| sidebar.is_current(row, cx))
                .filter_map(|row| match row {
                    SidebarRow::View { view, .. } => Some(view),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(current_views(cx), vec![SideView::Contacts]);
    let crumb = cx
        .debug_bounds("list-breadcrumb-contacts")
        .expect("the breadcrumb is drawn");
    cx.simulate_click(crumb.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(
        list.read_with(cx, |list, _| list.aux_view()),
        Some(AuxKind::Contacts),
        "back on the contact list"
    );
    assert_eq!(current_views(cx), vec![SideView::Contacts]);
    assert!(cx.debug_bounds("list-breadcrumb-contacts").is_none());
}

/// A16: Waiting has its own sidebar entry after Snoozed; it shows the
/// Waiting view and is the current entry while that view is shown (also
/// when it was reached with `g w`).
#[gpui::test]
fn waiting_has_a_sidebar_entry_that_follows_the_view(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let views_in_order = sidebar.read_with(cx, |sidebar, cx| {
        sidebar
            .rows(cx)
            .into_iter()
            .filter_map(|row| match row {
                SidebarRow::View { view, .. } => Some(view),
                _ => None,
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(
        views_in_order,
        [
            SideView::Snoozed,
            SideView::Waiting,
            SideView::Scheduled,
            SideView::Outbox,
            SideView::Contacts
        ]
    );
    let waiting_is_current = |cx: &mut VisualTestContext| {
        sidebar.read_with(cx, |sidebar, cx| {
            sidebar.rows(cx).into_iter().any(|row| {
                matches!(
                    row,
                    SidebarRow::View {
                        view: SideView::Waiting,
                        ..
                    }
                ) && sidebar.is_current(&row, cx)
            })
        })
    };
    assert!(!waiting_is_current(cx));
    show_view(&shell, SideView::Waiting, cx);
    assert_eq!(view_of(&shell, cx), MailboxView::waiting());
    assert!(waiting_is_current(cx));
    keys(cx, "g i");
    assert!(!waiting_is_current(cx));
    keys(cx, "g w");
    assert!(matches!(view_of(&shell, cx), MailboxView::Waiting { .. }));
    assert!(waiting_is_current(cx), "`g w` highlights the entry too");
}

// ---------------------------------------------------------------------------
// A6: the row's context menu and hover actions
// ---------------------------------------------------------------------------

fn row_centre(cx: &mut VisualTestContext, selector: &'static str) -> gpui::Point<gpui::Pixels> {
    cx.run_until_parked();
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"))
        .center()
}

#[gpui::test]
fn a_right_click_opens_the_row_menu_and_choosing_an_item_acts_on_that_row(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let before = inbox_count(&provider);
    let target = row(&shell, cx, 2);
    let at = row_centre(cx, "thread-row-2");
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::none());
    cx.run_until_parked();
    let list = list(&shell, cx);
    let menu = list
        .read_with(cx, |list, _| list.row_menu().cloned())
        .expect("a right click opens the menu");
    let labels: Vec<String> = menu.read_with(cx, |menu, _| {
        menu.labels().iter().map(ToString::to_string).collect()
    });
    for wanted in [
        "Archive",
        "Move to Trash",
        "Snooze…",
        "Label…",
        "Move to…",
        "Star",
        "Mute",
        "Block Sender",
        "Unsubscribe…",
        "Copy Link",
    ] {
        assert!(labels.iter().any(|l| l == wanted), "{wanted} in {labels:?}");
    }
    assert!(labels.iter().any(|l| l.starts_with("Mark as")));
    // The menu acts on the row that was clicked.
    assert_eq!(selected(&shell, cx), 2);
    // Keyboard: the first item is Archive.
    keys(cx, "down");
    assert_eq!(
        menu.read_with(cx, |menu, _| menu.selected_label().map(|l| l.to_string())),
        Some("Archive".to_owned())
    );
    keys(cx, "enter");
    assert!(list.read_with(cx, |list, _| list.row_menu().is_none()));
    assert_eq!(inbox_count(&provider), before - 1);
    assert!(
        !summary(&provider, &target.key)
            .label_ids
            .iter()
            .any(|l| l.as_str() == rumomail_core::system_labels::INBOX)
    );
}

#[gpui::test]
fn the_row_menu_acts_on_the_selection_the_row_is_part_of(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let before = inbox_count(&provider);
    keys(cx, "x j x");
    assert_eq!(selection(&shell, cx).len(), 2);
    let at = row_centre(cx, "thread-row-1");
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::none());
    cx.run_until_parked();
    let list = list(&shell, cx);
    let menu = list
        .read_with(cx, |list, _| list.row_menu().cloned())
        .expect("a menu");
    assert!(
        menu.read_with(cx, |menu, _| menu
            .labels()
            .iter()
            .any(|l| l == "Copy Links")),
        "several conversations"
    );
    keys(cx, "down enter");
    assert_eq!(inbox_count(&provider), before - 2, "both were archived");

    // A row outside the selection: the menu is for that row alone.
    keys(cx, "x j x");
    assert_eq!(selection(&shell, cx).len(), 2);
    let at = row_centre(cx, "thread-row-5");
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(selection(&shell, cx).is_empty());
    assert_eq!(selected(&shell, cx), 5);
    keys(cx, "escape");
    assert!(list.read_with(cx, |list, _| list.row_menu().is_none()));
}

#[gpui::test]
fn hovering_a_row_shows_archive_snooze_and_star_in_place_of_the_time(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let target = row(&shell, cx, 3);
    let at = row_centre(cx, "thread-row-3");
    cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
    cx.run_until_parked();
    let list = list(&shell, cx);
    assert_eq!(list.read_with(cx, |list, _| list.hovered_row()), Some(3));
    // The star button stars that row.
    let star = row_centre(cx, "row-hover-star");
    let was = summary(&provider, &target.key).starred;
    cx.simulate_click(star, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(summary(&provider, &target.key).starred, !was);
    assert_eq!(selected(&shell, cx), 3);
    // Alignment rule: the buttons centre on the line the time was on.
    let archive = cx.debug_bounds("row-hover-archive").expect("archive");
    let snooze = cx.debug_bounds("row-hover-snooze").expect("snooze");
    assert!((archive.center().y - snooze.center().y).abs() < gpui::px(0.5));
}

// ---------------------------------------------------------------------------
// A19: unified-scope labels grouped by account; A6: the label menu
// ---------------------------------------------------------------------------

#[gpui::test]
fn all_accounts_groups_labels_under_their_account_with_unique_names(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let mailbox = shell.read_with(cx, |shell, _| shell.mailbox().clone());
    mailbox.update(cx, |mailbox, cx| mailbox.set_scope(AccountScope::All, cx));
    cx.run_until_parked();
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let rows = sidebar.read_with(cx, |sidebar, cx| sidebar.rows(cx));
    let groups: Vec<&SidebarRow> = rows
        .iter()
        .filter(|row| matches!(row, SidebarRow::AccountGroup { .. }))
        .collect();
    assert!(groups.len() >= 2, "one sub-header per account: {rows:#?}");
    let names: Vec<String> = rows
        .iter()
        .filter(|row| matches!(row, SidebarRow::Label { .. }))
        .map(|row| row.spoken(false).to_string())
        .collect();
    assert!(!names.is_empty());
    let unique: std::collections::HashSet<&String> = names.iter().collect();
    assert_eq!(
        unique.len(),
        names.len(),
        "every label is named apart: {names:#?}"
    );
    let accounts: Vec<String> = mailbox.read_with(cx, |mailbox, _| {
        mailbox
            .accounts()
            .iter()
            .map(|a| a.label().to_owned())
            .collect()
    });
    for name in &names {
        assert!(
            accounts
                .iter()
                .any(|account| name.contains(account.as_str())),
            "{name} says whose label it is"
        );
    }
    // Reserved labels are never listed (A12).
    assert!(!names.iter().any(|n| n.starts_with("Romail")), "{names:#?}");

    // Collapsing a group hides its labels; the sub-header says so.
    let first = groups[0].clone();
    let SidebarRow::AccountGroup { account, .. } = &first else {
        unreachable!()
    };
    let account = *account;
    sidebar.update(cx, |sidebar, cx| sidebar.activate(&first, cx));
    cx.run_until_parked();
    let rows = sidebar.read_with(cx, |sidebar, cx| sidebar.rows(cx));
    assert!(
        !rows
            .iter()
            .any(|row| matches!(row, SidebarRow::Label { account: a, .. } if *a == account)),
        "{rows:#?}"
    );
    let header = rows
        .iter()
        .find(|row| matches!(row, SidebarRow::AccountGroup { account: a, .. } if *a == account))
        .unwrap();
    assert!(header.spoken(false).contains("collapsed"));
}

#[gpui::test]
fn a_right_click_on_a_label_offers_rename_colour_mark_read_hide_and_delete(
    cx: &mut TestAppContext,
) {
    let (shell, _provider, cx) = open_shell(cx);
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let label = sidebar
        .read_with(cx, |sidebar, cx| {
            sidebar
                .rows(cx)
                .into_iter()
                .find(|row| matches!(row, SidebarRow::Label { .. }))
        })
        .expect("a label in the sidebar");
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_label_menu(
            &label,
            gpui::point(gpui::px(40.), gpui::px(300.)),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let menu = sidebar
        .read_with(cx, |sidebar, _| sidebar.label_menu().cloned())
        .expect("the menu is open");
    let labels: Vec<String> = menu.read_with(cx, |menu, _| {
        menu.labels().iter().map(ToString::to_string).collect()
    });
    let SidebarRow::Label { title, .. } = &label else {
        unreachable!()
    };
    assert_eq!(
        labels,
        [
            "Rename…".to_owned(),
            "Colour…".to_owned(),
            "Mark All as Read".to_owned(),
            format!("Hide \"{title}\""),
            "Customise Sidebar…".to_owned(),
            "Delete Label…".to_owned(),
        ]
    );
    keys(cx, "escape");
    assert!(sidebar.read_with(cx, |sidebar, _| sidebar.label_menu().is_none()));
}

/// A12: `Romail/Snoozed`, `Romail/Muted` and their `RumoMail` parent exist in
/// the account once something is snoozed and muted, and are still never
/// offered by the label picker, the move picker or the palette (labels
/// form and `#` mode). The Snoozed and Muted views keep their own entries.
#[gpui::test]
fn reserved_labels_are_never_offered_in_pickers_or_the_palette(cx: &mut TestAppContext) {
    use gpui::AppContext as _;
    use rumomail_app::ui::command_palette::CommandPalette;
    use rumomail_app::ui::components::ModalPlacement;
    use rumomail_app::ui::shell::OverlayKind;

    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "j j");
    let snoozed = cursor_thread(&shell, cx);
    keys(cx, "h");
    keys(cx, "enter");
    let muted = cursor_thread(&shell, cx);
    keys(cx, "m");
    let account = snoozed.key.account_id;
    assert!(provider.has_reserved_label(account, ReservedLabel::Snoozed));
    assert!(provider.has_reserved_label(muted.key.account_id, ReservedLabel::Muted));
    // The mailbox knows the reserved labels (so the checks below mean
    // something): they are in the account's label list.
    let known: Vec<String> = shell.read_with(cx, |shell, cx| {
        shell
            .mailbox()
            .read(cx)
            .labels(account)
            .iter()
            .map(|label| label.name.clone())
            .collect()
    });
    assert!(
        known
            .iter()
            .any(|name| ReservedLabel::is_reserved_name(name)),
        "{known:?}"
    );
    let reserved_title = |title: &str| {
        let lower = title.to_lowercase();
        lower == "romail"
            || lower.starts_with("romail/")
            || lower.contains("romail/snoozed")
            || lower.contains("romail/muted")
            || lower == "snoozed"
            || lower == "muted"
    };

    // The label and move pickers.
    for key in ["l", "v"] {
        keys(cx, key);
        let picker = list(&shell, cx)
            .read_with(cx, |list, _| list.label_picker().cloned())
            .unwrap_or_else(|| panic!("`{key}` opens a picker"));
        let rows = picker.read_with(cx, |picker, cx| picker.rows(cx));
        assert!(rows.len() > 1, "{rows:?}");
        assert!(
            !rows.iter().any(|(title, _)| reserved_title(title)),
            "`{key}` offers a reserved label: {rows:?}"
        );
        // Filtering for it finds nothing either.
        type_text(cx, "rumomail");
        let visible = picker.read_with(cx, |picker, cx| picker.picker().read(cx).visible_titles());
        assert!(
            !visible.iter().any(|title| reserved_title(title)),
            "{visible:?}"
        );
        keys(cx, "escape");
        assert!(list(&shell, cx).read_with(cx, |list, _| list.label_picker().is_none()));
    }

    // The palette's labels form and its `#` mode.
    for labels_only in [true, false] {
        let palette = shell.update_in(cx, |shell, window, cx| {
            let view = cx.new(|cx| {
                if labels_only {
                    CommandPalette::labels(window, cx)
                } else {
                    CommandPalette::new(window, cx)
                }
            });
            shell.open_overlay(
                OverlayKind::CommandPalette,
                ModalPlacement::Top,
                view.clone(),
                window,
                cx,
            );
            view
        });
        cx.run_until_parked();
        let all = palette.read_with(cx, |palette, _| palette.visible_titles());
        assert!(!all.iter().any(|title| reserved_title(title)), "{all:?}");
        if !labels_only {
            type_text(cx, "#");
        }
        type_text(cx, "rumomail");
        let found = palette.read_with(cx, |palette, _| palette.visible_titles());
        assert!(
            !found.iter().any(|title| reserved_title(title)),
            "{found:?}"
        );
        keys(cx, "escape");
    }
}

/// The centre line of a drawn element, if it was drawn this frame.
fn centre_y(cx: &mut VisualTestContext, selector: String) -> Option<f32> {
    let selector: &'static str = Box::leak(selector.into_boxed_str());
    cx.debug_bounds(selector)
        .map(|bounds| f32::from(bounds.center().y))
}

/// Standing rule: in every row of controls icons, labels, key hints and
/// the text beside them share one centre line (within 0.5 pt). Checked on
/// the rows this pane owns, in light and dark: the sidebar rows (icon,
/// name, count), the status line (dot and text), the thread rows' first
/// line (sender and time, and the hover buttons that replace the time)
/// and the palette rows (icon, title, keys).
#[gpui::test]
fn list_sidebar_status_and_palette_rows_share_one_centre_line(cx: &mut TestAppContext) {
    use gpui::AppContext as _;
    use rumomail_app::ui::command_palette::CommandPalette;
    use rumomail_app::ui::components::ModalPlacement;
    use rumomail_app::ui::shell::OverlayKind;

    let (shell, _provider, cx) = open_shell(cx);
    let check = |cx: &mut VisualTestContext, what: &str, ids: &[String]| -> usize {
        let centres: Vec<(String, f32)> = ids
            .iter()
            .filter_map(|id| centre_y(cx, id.clone()).map(|y| (id.clone(), y)))
            .collect();
        if centres.len() < 2 {
            return 0;
        }
        let first = centres[0].1;
        for (id, y) in &centres {
            assert!(
                (y - first).abs() <= 0.5,
                "{what}: {id} is centred at {y}, {} at {first}",
                centres[0].0
            );
        }
        1
    };
    for dark in [true, false] {
        cx.update(|window, cx| {
            use rumomail_app::theme::Theme;
            Theme::install(if dark { Theme::dark() } else { Theme::light() }, cx);
            window.refresh();
        });
        cx.run_until_parked();

        // Sidebar rows.
        let mut rows = 0;
        for n in 0..40 {
            let base = format!("sidebar-row-{n}");
            rows += check(
                cx,
                "sidebar row",
                &[
                    format!("{base}-content"),
                    format!("{base}-leading"),
                    format!("{base}-trailing"),
                ],
            );
        }
        assert!(rows >= 5, "only {rows} sidebar rows were measured");

        // The status line.
        assert_eq!(
            check(
                cx,
                "status line",
                &[
                    "sidebar-status-text".to_owned(),
                    "sidebar-status-dot".to_owned()
                ],
            ),
            1,
            "the status line is drawn"
        );

        // Thread rows: sender and time on the first line.
        let mut threads = 0;
        for n in 0..12 {
            threads += check(
                cx,
                "thread row",
                &[
                    format!("thread-row-{n}-who"),
                    format!("thread-row-{n}-date"),
                ],
            );
        }
        assert!(threads >= 5, "only {threads} thread rows were measured");
    }

    // Hover buttons centre on the line the time was on.
    let at = row_centre(cx, "thread-row-2");
    cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        check(
            cx,
            "hover buttons",
            &[
                "thread-row-2-who".to_owned(),
                "row-hover-archive".to_owned(),
                "row-hover-snooze".to_owned(),
                "row-hover-star".to_owned(),
            ],
        ),
        1
    );

    // Palette rows.
    shell.update_in(cx, |shell, window, cx| {
        let view = cx.new(|cx| CommandPalette::new(window, cx));
        shell.open_overlay(
            OverlayKind::CommandPalette,
            ModalPlacement::Top,
            view,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let mut options = 0;
    for n in 0..12 {
        let base = format!("palette-row-{n}");
        options += check(
            cx,
            "palette row",
            &[
                format!("{base}-content"),
                format!("{base}-leading"),
                format!("{base}-trailing"),
            ],
        );
    }
    assert!(options >= 5, "only {options} palette rows were measured");
    keys(cx, "escape");
}

// ---------------------------------------------------------------------------
// Sender pictures in list rows
// ---------------------------------------------------------------------------

/// A resolver that remembers every lookup (address and slot), answering
/// from a [`StaticResolver`].
struct RecordingResolver {
    inner: Arc<rumomail_avatars::fake::StaticResolver>,
    asked: std::sync::Mutex<Vec<(String, rumomail_avatars::AvatarSlot)>>,
}

impl RecordingResolver {
    fn new(inner: Arc<rumomail_avatars::fake::StaticResolver>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            asked: Default::default(),
        })
    }
    /// Addresses looked up for list rows since the last call.
    fn take_list_rows(&self) -> Vec<String> {
        let mut asked = self.asked.lock().unwrap();
        let rows = asked
            .iter()
            .filter(|(_, slot)| *slot == rumomail_avatars::AvatarSlot::ListRow)
            .map(|(email, _)| email.clone())
            .collect();
        asked.clear();
        rows
    }
}

impl rumomail_avatars::AvatarResolver for RecordingResolver {
    fn lookup(
        &self,
        key: &rumomail_avatars::AvatarKey,
        slot: rumomail_avatars::AvatarSlot,
    ) -> rumomail_avatars::Lookup {
        self.asked.lock().unwrap().push((key.email.clone(), slot));
        self.inner.lookup(key, slot)
    }
    fn prefetch(&self, _keys: &[rumomail_avatars::AvatarKey]) {}
    fn subscribe(&self) -> rumomail_core::async_channel::Receiver<rumomail_avatars::AvatarEvent> {
        self.inner.subscribe()
    }
    fn set_config(&self, config: rumomail_core::config::AvatarConfig) {
        self.inner.set_config(config);
    }
    fn clear(&self) -> rumomail_core::Result<()> {
        self.inner.clear()
    }
}

fn install_resolver(resolver: Arc<RecordingResolver>, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        rumomail_app::ui::components::avatar::install(cx, resolver);
        window.refresh();
    });
    cx.run_until_parked();
}

fn textures(cx: &mut VisualTestContext) -> (u64, usize) {
    cx.update(|_, cx| {
        let store = cx.global::<rumomail_app::ui::components::avatar::AvatarStore>();
        (store.textures_created, store.texture_count())
    })
}

/// Let the resolver's own threads run and the foreground catch up.
fn pump_until(cx: &mut VisualTestContext, until: impl Fn(&mut VisualTestContext) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if until(cx) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "condition never became true"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn bounds(cx: &mut VisualTestContext, selector: String) -> Option<gpui::Bounds<gpui::Pixels>> {
    cx.debug_bounds(Box::leak(selector.into_boxed_str()))
}

/// The row's picture box: the list-row size, centred on the row like its
/// text, left of the sender's name.
fn assert_avatar_placed(cx: &mut VisualTestContext, ix: usize) -> gpui::Bounds<gpui::Pixels> {
    let avatar = bounds(cx, format!("thread-row-{ix}-avatar")).expect("the row draws a picture");
    let row = bounds(cx, format!("thread-row-{ix}")).expect("the row is drawn");
    let who = bounds(cx, format!("thread-row-{ix}-who")).expect("the sender is drawn");
    let size = gpui::px(rumomail_app::ui::thread_list::ROW_AVATAR_SIZE);
    assert_eq!((avatar.size.width, avatar.size.height), (size, size));
    let middle =
        |b: gpui::Bounds<gpui::Pixels>| f32::from(b.origin.y) + f32::from(b.size.height) / 2.;
    assert!(
        (middle(avatar) - middle(row)).abs() <= 1.,
        "row {ix}: the picture is centred on the row ({avatar:?} in {row:?})"
    );
    assert!(avatar.origin.x + avatar.size.width < who.origin.x);
    assert!(
        avatar.origin.y >= row.origin.y
            && avatar.origin.y + avatar.size.height <= row.origin.y + row.size.height
    );
    avatar
}

/// Without list pictures, the only list-row-sized lookups are the reader's
/// collapsed messages (senders of the conversation it shows).
fn assert_only_reader_asked(
    shell: &Entity<Shell>,
    provider: &DemoProvider,
    resolver: &RecordingResolver,
    cx: &mut VisualTestContext,
) {
    let open = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).open_thread().cloned()
    });
    let senders: Vec<String> = open
        .and_then(|key| provider.get_thread(&key).unwrap())
        .map(|thread| {
            thread
                .messages
                .iter()
                .map(|m| m.message.from.email.to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    for email in resolver.take_list_rows() {
        assert!(
            senders.contains(&email),
            "{email} was asked for by a list row"
        );
    }
}

#[gpui::test]
fn rows_show_the_senders_initials_until_a_picture_is_known(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    cx.executor().allow_parking();
    // A resolver that knows no pictures: every row keeps its initials.
    let resolver = RecordingResolver::new(rumomail_avatars::fake::StaticResolver::new(None));
    install_resolver(resolver.clone(), cx);
    let accounts = provider.list_accounts().unwrap();
    let list = list(&shell, cx);
    let shown = list.read_with(cx, |list, _| list.len().min(5));
    assert!(shown > 0);
    for ix in 0..shown {
        assert_avatar_placed(cx, ix);
        // The newest other sender of the conversation.
        let thread = row(&shell, cx, ix);
        let display = list.read_with(cx, |list, _| list.row_display(ix).unwrap().clone());
        let me = accounts
            .iter()
            .find(|a| a.id == thread.key.account_id)
            .map(|a| a.email.clone())
            .unwrap();
        let expected = thread
            .participants
            .iter()
            .rev()
            .find(|p| !p.same_mailbox(&me))
            .or(thread.participants.last())
            .unwrap();
        assert_eq!(display.avatar_email.as_ref(), expected.email);
        assert_eq!(display.avatar_name.as_ref(), expected.display());
    }
    // Looked up (from memory), nothing found, nothing turned into a texture.
    assert!(!resolver.take_list_rows().is_empty());
    assert_eq!(textures(cx), (0, 0));

    // Compact density has no pictures; neither has a list they are turned
    // off for. Row heights do not depend on them.
    use rumomail_app::ui::settings::prefs::{self, Density};
    cx.update(|_, cx| prefs::set_density(Density::Compact, cx));
    cx.run_until_parked();
    assert!(bounds(cx, "thread-row-0".into()).is_some());
    assert!(bounds(cx, "thread-row-0-avatar".into()).is_none());
    assert_only_reader_asked(&shell, &provider, &resolver, cx);
    cx.update(|_, cx| prefs::set_density(Density::Comfortable, cx));
    cx.run_until_parked();
    assert_avatar_placed(cx, 0);
    cx.update(|_, cx| {
        prefs::update_config(cx, |config| config.avatars.in_list = false);
    });
    cx.run_until_parked();
    resolver.take_list_rows();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(bounds(cx, "thread-row-0-avatar".into()).is_none());
    assert_only_reader_asked(&shell, &provider, &resolver, cx);
}

#[gpui::test]
fn a_resolved_picture_replaces_the_initials_without_moving_the_row(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    cx.executor().allow_parking();
    let list = list(&shell, cx);
    let email = list.read_with(cx, |list, _| {
        list.row_display(0).unwrap().avatar_email.to_string()
    });
    let inner = rumomail_avatars::fake::StaticResolver::new(Some(Duration::from_millis(30)));
    inner
        .insert(
            &email,
            rumomail_avatars::fake::portrait_svg(&email).as_bytes(),
            rumomail_avatars::Source::Gravatar,
        )
        .unwrap();
    let resolver = RecordingResolver::new(inner);
    install_resolver(resolver.clone(), cx);
    // First frame: pending, the initials are drawn at the final size.
    let before = assert_avatar_placed(cx, 0);
    let who_before = bounds(cx, "thread-row-0-who".into()).unwrap();
    assert!(resolver.take_list_rows().contains(&email.to_lowercase()));
    // The picture arrives: the list redraws with it, in the same box.
    pump_until(cx, |cx| textures(cx).0 >= 1);
    cx.run_until_parked();
    assert_eq!(
        assert_avatar_placed(cx, 0),
        before,
        "same box: nothing moves"
    );
    assert_eq!(bounds(cx, "thread-row-0-who".into()).unwrap(), who_before);
    // Later frames reuse the texture: no decoding per frame.
    let made = textures(cx).0;
    for _ in 0..5 {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
    assert_eq!(textures(cx).0, made, "each picture becomes a texture once");
}

/// Rows whose senders are all different people: `p{offset}@person.example`.
struct OnePersonPerRow {
    store: Arc<dyn MailStore>,
}

impl ThreadSource for OnePersonPerRow {
    fn count(&self, query: &ThreadQuery) -> rumomail_core::Result<u64> {
        self.store.count_threads(query)
    }
    fn page(
        &self,
        query: &ThreadQuery,
        request: &PageRequest,
    ) -> rumomail_core::Result<ThreadPage> {
        let mut page = self.store.list_threads(query, request)?;
        let first = match request.start {
            rumomail_core::query::PageStart::Offset(offset) => offset as usize,
            _ => 0,
        };
        for (n, thread) in page.threads.iter_mut().enumerate() {
            let ix = first + n;
            thread.participants = vec![rumomail_core::Address::new(
                format!("Person {ix}"),
                format!("p{ix}@person.example"),
            )];
        }
        Ok(page)
    }
}

/// Which rows asked for a picture (by the address their row stands for).
fn rows_asked(resolver: &RecordingResolver) -> std::collections::BTreeSet<usize> {
    resolver
        .take_list_rows()
        .iter()
        .filter_map(|email| {
            email
                .strip_prefix('p')?
                .strip_suffix("@person.example")?
                .parse()
                .ok()
        })
        .collect()
}

#[gpui::test]
fn only_rows_on_screen_ask_for_pictures(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_with(DemoProvider::with_size(500), cx);
    cx.executor().allow_parking();
    let list = list(&shell, cx);
    list.update(cx, |list, cx| {
        list.set_source(
            Arc::new(OnePersonPerRow {
                store: provider.store(),
            }),
            cx,
        );
    });
    cx.run_until_parked();
    let resolver = RecordingResolver::new(rumomail_avatars::fake::StaticResolver::new(None));
    install_resolver(resolver.clone(), cx);
    let total = list.read_with(cx, |list, _| list.len());
    assert!(total > 2 * PAGE_SIZE, "a list several pages long ({total})");

    // The top of the list: exactly the rows drawn, not the loaded page.
    let asked = rows_asked(&resolver);
    assert!(!asked.is_empty());
    for ix in &asked {
        assert!(
            bounds(cx, format!("thread-row-{ix}")).is_some(),
            "row {ix} asked for a picture without being drawn"
        );
    }
    let on_screen = asked.len();
    assert!(
        on_screen < PAGE_SIZE / 2,
        "{on_screen} rows asked: only the visible ones may"
    );
    assert_eq!(
        asked.iter().copied().max(),
        Some(on_screen - 1),
        "{asked:?}"
    );

    // Redrawing asks again only for what is on screen (memory lookups).
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert_eq!(rows_asked(&resolver), asked);

    // The end of the list: its rows, and not row 0, which the list still
    // lays out every frame to measure a row but never shows.
    keys(cx, "shift-g");
    // (The frame of the key press itself still showed the top.)
    rows_asked(&resolver);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let asked = rows_asked(&resolver);
    assert!(asked.contains(&(total - 1)), "{asked:?}");
    assert!(
        asked.iter().all(|ix| *ix + on_screen + 2 >= total),
        "only the last screen of rows asks: {asked:?}"
    );
    assert!(!asked.contains(&0));
}

#[gpui::test]
fn rows_the_user_alone_wrote_show_whom_they_went_to(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let account = provider.list_accounts().unwrap().remove(0);
    // A new conversation nobody has answered yet.
    let mut draft = rumomail_core::Draft::new(DraftId::new("list-avatar-sent"), account.id);
    draft.to = vec![rumomail_core::Address::new(
        "Priya Raman",
        "priya@person.example",
    )];
    draft.cc = vec![rumomail_core::Address::new("Kenji", "kenji@person.example")];
    draft.subject = "Nobody answered this yet".into();
    MailService::send_draft(&provider, &draft).unwrap();
    let mailbox = shell.read_with(cx, |shell, _| shell.mailbox().clone());
    cx.update(|_, cx| {
        rumomail_app::ui::thread_list::go_to_view(
            &mailbox,
            MailboxView::Label(LabelId::new(system_labels::SENT)),
            cx,
        )
    });
    cx.run_until_parked();
    let list = list(&shell, cx);
    let (who, name, email) = list.read_with(cx, |list, _| {
        let ix = (0..list.len().min(PAGE_SIZE))
            .find(|ix| list.row(*ix).is_some_and(|t| t.subject == draft.subject))
            .expect("the sent conversation is listed");
        let row = list.row_display(ix).unwrap();
        (
            row.who.to_string(),
            row.avatar_name.to_string(),
            row.avatar_email.to_string(),
        )
    });
    // The sender column says "me"; the picture is whom it went to.
    assert_eq!(who, "me");
    assert_eq!(
        (name.as_str(), email.as_str()),
        ("Priya Raman", "priya@person.example")
    );

    // Rows with another sender show that sender, never the user.
    let accounts = provider.list_accounts().unwrap();
    let rows: Vec<(ThreadSummary, String)> = list.read_with(cx, |list, _| {
        (0..list.len().min(PAGE_SIZE))
            .filter_map(|ix| {
                let avatar = list.row_display(ix)?.avatar_email.to_string();
                Some((list.row(ix)?.clone(), avatar))
            })
            .collect()
    });
    let mut answered = 0;
    for (thread, avatar) in &rows {
        let me = &accounts
            .iter()
            .find(|a| a.id == thread.key.account_id)
            .unwrap()
            .email;
        if thread.participants.iter().any(|p| !p.same_mailbox(me)) {
            answered += 1;
            assert!(!avatar.eq_ignore_ascii_case(me), "{}", thread.subject);
        }
    }
    assert!(answered > 0);
}

/// A18: the contact card's VIP, Block and Unblock. Block asks nothing: it
/// blocks the address in every account it appears in, moves its Inbox
/// conversations to Trash and offers Undo, which reverses both. The card
/// then says "Blocked" and offers Unblock, which removes the rule. VIP is a
/// toggle with a marker on the card and in the store.
#[gpui::test]
fn the_contact_card_blocks_with_undo_unblocks_and_toggles_vip(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let contacts = provider
        .list_contacts(&rumomail_core::contacts::ContactQuery::top(
            AccountScope::All,
            300,
        ))
        .unwrap();
    let inbox_of = |email: &str, accounts: &[AccountId]| {
        rumomail_core::service::inbox_threads_from(&provider, email, accounts).unwrap()
    };
    let chosen = contacts
        .iter()
        .filter(|c| !inbox_of(&c.email, &c.accounts).is_empty())
        .max_by_key(|c| (c.accounts.len(), inbox_of(&c.email, &c.accounts).len()))
        .expect("somebody with mail in the Inbox")
        .clone();
    let theirs = inbox_of(&chosen.email, &chosen.accounts);
    assert!(
        chosen.accounts.len() > 1,
        "a person who mailed several accounts"
    );
    let blocked_in = |provider: &DemoProvider| -> Vec<AccountId> {
        provider
            .list_blocked_senders(AccountScope::All)
            .unwrap()
            .into_iter()
            .filter(|b| b.email == chosen.email)
            .map(|b| b.account_id)
            .collect()
    };
    let in_inbox = |provider: &DemoProvider, key: &ThreadKey| {
        summary(provider, key)
            .label_ids
            .iter()
            .any(|l| l.as_str() == system_labels::INBOX)
    };
    let mailbox = shell.read_with(cx, |shell, _| shell.mailbox().clone());
    let email = chosen.email.clone();
    let name = chosen.display().to_owned();
    cx.update(|_, cx| {
        rumomail_app::ui::thread_list::views::open_contact(&mailbox, &email, Some(&name), cx)
    });
    cx.run_until_parked();
    let views = views(cx);
    let person = views.read_with(cx, |views, _| views.person().cloned());
    let person = person.expect("the card's person is loaded");
    assert_eq!(person.email, chosen.email);
    assert!(!person.is_blocked());
    let click = |cx: &mut VisualTestContext, selector: &'static str| {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is drawn"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    };

    // ---- VIP: on, marked, stored; off again ----
    assert!(cx.debug_bounds("contact-card-vip-marker").is_none());
    click(cx, "contact-card-vip-icon");
    assert_eq!(
        provider.list_vips().unwrap(),
        std::slice::from_ref(&chosen.email)
    );
    assert!(views.read_with(cx, |views, _| views.is_vip(&chosen.email)));
    assert!(
        cx.debug_bounds("contact-card-vip-marker").is_some(),
        "marked"
    );
    assert!(
        toasts(&shell, cx).iter().any(|t| t.contains("is a VIP")),
        "{:?}",
        toasts(&shell, cx)
    );
    click(cx, "contact-card-vip-icon");
    assert!(provider.list_vips().unwrap().is_empty());
    assert!(!views.read_with(cx, |views, _| views.is_vip(&chosen.email)));
    assert!(cx.debug_bounds("contact-card-vip-marker").is_none());

    // ---- Block: no question, every account, Inbox mail to Trash ----
    click(cx, "contact-card-block-icon");
    let reader_dialog = shell.read_with(cx, |shell, cx| {
        shell.reader().read(cx).choice_picker().is_some()
    });
    assert!(!reader_dialog, "no confirmation");
    let mut expected = chosen.accounts.clone();
    expected.sort();
    let mut got = blocked_in(&provider);
    got.sort();
    assert_eq!(got, expected, "blocked in each account they mailed");
    for key in &theirs {
        assert!(!in_inbox(&provider, key), "{key:?} left the Inbox");
        assert!(
            summary(&provider, key)
                .label_ids
                .iter()
                .any(|l| l.as_str() == system_labels::TRASH),
            "{key:?} is in Trash"
        );
    }
    let messages = toasts(&shell, cx);
    assert!(
        messages
            .iter()
            .any(|t| t.starts_with("Blocked") && t.contains("moved to Trash")),
        "{messages:?}"
    );
    assert!(views.read_with(cx, |views, _| {
        views.person().is_some_and(|p| p.is_blocked())
    }));
    assert!(cx.debug_bounds("contact-card-unblock-icon").is_some());
    assert!(cx.debug_bounds("contact-card-block-icon").is_none());

    // ---- Undo reverses both ----
    cx.dispatch_action(rumomail_app::keymap::Undo);
    cx.run_until_parked();
    assert!(blocked_in(&provider).is_empty(), "the rules are gone");
    for key in &theirs {
        assert!(in_inbox(&provider, key), "{key:?} is back in the Inbox");
    }
    assert!(views.read_with(cx, |views, _| {
        views.person().is_some_and(|p| !p.is_blocked())
    }));
    assert!(cx.debug_bounds("contact-card-block-icon").is_some());

    // ---- Block again, then Unblock removes the rule only ----
    click(cx, "contact-card-block-icon");
    assert!(!blocked_in(&provider).is_empty());
    click(cx, "contact-card-unblock-icon");
    assert!(blocked_in(&provider).is_empty());
    assert!(
        toasts(&shell, cx)
            .iter()
            .any(|t| t.starts_with("Unblocked")),
        "{:?}",
        toasts(&shell, cx)
    );
    for key in &theirs {
        assert!(
            !in_inbox(&provider, key),
            "unblocking does not restore mail"
        );
    }
}

/// A18: "VIP" in the palette acts on the person on screen: the contact
/// whose mail is listed, else the sender of the open conversation.
#[gpui::test]
fn the_palette_toggles_vip_for_the_person_on_screen(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let mailbox = shell.read_with(cx, |shell, _| shell.mailbox().clone());
    cx.update(|_, cx| {
        rumomail_app::ui::thread_list::views::open_contact(&mailbox, "Ada@Person.example", None, cx)
    });
    cx.run_until_parked();
    cx.dispatch_action(rumomail_app::keymap::ToggleVip);
    cx.run_until_parked();
    assert_eq!(provider.list_vips().unwrap(), ["ada@person.example"]);
    cx.dispatch_action(rumomail_app::keymap::ToggleVip);
    cx.run_until_parked();
    assert!(provider.list_vips().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Day sections
// ---------------------------------------------------------------------------

use rumomail_app::ui::thread_list::days::{self, DayGroup};

/// The shell, with the newest demo mail from around noon today. Relative to
/// the real time there would be none from "Today" just after midnight.
fn open_at_noon(
    threads_per_account: usize,
    cx: &mut TestAppContext,
) -> (Entity<Shell>, DemoProvider, &mut VisualTestContext) {
    let noon = chrono::Local::now()
        .date_naive()
        .and_hms_opt(12, 0, 0)
        .and_then(|noon| noon.and_local_timezone(chrono::Local).earliest())
        .expect("noon exists");
    let noon = Timestamp::from_millis(noon.timestamp_millis());
    open_with(DemoProvider::with_size_at(threads_per_account, noon), cx)
}

/// The headers the list draws over its loaded first rows, as `(row,
/// label)`.
fn day_headers(list: &Entity<ThreadList>, cx: &mut VisualTestContext) -> Vec<(usize, String)> {
    list.update(cx, |list, cx| {
        let rows = list.len().min(PAGE_SIZE);
        let starts: Vec<(usize, DayGroup)> = (0..rows)
            .filter_map(|ix| list.day_header(ix, cx).map(|group| (ix, group)))
            .collect();
        starts
            .into_iter()
            .map(|(ix, group)| (ix, list.day_label(group).to_string()))
            .collect()
    })
}

/// The headers agree with the rows: exactly where a row's section differs
/// from the one above it (computed afresh from the loaded rows).
fn assert_headers_match_rows(list: &Entity<ThreadList>, cx: &mut VisualTestContext) {
    let groups: Vec<DayGroup> = list.read_with(cx, |list, _| {
        (0..list.len().min(PAGE_SIZE))
            .map(|ix| {
                list.row_display(ix)
                    .and_then(|row| row.day)
                    .expect("loaded")
            })
            .collect()
    });
    let expected: Vec<(usize, String)> = days::section_starts(&groups)
        .into_iter()
        .map(|(ix, group)| (ix, group.label()))
        .collect();
    assert_eq!(day_headers(list, cx), expected);
}

#[gpui::test]
fn the_inbox_is_split_into_day_sections(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_at_noon(60, cx);
    let list = list(&shell, cx);
    let headers = day_headers(&list, cx);
    assert_eq!(
        headers.first(),
        Some(&(0, "Today".to_owned())),
        "{headers:?}"
    );
    assert!(
        headers.len() >= 3,
        "demo mail spans several days: {headers:?}"
    );
    assert!(headers.iter().any(|(_, label)| label == "Yesterday"));
    assert_headers_match_rows(&list, cx);
    // Drawn above their first row; the row keeps its own height.
    let row_height = cx.update(|_, cx| rumomail_app::theme::Theme::get(cx).row_height);
    for (ix, _) in headers.iter().take_while(|(ix, _)| *ix < 8) {
        let header = bounds(cx, format!("day-header-{ix}")).expect("the header is drawn");
        let row = bounds(cx, format!("thread-row-{ix}")).expect("the row is drawn");
        assert_eq!(header.bottom(), row.top(), "row {ix} sits under its header");
        assert_eq!(row.size.height, row_height);
    }
    // Rows inside a section have none.
    let inside = (1..8)
        .find(|ix| !headers.iter().any(|(at, _)| at == ix))
        .unwrap();
    assert!(bounds(cx, format!("day-header-{inside}")).is_none());
    // Nothing sticks at the top of an unscrolled list.
    assert!(bounds(cx, "day-header-sticky".into()).is_none());
}

#[gpui::test]
fn j_and_k_step_over_headers_and_indices_stay_the_threads(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_at_noon(60, cx);
    let list = list(&shell, cx);
    let (start, _) = day_headers(&list, cx)[1].clone();
    let above = row(&shell, cx, start - 1);
    let first = row(&shell, cx, start);
    list.update(cx, |list, cx| list.select(start - 1, cx));
    cx.run_until_parked();
    keys(cx, "j");
    assert_eq!(
        selected(&shell, cx),
        start,
        "one key, one row: never a header"
    );
    assert_eq!(cursor_thread(&shell, cx).key, first.key);
    let cursor = shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).cursor().cloned());
    assert_eq!(
        cursor,
        Some(first.key.clone()),
        "the mailbox cursor is the row"
    );
    keys(cx, "k");
    assert_eq!(cursor_thread(&shell, cx).key, above.key);

    // A click on a row under a header selects that row (scrolled to the
    // middle of the list first, clear of the status bar).
    list.update(cx, |list, cx| list.select(start + 8, cx));
    cx.run_until_parked();
    let at = bounds(cx, format!("thread-row-{start}")).unwrap().center();
    cx.simulate_click(at, gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(selected(&shell, cx), start);

    // A checked range across a section boundary holds exactly its rows.
    keys(cx, "k");
    keys(cx, "shift-j shift-j");
    let checked = selection(&shell, cx);
    let expected: Vec<ThreadKey> = (start - 1..=start + 1)
        .map(|ix| row(&shell, cx, ix).key)
        .collect();
    assert_eq!(checked.len(), 3);
    assert!(expected.iter().all(|key| checked.contains(key)));
    keys(cx, "escape");
}

#[gpui::test]
fn archiving_a_whole_section_takes_its_header_away(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_at_noon(60, cx);
    let list = list(&shell, cx);
    let headers = day_headers(&list, cx);
    let at = headers
        .iter()
        .position(|(_, label)| label == "Yesterday")
        .expect("demo mail from yesterday");
    let (start, _) = headers[at];
    let end = headers.get(at + 1).map(|(ix, _)| *ix).unwrap();
    let len_before = list.read_with(cx, |list, _| list.len());

    // Archive one row of it: the section stays, headers follow the rows.
    list.update(cx, |list, cx| list.select(start, cx));
    cx.run_until_parked();
    keys(cx, "e");
    cx.run_until_parked();
    assert_eq!(list.read_with(cx, |list, _| list.len()), len_before - 1);
    assert_headers_match_rows(&list, cx);
    let remaining = end - start - 1;
    if remaining > 0 {
        assert!(day_headers(&list, cx).iter().any(|(_, l)| l == "Yesterday"));
        // Archive the rest of the section at once.
        list.update(cx, |list, cx| list.select(start, cx));
        cx.run_until_parked();
        for _ in 1..remaining {
            keys(cx, "shift-j");
        }
        keys(cx, "e");
        cx.run_until_parked();
    }
    let headers = day_headers(&list, cx);
    assert!(
        !headers.iter().any(|(_, label)| label == "Yesterday"),
        "an emptied section has no header: {headers:?}"
    );
    assert_headers_match_rows(&list, cx);
    // Undo brings the rows and their header back.
    keys(cx, "z");
    cx.run_until_parked();
    if remaining > 0 {
        keys(cx, "z");
        cx.run_until_parked();
    }
    assert!(day_headers(&list, cx).iter().any(|(_, l)| l == "Yesterday"));
    assert_headers_match_rows(&list, cx);
}

#[gpui::test]
fn the_outbox_contacts_and_the_setting_have_no_headers(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_at_noon(60, cx);
    let list = list(&shell, cx);
    // An auxiliary view is not in date order of conversations.
    show_view(&shell, SideView::Contacts, cx);
    assert!(!list.update(cx, |list, cx| list.day_headers_shown(cx)));
    assert!(bounds(cx, "day-header-0".into()).is_none());
    show_view(&shell, SideView::Outbox, cx);
    assert!(!list.update(cx, |list, cx| list.day_headers_shown(cx)));
    keys(cx, "g i");
    assert!(bounds(cx, "day-header-0".into()).is_some());

    // Search results are in date order: they have headers.
    let word = row(&shell, cx, 0)
        .subject
        .split_whitespace()
        .max_by_key(|word| word.len())
        .unwrap()
        .to_owned();
    shell.update(cx, |shell, cx| {
        shell.mailbox().update(cx, |mailbox, cx| {
            mailbox.set_query(
                ThreadQuery::new(AccountScope::All, MailboxView::Search(word)),
                cx,
            );
        });
    });
    cx.run_until_parked();
    assert_eq!(
        day_headers(&list, cx).first(),
        Some(&(0, "Today".to_owned()))
    );
    keys(cx, "g i");

    // The setting turns them off, and the rows move up into their place.
    let row_top = bounds(cx, "thread-row-0".into()).unwrap().top();
    cx.update(|_, cx| {
        rumomail_app::ui::settings::prefs::update_config(cx, |config| {
            config.list.day_headers = false;
        });
    });
    cx.run_until_parked();
    assert!(day_headers(&list, cx).is_empty());
    assert!(bounds(cx, "day-header-0".into()).is_none());
    let moved = bounds(cx, "thread-row-0".into()).unwrap().top();
    assert_eq!(
        row_top - moved,
        rumomail_app::ui::thread_list::DAY_HEADER_HEIGHT
    );
    cx.update(|_, cx| {
        rumomail_app::ui::settings::prefs::update_config(cx, |config| {
            config.list.day_headers = true;
        });
    });
    cx.run_until_parked();
    assert_eq!(bounds(cx, "thread-row-0".into()).unwrap().top(), row_top);
}

#[gpui::test]
fn the_section_header_sticks_and_never_covers_the_cursor(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_at_noon(200, cx);
    let list = list(&shell, cx);
    // Down the list: the top row's section sticks at the top.
    list.update(cx, |list, cx| list.select(60, cx));
    cx.run_until_parked();
    let sticky = bounds(cx, "day-header-sticky".into()).expect("a sticky header");
    let cursor = bounds(cx, "thread-row-60".into()).expect("the cursor row is drawn");
    assert!(cursor.top() >= sticky.bottom());
    // Up with `k` until the cursor reaches the top of the list: each row
    // comes into view below the sticky header, not under it.
    for _ in 0..30 {
        keys(cx, "k");
        let ix = selected(&shell, cx);
        let row = bounds(cx, format!("thread-row-{ix}")).expect("the cursor row is drawn");
        if let Some(sticky) = bounds(cx, "day-header-sticky".into()) {
            assert!(
                row.top() >= sticky.bottom() - gpui::px(0.5),
                "row {ix} at {:?} is under the sticky header at {:?}",
                row.top(),
                sticky.bottom()
            );
        }
    }
    // The top again: only the first row's own header.
    keys(cx, "g g");
    assert!(bounds(cx, "day-header-sticky".into()).is_none());
    assert!(bounds(cx, "day-header-0".into()).is_some());
    // A new day re-files the rows without disturbing anything.
    list.update(cx, |list, cx| list.on_date_changed(cx));
    cx.run_until_parked();
    assert_headers_match_rows(&list, cx);
}

// ---------------------------------------------------------------------------
// Bulk actions on a day section (its header's buttons and menu)
// ---------------------------------------------------------------------------

use rumomail_app::ui::thread_list::day_actions::{self, DayAction, DaySection, HeaderSpot};

/// Every conversation of the list's view filed under `group`, read straight
/// from the store, newest first.
fn section_keys(
    shell: &Entity<Shell>,
    provider: &DemoProvider,
    group: DayGroup,
    cx: &mut VisualTestContext,
) -> Vec<ThreadKey> {
    let query = shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).query().clone());
    let now = Timestamp::now();
    let mut keys = Vec::new();
    let mut offset = 0u64;
    loop {
        let page = provider
            .list_threads(&query, &PageRequest::offset(offset, 500))
            .unwrap();
        if page.threads.is_empty() {
            break;
        }
        offset += page.threads.len() as u64;
        keys.extend(
            page.threads
                .into_iter()
                .filter(|t| DayGroup::of(t.sort_date(), now) == Some(group))
                .map(|t| t.key),
        );
    }
    keys
}

fn in_inbox(provider: &DemoProvider, key: &ThreadKey) -> bool {
    summary(provider, key)
        .label_ids
        .iter()
        .any(|l| l.as_str() == system_labels::INBOX)
}

/// Move the pointer over the header above row `ix`.
fn hover_header(cx: &mut VisualTestContext, ix: usize) {
    if bounds(cx, format!("day-header-{ix}")).is_none() {
        let shell = cx
            .update(|window, _| window.root::<Shell>().flatten())
            .unwrap();
        let list = list(&shell, cx);
        list.update(cx, |list, cx| list.select(ix, cx));
        cx.run_until_parked();
    }
    let at = bounds(cx, format!("day-header-{ix}"))
        .expect("the header is drawn")
        .center();
    cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
    cx.run_until_parked();
}

fn click(cx: &mut VisualTestContext, selector: String) {
    let at = bounds(cx, selector.clone())
        .unwrap_or_else(|| panic!("{selector} is drawn"))
        .center();
    cx.simulate_click(at, gpui::Modifiers::none());
    cx.run_until_parked();
}

#[gpui::test]
fn hovering_a_day_header_shows_its_buttons_in_its_own_height(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_at_noon(60, cx);
    let list = list(&shell, cx);
    let (yesterday, _) = day_headers(&list, cx)[1].clone();
    list.update(cx, |list, cx| list.select(yesterday, cx));
    cx.run_until_parked();
    // Calm until hovered.
    for name in ["select", "read", "archive", "more"] {
        assert!(bounds(cx, format!("day-{name}-0")).is_none());
        assert!(bounds(cx, format!("day-{name}-{yesterday}")).is_none());
    }
    let header_before = bounds(cx, format!("day-header-{yesterday}")).unwrap();
    hover_header(cx, yesterday);
    assert_eq!(
        list.read_with(cx, |list, _| list.hovered_header()),
        Some(HeaderSpot::Row(yesterday))
    );
    let header = bounds(cx, format!("day-header-{yesterday}")).unwrap();
    assert_eq!(header, header_before, "the header keeps its size and place");
    assert_eq!(
        header.size.height,
        rumomail_app::ui::thread_list::DAY_HEADER_HEIGHT
    );
    let mut centres = Vec::new();
    for name in ["select", "read", "archive", "more"] {
        let button = bounds(cx, format!("day-{name}-{yesterday}"))
            .unwrap_or_else(|| panic!("{name} is shown on hover"));
        assert!(button.top() >= header.top() && button.bottom() <= header.bottom());
        assert!(button.left() > header.center().x, "on the right");
        centres.push(button.center().y);
    }
    assert!(
        centres
            .windows(2)
            .all(|w| (w[0] - w[1]).abs() < gpui::px(0.5))
    );
    // Only the hovered header has them.
    assert!(bounds(cx, "day-archive-0".into()).is_none());
    // Over a row instead: gone.
    let at = bounds(cx, format!("thread-row-{yesterday}"))
        .unwrap()
        .center();
    cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(list.read_with(cx, |list, _| list.hovered_header()), None);
    assert!(bounds(cx, format!("day-archive-{yesterday}")).is_none());
}

#[gpui::test]
fn archive_all_archives_exactly_that_day_and_undo_brings_it_back(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_at_noon(60, cx);
    let list = list(&shell, cx);
    let headers = day_headers(&list, cx);
    let at = headers
        .iter()
        .position(|(_, label)| label == "Yesterday")
        .expect("demo mail from yesterday");
    let (start, _) = headers[at];
    let end = headers[at + 1].0;
    let day: Vec<ThreadKey> = (start..end).map(|ix| row(&shell, cx, ix).key).collect();
    assert_eq!(
        day,
        section_keys(&shell, &provider, DayGroup::Yesterday, cx)
    );
    let above = row(&shell, cx, start - 1).key;
    let below = row(&shell, cx, end).key;
    let before = inbox_count(&provider);

    hover_header(cx, start);
    click(cx, format!("day-archive-{start}"));
    assert_eq!(inbox_count(&provider), before - day.len());
    assert!(day.iter().all(|key| !in_inbox(&provider, key)));
    assert!(in_inbox(&provider, &above) && in_inbox(&provider, &below));
    assert!(selection(&shell, cx).is_empty(), "nothing is left checked");
    assert!(
        toasts(&shell, cx)
            .iter()
            .any(|t| t.contains(&format!("{} conversations", day.len()))),
        "{:?}",
        toasts(&shell, cx)
    );
    assert!(!day_headers(&list, cx).iter().any(|(_, l)| l == "Yesterday"));
    // One undo for the whole day.
    keys(cx, "z");
    assert_eq!(inbox_count(&provider), before);
    assert!(day.iter().all(|key| in_inbox(&provider, key)));
    assert_headers_match_rows(&list, cx);
}

#[gpui::test]
fn mark_all_read_reads_the_day_and_then_offers_unread(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_at_noon(60, cx);
    let list = list(&shell, cx);
    let end = day_headers(&list, cx)[1].0;
    let today: Vec<ThreadKey> = (0..end).map(|ix| row(&shell, cx, ix).key).collect();
    assert!(
        today.iter().any(|key| summary(&provider, key).unread),
        "demo mail has unread conversations today"
    );
    let next_day = row(&shell, cx, end).key;
    let next_unread = summary(&provider, &next_day).unread;
    hover_header(cx, 0);
    click(cx, "day-read-0".into());
    assert!(today.iter().all(|key| !summary(&provider, key).unread));
    assert_eq!(summary(&provider, &next_day).unread, next_unread);
    // All read now: the same button marks them unread.
    hover_header(cx, 0);
    click(cx, "day-read-0".into());
    assert!(today.iter().all(|key| summary(&provider, key).unread));
}

#[gpui::test]
fn a_right_click_on_a_day_header_opens_its_menu(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_at_noon(60, cx);
    let list = list(&shell, cx);
    let (start, _) = day_headers(&list, cx)[1].clone();
    list.update(cx, |list, cx| list.select(start, cx));
    cx.run_until_parked();
    let at = bounds(cx, format!("day-header-{start}")).unwrap().center();
    let cursor = selected(&shell, cx);
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::none());
    cx.run_until_parked();
    let menu = list
        .read_with(cx, |list, _| list.row_menu().cloned())
        .expect("a right click opens the header's menu");
    let labels: Vec<String> = menu.read_with(cx, |menu, _| {
        menu.labels().iter().map(ToString::to_string).collect()
    });
    for wanted in [
        "Select Conversations",
        "Archive",
        "Move to Trash",
        "Snooze…",
        "Label…",
        "Move to…",
        "Mark as Read",
        "Mark as Unread",
    ] {
        assert!(labels.iter().any(|l| l == wanted), "{wanted} in {labels:?}");
    }
    assert!(labels.iter().any(|l| l == "Star" || l == "Unstar"));
    // The cursor did not move; the header keeps its buttons while its menu
    // is open.
    assert_eq!(selected(&shell, cx), cursor);
    assert!(bounds(cx, format!("day-more-{start}")).is_some());
    // The first item checks the section's conversations.
    keys(cx, "down");
    assert_eq!(
        menu.read_with(cx, |menu, _| menu.selected_label().map(|l| l.to_string())),
        Some("Select Conversations".to_owned())
    );
    keys(cx, "enter");
    assert!(list.read_with(cx, |list, _| list.row_menu().is_none()));
    assert_eq!(
        selection(&shell, cx),
        section_keys(&shell, &provider, DayGroup::Yesterday, cx)
    );
    // Its header now shows the check as on; pressed again it unchecks.
    let check = bounds(cx, format!("day-select-{start}")).expect("still shown while checked");
    cx.simulate_click(check.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(selection(&shell, cx).is_empty());

    // "More" opens the same menu; Snooze… opens the picker for the day.
    hover_header(cx, start);
    click(cx, format!("day-more-{start}"));
    let menu = list
        .read_with(cx, |list, _| list.row_menu().cloned())
        .expect("the more button opens the menu");
    let snooze = menu.read_with(cx, |menu, _| {
        menu.labels().iter().position(|l| l == "Snooze…").unwrap()
    });
    for _ in 0..=snooze {
        keys(cx, "down");
    }
    keys(cx, "enter");
    assert!(list.read_with(cx, |list, _| list.snooze_picker().is_some()));
    assert_eq!(
        selection(&shell, cx),
        section_keys(&shell, &provider, DayGroup::Yesterday, cx)
    );
    keys(cx, "escape");
}

#[gpui::test]
fn the_sticky_header_acts_on_the_day_it_shows(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_at_noon(200, cx);
    let list = list(&shell, cx);
    list.update(cx, |list, cx| list.select(60, cx));
    cx.run_until_parked();
    let sticky = bounds(cx, "day-header-sticky".into()).expect("a sticky header");
    cx.simulate_mouse_move(sticky.center(), None, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        list.read_with(cx, |list, _| list.hovered_header()),
        Some(HeaderSpot::Sticky)
    );
    let section = list
        .update(cx, |list, cx| list.header_section(HeaderSpot::Sticky, cx))
        .expect("the sticky header stands for a section");
    let shown = list.read_with(cx, |list, _| {
        list.row_display(section.anchor).and_then(|row| row.day)
    });
    assert_eq!(shown, Some(section.group), "the top row's section");
    click(cx, "day-select-sticky".into());
    let expected = section_keys(&shell, &provider, section.group, cx);
    assert!(!expected.is_empty());
    assert_eq!(selection(&shell, cx), expected);
}

#[gpui::test]
fn a_day_reaching_past_the_loaded_pages_is_acted_on_whole(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_at_noon(600, cx);
    let list = list(&shell, cx);
    // A section that starts in the first page and goes on past it.
    let now = Timestamp::now();
    let query = shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).query().clone());
    let rows = provider
        .list_threads(&query, &PageRequest::offset(0, 500))
        .unwrap()
        .threads;
    let groups: Vec<DayGroup> = rows
        .iter()
        .map(|t| DayGroup::of(t.sort_date(), now).unwrap())
        .collect();
    let (start, group) = days::section_starts(&groups)
        .into_iter()
        .rev()
        .find(|(ix, group)| *ix < PAGE_SIZE && groups[PAGE_SIZE] == *group)
        .expect("a section crosses the first page's end");
    let expected = section_keys(&shell, &provider, group, cx);
    assert!(start + expected.len() > PAGE_SIZE);
    // Only the first page is in memory.
    list.update(cx, |list, cx| {
        for page in 1..MAX_PAGES {
            list.forget_page(page, cx);
        }
    });
    let list2 = list.clone();
    cx.update(|window, cx| {
        list2.update(cx, |list, cx| {
            list.act_on_section(
                DaySection {
                    anchor: start,
                    group,
                },
                DayAction::Select,
                window,
                cx,
            )
        })
    });
    cx.run_until_parked();
    assert_eq!(selection(&shell, cx), expected);

    // The store read on its own, from a row in the middle of the section.
    struct Store(DemoProvider);
    impl ThreadSource for Store {
        fn count(&self, query: &ThreadQuery) -> rumomail_core::Result<u64> {
            self.0.count_threads(query)
        }
        fn page(
            &self,
            query: &ThreadQuery,
            request: &PageRequest,
        ) -> rumomail_core::Result<ThreadPage> {
            self.0.list_threads(query, request)
        }
    }
    let source = Store(provider.clone());
    let middle = DaySection {
        anchor: start + expected.len() / 2,
        group,
    };
    let (read, truncated) = day_actions::read_section(&source, &query, middle, now, 5_000).unwrap();
    assert!(!truncated);
    assert_eq!(
        read.into_iter().map(|t| t.key).collect::<Vec<_>>(),
        expected
    );
    let (few, truncated) = day_actions::read_section(&source, &query, middle, now, 3).unwrap();
    assert!(truncated);
    assert_eq!(
        few.into_iter().map(|t| t.key).collect::<Vec<_>>(),
        expected[..3]
    );
}

#[gpui::test]
fn the_palette_selects_the_cursors_day(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_at_noon(60, cx);
    let list = list(&shell, cx);
    let (start, _) = day_headers(&list, cx)[1].clone();
    list.update(cx, |list, cx| list.select(start + 1, cx));
    cx.run_until_parked();
    keys(cx, "cmd-k");
    type_text(cx, "select day");
    keys(cx, "enter");
    assert_eq!(
        selection(&shell, cx),
        section_keys(&shell, &provider, DayGroup::Yesterday, cx)
    );
    // The checked day's header shows its buttons without the pointer.
    assert!(bounds(cx, format!("day-select-{start}")).is_some());
    keys(cx, "escape");
    assert!(bounds(cx, format!("day-select-{start}")).is_none());
}

#[gpui::test]
fn with_day_headers_off_there_are_no_day_actions(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_at_noon(60, cx);
    let list = list(&shell, cx);
    cx.update(|_, cx| {
        rumomail_app::ui::settings::prefs::update_config(cx, |config| {
            config.list.day_headers = false;
        });
    });
    cx.run_until_parked();
    assert!(
        list.update(cx, |list, cx| list.header_section(HeaderSpot::Row(0), cx))
            .is_none()
    );
    // The top of the list is a row now: hovering it shows the row's own
    // buttons, never a day's.
    let at = bounds(cx, "thread-row-0".into()).unwrap().center();
    cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(list.read_with(cx, |list, _| list.hovered_header()), None);
    for name in ["select", "read", "archive", "more"] {
        assert!(bounds(cx, format!("day-{name}-0")).is_none());
    }
    cx.update(|_, cx| {
        rumomail_app::ui::settings::prefs::update_config(cx, |config| {
            config.list.day_headers = true;
        });
    });
}

#[gpui::test]
fn an_alias_reads_me_in_the_list_and_the_mailbox(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    // A sender of the first row becomes one of the user's addresses (an
    // identity of the first account).
    let (account, sender, before) = shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        let thread = list.row(0).expect("loaded");
        let display = list.row_display(0).expect("prepared");
        (
            thread.key.account_id,
            thread.participants.last().expect("a sender").clone(),
            display.who.to_string(),
        )
    });
    assert!(!before.split(", ").any(|who| who == "me"), "{before}");
    let alias = rumomail_core::identity::Identity::manual(account, &sender.email, "Alias of mine");
    MailService::save_identity(&provider, &alias).unwrap();
    cx.run_until_parked();

    shell.read_with(cx, |shell, cx| {
        let mailbox = shell.mailbox().read(cx);
        assert!(mailbox.is_me(&sender.email.to_uppercase()));
        assert!(
            mailbox
                .identities_of(account)
                .any(|i| i.email == alias.email)
        );
        let who = shell
            .thread_list()
            .read(cx)
            .row_display(0)
            .unwrap()
            .who
            .to_string();
        assert!(
            who == "me" || who.starts_with("me") || who.ends_with("me"),
            "the alias reads \"me\": {who}"
        );
    });
}
