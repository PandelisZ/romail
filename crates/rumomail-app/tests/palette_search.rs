//! Window-level tests of the command palette, search and the help overlay,
//! driven by keystrokes against the demo provider.

mod support;

use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};
use rumomail_app::ui::command_palette::{CommandPalette, PaletteScope, PaletteTarget};
use rumomail_app::ui::components::ModalPlacement;
use rumomail_app::ui::help::HelpOverlay;
use rumomail_app::ui::search::{
    self, REMOTE_DEBOUNCE, RemoteState, ResultSource, SearchBar, SearchMode, SearchRow,
};
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};
use rumomail_core::ai::AiTask;
use rumomail_core::query::{AccountScope, MailboxView};
use rumomail_core::store::MailStore;
use rumomail_core::{ServiceEvent, SyncPhase, SyncStatus};
use std::time::Duration;
use support::*;

fn open_palette(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<CommandPalette> {
    let view = shell.update_in(cx, |shell, window, cx| {
        let view = cx.new(|cx| CommandPalette::new(window, cx));
        shell.open_overlay(
            OverlayKind::CommandPalette,
            ModalPlacement::Top,
            view.clone(),
            window,
            cx,
        );
        view
    });
    cx.run_until_parked();
    view
}

fn open_search(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<SearchBar> {
    let view = shell.update_in(cx, |shell, window, cx| {
        let view = cx.new(|cx| SearchBar::new(window, cx));
        shell.open_overlay(
            OverlayKind::Search,
            ModalPlacement::Top,
            view.clone(),
            window,
            cx,
        );
        view
    });
    cx.run_until_parked();
    view
}

fn open_help(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<HelpOverlay> {
    let view = shell.update_in(cx, |shell, window, cx| {
        let view = cx.new(|cx| HelpOverlay::new(window, cx));
        shell.open_overlay(
            OverlayKind::Help,
            ModalPlacement::Center,
            view.clone(),
            window,
            cx,
        );
        view
    });
    cx.run_until_parked();
    view
}

fn search_text(bar: &Entity<SearchBar>, cx: &mut VisualTestContext) -> String {
    bar.read_with(cx, |bar, cx| bar.input().read(cx).text().to_owned())
}

/// Let the server-search pause elapse and its result land.
fn wait_for_server(cx: &mut VisualTestContext) {
    cx.executor()
        .advance_clock(REMOTE_DEBOUNCE + Duration::from_millis(50));
    cx.run_until_parked();
}

// ---------------------------------------------------------------------------
// Command palette
// ---------------------------------------------------------------------------

#[gpui::test]
fn the_palette_lists_commands_with_keys_labels_accounts_and_recent_threads(
    cx: &mut TestAppContext,
) {
    let (shell, _provider, cx) = open_shell(cx);
    let newest = cursor_thread(&shell, cx);
    let palette = open_palette(&shell, cx);

    let rows = palette.read_with(cx, |palette, _| palette.visible_rows());
    let find = |title: &str| {
        rows.iter()
            .find(|(t, _, _)| t == title)
            .unwrap_or_else(|| panic!("no row titled {title}: {rows:?}"))
            .clone()
    };
    // Registered actions with their key hints.
    assert_eq!(find("Archive").2, "e");
    assert_eq!(find("Go to Inbox").2, "g i");
    assert_eq!(
        find("Search with AI").2,
        rumomail_app::keymap::display_keys("cmd-shift-k")
    );
    assert_eq!(find("Settings").1, "Application");
    // Palette-only commands and the AI commands without a default key.
    assert_eq!(find("Manage shared labels").2, "");
    assert_eq!(find("Triage the inbox with AI").1, "AI");
    // It does not list itself.
    assert!(!rows.iter().any(|(t, _, _)| t == "Command palette"));
    // Labels: the shared label and per-account labels with the account tag.
    assert!(find("Travel").1.starts_with("Shared label"));
    assert!(
        rows.iter()
            .any(|(t, d, _)| t == "Finance" && d == "Label · Work"),
        "{rows:?}"
    );
    // Accounts by alias, with their switch keys: the second account is
    // `cmd-3` (`cmd-1` is "All accounts", first in the sidebar).
    assert_eq!(
        find("Switch to Personal").2,
        rumomail_app::keymap::display_keys("cmd-3")
    );
    // Recent threads: nothing opened yet, so the newest inbox mail.
    assert!(
        rows.iter().any(|(t, _, _)| *t == newest.subject),
        "the newest thread is offered: {rows:?}"
    );
}

/// `cmd-k` then `enter` must not quit: the highlight starts on the first row
/// (a recent conversation) and stays there when those rows arrive late, and
/// "Quit RumoMail" is the last command, never the first.
#[gpui::test]
fn cmd_k_enter_opens_the_first_conversation_and_never_quits(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let newest = cursor_thread(&shell, cx);
    let palette = open_palette(&shell, cx);
    let (titles, selected, target) = palette.read_with(cx, |palette, _| {
        (
            palette.visible_titles(),
            palette.selected_title(),
            palette.selected_target().cloned(),
        )
    });
    assert_eq!(selected.as_deref(), titles.first().map(String::as_str));
    assert_eq!(selected.as_deref(), Some(newest.subject.as_str()));
    assert!(
        matches!(target, Some(PaletteTarget::Thread(_))),
        "{target:?}"
    );

    // Quit is listed, after every other registered command.
    let commands: Vec<&String> = titles
        .iter()
        .filter(|title| {
            rumomail_app::keymap::all_commands()
                .iter()
                .any(|command| command.title == title.as_str())
        })
        .collect();
    assert_eq!(commands.last().map(|t| t.as_str()), Some("Quit RumoMail"));
    assert_ne!(commands.first().map(|t| t.as_str()), Some("Quit RumoMail"));

    // Even after it was used, it does not lead the list as "recent".
    palette.update(cx, |_, cx| {
        rumomail_app::ui::command_palette::recent::init(cx).update(cx, |recents, _| {
            recents.note_command(gpui::Action::name(&rumomail_app::keymap::Quit))
        });
    });
    let again = open_palette(&shell, cx);
    let titles = again.read_with(cx, |palette, _| palette.visible_titles());
    let first_command = titles
        .iter()
        .find(|title| {
            rumomail_app::keymap::all_commands()
                .iter()
                .any(|command| command.title == title.as_str())
        })
        .unwrap();
    assert_ne!(first_command, "Quit RumoMail");

    // `enter` straight away opens that conversation.
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    let open = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).open_thread().cloned()
    });
    assert_eq!(open, Some(newest.key));

    // Moving the highlight is respected when rows change under it.
    let palette = open_palette(&shell, cx);
    keys(cx, "down down");
    let moved_to = palette.read_with(cx, |palette, _| palette.selected_title());
    assert_eq!(
        moved_to,
        palette.read_with(cx, |palette, _| palette.visible_titles().get(2).cloned())
    );
}

#[gpui::test]
fn fuzzy_typing_ranks_and_enter_runs_the_command(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let palette = open_palette(&shell, cx);

    // Initials match across words.
    type_text(cx, "gts");
    assert_eq!(
        palette.read_with(cx, |p, _| p.selected_title()).as_deref(),
        Some("Go to Starred")
    );
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(title(&shell, cx), "Starred");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // A typo-tolerant subsequence, and the command just used leads the
    // empty list next time.
    let palette = open_palette(&shell, cx);
    assert_eq!(
        palette.read_with(cx, |p, _| p.selected_title()).as_deref(),
        Some("Go to Starred"),
        "recently used first"
    );
    type_text(cx, "kbd short");
    assert_eq!(
        palette.read_with(cx, |p, _| p.visible_titles()),
        vec!["Keyboard shortcuts"]
    );
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Help));
}

#[gpui::test]
fn the_palette_goes_to_labels_shared_labels_and_accounts(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let accounts = provider.list_accounts().unwrap();

    // A shared label: one merged view across accounts.
    let palette = open_palette(&shell, cx);
    type_text(cx, "#trav");
    assert!(matches!(
        palette.read_with(cx, |p, _| p.selected_target().cloned()),
        Some(PaletteTarget::SharedLabel(_))
    ));
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    shell.read_with(cx, |shell, cx| {
        let mailbox = shell.mailbox().read(cx);
        assert!(matches!(mailbox.query().view, MailboxView::SharedLabel(_)));
        assert_eq!(mailbox.title(), "Travel");
    });
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // A label of one account: the view moves to that account.
    let palette = open_palette(&shell, cx);
    type_text(cx, "#finance work");
    let target = palette
        .read_with(cx, |p, _| p.selected_target().cloned())
        .unwrap();
    let PaletteTarget::Label {
        account: Some(account),
        id,
    } = target
    else {
        panic!("expected a per-account label, got {target:?}");
    };
    assert_eq!(account, accounts[0].id);
    keys(cx, "enter");
    shell.read_with(cx, |shell, cx| {
        let mailbox = shell.mailbox().read(cx);
        assert_eq!(mailbox.scope(), AccountScope::One(account));
        assert_eq!(mailbox.query().view, MailboxView::Label(id.clone()));
    });

    // `@` lists accounts only; enter switches.
    let palette = open_palette(&shell, cx);
    type_text(cx, "@");
    let titles = palette.read_with(cx, |p, _| p.visible_titles());
    assert_eq!(titles.len(), accounts.len());
    assert!(titles.iter().all(|t| t.starts_with("Switch to ")));
    type_text(cx, "pers");
    keys(cx, "enter");
    assert_eq!(
        shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).scope()),
        AccountScope::One(accounts[1].id)
    );
}

#[gpui::test]
fn go_to_label_from_the_palette_opens_the_label_picker(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    open_palette(&shell, cx);
    type_text(cx, "go to label");
    keys(cx, "enter");
    // The palette is replaced by its labels-only form.
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::CommandPalette));
    assert_eq!(title(&shell, cx), "Inbox", "nothing happened yet");
    type_text(cx, "travel");
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(title(&shell, cx), "Travel");

    // The labels-only palette lists mailboxes too, and no commands.
    let picker = shell.update_in(cx, |shell, window, cx| {
        let view = cx.new(|cx| CommandPalette::labels(window, cx));
        shell.open_overlay(
            OverlayKind::CommandPalette,
            ModalPlacement::Top,
            view.clone(),
            window,
            cx,
        );
        view
    });
    cx.run_until_parked();
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.scope(), PaletteScope::Labels);
        let titles = picker.visible_titles();
        assert!(titles.contains(&"Inbox".to_owned()), "{titles:?}");
        assert!(titles.contains(&"Travel".to_owned()));
        assert!(!titles.contains(&"Archive".to_owned()));
    });
}

#[gpui::test]
fn recently_opened_threads_can_be_reopened_from_the_palette(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    // Open the third thread, then go somewhere else entirely.
    keys(cx, "j j enter");
    let opened = cursor_thread(&shell, cx);
    keys(cx, "u g s");
    assert_eq!(title(&shell, cx), "Starred");
    assert_ne!(
        shell.read_with(cx, |shell, cx| shell
            .mailbox()
            .read(cx)
            .open_thread()
            .cloned()),
        Some(opened.key.clone()),
        "the thread is no longer the open one"
    );

    let palette = open_palette(&shell, cx);
    // Type a few words of its subject (and nothing a command would match).
    let needle: String = opened
        .subject
        .split_whitespace()
        .filter(|word| word.chars().all(char::is_alphanumeric))
        .take(3)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    type_text(cx, &needle);
    let target = palette.read_with(cx, |p, _| p.selected_target().cloned());
    assert_eq!(
        target,
        Some(PaletteTarget::Thread(opened.key.clone())),
        "typed {needle:?}"
    );
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(
        shell.read_with(cx, |shell, cx| shell
            .mailbox()
            .read(cx)
            .open_thread()
            .cloned()),
        Some(opened.key)
    );
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[gpui::test]
fn results_appear_while_typing_and_escape_keeps_the_previous_view(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "g s");
    let bar = open_search(&shell, cx);
    assert!(bar.read_with(cx, |bar, cx| bar.rows(cx).is_empty()));

    type_text(cx, "sync engine design");
    bar.read_with(cx, |bar, cx| {
        assert_eq!(bar.total(), Some(1));
        assert_eq!(bar.results().len(), 1);
        assert_eq!(
            bar.results()[0].summary.subject,
            "Re: Sync engine design review"
        );
        assert_eq!(bar.results()[0].source, ResultSource::Local);
        assert_eq!(bar.rows(cx), vec![SearchRow::ShowAll, SearchRow::Thread(0)]);
    });
    // Every keystroke narrows: nothing matches this.
    type_text(cx, " zzqq");
    bar.read_with(cx, |bar, _| {
        assert_eq!(bar.total(), Some(0));
        assert!(bar.results().is_empty());
    });
    // The mailbox behind the overlay never changed, and escape leaves it so.
    assert_eq!(title(&shell, cx), "Starred");
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(title(&shell, cx), "Starred");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

#[gpui::test]
fn enter_on_a_result_opens_it_and_shows_the_search_in_the_list(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    keys(cx, "g s");
    let bar = open_search(&shell, cx);
    type_text(cx, "sync engine design");
    let key = bar.read_with(cx, |bar, _| bar.results()[0].summary.key.clone());
    keys(cx, "down");
    assert_eq!(bar.read_with(cx, |bar, _| bar.selected()), 1);
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(title(&shell, cx), "Search: sync engine design");
    assert_eq!(
        shell.read_with(cx, |shell, cx| shell
            .mailbox()
            .read(cx)
            .open_thread()
            .cloned()),
        Some(key)
    );
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));

    // The view the search replaced can be restored.
    assert!(cx.update(|_, cx| search::restore_prior_view(cx)));
    cx.run_until_parked();
    assert_eq!(title(&shell, cx), "Starred");
    assert!(
        !cx.update(|_, cx| search::restore_prior_view(cx)),
        "only once"
    );
}

#[gpui::test]
fn operators_are_understood_completed_and_shown(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let bar = open_search(&shell, cx);

    // `tab` completes an operator name, then its value.
    type_text(cx, "is");
    assert_eq!(
        bar.read_with(cx, |bar, _| bar.completions()[0].replacement.clone()),
        "is:"
    );
    type_text(cx, ":un");
    assert_eq!(
        bar.read_with(cx, |bar, _| bar.completions()[0].replacement.clone()),
        "is:unread"
    );
    keys(cx, "tab");
    assert_eq!(search_text(&bar, cx), "is:unread ");
    assert_eq!(
        overlay(&shell, cx),
        Some(OverlayKind::Search),
        "tab stayed in the field"
    );

    // The store is asked for exactly that query. (The in-memory demo
    // provider matches query text literally and does not evaluate
    // operators, so only the plumbing is asserted here; operator semantics
    // are the store's and are tested there.)
    let expected = provider
        .count_threads(&rumomail_core::query::ThreadQuery::new(
            AccountScope::All,
            MailboxView::Search("is:unread".into()),
        ))
        .unwrap();
    assert_eq!(bar.read_with(cx, |bar, _| bar.total()), Some(expected));

    // Label values come from the mailbox.
    type_text(cx, "la");
    keys(cx, "tab");
    assert_eq!(search_text(&bar, cx), "is:unread label:");
    type_text(cx, "tr");
    keys(cx, "tab");
    assert_eq!(search_text(&bar, cx), "is:unread label:travel ");
    assert!(bar.read_with(cx, |bar, _| bar.total().is_some()));
}

#[gpui::test]
fn server_results_follow_after_a_pause_and_offline_is_reported(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let bar = open_search(&shell, cx);
    type_text(cx, "sync engine design");
    assert_eq!(
        bar.read_with(cx, |bar, _| bar.remote_state().clone()),
        RemoteState::Pending,
        "local results are shown first"
    );
    wait_for_server(cx);
    // The demo server knows exactly what the cache knows.
    assert_eq!(
        bar.read_with(cx, |bar, _| bar.remote_state().clone()),
        RemoteState::Done { added: 0 }
    );
    assert_eq!(bar.read_with(cx, |bar, _| bar.results().len()), 1);

    // Typing again restarts the wait; `cmd-enter` asks at once.
    type_text(cx, " review");
    assert_eq!(
        bar.read_with(cx, |bar, _| bar.remote_state().clone()),
        RemoteState::Pending
    );
    keys(cx, "cmd-enter");
    assert_eq!(
        bar.read_with(cx, |bar, _| bar.remote_state().clone()),
        RemoteState::Done { added: 0 }
    );

    // With every account offline the server is not asked at all.
    for account in provider.list_accounts().unwrap() {
        provider.publish(ServiceEvent::SyncStatusChanged {
            account_id: account.id,
            status: SyncStatus {
                phase: SyncPhase::Offline,
                ..Default::default()
            },
        });
    }
    cx.run_until_parked();
    keys(cx, "backspace");
    wait_for_server(cx);
    bar.read_with(cx, |bar, _| {
        assert_eq!(bar.remote_state(), &RemoteState::Offline);
        assert_eq!(bar.results().len(), 1, "cached results are still shown");
    });
}

#[gpui::test]
fn searches_are_remembered_and_offered_again(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    keys(cx, "/");
    type_text(cx, "sync engine design");
    keys(cx, "enter");
    assert_eq!(title(&shell, cx), "Search: sync engine design");
    keys(cx, "/ cmd-a");
    type_text(cx, "is:unread");
    keys(cx, "enter");
    cx.run_until_parked();
    assert_eq!(
        search::history::load(provider.store().as_ref()),
        vec!["is:unread", "sync engine design"]
    );

    // An empty field lists them, newest first; enter runs one.
    keys(cx, "escape g i");
    let bar = open_search(&shell, cx);
    bar.read_with(cx, |bar, cx| {
        assert_eq!(bar.history(), ["is:unread", "sync engine design"]);
        assert_eq!(
            bar.rows(cx),
            vec![
                SearchRow::History(0),
                SearchRow::History(1),
                SearchRow::ClearHistory
            ]
        );
    });
    keys(cx, "down enter");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(title(&shell, cx), "Search: sync engine design");

    // Reopening on a search starts from its text, selected.
    let bar = open_search(&shell, cx);
    assert_eq!(search_text(&bar, cx), "sync engine design");
    assert_eq!(bar.read_with(cx, |bar, _| bar.results().len()), 1);
    // Clear the field, then the history.
    keys(cx, "backspace");
    keys(cx, "up enter");
    cx.run_until_parked();
    assert!(bar.read_with(cx, |bar, _| bar.history().is_empty()));
    assert!(search::history::load(provider.store().as_ref()).is_empty());
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Search));
}

#[gpui::test]
fn a_description_becomes_a_query_the_user_sees_before_it_runs(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.translate_to("from:priya is:unread");
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    let bar = open_search(&shell, cx);

    keys(cx, "cmd-shift-k");
    assert_eq!(bar.read_with(cx, |bar, _| bar.mode()), SearchMode::Natural);
    type_text(cx, "unread mail from priya");
    assert_eq!(ai.request_count(), 0, "nothing is sent while typing");
    assert!(bar.read_with(cx, |bar, cx| bar.rows(cx).is_empty()));
    keys(cx, "enter");

    // The request carries the words, today's date and the label names.
    let AiTask::SearchQuery {
        request, labels, ..
    } = ai.last_request().task
    else {
        panic!("expected a search-query task");
    };
    assert_eq!(request, "unread mail from priya");
    assert!(labels.contains(&"Travel".to_owned()), "{labels:?}");

    // The query is in the field, attributed, with live results; the
    // mailbox has not moved.
    bar.read_with(cx, |bar, _| {
        assert_eq!(bar.mode(), SearchMode::Query);
        assert_eq!(bar.described(), Some("unread mail from priya"));
        assert!(bar.total().is_some());
    });
    assert_eq!(search_text(&bar, cx), "from:priya is:unread");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Search));
    assert_eq!(title(&shell, cx), "Inbox");

    // It can be edited, then enter runs what is in the field.
    type_text(cx, " budget");
    assert_eq!(
        bar.read_with(cx, |bar, _| bar.described().map(str::to_owned)),
        None
    );
    keys(cx, "enter");
    assert_eq!(title(&shell, cx), "Search: from:priya is:unread budget");
}

#[gpui::test]
fn ai_search_reports_unusable_output_cancels_and_explains_unavailability(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    shell.update_in(cx, |shell, window, cx| {
        search::open_ai_search(shell, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Search));
    // Opened in natural mode: reach the view through a fresh handle.
    let bar = shell.update_in(cx, |shell, window, cx| {
        let view = cx.new(|cx| SearchBar::new_ai(window, cx));
        shell.open_overlay(
            OverlayKind::Search,
            ModalPlacement::Top,
            view.clone(),
            window,
            cx,
        );
        view
    });
    cx.run_until_parked();
    assert_eq!(bar.read_with(cx, |bar, _| bar.mode()), SearchMode::Natural);

    // Output that is not a query is refused, and nothing is put in the field.
    ai.translate_to("   ");
    type_text(cx, "anything");
    keys(cx, "enter");
    bar.read_with(cx, |bar, _| {
        assert!(matches!(
            bar.ai_state(),
            rumomail_app::ui::ai_panel::AiRunState::Failed(_)
        ));
        assert_eq!(bar.mode(), SearchMode::Natural);
    });
    assert_eq!(search_text(&bar, cx), "anything");

    // Escape stops a running translation first, and closes second.
    ai.set_hold(true);
    keys(cx, "enter");
    assert!(bar.read_with(cx, |bar, _| bar.ai_state().is_running()));
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Search));
    assert!(ai.last_held().cancel.is_cancelled());
    assert_eq!(
        bar.read_with(cx, |bar, _| bar.ai_state().clone()),
        rumomail_app::ui::ai_panel::AiRunState::Cancelled
    );
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
}

#[gpui::test]
fn ai_search_without_roder_says_what_is_missing(cx: &mut TestAppContext) {
    let ai = TestAi::new();
    ai.set_available(false);
    let (shell, _provider, cx) = open_with_ai(&ai, cx);
    let bar = shell.update_in(cx, |shell, window, cx| {
        let view = cx.new(|cx| SearchBar::new_ai(window, cx));
        shell.open_overlay(
            OverlayKind::Search,
            ModalPlacement::Top,
            view.clone(),
            window,
            cx,
        );
        view
    });
    cx.run_until_parked();
    type_text(cx, "mail from sam");
    keys(cx, "enter");
    assert_eq!(ai.request_count(), 0, "the engine is not even asked");
    assert_eq!(
        bar.read_with(cx, |bar, _| bar.ai_state().clone()),
        rumomail_app::ui::ai_panel::AiRunState::Failed(NOT_INSTALLED.to_owned())
    );
    // Ordinary search still works from the same bar.
    keys(cx, "cmd-shift-k");
    type_text(cx, "sync engine design");
    assert_eq!(bar.read_with(cx, |bar, _| bar.total()), Some(1));
}

// ---------------------------------------------------------------------------
// Help
// ---------------------------------------------------------------------------

#[gpui::test]
fn the_help_overlay_lists_the_keymap_and_filters_as_you_type(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let help = open_help(&shell, cx);
    let all: usize = help.read_with(cx, |help, _| {
        help.visible_sections().iter().map(|s| s.rows.len()).sum()
    });
    let bound = rumomail_app::keymap::default_shortcuts()
        .iter()
        .filter(|s| !s.alias)
        .count();
    assert!(all > bound, "{all} rows for {bound} bound shortcuts");

    type_text(cx, "archive");
    help.read_with(cx, |help, _| {
        let rows: Vec<(&str, &[String])> = help
            .visible_sections()
            .iter()
            .flat_map(|section| &section.rows)
            .map(|row| (row.title.as_str(), row.keys.as_slice()))
            .collect();
        assert!(rows.len() < 6, "{rows:?}");
        assert!(
            rows.iter()
                .any(|(title, keys)| *title == "Archive" && keys == &["e".to_owned()])
        );
    });
    // Typing is filtering, not mail shortcuts; escape closes.
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Help));
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

/// In the smallest window the result rows end above the footer and inside
/// the window; they used to run on underneath the footer.
#[gpui::test]
fn results_fit_above_the_footer_in_a_small_window(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let (width, height) = rumomail_app::app::MIN_WINDOW;
    cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(height)));
    cx.run_until_parked();
    let bar = open_search(&shell, cx);
    cx.simulate_input("the");
    cx.run_until_parked();
    assert!(
        bar.read_with(cx, |bar, _| bar.results().len()) > 6,
        "more rows than fit"
    );
    let rows = bar.read_with(cx, |bar, _| bar.rows_bounds());
    eprintln!("rows {rows:?}");
    assert!(rows.size.height > gpui::px(80.), "rows are shown: {rows:?}");
    // 40 px of footer and the margin below the panel.
    assert!(
        rows.bottom() <= gpui::px(height - 40. - 12.),
        "rows end above the footer: {rows:?}"
    );
    assert!(rows.right() <= gpui::px(width) && rows.left() >= gpui::px(0.));
}

// ---------------------------------------------------------------------------
// Round 3: new commands, the keymap in effect, superseded searches
// ---------------------------------------------------------------------------

#[gpui::test]
fn round_three_commands_are_listed_with_their_keys_and_run(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let palette = open_palette(&shell, cx);
    let rows = palette.read_with(cx, |palette, _| palette.visible_rows());
    let keys_of = |title: &str| {
        rows.iter()
            .find(|(t, _, _)| t == title)
            .map(|(_, _, keys)| keys.clone())
            .unwrap_or_else(|| panic!("no row titled {title}"))
    };
    // Those with a default key show it.
    for (title, key) in [
        ("Go to Outbox", "g o"),
        ("Go to Contacts", "g c"),
        ("Go to Snoozed", "g z"),
        ("Snooze…", "h"),
        ("Mute / unmute", "m"),
    ] {
        assert_eq!(keys_of(title), key, "{title}");
    }
    assert_eq!(
        keys_of("Send later…"),
        rumomail_app::keymap::display_keys("cmd-shift-enter")
    );
    // The rest are found by name.
    for title in [
        "Gmail filters…",
        "Vacation responder…",
        "Blocked senders…",
        "Customise keyboard shortcuts…",
        "How much mail to keep…",
        "Pause / resume downloading older mail",
        "Retry all failed changes",
        "Change app password or server settings…",
        "Unsubscribe from this list…",
    ] {
        assert_eq!(keys_of(title), "", "{title}");
    }
    assert_eq!(
        keys_of("Block sender"),
        rumomail_app::keymap::display_keys("shift-b")
    );
    // Quit is still there, after everything else was added.
    assert!(rows.iter().any(|(t, _, _)| t == "Quit RumoMail"));

    // Running one from the palette opens it.
    type_text(cx, "go to outbox");
    assert_eq!(
        palette.read_with(cx, |p, _| p.selected_title()).as_deref(),
        Some("Go to Outbox")
    );
    keys(cx, "enter");
    // The Outbox is a view of the list pane, not a dialog.
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(
        cx.update(|_, cx| {
            rumomail_app::ui::thread_list::views::MailViews::global(cx)
                .read(cx)
                .kind()
        }),
        Some(rumomail_app::ui::thread_list::views::AuxKind::Outbox)
    );

    let palette = open_palette(&shell, cx);
    type_text(cx, "gmail filters");
    assert_eq!(
        palette.read_with(cx, |p, _| p.selected_title()).as_deref(),
        Some("Gmail filters…")
    );
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Settings));
    keys(cx, "escape");
    if overlay(&shell, cx).is_some() {
        keys(cx, "escape");
    }
    assert_eq!(overlay(&shell, cx), None);
}

#[gpui::test]
fn palette_and_help_show_the_users_own_keys(cx: &mut TestAppContext) {
    use rumomail_app::keymap;
    use rumomail_core::keys::KeymapOverrides;
    let (shell, _provider, cx) = open_shell(cx);
    let archive = gpui::Action::name(&keymap::Archive);
    cx.update(|_, cx| {
        let mut overrides = KeymapOverrides::default();
        overrides.set(archive, vec!["cmd-shift-e".into()]);
        overrides.set(gpui::Action::name(&keymap::MarkSpam), Vec::new());
        keymap::apply_overrides(&overrides, cx);
    });
    let shown = keymap::display_keys("cmd-shift-e");

    let palette = open_palette(&shell, cx);
    let rows = palette.read_with(cx, |palette, _| palette.visible_rows());
    let keys_of = |title: &str| {
        rows.iter()
            .find(|(t, _, _)| t == title)
            .map(|(_, _, keys)| keys.clone())
    };
    assert_eq!(keys_of("Archive"), Some(shown.clone()));
    // An action left without a key is still a command.
    assert_eq!(keys_of("Report spam"), Some(String::new()));
    keys(cx, "escape");

    let help = open_help(&shell, cx);
    let sections = help.read_with(cx, |help, _| help.visible_sections().to_vec());
    let row = |title: &str| {
        sections
            .iter()
            .flat_map(|section| section.rows.iter().map(move |row| (section, row)))
            .find(|(_, row)| row.title == title)
    };
    let (_, archive_row) = row("Archive").expect("Archive is listed");
    assert_eq!(archive_row.keys, [shown]);
    let (section, _) = row("Report spam").expect("still listed");
    assert_eq!(section.title, "Command palette only");
    keys(cx, "escape");

    cx.update(|_, cx| keymap::apply_overrides(&KeymapOverrides::default(), cx));
    assert_eq!(keymap::hint::<keymap::Archive>(), "e");
}

#[gpui::test]
fn a_search_overtaken_by_typing_never_shows_its_results(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let bar = open_search(&shell, cx);

    // Typed without a pause: every keystroke starts a search and cancels
    // the one before it. Only the last one may fill the list.
    for ch in "sync engine design".chars() {
        cx.simulate_input(&ch.to_string());
    }
    cx.run_until_parked();
    bar.read_with(cx, |bar, _| {
        assert_eq!(bar.total(), Some(1));
        assert!(!bar.total_is_floor());
        assert_eq!(bar.results().len(), 1);
        assert_eq!(
            bar.results()[0].summary.subject,
            "Re: Sync engine design review"
        );
    });

    // A search is under way when the field is emptied: its answer arrives
    // afterwards and must not come back onto the screen.
    cx.simulate_input(" review");
    bar.update(cx, |bar, cx| {
        bar.input().update(cx, |input, cx| input.set_text("", cx));
    });
    cx.run_until_parked();
    bar.read_with(cx, |bar, _| {
        assert!(bar.results().is_empty(), "{:?}", bar.results().len());
        assert_eq!(bar.total(), None);
    });

    // And the other way round: a broad search overtaken by a narrow one.
    cx.simulate_input("e");
    cx.simulate_input("ngine zzqq");
    cx.run_until_parked();
    bar.read_with(cx, |bar, _| {
        assert_eq!(bar.total(), Some(0));
        assert!(bar.results().is_empty());
    });

    // Closing the bar mid-search cancels what is running; nothing is left
    // to land on a view that is gone.
    bar.update(cx, |bar, cx| {
        bar.input()
            .update(cx, |input, cx| input.set_text("sync", cx));
    });
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    cx.run_until_parked();
}

/// A22: with a conversation open the palette says what its thread commands
/// act on (a chip with the subject) and ranks them first among commands
/// and on near-ties when typing; A12: reserved labels are never offered.
#[gpui::test]
fn the_palette_shows_a_context_chip_and_ranks_thread_commands_first(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let thread = cursor_thread(&shell, cx);
    keys(cx, "enter");
    assert!(
        shell
            .read_with(cx, |shell, cx| shell
                .mailbox()
                .read(cx)
                .open_thread()
                .cloned())
            .is_some()
    );
    let palette = open_palette(&shell, cx);
    assert_eq!(
        palette.read_with(cx, |p, _| p.context_chip().map(|c| c.to_string())),
        Some(thread.subject.clone())
    );
    let titles = palette.read_with(cx, |p, _| p.visible_titles());
    let first_command = titles
        .iter()
        .position(|t| t == "Archive")
        .expect("Archive is listed");
    // The open conversation's commands lead the commands (recent
    // conversations stay above them so `cmd-k enter` never archives).
    let first_other_command = titles
        .iter()
        .position(|t| t.starts_with("Go to ") || t == "Compose" || t == "Settings…")
        .unwrap_or(usize::MAX);
    assert!(first_command < first_other_command, "{titles:?}");
    let go_to_inbox = titles
        .iter()
        .position(|t| t.starts_with("Go to Inbox") || t == "Inbox")
        .unwrap_or(usize::MAX);
    assert!(first_command < go_to_inbox, "{titles:?}");
    // Reserved labels are never offered (A12).
    cx.simulate_input("#rumomail");
    cx.run_until_parked();
    let found = palette.read_with(cx, |p, _| p.visible_titles());
    assert!(
        !found
            .iter()
            .any(|t| t.contains("Snoozed") && t.starts_with("RumoMail") || t.starts_with("Romail/")),
        "{found:?}"
    );
    keys(cx, "escape");

    // With several conversations checked, the chip counts them.
    keys(cx, "escape");
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx);
    });
    keys(cx, "x j x");
    let palette = open_palette(&shell, cx);
    assert_eq!(
        palette.read_with(cx, |p, _| p.context_chip().map(|c| c.to_string())),
        Some("2 conversations".to_owned())
    );
}

/// From a search result in the reader, `u` goes back to the results and
/// `n` / `p` walk through them: past a conversation's last message `n`
/// opens the next result, keeping the keyboard in the reader.
#[gpui::test]
fn u_n_and_p_move_through_search_results_from_the_reader(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let bar = open_search(&shell, cx);
    type_text(cx, "the");
    let results: Vec<_> = bar.read_with(cx, |bar, _| {
        bar.results()
            .iter()
            .map(|r| r.summary.key.clone())
            .collect()
    });
    assert!(results.len() > 2, "{}", results.len());
    keys(cx, "enter");
    let open = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, cx| {
            shell.mailbox().read(cx).open_thread().cloned()
        })
    };
    // Into the reader on the first result.
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::Reader, window, cx)
    });
    cx.run_until_parked();
    let first = open(cx).expect("a result is open");
    let (count, at) = shell.read_with(cx, |shell, cx| {
        let reader = shell.reader().read(cx);
        (reader.message_count(), reader.message_cursor())
    });

    // `n` through the rest of the conversation, then on to the next result.
    for _ in at + 1..count {
        keys(cx, "n");
        assert_eq!(open(cx).as_ref(), Some(&first), "still within it");
    }
    keys(cx, "n");
    let second = open(cx).expect("the next result");
    assert_ne!(second, first);
    assert_eq!(
        focused_pane(&shell, cx),
        Some(Pane::Reader),
        "keeps reading"
    );
    assert_eq!(title(&shell, cx), "Search: the", "still the results");

    // `p` back to its first message, then on to the previous result.
    let at = shell.read_with(cx, |shell, cx| shell.reader().read(cx).message_cursor());
    for _ in 0..at {
        keys(cx, "p");
        assert_eq!(open(cx).as_ref(), Some(&second), "still within it");
    }
    keys(cx, "p");
    assert_eq!(open(cx), Some(first));

    // `u` hands the keyboard back to the results list.
    keys(cx, "u");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    assert_eq!(title(&shell, cx), "Search: the");
}
