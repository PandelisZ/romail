//! Window-level tests of Home: what the reader shows with no conversation
//! open (a compact Canvas for today). The shell on the in-memory demo
//! mailbox, the fake Canvas engine seeded from it and a scriptable AI
//! engine; nothing reaches a real mailbox, Roder or the network.

mod support;

use gpui::{Entity, TestAppContext, VisualTestContext};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::DemoProvider;
use rumomail_app::state::{AppState, Services};
use rumomail_app::ui::ai_panel::compose::AiComposer;
use rumomail_app::ui::canvas::demo;
use rumomail_app::ui::canvas::digest::Suggestion;
use rumomail_app::ui::reader::home::{Home, HomeRow};
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};
use rumomail_canvas::DocId;
use rumomail_canvas::blocks::Block;
use rumomail_core::ai::AiTask;
use rumomail_core::config::AppConfig;
use rumomail_core::query::{AccountScope, MailboxView, ThreadQuery};
use std::sync::Arc;
use support::{TestAi, keys, overlay, type_text};

/// The shell with the demo Canvas installed, on a search that finds
/// nothing: the reader has no conversation and shows Home.
fn open_home<'a>(
    ai: &TestAi,
    cx: &'a mut TestAppContext,
) -> (Entity<Shell>, DemoProvider, &'a mut VisualTestContext) {
    support::hang_guard::arm();
    let provider = DemoProvider::with_size(60);
    let services = Services {
        store: provider.store(),
        service: provider.service(),
        ai: Arc::new(ai.clone()),
        config: AppConfig {
            demo: true,
            ..AppConfig::default()
        },
    };
    cx.update(|cx| {
        AppState::install(services, cx);
        app::init(
            &LaunchOptions {
                dark: Some(true),
                ..Default::default()
            },
            cx,
        );
        demo::install_demo_blocking(cx);
    });
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    empty_list(&shell, cx);
    (shell, provider, cx)
}

fn empty_list(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    let mailbox = shell.read_with(cx, |shell, _| shell.mailbox().clone());
    mailbox.update(cx, |mailbox, cx| {
        mailbox.set_query(
            ThreadQuery::new(
                AccountScope::All,
                MailboxView::Search("subject:zzqqxxnothing".into()),
            ),
            cx,
        )
    });
    cx.run_until_parked();
}

fn home(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<Home> {
    shell.read_with(cx, |shell, cx| shell.reader().read(cx).home().clone())
}

fn shows_home(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> bool {
    shell.read_with(cx, |shell, cx| shell.reader().read(cx).shows_home(cx))
}

fn focus_reader(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::Reader, window, cx)
    });
    cx.run_until_parked();
}

fn set_reading(cx: &mut VisualTestContext, change: impl FnOnce(&mut AppConfig)) {
    cx.update(|_, cx| {
        rumomail_app::ui::settings::prefs::update_config(cx, change);
    });
    cx.run_until_parked();
}

/// The composer overlay's wrapper, if it is open.
fn composer(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<AiComposer> {
    shell
        .read_with(cx, |shell, _| shell.overlay_as::<AiComposer>())
        .expect("a composer is open")
}

#[gpui::test]
fn home_shows_with_nothing_open_and_gives_way_to_a_conversation(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _provider, cx) = open_home(&ai, cx);
    assert!(
        shows_home(&shell, cx),
        "an empty list leaves the reader on Home"
    );
    assert!(cx.debug_bounds("reader-home").is_some(), "Home is drawn");
    assert!(cx.debug_bounds("home-summary").is_some());
    assert!(cx.debug_bounds("home-ask").is_some());

    // A conversation opens: Home goes; closing it brings Home back.
    let key = home(&shell, cx).read_with(cx, |home, _| home.waiting()[0].key.clone());
    shell.update_in(cx, |shell, window, cx| {
        shell.open_thread(key.clone(), false, window, cx)
    });
    cx.run_until_parked();
    assert!(!shows_home(&shell, cx));
    assert!(cx.debug_bounds("reader-home").is_none());
    // The list moved to a view that holds the conversation (so closing the
    // reader there would preview its cursor row); the empty search again
    // closes it.
    empty_list(&shell, cx);
    assert!(shows_home(&shell, cx));

    // Showing Home never asks the assistant anything.
    assert_eq!(ai.request_count(), 0, "Home made an AI request");
}

#[gpui::test]
fn sections_fill_from_the_briefing_and_the_waiting_list(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _provider, cx) = open_home(&ai, cx);
    let home = home(&shell, cx);
    let (digest, needs, waiting, suggestions) = home.read_with(cx, |home, _| {
        (
            home.digest().cloned().expect("today's briefing was read"),
            home.needs().to_vec(),
            home.waiting().to_vec(),
            home.suggestions(),
        )
    });
    // The demo briefing's opening, without its greeting.
    assert!(
        digest.summary.contains("need you today") && !digest.summary.starts_with("Good"),
        "{}",
        digest.summary
    );
    assert!(digest.prepared_at.is_some());
    // "Needs you": the briefing's reply-owed cards that are still unread.
    assert!(!needs.is_empty() && needs.len() <= 5, "{needs:?}");
    assert!(needs.iter().all(|n| !n.item.reason.is_empty()));
    // "Waiting on them": the user wrote last, days ago.
    assert!(!waiting.is_empty() && waiting.len() <= 5, "{waiting:?}");
    assert!(waiting.iter().all(|w| w.days >= 3), "{waiting:?}");
    // Chips: a reply, an ask, a nudge and the unread count.
    assert!(matches!(
        suggestions.first(),
        Some(Suggestion::Reply { .. })
    ));
    assert!(
        suggestions
            .iter()
            .any(|s| matches!(s, Suggestion::Ask { .. }))
    );
    assert!(
        suggestions
            .iter()
            .any(|s| matches!(s, Suggestion::Nudge { .. }))
    );
    assert!(matches!(
        suggestions.last(),
        Some(Suggestion::ShowUnread { count }) if *count > 0
    ));
    assert!((3..=5).contains(&suggestions.len()), "{suggestions:?}");

    // Reading one of them takes it off "Waiting on you".
    let first = needs[0].key.clone();
    let mailbox = shell.read_with(cx, |shell, _| shell.mailbox().clone());
    mailbox.update(cx, |mailbox, cx| {
        mailbox.dispatch(
            rumomail_core::mutation::MailAction::SetRead {
                threads: vec![first.clone()],
                read: true,
            },
            cx,
        )
    });
    cx.run_until_parked();
    let still = home.read_with(cx, |home, _| home.needs().iter().any(|n| n.key == first));
    assert!(!still, "a conversation read since no longer waits on you");
}

#[gpui::test]
fn nudge_drafts_a_follow_up_to_them_and_sends_nothing(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, provider, cx) = open_home(&ai, cx);
    let store = provider.store();
    let before = store.list_mutations(AccountScope::All).unwrap().len();
    let home = home(&shell, cx);
    let row = home.read_with(cx, |home, _| home.waiting()[0].clone());

    focus_reader(&shell, cx);
    // To the first "Waiting on them" row, then `r`.
    let needs = home.read_with(cx, |home, _| home.needs().len());
    for _ in 0..=needs {
        keys(cx, "j");
    }
    let at = home.read_with(cx, |home, cx| home.cursor(cx));
    assert_eq!(at, Some(HomeRow::Waiting(0)));
    keys(cx, "r");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));

    // A reply to the person waited on, written by the assistant with the
    // nudge instructions.
    let view = composer(&shell, cx);
    let to = view.read_with(cx, |view, cx| {
        view.composer().read(cx).to().read(cx).chips().to_vec()
    });
    let expected = row.email.clone().expect("the row knows the address");
    assert!(
        to.iter().any(|a| a.same_mailbox(&expected)),
        "addressed to {expected}: {to:?}"
    );
    match &ai.last_request().task {
        AiTask::DraftReply { instructions, .. } => {
            let instructions = instructions.as_deref().unwrap_or_default();
            assert!(instructions.contains("follow-up"), "{instructions}");
        }
        other => panic!("a reply draft was asked for, got {other:?}"),
    }
    let sending = view.read_with(cx, |view, cx| view.composer().read(cx).is_sending());
    assert!(!sending);
    let sends = store
        .list_mutations(AccountScope::All)
        .unwrap()
        .into_iter()
        .skip(before)
        .filter(|m| format!("{:?}", m.mutation).contains("Send"))
        .count();
    assert_eq!(sends, 0, "nothing is sent");
}

#[gpui::test]
fn without_the_assistant_a_nudge_is_a_template(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_available(false);
    let (shell, _provider, cx) = open_home(&ai, cx);
    let home = home(&shell, cx);
    let row = home.read_with(cx, |home, _| home.waiting()[0].clone());
    home.update(cx, |home, cx| {
        let nudge = home
            .suggestions()
            .into_iter()
            .find(|s| matches!(s, Suggestion::Nudge { .. }))
            .expect("a nudge chip");
        home.run_suggestion(&nudge, cx);
    });
    cx.run_until_parked();
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    let body = composer(&shell, cx).read_with(cx, |view, cx| {
        view.composer().read(cx).body().read(cx).text().to_owned()
    });
    let first = row.name.split_whitespace().next().unwrap().to_owned();
    assert!(
        body.starts_with(&format!("Hi {first},")) && body.contains("following up"),
        "{body}"
    );
    assert_eq!(ai.request_count(), 0, "no assistant, no request");
}

#[gpui::test]
fn ask_hands_the_question_to_the_canvas(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _provider, cx) = open_home(&ai, cx);
    focus_reader(&shell, cx);
    keys(cx, "/");
    let home = home(&shell, cx);
    let focused = cx.update(|window, cx| home.read(cx).ask_focused(window, cx));
    assert!(focused, "/ goes to Ask");
    // Letters typed there are text, not mail shortcuts.
    type_text(cx, "what is due");
    keys(cx, "enter");
    let open = shell.read_with(cx, |shell, _| shell.is_canvas_open());
    assert!(open, "the Canvas opens with the answer");
    let canvas = cx
        .update(|_, cx| rumomail_app::ui::canvas::canvas(cx))
        .expect("the engine");
    let today = DocId::briefing(rumomail_app::ui::canvas::model::today());
    let doc = canvas.doc(&today).unwrap().expect("today's briefing");
    assert!(
        doc.blocks
            .iter()
            .any(|n| matches!(&n.block, Block::Ask { prompt, .. } if prompt == "what is due")),
        "the question is asked at the end of today's briefing"
    );
}

#[gpui::test]
fn keys_walk_the_rows_and_open_or_answer_them(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _provider, cx) = open_home(&ai, cx);
    let home = home(&shell, cx);
    focus_reader(&shell, cx);
    let cursor = |cx: &mut VisualTestContext| home.read_with(cx, |home, cx| home.cursor(cx));
    assert_eq!(cursor(cx), None);
    keys(cx, "j");
    assert_eq!(cursor(cx), Some(HomeRow::Need(0)));
    keys(cx, "j k");
    assert_eq!(cursor(cx), Some(HomeRow::Need(0)));
    keys(cx, "shift-g");
    let last = home.read_with(cx, |home, _| home.waiting().len() - 1);
    assert_eq!(cursor(cx), Some(HomeRow::Waiting(last)));
    keys(cx, "g g");
    assert_eq!(cursor(cx), Some(HomeRow::Need(0)));

    // `r` on a "Waiting on you" row: a reply to it.
    keys(cx, "r");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    keys(cx, "escape");
    cx.run_until_parked();
    if overlay(&shell, cx).is_some() {
        shell.update_in(cx, |shell, window, cx| shell.close_overlay(window, cx));
        cx.run_until_parked();
    }

    // `enter` opens the row's conversation in the reader.
    focus_reader(&shell, cx);
    let key = home.read_with(cx, |home, _| home.needs()[0].key.clone());
    keys(cx, "enter");
    let open = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).open_thread().cloned()
    });
    assert_eq!(open, Some(key));
    assert!(!shows_home(&shell, cx));
}

#[gpui::test]
fn settings_hide_sections_and_home_itself(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _provider, cx) = open_home(&ai, cx);
    assert!(cx.debug_bounds("home-waiting").is_some());
    set_reading(cx, |c| c.reading.home_waiting_on_them = false);
    assert!(cx.debug_bounds("home-waiting").is_none());
    assert!(cx.debug_bounds("home-needs").is_some());
    set_reading(cx, |c| {
        c.reading.home_waiting_on_you = false;
        c.reading.home_summary = false;
        c.reading.home_suggestions = false;
    });
    for gone in ["home-needs", "home-summary", "home-ask", "home-chips"] {
        assert!(cx.debug_bounds(gone).is_none(), "{gone} is hidden");
    }
    assert!(
        cx.debug_bounds("reader-home").is_some(),
        "the greeting stays"
    );
    // Hidden rows are not walked.
    focus_reader(&shell, cx);
    keys(cx, "j");
    let at = home(&shell, cx).read_with(cx, |home, cx| home.cursor(cx));
    assert_eq!(at, None);
    set_reading(cx, |c| c.reading.home = false);
    assert!(!shows_home(&shell, cx));
    assert!(
        cx.debug_bounds("reader-home").is_none(),
        "the old empty pane"
    );

    // Old configs (no `home*` keys) load with every section on: see
    // `rumomail_core::config` tests; the default is on.
    assert!(AppConfig::default().reading.home);
}

#[gpui::test]
fn holding_cmd_shows_no_letter_shortcuts_on_homes_buttons(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (_shell, _provider, cx) = open_home(&ai, cx);
    cx.update(|window, _| window.activate_window());
    let command = if cfg!(windows) {
        gpui::Modifiers {
            control: true,
            ..Default::default()
        }
    } else {
        gpui::Modifiers::command()
    };
    cx.simulate_event(gpui::ModifiersChangedEvent {
        modifiers: command,
        capslock: Default::default(),
    });
    cx.run_until_parked();
    cx.executor().advance_clock(
        rumomail_app::ui::components::shortcut_hints::HOLD + std::time::Duration::from_millis(400),
    );
    cx.run_until_parked();
    cx.update(|window, cx| window.simulate_next_frame(cx));
    cx.run_until_parked();
    // Their keys are letters, which do nothing with ⌘ held: no badges.
    for badge in [
        "home-open-canvas-shortcut g b",
        "home-needs-title-all-shortcut g b",
        "home-waiting-title-all-shortcut g w",
    ] {
        assert!(cx.debug_bounds(badge).is_none(), "{badge} is not shown");
    }
    assert!(
        cx.update(|window, cx| rumomail_app::ui::components::shortcut_hints::visible(window, cx)),
        "the hints are up"
    );
}
