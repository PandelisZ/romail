//! The sidebar's right-click menu, reordering and hiding (`[sidebar]`),
//! driven through GPUI's test harness against the in-memory demo provider.

mod hang_guard;
use gpui::{Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::state::{AppState, Services};
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};
use rumomail_app::ui::sidebar::customize::{self, Command, MenuEntry};
use rumomail_app::ui::sidebar::{SideView, Sidebar, SidebarRow, layout};
use rumomail_core::config::SidebarConfig;
use rumomail_core::query::MailboxView;
use rumomail_core::system_labels;

fn open(cx: &mut TestAppContext) -> (Entity<Shell>, Entity<Sidebar>, &mut VisualTestContext) {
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
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.run_until_parked();
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    (shell, sidebar, cx)
}

fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

fn config(cx: &mut VisualTestContext) -> SidebarConfig {
    cx.read(|cx| AppState::get(cx).config.sidebar.clone())
}

fn rows(sidebar: &Entity<Sidebar>, cx: &mut VisualTestContext) -> Vec<SidebarRow> {
    sidebar.read_with(cx, |sidebar, cx| sidebar.rows(cx))
}

/// The titles of the Mailboxes section, top to bottom.
fn mailbox_titles(sidebar: &Entity<Sidebar>, cx: &mut VisualTestContext) -> Vec<String> {
    rows(sidebar, cx)
        .into_iter()
        .filter_map(|row| match row {
            SidebarRow::Mailbox { title, .. } | SidebarRow::View { title, .. } => {
                Some(title.to_string())
            }
            _ => None,
        })
        .collect()
}

fn mailbox_row(sidebar: &Entity<Sidebar>, id: &str, cx: &mut VisualTestContext) -> SidebarRow {
    rows(sidebar, cx)
        .into_iter()
        .find(|row| matches!(row, SidebarRow::Mailbox { id: found, .. } if *found == id))
        .unwrap_or_else(|| panic!("{id} is in the sidebar"))
}

fn labels(entries: &[Option<MenuEntry>]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| match entry {
            Some(entry) => entry.label.clone(),
            None => "-".to_owned(),
        })
        .collect()
}

fn entry<'a>(entries: &'a [Option<MenuEntry>], label: &str) -> &'a MenuEntry {
    entries
        .iter()
        .flatten()
        .find(|e| e.label == label)
        .unwrap_or_else(|| panic!("{label} is in {:?}", labels(entries)))
}

fn run(sidebar: &Entity<Sidebar>, row: &SidebarRow, command: Command, cx: &mut VisualTestContext) {
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.run_command(row, command, window, cx)
    });
    cx.run_until_parked();
}

fn hide(key: &str, cx: &mut VisualTestContext) -> bool {
    let hidden = cx.update(|_, cx| customize::set_hidden(key, true, cx));
    cx.run_until_parked();
    hidden
}

const DEFAULT_TITLES: [&str; 12] = [
    "Inbox",
    "Starred",
    "Drafts",
    "Sent",
    "All Mail",
    "Spam",
    "Trash",
    "Snoozed",
    "Waiting",
    "Scheduled",
    "Outbox",
    "Contacts",
];

/// A mailbox, an account and the Canvas each have their menu; a right
/// click opens it as a real menu.
#[gpui::test]
fn mailbox_account_and_canvas_rows_have_their_menus(cx: &mut TestAppContext) {
    let (shell, sidebar, cx) = open(cx);
    assert_eq!(mailbox_titles(&sidebar, cx), DEFAULT_TITLES);

    let inbox = mailbox_row(&sidebar, system_labels::INBOX, cx);
    let entries = sidebar.read_with(cx, |s, cx| s.menu_entries(&inbox, cx));
    assert_eq!(
        labels(&entries),
        [
            "Open",
            "Mark All as Read",
            "-",
            "Move Up",
            "Move Down",
            "-",
            "Hide \"Inbox\"",
            "Customise Sidebar…",
            "Hide Sidebar",
        ]
    );
    assert_eq!(
        entry(&entries, "Hide Sidebar").keys.as_deref(),
        Some(rumomail_app::keymap::display_keys("cmd-ctrl-s").as_str())
    );
    assert!(!entry(&entries, "Move Up").enabled, "the Inbox is first");
    assert!(entry(&entries, "Move Down").enabled);
    assert!(entry(&entries, "Hide \"Inbox\"").enabled);
    assert_eq!(
        entry(&entries, "Open").keys.as_deref(),
        Some("g i"),
        "its go-to shortcut"
    );

    // Drafts have no "Mark All as Read"; a view has none either.
    let drafts = mailbox_row(&sidebar, system_labels::DRAFT, cx);
    let entries = sidebar.read_with(cx, |s, cx| s.menu_entries(&drafts, cx));
    assert!(!labels(&entries).contains(&"Mark All as Read".to_owned()));
    let outbox = rows(&sidebar, cx)
        .into_iter()
        .find(|r| {
            matches!(
                r,
                SidebarRow::View {
                    view: SideView::Outbox,
                    ..
                }
            )
        })
        .unwrap();
    let entries = sidebar.read_with(cx, |s, cx| s.menu_entries(&outbox, cx));
    assert_eq!(
        labels(&entries),
        [
            "Open",
            "-",
            "Move Up",
            "Move Down",
            "-",
            "Hide \"Outbox\"",
            "Customise Sidebar…",
            "Hide Sidebar"
        ]
    );

    // An account: moves, hides, and leads to its settings.
    let (account_row, account_title) = rows(&sidebar, cx)
        .into_iter()
        .find_map(|r| match &r {
            SidebarRow::Scope {
                scope: rumomail_core::query::AccountScope::One(_),
                title,
                ..
            } => Some((r.clone(), title.to_string())),
            _ => None,
        })
        .expect("an account row");
    let entries = sidebar.read_with(cx, |s, cx| s.menu_entries(&account_row, cx));
    assert_eq!(
        labels(&entries),
        [
            "Open".to_owned(),
            "-".to_owned(),
            "Move Up".to_owned(),
            "Move Down".to_owned(),
            "-".to_owned(),
            format!("Hide \"{account_title}\""),
            "Customise Sidebar…".to_owned(),
            "Hide Sidebar".to_owned(),
            "-".to_owned(),
            "Account Settings…".to_owned(),
        ]
    );
    assert!(!entry(&entries, "Move Up").enabled, "the first account");

    // The Canvas: open, hide, customise; it keeps its place.
    let canvas = SidebarRow::Canvas {
        title: "Canvas".into(),
        badge: None,
        running: false,
    };
    let entries = sidebar.read_with(cx, |s, cx| s.menu_entries(&canvas, cx));
    assert_eq!(
        labels(&entries),
        [
            "Open",
            "-",
            "Hide \"Canvas\"",
            "Customise Sidebar…",
            "Hide Sidebar"
        ]
    );
    assert_eq!(entry(&entries, "Open").keys.as_deref(), Some("g b"));

    // A right click on the Inbox row opens the menu itself.
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let ix = sidebar.read_with(cx, |s, cx| {
        s.rows(cx)
            .into_iter()
            .filter(SidebarRow::is_selectable)
            .position(|r| matches!(r, SidebarRow::Mailbox { id, .. } if id == system_labels::INBOX))
            .unwrap()
    });
    let selector: &'static str = format!("sidebar-entry-{ix}").leak();
    let bounds = cx.debug_bounds(selector).expect("the Inbox row is drawn");
    cx.simulate_mouse_down(bounds.center(), MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(bounds.center(), MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
    let menu = sidebar
        .read_with(cx, |s, _| s.context_menu().cloned())
        .expect("the menu is open");
    let shown: Vec<String> = menu.read_with(cx, |menu, _| {
        menu.labels().iter().map(ToString::to_string).collect()
    });
    assert_eq!(
        shown,
        [
            "Open",
            "Mark All as Read",
            "Move Up",
            "Move Down",
            "Hide \"Inbox\"",
            "Customise Sidebar…",
            "Hide Sidebar"
        ]
    );
    // The keyboard drives it: down to "Mark All as Read" (Open first).
    keys(cx, "down");
    assert_eq!(
        menu.read_with(cx, |m, _| m.selected_label()).as_deref(),
        Some("Open")
    );
    keys(cx, "escape");
    assert!(sidebar.read_with(cx, |s, _| s.context_menu().is_none()));

    // From the keyboard: `shift-f10` opens the cursor row's menu.
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::Sidebar, window, cx)
    });
    keys(cx, "shift-f10");
    let menu = sidebar
        .read_with(cx, |s, _| s.context_menu().cloned())
        .expect("shift-f10 opens the menu");
    let first = menu.read_with(cx, |m, _| m.labels().first().cloned());
    assert_eq!(first.as_deref(), Some("Open"));
    keys(cx, "escape");
}

/// "Customise Sidebar…" opens Settings › Sidebar (also from the palette's
/// action); "Account Settings…" opens the account's settings.
#[gpui::test]
fn customise_and_account_settings_open_settings(cx: &mut TestAppContext) {
    use rumomail_app::ui::settings::{Page, Settings};
    let (shell, sidebar, cx) = open(cx);
    let inbox = mailbox_row(&sidebar, system_labels::INBOX, cx);
    run(&sidebar, &inbox, Command::Customise, cx);
    assert_eq!(
        shell.read_with(cx, |shell, _| shell.overlay()),
        Some(OverlayKind::Settings)
    );
    let page = shell.read_with(cx, |shell, cx| {
        shell
            .overlay_as::<Settings>()
            .map(|settings| settings.read(cx).page())
    });
    assert_eq!(page, Some(Page::Sidebar));

    // An account's "Account Settings…" opens Accounts with it expanded.
    let (account_row, id) = rows(&sidebar, cx)
        .into_iter()
        .find_map(|r| match r {
            SidebarRow::Scope {
                scope: rumomail_core::query::AccountScope::One(id),
                ..
            } => Some((r.clone(), id)),
            _ => None,
        })
        .expect("an account row");
    run(&sidebar, &account_row, Command::AccountSettings(id), cx);
    let (page, expanded) = shell.read_with(cx, |shell, cx| {
        let settings = shell.overlay_as::<Settings>().expect("Settings is open");
        let settings = settings.read(cx);
        (
            settings.page(),
            settings.is_expanded(&rumomail_app::ui::settings::rows::RowId::Account(id)),
        )
    });
    assert_eq!(page, Page::Accounts);
    assert!(expanded, "the account is open");
}

/// Move Up / Move Down change the order, store it in `[sidebar] order`
/// (by key, not title) and settle the moved rows; `alt-up` / `alt-down`
/// do the same from the keyboard.
#[gpui::test]
fn moving_a_mailbox_changes_and_persists_the_order(cx: &mut TestAppContext) {
    let (shell, sidebar, cx) = open(cx);
    let inbox = mailbox_row(&sidebar, system_labels::INBOX, cx);
    run(&sidebar, &inbox, Command::MoveDown, cx);
    assert_eq!(
        &mailbox_titles(&sidebar, cx)[..3],
        ["Starred", "Inbox", "Drafts"]
    );
    assert_eq!(&config(cx).order[..3], ["starred", "inbox", "drafts"]);
    // The menu now offers Move Up.
    let entries = sidebar.read_with(cx, |s, cx| s.menu_entries(&inbox, cx));
    assert!(entry(&entries, "Move Up").enabled);
    run(&sidebar, &inbox, Command::MoveUp, cx);
    assert_eq!(mailbox_titles(&sidebar, cx), DEFAULT_TITLES);

    // From the keyboard: the cursor on Sent, `alt-up` twice.
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::Sidebar, window, cx)
    });
    let sent_ix = sidebar.read_with(cx, |s, cx| {
        s.rows(cx)
            .into_iter()
            .filter(SidebarRow::is_selectable)
            .position(|r| matches!(r, SidebarRow::Mailbox { id, .. } if id == system_labels::SENT))
            .unwrap()
    });
    let at = sidebar.read_with(cx, |s, _| s.cursor());
    for _ in at..sent_ix {
        keys(cx, "j");
    }
    for _ in sent_ix..at {
        keys(cx, "k");
    }
    assert!(matches!(
        sidebar.read_with(cx, |s, cx| s.selected_row(cx)),
        Some(SidebarRow::Mailbox { id, .. }) if id == system_labels::SENT
    ));
    keys(cx, "alt-up");
    keys(cx, "alt-up");
    assert_eq!(
        &mailbox_titles(&sidebar, cx)[..4],
        ["Inbox", "Sent", "Starred", "Drafts"]
    );
    assert!(
        matches!(
            sidebar.read_with(cx, |s, cx| s.selected_row(cx)),
            Some(SidebarRow::Mailbox { id, .. }) if id == system_labels::SENT
        ),
        "the cursor stays on the moved row"
    );
    assert_eq!(&config(cx).order[..3], ["inbox", "sent", "starred"]);
}

/// Hiding takes a mailbox out of the sidebar and into `[sidebar] hidden`;
/// "Show hidden (n)" lists it again (dimmed); Show puts it back.
#[gpui::test]
fn hiding_and_showing_a_mailbox(cx: &mut TestAppContext) {
    let (_shell, sidebar, cx) = open(cx);
    let spam = mailbox_row(&sidebar, system_labels::SPAM, cx);
    run(&sidebar, &spam, Command::Hide, cx);
    assert_eq!(config(cx).hidden, ["spam"]);
    assert!(!mailbox_titles(&sidebar, cx).contains(&"Spam".to_owned()));
    let last = rows(&sidebar, cx)
        .into_iter()
        .find(|r| matches!(r, SidebarRow::ShowHidden { .. }))
        .expect("a Show hidden row");
    assert_eq!(
        last,
        SidebarRow::ShowHidden {
            count: 1,
            expanded: false
        }
    );
    // Other rows offer it too.
    let inbox = mailbox_row(&sidebar, system_labels::INBOX, cx);
    let entries = sidebar.read_with(cx, |s, cx| s.menu_entries(&inbox, cx));
    assert!(labels(&entries).contains(&"Show Hidden (1)".to_owned()));

    // Activating the row lists hidden entries at their places.
    sidebar.update(cx, |s, cx| s.activate(&last, cx));
    cx.run_until_parked();
    assert_eq!(mailbox_titles(&sidebar, cx), DEFAULT_TITLES);
    let spam = mailbox_row(&sidebar, system_labels::SPAM, cx);
    let entries = sidebar.read_with(cx, |s, cx| s.menu_entries(&spam, cx));
    assert!(labels(&entries).contains(&"Show \"Spam\"".to_owned()));
    run(&sidebar, &spam, Command::Show, cx);
    assert!(config(cx).hidden.is_empty());
    assert!(
        !rows(&sidebar, cx)
            .iter()
            .any(|r| matches!(r, SidebarRow::ShowHidden { .. })),
        "nothing hidden: no Show hidden row"
    );

    // Accounts and the Canvas hide the same way.
    assert!(hide(layout::ALL_ACCOUNTS, cx));
    assert!(!rows(&sidebar, cx).iter().any(|r| matches!(
        r,
        SidebarRow::Scope {
            scope: rumomail_core::query::AccountScope::All,
            ..
        }
    )));
}

/// The sidebar never ends up empty: the last mailbox shown cannot be
/// hidden (refused, and its Hide entry is disabled).
#[gpui::test]
fn the_last_mailbox_cannot_be_hidden(cx: &mut TestAppContext) {
    let (_shell, sidebar, cx) = open(cx);
    for key in layout::mailbox_keys().into_iter().filter(|k| *k != "trash") {
        assert!(hide(key, cx), "{key}");
    }
    assert_eq!(mailbox_titles(&sidebar, cx), ["Trash"]);
    assert!(!hide("trash", cx), "refused");
    assert_eq!(mailbox_titles(&sidebar, cx), ["Trash"]);
    let trash = mailbox_row(&sidebar, system_labels::TRASH, cx);
    let entries = sidebar.read_with(cx, |s, cx| s.menu_entries(&trash, cx));
    assert!(!entry(&entries, "Hide \"Trash\"").enabled);
    assert!(!entry(&entries, "Move Up").enabled && !entry(&entries, "Move Down").enabled);
    assert!(labels(&entries).contains(&"Show Hidden (11)".to_owned()));
}

/// A hidden mailbox is still reachable: its go-to shortcut opens it, and
/// `j` / `k` skip it until "Show hidden" lists it.
#[gpui::test]
fn a_hidden_mailbox_is_still_reachable(cx: &mut TestAppContext) {
    let (shell, sidebar, cx) = open(cx);
    assert!(hide(layout::INBOX, cx));
    assert!(hide("starred", cx));
    keys(cx, "g t");
    let view = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, cx| {
            shell.mailbox().read(cx).query().view.clone()
        })
    };
    assert_eq!(view(cx), MailboxView::label(system_labels::SENT));
    keys(cx, "g i");
    assert_eq!(view(cx), MailboxView::inbox(), "g i opens the hidden Inbox");
    keys(cx, "g s");
    assert_eq!(view(cx), MailboxView::label(system_labels::STARRED));

    // The keyboard walks the rows that are listed; "Show hidden" adds the
    // hidden ones.
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::Sidebar, window, cx)
    });
    keys(cx, "g g");
    let mut seen = Vec::new();
    for _ in 0..40 {
        if let Some(row) = sidebar.read_with(cx, |s, cx| s.selected_row(cx)) {
            seen.push(row);
        }
        keys(cx, "j");
    }
    assert!(
        !seen
            .iter()
            .any(|r| matches!(r, SidebarRow::Mailbox { id, .. } if *id == system_labels::INBOX))
    );
    let show = seen
        .iter()
        .find(|r| matches!(r, SidebarRow::ShowHidden { .. }))
        .cloned()
        .expect("j reaches Show hidden");
    sidebar.update(cx, |s, cx| s.activate(&show, cx));
    cx.run_until_parked();
    assert!(sidebar.read_with(cx, |s, _| s.shows_hidden()));
    keys(cx, "g g");
    let mut seen = Vec::new();
    for _ in 0..20 {
        if let Some(row) = sidebar.read_with(cx, |s, cx| s.selected_row(cx)) {
            seen.push(row);
        }
        keys(cx, "j");
    }
    assert!(
        seen.iter()
            .any(|r| matches!(r, SidebarRow::Mailbox { id, .. } if *id == system_labels::INBOX))
    );
}

/// Dragging Trash onto the top half of Starred drops it there; the line
/// shows where it would land while dragging, and the rows settle after.
#[gpui::test]
fn dragging_a_mailbox_reorders_it(cx: &mut TestAppContext) {
    let (_shell, sidebar, cx) = open(cx);
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let bounds_of = |id: &str, cx: &mut VisualTestContext| {
        let ix = sidebar.read_with(cx, |s, cx| {
            s.rows(cx)
                .into_iter()
                .filter(SidebarRow::is_selectable)
                .position(|r| matches!(r, SidebarRow::Mailbox { id: m, .. } if m == id))
                .unwrap()
        });
        let selector: &'static str = format!("sidebar-entry-{ix}").leak();
        cx.debug_bounds(selector).expect("the row is drawn")
    };
    let trash = bounds_of(system_labels::TRASH, cx);
    let starred = bounds_of(system_labels::STARRED, cx);
    let none = Modifiers::default();
    cx.simulate_mouse_down(trash.center(), MouseButton::Left, none);
    cx.simulate_mouse_move(
        trash.center() + point(px(0.), px(-6.)),
        MouseButton::Left,
        none,
    );
    let target = point(starred.center().x, starred.top() + px(3.));
    cx.simulate_mouse_move(target, MouseButton::Left, none);
    cx.run_until_parked();
    let drag = sidebar.read_with(cx, |s, _| s.drag_state().cloned());
    assert_eq!(
        drag.map(|d| (d.key, d.target)),
        Some(("trash".to_owned(), Some(("starred".to_owned(), false)))),
        "dropping now puts Trash before Starred"
    );
    cx.simulate_mouse_up(target, MouseButton::Left, none);
    cx.run_until_parked();
    assert_eq!(
        &mailbox_titles(&sidebar, cx)[..4],
        ["Inbox", "Trash", "Starred", "Drafts"]
    );
    assert_eq!(&config(cx).order[..3], ["inbox", "trash", "starred"]);
    assert!(sidebar.read_with(cx, |s, _| s.drag_state().is_none()));
    assert!(
        sidebar.read_with(cx, |s, _| s.is_settling()),
        "the moved rows spring into place"
    );

    // The same drop as a pure move, and one across sections is refused.
    sidebar.update(cx, |s, cx| {
        assert!(s.drop_entry("contacts", "inbox", false, cx));
        assert!(!s.drop_entry("inbox", layout::CANVAS, false, cx));
    });
    cx.run_until_parked();
    assert_eq!(mailbox_titles(&sidebar, cx)[0], "Contacts");
}

/// Settings › Sidebar lists every entry with a check box and up / down
/// buttons; changing them changes the sidebar; "Reset to default" undoes it.
#[gpui::test]
fn settings_lists_moves_hides_and_resets_entries(cx: &mut TestAppContext) {
    use rumomail_app::ui::settings::rows::{Control, RowId, Value};
    use rumomail_app::ui::settings::{Page, Settings};
    let (shell, sidebar, cx) = open(cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.open_settings_page(Page::Sidebar, window, cx)
    });
    cx.run_until_parked();
    let settings = shell
        .read_with(cx, |shell, _| shell.overlay_as::<Settings>())
        .expect("Settings is open");
    let rows = |cx: &mut VisualTestContext| settings.read_with(cx, |s, cx| s.rows(cx));
    let items: Vec<(String, Control)> = rows(cx)
        .into_iter()
        .filter(|r| matches!(r.id, RowId::SidebarItem(_)))
        .map(|r| (r.label, r.control))
        .collect();
    let titles: Vec<&str> = items.iter().map(|(t, _)| t.as_str()).collect();
    assert!(titles.contains(&"All accounts"));
    assert!(titles.ends_with(&DEFAULT_TITLES));
    assert_eq!(
        items
            .iter()
            .find(|(t, _)| t == "Inbox")
            .map(|(_, c)| c.clone()),
        Some(Control::Order {
            visible: true,
            up: false,
            down: true
        })
    );

    let item = RowId::SidebarItem("inbox".into());
    settings.update_in(cx, |s, window, cx| {
        s.apply(item.clone(), Value::Step(1), window, cx);
        s.apply(item.clone(), Value::Bool(false), window, cx);
    });
    cx.run_until_parked();
    assert_eq!(&config(cx).order[..2], ["starred", "inbox"]);
    assert_eq!(config(cx).hidden, ["inbox"]);
    assert_eq!(mailbox_titles(&sidebar, cx)[0], "Starred");

    // `alt-up` on the selected entry moves it.
    settings.update(cx, |s, cx| s.select(RowId::SidebarItem("sent".into()), cx));
    keys(cx, "alt-up");
    assert_eq!(
        &config(cx).order[..4],
        ["starred", "inbox", "sent", "drafts"]
    );

    settings.update_in(cx, |s, window, cx| {
        s.apply(RowId::SidebarReset, Value::Press, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(config(cx), SidebarConfig::default());
    assert_eq!(mailbox_titles(&sidebar, cx), DEFAULT_TITLES);
}

/// Accounts move by their stored position, so `cmd-1`…`cmd-9` follow the
/// sidebar; dropping one account on another works the same way.
#[gpui::test]
fn moving_an_account_changes_its_position(cx: &mut TestAppContext) {
    let (shell, sidebar, cx) = open(cx);
    let accounts = |cx: &mut VisualTestContext| -> Vec<String> {
        shell.read_with(cx, |shell, cx| {
            shell
                .mailbox()
                .read(cx)
                .accounts()
                .iter()
                .map(|a| a.label().to_owned())
                .collect()
        })
    };
    let before = accounts(cx);
    assert!(before.len() > 2, "{before:?}");
    let second = rows(&sidebar, cx)
        .into_iter()
        .find(|r| matches!(r, SidebarRow::Scope { title, .. } if *title == before[1]))
        .unwrap();
    run(&sidebar, &second, Command::MoveUp, cx);
    let after = accounts(cx);
    assert_eq!(after[0], before[1]);
    assert_eq!(after[1], before[0]);
    assert!(config(cx).order.is_empty(), "accounts are not in [sidebar]");

    let keys: Vec<String> = shell.read_with(cx, |shell, cx| {
        shell
            .mailbox()
            .read(cx)
            .accounts()
            .iter()
            .map(|a| layout::account_key(&a.email))
            .collect()
    });
    sidebar.update(cx, |s, cx| {
        assert!(s.drop_entry(&keys[0], &keys[2], true, cx))
    });
    cx.run_until_parked();
    let dropped = accounts(cx);
    assert_eq!(dropped[2], after[0]);
}

/// The whole sidebar column hides from the button pinned beside the
/// traffic lights and from its menu; the same button, in the same spot
/// (and `cmd-ctrl-s`), brings it back.
#[gpui::test]
fn the_sidebar_hides_from_its_title_strip_and_its_menu(cx: &mut TestAppContext) {
    let (shell, sidebar, cx) = open(cx);
    let hidden = |cx: &mut VisualTestContext| cx.read(rumomail_app::ui::sidebar::sidebar_hidden);
    let shown = |shell: &Entity<Shell>, cx: &mut VisualTestContext| {
        shell.update_in(cx, |shell, window, cx| shell.panes_shown(window, cx))
    };
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert!(!hidden(cx));
    assert!(shown(&shell, cx).contains(&Pane::Sidebar));

    // The button beside the traffic lights.
    let at = cx
        .debug_bounds("sidebar-toggle-icon")
        .expect("the sidebar button is drawn")
        .center();
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
    assert!(hidden(cx));
    assert!(!shown(&shell, cx).contains(&Pane::Sidebar));

    // Back with the same button, where it was, once the sidebar has slid
    // out of the way.
    settle_slide(cx);
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert_eq!(
        cx.debug_bounds("sidebar-toggle-icon")
            .expect("the sidebar button is drawn")
            .center(),
        at
    );
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
    assert!(!hidden(cx));

    // And from any row's menu.
    let inbox = mailbox_row(&sidebar, system_labels::INBOX, cx);
    run(&sidebar, &inbox, Command::HideSidebar, cx);
    assert!(hidden(cx));
    keys(cx, "cmd-ctrl-s");
    assert!(!hidden(cx));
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
