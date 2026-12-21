//! Where action feedback appears: confirmations are one quiet line in the
//! status bar (never over the list or the reader), errors float at the
//! bottom left of the content, and Undo works from the line by click and
//! by `z`.

mod support;
use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, px, size};
use romail_app::ui::components::toast::{self, Toast};
use romail_app::ui::shell::Shell;
use std::time::Duration;
use support::{keys, toasts};

fn open(cx: &mut TestAppContext, width: f32) -> (gpui::Entity<Shell>, &mut VisualTestContext) {
    let (shell, _provider, cx) = support::open_shell(cx);
    cx.simulate_resize(size(px(width), px(900.)));
    cx.run_until_parked();
    (shell, cx)
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    cx.update(|window, cx| {
        window.refresh();
        window.simulate_next_frame(cx);
    });
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"))
}

fn list_len(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> usize {
    shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).len())
}

fn line(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> Option<String> {
    shell.read_with(cx, |shell, cx| {
        shell
            .toasts()
            .read(cx)
            .line_message()
            .map(|m| m.to_string())
    })
}

fn floating(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> Vec<String> {
    shell.read_with(cx, |shell, cx| {
        shell
            .toasts()
            .read(cx)
            .floating_messages()
            .iter()
            .map(ToString::to_string)
            .collect()
    })
}

fn inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    inner.left() >= outer.left()
        && inner.right() <= outer.right()
        && inner.top() >= outer.top()
        && inner.bottom() <= outer.bottom()
}

#[gpui::test]
fn an_archive_confirmation_is_a_line_in_the_status_bar(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx, 1440.);
    // Read a conversation, then archive it from the reader.
    keys(cx, "enter");
    keys(cx, "e");
    assert_eq!(line(&shell, cx).as_deref(), Some("Archived"));
    assert!(floating(&shell, cx).is_empty(), "nothing floats");

    let bar = bounds(cx, "statusbar");
    let reader = bounds(cx, "reader-header");
    let line = bounds(cx, "toast-line");
    assert!(inside(line, bar), "line {line:?} in the bar {bar:?}");
    // Below the reader (its body ends where the bar starts) and on the
    // left of the content, not centred over the text.
    assert!(line.top() >= reader.bottom() && line.top() >= bar.top());
    assert!(line.left() < bar.left() + px(40.), "on the left: {line:?}");
    let undo = bounds(cx, "toast-action");
    assert!(inside(undo, line));
    // The key hints keep the right of the bar while there is room.
    let hints = bounds(cx, "statusbar-hints");
    assert!(hints.size.width > px(100.) && hints.left() >= line.right());
}

#[gpui::test]
fn undo_works_from_the_line_by_click_and_by_z(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx, 1440.);
    let total = list_len(&shell, cx);

    // By click: the conversation comes back and the reader shows it.
    let archived = support::cursor_thread(&shell, cx).key;
    keys(cx, "e");
    assert_eq!(list_len(&shell, cx), total - 1);
    let undo = bounds(cx, "toast-action");
    cx.simulate_click(undo.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(list_len(&shell, cx), total, "undone by the link");
    let open = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).open_thread().cloned()
    });
    assert_eq!(open, Some(archived), "reopened");
    assert_eq!(toasts(&shell, cx), ["Undone: Archived"]);

    // By key.
    keys(cx, "e");
    assert_eq!(list_len(&shell, cx), total - 1);
    keys(cx, "z");
    assert_eq!(list_len(&shell, cx), total, "undone by z");
    assert_eq!(toasts(&shell, cx), ["Undone: Archived"]);
}

#[gpui::test]
fn a_second_action_replaces_the_first(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx, 1440.);
    keys(cx, "e");
    assert_eq!(toasts(&shell, cx), ["Archived"]);
    keys(cx, "#");
    let after = toasts(&shell, cx);
    assert_eq!(after.len(), 1, "one line, not a stack: {after:?}");
    assert_ne!(after[0], "Archived");
    assert_eq!(line(&shell, cx), Some(after[0].clone()));
}

#[gpui::test]
fn the_line_clears_on_timeout_and_on_the_next_action(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx, 1440.);
    keys(cx, "e");
    assert_eq!(line(&shell, cx).as_deref(), Some("Archived"));
    cx.executor()
        .advance_clock(Toast::DEFAULT_DURATION + Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(line(&shell, cx), None, "expired");
    assert!(
        cx.debug_bounds("toast-line").is_none() || {
            // Faded out by the next frame.
            cx.update(|window, cx| {
                window.refresh();
                window.simulate_next_frame(cx);
            });
            cx.debug_bounds("toast-line").is_none()
        }
    );

    // The next keystroke that does something clears it; z still undoes.
    let total = list_len(&shell, cx);
    keys(cx, "e");
    assert_eq!(line(&shell, cx).as_deref(), Some("Archived"));
    keys(cx, "j");
    assert_eq!(line(&shell, cx), None, "cleared by the next action");
    keys(cx, "z");
    assert_eq!(list_len(&shell, cx), total);
}

#[gpui::test]
fn errors_still_float_at_the_bottom_left_of_the_content(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx, 1440.);
    cx.update(|_, cx| {
        toast::show(Toast::error("A change could not be saved: offline"), cx);
    });
    cx.run_until_parked();
    assert_eq!(line(&shell, cx), None);
    assert_eq!(
        floating(&shell, cx),
        ["A change could not be saved: offline"]
    );
    let layer = bounds(cx, "toast-layer");
    let bar = bounds(cx, "statusbar");
    let sidebar = bounds(cx, "sidebar-column");
    assert!(layer.bottom() <= bar.top(), "above the bar: {layer:?}");
    assert!(layer.size.height > px(20.), "drawn: {layer:?}");
    assert!(
        layer.left() >= sidebar.right() && layer.left() < sidebar.right() + px(40.),
        "bottom left of the content, clear of the sidebar: {layer:?}"
    );

    // A confirmation does not push it out, and goes to the bar.
    keys(cx, "e");
    assert_eq!(line(&shell, cx).as_deref(), Some("Archived"));
    assert_eq!(floating(&shell, cx).len(), 1);
}

#[gpui::test]
fn a_dialog_over_the_bar_floats_the_line(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx, 1440.);
    keys(cx, "cmd-k");
    assert!(support::overlay(&shell, cx).is_some());
    cx.update(|_, cx| {
        toast::show(Toast::copied("Link copied"), cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.refresh();
        window.simulate_next_frame(cx);
    });
    assert_eq!(floating(&shell, cx), ["Link copied"]);
    assert!(cx.debug_bounds("toast-line").is_none());
}

fn long_line_in(width: f32, cx: &mut TestAppContext) {
    let (shell, cx) = open(cx, width);
    let long = "Labelled “Receipts and invoices from every vendor we have ever paid” \
                (24 conversations) and moved out of the Inbox";
    cx.update(|_, cx| {
        toast::show(Toast::new(long), cx);
    });
    cx.run_until_parked();
    assert_eq!(line(&shell, cx).as_deref(), Some(long));
    let bar = bounds(cx, "statusbar");
    let line = bounds(cx, "toast-line");
    assert!(
        inside(line, bar),
        "{width}: line {line:?} in the bar {bar:?}"
    );
    // Cut short inside the bar's padding; the hints gave way rather than
    // overlap it.
    assert!(line.right() <= bar.right() - px(8.), "{width}: {line:?}");
    if let Some(hints) = cx.debug_bounds("statusbar-hints") {
        assert!(
            hints.size.width < px(1.) || hints.left() >= line.right(),
            "{width}: the hints {hints:?} do not overlap the line {line:?}"
        );
    }
}

#[gpui::test]
fn a_long_line_is_cut_short_at_1000_wide(cx: &mut TestAppContext) {
    long_line_in(1000., cx);
}

#[gpui::test]
fn a_long_line_is_cut_short_in_the_narrowest_split(cx: &mut TestAppContext) {
    long_line_in(760., cx);
}

fn hints(
    shell: &gpui::Entity<Shell>,
    cx: &mut VisualTestContext,
) -> Vec<(&'static str, &'static str)> {
    let shell = shell.clone();
    cx.update(|window, cx| shell.read(cx).key_hints(window, cx).to_vec())
}

/// The reader's hints say what the keys do there: `n` / `p` go on through
/// the mail (`j` / `k` scroll the conversation), `u` goes back to the list
/// (or the search results).
#[gpui::test]
fn the_readers_hints_tell_the_truth(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx, 1440.);
    keys(cx, "enter");
    assert_eq!(
        hints(&shell, cx),
        [
            ("n", "next"),
            ("p", "previous"),
            ("u", "list"),
            ("r", "reply"),
            ("e", "archive"),
            ("?", "shortcuts"),
        ]
    );
    // `n` really is the next conversation for a one-message thread, and
    // `u` really is the list.
    let open = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, cx| {
            shell.mailbox().read(cx).open_thread().cloned()
        })
    };
    let before = open(cx);
    keys(cx, "n n n");
    assert_ne!(open(cx), before, "n moved on");
    let mut back = false;
    for _ in 0..12 {
        keys(cx, "p");
        if open(cx) == before {
            back = true;
            break;
        }
    }
    assert!(back, "p goes back the same way");
    keys(cx, "u");
    assert_eq!(
        support::focused_pane(&shell, cx),
        Some(romail_app::ui::shell::Pane::ThreadList)
    );

    // Over search results `u` goes back to them.
    let mailbox = shell.read_with(cx, |shell, _| shell.mailbox().clone());
    mailbox.update(cx, |mailbox, cx| mailbox.search("review", cx));
    cx.run_until_parked();
    keys(cx, "enter");
    assert_eq!(hints(&shell, cx)[2], ("u", "results"));
}

/// When a confirmation needs the room, the hints give way from the right:
/// the first ones stay longest.
#[gpui::test]
fn the_first_hints_stay_longest(cx: &mut TestAppContext) {
    let (_shell, cx) = open(cx, 1000.);
    keys(cx, "enter");
    cx.update(|_, cx| {
        toast::show(
            Toast::new(
                "Labelled “Receipts and invoices” (12 conversations), moved out of the Inbox",
            ),
            cx,
        );
    });
    cx.run_until_parked();
    let hints = bounds(cx, "statusbar-hints");
    let first = bounds(cx, "statusbar-hint-0");
    assert!(
        inside(first, hints),
        "n next is shown: {first:?} in {hints:?}"
    );
    let last = cx.debug_bounds("statusbar-hint-5");
    assert!(
        last.is_none_or(|last| !inside(last, hints)),
        "? shortcuts gave way: {last:?}"
    );
}
