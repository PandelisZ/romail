//! The text input, driven through GPUI's test window: real key dispatch
//! through the editing keymap and the platform input handler.

use gpui::{ClipboardItem, Entity, EntityInputHandler, TestAppContext, VisualTestContext, px};
use romail_app::app::{self, LaunchOptions};
use romail_app::ui::text_input::{TextInput, TextInputEvent};
use std::cell::RefCell;
use std::rc::Rc;

fn open(
    cx: &mut TestAppContext,
    build: fn(&mut gpui::Window, &mut gpui::Context<TextInput>) -> TextInput,
) -> (Entity<TextInput>, &mut VisualTestContext) {
    cx.update(|cx| app::init(&LaunchOptions::default(), cx));
    let (input, cx) = cx.add_window_view(build);
    input.update_in(cx, |input, window, cx| input.focus(window, cx));
    cx.run_until_parked();
    (input, cx)
}

fn type_text(cx: &mut VisualTestContext, text: &str) {
    for ch in text.chars() {
        if ch == ' ' {
            cx.simulate_keystrokes("space");
        } else {
            cx.simulate_keystrokes(&ch.to_string());
        }
    }
}

fn text(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> String {
    input.read_with(cx, |input, _| input.text().to_owned())
}

fn selection(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> std::ops::Range<usize> {
    input.read_with(cx, |input, _| input.selection())
}

#[gpui::test]
fn typing_moving_and_deleting(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, TextInput::single_line);
    type_text(cx, "hello world");
    assert_eq!(text(&input, cx), "hello world");
    assert_eq!(selection(&input, cx), 11..11);

    cx.simulate_keystrokes("left left backspace");
    assert_eq!(text(&input, cx), "hello wold");
    assert_eq!(selection(&input, cx), 8..8);
    cx.simulate_keystrokes("delete");
    assert_eq!(text(&input, cx), "hello wod");

    // Word and line motion.
    cx.simulate_keystrokes("alt-left");
    assert_eq!(selection(&input, cx), 6..6);
    cx.simulate_keystrokes("cmd-left");
    assert_eq!(selection(&input, cx), 0..0);
    cx.simulate_keystrokes("cmd-right");
    assert_eq!(selection(&input, cx), 9..9);
    cx.simulate_keystrokes("alt-backspace");
    assert_eq!(text(&input, cx), "hello ");
    cx.simulate_keystrokes("cmd-backspace");
    assert_eq!(text(&input, cx), "");
    // Deleting in an empty field is harmless.
    cx.simulate_keystrokes("backspace delete left right");
    assert_eq!(text(&input, cx), "");
}

#[gpui::test]
fn selection_replaces_and_handles_multibyte_text(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, TextInput::single_line);
    input.update(cx, |input, cx| input.set_text("naïve café 👩‍💻 ok", cx));
    let len = text(&input, cx).len();
    assert_eq!(
        selection(&input, cx),
        len..len,
        "set_text puts the caret at the end"
    );

    // Shift-left over " ok" then the emoji: one keypress per grapheme.
    cx.simulate_keystrokes("shift-left shift-left shift-left shift-left");
    let selected = input.read_with(cx, |input, _| input.selected_text().to_owned());
    assert_eq!(selected, "👩‍💻 ok", "the ZWJ emoji is one step");
    type_text(cx, "x");
    assert_eq!(text(&input, cx), "naïve café x");

    cx.simulate_keystrokes("alt-shift-left alt-shift-left");
    assert_eq!(
        input.read_with(cx, |input, _| input.selected_text().to_owned()),
        "café x"
    );
    cx.simulate_keystrokes("cmd-a");
    assert_eq!(selection(&input, cx), 0..text(&input, cx).len());
    cx.simulate_keystrokes("right");
    let len = text(&input, cx).len();
    assert_eq!(
        selection(&input, cx),
        len..len,
        "right collapses to the end"
    );
    cx.simulate_keystrokes("cmd-a left");
    assert_eq!(selection(&input, cx), 0..0, "left collapses to the start");
}

#[gpui::test]
fn copy_cut_and_paste_use_the_clipboard(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, TextInput::single_line);
    type_text(cx, "alpha beta");
    cx.simulate_keystrokes("alt-shift-left cmd-c");
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("beta".to_owned())
    );
    cx.simulate_keystrokes("cmd-x");
    assert_eq!(text(&input, cx), "alpha ");
    cx.simulate_keystrokes("cmd-v cmd-v");
    assert_eq!(text(&input, cx), "alpha betabeta");

    // A single-line field flattens pasted line breaks.
    cx.write_to_clipboard(ClipboardItem::new_string("one\ntwo\r\nthree".into()));
    cx.simulate_keystrokes("cmd-a cmd-v");
    let pasted = text(&input, cx);
    assert!(
        !pasted.contains('\n') && !pasted.contains('\r'),
        "{pasted:?}"
    );
    assert!(pasted.contains("one") && pasted.contains("three"));
}

#[gpui::test]
fn undo_and_redo_walk_the_edit_history(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, TextInput::single_line);
    assert!(!input.read_with(cx, |input, _| input.can_undo()));
    type_text(cx, "one two");
    cx.simulate_keystrokes("cmd-a");
    type_text(cx, "x");
    assert_eq!(text(&input, cx), "x");
    assert!(input.read_with(cx, |input, _| input.can_undo()));

    cx.simulate_keystrokes("cmd-z");
    assert_eq!(text(&input, cx), "one two", "the replacement is one step");
    // Typing coalesces by word, not by letter.
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(text(&input, cx), "one ");
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(text(&input, cx), "");
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(text(&input, cx), "", "undo past the start is harmless");

    cx.simulate_keystrokes("cmd-shift-z cmd-shift-z");
    assert_eq!(text(&input, cx), "one two");
    assert!(input.read_with(cx, |input, _| input.can_redo()));
    // History restores the selection too: this state had everything
    // selected (it is what `cmd-a` left before the replacement).
    assert_eq!(selection(&input, cx), 0..7);
    cx.simulate_keystrokes("right");
    // A new edit discards the redo branch.
    type_text(cx, "!");
    assert!(!input.read_with(cx, |input, _| input.can_redo()));
    assert_eq!(text(&input, cx), "one two!");
}

#[gpui::test]
fn single_line_enter_submits_and_events_are_emitted(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, TextInput::single_line);
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = events.clone();
    let _subscription = cx.update(|_, cx| {
        cx.subscribe(&input, move |_, event: &TextInputEvent, _| {
            sink.borrow_mut().push(event.clone());
        })
    });
    type_text(cx, "hi");
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&input, cx), "hi", "enter does not insert a line break");
    assert_eq!(
        *events.borrow(),
        vec![
            TextInputEvent::Changed,
            TextInputEvent::Changed,
            TextInputEvent::Submitted
        ]
    );

    // Programmatic changes notify too; setting the same text does not.
    events.borrow_mut().clear();
    input.update(cx, |input, cx| {
        input.set_text("hi", cx);
        input.set_text("there", cx);
        input.clear(cx);
    });
    assert_eq!(
        *events.borrow(),
        vec![TextInputEvent::Changed, TextInputEvent::Changed]
    );

    // A disabled field ignores typing.
    input.update(cx, |input, cx| input.set_disabled(true, cx));
    type_text(cx, "nope");
    assert_eq!(text(&input, cx), "");
}

#[gpui::test]
fn multi_line_editing_and_vertical_motion(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, |window, cx| {
        TextInput::multi_line(window, cx)
            .min_rows(3)
            .max_height(px(200.))
    });
    assert!(input.read_with(cx, |input, _| input.is_multiline()));
    type_text(cx, "first");
    cx.simulate_keystrokes("enter");
    type_text(cx, "second line");
    cx.simulate_keystrokes("enter");
    type_text(cx, "3");
    assert_eq!(text(&input, cx), "first\nsecond line\n3");

    // Up keeps the column where the line is long enough, clamps otherwise.
    cx.simulate_keystrokes("up");
    assert_eq!(selection(&input, cx), 7..7, "column 1 of `second line`");
    cx.simulate_keystrokes("cmd-right up");
    assert_eq!(selection(&input, cx), 5..5, "clamped to the end of `first`");
    cx.simulate_keystrokes("down down");
    let len = text(&input, cx).len();
    assert_eq!(
        selection(&input, cx),
        len..len,
        "back at the end of the last line"
    );

    // Line start/end work per line; document motion spans all of it.
    cx.simulate_keystrokes("up cmd-left");
    assert_eq!(selection(&input, cx), 6..6);
    cx.simulate_keystrokes("cmd-shift-right");
    assert_eq!(
        input.read_with(cx, |input, _| input.selected_text().to_owned()),
        "second line"
    );
    cx.simulate_keystrokes("cmd-up");
    assert_eq!(selection(&input, cx), 0..0);
    cx.simulate_keystrokes("cmd-shift-down backspace");
    assert_eq!(text(&input, cx), "");

    // Pasting keeps line breaks here.
    cx.write_to_clipboard(ClipboardItem::new_string("a\nb".into()));
    cx.simulate_keystrokes("cmd-v");
    assert_eq!(text(&input, cx), "a\nb");
}

#[gpui::test]
fn masked_fields_hide_their_text_from_the_clipboard(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, |window, cx| TextInput::single_line(window, cx).masked());
    type_text(cx, "s3cret");
    assert_eq!(text(&input, cx), "s3cret");
    assert!(input.read_with(cx, |input, _| input.is_masked()));

    cx.write_to_clipboard(ClipboardItem::new_string("untouched".into()));
    cx.simulate_keystrokes("cmd-a cmd-c cmd-x");
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("untouched".to_owned()),
        "copy and cut are refused"
    );
    assert_eq!(text(&input, cx), "s3cret");
    // The platform cannot read it back either (dictation, services).
    let leaked = input.update_in(cx, |input, window, cx| {
        input.text_for_range(0..6, &mut None, window, cx)
    });
    assert_eq!(leaked, None);
}

#[gpui::test]
fn ime_composition_marks_then_commits(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, TextInput::single_line);
    type_text(cx, "a");

    // The IME inserts provisional ("marked") text, revises it, then commits.
    input.update_in(cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
    });
    assert_eq!(text(&input, cx), "ani");
    assert_eq!(
        input.read_with(cx, |input, _| input.marked_text().map(str::to_owned)),
        Some("ni".to_owned())
    );
    input.update_in(cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "你", Some(1..1), window, cx);
    });
    assert_eq!(text(&input, cx), "a你");
    input.update_in(cx, |input, window, cx| {
        input.replace_text_in_range(None, "你好", window, cx);
    });
    assert_eq!(text(&input, cx), "a你好");
    assert_eq!(
        input.read_with(cx, |input, _| input.marked_text().map(str::to_owned)),
        None
    );
    let len = "a你好".len();
    assert_eq!(selection(&input, cx), len..len);

    // The platform addresses text in UTF-16; ranges convert both ways.
    let (range, slice) = input.update_in(cx, |input, window, cx| {
        let mut actual = None;
        let slice = input.text_for_range(1..3, &mut actual, window, cx);
        (actual, slice)
    });
    assert_eq!(slice.as_deref(), Some("你好"));
    assert_eq!(range, Some(1..3));

    // The whole composition is one undo step back to "a".
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(text(&input, cx), "a");
}
