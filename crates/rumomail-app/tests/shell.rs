//! Window-level tests of the shell, driven through GPUI's test harness (no
//! real window, deterministic executor) against the in-memory demo provider.
//!
//! These prove the plumbing feature work relies on: background loading
//! reaches the views, the keymap is routed by focus and key context
//! (including multi-key sequences), pane focus cycles, overlays take and
//! give back focus, actions go through the service and can be undone.

mod hang_guard;
use gpui::{Entity, TestAppContext, VisualTestContext};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::keymap;
use rumomail_app::state::{AppState, Services};
use rumomail_app::theme::{Theme, ThemeMode};
use rumomail_app::ui::ai_panel::AiRunState;
use rumomail_app::ui::components::shortcut_hints;
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};
use rumomail_app::ui::thread_list::PAGE_SIZE;
use rumomail_core::query::{AccountScope, MailboxView, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{ThreadSummary, system_labels};

fn open_with(
    provider: DemoProvider,
    cx: &mut TestAppContext,
) -> (Entity<Shell>, DemoProvider, &mut VisualTestContext) {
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
    let (shell, cx) = cx.add_window_view(Shell::new);
    // Let the background loads finish and be applied.
    cx.run_until_parked();
    (shell, provider, cx)
}

fn open_shell(cx: &mut TestAppContext) -> (Entity<Shell>, DemoProvider, &mut VisualTestContext) {
    open_with(DemoProvider::with_size(60), cx)
}

/// Type text one key at a time, the way a keyboard would.
fn type_text(cx: &mut VisualTestContext, text: &str) {
    for ch in text.chars() {
        if ch == ' ' {
            cx.simulate_keystrokes("space");
        } else {
            cx.simulate_keystrokes(&ch.to_string());
        }
    }
    cx.run_until_parked();
}

fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

fn selected(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> usize {
    shell.read_with(cx, |shell, cx| {
        shell.thread_list().read(cx).selected_index()
    })
}

fn list_len(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> usize {
    shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).len())
}

fn cursor_thread(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> ThreadSummary {
    shell.read_with(cx, |shell, cx| {
        shell
            .thread_list()
            .read(cx)
            .selected_thread()
            .cloned()
            .expect("the cursor row is loaded")
    })
}

fn title(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> String {
    shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).title())
}

fn focused_pane(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<Pane> {
    let shell = shell.clone();
    cx.update(|window, cx| shell.read(cx).focused_pane(window, cx))
}

fn overlay(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<OverlayKind> {
    shell.read_with(cx, |shell, _| shell.overlay())
}

fn toasts(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Vec<String> {
    shell.read_with(cx, |shell, cx| {
        shell
            .toasts()
            .read(cx)
            .messages()
            .iter()
            .map(ToString::to_string)
            .collect()
    })
}

fn inbox_count(provider: &DemoProvider) -> usize {
    provider
        .count_threads(&ThreadQuery::inbox(AccountScope::All))
        .unwrap() as usize
}

#[gpui::test]
fn mail_loads_off_the_ui_thread_and_the_list_starts_focused(cx: &mut TestAppContext) {
    let provider = DemoProvider::with_size(60);
    cx.update(|cx| {
        AppState::install(Services::from_demo(&provider, DemoAi::instant()), cx);
        app::init(&LaunchOptions::default(), cx);
    });
    // Installing the state read nothing on the UI thread: the model starts
    // empty and marked as loading until the background read is applied.
    let (accounts, loading) = cx.update(|cx| {
        let mailbox = AppState::mailbox(cx);
        let mailbox = mailbox.read(cx);
        (mailbox.accounts().len(), mailbox.loading().accounts)
    });
    assert_eq!((accounts, loading), (0, true));

    hang_guard::arm();
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    let (len, loading, accounts) = shell.read_with(cx, |shell, cx| {
        let list = shell.thread_list().read(cx);
        (
            list.len(),
            list.is_loading(),
            shell.mailbox().read(cx).accounts().len(),
        )
    });
    assert_eq!(len, inbox_count(&provider));
    assert!(len > 20);
    assert!(!loading);
    assert_eq!(accounts, 3);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    assert_eq!(selected(&shell, cx), 0);
    assert_eq!(title(&shell, cx), "Inbox");

    // The reader previews the cursor thread, bodies rendered to blocks.
    let cursor = cursor_thread(&shell, cx);
    shell.read_with(cx, |shell, cx| {
        let reader = shell.reader().read(cx);
        let thread = reader
            .thread()
            .expect("the reader loaded the cursor thread");
        assert_eq!(thread.detail.summary.key, cursor.key);
        assert_eq!(thread.messages.len(), thread.detail.messages.len());
        assert!(!thread.messages[0].body.blocks.is_empty());
    });
}

#[gpui::test]
fn j_k_and_jump_keys_move_the_cursor_and_page_lazily(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_with(DemoProvider::with_size(800), cx);
    let len = list_len(&shell, cx);
    assert!(len > 4 * PAGE_SIZE, "need several pages, got {len} rows");

    keys(cx, "j j j k");
    assert_eq!(selected(&shell, cx), 2);
    keys(cx, "down down up");
    assert_eq!(selected(&shell, cx), 3);

    // `shift-g` jumps to the last row; only the pages that were looked at
    // are in memory, not the whole mailbox.
    keys(cx, "shift-g");
    assert_eq!(selected(&shell, cx), len - 1);
    let pages = shell.read_with(cx, |shell, cx| shell.thread_list().read(cx).loaded_pages());
    assert!(pages < len.div_ceil(PAGE_SIZE), "{pages} pages loaded");
    // The last row is real data and the reader follows it.
    let last = cursor_thread(&shell, cx);
    shell.read_with(cx, |shell, cx| {
        let open = shell.mailbox().read(cx).open_thread().cloned();
        assert_eq!(open, Some(last.key.clone()));
    });

    keys(cx, "j");
    assert_eq!(selected(&shell, cx), len - 1, "clamped at the end");
    // `g g` is a two-key sequence.
    keys(cx, "g g");
    assert_eq!(selected(&shell, cx), 0);
    keys(cx, "k");
    assert_eq!(selected(&shell, cx), 0, "clamped at the top");

    keys(cx, "space");
    let after_page = selected(&shell, cx);
    assert!(after_page > 1, "page down moved {after_page} rows");
    keys(cx, "shift-space");
    assert_eq!(selected(&shell, cx), 0);
}

#[gpui::test]
fn enter_opens_the_thread_in_the_reader_and_marks_it_read(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let first = cursor_thread(&shell, cx);
    assert!(first.unread, "the demo's newest thread starts unread");

    keys(cx, "enter");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    let after = &provider
        .get_thread_summaries(std::slice::from_ref(&first.key))
        .unwrap()[0];
    assert!(!after.unread, "opening marks the thread read");
    assert!(
        toasts(&shell, cx).is_empty(),
        "reading is not an undoable action"
    );
    // The list picked up the change through the service event.
    assert!(!cursor_thread(&shell, cx).unread);

    // `u` returns to the list; `o` is an alias for enter.
    keys(cx, "u");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    keys(cx, "j o");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    let second = cursor_thread(&shell, cx);
    assert_ne!(second.key, first.key);
    shell.read_with(cx, |shell, cx| {
        let thread_key = shell
            .reader()
            .read(cx)
            .thread()
            .map(|thread| thread.detail.summary.key.clone());
        assert_eq!(thread_key, Some(second.key.clone()));
    });
}

#[gpui::test]
fn tab_cycles_panes_and_keys_follow_focus(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);

    keys(cx, "tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    keys(cx, "tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Sidebar));

    // With the sidebar focused, j/k/enter drive the sidebar, not the list:
    // its cursor starts on the current mailbox (Inbox); one down is Starred.
    keys(cx, "j enter");
    assert_eq!(title(&shell, cx), "Starred");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Sidebar));
    assert_eq!(selected(&shell, cx), 0);
    let starred = provider_count(&shell, cx, system_labels::STARRED);
    assert_eq!(list_len(&shell, cx), starred);
    keys(cx, "k enter");
    assert_eq!(title(&shell, cx), "Inbox");

    keys(cx, "tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    keys(cx, "shift-tab shift-tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));

    // `escape` returns to the list from any pane.
    keys(cx, "escape");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    keys(cx, "j");
    assert_eq!(selected(&shell, cx), 1);
}

fn provider_count(shell: &Entity<Shell>, cx: &mut VisualTestContext, label: &str) -> usize {
    let store = shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).store());
    store
        .count_threads(&ThreadQuery::new(
            AccountScope::All,
            MailboxView::label(label),
        ))
        .unwrap() as usize
}

#[gpui::test]
fn g_sequences_switch_mailboxes_and_show_the_pending_key(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let inbox = list_len(&shell, cx);

    // The first key of a sequence is shown while GPUI waits for the second.
    keys(cx, "g");
    assert_eq!(
        shell.read_with(cx, |shell, _| shell.pending_keys().to_owned()),
        "g"
    );
    assert_eq!(title(&shell, cx), "Inbox");
    keys(cx, "s");
    assert_eq!(
        shell.read_with(cx, |shell, _| shell.pending_keys().to_owned()),
        ""
    );
    assert_eq!(title(&shell, cx), "Starred");
    assert_eq!(
        list_len(&shell, cx),
        provider_count(&shell, cx, system_labels::STARRED)
    );

    keys(cx, "g a");
    assert_eq!(title(&shell, cx), "All Mail");
    assert!(list_len(&shell, cx) > inbox);
    keys(cx, "g t");
    assert_eq!(title(&shell, cx), "Sent");
    keys(cx, "g d");
    assert_eq!(title(&shell, cx), "Drafts");
    assert_eq!(list_len(&shell, cx), 0, "no drafts in the demo data");
    keys(cx, "g i");
    assert_eq!(title(&shell, cx), "Inbox");
    assert_eq!(list_len(&shell, cx), inbox);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

#[gpui::test]
fn archive_goes_through_the_service_and_z_undoes_it(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let before = inbox_count(&provider);
    let first = cursor_thread(&shell, cx);

    keys(cx, "e");
    assert_eq!(inbox_count(&provider), before - 1);
    assert_eq!(list_len(&shell, cx), before - 1, "the list refreshed");
    assert_ne!(
        cursor_thread(&shell, cx).key,
        first.key,
        "the next thread moved up"
    );
    assert_eq!(toasts(&shell, cx), vec!["Archived"]);

    keys(cx, "z");
    assert_eq!(inbox_count(&provider), before);
    assert_eq!(list_len(&shell, cx), before);
    assert_eq!(cursor_thread(&shell, cx).key, first.key);
    // The confirmation replaced the first in place.
    assert_eq!(toasts(&shell, cx), vec!["Undone: Archived"]);

    // Nothing left to undo.
    keys(cx, "z");
    assert_eq!(toasts(&shell, cx), vec!["Nothing to undo"]);
}

#[gpui::test]
fn x_selects_threads_and_actions_apply_to_the_selection(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let before = inbox_count(&provider);
    let first = cursor_thread(&shell, cx);

    keys(cx, "x j j x");
    let third = cursor_thread(&shell, cx);
    let selection = shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).selection().to_vec()
    });
    assert_eq!(selection, vec![first.key.clone(), third.key.clone()]);

    // Star toggles on, for both, leaving them selected-then-cleared.
    keys(cx, "s");
    let starred = provider
        .get_thread_summaries(&[first.key.clone(), third.key.clone()])
        .unwrap();
    assert!(starred.iter().all(|thread| thread.starred));
    assert!(
        shell.read_with(cx, |shell, cx| shell
            .mailbox()
            .read(cx)
            .selection()
            .is_empty()),
        "the selection is cleared once it has been acted on"
    );

    // Select two again; escape clears the selection without touching mail.
    keys(cx, "x k x");
    assert_eq!(
        shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).selection().len()),
        2
    );
    keys(cx, "escape");
    assert!(shell.read_with(cx, |shell, cx| {
        shell.mailbox().read(cx).selection().is_empty()
    }));
    assert_eq!(inbox_count(&provider), before);

    // Trash two at once; one undo brings both back.
    keys(cx, "x j x #");
    assert_eq!(inbox_count(&provider), before - 2);
    assert!(
        toasts(&shell, cx)
            .iter()
            .any(|t| t.contains("(2 conversations)"))
    );
    keys(cx, "z");
    assert_eq!(inbox_count(&provider), before);
}

#[gpui::test]
fn the_command_palette_filters_runs_and_restores_focus(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let before = inbox_count(&provider);

    keys(cx, "cmd-k");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::CommandPalette));
    assert_eq!(focused_pane(&shell, cx), None, "focus is in the overlay");

    // Letters type into the field; they are not mail shortcuts here.
    type_text(cx, "e");
    assert_eq!(inbox_count(&provider), before, "`e` did not archive");
    type_text(cx, "scape");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::CommandPalette));
    keys(cx, "cmd-a backspace");

    // Filter, move with the arrow keys, run with enter.
    type_text(cx, "go to");
    keys(cx, "down");
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(
        title(&shell, cx),
        "Starred",
        "the second `go to` command ran"
    );
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // A thread command from the palette acts on the list it was opened from.
    keys(cx, "g i");
    let before = inbox_count(&provider);
    keys(cx, "cmd-k");
    type_text(cx, "archive");
    keys(cx, "enter");
    assert_eq!(inbox_count(&provider), before - 1);

    // cmd-k toggles; escape closes; focus comes back each time.
    keys(cx, "cmd-k cmd-k");
    assert_eq!(overlay(&shell, cx), None);
    keys(cx, "tab cmd-k escape");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(
        focused_pane(&shell, cx),
        Some(Pane::Reader),
        "focus returns to the pane that had it"
    );
}

#[gpui::test]
fn search_shows_results_in_the_list_and_escape_leaves_it(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let inbox = list_len(&shell, cx);

    keys(cx, "/");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Search));
    type_text(cx, "sync engine design");
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(title(&shell, cx), "Search: sync engine design");
    assert_eq!(list_len(&shell, cx), 1);
    assert_eq!(
        cursor_thread(&shell, cx).subject,
        "Re: Sync engine design review"
    );
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // The search is scoped to the current account.
    let personal = provider.list_accounts().unwrap()[1].id;
    keys(cx, "cmd-3");
    assert_eq!(
        shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).scope()),
        AccountScope::One(personal)
    );
    assert_eq!(list_len(&shell, cx), 0, "that thread is in another account");
    keys(cx, "cmd-0");
    assert_eq!(list_len(&shell, cx), 1);

    // Escape in the list leaves the search.
    keys(cx, "escape");
    assert_eq!(title(&shell, cx), "Inbox");
    assert_eq!(list_len(&shell, cx), inbox);
}

#[gpui::test]
fn account_keys_switch_scope(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let accounts = provider.list_accounts().unwrap();
    let scope = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).scope())
    };
    let all = list_len(&shell, cx);

    // The numbers follow the sidebar: "All accounts", then the accounts.
    keys(cx, "cmd-2");
    assert_eq!(scope(cx), AccountScope::One(accounts[0].id));
    let first = list_len(&shell, cx);
    assert!(first > 0 && first < all);
    keys(cx, "cmd-4");
    assert_eq!(scope(cx), AccountScope::One(accounts[2].id));
    keys(cx, "cmd-9");
    assert_eq!(scope(cx), AccountScope::One(accounts[2].id), "unchanged");
    assert!(toasts(&shell, cx).contains(&"There is no account 8".to_owned()));
    keys(cx, "cmd-1");
    assert_eq!(scope(cx), AccountScope::All);
    assert_eq!(list_len(&shell, cx), all);
    keys(cx, "cmd-3");
    assert_eq!(scope(cx), AccountScope::One(accounts[1].id));
    // `cmd-0`, the old key, still shows all accounts.
    keys(cx, "cmd-0");
    assert_eq!(scope(cx), AccountScope::All);
}

#[gpui::test]
fn reply_prefills_the_composer_and_cmd_enter_sends(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    let thread = cursor_thread(&shell, cx);
    let sent = ThreadQuery::new(AccountScope::All, MailboxView::label(system_labels::SENT));
    let sent_before = provider.count_threads(&sent).unwrap();
    let messages_before = provider.load_thread(&thread.key).unwrap().messages.len();

    keys(cx, "r");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    // Mail shortcuts are dead while writing: this types into the body.
    type_text(cx, "see you there");
    assert_eq!(provider.count_threads(&sent).unwrap(), sent_before);
    assert_eq!(inbox_count(&provider), list_len(&shell, cx));

    keys(cx, "cmd-enter");
    assert_eq!(overlay(&shell, cx), None, "sending closes the composer");
    assert!(toasts(&shell, cx).contains(&"Message sent".to_owned()));
    let detail = provider.load_thread(&thread.key).unwrap();
    assert_eq!(detail.messages.len(), messages_before + 1);
    let reply = &detail.messages.last().unwrap().message;
    assert_eq!(
        reply.subject,
        format!("Re: {}", thread.subject.trim_start_matches("Re: "))
    );
    assert!(!reply.to.is_empty(), "the reply went to the sender");
    let body = detail.messages.last().unwrap().body.clone().unwrap();
    assert!(body.plain.unwrap().starts_with("see you there"));
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // A new message without recipients is refused in place.
    keys(cx, "c");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    keys(cx, "cmd-enter");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    // Escape closes it; a blank draft is not kept.
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    assert!(provider.list_drafts(AccountScope::All).unwrap().is_empty());

    // A draft with content is saved on escape.
    keys(cx, "c");
    type_text(cx, "someone@example.com");
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    let drafts = provider.list_drafts(AccountScope::All).unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].to[0].email, "someone@example.com");
}

#[gpui::test]
fn the_ai_panel_summarizes_the_open_thread(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let thread = cursor_thread(&shell, cx);
    assert!(!shell.read_with(cx, |shell, _| shell.is_ai_panel_open()));

    keys(cx, "cmd-shift-s");
    shell.read_with(cx, |shell, cx| {
        assert!(shell.is_ai_panel_open());
        let panel = shell.ai_panel().read(cx);
        assert_eq!(panel.state(), &AiRunState::Done);
        assert!(
            panel.output().contains(&thread.subject),
            "{}",
            panel.output()
        );
    });
    // Summarizing does not steal focus from the list.
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // cmd-j focuses the panel; a question typed there is answered.
    keys(cx, "cmd-j");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::AiPanel));
    type_text(cx, "who is involved");
    keys(cx, "enter");
    shell.read_with(cx, |shell, cx| {
        let panel = shell.ai_panel().read(cx);
        assert_eq!(panel.state(), &AiRunState::Done);
        assert!(panel.output().contains("who is involved"));
    });
    // cmd-j again closes the panel and returns to the list.
    keys(cx, "cmd-j");
    assert!(!shell.read_with(cx, |shell, _| shell.is_ai_panel_open()));
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

/// Audit A13: the Assistant button (in the reader's top row) is a pure
/// show / hide wherever focus is, and the panel's own × closes it.
#[gpui::test]
fn the_assistant_button_and_close_button_show_and_hide_the_panel(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let open = |shell: &Entity<Shell>, cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| shell.is_ai_panel_open())
    };
    let click = |cx: &mut VisualTestContext, selector: &'static str| {
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is drawn"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    };
    assert!(!open(&shell, cx));
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // Closed → one click opens it.
    click(cx, "reader-assistant-icon");
    assert!(open(&shell, cx));

    // Open with the list focused → one click closes it (cmd-j would only
    // have focused it), and the list keeps the keyboard.
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx)
    });
    assert!(open(&shell, cx));
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    click(cx, "reader-assistant-icon");
    assert!(!open(&shell, cx));
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // The panel's × closes it and hands the keyboard back to the list.
    keys(cx, "cmd-j");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::AiPanel));
    // Its button can be pressed once it has slid in.
    settle_slide(cx);
    click(cx, "ai-close-icon");
    assert!(!open(&shell, cx));
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

#[gpui::test]
fn chrome_toggles_help_settings_perf_overlay_and_theme(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);

    keys(cx, "?");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Help));
    keys(cx, "?");
    assert_eq!(
        overlay(&shell, cx),
        Some(OverlayKind::Help),
        "`?` is inert in a modal"
    );
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);

    keys(cx, "cmd-,");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Settings));
    // Opening another overlay replaces it; escape still returns to the list.
    keys(cx, "cmd-k");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::CommandPalette));
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    assert!(!shell.read_with(cx, |shell, _| shell.is_perf_overlay_visible()));
    keys(cx, "cmd-alt-p");
    assert!(shell.read_with(cx, |shell, _| shell.is_perf_overlay_visible()));
    keys(cx, "j k");
    keys(cx, "cmd-alt-p");
    assert!(!shell.read_with(cx, |shell, _| shell.is_perf_overlay_visible()));

    // Launched with --dark; the key cycles Dark -> System -> Light -> Dark.
    let mode = |cx: &mut VisualTestContext| cx.update(|_, cx| Theme::get(cx).mode);
    assert_eq!(mode(cx), ThemeMode::Dark);
    keys(cx, "cmd-alt-t");
    assert_eq!(mode(cx), ThemeMode::Dark.next());
    keys(cx, "cmd-alt-t cmd-alt-t");
    assert_eq!(mode(cx), ThemeMode::Dark);
    assert!(cx.update(|_, cx| Theme::get(cx).dark));
}

#[gpui::test]
fn without_accounts_the_onboarding_screen_takes_over(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_with(DemoProvider::empty(), cx);
    shell.read_with(cx, |shell, cx| {
        let mailbox = shell.mailbox().read(cx);
        assert!(mailbox.accounts().is_empty());
        assert_eq!(mailbox.sync_summary(), "No accounts");
    });
    assert_eq!(focused_pane(&shell, cx), None, "no mail pane has focus");

    // Mail shortcuts do nothing; application shortcuts still work.
    keys(cx, "j e c");
    assert_eq!(overlay(&shell, cx), None);
    cx.dispatch_action(keymap::AddAccount);
    cx.run_until_parked();
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::AddAccount));
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);

    // An account appearing (sign-in finished) brings the panes back.
    provider
        .insert_account(&rumomail_core::NewAccount {
            connection: Default::default(),
            email: "new@example.com".into(),
            display_name: "New".into(),
        })
        .unwrap();
    provider.publish(rumomail_core::ServiceEvent::AccountsChanged);
    cx.run_until_parked();
    assert_eq!(
        shell.read_with(cx, |shell, cx| shell.mailbox().read(cx).accounts().len()),
        1
    );
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

#[gpui::test]
fn account_tags_and_shared_labels_reach_the_views(cx: &mut TestAppContext) {
    use rumomail_app::ui::sidebar::SidebarRow;
    use rumomail_core::mutation::MailAction;
    use rumomail_core::{AccountId, SharedLabelId};

    let (shell, provider, cx) = open_with(DemoProvider::with_size(400), cx);
    let rows = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, cx| shell.sidebar().read(cx).rows(cx))
    };
    let scope_titles = |cx: &mut VisualTestContext| -> Vec<String> {
        rows(cx)
            .into_iter()
            .filter_map(|row| match row {
                SidebarRow::Scope { title, .. } => Some(title.to_string()),
                _ => None,
            })
            .collect()
    };
    // Accounts are shown by alias, coloured by their tag colour.
    assert_eq!(
        scope_titles(cx),
        ["All accounts", "Work", "Personal", "Engine"]
    );
    let expected = cx.read(|cx| {
        let account = provider.list_accounts().unwrap().remove(2);
        Theme::get(cx).account_tag(&account)
    });
    let engine_color = rows(cx).into_iter().find_map(|row| match row {
        SidebarRow::Scope { title, color, .. } if title.as_ref() == "Engine" => color,
        _ => None,
    });
    assert_eq!(engine_color, Some(expected));

    // Changing the alias through the service shows up without a restart.
    let mut account = provider.list_accounts().unwrap().remove(0);
    account.alias = Some("Northwind".into());
    MailService::update_account(&provider, &account).unwrap();
    cx.run_until_parked();
    assert_eq!(scope_titles(cx)[1], "Northwind");

    // The shared label is one sidebar row; its linked per-account labels are
    // folded into it in the unified view.
    let travel = SharedLabelId(1);
    let shared_row = rows(cx)
        .into_iter()
        .find(|row| matches!(row, SidebarRow::Shared { id, .. } if *id == travel))
        .expect("shared label row");
    let travel_labels = rows(cx)
        .iter()
        .filter(|row| matches!(row, SidebarRow::Label { title, .. } if title.as_ref() == "Travel"))
        .count();
    assert_eq!(travel_labels, 0);

    // Activating it shows one merged list across accounts.
    shell.update(cx, |shell, cx| {
        shell
            .sidebar()
            .update(cx, |sidebar, cx| sidebar.activate(&shared_row, cx));
    });
    cx.run_until_parked();
    let (title, view) = shell.read_with(cx, |shell, cx| {
        let mailbox = shell.mailbox().read(cx);
        (mailbox.title(), mailbox.query().view.clone())
    });
    assert_eq!(title, "Travel");
    assert_eq!(view, MailboxView::SharedLabel(travel));
    let query = ThreadQuery::new(AccountScope::All, MailboxView::SharedLabel(travel));
    let merged = provider.count_threads(&query).unwrap() as usize;
    assert!(merged >= 2);
    assert_eq!(list_len(&shell, cx), merged);

    // Applying the shared label to a thread of an unlinked account links it
    // and the list and the cached shared label follow.
    let engine_thread = provider
        .list_threads(
            &ThreadQuery::inbox(AccountScope::One(AccountId(3))),
            &rumomail_core::query::PageRequest::top(1),
        )
        .unwrap()
        .threads
        .remove(0);
    provider
        .apply(&MailAction::ModifySharedLabels {
            threads: vec![engine_thread.key],
            add: vec![travel],
            remove: vec![],
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(list_len(&shell, cx), merged + 1);
    let links = shell.read_with(cx, |shell, cx| {
        shell
            .mailbox()
            .read(cx)
            .shared_label(travel)
            .map(|s| (s.links.len(), s.threads_total as usize))
    });
    assert_eq!(links, Some((3, merged + 1)));
}

#[gpui::test]
fn nested_labels_form_a_tree_that_collapses_from_the_keyboard(cx: &mut TestAppContext) {
    use rumomail_app::ui::sidebar::SidebarRow;

    let (shell, _provider, cx) = open_shell(cx);
    let tree = |cx: &mut VisualTestContext| -> Vec<(String, usize, Option<bool>)> {
        shell.read_with(cx, |shell, cx| {
            shell
                .sidebar()
                .read(cx)
                .rows(cx)
                .into_iter()
                .filter_map(|row| match row {
                    SidebarRow::Label {
                        title,
                        depth,
                        expanded,
                        ..
                    } => Some((title.to_string(), depth, expanded)),
                    SidebarRow::Folder {
                        title,
                        depth,
                        expanded,
                        ..
                    } => Some((title.to_string(), depth, Some(expanded))),
                    _ => None,
                })
                .collect()
        })
    };
    // "Projects/Sync engine" is drawn as a child of "Projects".
    let before = tree(cx);
    let parent = before
        .iter()
        .position(|(title, depth, expanded)| {
            title == "Projects" && *depth == 0 && *expanded == Some(true)
        })
        .expect("a Projects parent row");
    assert_eq!(before[parent + 1], ("Sync engine".to_owned(), 1, None));

    // Put the sidebar cursor on the child, then `left` walks to the parent
    // and a second `left` collapses it; `right` expands it again.
    keys(cx, "tab tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Sidebar));
    let child_ix = shell.read_with(cx, |shell, cx| {
        shell
            .sidebar()
            .read(cx)
            .rows(cx)
            .into_iter()
            .filter(SidebarRow::is_selectable)
            .position(|row| matches!(&row, SidebarRow::Label { title, depth: 1, .. } if title.as_ref() == "Sync engine"))
            .unwrap()
    });
    let cursor = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, cx| shell.sidebar().read(cx).cursor())
    };
    keys(cx, "shift-g");
    while cursor(cx) > child_ix {
        keys(cx, "k");
    }
    assert_eq!(cursor(cx), child_ix);
    keys(cx, "left");
    assert_eq!(
        cursor(cx),
        child_ix - 1,
        "left on a child goes to its parent"
    );
    keys(cx, "left");
    let collapsed = tree(cx);
    assert_eq!(collapsed.len(), before.len() - 1);
    assert_eq!(collapsed[parent].2, Some(false));
    assert!(!collapsed.iter().any(|(title, ..)| title == "Sync engine"));
    keys(cx, "right");
    assert_eq!(tree(cx), before);
    // Enter on the child opens the label.
    keys(cx, "j enter");
    assert_eq!(title(&shell, cx), "Projects/Sync engine");
}

/// The sidebar cursor stays where the keyboard put it: mailbox notifications
/// (sync polls, counts, labels reloading) must not snap it back to the
/// mailbox on show, and moving it scrolls the row into view.
#[gpui::test]
fn the_sidebar_cursor_stays_put_and_scrolls_into_view(cx: &mut TestAppContext) {
    use rumomail_app::ui::sidebar::SidebarRow;
    let (shell, _provider, cx) = open_shell(cx);
    // A short window: the labels at the end are below the fold.
    cx.simulate_resize(gpui::size(gpui::px(1100.), gpui::px(420.)));
    keys(cx, "shift-tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Sidebar));
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let cursor = |cx: &mut VisualTestContext| sidebar.read_with(cx, |s, _| s.cursor());
    let row_title = |cx: &mut VisualTestContext| {
        sidebar.read_with(cx, |s, cx| match s.selected_row(cx) {
            Some(SidebarRow::Mailbox { title, .. }) => title.to_string(),
            Some(SidebarRow::Label { title, .. }) | Some(SidebarRow::Folder { title, .. }) => {
                title.to_string()
            }
            other => format!("{other:?}"),
        })
    };
    let notify = |cx: &mut VisualTestContext| {
        // What a sync poll does: status and counts change, labels reload.
        shell.update(cx, |shell, cx| {
            shell.mailbox().update(cx, |mailbox, cx| {
                let accounts: Vec<_> = mailbox.accounts().iter().map(|a| a.id).collect();
                for account in accounts {
                    mailbox.reload_labels(account, cx);
                }
                cx.notify();
            });
        });
        cx.run_until_parked();
    };

    assert_eq!(row_title(cx), "Inbox", "starts on the mailbox shown");
    keys(cx, "j j");
    let on = cursor(cx);
    let title_before = row_title(cx);
    assert_ne!(title_before, "Inbox");
    notify(cx);
    notify(cx);
    assert_eq!(cursor(cx), on, "the cursor did not snap back to Inbox");
    assert_eq!(row_title(cx), title_before);
    assert_eq!(title(&shell, cx), "Inbox", "nothing was activated");

    // The last row is below the fold: jumping there scrolls it into view.
    assert_eq!(sidebar.read_with(cx, |s, _| s.scroll_top()), 0.);
    keys(cx, "shift-g");
    let last = cursor(cx);
    assert!(last > on + 5, "the sidebar has rows below, cursor {last}");
    assert!(
        sidebar.read_with(cx, |s, _| s.scroll_top()) > 0.,
        "the sidebar scrolled to show the cursor"
    );
    notify(cx);
    assert_eq!(cursor(cx), last);
    keys(cx, "g g");
    assert_eq!(cursor(cx), 0);
    assert_eq!(sidebar.read_with(cx, |s, _| s.scroll_top()), 0.);

    // Showing another mailbox from elsewhere still moves the cursor there.
    keys(cx, "tab g s");
    assert_eq!(title(&shell, cx), "Starred");
    assert_eq!(row_title(cx), "Starred");
}

/// The sidebar is a cached view: frames drawn for the rest of the window
/// (list cursor, reader, the palette spring, toasts, the perf overlay) reuse
/// its rows instead of rebuilding and laying out every mailbox and label row
/// each time. Anything the sidebar shows still rebuilds it.
#[gpui::test]
fn frames_for_other_panes_reuse_the_sidebar(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let renders = |cx: &mut VisualTestContext| sidebar.read_with(cx, |s, _| s.render_count());
    let frames =
        |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.perf().snapshot().frames);
    // The perf overlay counts the frames the window really drew.
    shell.update(cx, |shell, cx| shell.set_perf_overlay_visible(true, cx));
    cx.run_until_parked();
    let (sidebar_before, frames_before) = (renders(cx), frames(cx));
    assert!(sidebar_before > 0, "the sidebar was drawn");
    let thread_list = shell.read_with(cx, |shell, _| shell.thread_list().clone());
    for _ in 0..6 {
        thread_list.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        shell.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }
    assert!(
        frames(cx) >= frames_before + 6,
        "the window drew a frame each time ({} -> {})",
        frames_before,
        frames(cx)
    );
    assert_eq!(
        renders(cx),
        sidebar_before,
        "frames for the list and the root reused the sidebar"
    );

    // Its own notification rebuilds it, once per frame.
    sidebar.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(renders(cx), sidebar_before + 1);
    // So does a change it shows: another mailbox becomes current.
    keys(cx, "g s");
    assert_eq!(title(&shell, cx), "Starred");
    assert!(
        renders(cx) > sidebar_before + 1,
        "the new current row is drawn"
    );
    // A theme change refreshes the whole window, the sidebar included.
    let before_theme = renders(cx);
    cx.update(|_, cx| rumomail_app::ui::settings::set_theme_mode(ThemeMode::Light, cx));
    cx.run_until_parked();
    assert!(renders(cx) > before_theme, "the theme reached the sidebar");
}

/// A mailbox with hundreds of labels: the sidebar builds only the rows on
/// screen, so redrawing it costs what a short one does; the keyboard still
/// reaches the last label (the list scrolls to it).
#[gpui::test]
fn a_sidebar_with_hundreds_of_labels_builds_only_the_rows_on_screen(cx: &mut TestAppContext) {
    use rumomail_app::ui::sidebar::SidebarRow;
    use rumomail_core::backend::RemoteLabel;
    use rumomail_core::{LabelId, LabelKind};
    let (shell, provider, cx) = open_shell(cx);
    cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(800.)));
    let account = provider.list_accounts().unwrap()[0].id;
    for n in 0..400 {
        provider
            .upsert_label(
                account,
                &RemoteLabel {
                    id: LabelId::new(format!("local:many-{n}")),
                    name: format!("Project {n:03}"),
                    kind: LabelKind::User,
                    color: None,
                    show_in_sidebar: true,
                },
            )
            .unwrap();
    }
    shell.update(cx, |shell, cx| {
        shell
            .mailbox()
            .update(cx, |mailbox, cx| mailbox.reload_labels(account, cx))
    });
    cx.run_until_parked();
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let rows = sidebar.read_with(cx, |s, cx| s.rows(cx).len());
    assert!(rows > 400, "{rows} rows");

    // One redraw of the sidebar builds about a screenful of rows.
    let before = sidebar.read_with(cx, |s, _| s.items_built());
    sidebar.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    let built = sidebar.read_with(cx, |s, _| s.items_built()) - before;
    assert!(
        (1..=80).contains(&built),
        "{built} of {rows} rows were built for one frame"
    );

    // The last label is a key away and scrolled into view.
    keys(cx, "shift-tab");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Sidebar));
    keys(cx, "shift-g");
    let (selected, last) =
        sidebar.read_with(cx, |s, cx| (s.selected_row(cx), s.rows(cx).last().cloned()));
    assert!(matches!(&last, Some(SidebarRow::Label { .. })), "{last:?}");
    assert_eq!(selected, last, "the cursor is on the last label");
    assert!(sidebar.read_with(cx, |s, _| s.scroll_top()) > 400. * 20.);
    keys(cx, "g g");
    assert_eq!(sidebar.read_with(cx, |s, _| s.scroll_top()), 0.);
}

/// The smallest window shows one pane at a time and the keys still walk
/// between them; a wide window shows them all.
#[gpui::test]
fn a_small_window_shows_the_pane_in_use(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open_shell(cx);
    let shown = |cx: &mut VisualTestContext| {
        shell.update_in(cx, |shell, window, cx| shell.panes_shown(window, cx))
    };
    assert_eq!(shown(cx), [Pane::Sidebar, Pane::ThreadList, Pane::Reader]);

    let (width, height) = rumomail_app::app::MIN_WINDOW;
    cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(height)));
    cx.run_until_parked();
    assert_eq!(shown(cx), [Pane::ThreadList]);

    // Opening a conversation shows the reader, with the keyboard in it.
    keys(cx, "enter");
    assert_eq!(shown(cx), [Pane::Reader]);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    // Back to the list, on to the sidebar.
    keys(cx, "u");
    assert_eq!(shown(cx), [Pane::ThreadList]);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    keys(cx, "shift-tab");
    assert_eq!(shown(cx), [Pane::Sidebar]);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Sidebar));
    // An overlay does not change which pane is behind it.
    keys(cx, "cmd-k");
    assert_eq!(shown(cx), [Pane::Sidebar]);
    keys(cx, "escape");
    assert_eq!(shown(cx), [Pane::Sidebar]);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Sidebar));

    // Widening the window brings the other panes back.
    cx.simulate_resize(gpui::size(gpui::px(1280.), gpui::px(800.)));
    cx.run_until_parked();
    assert_eq!(shown(cx), [Pane::Sidebar, Pane::ThreadList, Pane::Reader]);
}

/// The user's report: n, u, r… did nothing after clicking around the
/// window. A click on the chrome focused the window's root, where no mail
/// shortcut applies; focus could also be left on nothing (a closed picker)
/// or survive window switches in that state. Wherever focus goes, the next
/// key must reach a pane.
#[gpui::test]
fn shortcuts_keep_working_after_clicks_on_the_chrome_and_lost_focus(cx: &mut TestAppContext) {
    use gpui::{Focusable, Modifiers, point, px};
    let (shell, _provider, cx) = open_shell(cx);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    let size = cx.update(|window, _| window.viewport_size());
    // j moves the list cursor: the probe that a single letter arrived.
    let j_moves = |cx: &mut VisualTestContext, what: &str| {
        let before = selected(&shell, cx);
        keys(cx, "j");
        assert_eq!(selected(&shell, cx), before + 1, "j after {what}");
    };
    j_moves(cx, "start-up");

    // The panes' top rows (the title bar: the list's between its title
    // and its count, the reader's right of its buttons), the status bar
    // and the strip by the traffic lights.
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let list_title = cx.debug_bounds("list-header").expect("the list's top row");
    let list_title = point(list_title.center().x, list_title.top() + px(6.));
    let print = cx
        .debug_bounds("reader-print-icon")
        .expect("the reader's toolbar");
    let reader_title = point(print.right() + px(40.), print.center().y);
    for (what, at) in [
        ("a click on the list's title row", list_title),
        ("a click on the reader's title row", reader_title),
        (
            "a click on the status bar",
            point(size.width * 0.5, size.height - px(6.)),
        ),
        ("a click by the traffic lights", point(px(90.), px(12.))),
    ] {
        cx.simulate_click(at, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList), "{what}");
        j_moves(cx, what);
    }

    // The reader keeps the keyboard through a click on the chrome too.
    keys(cx, "enter");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    cx.simulate_click(list_title, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    keys(cx, "u");
    assert_eq!(
        focused_pane(&shell, cx),
        Some(Pane::ThreadList),
        "u went back"
    );

    // Focus put on the root, or on nothing at all, comes back to the pane
    // that had it before the next key.
    let root = shell.read_with(cx, |shell, cx| shell.focus_handle(cx));
    cx.update(|window, cx| window.focus(&root, cx));
    cx.run_until_parked();
    assert_eq!(
        focused_pane(&shell, cx),
        Some(Pane::ThreadList),
        "root focus"
    );
    j_moves(cx, "focus on the root");
    keys(cx, "enter");
    cx.update(|window, cx| window.blur(cx));
    cx.run_until_parked();
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader), "blurred");
    keys(cx, "u");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // Away from the window and back, with focus lost meanwhile.
    cx.deactivate_window();
    cx.update(|window, cx| window.blur(cx));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    assert_eq!(
        focused_pane(&shell, cx),
        Some(Pane::ThreadList),
        "reactivated"
    );
    j_moves(cx, "re-activation");

    // Every overlay hands the keyboard back to a pane when it closes.
    for open in ["cmd-k", "?", "cmd-,", "/", "cmd-k escape cmd-,"] {
        keys(cx, open);
        assert!(overlay(&shell, cx).is_some(), "{open} opened an overlay");
        keys(cx, "escape");
        assert_eq!(overlay(&shell, cx), None, "{open}");
        assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList), "{open}");
        j_moves(cx, open);
    }
}

// ---- hold ⌘: shortcut badges ----

fn modifiers(cx: &mut VisualTestContext, modifiers: gpui::Modifiers) {
    cx.simulate_event(gpui::ModifiersChangedEvent {
        modifiers,
        capslock: Default::default(),
    });
    cx.run_until_parked();
}

/// ⌘ on the Mac, Ctrl on Windows.
fn primary() -> gpui::Modifiers {
    if cfg!(windows) {
        gpui::Modifiers {
            control: true,
            ..Default::default()
        }
    } else {
        gpui::Modifiers::command()
    }
}

/// Let a sidebar or assistant slide finish: frames 100 ms apart until the
/// spring is at rest (tests have no frame loop; the clock moves only when
/// told to).
fn settle_slide(cx: &mut VisualTestContext) {
    for _ in 0..6 {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
    }
    cx.run_until_parked();
}

fn hints_shown(cx: &mut VisualTestContext) -> bool {
    cx.update(|window, cx| shortcut_hints::visible(window, cx))
}

fn wait(cx: &mut VisualTestContext, duration: std::time::Duration) {
    cx.executor().advance_clock(duration);
    cx.run_until_parked();
}

/// Lets the badges' fade finish: the clock past it, then the frame the
/// fade asked for (tests have no frame loop).
fn settle(cx: &mut VisualTestContext) {
    wait(cx, std::time::Duration::from_millis(300));
    cx.update(|window, cx| {
        window.simulate_next_frame(cx);
    });
    cx.run_until_parked();
}

/// The assistant button's badge, named by its text (`⌘J`).
fn assistant_badge() -> &'static str {
    let name = format!(
        "reader-assistant-shortcut {}",
        keymap::display_keys("cmd-j")
    );
    Box::leak(name.into_boxed_str())
}

/// The bounds of the badge of control `id` with `keys` (GPUI syntax).
fn badge_bounds(
    cx: &mut VisualTestContext,
    id: &str,
    keys: &str,
) -> Option<gpui::Bounds<gpui::Pixels>> {
    let selector = format!("{id}-shortcut {}", keymap::display_keys(keys));
    cx.debug_bounds(Box::leak(selector.into_boxed_str()))
}

/// Every pair of `badges` is apart, and each is inside the window.
fn assert_apart_and_inside(
    cx: &mut VisualTestContext,
    badges: &[(&str, gpui::Bounds<gpui::Pixels>)],
) {
    let window = cx.update(|window, _| window.viewport_size());
    for (i, (name, a)) in badges.iter().enumerate() {
        assert!(
            a.left() >= gpui::px(0.)
                && a.top() >= gpui::px(0.)
                && a.right() <= window.width
                && a.bottom() <= window.height,
            "{name} {a:?} is inside the {window:?} window"
        );
        for (other, b) in &badges[i + 1..] {
            assert!(!a.intersects(b), "{name} {a:?} overlaps {other} {b:?}");
        }
    }
}

#[gpui::test]
fn holding_cmd_for_a_moment_shows_every_buttons_shortcut(cx: &mut TestAppContext) {
    let (_shell, _, cx) = open_shell(cx);
    cx.update(|window, _| window.activate_window());
    let assistant_badge = assistant_badge();
    let icon_before = cx.debug_bounds("reader-assistant-icon").expect("drawn");
    assert!(cx.debug_bounds(assistant_badge).is_none());

    // A short hold (a quick ⌘C) shows nothing.
    modifiers(cx, primary());
    wait(cx, std::time::Duration::from_millis(400));
    assert!(!hints_shown(cx), "400 ms is not long enough");
    assert!(cx.debug_bounds(assistant_badge).is_none());

    // 700 ms: every button with a ⌘ shortcut shows it, every icon-only
    // button its letter too, and nothing moves.
    wait(cx, std::time::Duration::from_millis(300));
    assert!(hints_shown(cx));
    settle(cx);
    let badge = cx
        .debug_bounds(assistant_badge)
        .expect("the assistant button's badge");
    assert!(cx.debug_bounds("sidebar-compose-shortcut c").is_some());
    assert!(cx.debug_bounds("reader-archive-shortcut e").is_some());
    // A text button that shows its key already gets no second one.
    assert!(cx.debug_bounds("reader-footer-reply-shortcut r").is_none());
    assert!(
        cx.debug_bounds(Box::leak(
            format!(
                "sidebar-settings-shortcut {}",
                keymap::display_keys("cmd-,")
            )
            .into_boxed_str()
        ))
        .is_some(),
        "the sidebar (a cached view) shows its badges too"
    );
    assert_eq!(
        cx.debug_bounds("reader-assistant-icon"),
        Some(icon_before),
        "badges take no room"
    );
    // Centred under its button, over the button's lower edge.
    let button = icon_before;
    assert!((f32::from(badge.center().x) - f32::from(button.center().x)).abs() <= 1.);
    assert!(badge.top() > button.center().y && badge.bottom() > button.bottom());

    // Releasing ⌘ hides them.
    modifiers(cx, gpui::Modifiers::default());
    assert!(!hints_shown(cx));
    settle(cx);
    assert!(cx.debug_bounds(assistant_badge).is_none());
}

#[gpui::test]
fn the_sidebar_numbers_all_accounts_then_each_account(cx: &mut TestAppContext) {
    let (_shell, _, cx) = open_shell(cx);
    cx.update(|window, _| window.activate_window());
    modifiers(cx, primary());
    wait(
        cx,
        shortcut_hints::HOLD + std::time::Duration::from_millis(50),
    );
    settle(cx);
    let all = badge_bounds(cx, "sidebar-all-accounts", "cmd-1").expect("⌘1 by All accounts");
    let first = badge_bounds(cx, "sidebar-account-1", "cmd-2").expect("⌘2 by the first account");
    let second = badge_bounds(cx, "sidebar-account-2", "cmd-3").expect("⌘3 by the second");
    // One column, in sidebar order, each centred on its row's height.
    assert_eq!(all.right(), first.right());
    assert_eq!(first.right(), second.right());
    assert!(all.top() < first.top() && first.top() < second.top());
    let row = (0..6)
        .filter_map(|n| {
            cx.debug_bounds(Box::leak(
                format!("sidebar-row-{n}-trailing").into_boxed_str(),
            ))
        })
        .find(|row| row.top() <= first.center().y && first.center().y <= row.bottom())
        .expect("the first account's row");
    assert!((f32::from(row.center().y) - f32::from(first.center().y)).abs() <= 1.);
    assert_eq!(row.right(), first.right(), "over the unread count");
    // Nothing with the old numbering.
    assert!(badge_bounds(cx, "sidebar-account-1", "cmd-1").is_none());

    let mut badges = vec![("⌘1", all), ("⌘2", first), ("⌘3", second)];
    for (name, id, keys) in [
        ("assistant", "reader-assistant", "cmd-j"),
        ("settings", "sidebar-settings", "cmd-,"),
        ("sync", "sidebar-status", "cmd-r"),
        ("sidebar", "sidebar-toggle", "cmd-ctrl-s"),
    ] {
        if let Some(bounds) = badge_bounds(cx, id, keys) {
            badges.push((name, bounds));
        }
    }
    assert!(badges.len() >= 5, "{badges:?}");
    assert_apart_and_inside(cx, &badges);
}

/// The pinned sidebar button's badge (`⌃⌘S`) shows under it, clear of
/// the traffic lights and of Compose's badge, with the sidebar shown or
/// hidden.
#[gpui::test]
fn the_sidebar_buttons_badge_keeps_clear_of_the_lights_and_compose(cx: &mut TestAppContext) {
    let (_shell, _, cx) = open_shell(cx);
    cx.update(|window, _| window.activate_window());
    // The traffic lights: three 14 pt buttons 20 pt apart from (15, 15)
    // (`app::TRAFFIC_LIGHTS`).
    let (x, y) = rumomail_app::app::TRAFFIC_LIGHTS;
    let lights = gpui::Bounds::new(
        gpui::point(gpui::px(x), gpui::px(y)),
        gpui::size(gpui::px(54.), gpui::px(14.)),
    );
    for (state, compose) in [("shown", "sidebar-compose"), ("hidden", "chrome-compose")] {
        modifiers(cx, primary());
        wait(
            cx,
            shortcut_hints::HOLD + std::time::Duration::from_millis(50),
        );
        settle(cx);
        let toggle = cx.debug_bounds("sidebar-toggle-icon").expect("the button");
        let badge = badge_bounds(cx, "sidebar-toggle", "cmd-ctrl-s")
            .unwrap_or_else(|| panic!("{state}: the sidebar button's badge"));
        let compose =
            badge_bounds(cx, compose, "c").unwrap_or_else(|| panic!("{state}: Compose's badge"));
        assert!(
            !badge.intersects(&lights),
            "{state}: {badge:?} over the lights"
        );
        assert!(
            !badge.intersects(&compose),
            "{state}: {badge:?} {compose:?}"
        );
        assert!(
            badge.top() > toggle.center().y,
            "{state}: {badge:?} under {toggle:?}"
        );
        modifiers(cx, gpui::Modifiers::default());
        settle(cx);
        if state == "shown" {
            keys(cx, "cmd-ctrl-s");
            settle_slide(cx);
        }
    }
}

/// The badges of the reader's whole toolbar, at a window `width` wide.
fn toolbar_badges_apart(width: f32, at_least: usize, cx: &mut TestAppContext) {
    let (_shell, _, cx) = open_shell(cx);
    cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(900.)));
    cx.run_until_parked();
    modifiers(cx, primary());
    wait(
        cx,
        shortcut_hints::HOLD + std::time::Duration::from_millis(50),
    );
    settle(cx);
    let mut badges = Vec::new();
    for (id, keys) in [
        ("reader-archive", "e"),
        ("reader-trash", "#"),
        ("reader-unread", "shift-u"),
        ("reader-star", "s"),
        ("reader-label", "l"),
        ("reader-move", "v"),
        ("reader-snooze", "h"),
        ("reader-reply", "r"),
        ("reader-reply-all", "a"),
        ("reader-forward", "f"),
        ("reader-summarize", "cmd-shift-s"),
        ("reader-sender", "b"),
        ("reader-print", "cmd-shift-p"),
        ("reader-assistant", "cmd-j"),
    ] {
        // A button folded into the toolbar's "More" menu has none.
        if let Some(bounds) = badge_bounds(cx, id, keys) {
            badges.push((id, bounds));
        }
    }
    assert!(badges.len() >= at_least, "{width}: {badges:?}");
    assert_apart_and_inside(cx, &badges);
}

#[gpui::test]
fn the_reader_toolbars_badges_never_overlap_at_1440(cx: &mut TestAppContext) {
    // Every button is on the toolbar at this width.
    toolbar_badges_apart(1440., 14, cx);
}

#[gpui::test]
fn the_reader_toolbars_badges_never_overlap_at_1000(cx: &mut TestAppContext) {
    toolbar_badges_apart(1000., 6, cx);
}

#[gpui::test]
fn the_composers_dense_toolbar_badges_never_overlap(cx: &mut TestAppContext) {
    let (shell, _, cx) = open_shell(cx);
    keys(cx, "c");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    modifiers(cx, primary());
    wait(
        cx,
        shortcut_hints::HOLD + std::time::Duration::from_millis(50),
    );
    settle(cx);
    let mut badges = Vec::new();
    for (id, keys) in [
        ("composer-bold", "cmd-b"),
        ("composer-italic", "cmd-i"),
        ("composer-underline", "cmd-u"),
        ("composer-strikethrough", "cmd-shift-x"),
        ("composer-code", "cmd-e"),
        ("composer-bullets", "cmd-shift-8"),
        ("composer-numbers", "cmd-shift-7"),
        ("composer-quote", "cmd-shift-9"),
        ("composer-attach", "cmd-shift-a"),
    ] {
        let bounds = badge_bounds(cx, id, keys).unwrap_or_else(|| panic!("{id} shows {keys}"));
        badges.push((id, bounds));
    }
    assert_apart_and_inside(cx, &badges);
}

#[gpui::test]
fn another_key_or_modifier_or_a_click_cancels_the_hints(cx: &mut TestAppContext) {
    let (_shell, _, cx) = open_shell(cx);
    let two_seconds = shortcut_hints::HOLD + std::time::Duration::from_millis(50);

    // Another key during the hold: the timer is cancelled.
    modifiers(cx, primary());
    keys(cx, "cmd-shift-z");
    wait(cx, two_seconds);
    assert!(!hints_shown(cx), "a key during the hold cancels it");

    // Another modifier joining ⌘ (⌘⇧ is a chord in the making).
    modifiers(cx, gpui::Modifiers::default());
    modifiers(cx, primary());
    modifiers(
        cx,
        gpui::Modifiers {
            shift: true,
            ..primary()
        },
    );
    wait(cx, two_seconds);
    assert!(!hints_shown(cx), "another modifier cancels the hold");

    // Shown, then a key: hidden at once.
    modifiers(cx, gpui::Modifiers::default());
    modifiers(cx, primary());
    wait(cx, two_seconds);
    assert!(hints_shown(cx));
    keys(cx, "j");
    assert!(!hints_shown(cx), "any key hides the badges");

    // Shown, then a click.
    modifiers(cx, gpui::Modifiers::default());
    modifiers(cx, primary());
    wait(cx, two_seconds);
    assert!(hints_shown(cx));
    cx.simulate_click(
        gpui::point(gpui::px(600.), gpui::px(400.)),
        gpui::Modifiers::default(),
    );
    cx.run_until_parked();
    assert!(!hints_shown(cx), "a click hides the badges");
    assert!(
        !cx.update(|_, cx| shortcut_hints::holding(cx)),
        "and does not start another hold"
    );
}

#[gpui::test]
fn cmd_k_while_holding_still_opens_the_palette(cx: &mut TestAppContext) {
    let (shell, _, cx) = open_shell(cx);
    // Pressed before the hints show…
    modifiers(cx, primary());
    keys(cx, "cmd-k");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::CommandPalette));
    keys(cx, "escape");
    modifiers(cx, gpui::Modifiers::default());
    assert_eq!(overlay(&shell, cx), None);

    // …and after.
    modifiers(cx, primary());
    wait(
        cx,
        shortcut_hints::HOLD + std::time::Duration::from_millis(50),
    );
    assert!(hints_shown(cx));
    keys(cx, "cmd-k");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::CommandPalette));
    assert!(!hints_shown(cx), "the shortcut hides the badges");
}

#[gpui::test]
fn under_a_dialog_only_the_dialogs_buttons_show_their_keys(cx: &mut TestAppContext) {
    let (shell, _, cx) = open_shell(cx);
    keys(cx, "c");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    modifiers(cx, primary());
    wait(
        cx,
        shortcut_hints::HOLD + std::time::Duration::from_millis(50),
    );
    settle(cx);
    let attach = format!(
        "composer-attach-shortcut {}",
        keymap::display_keys("cmd-shift-a")
    );
    assert!(
        cx.debug_bounds(Box::leak(attach.into_boxed_str()))
            .is_some(),
        "the composer's buttons show their keys"
    );
    assert!(
        cx.debug_bounds(assistant_badge()).is_none(),
        "the toolbar under the dialog does not"
    );
}

// ---- block sender ----

fn blocked_senders(provider: &DemoProvider) -> Vec<String> {
    provider
        .list_blocked_senders(AccountScope::All)
        .unwrap()
        .into_iter()
        .map(|sender| sender.email)
        .collect()
}

#[gpui::test]
fn shift_b_blocks_the_sender_from_the_list_or_the_reader_and_z_undoes_it(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open_shell(cx);
    assert!(blocked_senders(&provider).is_empty());
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    let thread = cursor_thread(&shell, cx);
    let me = provider
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|account| account.id == thread.key.account_id)
        .unwrap()
        .email
        .to_lowercase();
    let sender = thread
        .participants
        .iter()
        .rev()
        .map(|p| p.email.to_lowercase())
        .find(|email| *email != me)
        .expect("someone wrote");
    let inbox = list_len(&shell, cx);

    // In the list: no question, the cursor conversation's sender.
    keys(cx, "shift-b");
    assert_eq!(overlay(&shell, cx), None, "nothing to answer");
    assert_eq!(blocked_senders(&provider), vec![sender.clone()]);
    assert!(
        toasts(&shell, cx)
            .iter()
            .any(|toast| toast.starts_with("Blocked")),
        "{:?}",
        toasts(&shell, cx)
    );
    assert!(
        list_len(&shell, cx) < inbox,
        "their Inbox conversations went to Trash"
    );
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));

    // `z` undoes both.
    keys(cx, "z");
    assert!(blocked_senders(&provider).is_empty(), "unblocked");
    assert_eq!(list_len(&shell, cx), inbox, "and back in the Inbox");

    // In the reader: the sender of the message it shows.
    keys(cx, "enter");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::Reader));
    keys(cx, "shift-b");
    assert_eq!(blocked_senders(&provider).len(), 1);
    keys(cx, "z");
    assert!(blocked_senders(&provider).is_empty());
}
