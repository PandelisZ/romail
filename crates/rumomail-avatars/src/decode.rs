//! Bounded decoding of untrusted image bytes into BGRA.
//!
//! Shared contract: the reader (owner reader, audit R7: inline `cid:`
//! images in mail) uses [`decode_bounded`] too, so one hardened decoder
//! handles every image that comes from mail or the network.
//!
//! * Formats: PNG, JPEG, GIF (first frame), WebP, ICO, BMP; SVG through
//!   [`rasterize_svg`] (resvg): no external or embedded images, no text
//!   (no font resolver), no scripts (never executed), no entity
//!   declarations, bounded size and depth.
//! * Caps ([`DecodeLimits`]): input bytes, source dimensions and decoder
//!   allocation are capped *before* pixels are decoded; the result is
//!   scaled to fit `max_edge` (aspect kept).
//! * Alpha: [`decode_bounded`] returns **premultiplied** BGRA (the round-4
//!   contract); [`decode_bounded_with`] can return **straight** alpha, which
//!   is what GPUI's `BgraImage`/`RenderImage` takes (avatars use that).

use rumomail_core::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeLimits {
    pub max_input_bytes: usize,
    pub max_source_edge: u32,
    pub max_alloc_bytes: u64,
    /// Longest edge of the output bitmap.
    pub max_edge: u32,
    /// Rasterise SVG (within [`check_svg_profile`]). Off for images in
    /// mail: any sender can attach one, and an SVG is a program for the
    /// renderer, not a bitmap.
    pub svg: bool,
}

impl DecodeLimits {
    /// For avatars: small inputs, `edge` = `AvatarSlot::pixels()`. SVG is
    /// accepted (BIMI logos are SVG Tiny PS), within the profile.
    pub fn avatar(edge: u32) -> DecodeLimits {
        DecodeLimits {
            max_input_bytes: 2 * 1024 * 1024,
            max_source_edge: 4096,
            max_alloc_bytes: 64 * 1024 * 1024,
            max_edge: edge,
            svg: true,
        }
    }
    /// For inline images in mail (reader): bigger, still bounded. No SVG.
    pub fn mail_inline(max_edge: u32) -> DecodeLimits {
        DecodeLimits {
            max_input_bytes: 25 * 1024 * 1024,
            max_source_edge: 12_000,
            max_alloc_bytes: 256 * 1024 * 1024,
            max_edge,
            svg: false,
        }
    }
}

/// How the colour channels relate to alpha in the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alpha {
    /// Colour multiplied by alpha (the [`decode_bounded`] default).
    Premultiplied,
    /// Unassociated alpha: GPUI's `BgraImage::from_bgra` input.
    Straight,
}

/// BGRA, row-major, `width * height * 4` bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct Decoded {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl std::fmt::Debug for Decoded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Decoded({}x{})", self.width, self.height)
    }
}

pub fn looks_like_svg(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(512)];
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    let text = text.trim_start_matches('\u{feff}').trim_start();
    text.starts_with("<svg")
        || ((text.starts_with("<?xml")
            || text.starts_with("<!--")
            || text.starts_with("<!doctype"))
            && text.contains("<svg"))
}

/// Decode to premultiplied BGRA (the shared contract).
pub fn decode_bounded(bytes: &[u8], limits: DecodeLimits) -> Result<Decoded> {
    decode_bounded_with(bytes, limits, Alpha::Premultiplied)
}

/// Decode to BGRA with the chosen alpha representation.
pub fn decode_bounded_with(bytes: &[u8], limits: DecodeLimits, alpha: Alpha) -> Result<Decoded> {
    if bytes.len() > limits.max_input_bytes {
        return Err(Error::invalid("image is too large"));
    }
    if looks_like_svg(bytes) {
        if !limits.svg {
            return Err(Error::invalid("svg: not rendered here"));
        }
        return rasterize_svg(bytes, limits, alpha);
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| Error::invalid(format!("image: {e}")))?;
    if reader.format().is_none() {
        return Err(Error::invalid("image: unknown format"));
    }
    let mut caps = image::Limits::default();
    caps.max_image_width = Some(limits.max_source_edge);
    caps.max_image_height = Some(limits.max_source_edge);
    caps.max_alloc = Some(limits.max_alloc_bytes);
    reader.limits(caps);
    // Decoders are third-party code fed hostile bytes: a panic must not take
    // the resolver thread down.
    let image = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reader.decode()))
        .map_err(|_| Error::invalid("image: decoder failure"))?
        .map_err(|e| Error::invalid(format!("image: {e}")))?;
    if image.width() == 0 || image.height() == 0 {
        return Err(Error::invalid("image: empty"));
    }
    let image = if image.width().max(image.height()) > limits.max_edge {
        image.resize(
            limits.max_edge,
            limits.max_edge,
            image::imageops::FilterType::Triangle,
        )
    } else {
        image
    };
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut bgra = rgba.into_raw();
    for px in bgra.as_chunks_mut::<4>().0 {
        if alpha == Alpha::Premultiplied {
            let a = u16::from(px[3]);
            let premul = |c: u8| ((u16::from(c) * a + 127) / 255) as u8;
            px[0] = premul(px[0]);
            px[1] = premul(px[1]);
            px[2] = premul(px[2]);
        }
        px.swap(0, 2);
    }
    Ok(Decoded {
        width,
        height,
        bgra,
    })
}

/// The pixel size an image declares in its header, without decoding it
/// (a decoded bitmap may have been scaled down to `max_edge`).
pub fn source_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if looks_like_svg(bytes) {
        return None;
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.format()?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reader.into_dimensions()))
        .ok()?
        .ok()
}

/// Largest SVG document accepted (BIMI logos are ≤ 32 KiB by spec).
pub const SVG_MAX_BYTES: usize = 256 * 1024;

/// Refuse SVG constructs that could make parsing expensive or reach
/// outside the document. Rendering never executes scripts and has no font
/// or image resolvers, so the rest of the document is inert.
pub fn check_svg(bytes: &[u8]) -> Result<&str> {
    if bytes.len() > SVG_MAX_BYTES {
        return Err(Error::invalid("svg: too large"));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| Error::invalid("svg: not UTF-8"))?;
    let lower = text.to_ascii_lowercase();
    // Entity declarations (billion laughs) and external DTDs.
    if lower.contains("<!entity") || lower.contains("system \"") || lower.contains("system '") {
        return Err(Error::invalid("svg: entity declarations are not allowed"));
    }
    Ok(text)
}

/// Most elements an accepted SVG may have (real BIMI logos have tens to a
/// few hundred).
pub const SVG_MAX_ELEMENTS: usize = 2_000;
/// Most `<use>` elements; none may point at content holding another
/// `<use>`, so instancing never multiplies.
pub const SVG_MAX_USES: usize = 16;
/// Most elements carrying a `clip-path` (each one renders an extra layer).
pub const SVG_MAX_CLIPPED: usize = 32;
/// Most nodes in the parsed tree (after `<use>` instancing).
pub const SVG_MAX_TREE_NODES: usize = 20_000;

/// Elements outside the profile: filters (their cost grows with the
/// attacker-chosen filter region, not the image size), masks and patterns
/// (full extra layers per use), embedded images and foreign content.
fn refused_element(name: &str) -> bool {
    matches!(
        name,
        "filter" | "mask" | "pattern" | "image" | "foreignObject" | "feImage"
    ) || (name.starts_with("fe") && name.len() > 2 && name.as_bytes()[2].is_ascii_uppercase())
}

/// A small, renderer-cheap subset of SVG, in the spirit of SVG Tiny PS
/// (the BIMI profile): no filters (as elements, attributes or CSS), masks,
/// patterns, embedded images or foreign objects; at most
/// [`SVG_MAX_ELEMENTS`] elements, [`SVG_MAX_USES`] non-nesting `<use>`s and
/// [`SVG_MAX_CLIPPED`] clipped elements. Checked on the XML before usvg
/// expands anything, so a few hundred hostile bytes cannot cost gigabytes
/// or minutes.
pub fn check_svg_profile(text: &str) -> Result<()> {
    let options = roxmltree::ParsingOptions {
        // A DOCTYPE without entities is common in exported logos;
        // entity declarations were refused by `check_svg`.
        allow_dtd: true,
        nodes_limit: (SVG_MAX_ELEMENTS * 4) as u32,
        ..roxmltree::ParsingOptions::default()
    };
    let doc = roxmltree::Document::parse_with_options(text, options)
        .map_err(|e| Error::invalid(format!("svg: {e}")))?;
    let mut elements = 0usize;
    let mut uses = Vec::new();
    let mut clipped = 0usize;
    for node in doc.descendants().filter(roxmltree::Node::is_element) {
        elements += 1;
        if elements > SVG_MAX_ELEMENTS {
            return Err(Error::invalid("svg: too many elements"));
        }
        let name = node.tag_name().name();
        if refused_element(name) {
            return Err(Error::invalid(format!("svg: <{name}> is not allowed")));
        }
        for attr in node.attributes() {
            let value = attr.value().to_ascii_lowercase();
            match attr.name() {
                "filter" | "mask" => {
                    return Err(Error::invalid(format!(
                        "svg: {} is not allowed",
                        attr.name()
                    )));
                }
                "style" if value.contains("filter") || value.contains("mask") => {
                    return Err(Error::invalid("svg: filters and masks are not allowed"));
                }
                "clip-path" => clipped += 1,
                _ => {}
            }
        }
        if name == "style" {
            let css: String = node
                .children()
                .filter_map(|c| c.text())
                .collect::<String>()
                .to_ascii_lowercase();
            if css.contains("filter") || css.contains("mask") {
                return Err(Error::invalid("svg: filters and masks are not allowed"));
            }
            if css.contains("clip-path") {
                clipped += SVG_MAX_CLIPPED;
            }
        }
        if name == "use" {
            uses.push(node);
        }
    }
    if clipped > SVG_MAX_CLIPPED {
        return Err(Error::invalid("svg: too many clipped elements"));
    }
    if uses.len() > SVG_MAX_USES {
        return Err(Error::invalid("svg: too many <use> elements"));
    }
    for u in uses {
        let target = u
            .attributes()
            .find(|a| a.name() == "href")
            .map(|a| a.value().trim())
            .and_then(|href| href.strip_prefix('#'));
        let Some(id) = target else { continue };
        let Some(target) = doc
            .descendants()
            .find(|n| n.is_element() && n.attribute("id") == Some(id))
        else {
            continue;
        };
        if target
            .descendants()
            .any(|n| n.is_element() && n.tag_name().name() == "use")
        {
            return Err(Error::invalid("svg: nested <use> is not allowed"));
        }
    }
    Ok(())
}

fn tree_nodes(group: &resvg::usvg::Group, budget: &mut usize) -> bool {
    for node in group.children() {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        if let resvg::usvg::Node::Group(g) = node {
            if !g.filters().is_empty() || g.mask().is_some() {
                *budget = 0;
                return false;
            }
            if !tree_nodes(g, budget) {
                return false;
            }
        }
    }
    true
}

/// Sanitise and rasterise an SVG to fit `limits.max_edge` (aspect kept).
pub fn rasterize_svg(bytes: &[u8], limits: DecodeLimits, alpha: Alpha) -> Result<Decoded> {
    use resvg::{tiny_skia, usvg};
    let text = check_svg(bytes)?;
    check_svg_profile(text)?;
    let options = usvg::Options {
        resources_dir: None,
        max_depth: 64,
        ..usvg::Options::default()
    };
    // `font` exists only when usvg's `text` feature is unified in (GPUI's
    // build); the update keeps both configurations compiling.
    #[allow(clippy::needless_update)]
    let resolvers = usvg::Resolvers {
        image_href: usvg::ImageHrefResolver {
            // Neither data: URLs (a second decoder on hostile bytes) nor
            // files / URLs: an SVG never pulls anything in.
            resolve_data: Box::new(|_, _, _, _| None),
            resolve_string: Box::new(|_, _, _| None),
        },
        ..usvg::Resolvers::default()
    };
    let tree = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        usvg::Tree::from_str(text, &options, &resolvers)
    }))
    .map_err(|_| Error::invalid("svg: parser failure"))?
    .map_err(|e| Error::invalid(format!("svg: {e}")))?;
    // Belt and braces: whatever the XML check missed, a tree that expands
    // too far or still carries a filter or mask is not rendered.
    let mut budget = SVG_MAX_TREE_NODES;
    if !tree_nodes(tree.root(), &mut budget) {
        return Err(Error::invalid("svg: outside the accepted profile"));
    }
    let size = tree.size();
    let (w, h) = (size.width(), size.height());
    if !(w.is_finite() && h.is_finite()) || w <= 0.0 || h <= 0.0 {
        return Err(Error::invalid("svg: empty"));
    }
    let edge = limits.max_edge.clamp(1, 1024) as f32;
    let scale = edge / w.max(h);
    let out_w = ((w * scale).round() as u32).max(1);
    let out_h = ((h * scale).round() as u32).max(1);
    let mut pixmap =
        tiny_skia::Pixmap::new(out_w, out_h).ok_or_else(|| Error::invalid("svg: size"))?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap.as_mut(),
        )
    }))
    .map_err(|_| Error::invalid("svg: renderer failure"))?;
    // tiny-skia: premultiplied RGBA.
    let mut bgra = pixmap.take();
    for px in bgra.as_chunks_mut::<4>().0 {
        if alpha == Alpha::Straight && px[3] != 0 && px[3] != 255 {
            let a = u32::from(px[3]);
            let un = |c: u8| ((u32::from(c) * 255 + a / 2) / a).min(255) as u8;
            px[0] = un(px[0]);
            px[1] = un(px[1]);
            px[2] = un(px[2]);
        }
        px.swap(0, 2);
    }
    Ok(Decoded {
        width: out_w,
        height: out_h,
        bgra,
    })
}

/// Fit a straight-alpha BGRA bitmap into an `edge`×`edge` square (centred,
/// transparent padding, aspect kept), resizing with a triangle filter.
/// Used to make slot bitmaps from a resolved master picture.
pub fn fit_square(src: &Decoded, edge: u32, cover: bool) -> Decoded {
    let edge = edge.max(1);
    let Some(img) = image::RgbaImage::from_raw(src.width, src.height, src.bgra.clone()) else {
        return Decoded {
            width: edge,
            height: edge,
            bgra: vec![0; (edge * edge * 4) as usize],
        };
    };
    let (w, h) = (src.width.max(1) as f32, src.height.max(1) as f32);
    let scale = if cover {
        edge as f32 / w.min(h)
    } else {
        edge as f32 / w.max(h)
    };
    let nw = ((w * scale).round() as u32).max(1);
    let nh = ((h * scale).round() as u32).max(1);
    let resized = if (nw, nh) == (src.width, src.height) {
        img
    } else {
        image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle)
    };
    let mut out = image::RgbaImage::new(edge, edge);
    let dx = (i64::from(edge) - i64::from(nw)) / 2;
    let dy = (i64::from(edge) - i64::from(nh)) / 2;
    image::imageops::overlay(&mut out, &resized, dx, dy);
    Decoded {
        width: edge,
        height: edge,
        bgra: out.into_raw(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([255, 0, 0, 128]));
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn decodes_scales_premultiplies_and_refuses_hostile_input() {
        let out = decode_bounded(&png(300, 150), DecodeLimits::avatar(56)).unwrap();
        assert_eq!((out.width, out.height), (56, 28));
        assert_eq!(out.bgra.len(), 56 * 28 * 4);
        // Red at half alpha, premultiplied, in BGRA order.
        assert_eq!(&out.bgra[..4], &[0, 0, 128, 128]);
        // Straight alpha keeps the colour.
        let straight =
            decode_bounded_with(&png(4, 4), DecodeLimits::avatar(56), Alpha::Straight).unwrap();
        assert_eq!(&straight.bgra[..4], &[0, 0, 255, 128]);
        // Over the source-dimension cap: refused before decoding pixels.
        let mut tight = DecodeLimits::avatar(56);
        tight.max_source_edge = 100;
        assert!(decode_bounded(&png(300, 10), tight).is_err());
        assert!(decode_bounded(b"not an image", DecodeLimits::avatar(56)).is_err());
        assert!(decode_bounded(&vec![0u8; 3 * 1024 * 1024], DecodeLimits::avatar(56)).is_err());
        assert!(looks_like_svg(b"<?xml version=\"1.0\"?><svg></svg>"));
        // Truncated PNG: an error, not a panic.
        let mut cut = png(64, 64);
        cut.truncate(cut.len() / 2);
        assert!(decode_bounded(&cut, DecodeLimits::avatar(56)).is_err());
    }

    #[test]
    fn svg_is_rasterised_locally_and_sanitised() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 20"><rect width="10" height="20" fill="#0000ff"/></svg>"##;
        let out = decode_bounded_with(svg, DecodeLimits::avatar(56), Alpha::Straight).unwrap();
        assert_eq!((out.width, out.height), (28, 56));
        // Opaque blue in BGRA.
        let mid = ((28 * 28 + 14) * 4) as usize;
        assert_eq!(&out.bgra[mid..mid + 4], &[255, 0, 0, 255]);

        // Entity expansion is refused before parsing.
        let laughs = br#"<?xml version="1.0"?><!DOCTYPE svg [<!ENTITY a "aaaaaaaaaa"><!ENTITY b "&a;&a;&a;&a;">]><svg xmlns="http://www.w3.org/2000/svg">&b;</svg>"#;
        assert!(decode_bounded(laughs, DecodeLimits::avatar(56)).is_err());
        // External and embedded images are outside the profile: refused
        // before anything is resolved.
        let external = br##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="8" height="8"><image width="8" height="8" xlink:href="https://tracker.example/pixel.png"/><image width="8" height="8" href="file:///etc/passwd"/></svg>"##;
        assert!(decode_bounded_with(external, DecodeLimits::avatar(16), Alpha::Straight).is_err());
        let data_png = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image width="8" height="8" href="data:image/png;base64,{}"/></svg>"#,
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, png(8, 8))
        );
        assert!(
            decode_bounded_with(
                data_png.as_bytes(),
                DecodeLimits::avatar(16),
                Alpha::Straight,
            )
            .is_err(),
            "data: images are refused"
        );
        // Scripts are inert; text has no fonts (nothing drawn, no panic).
        let script = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8" onload="alert(1)"><script>alert(1)</script><text x="0" y="8">hi</text></svg>"#;
        assert!(decode_bounded(script, DecodeLimits::avatar(16)).is_ok());
        assert!(decode_bounded(b"<svg", DecodeLimits::avatar(16)).is_err());
        let zero = br#"<svg xmlns="http://www.w3.org/2000/svg" width="0" height="0"/>"#;
        assert!(decode_bounded(zero, DecodeLimits::avatar(16)).is_err());
        let huge = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\">{}</svg>",
            "<g/>".repeat(SVG_MAX_BYTES / 4)
        );
        assert!(decode_bounded(huge.as_bytes(), DecodeLimits::avatar(16)).is_err());
    }

    /// A filter with an attacker-sized region, `<use>` fan-out feeding it,
    /// CSS filter functions, masks and patterns: each is refused before
    /// usvg expands or resvg renders anything (these inputs measured 0.5–2
    /// GB and 14–69 s before the profile existed), and mail never gets SVG
    /// rendered at all.
    #[test]
    fn hostile_svgs_are_refused_quickly() {
        const NS: &str =
            r#"xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink""#;
        let filter_def = r#"<defs><filter id="f" x="-10" y="-10" width="20" height="20"><feGaussianBlur stdDeviation="30"/><feMorphology radius="20"/></filter></defs>"#;
        // One filtered element (377 bytes in the report: 1024² at 501 MB).
        let one = format!(
            r#"<svg {NS} viewBox="0 0 10 10">{filter_def}<rect width="10" height="10" filter="url(#f)"/></svg>"#
        );
        // Nested <use> levels multiplying a filtered rect.
        let mut fanned = format!(
            r#"<svg {NS} viewBox="0 0 10 10"><defs>{}<g id="l0"><rect width="1" height="1" filter="url(#f)"/></g>"#,
            &filter_def[6..filter_def.len() - 7]
        );
        for level in 1..=5 {
            fanned.push_str(&format!(r#"<g id="l{level}">"#));
            for _ in 0..10 {
                fanned.push_str(&format!(r##"<use xlink:href="#l{}"/>"##, level - 1));
            }
            fanned.push_str("</g>");
        }
        fanned.push_str(r##"</defs><use xlink:href="#l5"/></svg>"##);
        // The same fan-out without any filter.
        let plain_fan = fanned
            .replace(&filter_def[6..filter_def.len() - 7], "")
            .replace(r#" filter="url(#f)""#, "");
        let cases: Vec<(&str, String)> = vec![
            ("filter element", one),
            ("use fan-out with filter", fanned),
            ("use fan-out", plain_fan),
            (
                "nested use",
                format!(
                    r##"<svg {NS} viewBox="0 0 10 10"><defs><rect id="r" width="1" height="1"/><g id="g"><use href="#r"/><use href="#r" x="2"/></g></defs><use href="#g"/></svg>"##
                ),
            ),
            (
                "css filter function",
                format!(
                    r#"<svg {NS} viewBox="0 0 10 10"><rect width="10" height="10" style="filter: blur(30px)"/></svg>"#
                ),
            ),
            (
                "filter attribute function",
                format!(
                    r#"<svg {NS} viewBox="0 0 10 10"><rect width="10" height="10" filter="blur(30)"/></svg>"#
                ),
            ),
            (
                "style sheet filter",
                format!(
                    r#"<svg {NS} viewBox="0 0 10 10"><style>rect {{ filter: blur(9px) }}</style><rect width="10" height="10"/></svg>"#
                ),
            ),
            (
                "mask",
                format!(
                    r#"<svg {NS} viewBox="0 0 10 10"><mask id="m"><rect width="10" height="10" fill="white"/></mask><rect width="10" height="10" mask="url(#m)"/></svg>"#
                ),
            ),
            (
                "pattern",
                format!(
                    r##"<svg {NS} viewBox="0 0 10 10"><pattern id="p" width="1" height="1"><rect width="1" height="1"/></pattern><rect width="10" height="10" fill="url(#p)"/></svg>"##
                ),
            ),
            (
                "too many elements",
                format!(
                    r#"<svg {NS} viewBox="0 0 10 10">{}</svg>"#,
                    "<rect width=\"1\" height=\"1\"/>".repeat(SVG_MAX_ELEMENTS + 1)
                ),
            ),
        ];
        for (what, svg) in &cases {
            let started = std::time::Instant::now();
            let result =
                decode_bounded_with(svg.as_bytes(), DecodeLimits::avatar(64), Alpha::Straight);
            assert!(result.is_err(), "{what} was rendered");
            assert!(
                started.elapsed() < std::time::Duration::from_millis(500),
                "{what} took {:?}",
                started.elapsed()
            );
        }

        // A logo inside the profile still renders, with a few <use>s.
        let logo = format!(
            r##"<svg {NS} viewBox="0 0 10 10"><defs><linearGradient id="g"><stop offset="0" stop-color="#f00"/><stop offset="1" stop-color="#00f"/></linearGradient><circle id="c" cx="2" cy="2" r="2" fill="url(#g)"/></defs><use xlink:href="#c"/><use xlink:href="#c" x="5"/><use href="#c" y="5"/></svg>"##
        );
        let out = decode_bounded_with(logo.as_bytes(), DecodeLimits::avatar(64), Alpha::Straight)
            .unwrap();
        assert_eq!((out.width, out.height), (64, 64));
        assert!(out.bgra.iter().any(|b| *b != 0));

        // Images in mail never get SVG rendered, even a harmless one, nor
        // an SVG sent as application/octet-stream.
        assert!(
            decode_bounded_with(
                logo.as_bytes(),
                DecodeLimits::mail_inline(1360),
                Alpha::Straight
            )
            .is_err()
        );
        assert!(decode_bounded(&png(8, 8), DecodeLimits::mail_inline(1360)).is_ok());
    }

    #[test]
    fn fit_square_pads_or_covers() {
        let wide = Decoded {
            width: 4,
            height: 2,
            bgra: vec![255; 4 * 2 * 4],
        };
        let fitted = fit_square(&wide, 4, false);
        assert_eq!((fitted.width, fitted.height), (4, 4));
        // Top row is padding.
        assert_eq!(&fitted.bgra[..4], &[0, 0, 0, 0]);
        let covered = fit_square(&wide, 4, true);
        assert!(covered.bgra.iter().all(|b| *b == 255));
    }
}
