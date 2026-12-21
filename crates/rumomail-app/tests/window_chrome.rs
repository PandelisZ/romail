//! The window's title bar, spread over the panes (`ui::chrome`): there is
//! no unified title bar; each pane's top row is the title bar where it
//! lies, and every button the old bar held is still a click away.

mod hang_guard;
use gpui::{Bounds, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext, px, size};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::state::{AppState, Services};
use rumomail_app::theme::Theme;
use rumomail_app::ui::chrome::TRAFFIC_LIGHTS_WIDTH;
use rumomail_app::ui::shell::{OverlayKind, Pane, Shell};

fn open_with(
    provider: DemoProvider,
    cx: &mut TestAppContext,
) -> (Entity<Shell>, &mut VisualTestContext) {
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
    cx.simulate_resize(size(px(1280.), px(800.)));
    cx.run_until_parked();
    (shell, cx)
}

fn open(cx: &mut TestAppContext) -> (Entity<Shell>, &mut VisualTestContext) {
    open_with(DemoProvider::with_size(60), cx)
}

fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Option<Bounds<Pixels>> {
    draw(cx);
    cx.debug_bounds(selector)
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let at = bounds(cx, selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"))
        .center();
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
}

fn overlay(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<OverlayKind> {
    shell.read_with(cx, |shell, _| shell.overlay())
}

fn focused_pane(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<Pane> {
    let shell = shell.clone();
    cx.update(|window, cx| shell.read(cx).focused_pane(window, cx))
}

fn shown(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Vec<Pane> {
    shell.update_in(cx, |shell, window, cx| shell.panes_shown(window, cx))
}

fn titlebar_height(cx: &mut VisualTestContext) -> Pixels {
    cx.update(|_, cx| Theme::get(cx).titlebar_height)
}

fn sidebar_hidden(cx: &mut VisualTestContext) -> bool {
    cx.read(rumomail_app::ui::sidebar::sidebar_hidden)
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

/// The top of the window is the panes' own top rows, one per pane, side by
/// side at the title bar's height: no row sits above them.
#[gpui::test]
fn each_pane_tops_the_window_with_its_own_title_row(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    assert_eq!(
        shown(&shell, cx),
        [Pane::Sidebar, Pane::ThreadList, Pane::Reader]
    );
    let height = titlebar_height(cx);
    let mut rows = Vec::new();
    for selector in ["sidebar-titlebar", "list-header", "reader-header"] {
        let row = bounds(cx, selector).unwrap_or_else(|| panic!("{selector} is drawn"));
        assert_eq!(row.top(), px(0.), "{selector} starts the window");
        assert_eq!(row.size.height, height, "{selector} is a title bar");
        rows.push(row);
    }
    // Side by side, left to right, without a gap for anything else.
    assert!(rows[0].right() <= rows[1].left() && rows[1].right() <= rows[2].left());
    // The old bar's controls are gone, not hidden.
    for old in [
        "titlebar-compose-icon",
        "titlebar-sync-icon",
        "titlebar-palette-icon",
        "titlebar-ai-icon",
        "titlebar-settings-icon",
        "titlebar-sidebar-icon",
    ] {
        assert!(bounds(cx, old).is_none(), "{old} is still drawn");
    }
    // The search field is in the list column, under its title row.
    let search = bounds(cx, "list-search").expect("the search field");
    assert!(search.top() >= rows[1].bottom());
    assert!(search.left() >= rows[1].left() && search.right() <= rows[1].right());
    // The sidebar's strip: the pinned sidebar button beside the traffic
    // lights, Compose at its end.
    let compose = bounds(cx, "sidebar-compose-icon").expect("Compose at the strip's end");
    let toggle = bounds(cx, "sidebar-toggle-icon").expect("the sidebar button");
    assert!(toggle.right() < compose.left());
    assert!(compose.right() <= rows[0].right() && toggle.left() > rows[0].left() + px(60.));
    assert!(toggle.top() > rows[0].top() && toggle.bottom() < rows[0].bottom());
    // The assistant's button in the reader's row, at its end.
    let assistant = bounds(cx, "reader-assistant-icon").expect("the assistant button");
    assert!(assistant.top() < rows[2].bottom() && assistant.right() <= rows[2].right());
    assert!(
        bounds(cx, "reader-summarize-icon").is_some(),
        "Summarize stays, apart from the panel button"
    );
}

/// Every action of the old title bar works by click from its new place.
#[gpui::test]
fn every_title_bar_action_is_a_click_away(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);

    // Compose, beside the traffic lights.
    click(cx, "sidebar-compose-icon");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);

    // Settings, at the foot of the sidebar.
    click(cx, "sidebar-settings-icon");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Settings));
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);

    // The status line syncs.
    let toasts = |shell: &Entity<Shell>, cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, cx| shell.toasts().read(cx).messages())
    };
    assert!(toasts(&shell, cx).is_empty());
    click(cx, "sidebar-status-text");
    assert!(
        toasts(&shell, cx)
            .iter()
            .any(|t| t.contains("Checking for new mail")),
        "{:?}",
        toasts(&shell, cx)
    );
    let details = shell.read_with(cx, |shell, cx| shell.sidebar().read(cx).is_status_open());
    assert!(!details, "a click syncs; the details are a right-click");
    draw(cx);
    let status = cx.debug_bounds("sidebar-status-text").unwrap().center();
    cx.simulate_event(gpui::MouseDownEvent {
        position: status,
        button: gpui::MouseButton::Right,
        modifiers: Modifiers::none(),
        click_count: 1,
        first_mouse: false,
    });
    cx.run_until_parked();
    assert!(shell.read_with(cx, |shell, cx| shell.sidebar().read(cx).is_status_open()));
    shell.update(cx, |shell, cx| {
        shell
            .sidebar()
            .update(cx, |sidebar, cx| sidebar.set_status_open(false, cx))
    });

    // The search field opens search; `/` does too.
    click(cx, "list-search");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Search));
    keys(cx, "escape");
    assert_eq!(overlay(&shell, cx), None);
    keys(cx, "/");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Search));
    keys(cx, "escape");

    // The assistant shows and hides.
    let ai = |shell: &Entity<Shell>, cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| shell.is_ai_panel_open())
    };
    click(cx, "reader-assistant-icon");
    assert!(ai(&shell, cx));
    click(cx, "reader-assistant-icon");
    assert!(!ai(&shell, cx));

    // The command palette has no button: cmd-k.
    keys(cx, "cmd-k");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::CommandPalette));
    keys(cx, "escape");

    // Hide the sidebar, then show it again with the same button.
    click(cx, "sidebar-toggle-icon");
    assert!(sidebar_hidden(cx));
    settle_slide(cx);
    assert!(bounds(cx, "sidebar-compose-icon").is_none());
    click(cx, "chrome-compose-icon");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Composer));
    keys(cx, "escape");
    // Without the sidebar, Settings and the status are in the status bar.
    click(cx, "statusbar-settings-icon");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Settings));
    keys(cx, "escape");
    click(cx, "sidebar-toggle-icon");
    assert!(!sidebar_hidden(cx));
    settle_slide(cx);
    assert!(bounds(cx, "chrome-compose-icon").is_none());
}

/// With the sidebar hidden, the list's title row starts the window: it
/// leaves the traffic lights and the pinned sidebar button their room and
/// shows Compose after them.
#[gpui::test]
fn without_the_sidebar_the_list_leaves_room_for_the_traffic_lights(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    let title = |cx: &mut VisualTestContext| bounds(cx, "list-header").unwrap();
    // With the sidebar, the list's title starts at its left.
    let list = title(cx);
    assert!(list.left() > px(100.));
    assert!(bounds(cx, "chrome-compose-icon").is_none());

    keys(cx, "cmd-ctrl-s");
    assert!(!shown(&shell, cx).contains(&Pane::Sidebar));
    settle_slide(cx);
    let list = title(cx);
    assert_eq!(list.left(), px(0.));
    let show = bounds(cx, "sidebar-toggle-icon").expect("the show button");
    let compose = bounds(cx, "chrome-compose-icon").expect("Compose");
    let lights = if cfg!(windows) {
        0.
    } else {
        TRAFFIC_LIGHTS_WIDTH - 12.
    };
    assert!(
        show.left() >= px(lights),
        "{show:?} is clear of the traffic lights"
    );
    assert!(show.right() <= compose.left());
    assert!(show.top() >= list.top() && show.bottom() <= list.bottom());
    // The title ("Inbox") starts after both, clear of them.
    let name = bounds(cx, "list-title").expect("the list's title");
    assert!(
        name.left() > compose.right(),
        "{name:?} is clear of {compose:?}"
    );

    // A narrow window shows one pane; it carries the controls too.
    cx.simulate_resize(size(px(560.), px(700.)));
    cx.run_until_parked();
    keys(cx, "enter");
    assert_eq!(shown(&shell, cx), [Pane::Reader]);
    let reader = bounds(cx, "reader-header").unwrap();
    assert_eq!(reader.left(), px(0.));
    let show = bounds(cx, "sidebar-toggle-icon").expect("the show button over the reader");
    assert!(show.left() >= px(lights) && show.bottom() <= reader.bottom());
    let compose = bounds(cx, "chrome-compose-icon").expect("the reader's Compose");
    assert!(show.right() <= compose.left());
    assert!(bounds(cx, "reader-assistant-icon").is_some());
}

/// The Canvas's header is its top row, the assistant's button included.
#[gpui::test]
fn the_canvas_header_tops_the_window(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    cx.update(|_, cx| {
        rumomail_app::ui::canvas::demo::install_demo_blocking(cx);
    });
    shell.update(cx, |shell, cx| shell.canvas_installed(cx));
    cx.run_until_parked();
    keys(cx, "g b");
    assert!(shown(&shell, cx).contains(&Pane::Canvas));
    let header = bounds(cx, "canvas-header").expect("the canvas header");
    assert_eq!(header.top(), px(0.));
    assert!(bounds(cx, "list-header").is_none());
    let assistant = bounds(cx, "canvas-assistant-icon").expect("the assistant button");
    assert!(assistant.bottom() <= header.bottom());
    click(cx, "canvas-assistant-icon");
    assert!(shell.read_with(cx, |shell, _| shell.is_ai_panel_open()));

    // With the sidebar hidden the canvas leads the window.
    click(cx, "canvas-assistant-icon");
    assert!(!shell.read_with(cx, |shell, _| shell.is_ai_panel_open()));
    keys(cx, "cmd-ctrl-s");
    assert!(!shown(&shell, cx).contains(&Pane::Sidebar));
    settle_slide(cx);
    let header = bounds(cx, "canvas-header").expect("the canvas header");
    let show = bounds(cx, "sidebar-toggle-icon").expect("the show button");
    assert!(show.bottom() <= header.bottom() && show.left() > px(60.));
    // The day's title and Compose keep clear of it.
    let compose = bounds(cx, "chrome-compose-icon").expect("the canvas's Compose");
    let title = bounds(cx, "canvas-title").expect("the canvas's title");
    assert!(show.right() <= compose.left() && compose.right() <= title.left());
    // On one line with it: the title bar's, not the taller header's centre.
    assert_eq!(compose.center().y, show.center().y);
}

/// Pressing the empty title bar (to drag the window) leaves the keyboard
/// where it was; pressing the reader's own buttons goes to the reader.
#[gpui::test]
fn pressing_the_title_bar_does_not_move_the_keyboard(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    let reader = bounds(cx, "reader-header").unwrap();
    let print = bounds(cx, "reader-print-icon").unwrap();
    // Empty space right of the toolbar, twice (a double-click zooms).
    let at = gpui::point(print.right() + px(60.), reader.center().y);
    cx.simulate_click(at, Modifiers::none());
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
    // The assistant's button is chrome too.
    click(cx, "reader-assistant-icon");
    click(cx, "reader-assistant-icon");
    assert_eq!(focused_pane(&shell, cx), Some(Pane::ThreadList));
}

/// Before the first account: the welcome screen under an empty title row,
/// with Settings at hand in the status bar.
#[gpui::test]
fn onboarding_keeps_settings_reachable(cx: &mut TestAppContext) {
    let (shell, cx) = open_with(DemoProvider::empty(), cx);
    let row = bounds(cx, "onboarding-titlebar").expect("an empty title row");
    assert_eq!(row.top(), px(0.));
    assert_eq!(row.size.height, titlebar_height(cx));
    click(cx, "statusbar-settings-icon");
    assert_eq!(overlay(&shell, cx), Some(OverlayKind::Settings));
}

/// Draw a frame `ms` after the last one (tests have no frame loop: the
/// clock moves only when told to).
fn frame_after(cx: &mut VisualTestContext, ms: u64) {
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(ms));
    cx.update(|window, cx| {
        window.simulate_next_frame(cx);
        window.draw(cx).clear(cx);
    });
}

/// Nothing else in the window's top rows reaches under the pinned sidebar
/// button: the leading pane's title and Compose start right of it.
fn assert_clear_of_toggle(cx: &mut VisualTestContext, toggle: Bounds<Pixels>, when: &str) {
    for selector in ["list-title", "chrome-compose-icon"] {
        if let Some(other) = cx.debug_bounds(selector) {
            assert!(
                other.left() >= toggle.right(),
                "{when}: {selector} {other:?} reaches under the sidebar button {toggle:?}"
            );
        }
    }
}

/// The sidebar button is pinned beside the traffic lights: the same spot
/// with the sidebar shown, hidden and all along its slide either way, with
/// nothing of the panes' top rows under it.
#[gpui::test]
fn the_sidebar_button_stays_put_while_the_sidebar_slides(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.run_until_parked();
    let at_rest = bounds(cx, "sidebar-toggle-icon").expect("the sidebar button");
    let lights = if cfg!(windows) {
        0.
    } else {
        TRAFFIC_LIGHTS_WIDTH - 12.
    };
    assert!(at_rest.left() >= px(lights), "{at_rest:?}");
    let column = bounds(cx, "sidebar-column").unwrap().size.width;

    for (way, hidden) in [("hiding", true), ("showing", false)] {
        keys(cx, "cmd-ctrl-s");
        assert_eq!(sidebar_hidden(cx), hidden);
        frame_after(cx, 0);
        let mut mid_slide = 0;
        for step in 0..40 {
            frame_after(cx, 8);
            let toggle = cx.debug_bounds("sidebar-toggle-icon").expect("drawn");
            assert_eq!(toggle, at_rest, "{way}, frame {step}");
            assert_clear_of_toggle(cx, toggle, way);
            let width = cx
                .debug_bounds("sidebar-column")
                .map_or(px(0.), |b| b.size.width);
            if width > px(0.) && width < column {
                mid_slide += 1;
            }
        }
        assert!(mid_slide >= 3, "{way}: {mid_slide} frames mid-slide");
        settle_slide(cx);
        let toggle = bounds(cx, "sidebar-toggle-icon").expect("drawn");
        assert_eq!(toggle, at_rest, "{way}, at rest");
        assert_clear_of_toggle(cx, toggle, way);
    }
    assert!(shown(&shell, cx).contains(&Pane::Sidebar));
}

/// Two clicks on one spot: the sidebar hides, then comes back.
#[gpui::test]
fn two_clicks_in_one_place_hide_and_show_the_sidebar(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    let at = bounds(cx, "sidebar-toggle-icon")
        .expect("the sidebar button")
        .center();
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
    assert!(sidebar_hidden(cx));
    assert!(!shown(&shell, cx).contains(&Pane::Sidebar));
    settle_slide(cx);
    // With the sidebar gone the list starts the window, its title clear of
    // the button.
    assert_eq!(bounds(cx, "list-header").unwrap().left(), px(0.));
    let toggle = bounds(cx, "sidebar-toggle-icon").unwrap();
    let title = bounds(cx, "list-title").expect("the list's title");
    assert!(!title.intersects(&toggle), "{title:?} {toggle:?}");
    assert!(title.left() >= toggle.right());

    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
    assert!(!sidebar_hidden(cx));
    settle_slide(cx);
    assert!(shown(&shell, cx).contains(&Pane::Sidebar));
    assert_eq!(bounds(cx, "sidebar-toggle-icon").unwrap().center(), at);

    // Mid-slide too: a click where it was reverses the slide.
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
    frame_after(cx, 0);
    frame_after(cx, 40);
    assert!(sidebar_hidden(cx));
    assert_eq!(bounds(cx, "sidebar-toggle-icon").unwrap().center(), at);
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
    assert!(!sidebar_hidden(cx));
}

/// Without traffic lights (full screen, Windows) the button keeps one
/// spot at the panes' usual inset, and the rows still keep clear of it.
#[gpui::test]
fn without_traffic_lights_the_button_sits_at_the_usual_inset(cx: &mut TestAppContext) {
    use rumomail_app::ui::chrome::{WindowChrome, toggle_clearance, toggle_left};
    let (_shell, cx) = open(cx);
    let control = cx.update(|_, cx| f32::from(Theme::get(cx).control_height));
    let lights = WindowChrome {
        lights: true,
        ..Default::default()
    };
    let none = WindowChrome {
        lights: false,
        ..Default::default()
    };
    assert_eq!(toggle_left(&lights), TRAFFIC_LIGHTS_WIDTH - 12.);
    assert_eq!(toggle_left(&none), 12.);
    for chrome in [lights, none] {
        let clear = cx.update(|_, cx| toggle_clearance(&chrome, cx));
        assert!(clear >= toggle_left(&chrome) + control);
    }
}
