//! In the reader, `j` / `k` go to the next / previous conversation (as in
//! Gmail) and the list cursor follows; the arrows and `space` still scroll
//! the conversation; text fields still take the letters.

mod support;
use gpui::{Entity, TestAppContext, VisualTestContext};
use rumomail_app::ui::shell::{Pane, Shell};
use rumomail_core::ThreadKey;
use support::{focused_pane, keys, open_shell, type_text};

fn state(
    shell: &Entity<Shell>,
    cx: &mut VisualTestContext,
) -> (usize, Option<ThreadKey>, Option<ThreadKey>) {
    shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        let index = list.selected_index();
        (
            index,
            list.row(index).map(|row| row.key.clone()),
            shell.mailbox().read(cx).open_thread().cloned(),
        )
    })
}

#[gpui::test]
fn j_and_k_in_the_reader_open_the_next_and_previous_conversation(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "j enter");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    let (at, cursor, open) = state(&shell, cx);
    assert_eq!(at, 1);
    assert_eq!(cursor, open);

    keys(cx, "j");
    let (at, cursor, open) = state(&shell, cx);
    assert_eq!(at, 2, "the list cursor follows");
    assert_eq!(open, cursor, "the reader shows the next conversation");
    assert_eq!(
        focused_pane(&shell, cx),
        Some(Pane::Reader),
        "still reading"
    );

    keys(cx, "k k");
    let (at, cursor, open) = state(&shell, cx);
    assert_eq!(at, 0);
    assert_eq!(open, cursor);
    // At the top, `k` stays.
    keys(cx, "k");
    assert_eq!(state(&shell, cx).0, 0);
}

#[gpui::test]
fn the_arrows_and_space_still_scroll_the_reader(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    cx.simulate_resize(gpui::size(gpui::px(1100.), gpui::px(420.)));
    keys(cx, "enter");
    let reader = shell.read_with(cx, |shell, _| shell.reader().clone());
    let open = state(&shell, cx).2;
    // Everything expanded, so there is something to scroll.
    keys(cx, "; g g");
    let top = |cx: &mut VisualTestContext| reader.read_with(cx, |reader, _| reader.scroll_top());
    let start = top(cx);
    keys(cx, "down");
    assert!(top(cx) > start, "down scrolls");
    keys(cx, "up");
    assert!((top(cx) - start).abs() < 1., "up scrolls back");
    keys(cx, "space");
    assert!(top(cx) > start, "space scrolls a page");
    assert_eq!(
        state(&shell, cx).2,
        open,
        "none of them changed conversation"
    );
}

#[gpui::test]
fn j_and_k_typed_in_the_inline_reply_are_text(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "enter");
    let before = state(&shell, cx);
    keys(cx, "shift-r");
    let reader = shell.read_with(cx, |shell, _| shell.reader().clone());
    assert!(reader.read_with(cx, |reader, _| reader.has_inline_reply()));
    type_text(cx, "jkjk");
    assert_eq!(state(&shell, cx), before, "the letters did not navigate");
    assert!(reader.read_with(cx, |reader, _| reader.has_inline_reply()));
}

#[gpui::test]
fn with_a_selection_j_moves_the_cursor_as_in_the_list(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "x j x");
    let checked = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).selection().to_vec()
    });
    assert_eq!(checked.len(), 2);
    keys(cx, "tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    keys(cx, "j");
    let (at, cursor, open) = state(&shell, cx);
    assert_eq!(at, 2);
    assert_eq!(open, cursor);
    let still = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).selection().to_vec()
    });
    assert_eq!(still, checked, "the selection is kept, as in the list");
}
