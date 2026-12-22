use super::*;
use std::time::{Duration, Instant};

/// Every character is `size * 0.5` wide; ascent 0.8, descent 0.2.
struct Fixed;

impl Measure for Fixed {
    fn font(&self, spec: &FontSpec) -> (FontKey, Metrics) {
        (
            FontKey((spec.size * 10.) as u32),
            Metrics {
                ascent: spec.size * 0.8,
                descent: spec.size * 0.2,
                x_height: spec.size * 0.5,
                ch_width: spec.size * 0.5,
            },
        )
    }
    fn text_width(&self, text: &str, font: FontKey) -> f32 {
        text.chars().count() as f32 * font.0 as f32 / 10. * 0.5
    }
}

fn lay_out(html: &str, width: f32) -> Layout {
    layout(&prepare(html), width, &Fixed, &|_| None, Budget::DEFAULT).unwrap()
}

#[test]
fn links_are_policed() {
    assert_eq!(
        link_target(" https://a.example/x "),
        Some("https://a.example/x".into())
    );
    assert_eq!(
        link_target("HTTP://a.example"),
        Some("http://a.example".into())
    );
    assert_eq!(
        link_target("ht\ntps://a.example/\tb"),
        Some("https://a.example/b".into())
    );
    assert_eq!(
        link_target("mailto:a@b.example"),
        Some("mailto:a@b.example".into())
    );
    // Phone numbers, with pauses, extensions and PINs.
    assert_eq!(
        link_target("tel:+1 415-555-0142"),
        Some("tel:+1415-555-0142".into())
    );
    assert_eq!(
        link_target("TEL:+1-415-555-0177;482913552#"),
        Some("tel:+1-415-555-0177;482913552#".into())
    );
    for bad in [
        "tel:",
        "tel:call-me",
        "tel:+1<script>",
        "tel:+1%0a2",
        "tel:+1\"onclick",
    ] {
        assert_eq!(link_target(bad), None, "{bad:?}");
    }
    for bad in [
        "javascript:alert(1)",
        " JaVaScRiPt:alert(1)",
        "java\nscript:alert(1)",
        "data:text/html,<b>x</b>",
        "file:///etc/passwd",
        "/relative",
        "#top",
        "https:///nohost",
        "https:",
        "mailto:",
        "vbscript:x",
        "",
    ] {
        assert_eq!(link_target(bad), None, "{bad:?}");
    }
}

#[test]
fn preparation_sanitises_and_tags_links() {
    let prepared = prepare(
        "<p onclick=\"x()\">Hi <a href=\"https://a.example/?a=1&amp;b=2\">one</a> \
         <a href='javascript:alert(1)'>bad</a> <A HREF=mailto:me@x.example>two</A></p>\
         <script>alert(1)</script><style>a{}</style><!-- <a href=\"https://c.example\"> -->",
    );
    assert!(!prepared.html.contains("onclick"));
    assert!(!prepared.html.contains("alert(1)</script"));
    assert_eq!(
        prepared.links,
        vec![
            "https://a.example/?a=1&b=2".to_owned(),
            "mailto:me@x.example".to_owned()
        ]
    );
    assert!(prepared.link_attribute.starts_with(LINK_ATTRIBUTE));
    assert!(
        prepared
            .html
            .contains(&format!("<a {}=\"0\"", prepared.link_attribute))
    );
    assert!(
        prepared
            .html
            .contains(&format!("<A {}=\"1\"", prepared.link_attribute))
    );
    // Each mail gets its own tag: markup cannot fake one.
    assert_ne!(
        prepare("<a href=x>").link_attribute,
        prepared.link_attribute
    );
}

#[test]
fn a_small_mail_becomes_text_fills_links_and_an_image_placeholder() {
    let layout = lay_out(
        "<html><body style=\"background:#ffeedd\">\
         <h1 style=\"color:#ff0000\">Sale</h1>\
         <p>Everything <a href=\"https://shop.example/sale\">half price</a>.</p>\
         <img src=\"https://cdn.example/banner.png\" width=\"200\" height=\"50\" alt=\"Banner\">\
         <div style=\"border:2px solid #000000;padding:4px\">boxed</div>\
         <ul><li>one</li></ul></body></html>",
        400.,
    );
    assert_eq!(layout.scale, 1.);
    assert!(layout.height > 100., "{}", layout.height);
    let texts: Vec<&str> = layout
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let joined = texts.concat();
    for word in ["Sale", "Everything", "half", "price", "boxed", "one"] {
        assert!(joined.contains(word), "{word} in {texts:?}");
    }
    // The heading's colour comes through.
    assert!(layout.items.iter().any(|item| matches!(
        item,
        Item::Text { text, color, .. } if text == "Sale" && *color == Rgba { r: 255, g: 0, b: 0, a: 255 }
    )));
    // The body background.
    assert!(layout.items.iter().any(|item| matches!(
        item,
        Item::Fill { color, .. } if *color == Rgba { r: 0xff, g: 0xee, b: 0xdd, a: 255 }
    )));
    // The image: asked for, and placed at its declared size although its
    // bytes are unknown.
    assert_eq!(
        layout.images,
        vec!["https://cdn.example/banner.png".to_owned()]
    );
    let image = layout
        .items
        .iter()
        .find_map(|item| match item {
            Item::Image { src, rect, .. } if src == "https://cdn.example/banner.png" => Some(*rect),
            _ => None,
        })
        .expect("an image item");
    assert_eq!((image.width, image.height), (200., 50.));
    // The border and the bullet.
    assert!(layout.items.iter().any(|item| matches!(
        item,
        Item::Border { sides, .. } if sides.iter().all(|side| side.width == 2.)
    )));
    assert!(layout.items.iter().any(|item| matches!(
        item,
        Item::Marker {
            shape: MarkerShape::Disc,
            ..
        }
    )));
    // The link covers the words "half price" and nothing else.
    assert_eq!(layout.links.len(), 1);
    let link = &layout.links[0];
    assert_eq!(link.href, "https://shop.example/sale");
    let half = layout
        .items
        .iter()
        .find_map(|item| match item {
            Item::Text { text, rect, .. } if text == "half" => Some(*rect),
            _ => None,
        })
        .unwrap();
    let (cx, cy) = (half.x + half.width / 2., half.y + half.height / 2.);
    assert!(
        link.rects.iter().any(|r| r.contains(cx, cy)),
        "{link:?} vs {half:?}"
    );
    let everything = layout
        .items
        .iter()
        .find_map(|item| match item {
            Item::Text { text, rect, .. } if text == "Everything" => Some(*rect),
            _ => None,
        })
        .unwrap();
    assert!(
        !link
            .rects
            .iter()
            .any(|r| r.contains(everything.x + 1., everything.y + 1.))
    );
}

#[test]
fn known_image_sizes_are_used_and_wide_mail_is_shrunk_to_fit() {
    let prepared = prepare("<img src=\"cid:logo\"><p>x</p>");
    let layout = layout(
        &prepared,
        500.,
        &Fixed,
        &|src| (src == "cid:logo").then_some((120., 40.)),
        Budget::DEFAULT,
    )
    .unwrap();
    let image = layout
        .items
        .iter()
        .find_map(|item| match item {
            Item::Image { rect, .. } => Some(*rect),
            _ => None,
        })
        .unwrap();
    assert_eq!((image.width, image.height), (120., 40.));

    // A 700 px table in a 500 px column: laid out at 700, drawn at 5/7.
    let wide = lay_out("<table width=\"700\"><tr><td>wide</td></tr></table>", 500.);
    assert!((wide.scale - 500. / 700.).abs() < 0.02, "{}", wide.scale);
    // Never below the minimum.
    let huge = lay_out("<table width=\"3000\"><tr><td>huge</td></tr></table>", 500.);
    assert_eq!(huge.scale, MIN_SCALE);
}

#[test]
fn nothing_is_imported() {
    // `@import` asks the container, which returns nothing; the page still
    // lays out.
    let layout = lay_out(
        "<style>@import url(https://evil.example/a.css);</style><p>ok</p>",
        300.,
    );
    assert!(
        layout
            .items
            .iter()
            .any(|item| matches!(item, Item::Text { text, .. } if text == "ok"))
    );
}

/// The large-HTML fixture of the app's reader perf test (`big_html` in
/// `rumomail-app/tests/reader.rs`).
fn big_html(bytes: usize) -> String {
    let mut html = String::with_capacity(bytes + 4096);
    html.push_str(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>\
         body{font-family:Helvetica;margin:0}.h{color:#123}td{padding:8px}</style>\
         <script>document.title='never runs'</script></head><body>\
         <table width=\"600\" cellpadding=\"0\" cellspacing=\"0\" align=\"center\">",
    );
    let mut section = 0usize;
    while html.len() < bytes {
        section += 1;
        html.push_str(&format!(
            "<tr><td style=\"padding:12px 24px;border-bottom:1px solid #eee\">\
             <h2 class=\"h\" style=\"font-size:18px;margin:0 0 8px\">Section {section}: \
             quarterly figures</h2>\
             <p style=\"font-size:14px;line-height:21px;color:#333\">The figures for region \
             {section} are <b>attached</b>, with the notes from <i>finance</i> and the open \
             questions for the next review. Read the <a href=\"https://example.com/report/\
             {section}?utm_source=mail&amp;id={section}\">full report</a> or \
             <a href=\"javascript:alert({section})\">click here</a>.</p>\
             <img src=\"https://tracker.example.net/open.gif?m={section}\" width=\"1\" \
             height=\"1\" alt=\"\"><img src=\"https://cdn.example.net/chart-{section}.png\" \
             width=\"552\" alt=\"Chart {section}\">\
             <ul><li>Revenue up {section} percent</li><li>Costs flat</li>\
             <li><span style=\"color:#090\">Margin</span> improved</li></ul>\
             <blockquote style=\"margin:0 0 0 12px;border-left:2px solid #ccc\">\
             <p>On the previous call we agreed to revisit item {section}.</p></blockquote>\
             <table><tr><td>Q1</td><td>{section}00</td></tr><tr><td>Q2</td>\
             <td>{section}50</td></tr></table></td></tr>\n"
        ));
    }
    html.push_str("</table><iframe src=\"https://evil.example/\"></iframe></body></html>");
    html
}

/// `cargo test -p rumomail-html --release -- --ignored --nocapture timing`
#[test]
#[ignore]
fn timing_of_the_large_fixture() {
    for megabytes in [1usize, 5] {
        let html = big_html(megabytes * 1024 * 1024);
        let started = std::time::Instant::now();
        let prepared = prepare(&html);
        let prepared_at = started.elapsed();
        let laid = super::layout(&prepared, 640., &Fixed, &|_| None, Budget::DEFAULT).unwrap();
        let total = started.elapsed();
        let mut no_links = prepared.clone();
        no_links.links.clear();
        let started_plain = std::time::Instant::now();
        let _ = super::layout(&no_links, 640., &Fixed, &|_| None, Budget::DEFAULT).unwrap();
        println!("  without link lookup: {:?}", started_plain.elapsed());
        println!(
            "{megabytes} MB: prepare {prepared_at:?}, prepare+layout {total:?}, {} items, {} links, height {}",
            laid.items.len(),
            laid.links.len(),
            laid.height
        );
    }
}

#[test]
fn draw_calls_say_which_link_they_belong_to() {
    let layout = lay_out(
        "<p>See <a href=\"https://a.example\" style=\"color:#00f\">the <b>offer</b></a> now.</p>\
         <a href=https://b.example><img src=\"cid:banner\" width=\"300\" height=\"80\"></a>\
         <p><a href=\"https://c.example\" style=color:red>plain style</a></p>",
        400.,
    );
    let link_of = |word: &str| {
        layout.items.iter().find_map(|item| match item {
            Item::Text { text, link, .. } if text == word => Some(*link),
            _ => None,
        })
    };
    assert_eq!(link_of("See"), Some(None));
    assert_eq!(link_of("the"), Some(Some(0)));
    assert_eq!(
        link_of("offer"),
        Some(Some(0)),
        "inherited by nested elements"
    );
    assert_eq!(link_of("now."), Some(None));
    assert_eq!(link_of("plain"), Some(Some(2)));
    // The link's own colour still applies (the marker is not a colour).
    assert!(layout.items.iter().any(|item| matches!(
        item,
        Item::Text { text, color, .. } if text == "the" && *color == Rgba { r: 0, g: 0, b: 255, a: 255 }
    )));
    assert!(layout.items.iter().any(|item| matches!(
        item,
        Item::Text { text, color, .. } if text == "plain" && color.r == 255 && color.g == 0
    )));
    // The image inside link 1, under its own src (marker removed).
    let image = layout
        .items
        .iter()
        .find_map(|item| match item {
            Item::Image {
                src, link, rect, ..
            } => Some((src.clone(), *link, *rect)),
            _ => None,
        })
        .unwrap();
    assert_eq!((image.0.as_str(), image.1), ("cid:banner", Some(1)));
    assert_eq!(layout.images, vec!["cid:banner".to_owned()]);
    let hrefs: Vec<&str> = layout.links.iter().map(|l| l.href.as_str()).collect();
    assert_eq!(
        hrefs,
        [
            "https://a.example",
            "https://b.example",
            "https://c.example"
        ]
    );
    // One box for "the offer" (one line), the image's box for the banner.
    assert_eq!(layout.links[0].rects.len(), 1);
    assert_eq!(layout.links[1].rects, vec![image.2]);
}

/// Print the fills and text positions of `RUMOMAIL_HTML_DUMP` laid out at
/// 900 px (by hand: `cargo test -p rumomail-html dump -- --ignored --nocapture`).
#[test]
#[ignore = "a debugging aid"]
fn dump() {
    let Ok(path) =
        std::env::var("RUMOMAIL_HTML_DUMP").or_else(|_| std::env::var("ROMAIL_HTML_DUMP"))
    else {
        return;
    };
    let html = std::fs::read_to_string(path).unwrap();
    let prepared = prepare(&html);
    let laid = super::layout(&prepared, 900., &Fixed, &|_| None, Budget::DEFAULT).unwrap();
    for item in laid.items.iter().take(60) {
        match item {
            Item::Fill { rect, color, .. } => eprintln!("fill {rect:?} {color:?}"),
            Item::Text { rect, text, .. } => eprintln!(
                "text {:?} {:.0},{:.0} {:.0}",
                text, rect.x, rect.y, rect.width
            ),
            Item::Image { rect, src, .. } => eprintln!("img {rect:?} {src}"),
            _ => {}
        }
    }
}

/// litehtml gives all the spare width of a row of one-word cells to the
/// last cell; such rows get equal widths (`cells`), so a navigation bar
/// is spread out as in a browser.
#[test]
fn rows_of_one_word_cells_are_spread_out() {
    let nav = "<table width=\"600\"><tr>\
         <td align=\"center\"><a href=\"https://s.example/men\">MEN</a></td>\
         <td align=\"center\"><a href=\"https://s.example/women\">WOMEN</a></td>\
         <td align=\"center\"><a href=\"https://s.example/kids\">KIDS</a></td>\
         <td align=\"center\"><a href=\"https://s.example/gear\">GEAR</a></td>\
         </tr></table>";
    let prepared = prepare(nav);
    let laid = super::layout(&prepared, 600., &Fixed, &|_| None, Budget::DEFAULT).unwrap();
    let mut lefts: Vec<(f32, f32)> = laid
        .links
        .iter()
        .map(|link| (link.rects[0].x, link.rects[0].right()))
        .collect();
    lefts.sort_by(|a, b| a.0.total_cmp(&b.0));
    assert_eq!(lefts.len(), 4);
    for pair in lefts.windows(2) {
        assert!(
            pair[1].0 - pair[0].1 > 60.,
            "links touch or bunch: {lefts:?}"
        );
    }
    // Each centred in a quarter of the table.
    for (index, (left, right)) in lefts.iter().enumerate() {
        let centre = (left + right) / 2.;
        let expected = 150. * index as f32 + 75. + 8.;
        assert!(
            (centre - expected).abs() < 6.,
            "{index}: {centre} vs {expected}"
        );
    }

    // Left alone: a table as wide as its content, a row with a width or a
    // span, cells of several words.
    for html in [
        "<table><tr><td>A</td><td>B</td></tr></table>",
        "<table width=\"100%\"><tr><td width=\"20%\">A</td><td>B</td></tr></table>",
        "<table width=\"100%\"><tr><td colspan=\"2\">A</td><td>B</td></tr></table>",
        "<table width=\"100%\"><tr><td>Two words</td><td>B</td></tr></table>",
        "<table width=\"100%\"><tr><td>A</td></tr></table>",
    ] {
        assert_eq!(crate::cells::spread_cells(html), html);
    }
    assert_eq!(
        crate::cells::spread_cells(
            "<table style=\"width:100%\"><tr><td><img src=a></td><TD>&nbsp;B&nbsp;</TD>\
             <td>C</td></tr></table>"
        ),
        "<table style=\"width:100%\"><tr><td width=\"33.333%\"><img src=a></td>\
         <TD width=\"33.333%\">&nbsp;B&nbsp;</TD><td width=\"33.333%\">C</td></tr></table>"
    );
}

/// The gap between the "Ref" and "123" cells of a one-row table.
fn cell_gap(table_attrs: &str) -> f32 {
    let layout = lay_out(
        &format!("<table {table_attrs}><tr><td>Ref</td><td>123</td></tr></table>"),
        400.,
    );
    let rect = |word: &str| {
        layout
            .items
            .iter()
            .find_map(|item| match item {
                Item::Text { text, rect, .. } if text == word => Some(*rect),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{word} drawn"))
    };
    let (left, right) = (rect("Ref"), rect("123"));
    right.x - (left.x + left.width)
}

#[test]
fn table_cells_are_spaced_like_a_browser_unless_the_mail_says_otherwise() {
    // Unstyled: 2 px spacing and 1 px padding each side, as in browsers.
    let plain = cell_gap("");
    assert!((plain - 4.).abs() < 0.5, "{plain}");
    // The usual mail markup keeps its cells tight.
    let tight = cell_gap("cellspacing=\"0\" cellpadding=\"0\"");
    assert!(tight.abs() < 0.5, "{tight}");
    let styled = cell_gap("style=\"border-collapse:collapse\" cellpadding=\"0\"");
    assert!(styled.abs() < 0.5, "{styled}");
    // cellpadding is applied (it was dropped before): 6 px each side.
    let padded = cell_gap("cellspacing=\"0\" cellpadding=\"6\"");
    assert!((padded - 12.).abs() < 0.5, "{padded}");
    // The mail's own CSS beats the attribute, as in a browser.
    let layout = lay_out(
        "<style>td{padding:5px}</style><table cellspacing=\"0\" cellpadding=\"0\">\
         <tr><td>Ref</td><td>123</td></tr></table>",
        400.,
    );
    let x = |word: &str| {
        layout
            .items
            .iter()
            .find_map(|item| match item {
                Item::Text { text, rect, .. } if text == word => Some(*rect),
                _ => None,
            })
            .unwrap()
    };
    let gap = x("123").x - (x("Ref").x + x("Ref").width);
    assert!((gap - 10.).abs() < 0.5, "{gap}");
}

// ---------------------------------------------------------------------------
// Dark pages
// ---------------------------------------------------------------------------

mod dark_pages {
    use super::*;
    use crate::dark::{self, Backdrops, Hsl, Palette, Under, contrast, luminance};

    /// The app's dark reader: its card and its text.
    const PALETTE: Palette = Palette {
        surface: rgb(0x21, 0x21, 0x23),
        text: rgb(0xec, 0xec, 0xee),
    };

    const fn rgb(r: u8, g: u8, b: u8) -> Rgba {
        Rgba { r, g, b, a: 255 }
    }

    fn hex(value: u32) -> Rgba {
        rgb((value >> 16) as u8, (value >> 8) as u8, value as u8)
    }

    fn texts(layout: &Layout) -> Vec<(String, Rgba)> {
        layout
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Text { text, color, .. } => Some((text.clone(), *color)),
                _ => None,
            })
            .collect()
    }

    fn text_color(layout: &Layout, word: &str) -> Rgba {
        texts(layout)
            .into_iter()
            .find(|(text, _)| text.trim() == word)
            .unwrap_or_else(|| panic!("no text {word:?}"))
            .1
    }

    /// The colour under each text item of `layout` (the page where nothing
    /// is), with its text.
    fn text_on(layout: &Layout, page: Rgba) -> Vec<(String, Rgba, Rgba)> {
        let index = Backdrops::new(layout);
        layout
            .items
            .iter()
            .enumerate()
            .filter_map(|(at, item)| {
                let Item::Text {
                    rect, text, color, ..
                } = item
                else {
                    return None;
                };
                if text.trim().is_empty() {
                    return None;
                }
                let point = (rect.x + rect.width / 2., rect.y + rect.height / 2.);
                let under = match index.under(at, point) {
                    Under::Color(color) if color == dark::CANVAS => page,
                    Under::Color(color) => color,
                    Under::Image => return None,
                };
                Some((text.clone(), *color, under))
            })
            .collect()
    }

    #[test]
    fn white_becomes_the_surface_and_black_text_becomes_light() {
        let laid = lay_out(
            r#"<body style="background:#ffffff;color:#000000"><p>Hello</p>
               <div style="background:#fff">World</div></body>"#,
            600.,
        );
        let dark = dark::darken(&laid, &PALETTE);
        assert!(!dark.already_dark);
        assert_eq!(dark.page, PALETTE.surface);
        for item in &dark.layout.items {
            if let Item::Fill { color, .. } = item {
                assert_eq!(*color, PALETTE.surface, "white fills become the surface");
            }
        }
        // Black on white becomes the app's own text colour on the surface.
        let hello = text_color(&dark.layout, "Hello");
        assert!(luminance(hello) > 0.7, "{hello:?}");
        assert!(contrast(hello, PALETTE.surface) >= contrast(PALETTE.text, PALETTE.surface) - 0.2);
        // The original is untouched.
        assert_eq!(text_color(&laid, "Hello"), rgb(0, 0, 0));
    }

    #[test]
    fn grey_text_stays_readable_and_quieter_than_black() {
        let laid = lay_out(
            r#"<p style="color:#000">Black</p><p style="color:#808080">Grey</p>
               <p style="color:#999999">Faint</p><p style="color:#bbbbbb">Fainter</p>"#,
            600.,
        );
        let dark = dark::darken(&laid, &PALETTE);
        let black = text_color(&dark.layout, "Black");
        let grey = text_color(&dark.layout, "Grey");
        let faint = text_color(&dark.layout, "Faint");
        let fainter = text_color(&dark.layout, "Fainter");
        for color in [black, grey, faint, fainter] {
            assert!(contrast(color, PALETTE.surface) >= 4.5, "{color:?}");
            assert!(luminance(color) > luminance(PALETTE.surface));
        }
        // The sender's hierarchy survives: grey is quieter than black.
        assert!(luminance(grey) < luminance(black));
        assert!(luminance(faint) <= luminance(grey));
    }

    #[test]
    fn brand_colours_keep_their_hue() {
        let laid = lay_out(
            r#"<div style="background:#7b3fe4;color:#fff;padding:8px">LOGIN</div>
               <div style="background:#ff6a13;padding:8px;color:#fff">Orange</div>
               <p><a href="https://a.example" style="color:#1a73e8">Link</a>
                  <span style="color:#c62828">Red</span></p>"#,
            600.,
        );
        let dark = dark::darken(&laid, &PALETTE);
        let fills: Vec<(Rgba, Rgba)> = laid
            .items
            .iter()
            .zip(&dark.layout.items)
            .filter_map(|pair| match pair {
                (Item::Fill { color: a, .. }, Item::Fill { color: b, .. }) => Some((*a, *b)),
                _ => None,
            })
            .collect();
        for (before, after) in &fills {
            let (a, b) = (Hsl::of(*before), Hsl::of(*after));
            assert!((a.h - b.h).abs() < 4., "{before:?} -> {after:?}");
            // Modest darkening only.
            assert!(
                b.l <= a.l + 0.001 && b.l >= a.l * 0.75,
                "{before:?} -> {after:?}"
            );
        }
        assert_eq!(fills.len(), 2);
        // Coloured text keeps its hue and is lifted to AA.
        for (word, original) in [("Link", hex(0x1a73e8)), ("Red", hex(0xc62828))] {
            let mapped = text_color(&dark.layout, word);
            assert!(
                (Hsl::of(mapped).h - Hsl::of(original).h).abs() < 6.,
                "{word}"
            );
            assert!(
                contrast(mapped, PALETTE.surface) >= 4.5,
                "{word}: {mapped:?}"
            );
        }
    }

    /// Colours seen in real mail, each as text over its background.
    const SAMPLES: &[(u32, u32)] = &[
        (0x000000, 0xffffff),
        (0x333333, 0xffffff),
        (0x666666, 0xffffff),
        (0x999999, 0xffffff),
        (0x1a73e8, 0xffffff),
        (0x0b6e4f, 0xffffff),
        (0xc2185b, 0xffffff),
        (0x2e7d32, 0xffffff),
        (0x7b3fe4, 0xffffff),
        (0x222222, 0xf4f4f4),
        (0x5c4a12, 0xfdf8ea),
        (0x7a5d00, 0xfff7d6),
        (0x1a73e8, 0xe8f0fe),
        (0xffffff, 0x7b3fe4),
        (0xffffff, 0x16a34a),
        (0x111111, 0xffd400),
        (0xdbeafe, 0x1e3a8a),
        (0xffffff, 0x1b1b1f),
        (0x4b5563, 0xffffff),
        (0x8898aa, 0xffffff),
        (0x525f7f, 0xf6f9fc),
        (0xffffff, 0xff6a13),
        (0x000000, 0xf2f2f2),
        (0x2563eb, 0xffffff),
    ];

    #[test]
    fn text_meets_aa_over_its_mapped_background() {
        let mut html = String::new();
        for (n, (fg, bg)) in SAMPLES.iter().enumerate() {
            html.push_str(&format!(
                "<div style=\"background:#{bg:06x};padding:6px\">\
                 <span style=\"color:#{fg:06x}\">sample{n}</span></div>"
            ));
        }
        let laid = lay_out(&html, 600.);
        let dark = dark::darken(&laid, &PALETTE);
        let found = text_on(&dark.layout, dark.page);
        assert_eq!(found.len(), SAMPLES.len());
        for ((text, color, under), (fg, bg)) in found.into_iter().zip(SAMPLES) {
            // AA, or better than the sender managed (white on a bright
            // green button is below AA in the original too).
            let sender = contrast(hex(*fg), hex(*bg));
            let ratio = contrast(color, under);
            assert!(
                ratio >= 4.5_f32.min(sender + 0.3),
                "{text}: {color:?} on {under:?} is {ratio:.2} (sender {sender:.2})"
            );
        }
    }

    #[test]
    fn an_already_dark_mail_is_left_alone() {
        let html = r#"<html><head><meta name="color-scheme" content="dark"></head>
            <body style="background:#0f1115;color:#e6e6e6;margin:0">
            <div style="background:#181b22;padding:20px">
            <h1 style="color:#fff">What shipped</h1><p>Offline mode and a faster index.
            <a href="https://n.example" style="color:#7aa2ff">Notes</a></p>
            <div style="background:#4f7cff;color:#fff;padding:8px">Open</div>
            </div></body></html>"#;
        let laid = lay_out(html, 600.);
        assert!(dark::is_dark(&laid));
        let dark = dark::darken(&laid, &PALETTE);
        assert!(dark.already_dark);
        assert_eq!(dark.layout.items, laid.items);
        // A light mail is not.
        assert!(!dark::is_dark(&lay_out("<p>Plain light mail</p>", 600.)));
    }

    #[test]
    fn images_are_not_colour_transformed() {
        let laid = layout(
            &prepare(
                r#"<body style="background:#fff"><img src="cid:logo" width="120" height="40">
                   <div style="background:url(cid:bg);height:40px">Overlay</div></body>"#,
            ),
            600.,
            &Fixed,
            &|_| Some((120., 40.)),
            Budget::DEFAULT,
        )
        .unwrap();
        let dark = dark::darken(&laid, &PALETTE);
        let images = |layout: &Layout| -> Vec<Item> {
            layout
                .items
                .iter()
                .filter(|item| matches!(item, Item::Image { .. }))
                .cloned()
                .collect()
        };
        assert!(!images(&laid).is_empty());
        assert_eq!(images(&laid), images(&dark.layout));
        // Text over a picture keeps the sender's colour.
        assert_eq!(
            text_color(&dark.layout, "Overlay"),
            text_color(&laid, "Overlay")
        );
    }

    #[test]
    fn text_meant_to_be_invisible_stays_invisible() {
        let laid = lay_out(
            r#"<body style="background:#fff"><span style="color:#ffffff">preheader</span>
               <p>Body</p></body>"#,
            600.,
        );
        let dark = dark::darken(&laid, &PALETTE);
        assert_eq!(text_color(&dark.layout, "preheader"), PALETTE.surface);
    }

    #[test]
    fn darkening_is_deterministic() {
        let html = (0..40)
            .map(|n| format!("<p style=\"color:#{:06x}\">line {n}</p>", n * 0x050403))
            .collect::<String>();
        let laid = lay_out(&html, 600.);
        let a = dark::darken(&laid, &PALETTE);
        let b = dark::darken(&laid, &PALETTE);
        assert_eq!(a.layout.items, b.layout.items);
        assert_eq!(a.page, b.page);
    }

    #[test]
    fn dark_logos_on_transparency_want_a_plate() {
        let (w, h) = (40u32, 20u32);
        let mut logo = vec![0u8; (w * h * 4) as usize];
        let mut white_logo = logo.clone();
        for y in 6..14 {
            for x in 4..36 {
                let at = ((y * w + x) * 4) as usize;
                logo[at..at + 4].copy_from_slice(&[12, 10, 10, 255]);
                white_logo[at..at + 4].copy_from_slice(&[250, 250, 250, 255]);
            }
        }
        assert!(dark::wants_plate(&logo, w, h));
        assert!(!dark::wants_plate(&white_logo, w, h));
        // A photo (opaque, mixed tones) does not.
        let photo: Vec<u8> = (0..w * h)
            .flat_map(|n| [(n % 255) as u8, 120, (255 - n % 255) as u8, 255])
            .collect();
        assert!(!dark::wants_plate(&photo, w, h));
        assert!(dark::is_opaque(&photo));
        assert!(!dark::is_opaque(&logo));
        // Even a black opaque square does not: nothing would vanish.
        assert!(!dark::wants_plate(
            &[0, 0, 0, 255].repeat((w * h) as usize),
            w,
            h
        ));
    }

    /// A receipt like the one in the user's screenshot: a dark header
    /// block, a white body with black text, a bordered table, a purple
    /// button and grey small print.
    const RECEIPT: &str = r##"<html><body style="margin:0;background:#ffffff;color:#000000">
        <table width="600" cellpadding="0" cellspacing="0">
        <tr><td bgcolor="#1b1b1f" style="padding:28px;color:#ffffff;font-size:22px">brightvest</td></tr>
        <tr><td style="padding:24px;font-size:26px;color:#000000">Executed</td></tr>
        <tr><td style="padding:16px">
          <table width="100%" cellpadding="10" cellspacing="0" style="border:1px solid #d0d0d0;border-collapse:collapse">
          <tr style="background:#f2f2f2"><th align="left">Item</th><th align="right">Value</th></tr>
          <tr><td style="border-bottom:1px solid #e6e6e6">Shares</td><td align="right">12.0451</td></tr>
          </table></td></tr>
        <tr><td align="center" style="padding:24px"><a href="https://b.example/login"
          style="display:inline-block;background:#7b3fe4;color:#ffffff;padding:14px 48px;border-radius:24px">LOGIN</a></td></tr>
        <tr><td style="padding:16px;font-size:12px;color:#6b6b6b">Capital at risk.</td></tr>
        </table></body></html>"##;

    #[test]
    fn a_receipt_is_painted_dark_and_keeps_its_design() {
        let laid = lay_out(RECEIPT, 640.);
        let dark = dark::darken(&laid, &PALETTE);
        assert!(!dark.already_dark);
        let fill_of = |layout: &Layout, original: Rgba| -> Rgba {
            let at = laid
                .items
                .iter()
                .position(|item| matches!(item, Item::Fill { color, .. } if *color == original))
                .unwrap_or_else(|| panic!("no fill {original:?}"));
            match &layout.items[at] {
                Item::Fill { color, .. } => *color,
                _ => unreachable!(),
            }
        };
        // The white body is the app's surface.
        assert_eq!(fill_of(&dark.layout, hex(0xffffff)), PALETTE.surface);
        assert_eq!(dark.page, PALETTE.surface);
        // The dark header block stays dark (and darker than the page).
        let header = fill_of(&dark.layout, hex(0x1b1b1f));
        let near = |a: u8, b: u8| a.abs_diff(b) <= 3;
        let original = hex(0x1b1b1f);
        assert!(
            near(header.r, original.r) && near(header.g, original.g) && near(header.b, original.b),
            "{header:?}"
        );
        assert!(luminance(header) < luminance(PALETTE.surface));
        // The table's header row is a step above the page, not white.
        let row = fill_of(&dark.layout, hex(0xf2f2f2));
        assert!(luminance(row) > luminance(PALETTE.surface) && luminance(row) < 0.06);
        // The purple button is still purple, modestly darkened.
        let button = fill_of(&dark.layout, hex(0x7b3fe4));
        let (before, after) = (Hsl::of(hex(0x7b3fe4)), Hsl::of(button));
        assert!((before.h - after.h).abs() < 4.);
        assert!(after.l >= before.l * 0.75 && after.s > 0.5);
        // Its label reads on it; the body text reads on the page.
        let login = text_color(&dark.layout, "LOGIN");
        assert!(contrast(login, button) >= 4.5, "{login:?} on {button:?}");
        for word in ["Executed", "Shares", "Item", "Capital"] {
            let color = text_color(&dark.layout, word);
            assert!(contrast(color, PALETTE.surface) >= 4.5, "{word}");
            assert!(luminance(color) > luminance(PALETTE.surface), "{word}");
        }
        let white_on_header = text_color(&dark.layout, "brightvest");
        assert!(contrast(white_on_header, header) >= 7.);
        // Borders are adapted and stay subtle.
        let mut borders = 0;
        for item in &dark.layout.items {
            if let Item::Border { sides, .. } = item {
                for side in sides.iter().filter(|side| side.width > 0.) {
                    borders += 1;
                    let ratio = contrast(side.color, PALETTE.surface);
                    assert!((1.05..=3.01).contains(&ratio), "{side:?}: {ratio}");
                }
            }
        }
        assert!(borders > 0);
        // Fast: a page of this size maps in well under a millisecond, and
        // a big one stays cheap.
        let big = lay_out(&RECEIPT.repeat(60), 640.);
        let started = std::time::Instant::now();
        let _ = dark::darken(&big, &PALETTE);
        assert!(started.elapsed() < std::time::Duration::from_millis(200));
    }
}

/// Tables nested `depth` deep, each in the only cell of the one above, with
/// what `cell` adds to every cell (before the nested table).
fn nested_tables(depth: usize, table: &str, cell: &str) -> String {
    let mut html = String::from("<html><body>");
    for _ in 0..depth {
        html.push_str(&format!("<table{table}><tr><td>{cell}"));
    }
    html.push_str("The innermost words of the mail.");
    for _ in 0..depth {
        html.push_str("</td></tr></table>");
    }
    html.push_str("</body></html>");
    html
}

/// A mail whose layout would take hours: tables nested 16 deep (under
/// [`MAX_TABLE_DEPTH`], so it is really laid out), each cell with a float
/// and inline content before the next table, as in the stack sampled from
/// the hang (table / block / inline context / float, about 3.6x per level).
fn pathological_mail() -> Prepared {
    prepare(&nested_tables(
        16,
        "",
        "<div style=\"float:left\">a</div>word <span>w</span> ",
    ))
}

/// A newsletter's shape: a 600 px centred table holding header, story and
/// footer tables, nested 8 deep in places, with floats and images.
fn newsletter() -> Prepared {
    let story = |n: usize| {
        format!(
            "<table width=\"100%\" cellpadding=\"0\"><tr><td>\
             <table align=\"left\" width=\"200\"><tr><td><img src=\"https://cdn.example/{n}.png\" width=\"200\" height=\"120\"></td></tr></table>\
             <table width=\"100%\"><tr><td><h2>Story {n}</h2><p>Words <a href=\"https://news.example/{n}\">read more</a>.</p>\
             <table><tr><td><table><tr><td><table><tr><td><table><tr><td>Deep {n}</td></tr></table></td></tr></table></td></tr></table></td></tr></table>\
             </td></tr></table></td></tr></table>"
        )
    };
    let stories: String = (0..6).map(story).collect();
    prepare(&format!(
        "<html><body style=\"background:#eeeeee\"><table width=\"100%\"><tr><td align=\"center\">\
         <table width=\"600\" style=\"background:#ffffff\"><tr><td>{stories}</td></tr></table>\
         </td></tr></table></body></html>"
    ))
}

/// Tests that time layouts or hold the engine on purpose run one at a time
/// (the engine is process-wide: two of them in parallel would wait for
/// each other).
fn timing() -> std::sync::MutexGuard<'static, ()> {
    static TIMING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TIMING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn budget(run_ms: u64) -> Budget {
    Budget {
        run: Duration::from_millis(run_ms),
        ..Budget::DEFAULT
    }
}

#[test]
fn table_depth_counts_nested_tables_only() {
    assert_eq!(table_depth("<p>no tables</p>"), 0);
    assert_eq!(table_depth(&nested_tables(3, "", "")), 3);
    assert_eq!(
        table_depth("<TABLE><tr><td><Table\nwidth=1><tr><td></TABLE></table>"),
        2
    );
    // Siblings are not nesting; other tags that start with "table" do not count.
    assert_eq!(
        table_depth("<table></table><table><tr><td><tablex><table-ish></td></table>"),
        1
    );
    // Unclosed tables count as nested; stray closing tags do not go below 0.
    assert_eq!(table_depth("</table></table><table><table>"), 2);
    // Ends inside a tag.
    assert_eq!(table_depth("<table><tab"), 1);
    assert_eq!(table_depth("<"), 0);
    assert_eq!(table_depth("<table"), 1);
}

#[test]
fn a_pathological_mail_times_out_within_its_deadline() {
    let _timing = timing();
    let prepared = pathological_mail();
    let started = Instant::now();
    let result = layout(&prepared, 600., &Fixed, &|_| None, budget(300));
    let elapsed = started.elapsed();
    assert!(
        matches!(result, Err(Error::TimedOut(_))),
        "{:?}",
        result.map(|_| ())
    );
    assert!(result.unwrap_err().is_too_slow());
    assert!(elapsed < Duration::from_millis(300 + 250), "{elapsed:?}");
    // The deadline was this layout's only: the next one on this thread runs
    // to the end.
    let laid = layout(&newsletter(), 600., &Fixed, &|_| None, Budget::DEFAULT).unwrap();
    assert!(laid.height > 100.);
}

#[test]
fn mail_nested_too_deep_is_not_tried() {
    let _timing = timing();
    let prepared = prepare(&nested_tables(MAX_TABLE_DEPTH + 4, "", ""));
    let started = Instant::now();
    let result = layout(&prepared, 600., &Fixed, &|_| None, Budget::DEFAULT);
    assert!(
        matches!(result, Err(Error::TooDeep(depth)) if depth == MAX_TABLE_DEPTH + 4),
        "{:?}",
        result.map(|_| ())
    );
    assert!(started.elapsed() < Duration::from_millis(100));
    // At the limit it is tried (and, plain tables, stopped by the deadline).
    let at_limit = prepare(&nested_tables(MAX_TABLE_DEPTH, "", ""));
    assert!(matches!(
        layout(&at_limit, 600., &Fixed, &|_| None, budget(100)),
        Err(Error::TimedOut(_))
    ));
}

#[test]
fn a_newsletter_lays_out_well_within_its_budget() {
    let _timing = timing();
    let prepared = newsletter();
    assert_eq!(table_depth(&prepared.html), 8);
    let started = Instant::now();
    let laid = layout(&prepared, 600., &Fixed, &|_| None, Budget::DEFAULT).unwrap();
    // Milliseconds alone; generous for a loaded test machine.
    assert!(
        started.elapsed() < Duration::from_millis(1_500),
        "{:?}",
        started.elapsed()
    );
    assert!(laid.height > 600., "{}", laid.height);
    assert_eq!(laid.links.len(), 6);
    let texts: String = laid
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(texts.contains("Deep") && texts.contains("Story"), "{texts}");
}

#[test]
fn a_layout_started_while_a_pathological_one_runs_completes_promptly() {
    let _timing = timing();
    let slow = std::thread::spawn(|| {
        let prepared = pathological_mail();
        layout(&prepared, 600., &Fixed, &|_| None, budget(800)).map(|_| ())
    });
    // Let the slow one take the engine first.
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    let laid = layout(&newsletter(), 600., &Fixed, &|_| None, Budget::DEFAULT);
    let elapsed = started.elapsed();
    assert!(laid.is_ok(), "{:?}", laid.map(|_| ()));
    // It waited for the slow one's deadline at most, not for its layout.
    assert!(elapsed < Duration::from_millis(800 + 500), "{elapsed:?}");
    assert!(matches!(slow.join().unwrap(), Err(Error::TimedOut(_))));
}

#[test]
fn a_yielding_layout_gives_way_to_one_that_does_not_at_once() {
    let _timing = timing();
    let background = std::thread::spawn(|| {
        let prepared = pathological_mail();
        let started = Instant::now();
        let result = layout(
            &prepared,
            600.,
            &Fixed,
            &|_| None,
            Budget {
                yields: true,
                ..budget(5_000)
            },
        )
        .map(|_| ());
        (result, started.elapsed())
    });
    // Let the background one take the engine first.
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    let laid = layout(&newsletter(), 600., &Fixed, &|_| None, Budget::DEFAULT);
    let elapsed = started.elapsed();
    assert!(laid.is_ok(), "{:?}", laid.map(|_| ()));
    // Not its five seconds: it stopped as soon as this one waited.
    assert!(elapsed < Duration::from_millis(300), "{elapsed:?}");
    let (result, ran) = background.join().unwrap();
    assert!(matches!(result, Err(Error::GaveWay)), "{result:?}");
    assert!(!result.unwrap_err().is_too_slow());
    assert!(ran < Duration::from_secs(1), "{ran:?}");

    // Nothing waiting: a yielding layout runs to the end.
    let laid = layout(
        &newsletter(),
        600.,
        &Fixed,
        &|_| None,
        Budget {
            yields: true,
            ..Budget::DEFAULT
        },
    );
    assert!(laid.is_ok(), "{:?}", laid.map(|_| ()));
    // And its deadline still counts.
    let slow = layout(
        &pathological_mail(),
        600.,
        &Fixed,
        &|_| None,
        Budget {
            yields: true,
            ..budget(200)
        },
    );
    assert!(
        matches!(slow, Err(Error::TimedOut(_))),
        "{:?}",
        slow.map(|_| ())
    );
}

#[test]
fn waiting_for_the_engine_is_bounded() {
    let _timing = timing();
    let slow = std::thread::spawn(|| {
        let prepared = pathological_mail();
        layout(&prepared, 600., &Fixed, &|_| None, budget(1_000)).map(|_| ())
    });
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    let result = layout(
        &newsletter(),
        600.,
        &Fixed,
        &|_| None,
        Budget {
            wait: Duration::from_millis(150),
            ..Budget::DEFAULT
        },
    );
    assert!(
        matches!(result, Err(Error::Busy)),
        "{:?}",
        result.map(|_| ())
    );
    assert!(!result.unwrap_err().is_too_slow());
    assert!(started.elapsed() < Duration::from_millis(600));
    assert!(matches!(slow.join().unwrap(), Err(Error::TimedOut(_))));
}

/// How layout time grows with table nesting, per shape (run with
/// `--ignored --nocapture`; the numbers behind [`MAX_TABLE_DEPTH`]).
#[test]
#[ignore]
fn growth_of_nested_tables() {
    let _timing = timing();
    let shapes = [
        ("tables", "", ""),
        ("100% wide", " width=\"100%\"", ""),
        ("align=left", " align=\"left\"", ""),
        ("float in cell", "", "<div style=\"float:left\">a</div>"),
        ("inline in cell", "", "word <span>w</span> "),
        (
            "float+inline",
            "",
            "<div style=\"float:left\">a</div>word <span>w</span> ",
        ),
        ("50% sibling", " width=\"100%\"", "x</td><td>"),
    ];
    let unlimited = Budget {
        max_depth: None,
        ..budget(2_000)
    };
    for (name, table, cell) in shapes {
        let mut line = format!("{name:16}");
        for depth in 1..=30 {
            let prepared = prepare(&nested_tables(depth, table, cell));
            let started = Instant::now();
            let result = layout(&prepared, 600., &Fixed, &|_| None, unlimited);
            let ms = started.elapsed().as_secs_f64() * 1000.;
            line.push_str(&format!(" {depth}:{ms:.1}"));
            if result.is_err() {
                line.push_str(" (stopped)");
                break;
            }
        }
        eprintln!("{line}");
    }
}

/// The shape of a sign-in mail: a table as wide as its content allows,
/// with the link printed in full.
#[test]
fn a_link_printed_in_full_wraps_instead_of_widening_the_mail() {
    let url = format!(
        "https://app.example/verify/{}?a=1&b=2&next=%2Fhome",
        "Qa1vw%2Bq6RCzINaItXt0Kxq34suwnhIpSvdRicnAl8z9k".repeat(8)
    );
    let shown = url.replace('&', "&amp;");
    let html = format!(
        "<table width=\"100%\"><tr><td align=\"center\">\
         <table style=\"max-width:600px\"><tr><td><p>Please confirm this was you.</p>\
         <p>Paste this link:<br><a href=\"{shown}\">{shown}</a></p></td></tr></table>\
         </td></tr></table>"
    );
    let layout = lay_out(&html, 500.);
    assert_eq!(layout.scale, 1.);
    let mut copied = String::new();
    let mut lines: Vec<f32> = Vec::new();
    let mut continued = false;
    for item in &layout.items {
        let Item::Text {
            rect,
            text,
            link,
            continues,
            ..
        } = item
        else {
            continue;
        };
        assert!(rect.right() <= 500.5, "{text:?} at {rect:?}");
        assert!(!text.contains(crate::words::CONTINUES));
        if link.is_some() {
            copied.push_str(text);
            if lines.last() != Some(&rect.y) {
                assert!(lines.is_empty() || continued);
                lines.push(rect.y);
            }
            continued = *continues;
        }
    }
    assert_eq!(copied, url);
    assert!(!continued);
    assert!(lines.len() > 3, "{lines:?}");
    // Still one link, with its real target and a box per line.
    assert_eq!(layout.links.len(), 1);
    assert_eq!(layout.links[0].href, url);
    assert_eq!(layout.links[0].rects.len(), lines.len());
}

#[test]
fn only_very_long_words_are_cut() {
    use crate::words::break_long_words;
    let long = "x".repeat(60);
    for same in [
        "<p>Donaudampfschifffahrtsgesellschaft someone.long@mail.example</p>".to_owned(),
        // One character each, however they are written.
        format!("<p>{}</p>", "&nbsp;".repeat(30)),
        // Not text, or not letters that stand alone.
        format!("<a href=\"https://a.example/{long}\">x</a><!-- {long} -->"),
        format!("<style>.{long}{{color:red}}</style>"),
        format!("<p>{}</p>", "\u{633}\u{644}\u{627}\u{645}".repeat(20)),
    ] {
        assert_eq!(break_long_words(&same), same);
    }
    let cut = break_long_words(&format!("<b>{long}</b> &amp;{long}&#x27;"));
    assert!(cut.contains("<wbr>"));
    assert_eq!(
        cut.replace(&format!("{}<wbr>", crate::words::CONTINUES), ""),
        format!("<b>{long}</b> &amp;{long}&#x27;")
    );
}
