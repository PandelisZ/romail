//! Channels: setting them up, making one, moving mail (the window, on the
//! in-memory demo provider), and the background sorter on the real service
//! stack with a scripted model.

mod stack;
mod support;

use gpui::{Entity, TestAppContext, VisualTestContext};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::integration::channels::{ChannelSorter, DemoSorter};
use rumomail_app::state::{AppState, Services};
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};
use rumomail_app::ui::sidebar::customize::Command;
use rumomail_app::ui::sidebar::{ChannelNote, SidebarRow};
use rumomail_core::ai::{AiEngine, AiRequest, AiStatus, AiStream, AiTask};
use rumomail_core::channels::{ChannelSpec, FiledBy};
use rumomail_core::query::{AccountScope, MailboxView};
use rumomail_core::service::MailService;
use rumomail_core::{Address, Error, Result, ThreadKey};
use rumomail_gmail::mock::IncomingMail;
use rumomail_platform::otp::Extractor;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use support::{cursor_thread, keys, open_services, overlay, title, toasts, type_text};

fn open(
    enabled: bool,
    cx: &mut TestAppContext,
) -> (Entity<Shell>, DemoProvider, &mut VisualTestContext) {
    let provider = DemoProvider::with_size(40);
    let mut services = Services::from_demo(&provider, DemoAi::instant());
    services.config.channels.enabled = enabled;
    services.config.channels.read_text = enabled;
    if enabled {
        provider.service().ensure_starter_channels().unwrap();
    }
    let (shell, cx) = open_services(services, cx);
    (shell, provider, cx)
}

/// The Channels section: names with unread counts, and the other rows.
fn section(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Vec<(String, u32)> {
    let rows = shell.read_with(cx, |shell, cx| shell.sidebar().read(cx).rows(cx));
    rows.into_iter()
        .filter_map(|row| match row {
            SidebarRow::Channel { title, unread, .. } => Some((format!("#{title}"), unread)),
            SidebarRow::ChannelNote(note) => Some((format!("{note:?}"), 0)),
            _ => None,
        })
        .collect()
}

fn names(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Vec<String> {
    section(shell, cx)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

fn activate(
    shell: &Entity<Shell>,
    pick: impl Fn(&SidebarRow) -> bool,
    cx: &mut VisualTestContext,
) -> SidebarRow {
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let row = sidebar.read_with(cx, |sidebar, cx| sidebar.rows(cx).into_iter().find(&pick));
    let row = row.expect("the row is in the sidebar");
    sidebar.update(cx, |sidebar, cx| sidebar.activate(&row, cx));
    cx.run_until_parked();
    row
}

fn focus_list(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::ThreadList, window, cx)
    });
    cx.run_until_parked();
}

fn listed(provider: &DemoProvider, name: &str) -> Vec<ThreadKey> {
    let store = provider.store();
    let channels = store.list_channels(AccountScope::All).unwrap();
    let id = channels.iter().find(|c| c.name == name).unwrap().id;
    let query = rumomail_core::query::ThreadQuery::new(AccountScope::All, MailboxView::Channel(id));
    let page = store
        .list_threads(&query, &rumomail_core::query::PageRequest::top(50))
        .unwrap();
    page.threads.into_iter().map(|t| t.key).collect()
}

#[gpui::test]
fn channels_are_off_until_the_user_sets_them_up(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open(false, cx);
    assert_eq!(names(&shell, cx), ["SetUp"]);

    // `shift-c` asks for the set-up first; `escape` changes nothing.
    focus_list(&shell, cx);
    keys(cx, "shift-c");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Channel));
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(names(&shell, cx), ["SetUp"]);

    activate(
        &shell,
        |r| matches!(r, SidebarRow::ChannelNote(ChannelNote::SetUp)),
        cx,
    );
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Channel));
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    // New mail only, unless the user says otherwise.
    let config = cx.read(|cx| AppState::get(cx).config.channels.clone());
    assert!(config.enabled && config.read_text && config.since.is_some());
    assert_eq!(
        names(&shell, cx),
        [
            "#general",
            "#newsletters",
            "#receipts",
            "#notifications",
            "New"
        ]
    );
}

/// Who agreed to first lines only is asked before the text is sent; sorting
/// existing mail again leaves what they moved themselves.
#[gpui::test]
fn existing_mail_can_be_sorted_again(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open(true, cx);
    cx.update(|_, cx| {
        rumomail_app::ui::settings::prefs::update_config(cx, |c| c.channels.read_text = false);
    });
    cx.run_until_parked();
    let store = provider.store();
    let query =
        rumomail_core::query::ThreadQuery::new(AccountScope::All, MailboxView::label("INBOX"));
    let page = store
        .list_threads(&query, &rumomail_core::query::PageRequest::top(2))
        .unwrap();
    let id = store.list_channels(AccountScope::All).unwrap()[1].id;
    let file = |ix: usize, by| {
        let key = page.threads[ix].key.clone();
        store.file_threads(&[(key.clone(), id)], by).unwrap();
        key
    };
    let mine = file(0, FiledBy::User);
    file(1, FiledBy::Sorter);

    activate(
        &shell,
        |r| matches!(r, SidebarRow::ChannelNote(ChannelNote::ReadText)),
        cx,
    );
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Channel));
    keys(cx, "down enter");
    assert_eq!(overlay(&shell, cx), None);
    let config = cx.read(|cx| AppState::get(cx).config.channels.clone());
    assert!(config.read_text && config.since.is_none());
    assert_eq!(listed(&provider, "newsletters"), [mine]);
    assert!(!names(&shell, cx).contains(&"ReadText".to_owned()));
}

#[gpui::test]
fn a_second_click_on_a_channel_goes_to_all_mail(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open(true, cx);
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let ix = sidebar.read_with(cx, |sidebar, cx| {
        let rows = sidebar.rows(cx);
        let mut rows = rows.iter().filter(|r| r.is_selectable());
        rows.position(|r| matches!(r, SidebarRow::Channel { title, .. } if title == "general"))
            .unwrap()
    });
    let selector: &'static str = format!("sidebar-entry-{ix}").leak();
    let click = |cx: &mut VisualTestContext| {
        let at = cx.debug_bounds(selector).expect("on screen").center();
        cx.simulate_click(at, gpui::Modifiers::default());
        cx.run_until_parked();
    };
    click(cx);
    assert_eq!(title(&shell, cx), "#general");
    // The mail it shows has the keyboard.
    let pane = cx.update(|window, cx| shell.read(cx).focused_pane(window, cx));
    assert_eq!(pane, Some(Pane::ThreadList));
    // The keyboard only ever opens it.
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| shell.focus_pane(Pane::Sidebar, window, cx))
    });
    keys(cx, "enter");
    assert_eq!(title(&shell, cx), "#general");
    click(cx);
    assert_eq!(title(&shell, cx), "All Mail");
    click(cx);
    assert_eq!(title(&shell, cx), "#general");
}

#[gpui::test]
fn sections_fold_and_the_channels_header_has_its_settings(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open(true, cx);
    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let header = |name: &'static str, cx: &mut VisualTestContext| {
        activate(
            &shell,
            move |r| matches!(r, SidebarRow::Header { title, .. } if title == name),
            cx,
        )
    };
    let channels = names(&shell, cx);
    let row = header("Channels", cx);
    assert!(names(&shell, cx).is_empty());
    assert!(cx.read(|cx| AppState::get(cx).config.sidebar.is_folded("Channels")));
    let commands: Vec<Command> = sidebar.read_with(cx, |sidebar, cx| {
        let entries = sidebar.menu_entries(&row, cx);
        entries.into_iter().flatten().map(|e| e.command).collect()
    });
    assert_eq!(
        commands,
        [
            Command::NewChannel,
            Command::SortMail,
            Command::TurnOffChannels
        ]
    );
    header("Channels", cx);
    assert_eq!(names(&shell, cx), channels);

    // The mailbox on screen stays listed; `left` and `right` fold too.
    let mailboxes = |cx: &mut VisualTestContext| {
        let rows = sidebar.read_with(cx, |sidebar, cx| sidebar.rows(cx));
        let of =
            |r: &&SidebarRow| matches!(r, SidebarRow::Mailbox { .. } | SidebarRow::View { .. });
        rows.iter().filter(of).count()
    };
    let all = mailboxes(cx);
    header("Mailboxes", cx);
    assert_eq!(mailboxes(cx), 1);
    header("Mailboxes", cx);
    assert_eq!(mailboxes(cx), all);
    shell.update_in(cx, |shell, window, cx| {
        shell.focus_pane(Pane::Sidebar, window, cx)
    });
    cx.run_until_parked();
    let inbox = sidebar.read_with(cx, |sidebar, cx| {
        let rows = sidebar.rows(cx);
        let mut rows = rows.iter().filter(|r| r.is_selectable());
        rows.position(|r| matches!(r, SidebarRow::Mailbox { .. }))
            .unwrap()
    });
    keys(cx, "home");
    for _ in 0..inbox {
        keys(cx, "down");
    }
    keys(cx, "left");
    assert_eq!(mailboxes(cx), 1);
    keys(cx, "right");
    assert_eq!(mailboxes(cx), all);
}

#[gpui::test]
fn moving_mail_makes_channels_and_can_be_undone(cx: &mut TestAppContext) {
    let (shell, provider, cx) = open(true, cx);
    focus_list(&shell, cx);
    let first = cursor_thread(&shell, cx).key;

    // Type a name nothing has: the picker offers to create it.
    keys(cx, "shift-c");
    type_text(cx, "Trips");
    keys(cx, "enter");
    assert_eq!(listed(&provider, "trips"), std::slice::from_ref(&first));
    assert!(names(&shell, cx).contains(&"#trips".to_owned()));
    let said = toasts(&shell, cx);
    assert!(said.iter().any(|t| t.starts_with("In #trips.")), "{said:?}");

    // To an existing one, and back with `z`.
    focus_list(&shell, cx);
    keys(cx, "shift-c");
    type_text(cx, "news");
    keys(cx, "enter");
    assert_eq!(
        listed(&provider, "newsletters"),
        std::slice::from_ref(&first)
    );
    assert!(listed(&provider, "trips").is_empty());
    keys(cx, "z");
    assert_eq!(listed(&provider, "trips"), std::slice::from_ref(&first));

    // The channel lists it, and archiving takes it out.
    activate(
        &shell,
        |r| matches!(r, SidebarRow::Channel { title, .. } if title == "trips"),
        cx,
    );
    assert_eq!(title(&shell, cx), "#trips");
    focus_list(&shell, cx);
    assert_eq!(cursor_thread(&shell, cx).key, first);
    keys(cx, "e");
    assert!(listed(&provider, "trips").is_empty());
}

#[gpui::test]
fn the_dialog_makes_and_deletes_a_channel(cx: &mut TestAppContext) {
    let (shell, _provider, cx) = open(true, cx);
    let new = |r: &SidebarRow| matches!(r, SidebarRow::ChannelNote(ChannelNote::New));
    activate(&shell, new, cx);
    type_text(cx, "receipts");
    keys(cx, "enter");
    // Taken: the dialog stays open.
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Channel));
    keys(cx, "cmd-a");
    type_text(cx, "Side Project");
    keys(cx, "enter");
    assert_eq!(overlay(&shell, cx), None);
    assert_eq!(title(&shell, cx), "#side-project");

    let sidebar = shell.read_with(cx, |shell, _| shell.sidebar().clone());
    let run = |name: &'static str, pick: fn(&Command) -> bool, cx: &mut VisualTestContext| {
        sidebar.update_in(cx, |sidebar, window, cx| {
            let rows = sidebar.rows(cx);
            let row = rows
                .iter()
                .find(|r| matches!(r, SidebarRow::Channel { title, .. } if title == name))
                .unwrap();
            let entries = sidebar.menu_entries(row, cx);
            let entry = entries.iter().flatten().find(|e| pick(&e.command)).unwrap();
            let (enabled, command) = (entry.enabled, entry.command.clone());
            if enabled {
                sidebar.run_command(row, command, window, cx);
            }
            enabled
        })
    };
    let delete = |c: &Command| matches!(c, Command::DeleteChannel(_));
    assert!(!run("general", delete, cx), "#general stays");
    assert!(run("side-project", delete, cx));
    cx.run_until_parked();
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Channel));
    keys(cx, "enter");
    assert!(!names(&shell, cx).contains(&"#side-project".to_owned()));
    // The view that was open is gone with it.
    assert_eq!(title(&shell, cx), "Inbox");

    assert!(run("general", |c| *c == Command::TurnOffChannels, cx));
    cx.run_until_parked();
    assert_eq!(names(&shell, cx), ["SetUp"]);
}

/// The demo's sorter, which fails while `down`, and keeps what it was sent.
#[derive(Default)]
struct Model {
    down: AtomicBool,
    seen: parking_lot::Mutex<Vec<AiRequest>>,
}

impl AiEngine for Model {
    fn status(&self) -> AiStatus {
        DemoSorter.status()
    }
    fn start(&self, request: AiRequest) -> Result<AiStream> {
        if self.down.load(Ordering::SeqCst) {
            return Err(Error::Ai("Roder is not signed in.".into()));
        }
        self.seen.lock().push(request.clone());
        DemoSorter.start(request)
    }
}

/// New mail is sorted as it arrives, by what the user taught; a failure is
/// shown and `retry` picks up where it stopped; a code never leaves.
#[test]
fn new_mail_is_sorted_as_it_arrives() {
    support::hang_guard::arm();
    let mock = stack::Stack::mock(0);
    let dir = tempfile::tempdir().unwrap();
    let app = stack::Stack::open(&mock, dir.path(), |_| {});
    let account = app.sign_in(stack::HOME).id;
    app.sync(account);
    let model = Arc::new(Model::default());
    let config = app.backend.config.clone();
    config.write().channels.enabled = true;
    config.write().channels.read_text = true;
    // Claude, chosen in Settings: its quick model sorts.
    config.write().ai.model = Some("roder/claude-code/claude-sonnet-5-6".into());
    let sorter = Arc::new(ChannelSorter::new(
        app.backend.store.clone(),
        Arc::new(app.backend.service.clone()),
        Arc::new(Extractor::new()),
        model.clone(),
        config,
    ));
    sorter.spawn().unwrap();
    let deliver = |from: &str, subject: &str, body: &str| {
        let (_, thread) = app.mock.deliver(
            stack::HOME,
            IncomingMail::new(Address::new("", from), subject, body),
        );
        app.sync(account);
        app.key(account, &thread)
    };
    let channel_of = |key: &ThreadKey| {
        let id = app.store().channels_of(std::slice::from_ref(key)).unwrap();
        let id = id.first()?.1;
        let all = app.store().list_channels(AccountScope::All).unwrap();
        all.into_iter().find(|c| c.id == id).map(|c| c.name)
    };
    let sorted_into = |key: &ThreadKey, name: &str| {
        stack::wait_until(stack::WAIT, || channel_of(key).as_deref() == Some(name))
    };

    let order = deliver(
        "shop@store.example",
        "Your order has shipped",
        "On its way.",
    );
    assert!(sorted_into(&order, "receipts"));

    // The user makes a channel and puts one conversation in it.
    let service = &app.backend.service;
    let trips = service
        .create_channel(&ChannelSpec {
            name: "trips".into(),
            ..ChannelSpec::default()
        })
        .unwrap();
    let hotel = deliver(
        "hello@hotel.example",
        "See you Friday",
        "Check-in from three.",
    );
    assert!(sorted_into(&hotel, "general"));
    service
        .file_threads(&[(hotel.clone(), trips.id)], FiledBy::User)
        .unwrap();
    let next = deliver(
        "hello@hotel.example",
        "Before you arrive",
        "Parking is behind the house.",
    );
    assert!(sorted_into(&next, "trips"), "similar mail follows");
    assert_eq!(channel_of(&hotel).as_deref(), Some("trips"));

    // A sign-in code is filed without the model being asked.
    let code = deliver(
        "noreply@github.com",
        "[GitHub] Your verification code",
        "Your GitHub verification code is 481 920.",
    );
    assert!(sorted_into(&code, "general"));
    for request in model.seen.lock().iter() {
        let mail = match &request.task {
            AiTask::FileInChannels { mail, .. } => mail,
            // After the user moved mail.
            AiTask::LearnChannels { .. } => continue,
            other => panic!("{other:?}"),
        };
        assert!(
            mail.iter()
                .all(|m| !m.subject.contains("verification code"))
        );
        assert_eq!(request.reasoning.as_deref(), Some("none"));
        assert_eq!(
            request.model.as_deref(),
            Some("roder/claude-code/claude-haiku-5-5")
        );
    }

    model.down.store(true, Ordering::SeqCst);
    let late = deliver("ada@work.example", "Lunch?", "Tomorrow at one?");
    assert!(stack::wait_until(stack::WAIT, || sorter
        .problem()
        .is_some()));
    assert_eq!(sorter.problem().as_deref(), Some("Roder is not signed in."));
    assert_eq!(channel_of(&late), None);
    model.down.store(false, Ordering::SeqCst);
    sorter.retry();
    assert!(sorted_into(&late, "general"));
    assert!(stack::wait_until(stack::WAIT, || sorter
        .problem()
        .is_none()));
    sorter.stop();
}
