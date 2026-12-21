//! Pictures carried by the mail itself: `BIMI-Indicator` (the receiving
//! server's base64 SVG of a validated BIMI logo) and `Face` (base64 PNG,
//! ≤ 966 bytes), plus the BIMI DNS record format.
//!
//! Header pictures are only trusted when the message passed DMARC for the
//! From domain according to the **topmost** `Authentication-Results` header
//! (the one the receiving server added; anything below it may come from the
//! sender). Without that a forged message could set the picture shown for a
//! real address. `BIMI-Indicator` additionally needs `bimi=pass`.
//!
//! Callers that see raw headers (the parsers, on fetch) hand the result to
//! [`crate::AvatarResolver::offer_header_picture`]; nothing here touches the
//! network.

use crate::sources::Source;
use base64::Engine;

/// `Face` is defined as ≤ 966 bytes of PNG; allow some slack for folding.
pub const FACE_MAX_BYTES: usize = 2048;
/// BIMI SVG Tiny PS logos are ≤ 32 KiB.
pub const BIMI_MAX_BYTES: usize = 32 * 1024;

/// A picture offered by a message's headers.
#[derive(Clone, PartialEq, Eq)]
pub struct HeaderPicture {
    /// [`Source::BimiHeader`] or [`Source::Face`].
    pub source: Source,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for HeaderPicture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "HeaderPicture({:?}, {} bytes)",
            self.source,
            self.bytes.len()
        )
    }
}

fn domain_of(email: &str) -> Option<String> {
    email
        .trim()
        .rsplit_once('@')
        .map(|(_, d)| d.trim_end_matches('>').trim().to_ascii_lowercase())
        .filter(|d| !d.is_empty())
}

/// `true` when `results` (one `Authentication-Results` value) says `method`
/// passed. With `domain`, the result's `header.from` / `header.d` (when it
/// names one) must equal it or be a parent of it.
fn passed(results: &str, method: &str, domain: Option<&str>) -> bool {
    // Results are `;`-separated: `mx.google.com; dmarc=pass (p=..) header.from=x.com`.
    results.split(';').skip(1).any(|part| {
        let part = part.trim().to_ascii_lowercase();
        let Some(rest) = part.strip_prefix(method) else {
            return false;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            return false;
        };
        if !rest.trim_start().starts_with("pass") {
            return false;
        }
        let Some(domain) = domain else { return true };
        let named = part
            .split_whitespace()
            .find_map(|t| {
                t.strip_prefix("header.from=")
                    .or_else(|| t.strip_prefix("header.d="))
            })
            .map(|d| d.trim_matches(|c: char| c == ';' || c == '"').to_owned());
        match named {
            None => true,
            Some(named) => domain == named || domain.ends_with(&format!(".{named}")),
        }
    })
}

/// The picture this message offers for its `from` address, if any and if
/// trusted. `headers` are (name, value) pairs in message order (top first).
pub fn picture_from_headers(headers: &[(String, String)], from: &str) -> Option<HeaderPicture> {
    let domain = domain_of(from)?;
    let top_results = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Authentication-Results"))
        .map(|(_, v)| v.as_str())?;
    if !passed(top_results, "dmarc", Some(&domain)) {
        return None;
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    if passed(top_results, "bimi", Some(&domain))
        && let Some(value) = header("BIMI-Indicator")
        && let Some(bytes) = decode_b64(value, BIMI_MAX_BYTES)
        && crate::decode::looks_like_svg(&bytes)
    {
        return Some(HeaderPicture {
            source: Source::BimiHeader,
            bytes,
        });
    }
    let face = header("Face")?;
    let bytes = decode_b64(face, FACE_MAX_BYTES)?;
    bytes.starts_with(b"\x89PNG").then_some(HeaderPicture {
        source: Source::Face,
        bytes,
    })
}

fn decode_b64(value: &str, max: usize) -> Option<Vec<u8>> {
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() || compact.len() > max * 4 / 3 + 8 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .ok()?;
    (bytes.len() <= max).then_some(bytes)
}

/// The logo URL of a BIMI DNS record (`v=BIMI1; l=https://…; a=…`), only
/// when it is an `https` URL without credentials. `allow_loopback_http`
/// admits `http://127.0.0.1…` for the mock servers in tests.
pub fn bimi_logo_url(record: &str, allow_loopback_http: bool) -> Option<String> {
    let mut version_ok = false;
    let mut logo = None;
    for (i, tag) in record.split(';').enumerate() {
        let Some((name, value)) = tag.split_once('=') else {
            continue;
        };
        let (name, value) = (name.trim().to_ascii_lowercase(), value.trim());
        if i == 0 {
            version_ok = name == "v" && value.eq_ignore_ascii_case("BIMI1");
        }
        if name == "l" {
            logo = Some(value.to_owned());
        }
    }
    if !version_ok {
        return None;
    }
    // `l=` may list several comma-separated URLs; the first is used.
    let logo = logo?.split(',').next()?.trim().to_owned();
    crate::net::check_url(&logo, allow_loopback_http)
        .ok()
        .map(|_| logo)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn png() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]));
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    const SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 4 4"><rect width="4" height="4"/></svg>"#;

    #[test]
    fn bimi_indicator_needs_top_level_dmarc_and_bimi_pass() {
        let pass = "mx.google.com; dkim=pass header.i=@brand.example; spf=pass; dmarc=pass (p=REJECT) header.from=brand.example; bimi=pass header.d=brand.example";
        let svg = b64(SVG);
        let headers = h(&[
            ("Authentication-Results", pass),
            ("BIMI-Indicator", &svg),
            ("From", "News <news@brand.example>"),
        ]);
        let pic = picture_from_headers(&headers, "news@brand.example").unwrap();
        assert_eq!(pic.source, Source::BimiHeader);
        assert_eq!(pic.bytes, SVG);
        // Subdomain senders of the validated domain are fine.
        assert!(picture_from_headers(&headers, "a@mail.brand.example").is_some());
        // A different From domain: refused.
        assert!(picture_from_headers(&headers, "a@evil.example").is_none());
        // DMARC failed at the top; a forged "pass" further down is ignored.
        let forged = h(&[
            (
                "Authentication-Results",
                "mx.google.com; dmarc=fail header.from=brand.example",
            ),
            ("Authentication-Results", pass),
            ("BIMI-Indicator", &svg),
        ]);
        assert!(picture_from_headers(&forged, "news@brand.example").is_none());
        // No results at all: refused.
        assert!(picture_from_headers(&h(&[("BIMI-Indicator", &svg)]), "n@brand.example").is_none());
        // DMARC pass but no bimi=pass: the indicator is ignored.
        let no_bimi = h(&[
            (
                "Authentication-Results",
                "mx; dmarc=pass header.from=brand.example",
            ),
            ("BIMI-Indicator", &svg),
        ]);
        assert!(picture_from_headers(&no_bimi, "n@brand.example").is_none());
    }

    #[test]
    fn face_header_is_a_small_png() {
        let face = b64(&png());
        let ok = h(&[
            (
                "Authentication-Results",
                "mx; dmarc=pass header.from=person.example",
            ),
            ("Face", &face),
        ]);
        let pic = picture_from_headers(&ok, "ada@person.example").unwrap();
        assert_eq!(pic.source, Source::Face);
        let not_png = h(&[
            ("Authentication-Results", "mx; dmarc=pass"),
            ("Face", &b64(b"GIF89a....")),
        ]);
        assert!(picture_from_headers(&not_png, "ada@person.example").is_none());
        let huge = h(&[
            ("Authentication-Results", "mx; dmarc=pass"),
            ("Face", &b64(&vec![0x89; 10_000])),
        ]);
        assert!(picture_from_headers(&huge, "ada@person.example").is_none());
        assert!(picture_from_headers(&ok, "no-domain").is_none());
    }

    #[test]
    fn bimi_records() {
        assert_eq!(
            bimi_logo_url("v=BIMI1; l=https://brand.example/logo.svg; a=", false).as_deref(),
            Some("https://brand.example/logo.svg")
        );
        assert_eq!(
            bimi_logo_url(
                "v=BIMI1;l=https://a.example/1.svg,https://b.example/2.svg",
                false
            )
            .as_deref(),
            Some("https://a.example/1.svg")
        );
        assert!(bimi_logo_url("v=BIMI1; l=http://brand.example/logo.svg", false).is_none());
        assert!(bimi_logo_url("v=BIMI1; l=", false).is_none());
        assert!(bimi_logo_url("l=https://brand.example/logo.svg; v=BIMI1", false).is_none());
        assert!(bimi_logo_url("v=spf1 include:x", false).is_none());
        assert!(bimi_logo_url("v=BIMI1; l=https://u:p@brand.example/l.svg", false).is_none());
        assert!(bimi_logo_url("v=BIMI1; l=http://127.0.0.1:8080/l.svg", true).is_some());
    }
}
