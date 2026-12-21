//! Window-level tests of the Canvas pane, driven through GPUI's test
//! harness against the fake canvas engine (`rumomail_canvas::fake`) seeded
//! from the in-memory demo mailbox. Nothing here reaches a real mailbox,
//! Roder or the network.
//!
//! They prove the editor and the keyboard model: navigation keys move a
//! block cursor while letters typed into a block are text, typing shortcuts
//! and the slash menu build blocks, edits reach the engine and undo, ask in
//! place starts a run whose answer lands under the question, thread cards
//! act on real (demo) threads, the agent's actions undo with one key, and
//! past days are a key away.

mod hang_guard;
use gpui::{
    ClipboardItem, Context, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext,
    VisualTestContext, Window, div, prelude::*,
};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::keymap;
use rumomail_app::state::{AppState, Services};
use rumomail_app::ui::canvas::{self, CanvasView, CanvasViewEvent, demo};
use rumomail_canvas::blocks::{AgentState, Block, inline_text};
use rumomail_canvas::fake::{FakeCanvas, Script};
use rumomail_canvas::{Canvas, CanvasDoc, DocId, LocalDay};
use rumomail_core::system_labels;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

fn install_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        AppState::install(
            Services::from_demo(&DemoProvider::with_size(40), DemoAi::instant()),
            cx,
        );
        app::init(
            &LaunchOptions {
                dark: Some(true),
                ..Default::default()
            },
            cx,
        );
    });
    hang_guard::arm();
}

/// The window's root, as the shell's: the `RumoMail` key context, so
/// `escape` and `cmd-z` (bound there) reach the canvas the way they do in
/// the app.
struct Root {
    canvas: Entity<CanvasView>,
}

impl Render for Root {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context(keymap::context::ROOT)
            .size_full()
            .child(self.canvas.clone())
    }
}

fn open_view(cx: &mut TestAppContext) -> (Entity<CanvasView>, &mut VisualTestContext) {
    let (root, cx) = cx.add_window_view(|window, cx| Root {
        canvas: cx.new(|cx| CanvasView::new(window, cx)),
    });
    cx.run_until_parked();
    let view = root.read_with(cx, |root, _| root.canvas.clone());
    view.update_in(cx, |view, window, cx| {
        window.focus(&gpui::Focusable::focus_handle(view, cx), cx)
    });
    cx.run_until_parked();
    (view, cx)
}

/// The canvas on today's demo briefing.
fn open_demo(
    cx: &mut TestAppContext,
) -> (Entity<CanvasView>, Arc<FakeCanvas>, &mut VisualTestContext) {
    install_app(cx);
    let fake = cx.update(demo::install_demo_blocking);
    let (view, cx) = open_view(cx);
    (view, fake, cx)
}

/// The canvas on an empty engine (today has no briefing yet).
fn open_empty(
    cx: &mut TestAppContext,
) -> (Entity<CanvasView>, Arc<FakeCanvas>, &mut VisualTestContext) {
    install_app(cx);
    let fake = Arc::new(FakeCanvas::new());
    cx.update(|cx| canvas::install(fake.clone(), cx));
    let (view, cx) = open_view(cx);
    (view, fake, cx)
}

fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

fn type_text(cx: &mut VisualTestContext, text: &str) {
    for ch in text.chars() {
        match ch {
            ' ' => cx.simulate_keystrokes("space"),
            '-' => cx.simulate_keystrokes("-"),
            c => cx.simulate_input(&c.to_string()),
        }
    }
    cx.run_until_parked();
}

/// The document as the engine has it (not the view's copy).
fn engine_doc(
    view: &Entity<CanvasView>,
    fake: &FakeCanvas,
    cx: &mut VisualTestContext,
) -> CanvasDoc {
    let id = view.read_with(cx, |v, _| v.doc().expect("a document").id.clone());
    fake.doc(&id).unwrap().expect("the engine has it")
}

fn kinds(doc: &CanvasDoc) -> Vec<&'static str> {
    doc.blocks.iter().map(|n| n.block.kind()).collect()
}

fn texts(doc: &CanvasDoc) -> Vec<(&'static str, String)> {
    doc.blocks
        .iter()
        .map(|n| {
            let text = match &n.block {
                Block::Heading { text, .. }
                | Block::Paragraph { text }
                | Block::Bullet { text, .. }
                | Block::Numbered { text, .. }
                | Block::Todo { text, .. }
                | Block::Quote { text, .. } => inline_text(text),
                Block::Ask { prompt, .. } => prompt.clone(),
                Block::Code { text, .. } => text.clone(),
                _ => String::new(),
            };
            (n.block.kind(), text)
        })
        .collect()
}

fn index_of(view: &Entity<CanvasView>, cx: &mut VisualTestContext, kind: &str) -> usize {
    view.read_with(cx, |v, _| {
        v.doc()
            .unwrap()
            .blocks
            .iter()
            .position(|n| n.block.kind() == kind)
            .unwrap_or_else(|| panic!("no {kind} block"))
    })
}

fn set_cursor(view: &Entity<CanvasView>, cx: &mut VisualTestContext, ix: usize) {
    // Walk there with the keyboard, the way a user would.
    let current = view.read_with(cx, |v, _| v.cursor());
    let key = if ix >= current { "j" } else { "k" };
    for _ in 0..current.abs_diff(ix) {
        cx.simulate_keystrokes(key);
    }
    cx.run_until_parked();
    // `j` steps through the entries of an actions-taken block first.
    let mut guard = 0;
    while view.read_with(cx, |v, _| v.cursor()) != ix && guard < 50 {
        let current = view.read_with(cx, |v, _| v.cursor());
        cx.simulate_keystrokes(if ix > current { "j" } else { "k" });
        cx.run_until_parked();
        guard += 1;
    }
    assert_eq!(view.read_with(cx, |v, _| v.cursor()), ix);
}

/// A new page, being edited (the cursor is in its first block).
fn new_page(view: &Entity<CanvasView>, cx: &mut VisualTestContext) {
    view.update(cx, |v, cx| v.new_page(cx));
    cx.run_until_parked();
    assert!(
        view.read_with(cx, |v, _| v.editing_block().is_some()),
        "a new page starts in its first block"
    );
}

#[gpui::test]
fn the_demo_briefing_has_every_kind_of_block(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_demo(cx);
    let doc = engine_doc(&view, &fake, cx);
    let kinds = kinds(&doc);
    for kind in [
        "heading",
        "paragraph",
        "stats",
        "thread_embed",
        "callout",
        "timeline",
        "sender_stack",
        "todo",
        "bullet",
        "chart",
        "action_log",
        "quote",
        "agent_status",
    ] {
        assert!(kinds.contains(&kind), "missing {kind}: {kinds:?}");
    }
    assert_eq!(
        kinds.last(),
        Some(&"agent_status"),
        "the run signs off at the end"
    );
    assert!(doc.generated_at.is_some());
    // The view shows the same document, today.
    view.read_with(cx, |v, _| {
        assert_eq!(v.doc().unwrap().blocks.len(), doc.blocks.len());
        assert_eq!(v.day(), Some(canvas::model::today()));
    });
    // Thread cards refer to real demo threads, and their live state is read.
    let live = view.read_with(cx, |v, cx| {
        let accounts = AppState::mailbox(cx).read(cx).accounts().to_vec();
        canvas::model::referenced_threads(v.doc().unwrap(), &accounts, 50)
            .iter()
            .filter(|k| v.live_thread(k).is_some())
            .count()
    });
    assert!(
        live >= 3,
        "embedded threads resolve to cached threads ({live})"
    );
}

/// The demo briefing shows the layouts that real agent output stresses: a
/// sender group larger than its avatar stack (a "+N"), counts of one (no
/// badge), a free-form timeline label too long for one line, and long
/// to-dos that point at their source mail.
#[gpui::test]
fn the_demo_briefing_covers_the_hard_layouts(cx: &mut TestAppContext) {
    let (view, _fake, cx) = open_demo(cx);
    let doc = view.read_with(cx, |v, _| v.doc().unwrap().clone());
    let senders = doc
        .blocks
        .iter()
        .find_map(|n| match &n.block {
            Block::SenderStack { senders, .. } => Some(senders.clone()),
            _ => None,
        })
        .expect("a sender group");
    let (shown, more) = canvas::model::avatar_stack(senders.len());
    assert!(more.is_some(), "{} senders fit the stack", senders.len());
    assert!(shown < canvas::model::STACK_MAX, "the \"+N\" takes a disc");
    assert!(
        senders
            .iter()
            .any(|s| canvas::model::count_badge(s.count).is_none()),
        "a sender with one message (no badge)"
    );
    let labels: Vec<String> = doc
        .blocks
        .iter()
        .filter_map(|n| match &n.block {
            Block::Timeline { items, .. } => Some(items.iter().map(|i| i.label.clone())),
            _ => None,
        })
        .flatten()
        .collect();
    let width = canvas::model::timeline_label_width(labels.iter().map(String::as_str));
    assert!(
        width > canvas::model::TIMELINE_LABEL_MIN,
        "a label wider than a clock time: {labels:?}"
    );
    let todos_with_mail = doc
        .blocks
        .iter()
        .filter(|n| {
            matches!(&n.block, Block::Todo { thread: Some(_), text, .. }
                if inline_text(text).len() > 60)
        })
        .count();
    assert!(todos_with_mail >= 1, "a long to-do with its source mail");
}

#[gpui::test]
fn navigation_keys_move_a_block_cursor_and_x_toggles_a_todo(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_demo(cx);
    assert_eq!(view.read_with(cx, |v, _| v.cursor()), 0);
    keys(cx, "j j");
    assert_eq!(view.read_with(cx, |v, _| v.cursor()), 2);
    keys(cx, "k");
    assert_eq!(view.read_with(cx, |v, _| v.cursor()), 1);
    keys(cx, "shift-g");
    let len = view.read_with(cx, |v, _| v.doc().unwrap().blocks.len());
    assert_eq!(view.read_with(cx, |v, _| v.cursor()), len - 1);
    keys(cx, "g g");
    assert_eq!(view.read_with(cx, |v, _| v.cursor()), 0);

    let todo = index_of(&view, cx, "todo");
    set_cursor(&view, cx, todo);
    let checked = |doc: &CanvasDoc| match &doc.blocks[todo].block {
        Block::Todo { checked, .. } => *checked,
        other => panic!("not a todo: {other:?}"),
    };
    let before = checked(&engine_doc(&view, &fake, cx));
    keys(cx, "x");
    assert_eq!(checked(&engine_doc(&view, &fake, cx)), !before);
    // cmd-z undoes the edit.
    keys(cx, "cmd-z");
    assert_eq!(checked(&engine_doc(&view, &fake, cx)), before);
}

/// Two identical to-dos are two blocks: clicking the second one's
/// checkbox ticks that one, not the first.
#[gpui::test]
fn clicking_a_todo_ticks_that_todo_even_when_another_reads_the_same(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_empty(cx);
    new_page(&view, cx);
    type_text(cx, "Errands");
    keys(cx, "enter");
    type_text(cx, "[] call the bakery");
    keys(cx, "enter");
    type_text(cx, "call the bakery");
    keys(cx, "escape");
    let doc = engine_doc(&view, &fake, cx);
    assert_eq!(
        texts(&doc),
        vec![
            ("heading", "Errands".to_owned()),
            ("todo", "call the bakery".to_owned()),
            ("todo", "call the bakery".to_owned()),
        ]
    );
    let checked = |doc: &CanvasDoc| -> Vec<bool> {
        doc.blocks
            .iter()
            .map(|n| matches!(n.block, Block::Todo { checked: true, .. }))
            .collect()
    };
    assert_eq!(checked(&doc), [false, false, false]);
    let check = cx
        .debug_bounds("canvas-todo-check-2")
        .expect("the second checkbox is drawn");
    cx.simulate_click(check.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(checked(&engine_doc(&view, &fake, cx)), [false, false, true]);
}

#[gpui::test]
fn typing_builds_blocks_with_markdown_shortcuts(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_empty(cx);
    new_page(&view, cx);
    type_text(cx, "Groceries");
    keys(cx, "enter");
    type_text(cx, "- milk");
    keys(cx, "enter");
    // The list continues.
    type_text(cx, "eggs and j k x");
    keys(cx, "enter");
    // An empty item leaves the list.
    keys(cx, "enter");
    type_text(cx, "[] call the bakery");
    // The to-do list continues; enter on the empty item leaves it.
    keys(cx, "enter");
    keys(cx, "enter");
    type_text(cx, "## Notes");
    keys(cx, "escape");
    let doc = engine_doc(&view, &fake, cx);
    let texts = texts(&doc);
    assert_eq!(
        texts,
        vec![
            ("heading", "Groceries".to_owned()),
            ("bullet", "milk".to_owned()),
            ("bullet", "eggs and j k x".to_owned()),
            ("todo", "call the bakery".to_owned()),
            ("heading", "Notes".to_owned()),
        ],
        "letters typed into a block are text, never navigation keys"
    );
    assert!(matches!(
        doc.blocks[4].block,
        Block::Heading { level: 2, .. }
    ));
    view.read_with(cx, |v, _| {
        assert!(v.editing_block().is_none(), "escape leaves the block")
    });
}

#[gpui::test]
fn backspace_at_the_start_unwinds_a_block(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_empty(cx);
    new_page(&view, cx);
    type_text(cx, "Title");
    keys(cx, "enter");
    type_text(cx, "> wise words");
    // Caret to the start, then backspace: the quote becomes text.
    keys(cx, "cmd-left");
    keys(cx, "backspace");
    keys(cx, "escape");
    assert_eq!(
        texts(&engine_doc(&view, &fake, cx)),
        vec![
            ("heading", "Title".to_owned()),
            ("paragraph", "wise words".to_owned()),
        ]
    );
    // Backspace at the start of a paragraph joins it to the block above.
    keys(cx, "enter");
    keys(cx, "cmd-left");
    keys(cx, "backspace");
    keys(cx, "escape");
    assert_eq!(
        texts(&engine_doc(&view, &fake, cx)),
        vec![("heading", "Titlewise words".to_owned())]
    );
}

#[gpui::test]
fn the_slash_menu_inserts_blocks(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_empty(cx);
    new_page(&view, cx);
    type_text(cx, "Plan");
    keys(cx, "escape");
    // `/` in navigation opens the menu; the query filters it.
    keys(cx, "/");
    assert!(view.read_with(cx, |v, _| v.menu_open()));
    type_text(cx, "divider");
    keys(cx, "enter");
    assert!(!view.read_with(cx, |v, _| v.menu_open()));
    assert_eq!(
        kinds(&engine_doc(&view, &fake, cx)),
        vec!["heading", "divider"]
    );
    // Typed `/` in an empty block turns that block into the pick.
    keys(cx, "enter");
    assert!(view.read_with(cx, |v, _| v.editing_block().is_some()));
    type_text(cx, "/");
    assert!(
        view.read_with(cx, |v, _| v.menu_open()),
        "typed / opens the menu"
    );
    type_text(cx, "to-do");
    keys(cx, "enter");
    type_text(cx, "ship it");
    keys(cx, "escape");
    assert_eq!(
        texts(&engine_doc(&view, &fake, cx)),
        vec![
            ("heading", "Plan".to_owned()),
            ("divider", String::new()),
            ("todo", "ship it".to_owned()),
        ]
    );
    // escape closes the menu without inserting anything.
    keys(cx, "/");
    keys(cx, "escape");
    assert!(!view.read_with(cx, |v, _| v.menu_open()));
    assert_eq!(engine_doc(&view, &fake, cx).blocks.len(), 3);
}

#[gpui::test]
fn ask_in_place_streams_the_answer_under_the_question(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_demo(cx);
    keys(cx, "j");
    keys(cx, "i");
    let editing = view.read_with(cx, |v, _| v.cursor_block().map(|n| n.block.kind()));
    assert_eq!(editing, Some("ask"));
    type_text(cx, "what is new from Ana");
    keys(cx, "enter");
    let doc = engine_doc(&view, &fake, cx);
    let ask = doc
        .blocks
        .iter()
        .position(
            |n| matches!(&n.block, Block::Ask { prompt, .. } if prompt == "what is new from Ana"),
        )
        .expect("the question stays in the document");
    assert_eq!(ask, 2, "asked after the cursor");
    // The run's status sits right under the question, the answer under it.
    assert!(matches!(
        &doc.blocks[ask + 1].block,
        Block::AgentStatus {
            state: AgentState::Done,
            ..
        }
    ));
    assert_eq!(doc.blocks[ask + 2].block.kind(), "paragraph");
    assert_eq!(doc.blocks[ask + 3].block.kind(), "thread_embed");
    // The view caught up with the engine.
    view.read_with(cx, |v, _| assert_eq!(v.doc().unwrap().version, doc.version));
}

#[gpui::test]
fn a_failed_run_shows_and_an_empty_ask_goes_away(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_demo(cx);
    let before = engine_doc(&view, &fake, cx).blocks.len();
    keys(cx, "i");
    keys(cx, "escape");
    assert_eq!(
        engine_doc(&view, &fake, cx).blocks.len(),
        before,
        "nothing asked, nothing kept"
    );
    fake.set_script(Script::Fail("Roder is signed out".into()));
    keys(cx, "i");
    type_text(cx, "anything");
    keys(cx, "enter");
    let doc = engine_doc(&view, &fake, cx);
    assert!(doc.blocks.iter().any(|n| matches!(
        &n.block,
        Block::AgentStatus { state: AgentState::Failed { message }, .. } if message.contains("signed out")
    )));
}

#[gpui::test]
fn blocks_move_delete_and_undo(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_demo(cx);
    let ids = |doc: &CanvasDoc| doc.blocks.iter().map(|n| n.id.clone()).collect::<Vec<_>>();
    let original = ids(&engine_doc(&view, &fake, cx));
    keys(cx, "j");
    keys(cx, "alt-down");
    let moved = ids(&engine_doc(&view, &fake, cx));
    assert_eq!(moved[2], original[1]);
    assert_eq!(moved[1], original[2]);
    assert_eq!(
        view.read_with(cx, |v, _| v.cursor()),
        2,
        "the cursor follows the block"
    );
    keys(cx, "alt-up");
    assert_eq!(ids(&engine_doc(&view, &fake, cx)), original);
    // Delete two selected blocks, then undo.
    keys(cx, "shift-j");
    assert_eq!(view.read_with(cx, |v, _| v.selected_range()), 1..3);
    keys(cx, "cmd-backspace");
    let after = ids(&engine_doc(&view, &fake, cx));
    assert_eq!(after.len(), original.len() - 2);
    assert!(!after.contains(&original[1]) && !after.contains(&original[2]));
    keys(cx, "cmd-z");
    assert_eq!(ids(&engine_doc(&view, &fake, cx)), original);
    // Redo.
    keys(cx, "cmd-shift-z");
    assert_eq!(ids(&engine_doc(&view, &fake, cx)).len(), original.len() - 2);
}

#[gpui::test]
fn copy_and_paste_whole_blocks(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_empty(cx);
    new_page(&view, cx);
    type_text(cx, "Shopping");
    keys(cx, "enter");
    type_text(cx, "- bread");
    keys(cx, "escape");
    keys(cx, "k shift-j");
    keys(cx, "cmd-c");
    let copied = cx.update(|_, cx| cx.read_from_clipboard()).expect("copied");
    assert_eq!(copied.text().as_deref(), Some("# Shopping\n\n- bread"));
    keys(cx, "cmd-v");
    assert_eq!(
        texts(&engine_doc(&view, &fake, cx)),
        vec![
            ("heading", "Shopping".to_owned()),
            ("bullet", "bread".to_owned()),
            ("heading", "Shopping".to_owned()),
            ("bullet", "bread".to_owned()),
        ]
    );
    // Markdown from elsewhere pastes as blocks.
    cx.update(|_, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string("- [ ] one\n- [x] two".into()))
    });
    keys(cx, "cmd-v");
    let doc = engine_doc(&view, &fake, cx);
    assert_eq!(doc.blocks.len(), 6);
    assert!(matches!(
        doc.blocks[5].block,
        Block::Todo { checked: true, .. }
    ));
}

#[gpui::test]
fn thread_cards_act_on_the_real_thread(cx: &mut TestAppContext) {
    let (view, _fake, cx) = open_demo(cx);
    let opened: Rc<RefCell<Vec<rumomail_core::ThreadKey>>> = Rc::default();
    let sink = opened.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &CanvasViewEvent, _| {
            if let CanvasViewEvent::OpenThread(key) = event {
                sink.borrow_mut().push(key.clone());
            }
        })
        .detach();
    });
    let embed = index_of(&view, cx, "thread_embed");
    set_cursor(&view, cx, embed);
    let key = view.read_with(cx, |v, cx| {
        let accounts = AppState::mailbox(cx).read(cx).accounts().to_vec();
        match &v.cursor_block().unwrap().block {
            Block::ThreadEmbed { thread, .. } => {
                canvas::model::thread_key(thread, &accounts).unwrap()
            }
            _ => unreachable!(),
        }
    });
    keys(cx, "enter");
    assert_eq!(
        opened.borrow().as_slice(),
        std::slice::from_ref(&key),
        "enter opens the conversation"
    );
    keys(cx, "e");
    let store = cx.update(|_, cx| AppState::store(cx));
    let summary = store
        .get_thread_summaries(std::slice::from_ref(&key))
        .unwrap()
        .remove(0);
    assert!(
        !summary
            .label_ids
            .iter()
            .any(|l| l.as_str() == system_labels::INBOX),
        "e archives the card's conversation"
    );
    // The card shows the new state (read back from the cache).
    let live = view
        .read_with(cx, |v, _| v.live_thread(&key).cloned())
        .unwrap();
    assert!(
        !live
            .label_ids
            .iter()
            .any(|l| l.as_str() == system_labels::INBOX)
    );
    // On a block that is not a conversation, thread keys do nothing.
    keys(cx, "g g");
    keys(cx, "s");
}

#[gpui::test]
fn z_undoes_what_the_agent_did(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_demo(cx);
    let log = index_of(&view, cx, "action_log");
    set_cursor(&view, cx, log);
    assert!(fake.undone().is_empty());
    keys(cx, "z");
    assert_eq!(fake.undone().len(), 1, "z undoes the focused action");
    // The next z undoes the next one still undoable, not the same one.
    keys(cx, "j");
    keys(cx, "z");
    let undone = fake.undone();
    assert_eq!(undone.len(), 2);
    assert_ne!(undone[0], undone[1]);
}

#[gpui::test]
fn enter_on_an_action_opens_its_conversation_or_shows_the_command(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_demo(cx);
    let opened: Rc<RefCell<Vec<rumomail_core::ThreadKey>>> = Rc::default();
    let sink = opened.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &CanvasViewEvent, _| {
            if let CanvasViewEvent::OpenThread(key) = event {
                sink.borrow_mut().push(key.clone());
            }
        })
        .detach();
    });
    let log = index_of(&view, cx, "action_log");
    let entries = view.read_with(cx, |v, _| match &v.doc().unwrap().blocks[log].block {
        Block::ActionLog { entries, .. } => entries.clone(),
        _ => unreachable!(),
    });
    let shell = entries
        .iter()
        .position(|e| e.kind == rumomail_canvas::actions::ActionKindTag::Shell)
        .expect("the demo agent ran a command");
    assert!(
        !entries[0].threads.is_empty(),
        "the first entry names its conversations"
    );
    set_cursor(&view, cx, log);
    // On a mail action, enter opens its conversation and undoes nothing
    // (undo is `z`).
    keys(cx, "enter");
    assert_eq!(
        opened.borrow().len(),
        1,
        "enter opens the archived conversation"
    );
    assert!(fake.undone().is_empty(), "enter never undoes");
    // On a command, enter shows what it ran and printed, and hides it again.
    for _ in 0..shell {
        keys(cx, "j");
    }
    assert_eq!(
        view.read_with(cx, |v, _| v.cursor()),
        log,
        "still in the log"
    );
    let id = entries[shell].id;
    assert!(!view.read_with(cx, |v, _| v.action_details_shown(id)));
    keys(cx, "enter");
    assert!(
        view.read_with(cx, |v, _| v.action_details_shown(id)),
        "enter shows the command and its output"
    );
    keys(cx, "enter");
    assert!(!view.read_with(cx, |v, _| v.action_details_shown(id)));
    assert_eq!(
        opened.borrow().len(),
        1,
        "a command has no conversation to open"
    );
    // A command has no undo: `z` there undoes nothing.
    keys(cx, "z");
    assert!(
        fake.undone().is_empty(),
        "z on a command (no undo) leaves every action as it was"
    );
}

#[gpui::test]
fn the_headline_counts_what_the_badge_counts(cx: &mut TestAppContext) {
    let (view, _fake, cx) = open_demo(cx);
    let headline = view.read_with(cx, |v, _| match &v.doc().unwrap().blocks[0].block {
        Block::Heading { text, .. } => inline_text(text),
        other => panic!("the briefing opens with its headline, not {}", other.kind()),
    });
    let badge = cx
        .update(|_, cx| canvas::sidebar_entry(cx))
        .and_then(|e| e.badge)
        .expect("a badge");
    // "3 replies and 2 to-dos need you today." next to "5 need you".
    let numbers: Vec<usize> = headline
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok())
        .collect();
    let total: usize = numbers.iter().sum();
    assert_eq!(badge.as_ref(), format!("{total} need you"), "{headline}");
}

#[gpui::test]
fn past_days_are_a_key_away(cx: &mut TestAppContext) {
    let (view, _fake, cx) = open_demo(cx);
    let today = canvas::model::today();
    keys(cx, "[");
    let yesterday = rumomail_canvas::schedule::shift_day(today, -1).unwrap();
    view.read_with(cx, |v, _| {
        assert_eq!(v.day(), Some(yesterday));
        assert!(v.doc().is_none(), "no briefing was written that day");
    });
    // Tomorrow is not written yet: `]` from today stays.
    keys(cx, "]");
    assert_eq!(view.read_with(cx, |v, _| v.day()), Some(today));
    keys(cx, "]");
    assert_eq!(view.read_with(cx, |v, _| v.day()), Some(today));
    keys(cx, "[ [ t");
    view.read_with(cx, |v, _| {
        assert_eq!(v.day(), Some(today));
        assert!(v.doc().is_some_and(|d| !d.blocks.is_empty()));
    });
    // A day picked directly.
    let day = LocalDay::parse("2026-01-02").unwrap();
    view.update(cx, |v, cx| v.show_day(day, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |v, _| v.day()), Some(day));
    assert_eq!(
        view.read_with(cx, |v, _| v.doc().map(|d| d.id.clone())),
        None
    );
    let _ = DocId::briefing(day);
}

#[gpui::test]
fn an_empty_day_offers_a_briefing_that_the_agent_writes(cx: &mut TestAppContext) {
    let (view, fake, cx) = open_empty(cx);
    view.read_with(cx, |v, _| {
        assert!(
            v.doc().is_some_and(|d| d.blocks.is_empty()),
            "today exists, empty"
        );
    });
    fake.set_script(Script::Answer(vec![Block::Paragraph {
        text: vec![rumomail_canvas::Span::plain("All quiet.")],
    }]));
    view.update(cx, |v, cx| v.regenerate(cx));
    cx.run_until_parked();
    let doc = engine_doc(&view, &fake, cx);
    assert_eq!(kinds(&doc), vec!["agent_status", "paragraph"]);
    view.read_with(cx, |v, _| assert_eq!(v.doc().unwrap().blocks.len(), 2));
    // The sidebar row's content.
    let entry = cx
        .update(|_, cx| canvas::sidebar_entry(cx))
        .expect("Canvas is on");
    assert_eq!(entry.title.as_ref(), "Canvas");
    assert!(!entry.running);
}

#[gpui::test]
fn the_badge_counts_what_needs_you(cx: &mut TestAppContext) {
    let (_view, _fake, cx) = open_demo(cx);
    let entry = cx
        .update(|_, cx| canvas::sidebar_entry(cx))
        .expect("Canvas is on");
    // Three cards offer a reply, two to-dos are open.
    assert_eq!(entry.badge.as_deref(), Some("5 need you"));
}

/// Reading, archiving or deleting a conversation the briefing asked a reply
/// for takes it off the badge; open to-dos still count.
#[gpui::test]
fn dealing_with_a_conversation_takes_it_off_the_badge(cx: &mut TestAppContext) {
    use rumomail_core::mutation::MailAction;
    let (view, _fake, cx) = open_demo(cx);
    let badge = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| canvas::sidebar_entry(cx))
            .and_then(|e| e.badge)
            .map(|b| b.to_string())
    };
    assert_eq!(badge(cx).as_deref(), Some("5 need you"));
    // The conversations behind the badge, as the app knows them.
    let accounts = cx.update(|_, cx| {
        AppState::mailbox(cx)
            .read(cx)
            .accounts()
            .iter()
            .map(|a| (a.id, a.email.clone()))
            .collect::<Vec<_>>()
    });
    let doc = view.read_with(cx, |v, _| v.doc().unwrap().clone());
    let keys: Vec<rumomail_core::ThreadKey> = rumomail_canvas::briefing::needs_you_items(&doc)
        .threads
        .iter()
        .filter_map(|mail| {
            canvas::model::thread_key_in(mail, accounts.iter().map(|(id, e)| (*id, e.as_str())))
        })
        .collect();
    assert_eq!(keys.len(), 3);
    let dispatch = |action: MailAction, cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            AppState::mailbox(cx).update(cx, |mailbox, cx| mailbox.dispatch_quiet(action, cx))
        });
        cx.run_until_parked();
    };
    // Read.
    dispatch(
        MailAction::SetRead {
            threads: vec![keys[0].clone()],
            read: true,
        },
        cx,
    );
    assert_eq!(badge(cx).as_deref(), Some("4 need you"));
    // Archived (still unread).
    dispatch(
        MailAction::Archive {
            threads: vec![keys[1].clone()],
        },
        cx,
    );
    assert_eq!(badge(cx).as_deref(), Some("3 need you"));
    // Deleted.
    dispatch(
        MailAction::Trash {
            threads: vec![keys[2].clone()],
        },
        cx,
    );
    // Only the two open to-dos are left.
    assert_eq!(badge(cx).as_deref(), Some("2 need you"));
}

#[gpui::test]
fn the_demo_seed_is_valid_agent_output(cx: &mut TestAppContext) {
    install_app(cx);
    let store = cx.update(|cx| AppState::store(cx));
    let fake = FakeCanvas::new();
    demo::seed(&fake, store.as_ref(), canvas::model::today())
        .expect("the demo briefing passes the engine's agent rules");
}

// ---- the canvas in the shell (integration) ---------------------------------

/// In the app the engine is installed once it is ready, after the window
/// and its sidebar are on screen. The Canvas row then appears at the top in
/// view, not spliced in above the fold (the sidebar is a virtualised list
/// that keeps its first row in place when rows are inserted). Note: on the
/// test platform this passes with or without `Sidebar::sync_list`'s
/// at-the-top rule; the release app without it hid the row (seen live at
/// the final check), so this guards the outcome, not that mechanism.
#[gpui::test]
fn a_canvas_installed_after_the_window_opens_shows_its_row_at_the_top(cx: &mut TestAppContext) {
    use rumomail_app::ui::shell::Shell;
    use rumomail_app::ui::sidebar::SidebarRow;
    install_app(cx);
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    assert!(
        !sidebar.read_with(cx, |s, cx| matches!(
            s.rows(cx).first(),
            Some(SidebarRow::Canvas { .. })
        )),
        "no Canvas row before the engine is installed"
    );

    // By then the app has revealed the sidebar's cursor at least once,
    // which anchors the list at its top row: move the cursor to the first
    // row from the keyboard.
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(rumomail_app::ui::shell::Pane::Sidebar, window, cx)
    });
    for _ in 0..12 {
        cx.simulate_keystrokes("k");
    }
    cx.run_until_parked();
    assert_eq!(sidebar.read_with(cx, |s, _| s.cursor()), 0);
    assert_eq!(sidebar.read_with(cx, |s, _| s.scroll_top()), 0.);

    cx.update(|_, cx| {
        demo::install_demo_blocking(cx);
    });
    shell.update(cx, |shell, cx| shell.canvas_installed(cx));
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert!(sidebar.read_with(cx, |s, cx| matches!(
        s.rows(cx).first(),
        Some(SidebarRow::Canvas { .. })
    )));
    assert_eq!(
        sidebar.read_with(cx, |s, _| s.scroll_top()),
        0.,
        "the Canvas row is in view at the top"
    );
}

/// `g b` shows the canvas in place of the list and the reader, with its
/// row pinned and highlighted in the sidebar; choosing a mailbox (or `g i`)
/// gives the window back to the mail; an embed opens its conversation in
/// the reader.
#[gpui::test]
fn the_shell_shows_the_canvas_from_the_sidebar_and_keys_and_leaves_it_for_mail(
    cx: &mut TestAppContext,
) {
    use rumomail_app::ui::shell::{Pane, Shell};
    use rumomail_app::ui::sidebar::SidebarRow;
    install_app(cx);
    cx.update(demo::install_demo_blocking);
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    shell.update(cx, |shell, cx| shell.canvas_installed(cx));
    cx.run_until_parked();

    // The sidebar's first row is the Canvas, with its badge.
    let first = shell.read_with(cx, |shell, cx| shell.sidebar().read(cx).rows(cx)[0].clone());
    match first {
        SidebarRow::Canvas { title, badge, .. } => {
            assert_eq!(title.as_ref(), "Canvas");
            assert!(badge.is_some_and(|b| b.contains("need you")));
        }
        other => panic!("the Canvas row is first, got {other:?}"),
    }

    keys(cx, "escape");
    keys(cx, "g b");
    let (open, title, focus, panes) = shell.update_in(cx, |shell, window, cx| {
        (
            shell.is_canvas_open(),
            shell.header_title(cx),
            shell.focused_pane(window, cx),
            shell.panes_shown(window, cx),
        )
    });
    assert!(open, "g b opens the canvas");
    assert_eq!(title, "Canvas");
    assert_eq!(focus, Some(Pane::Canvas));
    assert!(panes.contains(&Pane::Canvas));
    assert!(!panes.contains(&Pane::ThreadList) && !panes.contains(&Pane::Reader));
    let doc = shell.read_with(cx, |shell, cx| {
        shell
            .canvas()
            .and_then(|canvas| canvas.read(cx).doc().map(|d| d.id.clone()))
    });
    assert!(doc.is_some(), "on today's briefing");
    let current = shell.read_with(cx, |shell, cx| {
        let sidebar = shell.sidebar().read(cx);
        sidebar
            .rows(cx)
            .iter()
            .filter(|row| sidebar.is_current(row, cx))
            .count()
    });
    assert_eq!(current, 1, "only the Canvas row is highlighted");

    // A confirmation (an undo after archiving from a card) is a line in
    // the status bar under the Canvas, clear of the floating ask bar;
    // errors float above the ask bar instead of covering it.
    cx.update(|_, cx| {
        rumomail_app::ui::components::toast::show(
            rumomail_app::ui::components::toast::Toast::new("Archived"),
            cx,
        );
        rumomail_app::ui::components::toast::show(
            rumomail_app::ui::components::toast::Toast::error("Could not archive: offline"),
            cx,
        );
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.refresh();
        window.simulate_next_frame(cx);
    });
    let ask = cx
        .debug_bounds("canvas-ask-bar")
        .expect("the ask bar is drawn");
    let bar = cx
        .debug_bounds("statusbar")
        .expect("the status bar is drawn");
    let line = cx
        .debug_bounds("toast-line")
        .expect("the confirmation is in the status bar");
    assert!(
        line.top() >= bar.top() && line.bottom() <= bar.bottom() && line.top() >= ask.bottom(),
        "the line is in the bar, under the ask bar: line {line:?}, bar {bar:?}, ask bar {ask:?}"
    );
    let layer = cx
        .debug_bounds("toast-layer")
        .expect("the toast layer is drawn");
    assert!(
        layer.bottom() <= ask.top(),
        "errors clear the ask bar: layer {layer:?}, ask bar {ask:?}"
    );

    // `e` on a conversation card archives it and the bar says so, with
    // Undo; on any other block it says to move to a card.
    let view = shell.read_with(cx, |shell, _| shell.canvas().cloned().unwrap());
    let line = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, cx| {
            shell
                .toasts()
                .read(cx)
                .line_message()
                .map(|m| m.to_string())
        })
    };
    let not_a_card = view.read_with(cx, |v, _| {
        v.doc()
            .unwrap()
            .blocks
            .iter()
            .position(|n| !matches!(n.block.kind(), "thread_embed" | "todo" | "sender_stack"))
            .expect("a block that is not a card")
    });
    set_cursor(&view, cx, not_a_card);
    keys(cx, "e");
    assert_eq!(
        line(cx).as_deref(),
        Some("Move to a conversation card first")
    );
    let embed = index_of(&view, cx, "thread_embed");
    set_cursor(&view, cx, embed);
    keys(cx, "e");
    let said = line(cx).unwrap_or_default();
    assert!(said.starts_with("Archived"), "{said:?}");
    assert!(cx.debug_bounds("toast-action").is_some(), "with Undo");

    // A mailbox key gives the window back to the mail.
    keys(cx, "g i");
    let (open, panes) = shell.update_in(cx, |shell, window, cx| {
        (shell.is_canvas_open(), shell.panes_shown(window, cx))
    });
    assert!(!open);
    assert!(panes.contains(&Pane::ThreadList));

    // Back to the canvas, then an embedded conversation opens in the reader.
    keys(cx, "g b");
    let canvas = shell.read_with(cx, |shell, _| shell.canvas().cloned().unwrap());
    let thread = shell.read_with(cx, |shell, cx| {
        shell.thread_list().read(cx).row(0).map(|t| t.key.clone())
    });
    let thread = thread.expect("the demo inbox has mail");
    {
        canvas.update(cx, |_, cx| {
            cx.emit(CanvasViewEvent::OpenThread(thread.clone()))
        });
        cx.run_until_parked();
        let (open, reader) = shell.read_with(cx, |shell, cx| {
            (
                shell.is_canvas_open(),
                AppState::mailbox(cx).read(cx).open_thread().cloned(),
            )
        });
        assert!(!open, "the reader takes over");
        assert_eq!(reader, Some(thread));
    }
}

// ---------------------------------------------------------------------------
// Sender groups: quick actions on their rows
// ---------------------------------------------------------------------------

/// A selector built at run time (the test context wants `&'static str`).
fn selector(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

fn drawn(cx: &mut VisualTestContext, text: String) -> Option<gpui::Bounds<gpui::Pixels>> {
    cx.debug_bounds(selector(text))
}

/// The conversations row `row` of the sender group at `ix` stands for.
fn row_threads(
    view: &Entity<CanvasView>,
    cx: &mut VisualTestContext,
    ix: usize,
    row: usize,
) -> Vec<rumomail_core::ThreadKey> {
    view.read_with(cx, |v, cx| {
        let accounts = AppState::mailbox(cx).read(cx).accounts().to_vec();
        match &v.doc().unwrap().blocks[ix].block {
            Block::SenderStack { senders, .. } => senders[row]
                .threads
                .iter()
                .filter_map(|mail| canvas::model::thread_key(mail, &accounts))
                .collect(),
            other => panic!("not a sender group: {}", other.kind()),
        }
    })
}

fn summaries(
    cx: &mut VisualTestContext,
    keys: &[rumomail_core::ThreadKey],
) -> Vec<rumomail_core::ThreadSummary> {
    let store = cx.update(|_, cx| AppState::store(cx));
    store.get_thread_summaries(keys).unwrap()
}

fn has_label(summary: &rumomail_core::ThreadSummary, label: &str) -> bool {
    summary.label_ids.iter().any(|l| l.as_str() == label)
}

/// The demo's "Can wait" group, with the keyboard on its first row.
fn on_sender_group(view: &Entity<CanvasView>, cx: &mut VisualTestContext) -> usize {
    let ix = index_of(view, cx, "sender_stack");
    set_cursor(view, cx, ix);
    ix
}

#[gpui::test]
fn sender_rows_show_their_actions_on_hover_and_on_selection(cx: &mut TestAppContext) {
    let (view, _fake, cx) = open_demo(cx);
    let ix = on_sender_group(&view, cx);
    // Arriving on the card selects its first row, which shows its actions.
    assert_eq!(
        view.read_with(cx, |v, _| v.selected_sender()),
        Some((ix, 0))
    );
    assert!(drawn(cx, format!("canvas-sender-actions-{ix}-0")).is_some());
    assert!(drawn(cx, format!("canvas-sender-archive-{ix}-0")).is_some());
    assert!(drawn(cx, format!("canvas-sender-actions-{ix}-3")).is_none());
    // j walks the rows of the card, the actions follow.
    keys(cx, "j");
    assert_eq!(
        view.read_with(cx, |v, _| v.selected_sender()),
        Some((ix, 1))
    );
    assert!(drawn(cx, format!("canvas-sender-actions-{ix}-1")).is_some());
    assert!(drawn(cx, format!("canvas-sender-actions-{ix}-0")).is_none());
    // The pointer over another row shows that row's actions too, over the
    // row: the row keeps its size (the summary does not reflow).
    let row = drawn(cx, format!("canvas-sender-{ix}-3")).expect("row 3 is drawn");
    cx.simulate_mouse_move(row.center(), None, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |v, _| v.hovered_sender()), Some((ix, 3)));
    let actions = drawn(cx, format!("canvas-sender-actions-{ix}-3")).expect("hover actions");
    let hovered = drawn(cx, format!("canvas-sender-{ix}-3")).unwrap();
    assert_eq!(hovered.size, row.size, "nothing reflows");
    assert!(actions.right() <= hovered.right() + gpui::px(0.5));
    assert!(actions.top() >= hovered.top() - gpui::px(0.5));
    // Every action is there; Unsubscribe is not (no List-Unsubscribe).
    let offered = view.read_with(cx, |v, cx| v.sender_actions(ix, 3, cx));
    assert_eq!(offered.len(), 5, "{offered:?}");
    assert!(offered.contains(&canvas::RowAction::Archive));
    assert!(offered.contains(&canvas::RowAction::Trash));
    assert!(offered.contains(&canvas::RowAction::Snooze));
    assert!(offered.contains(&canvas::RowAction::Open));
    assert!(
        offered
            .iter()
            .any(|a| matches!(a, canvas::RowAction::Read(_)))
    );
    for slug in ["archive", "trash", "read", "snooze", "open"] {
        assert!(
            drawn(cx, format!("canvas-sender-{slug}-{ix}-3")).is_some(),
            "{slug} button"
        );
    }
    assert!(drawn(cx, format!("canvas-sender-unsubscribe-{ix}-3")).is_none());
}

#[gpui::test]
fn archiving_from_a_sender_row_archives_its_conversations_and_the_row_goes(
    cx: &mut TestAppContext,
) {
    let (view, _fake, cx) = open_demo(cx);
    let ix = on_sender_group(&view, cx);
    let before = view.read_with(cx, |v, _| v.shown_senders(ix));
    let threads = row_threads(&view, cx, ix, 0);
    assert!(!threads.is_empty());
    assert!(
        summaries(cx, &threads)
            .iter()
            .all(|s| has_label(s, rumomail_core::system_labels::INBOX))
    );
    let badge = cx
        .update(|_, cx| canvas::sidebar_entry(cx))
        .and_then(|e| e.badge);
    let archive =
        drawn(cx, format!("canvas-sender-archive-{ix}-0")).expect("the archive button is drawn");
    cx.simulate_click(archive.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    // Every conversation of the row is archived through the mailbox.
    assert!(
        summaries(cx, &threads)
            .iter()
            .all(|s| !has_label(s, rumomail_core::system_labels::INBOX)),
        "the row's conversations left the Inbox"
    );
    // The row is gone from the card (and its counts); the next is selected.
    let after = view.read_with(cx, |v, _| v.shown_senders(ix));
    assert_eq!(after.len(), before.len() - 1);
    assert!(!after.contains(&0));
    assert_eq!(
        view.read_with(cx, |v, _| v.selected_sender()),
        Some((ix, 1))
    );
    // The mailbox kept the undo, which brings the mail and the row back.
    cx.update(|_, cx| AppState::mailbox(cx).update(cx, |m, cx| m.undo(cx)));
    cx.run_until_parked();
    assert!(
        summaries(cx, &threads)
            .iter()
            .all(|s| has_label(s, rumomail_core::system_labels::INBOX))
    );
    assert_eq!(view.read_with(cx, |v, _| v.shown_senders(ix)), before);
    // "Can wait" mail is not what the badge counts: it is as it was.
    assert_eq!(
        cx.update(|_, cx| canvas::sidebar_entry(cx))
            .and_then(|e| e.badge),
        badge
    );
}

#[gpui::test]
fn keys_act_on_the_selected_sender_row(cx: &mut TestAppContext) {
    let (view, _fake, cx) = open_demo(cx);
    let opened: Rc<RefCell<Vec<rumomail_core::ThreadKey>>> = Rc::default();
    let sink = opened.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &CanvasViewEvent, _| {
            if let CanvasViewEvent::OpenThread(key) = event {
                sink.borrow_mut().push(key.clone());
            }
        })
        .detach();
    });
    let ix = on_sender_group(&view, cx);
    keys(cx, "j");
    let second = row_threads(&view, cx, ix, 1);
    // shift-i / shift-u: read and unread, every conversation of the row.
    keys(cx, "shift-i");
    assert!(summaries(cx, &second).iter().all(|s| !s.unread));
    keys(cx, "shift-u");
    assert!(summaries(cx, &second).iter().all(|s| s.unread));
    assert_eq!(
        view.read_with(cx, |v, _| v.selected_sender()),
        Some((ix, 1)),
        "reading keeps the row"
    );
    // #: to Trash, and the row goes.
    keys(cx, "#");
    assert!(
        summaries(cx, &second)
            .iter()
            .all(|s| has_label(s, rumomail_core::system_labels::TRASH))
    );
    assert!(!view.read_with(cx, |v, _| v.shown_senders(ix)).contains(&1));
    assert_eq!(
        view.read_with(cx, |v, _| v.selected_sender()),
        Some((ix, 2))
    );
    // h: the snooze picker, here, for all of the row's conversations.
    let third = row_threads(&view, cx, ix, 2);
    keys(cx, "h");
    let picker = view
        .read_with(cx, |v, _| v.sender_snooze_picker().cloned())
        .expect("h opens the snooze picker on the row");
    assert_eq!(picker.read_with(cx, |p, _| p.targets().to_vec()), third);
    keys(cx, "enter");
    assert!(view.read_with(cx, |v, _| v.sender_snooze_picker().is_none()));
    assert!(
        summaries(cx, &third)
            .iter()
            .all(|s| s.local.snoozed_until.is_some()),
        "enter snoozed them"
    );
    assert!(!view.read_with(cx, |v, _| v.shown_senders(ix)).contains(&2));
    // e: archive.
    assert_eq!(
        view.read_with(cx, |v, _| v.selected_sender()),
        Some((ix, 3))
    );
    let fourth = row_threads(&view, cx, ix, 3);
    keys(cx, "e");
    assert!(
        summaries(cx, &fourth)
            .iter()
            .all(|s| !has_label(s, rumomail_core::system_labels::INBOX))
    );
    // enter: open the selected row's conversation.
    assert_eq!(
        view.read_with(cx, |v, _| v.selected_sender()),
        Some((ix, 4))
    );
    let fifth = row_threads(&view, cx, ix, 4);
    keys(cx, "enter");
    assert_eq!(opened.borrow().as_slice(), &fifth[..1]);
    // The canvas's own keys still work there.
    keys(cx, "j");
    keys(cx, "k");
    assert_eq!(view.read_with(cx, |v, _| v.cursor()), ix);
}

#[gpui::test]
fn right_clicking_a_sender_row_opens_its_menu(cx: &mut TestAppContext) {
    let (view, _fake, cx) = open_demo(cx);
    let ix = on_sender_group(&view, cx);
    let row = drawn(cx, format!("canvas-sender-{ix}-2")).expect("row 2 is drawn");
    cx.simulate_mouse_down(
        row.center(),
        gpui::MouseButton::Right,
        gpui::Modifiers::none(),
    );
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, _| v.selected_sender()),
        Some((ix, 2)),
        "a right click selects the row"
    );
    let menu = view
        .read_with(cx, |v, _| v.sender_menu().cloned())
        .expect("a menu");
    let labels: Vec<String> = menu.read_with(cx, |m, _| {
        m.labels().iter().map(|l| l.to_string()).collect()
    });
    let read = if labels.contains(&"Mark as read".to_owned()) {
        "Mark as read"
    } else {
        "Mark as unread"
    };
    assert_eq!(
        labels,
        [
            "Open",
            "Archive",
            "Move to Trash",
            read,
            "Snooze…",
            "Always skip the inbox for this sender",
            "Block sender",
        ]
    );
    // Block sender (the last item): the contact card's block, the row goes.
    let threads = row_threads(&view, cx, ix, 2);
    keys(cx, "up");
    assert_eq!(
        menu.read_with(cx, |m, _| m.selected_label()).as_deref(),
        Some("Block sender")
    );
    keys(cx, "enter");
    assert!(view.read_with(cx, |v, _| v.sender_menu().is_none()));
    assert!(!view.read_with(cx, |v, _| v.shown_senders(ix)).contains(&2));
    assert!(
        summaries(cx, &threads)
            .iter()
            .all(|s| !has_label(s, rumomail_core::system_labels::INBOX)),
        "their Inbox mail went to Trash"
    );
}

#[gpui::test]
fn only_mail_with_a_list_unsubscribe_header_offers_unsubscribe(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(40);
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
    hang_guard::arm();
    let fake = cx.update(demo::install_demo_blocking);
    // The first sender's newest conversation carries the header.
    let store = cx.update(|cx| AppState::store(cx));
    let accounts = store.list_accounts().unwrap();
    let doc = fake
        .doc(&DocId::briefing(canvas::model::today()))
        .unwrap()
        .unwrap();
    let first = doc
        .blocks
        .iter()
        .find_map(|n| match &n.block {
            Block::SenderStack { senders, .. } => Some(senders[0].threads[0].clone()),
            _ => None,
        })
        .unwrap();
    let listed = canvas::model::thread_key(&first, &accounts).unwrap();
    provider.set_unsubscribe(
        &listed,
        rumomail_core::unsubscribe::UnsubscribeInfo {
            url: Some("https://lists.example.com/u/abc123".into()),
            mailto: None,
            one_click: true,
        },
    );
    let (view, cx) = open_view(cx);
    let ix = on_sender_group(&view, cx);
    let offered = |row: usize, cx: &mut VisualTestContext| {
        view.read_with(cx, |v, cx| v.sender_actions(ix, row, cx))
    };
    assert_eq!(
        offered(0, cx).first(),
        Some(&canvas::RowAction::Unsubscribe)
    );
    assert!(!offered(1, cx).contains(&canvas::RowAction::Unsubscribe));
    assert!(drawn(cx, format!("canvas-sender-unsubscribe-{ix}-0")).is_some());
    // The menu offers it on that row only.
    let labels = |row: usize, cx: &mut VisualTestContext| -> Vec<String> {
        let bounds = drawn(cx, format!("canvas-sender-{ix}-{row}")).unwrap();
        cx.simulate_mouse_down(
            bounds.center(),
            gpui::MouseButton::Right,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        let menu = view.read_with(cx, |v, _| v.sender_menu().cloned()).unwrap();
        let labels = menu.read_with(cx, |m, _| {
            m.labels().iter().map(|l| l.to_string()).collect()
        });
        keys(cx, "escape");
        labels
    };
    assert!(labels(0, cx).contains(&"Unsubscribe…".to_owned()));
    assert!(!labels(1, cx).contains(&"Unsubscribe…".to_owned()));
    // The button asks first; confirming sends the request and archives.
    keys(cx, "k");
    assert_eq!(
        view.read_with(cx, |v, _| v.selected_sender()),
        Some((ix, 0))
    );
    let button = drawn(cx, format!("canvas-sender-unsubscribe-{ix}-0")).unwrap();
    cx.simulate_click(button.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, _| v.sender_confirm().is_some()));
    assert!(provider.unsubscribe_calls().is_empty(), "nothing yet");
    keys(cx, "enter");
    assert!(view.read_with(cx, |v, _| v.sender_confirm().is_none()));
    let calls = provider.unsubscribe_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, listed);
    assert!(!view.read_with(cx, |v, _| v.shown_senders(ix)).contains(&0));
    assert!(
        summaries(cx, &[listed])
            .iter()
            .all(|s| !has_label(s, rumomail_core::system_labels::INBOX))
    );
}

/// The suggestions band above today's briefing is in reach of the block
/// keys: `k` from the first block goes up into it, `j`/`k` walk its
/// suggestions, `enter` accepts, `d` dismisses, `t` opens "Tell RumoMail",
/// `j` off its last suggestion comes back to the blocks.
#[gpui::test]
fn the_suggestions_band_is_in_reach_of_the_block_keys(cx: &mut TestAppContext) {
    use rumomail_app::integration::learning::LearningStack;
    use rumomail_core::learn::{Suggestion, SuggestionKind, SuggestionOrigin, SuggestionState};
    use rumomail_core::store::MailStore as _;

    let (view, _fake, cx) = open_demo(cx);
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(rumomail_store::SqliteStore::open_in_memory().unwrap());
    let account = store
        .insert_account(&rumomail_core::model::NewAccount::gmail_api(
            "me@example.com",
            "Me",
        ))
        .unwrap()
        .id;
    let provider = DemoProvider::with_size(10);
    let stack = Arc::new(LearningStack::new(
        store.clone(),
        store.clone(),
        provider.service(),
        None,
        Arc::new(parking_lot::RwLock::new(rumomail_core::config::AppConfig {
            paths: rumomail_core::config::Paths::at(dir.path()),
            ..Default::default()
        })),
        None,
        Arc::new(|| false),
    ));
    let now = rumomail_core::Timestamp::now();
    let suggestion = |kind, target: &str, confidence| Suggestion {
        id: Suggestion::key(kind, Some(account), target, None),
        kind,
        account: Some(account),
        target: target.into(),
        label: None,
        label_name: None,
        reason: "You ignored 13 of 13 emails from it in the last month".into(),
        confidence,
        evidence: 13,
        state: SuggestionState::Open,
        origin: SuggestionOrigin::Patterns,
        created_at: now,
        updated_at: now,
        example: None,
    };
    let first = suggestion(SuggestionKind::SkipInbox, "ci@build.dev", 0.95);
    let second = suggestion(SuggestionKind::MarkRead, "news@letter.io", 0.9);
    let third = suggestion(SuggestionKind::SkipInbox, "alerts@ops.dev", 0.85);
    for s in [&first, &second, &third] {
        stack.learn.upsert_suggestion(s).unwrap();
    }
    cx.update(|_, cx| {
        rumomail_app::ui::learn::install(
            rumomail_app::ui::learn::LearnDeps {
                stack: stack.clone(),
                notify: Arc::new(|_| false),
                clock: Arc::new(rumomail_core::Timestamp::now),
                launch_delay: std::time::Duration::from_secs(3600),
            },
            cx,
        );
    });
    cx.run_until_parked();
    let hub = cx.update(|_, cx| rumomail_app::ui::learn::hub(cx)).unwrap();
    let items = hub.read_with(cx, |h, _| h.band_items());
    assert_eq!(
        items,
        [first.id.clone(), second.id.clone(), third.id.clone()]
    );
    let focus = |cx: &mut VisualTestContext| hub.read_with(cx, |h, _| h.band_focus());

    // Into the band from the first block, onto its last suggestion.
    assert_eq!(view.read_with(cx, |v, _| v.cursor()), 0);
    keys(cx, "k");
    assert_eq!(focus(cx), Some(third.id.clone()));
    keys(cx, "k k k");
    assert_eq!(focus(cx), Some(first.id.clone()), "k stops at the top");
    assert_eq!(
        view.read_with(cx, |v, _| v.cursor()),
        0,
        "the blocks stay put"
    );

    // `enter` accepts the one under the keyboard; the next takes its place.
    keys(cx, "enter");
    let state = |id: &str| {
        stack
            .learn
            .list_suggestions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
            .map(|s| s.state)
    };
    assert_eq!(state(&first.id), Some(SuggestionState::Accepted));
    assert_eq!(focus(cx), Some(second.id.clone()));
    // `d` dismisses.
    keys(cx, "d");
    assert_eq!(state(&second.id), Some(SuggestionState::Dismissed));
    assert_eq!(focus(cx), Some(third.id.clone()));
    // `t` opens "Tell RumoMail" under it; escape closes it, back in the band.
    keys(cx, "t");
    assert_eq!(
        hub.read_with(cx, |h, _| h.reply_for().map(str::to_owned)),
        Some(third.id.clone())
    );
    keys(cx, "escape");
    assert!(hub.read_with(cx, |h, _| h.reply.is_none()));
    assert_eq!(focus(cx), Some(third.id.clone()));
    // `j` off the last suggestion: back on the first block; j/k as before.
    keys(cx, "j");
    assert_eq!(focus(cx), None);
    assert_eq!(view.read_with(cx, |v, _| v.cursor()), 0);
    keys(cx, "j");
    assert_eq!(view.read_with(cx, |v, _| v.cursor()), 1);
    // `t` outside the band is still Today, `escape` leaves the band.
    keys(cx, "k k");
    assert_eq!(focus(cx), Some(third.id.clone()));
    keys(cx, "escape");
    assert_eq!(focus(cx), None);
}
