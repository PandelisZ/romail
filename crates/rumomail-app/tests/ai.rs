//! Window-level tests of the AI panel, the thread summary, triage, and the
//! AI strip in the composer, against the demo provider and a scriptable
//! engine.

mod support;

use gpui::{Entity, TestAppContext, VisualTestContext};
use rumomail_app::ui::ai_panel::compose::{AiComposer, AssistPhase};
use rumomail_app::ui::ai_panel::summary::Summaries;
use rumomail_app::ui::ai_panel::{AiCommand, AiPanel, AiRunState, TriageItemState, ai_status};
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};
use rumomail_core::ai::{AiEvent, AiOutput, AiStatus, AiTask, RewriteStyle, TriageAction};
use rumomail_core::query::{AccountScope, ThreadQuery};
use rumomail_core::store::MailStore;
use support::*;

fn panel(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<AiPanel> {
    shell.read_with(cx, |shell, _| shell.ai_panel().clone())
}

fn run(shell: &Entity<Shell>, command: AiCommand, cx: &mut VisualTestContext) {
    let panel = panel(shell, cx);
    panel.update(cx, |panel, cx| panel.run(command, cx));
    cx.run_until_parked();
}

fn draft(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<AiComposer> {
    panel(shell, cx)
        .read_with(cx, |panel, _| panel.draft().cloned())
        .expect("the reply composer is open")
}

fn body_text(view: &Entity<AiComposer>, cx: &mut VisualTestContext) -> String {
    view.read_with(cx, |view, cx| {
        view.composer().read(cx).body().read(cx).text().to_owned()
    })
}

fn inbox_count(provider: &rumomail_app::demo::DemoProvider) -> u64 {
    provider
        .count_threads(&ThreadQuery::inbox(AccountScope::All))
        .unwrap()
}

// ---------------------------------------------------------------------------
// Summary
// ---------------------------------------------------------------------------

#[gpui::test]
fn the_summary_streams_into_the_card_and_can_be_stopped(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_hold(true);
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    let thread = cursor_thread(&shell, cx);
    let panel = panel(&shell, cx);

    keys(cx, "cmd-shift-s");
    assert_eq!(
        panel.read_with(cx, |p, _| p.state().clone()),
        AiRunState::Running
    );
    let held = ai.last_held();
    let AiTask::Summarize { thread: sent, .. } = &held.request.task else {
        panic!("expected a summarize task, got {:?}", held.request.task);
    };
    assert_eq!(sent.subject, thread.subject);
    assert!(!sent.messages.is_empty());

    // Deltas show up as they arrive, in the panel and in the shared card.
    held.delta("Priya wants ");
    cx.run_until_parked();
    assert_eq!(
        panel.read_with(cx, |p, _| p.output().to_owned()),
        "Priya wants "
    );
    held.delta("a decision by Friday.");
    cx.run_until_parked();
    let summaries = cx.update(|_, cx| Summaries::global(cx));
    summaries.read_with(cx, |summaries, _| {
        let entry = summaries.get(&thread.key).expect("an entry for the thread");
        assert_eq!(entry.text, "Priya wants a decision by Friday.");
        assert!(entry.state.is_running());
    });

    // Escape in the panel stops it and keeps what arrived.
    keys(cx, "cmd-j");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::AiPanel));
    keys(cx, "escape");
    assert!(held.cancel.is_cancelled());
    assert_eq!(
        panel.read_with(cx, |p, _| p.state().clone()),
        AiRunState::Cancelled
    );
    assert_eq!(
        panel.read_with(cx, |p, _| p.output().to_owned()),
        "Priya wants a decision by Friday."
    );
    assert_eq!(
        focused_pane(&shell, cx),
        Some(Pane::AiPanel),
        "escape stopped, it did not leave"
    );

    // The final text replaces the stream when a run completes.
    keys(cx, "cmd-shift-s");
    let held = ai.last_held();
    held.delta("partial");
    held.send(AiEvent::Done {
        output: AiOutput::Text {
            text: "The whole summary.".to_owned(),
        },
    });
    cx.run_until_parked();
    assert_eq!(
        panel.read_with(cx, |p, _| p.state().clone()),
        AiRunState::Done
    );
    assert_eq!(
        panel.read_with(cx, |p, _| p.output().to_owned()),
        "The whole summary."
    );
    // Nothing is running: escape now leaves the panel.
    keys(cx, "escape");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

// ---------------------------------------------------------------------------
// Ask
// ---------------------------------------------------------------------------

#[gpui::test]
fn questions_are_about_the_open_thread_and_carry_the_conversation(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    let thread = cursor_thread(&shell, cx);
    let panel = panel(&shell, cx);

    keys(cx, "cmd-j");
    type_text(cx, "who is involved");
    keys(cx, "enter");
    let AiTask::Ask {
        thread: sent,
        question,
        history,
    } = ai.last_request().task
    else {
        panic!("expected an ask task");
    };
    assert_eq!(sent.subject, thread.subject);
    assert_eq!(question, "who is involved");
    assert!(history.is_empty());
    let first_answer = panel.read_with(cx, |p, _| {
        assert_eq!(p.state(), &AiRunState::Done);
        assert_eq!(p.conversation().len(), 1);
        assert!(!p.conversation()[0].answer.is_empty());
        p.conversation()[0].answer.clone()
    });
    assert_eq!(
        panel.read_with(cx, |p, cx| p.input().read(cx).text().to_owned()),
        "",
        "the field is ready for the next question"
    );

    // A follow-up carries the first exchange.
    type_text(cx, "and when");
    keys(cx, "enter");
    let AiTask::Ask { history, .. } = ai.last_request().task else {
        panic!("expected an ask task");
    };
    assert_eq!(history, vec![("who is involved".to_owned(), first_answer)]);
    assert_eq!(panel.read_with(cx, |p, _| p.conversation().len()), 2);

    // Another thread starts a new conversation.
    keys(cx, "escape j cmd-j");
    type_text(cx, "what now");
    keys(cx, "enter");
    let AiTask::Ask {
        history,
        thread: sent,
        ..
    } = ai.last_request().task
    else {
        panic!("expected an ask task");
    };
    assert!(history.is_empty());
    assert_ne!(sent.subject, thread.subject);
    assert_eq!(panel.read_with(cx, |p, _| p.conversation().len()), 1);
}

#[gpui::test]
fn a_failed_answer_is_reported_in_place(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_hold(true);
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    let panel = panel(&shell, cx);
    run(&shell, AiCommand::Ask("why".into()), cx);
    ai.last_held().send(AiEvent::Failed {
        message: "Roder stopped responding.".to_owned(),
    });
    cx.run_until_parked();
    panel.read_with(cx, |p, _| {
        assert_eq!(
            p.state(),
            &AiRunState::Failed("Roder stopped responding.".into())
        );
        assert_eq!(p.conversation()[0].state, *p.state());
    });
}

// ---------------------------------------------------------------------------
// Not installed / not signed in
// ---------------------------------------------------------------------------

#[gpui::test]
fn without_roder_the_panel_explains_and_can_check_again(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_available(false);
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    let panel = panel(&shell, cx);
    assert!(matches!(
        cx.update(|_, cx| ai_status(cx)),
        Some(AiStatus::Unavailable { .. })
    ));

    // Commands do not reach the engine; they say what is wrong.
    keys(cx, "cmd-shift-s");
    assert_eq!(ai.request_count(), 0);
    panel.read_with(cx, |p, _| {
        let AiRunState::Failed(message) = p.state() else {
            panic!("expected a failure, got {:?}", p.state());
        };
        assert!(message.starts_with("Roder is not installed"), "{message}");
        assert!(message.contains("roder.sh"), "{message}");
    });
    keys(cx, "cmd-j");
    type_text(cx, "anything");
    keys(cx, "enter");
    assert_eq!(ai.request_count(), 0);

    // After installing, enter on the empty field checks again.
    ai.set_available(true);
    keys(cx, "enter");
    assert_eq!(
        cx.update(|_, cx| ai_status(cx)),
        Some(AiStatus::Available {
            version: "test".into()
        })
    );
    assert_eq!(
        panel.read_with(cx, |p, _| p.state().clone()),
        AiRunState::Idle
    );
    type_text(cx, "now it works");
    keys(cx, "enter");
    assert_eq!(ai.request_count(), 1);
    assert_eq!(
        panel.read_with(cx, |p, _| p.state().clone()),
        AiRunState::Done
    );
}

// ---------------------------------------------------------------------------
// Triage
// ---------------------------------------------------------------------------

#[gpui::test]
fn triage_suggests_for_the_visible_list_and_applies_only_on_enter(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.suggest(TriageAction::Archive, &[]);
    let (shell, provider, cx) = open_with_ai(&ai, cx);
    let panel = panel(&shell, cx);
    let before = inbox_count(&provider);
    let first = cursor_thread(&shell, cx);

    run(&shell, AiCommand::Triage, cx);
    let count = panel.read_with(cx, |p, _| {
        assert_eq!(p.state(), &AiRunState::Done);
        let items = p.triage_items();
        assert_eq!(items.len(), rumomail_app::ui::ai_panel::TRIAGE_COUNT as usize);
        assert_eq!(items[0].summary.key, first.key, "the list's own order");
        assert!(
            items
                .iter()
                .all(|item| matches!(&item.state, TriageItemState::Suggested(s) if s.action == TriageAction::Archive))
        );
        assert!(p.output().contains("Archive"));
        items.len()
    });
    // One request per conversation, each carrying that thread.
    assert_eq!(ai.request_count(), count);
    assert!(matches!(ai.last_request().task, AiTask::Triage { .. }));
    // Suggestions change nothing by themselves.
    assert_eq!(inbox_count(&provider), before);

    // Move to the second suggestion and apply it.
    keys(cx, "cmd-j down");
    assert_eq!(panel.read_with(cx, |p, _| p.triage_selected()), 1);
    let second = panel.read_with(cx, |p, _| p.triage_items()[1].summary.key.clone());
    keys(cx, "enter");
    assert_eq!(inbox_count(&provider), before - 1);
    assert!(
        !provider
            .list_threads(
                &ThreadQuery::inbox(AccountScope::All),
                &rumomail_core::query::PageRequest::top(200)
            )
            .unwrap()
            .threads
            .iter()
            .any(|thread| thread.key == second)
    );
    panel.read_with(cx, |p, _| {
        assert_eq!(
            p.triage_items()[1].state,
            TriageItemState::Applied("Archived")
        );
        assert_eq!(p.triage_selected(), 2, "on to the next open suggestion");
    });
    assert!(
        toasts(&shell, cx).iter().any(|t| t.contains("rchived")),
        "undo is offered"
    );

    // Applying the same row twice does nothing.
    keys(cx, "up enter");
    assert_eq!(inbox_count(&provider), before - 1);

    // shift-enter opens the selected conversation instead.
    keys(cx, "down shift-enter");
    let third = panel.read_with(cx, |p, _| p.triage_items()[2].summary.key.clone());
    assert_eq!(
        shell.read_with(cx, |shell, cx| shell
            .mailbox()
            .read(cx)
            .open_thread()
            .cloned()),
        Some(third)
    );
}

#[gpui::test]
fn triage_can_be_stopped_midway(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_hold(true);
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    let panel = panel(&shell, cx);
    run(&shell, AiCommand::Triage, cx);
    panel.read_with(cx, |p, _| {
        assert!(p.state().is_running());
        assert_eq!(p.triage_items()[0].state, TriageItemState::Running);
        assert_eq!(p.triage_items()[1].state, TriageItemState::Waiting);
    });
    assert_eq!(ai.request_count(), 1, "one conversation at a time");
    keys(cx, "cmd-j escape");
    assert!(ai.last_held().cancel.is_cancelled());
    panel.read_with(cx, |p, _| {
        assert_eq!(p.state(), &AiRunState::Cancelled);
        assert!(
            p.triage_items()
                .iter()
                .all(|i| i.state == TriageItemState::Waiting)
        );
    });
    cx.run_until_parked();
    assert_eq!(ai.request_count(), 1, "nothing further was started");
}

// ---------------------------------------------------------------------------
// Draft reply and rewrite in the composer
// ---------------------------------------------------------------------------

#[gpui::test]
fn a_reply_streams_into_the_composer_and_can_be_kept_redone_or_discarded(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_hold(true);
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    let thread = cursor_thread(&shell, cx);
    let panel = panel(&shell, cx);

    // Instructions typed in the panel go along.
    keys(cx, "cmd-j");
    type_text(cx, "decline politely");
    keys(cx, "cmd-shift-r");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    let view = draft(&shell, cx);
    let held = ai.last_held();
    let AiTask::DraftReply {
        thread: sent,
        instructions,
        ..
    } = &held.request.task
    else {
        panic!("expected a draft-reply task, got {:?}", held.request.task);
    };
    assert_eq!(sent.subject, thread.subject);
    assert_eq!(instructions.as_deref(), Some("decline politely"));
    assert_eq!(
        panel.read_with(cx, |p, _| p.state().clone()),
        AiRunState::Running
    );

    // The text arrives in the body as it streams.
    let before = body_text(&view, cx);
    held.delta("Thanks, but ");
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, _| v.phase().clone()),
        AssistPhase::Streaming
    );
    assert!(body_text(&view, cx).contains("Thanks, but "));
    held.send(AiEvent::Done {
        output: AiOutput::Draft {
            subject: None,
            body: "Thanks, but I have to pass this time.".to_owned(),
        },
    });
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, _| v.phase().clone()),
        AssistPhase::Review
    );
    assert_eq!(
        panel.read_with(cx, |p, _| p.state().clone()),
        AiRunState::Done
    );
    assert!(body_text(&view, cx).contains("Thanks, but I have to pass this time."));
    assert!(
        !body_text(&view, cx).contains("Thanks, but Thanks"),
        "the result replaced the stream"
    );

    // Again: the suggestion is replaced, not appended.
    keys(cx, "cmd-shift-r");
    assert_eq!(ai.request_count(), 2);
    assert!(!body_text(&view, cx).contains("pass this time"));
    let held = ai.last_held();
    held.send(AiEvent::Done {
        output: AiOutput::Draft {
            subject: None,
            body: "Sadly no, maybe next quarter.".to_owned(),
        },
    });
    cx.run_until_parked();
    assert!(body_text(&view, cx).contains("Sadly no, maybe next quarter."));

    // Escape discards the suggestion and keeps the composer open.
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    assert_eq!(
        view.read_with(cx, |v, _| v.phase().clone()),
        AssistPhase::Idle
    );
    assert_eq!(body_text(&view, cx), before);

    // Once more, and keep it this time.
    keys(cx, "cmd-shift-r");
    ai.last_held().send(AiEvent::Done {
        output: AiOutput::Draft {
            subject: None,
            body: "Happy to help.".to_owned(),
        },
    });
    cx.run_until_parked();
    keys(cx, "alt-enter");
    assert_eq!(
        view.read_with(cx, |v, _| v.phase().clone()),
        AssistPhase::Idle
    );
    assert!(body_text(&view, cx).contains("Happy to help."));
    // Nothing was sent: the composer is still open with the kept text.
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
}

/// The mouse, too: after a click on Keep the composer still has the
/// keyboard, and a blank the draft left is asked about once.
#[gpui::test]
fn a_reply_kept_with_the_mouse_can_be_sent(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_hold(true);
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    keys(cx, "cmd-j");
    keys(cx, "cmd-shift-r");
    ai.last_held().send(AiEvent::Done {
        output: AiOutput::Draft {
            subject: None,
            body: "I will be there [by when].".to_owned(),
        },
    });
    cx.run_until_parked();
    let keep = cx.debug_bounds("ai-keep-label").expect("Keep").center();
    cx.simulate_click(keep, gpui::Modifiers::default());
    cx.run_until_parked();
    let send = |cx: &mut VisualTestContext| {
        let at = cx.debug_bounds("composer-send-label").expect("Send");
        cx.simulate_click(at.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    };
    send(cx);
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    let composer = draft(&shell, cx).read_with(cx, |view, _| view.composer().clone());
    let error = composer.read_with(cx, |composer, _| composer.error().map(str::to_owned));
    assert_eq!(
        error.as_deref(),
        Some("Still to fill in: [by when]. Send again to send it.")
    );
    let shown = cx.debug_bounds("composer-error").expect("the reason shows");
    let button = cx.debug_bounds("composer-send-label").expect("Send");
    assert!(shown.bottom() <= button.top(), "above the buttons");
    send(cx);
    assert_eq!(overlay(&shell, cx), None, "it was sent");
}

#[gpui::test]
fn stopping_a_streaming_reply_removes_the_partial_text(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_hold(true);
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    keys(cx, "cmd-shift-r");
    let view = draft(&shell, cx);
    let before = body_text(&view, cx);
    let held = ai.last_held();
    held.delta("Half a sent");
    cx.run_until_parked();
    assert!(body_text(&view, cx).contains("Half a sent"));
    keys(cx, "escape");
    assert!(held.cancel.is_cancelled());
    assert_eq!(body_text(&view, cx), before);
    assert_eq!(
        overlay(&shell, cx),
        Some(OverlayKind::Composer),
        "escape stopped the draft only"
    );
}

#[gpui::test]
fn the_selection_in_the_composer_can_be_rewritten(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    // An ordinary reply, wrapped with the AI strip.
    let thread = cursor_thread(&shell, cx);
    let view = shell.update_in(cx, |shell, window, cx| {
        rumomail_app::ui::ai_panel::compose::open_reply(shell, thread.key.clone(), None, window, cx)
    });
    cx.run_until_parked();
    // The reply draft itself (default engine: instant) lands in review; keep it.
    keys(cx, "alt-enter");
    view.update(cx, |view, cx| {
        let body = view.composer().read(cx).body().clone();
        body.update(cx, |body, cx| {
            body.set_text("i can not make it tmrw sry", cx);
            body.select_all_text(cx);
        });
    });
    cx.run_until_parked();
    let requests = ai.request_count();
    ai.set_hold(true);

    // cmd-alt-r opens the style menu; a digit picks the style.
    keys(cx, "cmd-alt-r");
    assert_eq!(
        view.read_with(cx, |v, _| v.phase().clone()),
        AssistPhase::StyleMenu
    );
    assert_eq!(
        ai.request_count(),
        requests,
        "nothing is sent before a style is picked"
    );
    keys(cx, "2");
    let held = ai.last_held();
    let AiTask::Rewrite { text, style } = &held.request.task else {
        panic!("expected a rewrite task, got {:?}", held.request.task);
    };
    assert_eq!(text, "i can not make it tmrw sry");
    assert_eq!(
        *style,
        rumomail_app::ui::ai_panel::compose::REWRITE_STYLES[1].1
    );
    assert_eq!(*style, RewriteStyle::Shorter);
    assert_eq!(
        body_text(&view, cx),
        "i can not make it tmrw sry",
        "the digit was not typed"
    );

    held.send(AiEvent::Done {
        output: AiOutput::Text {
            text: "I cannot make it tomorrow, sorry.".to_owned(),
        },
    });
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, _| v.phase().clone()),
        AssistPhase::Review
    );
    assert_eq!(body_text(&view, cx), "I cannot make it tomorrow, sorry.");
    // Discard puts the original words back.
    keys(cx, "escape");
    assert_eq!(body_text(&view, cx), "i can not make it tmrw sry");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
}

/// Leftover from round 3: at 560x420 the assistant strip never overlaps the
/// composer's header or body, and both stay inside the window.
#[gpui::test]
fn the_assistant_strip_never_overlaps_the_composer_at_560_by_420(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_hold(true);
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    cx.simulate_resize(gpui::size(gpui::px(560.), gpui::px(420.)));
    cx.run_until_parked();
    keys(cx, "cmd-shift-r");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    let _view = draft(&shell, cx);
    cx.run_until_parked();
    let window = gpui::Bounds::new(
        gpui::point(gpui::px(0.), gpui::px(0.)),
        gpui::size(gpui::px(560.), gpui::px(420.)),
    );
    let check = |cx: &mut VisualTestContext, when: &str| {
        let strip = cx
            .debug_bounds("ai-assist-strip")
            .expect("the strip is drawn");
        let composer = cx
            .debug_bounds("ai-assist-composer")
            .expect("the composer is drawn");
        assert!(
            strip.bottom() <= composer.top(),
            "{when}: strip {strip:?} overlaps composer {composer:?}"
        );
        for (name, bounds) in [("strip", strip), ("composer", composer)] {
            assert!(
                bounds.top() >= window.top() && bounds.bottom() <= window.bottom() + gpui::px(0.5),
                "{when}: the {name} {bounds:?} leaves the window"
            );
        }
    };
    check(cx, "writing");
    // A suggestion under review: the strip has its buttons.
    let held = ai.last_held();
    held.delta("Thanks, Priya. ");
    held.send(AiEvent::Done {
        output: AiOutput::Draft {
            subject: None,
            body: "Thanks, Priya. Friday works for me.".to_owned(),
        },
    });
    cx.run_until_parked();
    assert_eq!(
        _view.read_with(cx, |v, _| v.phase().clone()),
        AssistPhase::Review
    );
    check(cx, "review");
}
