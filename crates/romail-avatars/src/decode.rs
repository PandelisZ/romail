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

use romail_core::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeLimits {
    pub max_input_bytes: usize,
    pub max_source_edge: u32,
    pub max_alloc_bytes: u64,
    /// Longest edge of the output bitmap.
    pub max_edge: u32,
}

impl DecodeLimits {
    /// For avatars: small inputs, `edge` = `AvatarSlot::pixels()`.
    pub fn avatar(edge: u32) -> DecodeLimits {
        DecodeLimits {
            max_input_bytes: 2 * 1024 * 1024,
            max_source_edge: 4096,
            max_alloc_bytes: 64 * 1024 * 1024,
            max_edge: edge,
        }
    }
    /// For inline images in mail (reader): bigger, still bounded.
    pub fn mail_inline(max_edge: u32) -> DecodeLimits {
        DecodeLimits {
            max_input_bytes: 25 * 1024 * 1024,
            max_source_edge: 12_000,
            max_alloc_bytes: 256 * 1024 * 1024,
            max_edge,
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

/// Sanitise and rasterise an SVG to fit `limits.max_edge` (aspect kept).
pub fn rasterize_svg(bytes: &[u8], limits: DecodeLimits, alpha: Alpha) -> Result<Decoded> {
    use resvg::{tiny_skia, usvg};
    let text = check_svg(bytes)?;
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
        // External and embedded images are never loaded: the rect still
        // renders, the image contributes nothing.
        let external = br##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="8" height="8"><image width="8" height="8" xlink:href="https://tracker.example/pixel.png"/><image width="8" height="8" href="file:///etc/passwd"/></svg>"##;
        let out = decode_bounded_with(external, DecodeLimits::avatar(16), Alpha::Straight).unwrap();
        assert!(out.bgra.iter().all(|b| *b == 0), "nothing was drawn");
        let data_png = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image width="8" height="8" href="data:image/png;base64,{}"/></svg>"#,
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, png(8, 8))
        );
        let out = decode_bounded_with(
            data_png.as_bytes(),
            DecodeLimits::avatar(16),
            Alpha::Straight,
        )
        .unwrap();
        assert!(out.bgra.iter().all(|b| *b == 0), "data: images are refused");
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
