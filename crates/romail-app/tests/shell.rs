//! Window-level tests of the foundation shell, driven through GPUI's test
//! harness (no real window, deterministic executor).
//!
//! These prove the plumbing later UI work relies on: background loading
//! reaches the view, the default keymap is routed by focus and key context,
//! pane focus cycles, and single-letter shortcuts do not leak across panes.

use gpui::{TestAppContext, VisualTestContext};
use romail_app::app::{self, LaunchOptions};
use romail_app::ui::shell::{Pane, Shell};
use romail_app::ui::thread_list::ThreadListView;

fn open_shell(cx: &mut TestAppContext) -> (gpui::Entity<Shell>, &mut VisualTestContext) {
    cx.update(|cx| {
        app::init(
            &LaunchOptions {
                dark: Some(true),
                ..Default::default()
            },
            cx,
        )
    });
    let (shell, cx) = cx.add_window_view(Shell::new);
    // Let the background row generation finish and be applied.
    cx.run_until_parked();
    (shell, cx)
}

fn selected(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> usize {
    shell.read_with(cx, |shell, cx| {
        shell.thread_list().read(cx).selected_index()
    })
}

fn focused_pane(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> Option<Pane> {
    let shell = shell.clone();
    cx.update(|window, cx| shell.read(cx).focused_pane(window, cx))
}

#[gpui::test]
fn rows_load_off_the_ui_thread_and_the_list_starts_focused(cx: &mut TestAppContext) {
    cx.update(|cx| {
        app::init(
            &LaunchOptions {
                dark: Some(true),
                ..Default::default()
            },
            cx,
        )
    });
    let (shell, cx) = cx.add_window_view(Shell::new);

    // Rows are produced by a background task; once the executor has run they
    // are in the view.
    cx.run_until_parked();
    let (len, loading) = shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        (list.len(), list.is_loading())
    });
    assert_eq!(len, ThreadListView::PLACEHOLDER_ROWS);
    assert!(!loading);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    assert_eq!(selected(&shell, cx), 0);
}

#[gpui::test]
fn j_k_and_jump_keys_move_the_cursor(cx: &mut TestAppContext) {
    let (shell, cx) = open_shell(cx);

    cx.simulate_keystrokes("j j j k");
    assert_eq!(selected(&shell, cx), 2);

    cx.simulate_keystrokes("down down up");
    assert_eq!(selected(&shell, cx), 3);

    // `shift-g` jumps to the last row, `g g` (a two-key sequence) to the top.
    cx.simulate_keystrokes("shift-g");
    assert_eq!(selected(&shell, cx), ThreadListView::PLACEHOLDER_ROWS - 1);
    cx.simulate_keystrokes("j");
    assert_eq!(
        selected(&shell, cx),
        ThreadListView::PLACEHOLDER_ROWS - 1,
        "clamped at the end"
    );
    cx.simulate_keystrokes("g g");
    assert_eq!(selected(&shell, cx), 0);
    cx.simulate_keystrokes("k");
    assert_eq!(selected(&shell, cx), 0, "clamped at the top");

    // Paging moves by more than one row and stays in range.
    cx.simulate_keystrokes("space");
    let after_page = selected(&shell, cx);
    assert!(after_page > 1, "page down moved {after_page} rows");
    cx.simulate_keystrokes("shift-space");
    assert_eq!(selected(&shell, cx), 0);
}

#[gpui::test]
fn enter_opens_the_selected_row_in_the_reader(cx: &mut TestAppContext) {
    let (shell, cx) = open_shell(cx);
    assert!(shell.read_with(cx, |shell, _| shell.opened().is_none()));

    cx.simulate_keystrokes("j enter");
    let subject = shell.read_with(cx, |shell, _| shell.opened().map(|row| row.subject.clone()));
    assert_eq!(subject.as_deref(), Some("Re: Build is green again #2"));

    // `o` is an alias for enter.
    cx.simulate_keystrokes("j o");
    let subject = shell.read_with(cx, |shell, _| shell.opened().map(|row| row.subject.clone()));
    assert_eq!(subject.as_deref(), Some("Invoice for November #3"));
}

#[gpui::test]
fn tab_cycles_panes_and_keys_follow_focus(cx: &mut TestAppContext) {
    let (shell, cx) = open_shell(cx);

    cx.simulate_keystrokes("tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    cx.simulate_keystrokes("tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Sidebar));

    // With the sidebar focused, j/k move the sidebar selection, not the list.
    cx.simulate_keystrokes("j j k");
    assert_eq!(shell.read_with(cx, |shell, _| shell.sidebar_selected()), 1);
    assert_eq!(selected(&shell, cx), 0);

    cx.simulate_keystrokes("tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    cx.simulate_keystrokes("shift-tab shift-tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));

    // `u` and `escape` both return to the list from anywhere.
    cx.simulate_keystrokes("u");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    cx.simulate_keystrokes("tab escape");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // The list cursor is where we left it and still responds.
    cx.simulate_keystrokes("j");
    assert_eq!(selected(&shell, cx), 1);
}
