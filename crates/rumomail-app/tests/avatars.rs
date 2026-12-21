//! Window tests for real avatars (owner avatars): pictures replace the
//! initials without moving anything, a late picture re-renders only the
//! views that drew that address, drawing never waits on the resolver, and
//! a frame with sixty pictures costs no more than a frame of initials.

mod support;

use gpui::{
    Context, IntoElement, ParentElement, Render, Styled, TestAppContext, VisualTestContext, Window,
    div, prelude::*, px,
};
use rumomail_app::theme::Theme;
use rumomail_app::ui::components::Avatar;
use rumomail_app::ui::components::avatar::{self, AvatarStore, ContactCard};
use rumomail_avatars::fake::{StaticResolver, portrait_svg};
use rumomail_avatars::{AvatarResolver, AvatarSlot, DefaultResolver, ResolverOptions, Source};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A view drawing one avatar per address, counting its renders.
struct Avatars {
    emails: Vec<String>,
    size: f32,
    renders: Rc<Cell<usize>>,
}

impl Render for Avatars {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.renders.set(self.renders.get() + 1);
        div()
            .flex()
            .flex_col()
            .children(self.emails.iter().enumerate().map(|(i, email)| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(40.))
                    .child(
                        div().debug_selector(move || format!("avatar-{i}")).child(
                            Avatar::new("Ada Lovelace")
                                .email(email.clone())
                                .size(px(self.size)),
                        ),
                    )
                    .child(
                        div()
                            .debug_selector(move || format!("label-{i}"))
                            .child("Ada Lovelace"),
                    )
            }))
    }
}

fn setup(cx: &mut TestAppContext) {
    support::hang_guard::arm();
    // The resolver's own threads wake the foreground listener.
    cx.executor().allow_parking();
    cx.update(|cx| Theme::install(Theme::light(), cx));
}

fn open<'a>(
    emails: &[&str],
    size: f32,
    cx: &'a mut TestAppContext,
) -> (
    gpui::Entity<Avatars>,
    Rc<Cell<usize>>,
    &'a mut VisualTestContext,
) {
    let renders = Rc::new(Cell::new(0));
    let emails: Vec<String> = emails.iter().map(|e| (*e).to_owned()).collect();
    let r = renders.clone();
    let (view, cx) = cx.add_window_view(move |_, _| Avatars {
        emails,
        size,
        renders: r,
    });
    cx.run_until_parked();
    (view, renders, cx)
}

/// Let real threads (the resolver's) run and the foreground catch up.
fn pump(cx: &mut VisualTestContext, until: impl Fn(&mut VisualTestContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if until(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "condition never became true");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn textures(cx: &mut VisualTestContext) -> (u64, usize) {
    cx.update(|_, cx| {
        let store = cx.global::<AvatarStore>();
        (store.textures_created, store.texture_count())
    })
}

#[gpui::test]
fn a_late_picture_swaps_in_without_moving_anything(cx: &mut TestAppContext) {
    setup(cx);
    let resolver = StaticResolver::new(Some(Duration::from_millis(30)));
    resolver
        .insert(
            "ada@person.example",
            portrait_svg("ada@person.example").as_bytes(),
            Source::Gravatar,
        )
        .unwrap();
    cx.update(|cx| avatar::install(cx, Arc::new(resolver.clone())));
    let (_view, renders, cx) = open(&["ada@person.example", "nobody@person.example"], 28., cx);
    // First frame: initials (pending), no texture yet.
    let before = cx.debug_bounds("avatar-0").expect("avatar drawn");
    let label_before = cx.debug_bounds("label-0").unwrap();
    assert_eq!(textures(cx), (0, 0));
    assert_eq!(before.size.width, px(28.));
    assert_eq!(before.size.height, px(28.));
    cx.update(|_, cx| {
        assert_eq!(
            cx.global::<AvatarStore>()
                .waiting_views("ada@person.example"),
            1
        );
    });
    let first = renders.get();
    // The picture arrives: the view is notified and redrawn once.
    pump(cx, |cx| textures(cx).0 == 1);
    assert_eq!(
        renders.get(),
        first + 1,
        "one re-render for the late picture"
    );
    let after = cx.debug_bounds("avatar-0").unwrap();
    assert_eq!(before, after, "same box: no relayout");
    assert_eq!(label_before, cx.debug_bounds("label-0").unwrap());
    // Later frames reuse the texture.
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert_eq!(textures(cx), (1, 1));
}

#[gpui::test]
fn only_views_showing_the_address_rerender(cx: &mut TestAppContext) {
    setup(cx);
    let resolver = StaticResolver::new(Some(Duration::from_millis(20)));
    resolver
        .insert(
            "grace@person.example",
            portrait_svg("g").as_bytes(),
            Source::Gravatar,
        )
        .unwrap();
    cx.update(|cx| avatar::install(cx, Arc::new(resolver.clone())));
    let (_a, renders_a, cx_a) = open(&["grace@person.example"], 36., cx);
    let first_a = renders_a.get();
    let renders_b = Rc::new(Cell::new(0));
    let rb = renders_b.clone();
    let (_b, cx_b) = cx_a.add_window_view(move |_, _| Avatars {
        emails: vec!["someone@else.example".into()],
        size: 36.,
        renders: rb,
    });
    cx_b.run_until_parked();
    let first_b = renders_b.get();
    pump(cx_b, |cx| textures(cx).0 >= 1);
    cx_b.run_until_parked();
    assert_eq!(renders_b.get(), first_b, "unrelated view not redrawn");
    assert!(renders_a.get() > first_a, "the waiting view was redrawn");
}

#[gpui::test]
fn drawing_never_waits_for_the_network(cx: &mut TestAppContext) {
    setup(cx);
    // A "server" that accepts and never answers: every fetch hangs until
    // the client's timeout. Frames must not notice.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let held = std::thread::spawn(move || {
        let mut conns = Vec::new();
        listener.set_nonblocking(true).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            if let Ok((c, _)) = listener.accept() {
                conns.push(c);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let options = ResolverOptions {
        endpoints: rumomail_avatars::sources::Endpoints {
            gravatar: format!("http://127.0.0.1:{port}/avatar/"),
            dns_override: Some("127.0.0.1:9".into()),
            icon_template: None,
            allow_loopback_http: true,
        },
        contacts: None,
        min_request_interval: Duration::ZERO,
        ..ResolverOptions::default()
    };
    let resolver =
        Arc::new(DefaultResolver::with_options(dir.path(), Default::default(), options).unwrap());
    cx.update(|cx| avatar::install(cx, resolver.clone()));
    let emails: Vec<String> = (0..60).map(|i| format!("p{i}@gmail.com")).collect();
    let refs: Vec<&str> = emails.iter().map(String::as_str).collect();
    let (_view, _renders, cx) = open(&refs, 28., cx);
    let started = Instant::now();
    for _ in 0..20 {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
    let per_frame = started.elapsed() / 20;
    assert!(
        per_frame < Duration::from_millis(50),
        "frames do not wait on the hung fetcher: {per_frame:?}"
    );
    // Every address was asked for once, from memory; none is resolved.
    let stats = resolver.stats();
    assert!(rumomail_avatars::resolver::ResolverStats::get(&stats.lookups) >= 60);
    assert_eq!(
        rumomail_avatars::resolver::ResolverStats::get(&stats.queued),
        60
    );
    assert_eq!(textures(cx), (0, 0));
    held.join().unwrap();
}

/// Frame build time for sixty rows: pictures vs. initials (same layout).
#[gpui::test]
fn sixty_pictures_cost_no_more_than_sixty_initials(cx: &mut TestAppContext) {
    setup(cx);
    let emails: Vec<String> = (0..60)
        .map(|i| format!("person{i}@person.example"))
        .collect();
    let resolver = StaticResolver::new(None);
    for e in &emails {
        resolver
            .insert(e, portrait_svg(e).as_bytes(), Source::Gravatar)
            .unwrap();
    }
    let refs: Vec<&str> = emails.iter().map(String::as_str).collect();
    let (_view, _renders, cx) = open(&refs, 28., cx);
    let measure = |cx: &mut VisualTestContext| {
        // Warm up, then time 30 full redraws.
        for _ in 0..3 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
        let started = Instant::now();
        for _ in 0..30 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
        started.elapsed() / 30
    };
    let initials = measure(cx);
    cx.update(|_, cx| avatar::install(cx, Arc::new(resolver.clone())));
    let pictures = measure(cx);
    let (created, live) = textures(cx);
    assert_eq!(live, 60);
    assert_eq!(created, 60, "each texture made once, then reused");
    eprintln!("frame build, 60 rows: initials {initials:?}, pictures {pictures:?}");
    assert!(
        pictures <= initials * 3 / 2 + Duration::from_millis(1),
        "pictures {pictures:?} vs initials {initials:?}"
    );
}

#[gpui::test]
fn logos_are_rounded_squares_and_invalidation_drops_textures(cx: &mut TestAppContext) {
    setup(cx);
    let resolver = StaticResolver::new(None);
    resolver
        .insert(
            "noreply@brand.example",
            rumomail_avatars::fake::logo_svg("brand.example").as_bytes(),
            Source::BimiDns,
        )
        .unwrap();
    cx.update(|cx| avatar::install(cx, Arc::new(resolver.clone())));
    let (_view, renders, cx) = open(&["noreply@brand.example"], 28., cx);
    assert_eq!(textures(cx), (1, 1));
    let rumomail_avatars::Lookup::Found(logo) = resolver.lookup(
        &rumomail_avatars::AvatarKey::for_email("noreply@brand.example"),
        AvatarSlot::ListRow,
    ) else {
        panic!("logo expected");
    };
    assert_eq!(logo.shape, rumomail_avatars::AvatarShape::RoundedSquare);
    let before = renders.get();
    resolver.clear().unwrap();
    pump(cx, |cx| textures(cx).1 == 1 && renders.get() > before);
    assert_eq!(textures(cx).0, 2, "rebuilt after invalidation");
}

/// The card's actions stay on one line in a narrow list (340 pt): every
/// action's icon shares one centre line and stays inside the card.
#[gpui::test]
fn contact_card_actions_share_one_line_when_narrow(cx: &mut TestAppContext) {
    setup(cx);
    struct Narrow;
    impl Render for Narrow {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().w(px(340.)).debug_selector(|| "card".into()).child(
                ContactCard::new("Ada Lovelace", vec!["ada@person.example".into()])
                    .counts(4, 12)
                    .last_exchange("Last mail 3 Dec")
                    .on_compose(|_, _, _| {})
                    .on_search(|_, _, _| {})
                    .on_vip(|_, _, _| {})
                    .on_block(|_, _, _| {})
                    .on_edit(|_, _, _| {})
                    .on_copy(|_, _, _| {}),
            )
        }
    }
    let (_card, cx) = cx.add_window_view(|_, _| Narrow);
    cx.run_until_parked();
    let card = cx.debug_bounds("card").unwrap();
    let icons: Vec<gpui::Bounds<gpui::Pixels>> = [
        "contact-card-Compose-icon",
        "contact-card-edit-icon",
        "contact-card-copy-icon",
        "contact-card-search-icon",
        "contact-card-vip-icon",
        "contact-card-block-icon",
    ]
    .into_iter()
    .map(|selector| {
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} drawn"))
    })
    .collect();
    let centre = |b: &gpui::Bounds<gpui::Pixels>| f32::from(b.origin.y + b.size.height / 2.);
    for (i, icon) in icons.iter().enumerate() {
        assert!(
            (centre(icon) - centre(&icons[0])).abs() <= 0.5,
            "action {i} off the row's centre line: {icon:?} vs {:?}",
            icons[0]
        );
        assert!(
            icon.origin.x >= card.origin.x
                && icon.origin.x + icon.size.width <= card.origin.x + card.size.width,
            "action {i} inside the card: {icon:?} in {card:?}"
        );
        if i > 0 {
            assert!(icon.origin.x > icons[i - 1].origin.x, "left to right");
        }
    }
}

#[gpui::test]
fn contact_card_shows_the_contact_slot(cx: &mut TestAppContext) {
    setup(cx);
    let resolver = StaticResolver::new(None);
    resolver
        .insert(
            "ada@person.example",
            portrait_svg("a").as_bytes(),
            Source::Contacts,
        )
        .unwrap();
    cx.update(|cx| avatar::install(cx, Arc::new(resolver.clone())));
    struct Card;
    impl Render for Card {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().w(px(520.)).child(
                ContactCard::new(
                    "Ada Lovelace",
                    vec!["ada@person.example".into(), "ada@work.example".into()],
                )
                .counts(4, 12)
                .last_exchange("Last mail 3 Dec")
                .on_compose(|_, _, _| {})
                .on_copy(|_, _, _| {}),
            )
        }
    }
    let (_card, cx) = cx.add_window_view(|_, _| Card);
    cx.run_until_parked();
    assert_eq!(textures(cx), (1, 1));
    let lookups = resolver.lookups.load(std::sync::atomic::Ordering::Relaxed);
    assert!(lookups >= 1);
}

/// The same views drawn by the real renderer (Metal, offscreen) with real
/// CoreText shaping: pixels, not just layout. Needs GPUI's headless
/// renderer, which the `screenshot` feature turns on:
///
/// ```sh
/// RUMOMAIL_AVATAR_SHOTS=/tmp/shots \
///   cargo test -p rumomail-app --features screenshot --test avatars -- --nocapture
/// ```
///
/// With `RUMOMAIL_AVATAR_SHOTS` set, the gallery of every avatar slot is
/// written there as PNGs (light and dark) for inspection.
#[cfg(feature = "screenshot")]
mod on_metal {
    use super::*;
    use gpui::{AnyWindowHandle, HeadlessAppContext, Hsla, size};
    use rumomail_app::theme::{radius, space, text};
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const SCALE: f32 = 2.0;

    fn headless() -> HeadlessAppContext {
        support::hang_guard::arm();
        let cx = HeadlessAppContext::with_platform(
            gpui_platform::current_text_system(),
            Arc::new(rumomail_app::ui::components::icon::Assets),
            gpui_platform::current_headless_renderer,
        );
        // The resolver's own threads wake the foreground listener.
        cx.allow_parking();
        cx
    }

    fn open<V: Render + 'static>(
        cx: &mut HeadlessAppContext,
        width: f32,
        height: f32,
        view: impl FnOnce() -> V + 'static,
    ) -> AnyWindowHandle {
        let window = cx
            .open_window(size(px(width), px(height)), move |_, cx| cx.new(|_| view()))
            .expect("headless window");
        let any: AnyWindowHandle = window.into();
        cx.simulate_window_scale_factor_change(any, SCALE);
        frame(cx, any);
        any
    }

    /// Build the scene (layout + paint, what a scroll frame costs on the
    /// UI thread).
    fn frame(cx: &mut HeadlessAppContext, window: AnyWindowHandle) {
        cx.update_window(window, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// Render the last scene on the GPU and read it back.
    fn capture(cx: &mut HeadlessAppContext, window: AnyWindowHandle) -> image::RgbaImage {
        let shot = cx.capture_screenshot(window).expect("render_to_image");
        let (w, h) = (shot.size().width.0 as u32, shot.size().height.0 as u32);
        image::RgbaImage::from_raw(w, h, rumomail_app::app::bgra_to_rgba(&shot.into_bytes()))
            .expect("rgba")
    }

    /// The pixel at a point (in points) of a capture.
    fn at(image: &image::RgbaImage, x: f32, y: f32) -> [u8; 3] {
        let p = image.get_pixel((x * SCALE) as u32, (y * SCALE) as u32).0;
        [p[0], p[1], p[2]]
    }

    fn distance(a: [u8; 3], b: [u8; 3]) -> u32 {
        a.iter().zip(b).map(|(a, b)| u32::from(a.abs_diff(b))).sum()
    }

    fn texture_count(cx: &mut HeadlessAppContext) -> usize {
        cx.update(|cx| cx.global::<AvatarStore>().texture_count())
    }

    /// Let the resolver's threads run until `until` holds.
    fn pump(
        cx: &mut HeadlessAppContext,
        window: AnyWindowHandle,
        until: impl Fn(&mut HeadlessAppContext) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            frame(cx, window);
            if until(cx) {
                return;
            }
            assert!(Instant::now() < deadline, "condition never became true");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn save(image: &image::RgbaImage, name: &str) {
        if let Some(dir) = rumomail_core::config::env::var_os("RUMOMAIL_AVATAR_SHOTS") {
            let dir = std::path::PathBuf::from(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(name);
            image.save(&path).unwrap();
            eprintln!("wrote {}", path.display());
        }
    }

    // ---- the gallery: every slot the app draws ----------------------------

    const ME: &str = "me@rumomail.example";
    /// (name, address, subject); Linus has no picture anywhere (initials).
    const PEOPLE: [(&str, &str, &str); 6] = [
        (
            "Ada Lovelace",
            "ada@person.example",
            "Re: Notes on the analytical engine",
        ),
        (
            "Grace Hopper",
            "grace@navy.example",
            "Compiler review moved to Thursday",
        ),
        (
            "CodeHarbor",
            "noreply@codeharbor.example",
            "Build #4127 passed on main",
        ),
        (
            "Linus Pauling",
            "linus@chem.example",
            "Vitamin C, again (no picture: initials)",
        ),
        (
            "Northwind Billing",
            "billing@northwind.example",
            "Invoice 4411 is ready",
        ),
        ("Priya Raman", "priya@person.example", "Lunch on Friday?"),
    ];

    fn gallery_resolver() -> Arc<rumomail_avatars::fake::StaticResolver> {
        let resolver = StaticResolver::new(None);
        for (_, email, _) in PEOPLE {
            if email.starts_with("linus") {
                continue;
            }
            let organisational = rumomail_avatars::sources::is_organisational(email);
            let (svg, source) = if organisational {
                (
                    rumomail_avatars::fake::logo_svg(email.rsplit_once('@').unwrap().1),
                    Source::BimiDns,
                )
            } else {
                (portrait_svg(email), Source::Gravatar)
            };
            resolver.insert(email, svg.as_bytes(), source).unwrap();
        }
        resolver
            .insert(ME, portrait_svg("me").as_bytes(), Source::UserChosen)
            .unwrap();
        resolver
    }

    struct Gallery;

    fn caption(label: &'static str, muted: Hsla) -> impl IntoElement {
        div()
            .text_size(text::XS)
            .text_color(muted)
            .pt(space::S3)
            .pb(space::S1)
            .child(label)
    }

    impl Render for Gallery {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = Theme::get(cx).clone();
            let row = |(name, email, subject): (&'static str, &'static str, &'static str)| {
                div()
                    .flex()
                    .items_center()
                    .gap(space::S3)
                    .h(px(44.))
                    .px(space::S3)
                    .rounded(radius::MD)
                    .child(Avatar::new(name).email(email).size(px(28.)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(text::BASE)
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(name),
                            )
                            .child(
                                div()
                                    .text_size(text::SM)
                                    .text_color(theme.text_muted)
                                    .child(subject),
                            ),
                    )
            };
            let chip = |name: &'static str, email: &'static str| {
                div()
                    .flex()
                    .items_center()
                    .gap(space::S1_5)
                    .h(px(24.))
                    .pl(space::S1)
                    .pr(space::S2)
                    .rounded(radius::FULL)
                    .border_1()
                    .border_color(theme.border)
                    .child(Avatar::new(name).email(email).size(px(16.)))
                    .child(div().text_size(text::SM).text_color(theme.text).child(name))
            };
            div()
                .size_full()
                .bg(theme.surface_content)
                .font_family(theme.font_ui.clone())
                .p(space::S4)
                .flex()
                .flex_col()
                .child(caption("THREAD LIST ROWS · 28 pt", theme.text_muted))
                .children(PEOPLE.into_iter().map(row))
                .child(caption("READER HEADER · 36 pt", theme.text_muted))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(space::S3)
                        .child(
                            Avatar::new("Ada Lovelace")
                                .email("ada@person.example")
                                .size(px(36.))
                                .slot(AvatarSlot::ReaderHeader),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(text::LG)
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("Ada Lovelace"),
                                )
                                .child(
                                    div()
                                        .text_size(text::SM)
                                        .text_color(theme.text_muted)
                                        .child("ada@person.example · to me"),
                                ),
                        ),
                )
                .child(caption("COMPOSER CHIPS · 16 pt", theme.text_muted))
                .child(
                    div()
                        .flex()
                        .gap(space::S2)
                        .child(chip("Ada Lovelace", "ada@person.example"))
                        .child(chip("Grace Hopper", "grace@navy.example"))
                        .child(chip("Linus Pauling", "linus@chem.example")),
                )
                .child(caption("ACCOUNT SWITCHER · 18 pt", theme.text_muted))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .h(px(28.))
                        .child(
                            Avatar::new("Work")
                                .email(ME)
                                .color(theme.account_colors[2])
                                .size(px(18.)),
                        )
                        .child(div().text_size(text::BASE).text_color(theme.text).child(ME)),
                )
                .child(caption(
                    "CONTACT CARD (A18) · 72 pt · 528 and 340 pt wide",
                    theme.text_muted,
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(space::S3)
                        .child(full_card())
                        .child(div().w(px(340.)).child(full_card())),
                )
        }
    }

    fn full_card() -> ContactCard {
        ContactCard::new(
            "Ada Lovelace",
            vec!["ada@person.example".into(), "ada@work.example".into()],
        )
        .counts(4, 12)
        .last_exchange("Last mail 3 Dec")
        .on_compose(|_, _, _| {})
        .on_search(|_, _, _| {})
        .on_vip(|_, _, _| {})
        .on_block(|_, _, _| {})
        .on_copy(|_, _, _| {})
    }

    /// Every slot, both themes, drawn by Metal: the pictures are really on
    /// screen (and the one address without a picture keeps its initials).
    #[test]
    fn gallery_of_every_slot_draws_real_pictures() {
        let mut cx = headless();
        let resolver = gallery_resolver();
        cx.update(|cx| avatar::install(cx, Arc::new(resolver.clone())));
        for (name, theme) in [("light", Theme::light()), ("dark", Theme::dark())] {
            cx.update(|cx| Theme::install(theme, cx));
            let window = open(&mut cx, 560., 1000., || Gallery);
            frame(&mut cx, window);
            let shot = capture(&mut cx, window);
            save(&shot, &format!("avatars-gallery-{name}.png"));
            // Rows: 5 pictures + reader header + 2 chips + account + card
            // (the dark pass reuses the light pass's textures).
            assert_eq!(texture_count(&mut cx), 10, "{name}");
            cx.update_window(window, |_, window, _| window.remove_window())
                .unwrap();
            cx.run_until_parked();
        }
    }

    struct Probe {
        email: &'static str,
        logo: &'static str,
    }

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = Theme::get(cx).clone();
            let at = |x: f32, child: Avatar| div().absolute().left(px(x)).top(px(10.)).child(child);
            div()
                .size_full()
                .relative()
                .bg(theme.surface_content)
                .child(at(
                    10.,
                    Avatar::new("Ada Lovelace").email(self.email).size(px(36.)),
                ))
                .child(at(
                    60.,
                    Avatar::new("Ada Lovelace")
                        .email(self.email)
                        .size(px(36.))
                        .initials_only(),
                ))
                .child(at(
                    110.,
                    Avatar::new("Brand").email(self.logo).size(px(36.)),
                ))
                .child(at(
                    160.,
                    Avatar::new("Work")
                        .email(self.email)
                        .color(theme.account_colors[2])
                        .size(px(36.)),
                ))
        }
    }

    /// Pixel facts: a face is a circle (its box corners show the
    /// background), its centre is the picture and not the initials bubble,
    /// and a logo is a rounded square on a tile.
    #[test]
    fn pictures_are_drawn_circles_and_logos_rounded_squares() {
        let mut cx = headless();
        let resolver = gallery_resolver();
        cx.update(|cx| {
            Theme::install(Theme::light(), cx);
            avatar::install(cx, Arc::new(resolver.clone()));
        });
        let window = open(&mut cx, 210., 56., || Probe {
            email: "ada@person.example",
            logo: "noreply@codeharbor.example",
        });
        let shot = capture(&mut cx, window);
        save(&shot, "avatars-probe.png");
        let background = at(&shot, 3., 3.);
        let picture_centre = at(&shot, 28., 33.);
        let initials_bubble = at(&shot, 60. + 6., 10. + 18.);
        assert!(
            distance(picture_centre, initials_bubble) > 60,
            "picture {picture_centre:?} vs initials {initials_bubble:?}"
        );
        // Box corner of the face: outside the circle.
        assert!(
            distance(at(&shot, 11., 11.), background) < 12,
            "face corner {:?} vs background {background:?}",
            at(&shot, 11., 11.)
        );
        // Logo: the left edge's middle is inside the tile, the outermost
        // corner pixel is outside its rounded corner.
        assert!(distance(at(&shot, 112., 28.), background) > 60);
        assert!(distance(at(&shot, 110.3, 10.3), background) < 24);
        // An account avatar with a picture keeps its colour as a ring, in
        // the same 36 pt box; inside the ring is the same picture.
        let ring = {
            let c = Theme::light().account_colors[2].to_rgb();
            [c.r, c.g, c.b].map(|v| (v * 255.).round() as u8)
        };
        assert!(
            distance(at(&shot, 160. + 1.2, 28.), ring) < 24,
            "ring {:?} vs {ring:?}",
            at(&shot, 161.2, 28.)
        );
        assert!(distance(at(&shot, 178., 28.), at(&shot, 28., 28.)) < 24);
    }

    // ---- network to pixels -----------------------------------------------

    /// A loopback "Gravatar" serving one PNG to every request.
    struct Server {
        port: u16,
        /// Every HTTP request.
        requests: Arc<AtomicUsize>,
        /// Requests for the picture.
        hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Server {
        /// `png` for paths containing `hash`, 404 otherwise.
        fn start(png: Vec<u8>, hash: String) -> Server {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(AtomicUsize::new(0));
            let hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let handle = {
                let (requests, hits, stop) = (requests.clone(), hits.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let Ok((mut conn, _)) = listener.accept() else {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        };
                        conn.set_nonblocking(false).unwrap();
                        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).unwrap_or(0) == 1
                        {
                            head.push(byte[0]);
                        }
                        requests.fetch_add(1, Ordering::SeqCst);
                        let first_line = String::from_utf8_lossy(&head)
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .to_owned();
                        if first_line.contains(&hash) {
                            hits.fetch_add(1, Ordering::SeqCst);
                            // Slow enough that the first frame is surely
                            // drawn before the picture exists.
                            std::thread::sleep(Duration::from_millis(250));
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n\
                                 Content-Length: {}\r\nCache-Control: max-age=86400\r\n\
                                 Connection: close\r\n\r\n",
                                png.len()
                            );
                            let _ = conn.write_all(header.as_bytes());
                            let _ = conn.write_all(&png);
                        } else {
                            let _ = conn.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                                  Connection: close\r\n\r\n",
                            );
                        }
                    }
                })
            };
            Server {
                port,
                requests,
                hits,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn options(port: u16) -> ResolverOptions {
        ResolverOptions {
            endpoints: rumomail_avatars::sources::Endpoints {
                gravatar: format!("http://127.0.0.1:{port}/avatar/"),
                dns_override: Some("127.0.0.1:9".into()),
                icon_template: None,
                allow_loopback_http: true,
            },
            contacts: None,
            min_request_interval: Duration::ZERO,
            ..ResolverOptions::default()
        }
    }

    /// The production resolver end to end: a remote picture is fetched once
    /// off the UI thread, cached on disk at slot size, drawn by Metal, and
    /// after a restart drawn again from the disk cache with no request.
    #[test]
    fn a_fetched_picture_reaches_the_screen_and_survives_a_restart() {
        // Solid magenta: easy to find in the capture.
        let png = {
            let img = image::RgbaImage::from_pixel(240, 240, image::Rgba([230, 20, 200, 255]));
            let mut out = Vec::new();
            img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
                .unwrap();
            out
        };
        const EMAIL: &str = "ada.lovelace@gmail.com";
        // Has no picture anywhere: its miss is cached too.
        const NOBODY: &str = "nobody@gmail.com";
        let server = Server::start(png, rumomail_avatars::sources::gravatar_hash(EMAIL));
        let dir = tempfile::tempdir().unwrap();
        let mut cx = headless();
        cx.update(|cx| Theme::install(Theme::light(), cx));
        for run in 0..2 {
            let resolver = Arc::new(
                DefaultResolver::with_options(dir.path(), Default::default(), options(server.port))
                    .unwrap(),
            );
            cx.update(|cx| avatar::install(cx, resolver.clone()));
            let window = open(&mut cx, 210., 56., || Probe {
                email: EMAIL,
                logo: NOBODY,
            });
            if run == 0 {
                // First frame: nothing known yet, initials drawn, no texture.
                assert_eq!(texture_count(&mut cx), 0);
            }
            let nobody = rumomail_avatars::AvatarKey::for_email(NOBODY);
            let slot = AvatarSlot::for_points(36.);
            pump(&mut cx, window, |cx| {
                texture_count(cx) >= 1
                    && resolver.lookup(&nobody, slot) == rumomail_avatars::Lookup::None
            });
            let shot = capture(&mut cx, window);
            save(&shot, &format!("avatars-fetched-run{run}.png"));
            let centre = at(&shot, 28., 28.);
            assert!(
                distance(centre, [230, 20, 200]) < 30,
                "run {run}: centre {centre:?} is the fetched picture"
            );
            assert_eq!(
                (
                    server.hits.load(Ordering::SeqCst),
                    server.requests.load(Ordering::SeqCst)
                ),
                (1, 2),
                "run {run}: one request per address in total (picture + miss); \
                 the restart is served from the disk cache"
            );
            cx.update_window(window, |_, window, _| window.remove_window())
                .unwrap();
            cx.run_until_parked();
            resolver.shutdown();
        }
    }

    // ---- frame cost ---------------------------------------------------------

    struct Grid {
        emails: Vec<String>,
    }

    impl Render for Grid {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = Theme::get(cx).clone();
            div()
                .size_full()
                .bg(theme.surface_content)
                .flex()
                .flex_wrap()
                .children(self.emails.iter().map(|email| {
                    div()
                        .w(px(150.))
                        .h(px(40.))
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .child(
                            Avatar::new("Ada Lovelace")
                                .email(email.clone())
                                .size(px(28.)),
                        )
                        .child(
                            div()
                                .text_size(text::SM)
                                .text_color(theme.text)
                                .child("Ada Lovelace"),
                        )
                }))
        }
    }

    /// Sixty rows on the real renderer: scene build (the UI thread's share
    /// of a scroll frame) and GPU render, initials vs. pictures.
    #[test]
    fn sixty_pictures_on_metal_cost_no_more_than_sixty_initials() {
        let mut cx = headless();
        cx.update(|cx| Theme::install(Theme::light(), cx));
        let emails: Vec<String> = (0..60)
            .map(|i| format!("person{i}@person.example"))
            .collect();
        let resolver = StaticResolver::new(None);
        for e in &emails {
            resolver
                .insert(e, portrait_svg(e).as_bytes(), Source::Gravatar)
                .unwrap();
        }
        let grid_emails = emails.clone();
        let window = open(&mut cx, 600., 400., move || Grid {
            emails: grid_emails,
        });
        let measure = |cx: &mut HeadlessAppContext| {
            for _ in 0..5 {
                frame(cx, window);
                let _ = capture(cx, window);
            }
            let (mut build, mut gpu) = (Duration::ZERO, Duration::ZERO);
            const N: u32 = 40;
            for _ in 0..N {
                let started = Instant::now();
                frame(cx, window);
                build += started.elapsed();
                let started = Instant::now();
                let _ = capture(cx, window);
                gpu += started.elapsed();
            }
            (build / N, gpu / N)
        };
        let (initials_build, initials_gpu) = measure(&mut cx);
        cx.update(|cx| avatar::install(cx, Arc::new(resolver.clone())));
        let (pictures_build, pictures_gpu) = measure(&mut cx);
        assert_eq!(texture_count(&mut cx), 60);
        let shot = capture(&mut cx, window);
        save(&shot, "avatars-grid-60.png");
        eprintln!(
            "metal, 60 avatars: scene build initials {initials_build:?} pictures {pictures_build:?}; \
             render+readback initials {initials_gpu:?} pictures {pictures_gpu:?}"
        );
        assert!(
            pictures_build <= initials_build * 3 / 2 + Duration::from_millis(1),
            "scene build: pictures {pictures_build:?} vs initials {initials_build:?}"
        );
        assert!(
            pictures_gpu <= initials_gpu * 3 / 2 + Duration::from_millis(2),
            "gpu: pictures {pictures_gpu:?} vs initials {initials_gpu:?}"
        );
    }
}
