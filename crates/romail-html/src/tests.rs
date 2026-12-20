use super::*;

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
    layout(&prepare(html), width, &Fixed, &|_| None).unwrap()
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
    let layout = layout(&prepared, 500., &Fixed, &|src| {
        (src == "cid:logo").then_some((120., 40.))
    })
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
/// `romail-app/tests/reader.rs`).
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

/// `cargo test -p romail-html --release -- --ignored --nocapture timing`
#[test]
#[ignore]
fn timing_of_the_large_fixture() {
    for megabytes in [1usize, 5] {
        let html = big_html(megabytes * 1024 * 1024);
        let started = std::time::Instant::now();
        let prepared = prepare(&html);
        let prepared_at = started.elapsed();
        let laid = super::layout(&prepared, 640., &Fixed, &|_| None).unwrap();
        let total = started.elapsed();
        let mut no_links = prepared.clone();
        no_links.links.clear();
        let started_plain = std::time::Instant::now();
        let _ = super::layout(&no_links, 640., &Fixed, &|_| None).unwrap();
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

/// Print the fills and text positions of `ROMAIL_HTML_DUMP` laid out at
/// 900 px (by hand: `cargo test -p romail-html dump -- --ignored --nocapture`).
#[test]
#[ignore = "a debugging aid"]
fn dump() {
    let Ok(path) = std::env::var("ROMAIL_HTML_DUMP") else {
        return;
    };
    let html = std::fs::read_to_string(path).unwrap();
    let prepared = prepare(&html);
    let laid = super::layout(&prepared, 900., &Fixed, &|_| None).unwrap();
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
    let laid = super::layout(&prepared, 600., &Fixed, &|_| None).unwrap();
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
