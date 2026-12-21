//! Canvas preview (owner canvas-ui): the Canvas pane on the demo mailbox
//! and the fake canvas engine, with the sidebar row beside it. Optionally
//! plays keystrokes, then renders the window to a PNG and quits:
//!
//! ```sh
//! cargo run -p rumomail-app --features screenshot --example canvas_preview -- \
//!     /tmp/canvas-light.png [--dark] [--empty] [--keys "j j /"] [--size 1180x900] \
//!     [--unsubscribe] [--mouse 900,640]
//! ```
//!
//! `--unsubscribe` gives the organisations' mail in the sender groups a
//! `List-Unsubscribe` header, so their rows offer Unsubscribe. `--mouse`
//! puts the pointer at that point (window pixels) after the keys, to show
//! hover states.
//!
//! Nothing touches the network, a real mailbox or the user's data: the mail
//! is the in-memory demo provider, the canvas the in-memory fake engine.

use gpui::{
    App, AppContext as _, Bounds, Context, Entity, FontWeight, IntoElement, Keystroke,
    ParentElement, Render, Styled, Window, WindowBounds, WindowOptions, div, prelude::*, px, size,
};
use rumomail_app::app::{self, LaunchOptions};
use rumomail_app::state::{AppState, Services};
use rumomail_app::theme::{Theme, radius, space, text};
use rumomail_app::ui::canvas::{self, CanvasView, demo};
use rumomail_app::ui::components::icon::Assets;
use std::sync::Arc;
use std::time::Duration;

struct Preview {
    canvas: Entity<CanvasView>,
}

impl Render for Preview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let entry = canvas::sidebar_entry(cx);
        let row = |label: &'static str, current: bool| {
            div()
                .h(px(28.))
                .mx(space::S2)
                .px(space::S2)
                .rounded(radius::CONTROL)
                .flex()
                .items_center()
                .gap(space::S2)
                .text_size(text::BASE)
                .text_color(theme.text)
                .when(current, |el| el.bg(theme.selection))
                .child(label)
        };
        div()
            .key_context(rumomail_app::keymap::context::ROOT)
            .size_full()
            .flex()
            .font_family(theme.font_ui.clone())
            .bg(theme.background)
            .child(
                div()
                    .w(px(212.))
                    .h_full()
                    .pt(px(52.))
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .when_some(entry, |el, entry| {
                        el.child(
                            div()
                                .h(px(30.))
                                .mx(space::S2)
                                .px(space::S2)
                                .rounded(radius::CONTROL)
                                .bg(theme.selection)
                                .flex()
                                .items_center()
                                .gap(space::S2)
                                .child(canvas::sidebar_icon(true, cx))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(text::BASE)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(entry.title.clone()),
                                )
                                .when_some(entry.badge.clone(), |el, badge| {
                                    el.child(
                                        div()
                                            .text_size(text::XS)
                                            .text_color(theme.accent_text)
                                            .child(badge),
                                    )
                                }),
                        )
                    })
                    .child(div().h(px(10.)))
                    .child(row("Inbox", false))
                    .child(row("Starred", false))
                    .child(row("Sent", false)),
            )
            .child(div().flex_1().h_full().child(self.canvas.clone()))
    }
}

fn main() {
    let mut path = "canvas.png".to_owned();
    let mut dark = false;
    let mut empty = false;
    let mut unsubscribe = false;
    let mut mouse: Option<(f32, f32)> = None;
    let mut keys = String::new();
    let mut window_size = (1180., 900.);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dark" => dark = true,
            "--empty" => empty = true,
            "--unsubscribe" => unsubscribe = true,
            "--mouse" => {
                mouse = args.next().and_then(|s| {
                    let (x, y) = s.split_once(',')?;
                    Some((x.parse().ok()?, y.parse().ok()?))
                });
            }
            "--keys" => keys = args.next().unwrap_or_default(),
            "--size" => {
                if let Some((w, h)) = args.next().and_then(|s| {
                    let (w, h) = s.split_once('x')?;
                    Some((w.parse().ok()?, h.parse().ok()?))
                }) {
                    window_size = (w, h);
                }
            }
            other => path = other.to_owned(),
        }
    }
    let application = gpui_platform::application().with_assets(Assets);
    application.run(move |cx: &mut App| {
        let provider = rumomail_app::demo::DemoProvider::new();
        AppState::install(
            Services::from_demo(&provider, rumomail_app::demo::DemoAi::new()),
            cx,
        );
        app::init(
            &LaunchOptions {
                dark: Some(dark),
                ..Default::default()
            },
            cx,
        );
        if empty {
            canvas::install(Arc::new(rumomail_canvas::fake::FakeCanvas::new()), cx);
        } else {
            let fake = demo::install_demo_blocking(cx);
            if unsubscribe {
                offer_unsubscribe(&provider, &fake, cx);
            }
        }
        // The demo correspondents' pictures (faces and logos), answered at
        // once so the render shows them.
        let emails =
            rumomail_app::integration::avatars::demo_addresses(AppState::store(cx).as_ref());
        let refs: Vec<&str> = emails.iter().map(String::as_str).collect();
        rumomail_app::ui::components::avatar::install(
            cx,
            Arc::new(rumomail_avatars::fake::demo_resolver(&refs, None)),
        );
        let bounds = Bounds::centered(None, size(px(window_size.0), px(window_size.1)), cx);
        let opening = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |window, cx| {
                let canvas = cx.new(|cx| CanvasView::new(window, cx));
                window.focus(&gpui::Focusable::focus_handle(canvas.read(cx), cx), cx);
                cx.new(|_| Preview { canvas })
            },
        );
        let keys: Vec<Keystroke> = keys
            .split(' ')
            .filter_map(|k| Keystroke::parse_with_os(k, gpui::OperatingSystem::Mac).ok())
            .map(Keystroke::with_simulated_ime)
            .collect();
        let path = path.clone();
        cx.spawn(async move |cx| {
            let (keys, path) = (keys.clone(), path.clone());
            let window: gpui::AnyWindowHandle = opening.await.expect("window").into();
            cx.background_executor()
                .timer(Duration::from_millis(700))
                .await;
            for key in keys {
                let keystroke = key;
                let _ = window.update(cx, |_, window, cx| {
                    window.dispatch_keystroke(keystroke, cx);
                });
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
            }
            if let Some((x, y)) = mouse {
                let _ = window.update(cx, |_, window, cx| {
                    window.dispatch_event(
                        gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                            position: gpui::point(px(x), px(y)),
                            pressed_button: None,
                            modifiers: Default::default(),
                        }),
                        cx,
                    );
                });
            }
            cx.background_executor()
                .timer(Duration::from_millis(900))
                .await;
            let _ = window.update(cx, |_, window, cx| save(window, cx, &path));
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}

/// Give the organisations' conversations in today's sender groups a
/// one-click `List-Unsubscribe` header.
fn offer_unsubscribe(
    provider: &rumomail_app::demo::DemoProvider,
    fake: &rumomail_canvas::fake::FakeCanvas,
    cx: &App,
) {
    use rumomail_canvas::Canvas as _;
    use rumomail_canvas::blocks::Block;
    let accounts = AppState::store(cx).list_accounts().unwrap_or_default();
    let today = rumomail_canvas::DocId::briefing(canvas::model::today());
    let Some(doc) = fake.doc(&today).ok().flatten() else {
        return;
    };
    for node in &doc.blocks {
        let Block::SenderStack { senders, .. } = &node.block else {
            continue;
        };
        for sender in senders {
            if !rumomail_avatars::sources::is_organisational(&sender.email) {
                continue;
            }
            for mail in &sender.threads {
                if let Some(key) = canvas::model::thread_key(mail, &accounts) {
                    provider.set_unsubscribe(
                        &key,
                        rumomail_core::unsubscribe::UnsubscribeInfo {
                            url: Some("https://lists.example.com/u/demo".into()),
                            mailto: None,
                            one_click: true,
                        },
                    );
                }
            }
        }
    }
}

#[cfg(feature = "screenshot")]
fn save(window: &mut Window, _cx: &mut App, path: &str) {
    let image = window.render_to_image().expect("render");
    let size = image.size();
    let capture = rumomail_app::app::Capture {
        width: size.width.0 as u32,
        height: size.height.0 as u32,
        rgba: rumomail_app::app::bgra_to_rgba(image.as_bytes()),
    };
    capture.save(std::path::Path::new(path)).expect("save");
    println!("written {path}");
}

#[cfg(not(feature = "screenshot"))]
fn save(_window: &mut Window, _cx: &mut App, _path: &str) {
    eprintln!("build with `--features screenshot` to write the PNG");
}
