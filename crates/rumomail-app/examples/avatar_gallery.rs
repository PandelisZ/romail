//! Avatar gallery (owner avatars): every avatar size the app uses, with
//! real pictures from the `--demo` resolver (generated portraits and logos
//! rasterised by the production SVG path), logos on tiles, initials for an
//! address without a picture, and the A18 contact card. Renders the window
//! to a PNG and quits:
//!
//! ```sh
//! cargo run -p rumomail-app --features screenshot --example avatar_gallery -- \
//!     /tmp/avatars-light.png [--dark]
//! ```
//!
//! Nothing touches the network or the user's data.

use gpui::{
    App, AppContext as _, Bounds, Context, IntoElement, ParentElement, Render, Styled, Window,
    WindowBounds, WindowOptions, div, px, size,
};
use rumomail_app::theme::{Theme, space, text};
use rumomail_app::ui::components::Avatar;
use rumomail_app::ui::components::avatar::{self, ContactCard};
use std::sync::Arc;
use std::time::Duration;

const PEOPLE: &[(&str, &str)] = &[
    ("Priya Raman", "priya@northwind.example"),
    ("Maya Chen", "maya@northwind.example"),
    ("Charles Babbage", "charles@difference.example"),
    ("Tomás Ortega", "tomas@northwind.example"),
    ("Grace Hopper", "grace@engine-project.example"),
    ("Mary Somerville", "mary@somerville.example"),
];
const SENDERS: &[(&str, &str)] = &[
    ("CodeHarbor", "notifications@codeharbor.example"),
    ("Ledgerly", "receipts@ledgerly.example"),
    ("Skyline Air", "no-reply@skyline-air.example"),
    ("Weekly Compiler", "newsletter@weeklycompiler.example"),
];

struct Gallery;

impl Render for Gallery {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let row = |name: &'static str, email: &'static str| {
            div()
                .flex()
                .items_center()
                .gap(space::S3)
                .h(px(44.))
                .px(space::S3)
                .child(Avatar::new(name).email(email).size(px(28.)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(text::BASE)
                                .text_color(theme.text)
                                .child(name),
                        )
                        .child(
                            div()
                                .text_size(text::SM)
                                .text_color(theme.text_muted)
                                .child(email),
                        ),
                )
        };
        let column = |title: &'static str| {
            div().flex().flex_col().w(px(330.)).child(
                div()
                    .px(space::S3)
                    .pb(space::S2)
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(title),
            )
        };
        div()
            .size_full()
            .bg(theme.surface_content)
            .p(space::S6)
            .flex()
            .flex_col()
            .gap(space::S6)
            .font_family(theme.font_ui.clone())
            .child(
                div()
                    .flex()
                    .gap(space::S6)
                    .child(
                        column("PEOPLE · list rows (28 pt)")
                            .children(PEOPLE.iter().map(|(n, e)| row(n, e)))
                            .child(row("Nobody Pictured", "lena@northwind.example")),
                    )
                    .child(
                        column("ORGANISATIONS · BIMI / domain icons")
                            .children(SENDERS.iter().map(|(n, e)| row(n, e))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S4)
                    .child(
                        div()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child("SIZES"),
                    )
                    .children(
                        [16., 18., 22., 28., 30., 36., 64., 72.]
                            .into_iter()
                            .map(|s| {
                                Avatar::new("Priya Raman")
                                    .email("priya@northwind.example")
                                    .size(px(s))
                            }),
                    )
                    .children([18., 28., 36.].into_iter().map(|s| {
                        Avatar::new("CodeHarbor")
                            .email("notifications@codeharbor.example")
                            .size(px(s))
                    }))
                    .child(
                        Avatar::new("Lena Fischer")
                            .email("lena@northwind.example")
                            .size(px(36.)),
                    ),
            )
            .child(
                div().w(px(620.)).child(
                    ContactCard::new(
                        "Priya Raman",
                        vec![
                            "priya@northwind.example".into(),
                            "priya.raman@northwind.example".into(),
                        ],
                    )
                    .counts(14, 38)
                    .last_exchange("Last mail 17 Dec")
                    .on_compose(|_, _, _| {})
                    .on_search(|_, _, _| {})
                    .on_vip(|_, _, _| {})
                    .on_block(|_, _, _| {})
                    .on_copy(|_, _, _| {}),
                ),
            )
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().unwrap_or_else(|| "avatars.png".into());
    let dark = args.any(|a| a == "--dark");
    let application =
        gpui_platform::application().with_assets(rumomail_app::ui::components::icon::Assets);
    application.run(move |cx: &mut App| {
        Theme::install(if dark { Theme::dark() } else { Theme::light() }, cx);
        let emails: Vec<&str> = PEOPLE
            .iter()
            .chain(SENDERS)
            .map(|(_, e)| *e)
            .chain(["priya.raman@northwind.example"])
            .collect();
        // Answer after a short delay: the gallery first draws initials and
        // swaps the pictures in, as the app does.
        // Addresses not listed (`lena@`) keep their initials.
        let resolver =
            rumomail_avatars::fake::demo_resolver(&emails, Some(Duration::from_millis(40)));
        avatar::install(cx, Arc::new(resolver));
        let bounds = Bounds::centered(None, size(px(760.), px(780.)), cx);
        let open = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|_| Gallery),
        );
        cx.spawn(async move |cx| {
            let window = match open.await {
                Ok(window) => window,
                Err(error) => {
                    eprintln!("cannot open the window: {error:#}");
                    cx.update(|cx| cx.quit());
                    return;
                }
            };
            cx.background_executor()
                .timer(Duration::from_millis(900))
                .await;
            let _ = window.update(cx, |_, window, cx| save(window, cx, &path));
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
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
