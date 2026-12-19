//! Bounded decoding of untrusted image bytes into premultiplied BGRA.
//!
//! Shared contract: the reader (owner reader, audit R7: inline `cid:`
//! images in mail) uses [`decode_bounded`] too, so one hardened decoder
//! handles every image that comes from mail or the network.
//!
//! * Formats: PNG, JPEG, GIF (first frame), WebP, ICO, BMP; SVG via resvg
//!   (STUB, avatars: refused until implemented; no external hrefs, no text,
//!   no scripts).
//! * Caps ([`DecodeLimits`]): input bytes, source dimensions and decoder
//!   allocation are capped *before* pixels are decoded; the result is
//!   scaled to fit `max_edge` (aspect kept) and premultiplied.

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

/// Premultiplied BGRA, row-major.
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
    text.trim_start().starts_with("<svg") || (text.contains("<?xml") && text.contains("<svg"))
}

pub fn decode_bounded(bytes: &[u8], limits: DecodeLimits) -> Result<Decoded> {
    if bytes.len() > limits.max_input_bytes {
        return Err(Error::invalid("image is too large"));
    }
    if looks_like_svg(bytes) {
        return Err(Error::unimplemented("avatars: SVG decoding"));
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| Error::invalid(format!("image: {e}")))?;
    let mut caps = image::Limits::default();
    caps.max_image_width = Some(limits.max_source_edge);
    caps.max_image_height = Some(limits.max_source_edge);
    caps.max_alloc = Some(limits.max_alloc_bytes);
    reader.limits(caps);
    let image = reader
        .decode()
        .map_err(|e| Error::invalid(format!("image: {e}")))?;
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
        let a = u16::from(px[3]);
        let premul = |c: u8| ((u16::from(c) * a + 127) / 255) as u8;
        let (r, g, b) = (premul(px[0]), premul(px[1]), premul(px[2]));
        px[0] = b;
        px[1] = g;
        px[2] = r;
    }
    Ok(Decoded {
        width,
        height,
        bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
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
        // Over the source-dimension cap: refused before decoding pixels.
        let mut tight = DecodeLimits::avatar(56);
        tight.max_source_edge = 100;
        assert!(decode_bounded(&png(300, 10), tight).is_err());
        assert!(decode_bounded(b"not an image", DecodeLimits::avatar(56)).is_err());
        assert!(decode_bounded(&vec![0u8; 3 * 1024 * 1024], DecodeLimits::avatar(56)).is_err());
        assert!(looks_like_svg(b"<?xml version=\"1.0\"?><svg></svg>"));
        assert!(
            decode_bounded(
                b"<svg xmlns='http://www.w3.org/2000/svg'/>",
                DecodeLimits::avatar(56)
            )
            .is_err()
        );
    }
}
