//! **(R7)** Inline `cid:` images, drawn from the message's own bytes.
//!
//! An HTML part that refers to `cid:<id>` means an attachment of the same
//! message with that `Content-ID` (typically `multipart/related`). Those
//! bytes are part of the message: they come through
//! `MailService::fetch_attachment` from the account's own mail server (the
//! download Quick Look of the attachment would make) and its on-disk cache,
//! never from the host an `http(s)` image names. Remote images stay
//! placeholders (decision D2).
//!
//! * [`requests`] runs with the thread load (background executor) and lists
//!   what to fetch: only `image/*` (or unlabelled) attachments that the body
//!   actually shows, at most [`MAX_IMAGES_PER_THREAD`].
//! * [`load`] fetches and decodes one, on the background executor, with
//!   the shared hardened decoder (`rumomail_avatars::decode`): input bytes,
//!   source dimensions and allocation are capped before any pixel is
//!   decoded, decoder panics are caught, and the bitmap is scaled to at most
//!   [`MAX_EDGE`] pixels. Anything oversized or corrupt is a placeholder.
//! * The reader keeps the pictures of the open thread ([`InlinePictures`])
//!   under a total of [`MAX_THREAD_PIXEL_BYTES`] and drops their textures
//!   when the thread is left.

use super::body::{PreparedBlock, PreparedBody, fit_to_column};
use gpui::{ImageFrame, RenderImage, SharedString};
use rumomail_avatars::decode::{Alpha, DecodeLimits, Decoded, decode_bounded_with};
use rumomail_core::service::MailService;
use rumomail_core::{AccountId, Attachment, CancelToken, Error, MessageId, Result, ThreadDetail};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Inline images fetched per conversation; the rest stay placeholders.
pub const MAX_IMAGES_PER_THREAD: usize = 24;
/// Longest edge of a decoded picture, in pixels: the reading column at 2x.
pub const MAX_EDGE: u32 = 1360;
/// Largest attachment decoded as an inline image.
pub const MAX_INPUT_BYTES: usize = 10 * 1024 * 1024;
/// Decoded pixels kept for one conversation (BGRA bytes).
pub const MAX_THREAD_PIXEL_BYTES: usize = 64 * 1024 * 1024;

/// `<Part.1@x>`, `cid:Part.1@X` and `part.1@x` name the same part
/// (Content-IDs compare case-insensitively in practice).
pub fn normalize_cid(raw: &str) -> String {
    let trimmed = raw.trim();
    let trimmed = if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("cid:") {
        &trimmed[4..]
    } else {
        trimmed
    };
    trimmed
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_ascii_lowercase()
}

/// A decoded inline image, ready to draw.
#[derive(Clone)]
pub struct InlinePicture {
    pub image: Arc<RenderImage>,
    /// Bitmap size in pixels.
    pub width: u32,
    pub height: u32,
}

impl std::fmt::Debug for InlinePicture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "InlinePicture({}x{})", self.width, self.height)
    }
}

impl InlinePicture {
    /// Size to draw at, in points: the size the HTML declared (either side
    /// alone keeps the bitmap's aspect), else the bitmap's own, scaled down
    /// to the reading column.
    pub fn display_size(&self, declared_w: Option<u32>, declared_h: Option<u32>) -> (f32, f32) {
        let (bw, bh) = (self.width.max(1) as f32, self.height.max(1) as f32);
        let (w, h) = match (declared_w.filter(|w| *w > 0), declared_h.filter(|h| *h > 0)) {
            (Some(w), Some(h)) => (w as f32, h as f32),
            (Some(w), None) => (w as f32, w as f32 * bh / bw),
            (None, Some(h)) => (h as f32 * bw / bh, h as f32),
            (None, None) => (bw, bh),
        };
        fit_to_column(w, h)
    }

    fn pixel_bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

/// What the reader knows about one inline image.
#[derive(Clone, Debug)]
pub enum InlineState {
    /// Being fetched or decoded.
    Pending,
    Ready(InlinePicture),
    /// Unreadable, too large, over the thread's budget, or the download
    /// failed: the placeholder stays.
    Failed,
}

/// The inline pictures of one message, by normalised Content-ID.
#[derive(Clone, Debug, Default)]
pub struct InlinePictures {
    ready: HashMap<SharedString, InlinePicture>,
    failed: HashSet<SharedString>,
    pending: HashSet<SharedString>,
}

impl InlinePictures {
    /// `None` for an image the message has no part for (a plain
    /// placeholder).
    pub fn state(&self, content_id: &str) -> Option<InlineState> {
        if let Some(picture) = self.ready.get(content_id) {
            Some(InlineState::Ready(picture.clone()))
        } else if self.failed.contains(content_id) {
            Some(InlineState::Failed)
        } else if self.pending.contains(content_id) {
            Some(InlineState::Pending)
        } else {
            None
        }
    }

    pub fn ready_count(&self) -> usize {
        self.ready.len()
    }

    pub fn failed_count(&self) -> usize {
        self.failed.len()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub(super) fn mark_pending(&mut self, content_id: SharedString) {
        if !self.ready.contains_key(&content_id) && !self.failed.contains(&content_id) {
            self.pending.insert(content_id);
        }
    }

    pub(super) fn set_ready(&mut self, content_id: SharedString, picture: InlinePicture) {
        self.pending.remove(&content_id);
        self.failed.remove(&content_id);
        self.ready.insert(content_id, picture);
    }

    pub(super) fn set_failed(&mut self, content_id: SharedString) {
        self.pending.remove(&content_id);
        self.failed.insert(content_id);
    }

    pub(super) fn is_settled(&self, content_id: &str) -> bool {
        self.ready.contains_key(content_id) || self.failed.contains(content_id)
    }

    /// Bytes of decoded pixels held.
    pub fn pixel_bytes(&self) -> usize {
        self.ready.values().map(InlinePicture::pixel_bytes).sum()
    }

    /// The textures to release with the window's atlas.
    pub(super) fn images(&self) -> impl Iterator<Item = Arc<RenderImage>> + '_ {
        self.ready.values().map(|p| p.image.clone())
    }
}

/// One inline image to fetch.
#[derive(Clone, Debug)]
pub struct InlineRequest {
    pub account: AccountId,
    pub message: MessageId,
    pub content_id: SharedString,
    pub part_id: String,
    /// Declared size of the attachment (0 when unknown).
    pub size: u64,
    /// Bytes already at hand (a parsed `.eml`), instead of a download.
    pub bytes: Option<Arc<[u8]>>,
}

/// Content-IDs of the images a prepared body shows, in reading order.
pub fn shown_content_ids(body: &PreparedBody) -> Vec<SharedString> {
    let mut seen = HashSet::new();
    body.blocks
        .iter()
        .filter_map(|block| match block {
            PreparedBlock::Images(images) => Some(images),
            _ => None,
        })
        .flatten()
        .filter_map(|image| image.content_id.clone())
        .filter(|cid| seen.insert(cid.clone()))
        .collect()
}

/// What to fetch for a thread: the `cid:` images its bodies show that a
/// part of the same message carries, at most [`MAX_IMAGES_PER_THREAD`].
/// `bodies` pairs with `detail.messages`.
pub fn requests(detail: &ThreadDetail, bodies: &[&PreparedBody]) -> Vec<InlineRequest> {
    let mut out: Vec<InlineRequest> = detail
        .messages
        .iter()
        .zip(bodies)
        .flat_map(|(entry, body)| {
            let message = &entry.message;
            requests_for(message.account_id, &message.id, &message.attachments, body)
        })
        .take(MAX_IMAGES_PER_THREAD)
        .collect();
    out.shrink_to_fit();
    out
}

/// [`requests`] for one message.
pub fn requests_for(
    account: AccountId,
    message: &MessageId,
    attachments: &[Attachment],
    body: &PreparedBody,
) -> Vec<InlineRequest> {
    shown_content_ids(body)
        .into_iter()
        .filter_map(|cid| {
            let part = attachments.iter().find(|attachment| {
                attachment
                    .content_id
                    .as_deref()
                    .is_some_and(|id| normalize_cid(id) == cid.as_ref())
                    && is_picture_type(&attachment.mime_type)
            })?;
            Some(InlineRequest {
                account,
                message: message.clone(),
                content_id: cid,
                part_id: part.part_id.clone(),
                size: part.size,
                bytes: None,
            })
        })
        .collect()
}

/// Types decoded as pictures. Anything else named by `cid:` (a PDF, a
/// script) is never handed to the decoder.
fn is_picture_type(mime: &str) -> bool {
    let mime = mime.trim().to_ascii_lowercase();
    mime.starts_with("image/") || mime == "application/octet-stream"
}

fn limits() -> DecodeLimits {
    DecodeLimits {
        max_input_bytes: MAX_INPUT_BYTES,
        ..DecodeLimits::mail_inline(MAX_EDGE)
    }
}

/// Fetch (or take) and decode one inline image. Blocking: background
/// executor only.
pub fn load(
    service: &dyn MailService,
    request: &InlineRequest,
    cancel: &CancelToken,
) -> Result<Decoded> {
    load_with(request, |request| {
        service.fetch_attachment(request.account, &request.message, &request.part_id, cancel)
    })
}

/// [`load`] with the download as a function (the attachment's file).
pub fn load_with(
    request: &InlineRequest,
    fetch: impl FnOnce(&InlineRequest) -> Result<PathBuf>,
) -> Result<Decoded> {
    if request.size > MAX_INPUT_BYTES as u64 {
        return Err(Error::invalid("inline image is too large"));
    }
    if let Some(bytes) = &request.bytes {
        return decode_bounded_with(bytes, limits(), Alpha::Straight);
    }
    let path = fetch(request)?;
    let length = std::fs::metadata(&path).map_err(Error::from)?.len();
    if length > MAX_INPUT_BYTES as u64 {
        return Err(Error::invalid("inline image is too large"));
    }
    let bytes = std::fs::read(&path).map_err(Error::from)?;
    decode_bounded_with(&bytes, limits(), Alpha::Straight)
}

/// A decoded bitmap as a GPUI image (straight-alpha BGRA).
pub fn picture(decoded: Decoded) -> Option<InlinePicture> {
    let (width, height) = (decoded.width, decoded.height);
    let frame = ImageFrame::from_bgra(width, height, decoded.bgra, Duration::ZERO).ok()?;
    Some(InlinePicture {
        image: Arc::new(RenderImage::from_frames([frame])),
        width,
        height,
    })
}

/// Pictures of the open conversation by message, with the thread-wide
/// pixel budget.
#[derive(Default)]
pub struct ThreadPictures {
    by_message: HashMap<MessageId, InlinePictures>,
}

impl ThreadPictures {
    pub fn get(&self, message: &MessageId) -> Option<&InlinePictures> {
        self.by_message.get(message)
    }

    /// Mark every request that is not settled yet as pending; returns the
    /// ones to load.
    pub fn begin(&mut self, requests: Vec<InlineRequest>) -> Vec<InlineRequest> {
        requests
            .into_iter()
            .filter(|request| {
                let pictures = self.by_message.entry(request.message.clone()).or_default();
                if pictures.is_settled(&request.content_id)
                    || pictures.pending.contains(&request.content_id)
                {
                    return false;
                }
                pictures.mark_pending(request.content_id.clone());
                true
            })
            .collect()
    }

    /// Record a result. A picture that would take the thread over its
    /// pixel budget is refused (and reported as failed).
    pub fn finish(&mut self, request: &InlineRequest, result: Option<InlinePicture>) -> bool {
        let used = self.pixel_bytes();
        let pictures = self.by_message.entry(request.message.clone()).or_default();
        match result {
            Some(picture) if used + picture.pixel_bytes() <= MAX_THREAD_PIXEL_BYTES => {
                pictures.set_ready(request.content_id.clone(), picture);
                true
            }
            _ => {
                pictures.set_failed(request.content_id.clone());
                false
            }
        }
    }

    pub fn pixel_bytes(&self) -> usize {
        self.by_message
            .values()
            .map(InlinePictures::pixel_bytes)
            .sum()
    }

    /// Forget everything; returns the textures to release.
    pub fn take_images(&mut self) -> Vec<Arc<RenderImage>> {
        let images = self
            .by_message
            .values()
            .flat_map(InlinePictures::images)
            .collect();
        self.by_message.clear();
        images
    }

    /// Take the decoded pictures out (the conversation is left, and kept
    /// warm: `super::warm`).
    pub fn take_ready(&mut self) -> Vec<(MessageId, SharedString, InlinePicture)> {
        let mut out = Vec::new();
        for (message, pictures) in &mut self.by_message {
            for (content_id, picture) in pictures.ready.drain() {
                out.push((message.clone(), content_id, picture));
            }
        }
        out
    }

    /// A picture decoded ahead of time (`super::warm`), within the thread's
    /// pixel budget; false when refused.
    pub fn adopt(
        &mut self,
        message: MessageId,
        content_id: SharedString,
        picture: InlinePicture,
    ) -> bool {
        if self.pixel_bytes() + picture.pixel_bytes() > MAX_THREAD_PIXEL_BYTES {
            return false;
        }
        self.by_message
            .entry(message)
            .or_default()
            .set_ready(content_id, picture);
        true
    }

    /// Requests still pending are failed (the load was abandoned).
    pub fn abandon_pending(&mut self) {
        for pictures in self.by_message.values_mut() {
            let pending: Vec<SharedString> = pictures.pending.drain().collect();
            pictures.failed.extend(pending);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::{BodyBlock, ImageBlock, ImageSource, RenderedBody};

    /// A 3x2 PNG (red, green, blue / white, black, half-transparent).
    fn png() -> Vec<u8> {
        use std::io::Write as _;
        // Built by hand: signature, IHDR, one IDAT (stored deflate), IEND.
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend((data.len() as u32).to_be_bytes());
            let mut crc_input = kind.to_vec();
            crc_input.extend_from_slice(data);
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend(crc32(&crc_input).to_be_bytes());
        }
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for byte in bytes {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn adler(bytes: &[u8]) -> u32 {
            let (mut a, mut b) = (1u32, 0u32);
            for byte in bytes {
                a = (a + u32::from(*byte)) % 65521;
                b = (b + a) % 65521;
            }
            (b << 16) | a
        }
        let rows: Vec<u8> = [
            [0u8, 255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255],
            [0u8, 255, 255, 255, 255, 0, 0, 0, 255, 0, 0, 0, 128],
        ]
        .concat();
        let mut zlib = vec![0x78, 0x01, 0x01];
        zlib.extend((rows.len() as u16).to_le_bytes());
        zlib.extend((!(rows.len() as u16)).to_le_bytes());
        zlib.extend_from_slice(&rows);
        zlib.extend(adler(&rows).to_be_bytes());
        let mut out = Vec::new();
        out.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
        let mut ihdr = Vec::new();
        ihdr.extend(3u32.to_be_bytes());
        ihdr.extend(2u32.to_be_bytes());
        ihdr.extend([8, 6, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &ihdr);
        chunk(&mut out, b"IDAT", &zlib);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    fn request(bytes: Vec<u8>) -> InlineRequest {
        InlineRequest {
            account: AccountId(1),
            message: MessageId::new("m1"),
            content_id: "a@x".into(),
            part_id: "2".into(),
            size: bytes.len() as u64,
            bytes: Some(bytes.into()),
        }
    }

    fn no_fetch(_: &InlineRequest) -> Result<PathBuf> {
        panic!("no download expected")
    }

    #[test]
    fn content_ids_compare_without_brackets_scheme_or_case() {
        assert_eq!(normalize_cid("<Part.1@Example>"), "part.1@example");
        assert_eq!(normalize_cid(" cid:Part.1@Example "), "part.1@example");
        assert_eq!(normalize_cid("CID:<a@b>"), "a@b");
        assert_eq!(normalize_cid(""), "");
    }

    #[test]
    fn pictures_decode_with_straight_alpha_and_fit_the_column() {
        let decoded = load_with(&request(png()), no_fetch).unwrap();
        assert_eq!((decoded.width, decoded.height), (3, 2));
        // BGRA, straight alpha: the half-transparent black stays black.
        assert_eq!(&decoded.bgra[0..4], &[0, 0, 255, 255]);
        assert_eq!(&decoded.bgra[20..24], &[0, 0, 0, 128]);
        let picture = picture(decoded).unwrap();
        // Declared 480x240 is drawn as declared; 2000 wide is scaled down.
        assert_eq!(picture.display_size(Some(480), Some(240)), (480., 240.));
        let (w, h) = picture.display_size(Some(2000), Some(1000));
        assert_eq!((w, h), (760., 380.));
        // One side declared keeps the bitmap's aspect.
        assert_eq!(picture.display_size(Some(300), None), (300., 200.));
        // Nothing declared: the bitmap's size (with a visible minimum).
        assert_eq!(picture.display_size(None, None), (8., 8.));
    }

    #[test]
    fn corrupt_oversized_and_foreign_bytes_fail_without_a_panic() {
        // Truncated PNG, random bytes, an HTML page, nothing.
        let mut truncated = png();
        truncated.truncate(30);
        for bytes in [
            truncated,
            vec![0xFF; 64],
            b"<html><script>alert(1)</script></html>".to_vec(),
            Vec::new(),
        ] {
            assert!(load_with(&request(bytes), no_fetch).is_err());
        }
        // A declared size over the cap is refused before anything is read.
        let mut big = request(png());
        big.size = MAX_INPUT_BYTES as u64 + 1;
        assert!(load_with(&big, no_fetch).is_err());
        // A header claiming a gigantic canvas is refused by the decoder's
        // dimension cap, not allocated.
        let mut huge = png();
        huge[16..20].copy_from_slice(&50_000u32.to_be_bytes());
        huge[20..24].copy_from_slice(&50_000u32.to_be_bytes());
        assert!(load_with(&request(huge), no_fetch).is_err());
    }

    #[test]
    fn requests_only_name_parts_the_body_shows_and_only_pictures() {
        let image = |cid: &str| {
            BodyBlock::Image(Box::new(ImageBlock {
                alt: String::new(),
                source: ImageSource::Inline {
                    content_id: cid.into(),
                },
                ..Default::default()
            }))
        };
        let remote = BodyBlock::Image(Box::new(ImageBlock {
            source: ImageSource::Remote {
                url: "https://img.example/a.png".into(),
            },
            ..Default::default()
        }));
        let body = PreparedBody::new(&RenderedBody {
            blocks: vec![image("<Chart@X>"), remote, image("doc@x"), image("chart@x")],
            blocked_remote_images: 1,
        });
        let attachment = |cid: &str, mime: &str, part: &str| Attachment {
            id: "".into(),
            part_id: part.into(),
            filename: "f".into(),
            mime_type: mime.into(),
            size: 10,
            content_id: Some(cid.into()),
            inline: true,
        };
        let attachments = [
            attachment("<chart@x>", "image/png", "2"),
            attachment("doc@x", "application/pdf", "3"),
            attachment("unused@x", "image/png", "4"),
        ];
        let wanted = requests_for(AccountId(1), &MessageId::new("m1"), &attachments, &body);
        assert_eq!(wanted.len(), 1, "{wanted:?}");
        assert_eq!(wanted[0].part_id, "2");
        assert_eq!(wanted[0].content_id.as_ref(), "chart@x");
        assert!(wanted[0].bytes.is_none());
    }

    #[test]
    fn the_thread_budget_and_states_are_kept() {
        let mut pictures = ThreadPictures::default();
        let first = request(png());
        let mut second = request(png());
        second.content_id = "b@x".into();
        let todo = pictures.begin(vec![first.clone(), second.clone()]);
        assert_eq!(todo.len(), 2);
        let mine = pictures.get(&first.message).unwrap();
        assert!(matches!(mine.state("a@x"), Some(InlineState::Pending)));
        assert!(mine.state("other@x").is_none());
        let decoded = load_with(&first, no_fetch).unwrap();
        assert!(pictures.finish(&first, picture(decoded)));
        assert!(!pictures.finish(&second, None));
        let mine = pictures.get(&first.message).unwrap();
        assert!(matches!(mine.state("a@x"), Some(InlineState::Ready(_))));
        assert!(matches!(mine.state("b@x"), Some(InlineState::Failed)));
        // Settled images are not fetched again on a refresh.
        assert!(pictures.begin(vec![first.clone(), second]).is_empty());
        // Over the budget: refused.
        let big = InlinePicture {
            image: picture(load_with(&first, no_fetch).unwrap()).unwrap().image,
            width: 8_000,
            height: 4_000,
        };
        let mut third = request(png());
        third.content_id = "c@x".into();
        pictures.begin(vec![third.clone()]);
        assert!(!pictures.finish(&third, Some(big)));
        assert_eq!(pictures.take_images().len(), 1);
        assert!(pictures.get(&first.message).is_none());
    }
}
