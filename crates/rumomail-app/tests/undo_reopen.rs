//! Undoing an action that took a conversation out of the list (archive,
//! Trash, a bulk or whole-day archive) puts the user back on it: the list
//! selects it and the reader shows it. Undoing a label or a star leaves the
//! cursor where it is.

mod support;
use gpui::{Entity, TestAppContext, VisualTestContext};
use rumomail_app::state::Mailbox;
use rumomail_app::ui::shell::Shell;
use rumomail_app::ui::thread_list::{PAGE_SIZE, ThreadList};
use rumomail_core::ThreadKey;
use rumomail_core::mutation::{LabelDelta, MailAction};
use support::{keys, open_shell};

fn list(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<ThreadList> {
    shell.read_with(cx, |shell, _| shell.thread_list().clone())
}

fn mailbox(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<Mailbox> {
    shell.read_with(cx, |shell, _| shell.mailbox().clone())
}

fn key_at(shell: &Entity<Shell>, cx: &mut VisualTestContext, index: usize) -> ThreadKey {
    shell.read_with(cx, |shell, cx| {
        shell
            .thread_list()
            .read(cx)
            .row(index)
            .map(|row| row.key.clone())
            .unwrap_or_else(|| panic!("row {index} is loaded"))
    })
}

/// The conversation under the list cursor and the one in the reader.
fn cursor_and_open(
    shell: &Entity<Shell>,
    cx: &mut VisualTestContext,
) -> (Option<ThreadKey>, Option<ThreadKey>) {
    shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        let cursor = list.row(list.selected_index()).map(|row| row.key.clone());
        (cursor, shell.mailbox().read(cx).open_thread().cloned())
    })
}

fn assert_back_on(shell: &Entity<Shell>, cx: &mut VisualTestContext, key: &ThreadKey) {
    let (cursor, open) = cursor_and_open(shell, cx);
    assert_eq!(cursor.as_ref(), Some(key), "the list cursor is back on it");
    assert_eq!(open.as_ref(), Some(key), "the reader shows it");
}

#[gpui::test]
fn archive_then_z_reopens_it(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "j j j enter");
    let archived = key_at(&shell, cx, 3);
    assert_eq!(cursor_and_open(&shell, cx).1.as_ref(), Some(&archived));
    keys(cx, "e");
    assert_ne!(cursor_and_open(&shell, cx).1.as_ref(), Some(&archived));
    keys(cx, "z");
    assert_back_on(&shell, cx, &archived);
    assert_eq!(key_at(&shell, cx, 3), archived, "back in its place");
}

#[gpui::test]
fn trash_then_cmd_z_reopens_it(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "j j");
    let trashed = key_at(&shell, cx, 2);
    keys(cx, "#");
    assert_ne!(cursor_and_open(&shell, cx).0.as_ref(), Some(&trashed));
    keys(cx, "cmd-z");
    assert_back_on(&shell, cx, &trashed);
}

#[gpui::test]
fn undo_reopens_it_after_the_user_moved_on(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "j j j j j");
    let archived = key_at(&shell, cx, 5);
    keys(cx, "e");
    // Elsewhere: back to the top, another conversation open in the reader.
    keys(cx, "k k k k k enter");
    let other = key_at(&shell, cx, 0);
    assert_eq!(cursor_and_open(&shell, cx).1, Some(other));
    keys(cx, "z");
    assert_back_on(&shell, cx, &archived);
}

#[gpui::test]
fn a_bulk_archive_undone_checks_them_again_and_opens_the_cursors(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    // Check rows 1, 2 and 3; the cursor ends on row 3.
    keys(cx, "j x j x j x");
    let checked: Vec<ThreadKey> = (1..=3).map(|ix| key_at(&shell, cx, ix)).collect();
    let mailbox = mailbox(&shell, cx);
    assert_eq!(
        mailbox.read_with(cx, |m, _| m.selection().to_vec()),
        checked
    );
    keys(cx, "e");
    assert!(mailbox.read_with(cx, |m, _| m.selection().is_empty()));
    keys(cx, "z");
    assert_eq!(
        mailbox.read_with(cx, |m, _| m.selection().to_vec()),
        checked,
        "the selection is back"
    );
    assert_back_on(&shell, cx, &checked[2]);
}

#[gpui::test]
fn a_whole_day_archived_and_undone_opens_the_one_at_the_cursor(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let list = list(&shell, cx);
    // Yesterday's section: its first row and the one after its last.
    let (start, end) = list.update(cx, |list, cx| {
        let starts: Vec<usize> = (0..list.len().min(PAGE_SIZE))
            .filter(|ix| list.day_header(*ix, cx).is_some())
            .collect();
        (starts[1], starts[2])
    });
    assert!(end - start >= 2, "a day of at least two conversations");
    let at_cursor = start + 1;
    let day: Vec<ThreadKey> = (start..end).map(|ix| key_at(&shell, cx, ix)).collect();
    let target = key_at(&shell, cx, at_cursor);
    list.update(cx, |list, cx| list.select(at_cursor, cx));
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.refresh();
        window.simulate_next_frame(cx);
    });
    let header = cx
        .debug_bounds(Box::leak(format!("day-header-{start}").into_boxed_str()))
        .expect("the day's header is drawn")
        .center();
    cx.simulate_mouse_move(header, None, gpui::Modifiers::none());
    cx.run_until_parked();
    let archive = cx
        .debug_bounds(Box::leak(format!("day-archive-{start}").into_boxed_str()))
        .expect("the day's archive button shows")
        .center();
    cx.simulate_click(archive, gpui::Modifiers::none());
    cx.run_until_parked();
    let gone = (0..list.read_with(cx, |l, _| l.len().min(PAGE_SIZE)))
        .map(|ix| key_at(&shell, cx, ix))
        .filter(|key| day.contains(key))
        .count();
    assert_eq!(gone, 0, "the whole day was archived");

    keys(cx, "z");
    assert_back_on(&shell, cx, &target);
    // Only that one: the day is not left checked.
    assert!(mailbox(&shell, cx).read_with(cx, |m, _| m.selection().is_empty()));
}

#[gpui::test]
fn undoing_a_label_or_a_star_keeps_the_cursor(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let first = key_at(&shell, cx, 0);
    let mailbox = mailbox(&shell, cx);
    // Label the first conversation (it stays in the Inbox), move on, undo.
    mailbox.update(cx, |mailbox, cx| {
        mailbox.dispatch(
            MailAction::ModifyLabels {
                threads: vec![first.clone()],
                delta: LabelDelta::new(&["STARRED"], &[]),
            },
            cx,
        )
    });
    cx.run_until_parked();
    keys(cx, "j j");
    let here = key_at(&shell, cx, 2);
    keys(cx, "z");
    assert_eq!(cursor_and_open(&shell, cx).0, Some(here.clone()));
    assert!(
        support::toasts(&shell, cx)
            .iter()
            .any(|t| t.starts_with("Undone")),
        "{:?}",
        support::toasts(&shell, cx)
    );

    // A star from the keyboard, the same.
    keys(cx, "s j");
    let next = key_at(&shell, cx, 3);
    keys(cx, "z");
    assert_eq!(cursor_and_open(&shell, cx).0, Some(next));
}

#[gpui::test]
fn a_late_restore_does_not_pull_the_cursor_back(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "j j");
    let archived = key_at(&shell, cx, 2);
    keys(cx, "e");
    // `z`, and before the undo has been applied the user opens another
    // conversation: the restore must not take the reader back.
    let other = key_at(&shell, cx, 6);
    mailbox(&shell, cx).update(cx, |mailbox, cx| {
        mailbox.undo(cx);
        mailbox.set_open_thread(Some(other.clone()), cx);
    });
    cx.run_until_parked();
    let (_, open) = cursor_and_open(&shell, cx);
    assert_eq!(open, Some(other), "the reader stays where the user went");
    // The undo itself still happened.
    assert!(
        (0..PAGE_SIZE.min(10)).any(|ix| key_at(&shell, cx, ix) == archived),
        "the conversation is back in the list"
    );
}

/// The cursor goes to the conversation after the ones archived, not past it.
#[gpui::test]
fn a_bulk_archive_moves_on_to_the_next_conversation(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let next = key_at(&shell, cx, 4);
    keys(cx, "j x j x j x");
    keys(cx, "e");
    assert_back_on(&shell, cx, &next);
}
