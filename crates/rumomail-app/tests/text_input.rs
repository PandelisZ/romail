//! The text input, driven through GPUI's test window: real key dispatch
//! through the editing keymap and the platform input handler.

mod hang_guard;
use gpui::{ClipboardItem, Entity, EntityInputHandler, TestAppContext, VisualTestContext, px};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::ui::text_input::rich::{Fragment, LineKind};
use rumomail_app::ui::text_input::{TextInput, TextInputEvent};
use rumomail_core::richtext::{BlockStyle, InlineStyle, RichText};
use rumomail_core::{BodyBlock, TextSpan};
use std::cell::RefCell;
use std::rc::Rc;

fn open(
    cx: &mut TestAppContext,
    build: fn(&mut gpui::Window, &mut gpui::Context<TextInput>) -> TextInput,
) -> (Entity<TextInput>, &mut VisualTestContext) {
    cx.update(|cx| app::init(&LaunchOptions::default(), cx));
    hang_guard::arm();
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
    let modifier = if cfg!(windows) { "ctrl" } else { "cmd" };
    type_text(cx, "alpha beta");
    cx.simulate_keystrokes(&format!("alt-shift-left {modifier}-c"));
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("beta".to_owned())
    );
    cx.simulate_keystrokes(&format!("{modifier}-x"));
    assert_eq!(text(&input, cx), "alpha ");
    cx.simulate_keystrokes(&format!("{modifier}-v {modifier}-v"));
    assert_eq!(text(&input, cx), "alpha betabeta");

    // A single-line field flattens pasted line breaks.
    cx.write_to_clipboard(ClipboardItem::new_string("one\ntwo\r\nthree".into()));
    cx.simulate_keystrokes(&format!("{modifier}-a {modifier}-v"));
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

// ---------------------------------------------------------------------------
// Rich text
// ---------------------------------------------------------------------------

fn rich(window: &mut gpui::Window, cx: &mut gpui::Context<TextInput>) -> TextInput {
    TextInput::multi_line(window, cx).rich_text()
}

fn html(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> String {
    input.read_with(cx, |input, _| input.document().to_html())
}

fn plain(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> String {
    input.read_with(cx, |input, _| input.document().to_plain())
}

fn is_plain(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> bool {
    input.read_with(cx, |input, _| input.document().is_plain())
}

fn active(input: &Entity<TextInput>, style: InlineStyle, cx: &mut VisualTestContext) -> bool {
    input.read_with(cx, |input, _| input.inline_active(style))
}

#[gpui::test]
fn formatting_keys_style_the_selection_and_what_is_typed_next(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, rich);
    type_text(cx, "hello world");
    assert!(is_plain(&input, cx), "typing alone formats nothing");
    assert_eq!(plain(&input, cx), "hello world");

    // A selection: the keys toggle.
    cx.simulate_keystrokes("alt-shift-left cmd-b");
    assert_eq!(html(&input, cx), "<p>hello <b>world</b></p>");
    assert!(active(&input, InlineStyle::Bold, cx));
    assert_eq!(text(&input, cx), "hello world", "formatting is not text");
    cx.simulate_keystrokes("cmd-i cmd-u");
    assert_eq!(html(&input, cx), "<p>hello <b><i><u>world</u></i></b></p>");
    cx.simulate_keystrokes("cmd-b cmd-i cmd-u");
    assert!(is_plain(&input, cx));
    cx.simulate_keystrokes("cmd-shift-x cmd-e");
    assert_eq!(html(&input, cx), "<p>hello <s><code>world</code></s></p>");
    cx.simulate_keystrokes("cmd-shift-x cmd-e");
    assert!(is_plain(&input, cx));

    // A partly bold selection becomes bold as a whole, then plain.
    cx.simulate_keystrokes("cmd-b cmd-a");
    assert!(
        !active(&input, InlineStyle::Bold, cx),
        "only part of it is bold"
    );
    cx.simulate_keystrokes("cmd-b");
    assert_eq!(html(&input, cx), "<p><b>hello world</b></p>");
    cx.simulate_keystrokes("cmd-b");
    assert!(is_plain(&input, cx));

    // No selection: the key sets what is typed next, and typing keeps it.
    cx.simulate_keystrokes("cmd-down cmd-i");
    assert!(active(&input, InlineStyle::Italic, cx));
    assert!(is_plain(&input, cx), "nothing changed yet");
    type_text(cx, "xy");
    assert_eq!(html(&input, cx), "<p>hello world<i>xy</i></p>");
    cx.simulate_keystrokes("cmd-i");
    type_text(cx, "z");
    assert_eq!(html(&input, cx), "<p>hello world<i>xy</i>z</p>");
    // Moving the caret forgets a style chosen but not used.
    cx.simulate_keystrokes("cmd-b left");
    assert!(!active(&input, InlineStyle::Bold, cx));
    // Text typed inside formatted text takes its formatting.
    cx.simulate_keystrokes("left");
    type_text(cx, "!");
    assert_eq!(html(&input, cx), "<p>hello world<i>x!y</i>z</p>");
}

#[gpui::test]
fn lists_and_quotes_follow_enter_backspace_and_tab(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, rich);
    type_text(cx, "one");
    cx.simulate_keystrokes("cmd-shift-8");
    assert_eq!(plain(&input, cx), "- one");
    assert_eq!(text(&input, cx), "one", "the bullet is not a character");
    assert_eq!(
        input.read_with(cx, |input, _| input.block_active()),
        BlockStyle::BulletList
    );

    // `enter` continues the list; `tab` nests, `shift-tab` brings back.
    cx.simulate_keystrokes("enter");
    type_text(cx, "two");
    assert_eq!(plain(&input, cx), "- one\n- two");
    cx.simulate_keystrokes("tab");
    assert_eq!(plain(&input, cx), "- one\n  - two");
    assert_eq!(
        html(&input, cx),
        "<ul><li>one<ul><li>two</li></ul></li></ul>"
    );
    cx.simulate_keystrokes("shift-tab");
    assert_eq!(plain(&input, cx), "- one\n- two");
    // At the top level `shift-tab` has nowhere to go, but stays in the item.
    cx.simulate_keystrokes("shift-tab");
    assert_eq!(plain(&input, cx), "- one\n- two");
    assert!(input.read_with(cx, |input, _| input.line_kind()) == LineKind::Bullet(1));

    // The caret moves through list lines like through any others, and is
    // drawn inside the indentation.
    cx.simulate_keystrokes("up");
    assert_eq!(selection(&input, cx), 3..3);
    let caret = input.read_with(cx, |input, _| input.caret_bounds().expect("painted"));
    cx.simulate_keystrokes("cmd-left");
    let line_start = input.read_with(cx, |input, _| input.caret_bounds().expect("painted"));
    assert!(caret.origin.x > line_start.origin.x);
    assert!(line_start.origin.x >= px(20.), "{line_start:?}");
    cx.simulate_keystrokes("cmd-down");

    // `enter` on an empty item ends the list.
    cx.simulate_keystrokes("enter enter");
    type_text(cx, "after");
    assert_eq!(plain(&input, cx), "- one\n- two\n\nafter");
    assert_eq!(
        html(&input, cx),
        "<ul><li>one</li><li>two</li></ul><p>after</p>"
    );

    // Numbered: the numbers are the list's, and switching kind keeps items.
    cx.simulate_keystrokes("cmd-a cmd-shift-7");
    assert_eq!(plain(&input, cx), "1. one\n2. two\n3. after");
    cx.simulate_keystrokes("cmd-shift-7");
    assert_eq!(plain(&input, cx), "one\ntwo\nafter", "the button toggles");
    assert!(is_plain(&input, cx));

    // `backspace` at the start of an item leaves the list before it joins
    // lines.
    cx.simulate_keystrokes("cmd-down cmd-shift-8 cmd-left backspace");
    assert_eq!(text(&input, cx), "one\ntwo\nafter");
    assert!(is_plain(&input, cx));
    cx.simulate_keystrokes("backspace");
    assert_eq!(text(&input, cx), "one\ntwoafter");

    // Quote.
    cx.simulate_keystrokes("cmd-shift-9");
    assert_eq!(plain(&input, cx), "one\n\n> twoafter");
    assert_eq!(
        html(&input, cx),
        "<p>one</p><blockquote><p>twoafter</p></blockquote>"
    );
    cx.simulate_keystrokes("cmd-down enter");
    type_text(cx, "more");
    assert_eq!(plain(&input, cx), "one\n\n> twoafter\n> more");
    cx.simulate_keystrokes("enter enter");
    type_text(cx, "out");
    assert_eq!(plain(&input, cx), "one\n\n> twoafter\n> more\n\nout");
}

#[gpui::test]
fn undo_and_redo_cross_formatting(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, rich);
    type_text(cx, "abc");
    cx.simulate_keystrokes("cmd-a cmd-b");
    assert_eq!(html(&input, cx), "<p><b>abc</b></p>");
    cx.simulate_keystrokes("cmd-shift-8");
    assert_eq!(html(&input, cx), "<ul><li><b>abc</b></li></ul>");

    cx.simulate_keystrokes("cmd-z");
    assert_eq!(html(&input, cx), "<p><b>abc</b></p>");
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(html(&input, cx), "<p>abc</p>");
    assert_eq!(text(&input, cx), "abc", "undoing formatting keeps the text");
    cx.simulate_keystrokes("cmd-shift-z cmd-shift-z");
    assert_eq!(html(&input, cx), "<ul><li><b>abc</b></li></ul>");

    // Deleting formatted text and undoing brings the formatting back.
    cx.simulate_keystrokes("cmd-a backspace");
    assert_eq!(text(&input, cx), "");
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(html(&input, cx), "<ul><li><b>abc</b></li></ul>");
}

#[gpui::test]
fn ime_composition_keeps_formatting(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, rich);
    type_text(cx, "ab");
    cx.simulate_keystrokes("cmd-a cmd-b cmd-shift-8 right");

    input.update_in(cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
    });
    assert_eq!(html(&input, cx), "<ul><li><b>abni</b></li></ul>");
    input.update_in(cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "你", Some(1..1), window, cx);
    });
    assert_eq!(html(&input, cx), "<ul><li><b>ab你</b></li></ul>");
    input.update_in(cx, |input, window, cx| {
        input.replace_text_in_range(None, "你好", window, cx);
    });
    assert_eq!(html(&input, cx), "<ul><li><b>ab你好</b></li></ul>");
    assert_eq!(text(&input, cx), "ab你好");

    // A composition in the middle of plain text next to formatted text.
    cx.simulate_keystrokes("enter enter");
    input.update_in(cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "ka", Some(2..2), window, cx);
    });
    cx.run_until_parked();
    input.update_in(cx, |input, window, cx| {
        input.replace_text_in_range(None, "か", window, cx);
    });
    assert_eq!(text(&input, cx), "ab你好\nか");
    assert_eq!(plain(&input, cx), "- ab你好\n\nか");

    // The whole composition is one undo step.
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(text(&input, cx), "ab你好\n");
}

#[gpui::test]
fn paste_keeps_basic_formatting_or_none(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, rich);

    // Text from elsewhere: list and quote markers at line starts become
    // structure; nothing else is interpreted.
    cx.write_to_clipboard(ClipboardItem::new_string("- a\n- <b>b</b>\n> said".into()));
    cx.simulate_keystrokes("cmd-v");
    assert_eq!(text(&input, cx), "a\n<b>b</b>\nsaid");
    assert_eq!(
        html(&input, cx),
        "<ul><li>a</li><li>&lt;b&gt;b&lt;/b&gt;</li></ul><blockquote><p>said</p></blockquote>"
    );
    // One undo step.
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(text(&input, cx), "");

    // "Paste as plain text" takes the characters as they are.
    cx.simulate_keystrokes("cmd-alt-shift-v");
    assert_eq!(text(&input, cx), "- a\n- <b>b</b>\n> said");
    assert!(is_plain(&input, cx));

    // In the middle of a line the first pasted line continues it verbatim.
    cx.simulate_keystrokes("cmd-a backspace");
    type_text(cx, "see");
    cx.simulate_keystrokes("cmd-v");
    assert_eq!(text(&input, cx), "see- a\n<b>b</b>\nsaid");
    assert_eq!(plain(&input, cx), "see- a\n\n- <b>b</b>\n\n> said");

    // Formatted text copied from a rich input keeps its formatting; other
    // applications get the text.
    cx.simulate_keystrokes("cmd-a backspace");
    type_text(cx, "x");
    cx.simulate_keystrokes("cmd-a cmd-b cmd-c");
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("x".to_owned())
    );
    cx.simulate_keystrokes("right cmd-b space cmd-v");
    assert_eq!(html(&input, cx), "<p><b>x</b> <b>x</b></p>");
    cx.simulate_keystrokes("cmd-alt-shift-v");
    assert_eq!(html(&input, cx), "<p><b>x</b> <b>xx</b></p>");

    // Whole list items travel as list items.
    cx.simulate_keystrokes("cmd-a backspace");
    type_text(cx, "one");
    cx.simulate_keystrokes("enter");
    type_text(cx, "two");
    cx.simulate_keystrokes("cmd-a cmd-shift-7 cmd-x");
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("1. one\n2. two".to_owned()),
        "plain text for everyone else"
    );
    assert_eq!(text(&input, cx), "");
    cx.simulate_keystrokes("cmd-v");
    assert_eq!(html(&input, cx), "<ol><li>one</li><li>two</li></ol>");

    // What comes off the clipboard is not trusted: an unusable link target
    // is dropped, the text stays.
    cx.simulate_keystrokes("cmd-a backspace backspace");
    cx.write_to_clipboard(ClipboardItem::new_string_with_json_metadata(
        "click".to_owned(),
        Fragment {
            rumomail_rich: RichText {
                blocks: vec![BodyBlock::Paragraph {
                    spans: vec![TextSpan {
                        text: "click".into(),
                        link: Some("javascript:alert(1)".into()),
                        italic: true,
                        ..TextSpan::default()
                    }],
                }],
            },
        },
    ));
    cx.simulate_keystrokes("cmd-v");
    assert_eq!(html(&input, cx), "<p><i>click</i></p>");
}

#[gpui::test]
fn links_are_set_edited_and_removed(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, rich);
    type_text(cx, "see docs now");
    input.update(cx, |input, cx| {
        input.set_selection(4..8, cx);
        input.apply_link(Some("https://example.com/docs"), cx);
    });
    assert_eq!(
        html(&input, cx),
        "<p>see <a href=\"https://example.com/docs\">docs</a> now</p>"
    );
    assert_eq!(selection(&input, cx), 8..8);
    assert_eq!(
        input.read_with(cx, |input, _| input.link_at_selection()),
        Some((4..8, "https://example.com/docs".to_owned())),
        "the caret at the end of a link still finds it"
    );
    // Typing at the end of a link does not extend it; inside it does.
    type_text(cx, "!");
    assert_eq!(
        html(&input, cx),
        "<p>see <a href=\"https://example.com/docs\">docs</a>! now</p>"
    );
    cx.simulate_keystrokes("left left");
    type_text(cx, "x");
    assert_eq!(
        html(&input, cx),
        "<p>see <a href=\"https://example.com/docs\">docxs</a>! now</p>"
    );
    // Editing the target applies to the whole link, wherever the caret is.
    input.update(cx, |input, cx| {
        input.apply_link(Some("mailto:a@example.com"), cx)
    });
    assert_eq!(
        html(&input, cx),
        "<p>see <a href=\"mailto:a@example.com\">docxs</a>! now</p>"
    );
    cx.simulate_keystrokes("left");
    input.update(cx, |input, cx| input.apply_link(None, cx));
    assert!(is_plain(&input, cx));
    assert_eq!(text(&input, cx), "see docxs! now");

    // With nothing selected and no link there, the address is the text.
    cx.simulate_keystrokes("cmd-down space");
    input.update(cx, |input, cx| {
        input.apply_link(Some("https://rumomail.example"), cx)
    });
    assert_eq!(
        html(&input, cx),
        "<p>see docxs! now <a href=\"https://rumomail.example\">https://rumomail.example</a></p>"
    );
    // All of it is undoable.
    cx.simulate_keystrokes("cmd-z");
    assert!(is_plain(&input, cx));
}

#[gpui::test]
fn plain_text_mode_flattens_and_can_be_undone(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, rich);
    type_text(cx, "one");
    cx.simulate_keystrokes("cmd-a cmd-b cmd-shift-8");
    assert!(input.read_with(cx, |input, _| input.formatting_enabled()));

    input.update(cx, |input, cx| input.set_formatting_enabled(false, cx));
    assert_eq!(text(&input, cx), "- one", "the bullet became characters");
    assert!(is_plain(&input, cx));
    // The formatting keys do nothing now.
    cx.simulate_keystrokes("cmd-a cmd-b cmd-i cmd-shift-7 cmd-shift-9");
    assert!(is_plain(&input, cx));
    assert_eq!(text(&input, cx), "- one");
    assert!(!active(&input, InlineStyle::Bold, cx));
    // A paste is plain as well.
    cx.write_to_clipboard(ClipboardItem::new_string("\n- two".into()));
    cx.simulate_keystrokes("cmd-down cmd-v");
    assert_eq!(text(&input, cx), "- one\n- two");
    assert!(is_plain(&input, cx));

    // Undo goes back through the switch.
    cx.simulate_keystrokes("cmd-z cmd-z");
    assert!(input.read_with(cx, |input, _| input.formatting_enabled()));
    assert_eq!(html(&input, cx), "<ul><li><b>one</b></li></ul>");
}

#[gpui::test]
fn documents_load_and_text_updates_keep_formatting(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, rich);
    let document = RichText {
        blocks: vec![
            BodyBlock::Paragraph {
                spans: vec![
                    TextSpan::plain("Hi "),
                    TextSpan {
                        text: "Ada".into(),
                        bold: true,
                        ..TextSpan::default()
                    },
                ],
            },
            BodyBlock::ListItem {
                depth: 1,
                ordinal: Some(1),
                spans: vec![TextSpan::plain("first")],
            },
            BodyBlock::Quote {
                depth: 1,
                spans: vec![TextSpan::plain("quoted")],
            },
        ],
    };
    let changes = Rc::new(RefCell::new(0));
    let seen = changes.clone();
    let _subscription = cx.update(|_, cx| {
        cx.subscribe(&input, move |_, event: &TextInputEvent, _| {
            if *event == TextInputEvent::Changed {
                *seen.borrow_mut() += 1;
            }
        })
    });
    input.update(cx, |input, cx| input.load_document(&document, cx));
    cx.run_until_parked();
    assert_eq!(*changes.borrow(), 1);
    assert_eq!(text(&input, cx), "Hi Ada\nfirst\nquoted");
    assert_eq!(input.read_with(cx, |input, _| input.document()), document);
    assert_eq!(selection(&input, cx), 0..0);
    assert!(
        !input.read_with(cx, |input, _| input.can_undo()),
        "loading is not an edit"
    );

    // Replacing the text only touches what differs.
    input.update(cx, |input, cx| {
        input.set_text("Hi dear Ada\nfirst\nquoted", cx)
    });
    assert_eq!(
        html(&input, cx),
        "<p>Hi dear <b>Ada</b></p><ol><li>first</li></ol><blockquote><p>quoted</p></blockquote>"
    );
    input.update(cx, |input, cx| input.replace_range(0..2, "Hello", cx));
    assert_eq!(
        html(&input, cx),
        "<p>Hello dear <b>Ada</b></p><ol><li>first</li></ol><blockquote><p>quoted</p></blockquote>"
    );
}

#[gpui::test]
fn a_plain_input_ignores_the_formatting_keys(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, TextInput::multi_line);
    type_text(cx, "- one");
    cx.simulate_keystrokes("cmd-a cmd-b cmd-shift-8");
    assert!(!input.read_with(cx, |input, _| input.is_rich()));
    assert_eq!(text(&input, cx), "- one");
    assert_eq!(
        input.read_with(cx, |input, _| input.document()),
        RichText::from_plain("- one")
    );
    // Its paste never builds structure.
    cx.write_to_clipboard(ClipboardItem::new_string("\n- two".into()));
    cx.simulate_keystrokes("cmd-down cmd-v");
    assert_eq!(text(&input, cx), "- one\n- two");
}

/// Leftover from round 3: a keystroke in a long draft lays out only the
/// edited line, and the whole keystroke (dispatch, edit, layout, paint)
/// stays inside one 120 Hz frame.
#[gpui::test]
fn typing_in_a_2000_line_draft_shapes_only_the_edited_line(cx: &mut TestAppContext) {
    let (input, cx) = open(cx, |window, cx| {
        TextInput::multi_line(window, cx)
            .rich_text()
            .min_rows(14)
            .max_height(px(420.))
    });
    let draft: String = (0..2000)
        .map(|i| format!("Line {i} of a long draft, with enough words in it to look like mail.\n"))
        .collect();
    input.update(cx, |input, cx| input.set_text(draft, cx));
    cx.run_until_parked();
    let first = input.read_with(cx, |input, _| input.take_lines_shaped());
    assert!(
        first >= 2000,
        "the first layout shapes every line ({first})"
    );
    // Put the caret in the middle of the draft.
    input.update(cx, |input, cx| {
        let middle = input.text().len() / 2;
        input.set_selection(middle..middle, cx);
    });
    cx.run_until_parked();
    input.read_with(cx, |input, _| input.take_lines_shaped());

    let mut times = Vec::new();
    for _ in 0..12 {
        let started = std::time::Instant::now();
        cx.simulate_keystrokes("x");
        cx.run_until_parked();
        times.push(started.elapsed());
        let shaped = input.read_with(cx, |input, _| input.take_lines_shaped());
        assert!(
            shaped <= 2,
            "a keystroke shaped {shaped} lines, not just the edited one"
        );
    }
    times.sort();
    let median = times[times.len() / 2];
    eprintln!("2,000-line draft: median keystroke {median:?} (all: {times:?})");
    assert!(
        median < std::time::Duration::from_micros(8_300),
        "a keystroke took {median:?}, over the 8.3 ms frame"
    );
}
