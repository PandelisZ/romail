//! The sidebar and the assistant slide in and out on the user's toggles
//! (`ui/components/motion/slide`): a spring on the column's width, which
//! reverses from where it is, never plays when the window opens or a
//! layout is restored, and is instant under Reduce Motion.

mod hang_guard;
use gpui::{Bounds, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext, px, size};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::demo::{DemoAi, DemoProvider};
use rumomail_app::persist;
use rumomail_app::state::{AppState, Services};
use rumomail_app::ui::shell::{Pane, Shell};
use std::time::Duration;

fn install(cx: &mut TestAppContext) {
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
}

fn window(cx: &mut TestAppContext) -> (Entity<Shell>, &mut VisualTestContext) {
    hang_guard::arm();
    let (shell, cx) = cx.add_window_view(Shell::new);
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.run_until_parked();
    (shell, cx)
}

fn open(cx: &mut TestAppContext) -> (Entity<Shell>, &mut VisualTestContext) {
    install(cx);
    window(cx)
}

fn keys(cx: &mut VisualTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

/// Draw a frame `ms` after the last one (tests have no frame loop: the
/// clock moves only when told to).
fn frame_after(cx: &mut VisualTestContext, ms: u64) {
    cx.executor().advance_clock(Duration::from_millis(ms));
    cx.update(|window, cx| {
        window.simulate_next_frame(cx);
        window.draw(cx).clear(cx);
    });
}

/// Frames every 8 ms for `ms`.
fn run_for(cx: &mut VisualTestContext, ms: u64) {
    for _ in 0..ms / 8 {
        frame_after(cx, 8);
    }
}

/// How many frame callbacks one drawn frame leaves pending.
fn frames_requested(cx: &mut VisualTestContext) -> usize {
    frame_after(cx, 100);
    frame_after(cx, 100);
    cx.update(|window, cx| window.simulate_next_frame(cx))
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Option<Bounds<Pixels>> {
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    cx.debug_bounds(selector)
}

fn width(cx: &mut VisualTestContext, selector: &'static str) -> f32 {
    bounds(cx, selector).map_or(0., |b| f32::from(b.size.width))
}

fn shown(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Vec<Pane> {
    shell.update_in(cx, |shell, window, cx| shell.panes_shown(window, cx))
}

#[gpui::test]
fn the_sidebar_slides_out_and_in_and_settles(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    let full = width(cx, "sidebar-column");
    assert!(full > 150., "the sidebar column is drawn at rest: {full}");
    let idle = frames_requested(cx);

    keys(cx, "cmd-ctrl-s");
    assert!(
        !shown(&shell, cx).contains(&Pane::Sidebar),
        "the layout changes at once"
    );
    frame_after(cx, 0);
    frame_after(cx, 40);
    let mid = width(cx, "sidebar-column");
    assert!(mid > 0. && mid < full, "mid-slide: {mid} of {full}");
    // The list's title follows the edge, clear of the column.
    let list = bounds(cx, "list-header").unwrap();
    assert!(f32::from(list.left()) >= mid);
    run_for(cx, 600);
    assert_eq!(width(cx, "sidebar-column"), 0., "settled out of the way");
    assert_eq!(bounds(cx, "list-header").unwrap().left(), px(0.));
    assert!(bounds(cx, "chrome-compose-icon").is_some());

    keys(cx, "cmd-ctrl-s");
    frame_after(cx, 0);
    frame_after(cx, 40);
    let mid = width(cx, "sidebar-column");
    assert!(mid > 0. && mid < full, "sliding back in: {mid}");
    run_for(cx, 600);
    assert_eq!(width(cx, "sidebar-column"), full);
    assert!(bounds(cx, "chrome-compose-icon").is_none());
    // At rest the slide asks for no more frames than before it.
    assert_eq!(frames_requested(cx), idle);
}

#[gpui::test]
fn a_reversed_slide_continues_from_where_it_is(cx: &mut TestAppContext) {
    let (_shell, cx) = open(cx);
    let full = width(cx, "sidebar-column");
    keys(cx, "cmd-ctrl-s");
    frame_after(cx, 0);
    for _ in 0..5 {
        frame_after(cx, 10);
    }
    let before = width(cx, "sidebar-column");
    assert!(before > 0. && before < full, "{before}");
    // Toggle back mid-flight: the next frame is near where it was (no
    // jump to either end), and it opens again from there.
    keys(cx, "cmd-ctrl-s");
    frame_after(cx, 0);
    frame_after(cx, 8);
    let after = width(cx, "sidebar-column");
    assert!(
        (after - before).abs() < full * 0.12,
        "continues from {before}, not from an end: {after}"
    );
    run_for(cx, 600);
    assert_eq!(width(cx, "sidebar-column"), full);
}

#[gpui::test]
fn the_assistant_slides_in_and_out_beside_the_reader(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    assert!(bounds(cx, "ai-column").is_none());
    keys(cx, "cmd-j");
    assert!(shown(&shell, cx).contains(&Pane::AiPanel));
    frame_after(cx, 0);
    frame_after(cx, 40);
    let mid = width(cx, "ai-column");
    run_for(cx, 600);
    let full = width(cx, "ai-column");
    assert!(full > 200., "{full}");
    assert!(mid > 0. && mid < full, "mid-slide: {mid} of {full}");
    let reader = bounds(cx, "reader-header").unwrap();
    let column = bounds(cx, "ai-column").unwrap();
    assert!(reader.right() <= column.left());

    // The close button works once it has landed; the panel stays drawn on
    // its way out, then goes.
    let close = bounds(cx, "ai-close-icon").expect("the close button");
    cx.simulate_click(close.center(), Modifiers::none());
    cx.run_until_parked();
    assert!(!shell.read_with(cx, |shell, _| shell.is_ai_panel_open()));
    frame_after(cx, 0);
    frame_after(cx, 40);
    let leaving = width(cx, "ai-column");
    assert!(leaving > 0. && leaving < full, "{leaving}");
    run_for(cx, 600);
    assert!(bounds(cx, "ai-column").is_none());
}

/// Nothing slides when the window opens, whatever the saved layout is.
#[gpui::test]
fn the_saved_layout_is_restored_without_a_slide(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let saved = persist::UiState {
            sidebar_hidden: true,
            ai_panel_open: true,
            ..Default::default()
        };
        persist::install(None, saved, cx);
    });
    install(cx);
    let (shell, cx) = window(cx);
    assert!(!shown(&shell, cx).contains(&Pane::Sidebar));
    // The very first frames: the assistant at full width, no sidebar.
    let full = width(cx, "ai-column");
    assert!(full > 200., "at its width at once: {full}");
    assert!(bounds(cx, "sidebar-column").is_none());
    frame_after(cx, 30);
    assert_eq!(width(cx, "ai-column"), full);
    assert_eq!(bounds(cx, "list-header").unwrap().left(), px(0.));
}

#[gpui::test]
fn a_resize_never_slides(cx: &mut TestAppContext) {
    let (shell, cx) = open(cx);
    // Narrow enough that the sidebar gives way to the list and reader.
    cx.simulate_resize(size(px(760.), px(800.)));
    cx.run_until_parked();
    assert!(!shown(&shell, cx).contains(&Pane::Sidebar));
    assert!(bounds(cx, "sidebar-column").is_none(), "gone at once");
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.run_until_parked();
    let full = width(cx, "sidebar-column");
    frame_after(cx, 30);
    assert!(full > 150. && width(cx, "sidebar-column") == full);
}

#[gpui::test]
fn reduce_motion_toggles_at_once(cx: &mut TestAppContext) {
    install(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let (_shell, cx) = window(cx);
    let full = width(cx, "sidebar-column");
    keys(cx, "cmd-ctrl-s");
    assert!(bounds(cx, "sidebar-column").is_none(), "gone at once");
    keys(cx, "cmd-ctrl-s");
    assert_eq!(width(cx, "sidebar-column"), full, "back at once");
    keys(cx, "cmd-j");
    assert!(width(cx, "ai-column") > 200.);
}
