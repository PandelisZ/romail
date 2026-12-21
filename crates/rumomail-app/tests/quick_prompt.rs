//! The quick prompt (`cmd-p`), driven by keystrokes through the shell on
//! the demo provider, with the scripted Canvas agent (`FakeCanvas`) as the
//! assistant and a scriptable AI engine.

mod support;

use gpui::{Entity, Focusable, Modifiers, TestAppContext, VisualTestContext};
use rumomail_app::ui::canvas::demo;
use rumomail_app::ui::composer::send;
use rumomail_app::ui::quick_prompt::route::Route;
use rumomail_app::ui::quick_prompt::{Phase, QuickPrompt};
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};
use rumomail_canvas::Canvas as _;
use rumomail_canvas::actions::ActionRecord;
use rumomail_canvas::blocks::{Block, inline_text};
use rumomail_canvas::fake::{FakeCanvas, Script};
use rumomail_core::ThreadKey;
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::store::MailStore;
use std::sync::Arc;
use support::*;

/// The shell with the scripted Canvas agent installed (the assistant).
fn open_with_agent<'a>(
    ai: &TestAi,
    cx: &'a mut TestAppContext,
) -> (Entity<Shell>, Arc<FakeCanvas>, &'a mut VisualTestContext) {
    let (shell, _provider, cx) = open_with_ai(ai, cx);
    let fake = cx.update(|_, cx| demo::install_demo_blocking(cx));
    cx.run_until_parked();
    (shell, fake, cx)
}

fn prompt(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<QuickPrompt> {
    shell
        .read_with(cx, |shell, _| shell.overlay_as::<QuickPrompt>())
        .expect("the quick prompt is open")
}

fn field_text(view: &Entity<QuickPrompt>, cx: &mut VisualTestContext) -> String {
    view.read_with(cx, |view, cx| view.input().read(cx).text().to_owned())
}

fn open_thread(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<ThreadKey> {
    shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).open_thread().cloned()
    })
}

fn click(cx: &mut VisualTestContext, selector: &str) {
    let at = cx
        .debug_bounds(Box::leak(selector.to_owned().into_boxed_str()))
        .unwrap_or_else(|| panic!("{selector} is drawn"))
        .center();
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
}

fn search(store: &Arc<dyn MailStore>, text: &str) -> Vec<ThreadKey> {
    store
        .list_threads(
            &ThreadQuery::new(AccountScope::All, MailboxView::Search(text.to_owned())),
            &PageRequest::top(20),
        )
        .unwrap()
        .threads
        .into_iter()
        .map(|thread| thread.key)
        .collect()
}

/// The conversations matching `text` that are in the inbox.
fn in_inbox(store: &Arc<dyn MailStore>, text: &str) -> Vec<ThreadKey> {
    let keys = search(store, text);
    store
        .get_thread_summaries(&keys)
        .unwrap()
        .into_iter()
        .filter(|t| t.label_ids.iter().any(|l| l.as_str() == "INBOX"))
        .map(|t| t.key)
        .collect()
}

fn store(cx: &mut VisualTestContext) -> Arc<dyn MailStore> {
    cx.update(|_, cx| rumomail_app::state::AppState::store(cx))
}

#[gpui::test]
fn cmd_p_opens_the_bar_and_escape_closes_it_and_gives_focus_back(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _fake, cx) = open_with_agent(&ai, cx);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    keys(cx, "cmd-p");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::QuickPrompt));
    let view = prompt(&shell, cx);
    // The caret is ready in the field.
    let typing = cx.update(|window, cx| {
        view.read(cx)
            .input()
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    });
    assert!(typing, "the field has the keyboard");
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // From the reader, back to the reader.
    keys(cx, "enter");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    keys(cx, "cmd-p");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::QuickPrompt));
    // `cmd-p` again closes it too.
    keys(cx, "cmd-p");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
}

#[gpui::test]
fn cmd_p_works_from_every_main_view(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _fake, cx) = open_with_agent(&ai, cx);
    // The assistant panel.
    keys(cx, "cmd-j");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::AiPanel));
    keys(cx, "cmd-p");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::QuickPrompt));
    keys(cx, "escape");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::AiPanel));
    // Over the search bar: the bar takes its place.
    keys(cx, "escape");
    keys(cx, "/");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Search));
    keys(cx, "cmd-p");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::QuickPrompt));
    keys(cx, "escape");
    // The search view (a committed search in the list).
    keys(cx, "/");
    type_text(cx, "hadley");
    keys(cx, "enter");
    assert!(
        title(&shell, cx).contains("hadley"),
        "{}",
        title(&shell, cx)
    );
    keys(cx, "cmd-p");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::QuickPrompt));
    let place = prompt(&shell, cx).read_with(cx, |view, _| view.context().place.clone());
    assert!(
        place.contains("hadley"),
        "the context names the search: {place}"
    );
    keys(cx, "escape");
    // The Canvas.
    keys(cx, "g b");
    assert!(shell.read_with(cx, |shell, _| shell.is_canvas_open()));
    keys(cx, "cmd-p");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::QuickPrompt));
    let place = prompt(&shell, cx).read_with(cx, |view, _| view.context().place.clone());
    assert_eq!(place, "Canvas");
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
}

#[gpui::test]
fn a_plain_search_lists_results_without_the_ai_and_enter_opens_one(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, fake, cx) = open_with_agent(&ai, cx);
    let runs_before = fake.list_docs(usize::MAX).unwrap().len();
    keys(cx, "cmd-p");
    type_text(cx, "hadley");
    let view = prompt(&shell, cx);
    let (route, results) = view.read_with(cx, |view, _| {
        (
            view.route(),
            view.results()
                .iter()
                .map(|t| t.key.clone())
                .collect::<Vec<_>>(),
        )
    });
    assert_eq!(route, Route::Search);
    assert!(!results.is_empty(), "the demo has the Hadley invoice");
    assert_eq!(results, search(&store(cx), "hadley")[..results.len()]);
    assert!(
        cx.debug_bounds("quick-prompt-row-0-content").is_some(),
        "rows drawn"
    );
    // No AI at all: not the engine, not the agent.
    assert_eq!(ai.request_count(), 0);
    assert_eq!(fake.list_docs(usize::MAX).unwrap().len(), runs_before);
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(open_thread(&shell, cx), Some(results[0].clone()));
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    // A search hit keeps the list's view.
    assert_eq!(title(&shell, cx), "Inbox");
}

#[gpui::test]
fn show_all_in_list_moves_the_search_to_the_list(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _fake, cx) = open_with_agent(&ai, cx);
    keys(cx, "cmd-p");
    type_text(cx, "hadley");
    keys(cx, "cmd-enter");
    assert_eq!(overlay(&shell, cx), None);
    let view = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).query().view.clone()
    });
    assert_eq!(view, MailboxView::Search("hadley".into()));
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    assert_eq!(ai.request_count(), 0);
}

#[gpui::test]
fn a_question_goes_to_the_agent_and_the_answer_streams_in(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, fake, cx) = open_with_agent(&ai, cx);
    fake.set_responder(None);
    fake.set_script(Script::Hang);
    // Something is open: it goes along as context.
    keys(cx, "enter");
    let thread = open_thread(&shell, cx).expect("a thread is open");
    keys(cx, "cmd-p");
    type_text(cx, "what does this need from me?");
    let view = prompt(&shell, cx);
    assert_eq!(view.read_with(cx, |v, _| v.route()), Route::Ask);
    keys(cx, "enter");
    view.read_with(cx, |view, _| {
        assert_eq!(view.question(), Some("what does this need from me?"));
        assert!(view.is_running(), "working");
    });
    assert_eq!(
        field_text(&view, cx),
        "",
        "the field is free for the next one"
    );
    assert!(cx.debug_bounds("quick-prompt-question").is_some());
    let run = view.read_with(cx, |v, _| v.run()).expect("the run started");

    // The ask is on the quick prompts page, the context just above it:
    // the open conversation as a link, no mail text.
    let doc = fake
        .list_docs(usize::MAX)
        .unwrap()
        .into_iter()
        .find(|d| d.title == rumomail_app::ui::quick_prompt::DOC_TITLE)
        .expect("the quick prompts page");
    let doc = fake.doc(&doc.id).unwrap().unwrap();
    let ask = doc
        .blocks
        .iter()
        .position(
            |n| matches!(&n.block, Block::Ask { prompt, .. } if prompt.starts_with("what does")),
        )
        .expect("the question is on the page");
    let Block::Paragraph { text } = &doc.blocks[ask - 1].block else {
        panic!("the context sits above the question");
    };
    assert!(inline_text(text).contains("conversation 1"));
    let linked: Vec<_> = doc.blocks[ask - 1].block.thread_refs();
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].thread, thread.thread_id);

    // The answer arrives in steps.
    fake.stream(&run, "It needs", false).unwrap();
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.answer_text(), "It needs");
        assert!(view.is_running());
    });
    fake.stream(&run, "It needs your signature by Friday.", true)
        .unwrap();
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.answer_text(), "It needs your signature by Friday.");
        assert_eq!(view.phase(), Some(&Phase::Done));
    });
    assert!(cx.debug_bounds("quick-prompt-answer").is_some());
    // The canvas agent answered, not the plain AI engine.
    assert_eq!(ai.request_count(), 0);
}

#[gpui::test]
fn escape_and_cmd_period_stop_a_running_request(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, fake, cx) = open_with_agent(&ai, cx);
    fake.set_responder(None);
    fake.set_script(Script::Hang);
    keys(cx, "cmd-p");
    type_text(cx, "what is new?");
    keys(cx, "enter");
    let view = prompt(&shell, cx);
    assert!(view.read_with(cx, |v, _| v.is_running()));
    keys(cx, "cmd-.");
    assert_eq!(
        view.read_with(cx, |v, _| v.phase().cloned()),
        Some(Phase::Cancelled)
    );
    assert_eq!(
        overlay(&shell, cx),
        Some(OverlayKind::QuickPrompt),
        "still open"
    );
    // Escape stops first, then closes.
    type_text(cx, "anything else?");
    keys(cx, "enter");
    assert!(view.read_with(cx, |v, _| v.is_running()));
    keys(cx, "escape");
    assert_eq!(
        view.read_with(cx, |v, _| v.phase().cloned()),
        Some(Phase::Cancelled)
    );
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::QuickPrompt));
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
}

#[gpui::test]
fn conversations_the_agent_found_are_rows_and_enter_opens_one(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _fake, cx) = open_with_agent(&ai, cx);
    keys(cx, "cmd-p");
    type_text(cx, "find the hadley invoice");
    keys(cx, "enter");
    let view = prompt(&shell, cx);
    let found: Vec<ThreadKey> = view.read_with(cx, |view, _| {
        assert_eq!(view.phase(), Some(&Phase::Done));
        assert!(
            view.answer_text().contains("Found"),
            "{}",
            view.answer_text()
        );
        view.found().iter().filter_map(|f| f.key.clone()).collect()
    });
    assert!(!found.is_empty(), "the agent named conversations");
    assert!(cx.debug_bounds("quick-prompt-row-0-content").is_some());
    // down moves into the rows; j/k move; enter opens and closes.
    keys(cx, "down");
    assert!(cx.update(|window, cx| view.read(cx).results_focused(window)));
    assert_eq!(view.read_with(cx, |v, _| v.selected()), 0);
    if found.len() > 1 {
        keys(cx, "j");
        assert_eq!(view.read_with(cx, |v, _| v.selected()), 1);
        keys(cx, "k");
        assert_eq!(view.read_with(cx, |v, _| v.selected()), 0);
    }
    keys(cx, "k");
    assert!(
        cx.update(|window, cx| !view.read(cx).results_focused(window)),
        "up from the first row goes back to the field"
    );
    keys(cx, "down");
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(open_thread(&shell, cx), Some(found[0].clone()));
    // The list shows where it is.
    assert_eq!(
        cursor_thread(&shell, cx).key,
        found[0],
        "revealed in the list"
    );
}

#[gpui::test]
fn an_agent_action_shows_with_undo_and_undo_puts_it_back(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, fake, cx) = open_with_agent(&ai, cx);
    let store = store(cx);
    let before = in_inbox(&store, "hadley");
    assert!(!before.is_empty(), "the invoice starts in the inbox");
    keys(cx, "cmd-p");
    type_text(cx, "archive hadley");
    keys(cx, "enter");
    let view = prompt(&shell, cx);
    let actions = view.read_with(cx, |view, _| view.actions().to_vec());
    assert_eq!(actions.len(), 1, "one action in the log");
    assert!(actions[0].undone_at.is_none());
    let ActionRecord::Mail(mail) = &actions[0].record else {
        panic!("a mail action");
    };
    let archived: Vec<ThreadKey> = mail
        .threads
        .iter()
        .map(|(account, thread)| ThreadKey::new(*account, thread.clone()))
        .collect();
    assert!(!archived.is_empty());
    let left = in_inbox(&store, "hadley");
    assert!(
        archived
            .iter()
            .all(|key| before.contains(key) && !left.contains(key)),
        "archived through the mail service"
    );
    assert!(cx.debug_bounds("quick-prompt-action-0").is_some());
    click(cx, "quick-prompt-undo-0-label");
    let actions = view.read_with(cx, |view, _| view.actions().to_vec());
    assert!(actions[0].undone_at.is_some(), "marked undone");
    assert_eq!(fake.undone(), vec![actions[0].id]);
    assert_eq!(in_inbox(&store, "hadley"), before, "back in the inbox");
    assert!(
        cx.debug_bounds("quick-prompt-undo-0-label").is_none(),
        "no second undo"
    );
    assert!(toasts(&shell, cx).iter().any(|t| t == "Undone"));
}

#[gpui::test]
fn open_in_assistant_carries_the_conversation_over(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _fake, cx) = open_with_agent(&ai, cx);
    keys(cx, "cmd-p");
    type_text(cx, "find the hadley invoice");
    keys(cx, "enter");
    click(cx, "quick-prompt-open-assistant-label");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::AiPanel));
    let conversation = shell.read_with(cx, |shell, cx| {
        shell.ai_panel().read(cx).conversation().to_vec()
    });
    assert_eq!(conversation.len(), 1);
    assert_eq!(conversation[0].question, "find the hadley invoice");
    assert!(
        conversation[0].answer.contains("Found"),
        "{}",
        conversation[0].answer
    );
    assert!(
        conversation[0].answer.contains("Invoice"),
        "the rows go along"
    );
}

#[gpui::test]
fn without_the_assistant_search_and_commands_still_work(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_available(false);
    // No canvas installed either.
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    keys(cx, "cmd-p");
    let view = prompt(&shell, cx);
    assert!(view.read_with(cx, |v, _| v.issue().is_some()));
    assert!(
        cx.debug_bounds("quick-prompt-setup").is_some(),
        "says where to set it up"
    );
    // A question is a search now, and the commands that match are offered.
    type_text(cx, "archive");
    view.read_with(cx, |view, _| {
        assert_eq!(view.route(), Route::Search);
        assert!(
            view.command_titles().contains(&"Archive"),
            "{:?}",
            view.command_titles()
        );
    });
    assert!(cx.debug_bounds("quick-prompt-command-0-content").is_some());
    keys(cx, "cmd-a backspace");
    type_text(cx, "hadley");
    assert!(
        !view.read_with(cx, |v, _| v.results().is_empty()),
        "search works"
    );
    assert_eq!(ai.request_count(), 0);
    // A command row runs the command.
    keys(cx, "cmd-a backspace");
    type_text(cx, "archive");
    let before = cursor_thread(&shell, cx).key;
    let at = view.read_with(cx, |view, _| {
        view.rows()
            .iter()
            .position(|row| matches!(row, rumomail_app::ui::quick_prompt::Row::Command(0)))
            .unwrap()
    });
    keys(cx, "down");
    for _ in 0..at {
        keys(cx, "j");
    }
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    assert!(
        store(cx)
            .get_thread_summaries(std::slice::from_ref(&before))
            .unwrap()
            .iter()
            .all(|t| !t.label_ids.iter().any(|l| l.as_str() == "INBOX")),
        "Archive ran on the highlighted conversation"
    );
}

#[gpui::test]
fn up_in_an_empty_field_recalls_earlier_prompts(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _fake, cx) = open_with_agent(&ai, cx);
    keys(cx, "cmd-p");
    type_text(cx, "hadley");
    keys(cx, "enter");
    keys(cx, "cmd-p");
    type_text(cx, "find the hadley invoice");
    keys(cx, "enter");
    keys(cx, "escape");
    keys(cx, "cmd-p");
    let view = prompt(&shell, cx);
    assert_eq!(
        view.read_with(cx, |v, _| v.history().to_vec()),
        vec!["find the hadley invoice".to_owned(), "hadley".to_owned()]
    );
    keys(cx, "up");
    assert_eq!(field_text(&view, cx), "find the hadley invoice");
    keys(cx, "up");
    assert_eq!(field_text(&view, cx), "hadley");
    keys(cx, "down");
    assert_eq!(field_text(&view, cx), "find the hadley invoice");
    keys(cx, "down");
    assert_eq!(field_text(&view, cx), "");
    // Kept in the local store only.
    let saved = store(cx).get_setting("ui.quick_prompt.history").unwrap();
    assert!(saved.is_some_and(|raw| raw.contains("hadley")));
}

#[gpui::test]
fn cmd_p_does_nothing_inside_the_composer_body(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _fake, cx) = open_with_agent(&ai, cx);
    keys(cx, "c");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    let composer = cx.update(|_, cx| send::open_composers(cx)).remove(0);
    let body = composer.read_with(cx, |c, _| c.body().clone());
    cx.update(|window, cx| {
        let handle = body.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    });
    type_text(cx, "hello");
    keys(cx, "cmd-p");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    assert_eq!(body.read_with(cx, |b, _| b.text().to_owned()), "hello");
    assert!(cx.update(|window, cx| body.read(cx).focus_handle(cx).is_focused(window)));
}
