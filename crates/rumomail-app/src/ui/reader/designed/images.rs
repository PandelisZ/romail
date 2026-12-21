//! Images of mail shown as designed.
//!
//! litehtml names the images a document draws by `src`. Each is resolved
//! here, off the UI thread, by its scheme:
//!
//! * `cid:` — the message's own attachment with that Content-ID, through
//!   `MailService::fetch_attachment` (the account's server and the
//!   attachment cache), as the readable view's inline images (R7).
//! * `data:` — the bytes in the URI.
//! * `http(s):` — only with Settings > Reading "Load remote images" (on by
//!   default). Fetched by [`RemoteImages`]: HTTPS only (`http://` and
//!   `//host` URLs are tried as `https://`; never downgraded), no cookies,
//!   no Referer, public addresses only, at most [`FETCH_THREADS`] at a time
//!   and [`PER_HOST`] per host, bodies capped at [`MAX_IMAGE_BYTES`], with
//!   an on-disk cache under `Paths::mail_image_cache_dir()`. Fetches for
//!   conversations not open yet (`super::super::warm`) wait behind every
//!   other one and take at most [`BACKGROUND_FETCHES`] threads; a fetch
//!   nobody waits for any more is dropped from the queue unstarted.
//! * anything else (relative paths, `file:`) — not loaded.
//!
//! Every image is decoded by the shared hardened decoder
//! (`rumomail_avatars::decode`: input, source size and allocation capped,
//! panics caught, no SVG) to at most [`MAX_EDGE`] pixels.

use gpui::{App, Global, ImageFrame, RenderImage};
use rumomail_avatars::decode::{Alpha, DecodeLimits, decode_bounded_with, source_dimensions};
use rumomail_core::service::MailService;
use rumomail_core::{AccountId, Attachment, CancelToken, Error, MessageId, Result};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

use super::super::inline_images::normalize_cid;

/// Largest image (encoded bytes) loaded.
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// All images of one message together (encoded bytes).
pub const MAX_MESSAGE_BYTES: usize = 48 * 1024 * 1024;
/// Images loaded per message; the rest stay empty.
pub const MAX_IMAGES_PER_MESSAGE: usize = 256;
/// Longest edge of a decoded image, in pixels.
pub const MAX_EDGE: u32 = 2048;
/// Remote fetches at a time, app-wide.
pub const FETCH_THREADS: usize = 6;
/// Remote fetches at a time to one host.
pub const PER_HOST: usize = 2;
/// Background fetches ([`RemoteFetch::fetch_background`]) at a time.
pub const BACKGROUND_FETCHES: usize = 2;
/// The remote-image cache is trimmed (oldest first) to this size.
pub const CACHE_BYTES: u64 = 256 * 1024 * 1024;

/// A decoded image.
#[derive(Clone)]
pub struct Picture {
    pub image: Arc<RenderImage>,
    /// The size the image declares (CSS pixels at 1x), which litehtml lays
    /// out with; the bitmap may be smaller ([`MAX_EDGE`]).
    pub width: u32,
    pub height: u32,
    /// Dark marks on transparency (a black logo): on a darkened page it
    /// gets a light plate so it does not vanish
    /// ([`rumomail_html::dark::wants_plate`]).
    pub plate: bool,
    /// No transparency at all (a photo): dimmed a little on a darkened page.
    pub opaque: bool,
}

impl Picture {
    /// Bytes of decoded pixels held.
    pub fn pixel_bytes(&self) -> usize {
        let size = self.image.size(0);
        (size.width.0.max(0) as usize) * (size.height.0.max(0) as usize) * 4
    }
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Picture({}x{})", self.width, self.height)
    }
}

/// What the reader knows about one image of a message.
#[derive(Clone, Debug)]
pub enum ImageState {
    Loading,
    Ready(Picture),
    /// Remote, and "Load remote images" is off.
    Blocked,
    /// Unsupported source, missing part, too large, unreadable, or the
    /// fetch failed.
    Failed,
}

/// Where an image's bytes come from.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Data,
    Inline {
        part_id: String,
        size: u64,
    },
    /// The URL to fetch (HTTPS).
    Remote(String),
    /// Not loaded (blocked when remote loads are off).
    Blocked,
    Unsupported,
}

/// How `src` would be loaded for a message with `attachments`.
pub fn classify(src: &str, attachments: &[Attachment], allow_remote: bool) -> Source {
    let trimmed = src.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("data:") {
        return Source::Data;
    }
    if lower.starts_with("cid:") {
        let cid = normalize_cid(trimmed);
        return attachments
            .iter()
            .find(|part| {
                part.content_id
                    .as_deref()
                    .is_some_and(|id| normalize_cid(id) == cid)
            })
            .map_or(Source::Unsupported, |part| Source::Inline {
                part_id: part.part_id.clone(),
                size: part.size,
            });
    }
    // `https:`, `http:` (upgraded) and scheme-relative `//host` URLs.
    let https = ["https://", "http://", "//"]
        .iter()
        .find_map(|scheme| lower.strip_prefix(scheme))
        .map(|rest| format!("https://{}", &trimmed[trimmed.len() - rest.len()..]));
    match https {
        Some(_) if !allow_remote => Source::Blocked,
        Some(url) if url::Url::parse(&url).is_ok_and(|u| u.host_str().is_some()) => {
            Source::Remote(url)
        }
        _ => Source::Unsupported,
    }
}

fn limits() -> DecodeLimits {
    DecodeLimits {
        max_input_bytes: MAX_IMAGE_BYTES,
        ..DecodeLimits::mail_inline(MAX_EDGE)
    }
}

/// Decode `bytes` into a [`Picture`]. Blocking (background).
pub fn decode(bytes: &[u8]) -> Result<Picture> {
    let declared = source_dimensions(bytes);
    let decoded = decode_bounded_with(bytes, limits(), Alpha::Straight)?;
    let (width, height) = declared.unwrap_or((decoded.width, decoded.height));
    let plate = rumomail_html::dark::wants_plate(&decoded.bgra, decoded.width, decoded.height);
    let opaque = rumomail_html::dark::is_opaque(&decoded.bgra);
    let frame = ImageFrame::from_bgra(decoded.width, decoded.height, decoded.bgra, Duration::ZERO)
        .map_err(|_| Error::invalid("image: bad bitmap"))?;
    Ok(Picture {
        image: Arc::new(RenderImage::from_frames([frame])),
        width: width.max(1),
        height: height.max(1),
        plate,
        opaque,
    })
}

/// Bytes of a `data:` image. Blocking (background).
pub fn data_bytes(src: &str) -> Result<Vec<u8>> {
    let bytes = rumomail_html::decode_data_uri(src.trim())
        .ok_or_else(|| Error::invalid("data: image is malformed"))?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(Error::invalid("image is too large"));
    }
    Ok(bytes)
}

/// Bytes of an inline (`cid:`) image. Blocking (background).
pub fn inline_bytes(
    service: &dyn MailService,
    account: AccountId,
    message: &MessageId,
    part_id: &str,
    size: u64,
    cancel: &CancelToken,
) -> Result<Vec<u8>> {
    if size > MAX_IMAGE_BYTES as u64 {
        return Err(Error::invalid("inline image is too large"));
    }
    let path = service.fetch_attachment(account, message, part_id, cancel)?;
    let length = std::fs::metadata(&path).map_err(Error::from)?.len();
    if length > MAX_IMAGE_BYTES as u64 {
        return Err(Error::invalid("inline image is too large"));
    }
    std::fs::read(&path).map_err(Error::from)
}

// ---------------------------------------------------------------------------
// Remote images
// ---------------------------------------------------------------------------

/// Fetches remote images. The app's is [`RemoteImages::new`]; tests
/// install their own with [`install_remote`].
pub trait RemoteFetch: Send + Sync {
    /// Start fetching `url` (HTTPS); the bytes, or why not, arrive on the
    /// returned channel. Dropping the receiver before the fetch started
    /// drops the fetch.
    fn fetch(&self, url: &str) -> async_channel::Receiver<Result<Vec<u8>>>;

    /// [`RemoteFetch::fetch`] for an image nobody is looking at yet (a
    /// conversation warmed ahead of the cursor): it waits behind every
    /// ordinary fetch, and only a few run at a time.
    fn fetch_background(&self, url: &str) -> async_channel::Receiver<Result<Vec<u8>>> {
        self.fetch(url)
    }
}

struct InstalledRemote(Arc<dyn RemoteFetch>);

impl Global for InstalledRemote {}

/// Use `fetcher` for every remote image from now on.
pub fn install_remote(fetcher: Arc<dyn RemoteFetch>, cx: &mut App) {
    cx.set_global(InstalledRemote(fetcher));
}

/// The installed fetcher. Until the app installs [`RemoteImages`] (at
/// launch) every fetch fails: tests never reach the network by accident.
pub fn remote(cx: &App) -> Arc<dyn RemoteFetch> {
    match cx.try_global::<InstalledRemote>() {
        Some(installed) => installed.0.clone(),
        None => Arc::new(NoFetch),
    }
}

struct NoFetch;

impl RemoteFetch for NoFetch {
    fn fetch(&self, _url: &str) -> async_channel::Receiver<Result<Vec<u8>>> {
        let (reply, receiver) = async_channel::bounded(1);
        reply
            .try_send(Err(Error::invalid("no remote image fetcher installed")))
            .ok();
        receiver
    }
}

struct Job {
    url: String,
    host: String,
    reply: async_channel::Sender<Result<Vec<u8>>>,
    /// From [`RemoteFetch::fetch_background`].
    background: bool,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// Background fetches, served when no ordinary one can start.
    background: VecDeque<Job>,
    busy: HashMap<String, usize>,
    /// Background fetches running now.
    background_busy: usize,
    threads: usize,
}

impl Queue {
    /// The next job a fetch thread may start: ordinary ones first, then (a
    /// few at a time) background ones; each within its host's limit. Jobs
    /// nobody waits for any more are dropped on the way.
    fn next(&mut self) -> Option<Job> {
        self.jobs.retain(|job| !job.reply.is_closed());
        self.background.retain(|job| !job.reply.is_closed());
        let busy = &self.busy;
        let free = |job: &Job| busy.get(&job.host).copied().unwrap_or(0) < PER_HOST;
        let job = match self.jobs.iter().position(free) {
            Some(at) => self.jobs.remove(at),
            None if self.background_busy < BACKGROUND_FETCHES => self
                .background
                .iter()
                .position(free)
                .and_then(|at| self.background.remove(at)),
            None => None,
        }?;
        *self.busy.entry(job.host.clone()).or_default() += 1;
        if job.background {
            self.background_busy += 1;
        }
        Some(job)
    }

    fn done(&mut self, job: &Job) {
        if let Some(count) = self.busy.get_mut(&job.host) {
            *count -= 1;
            if *count == 0 {
                self.busy.remove(&job.host);
            }
        }
        if job.background {
            self.background_busy = self.background_busy.saturating_sub(1);
        }
    }
}

/// The app's [`RemoteFetch`]: a small pool of fetch threads over one
/// cookieless HTTPS client, with the disk cache.
pub struct RemoteImages {
    shared: Arc<(Mutex<Queue>, Condvar)>,
    cache: Option<Arc<DiskCache>>,
}

impl RemoteImages {
    pub fn new(cache_dir: Option<PathBuf>) -> Self {
        Self {
            shared: Arc::default(),
            cache: cache_dir.map(|dir| Arc::new(DiskCache::new(dir))),
        }
    }

    fn spawn_thread(&self) {
        let shared = self.shared.clone();
        let cache = self.cache.clone();
        let spawned = std::thread::Builder::new()
            .name("mail-images".into())
            .spawn(move || {
                let client = rumomail_avatars::net::Client::new(false);
                loop {
                    let job = {
                        let (lock, ready) = &*shared;
                        let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(job) = queue.next() {
                                break job;
                            }
                            queue = ready.wait(queue).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let result = fetch_one(&client, cache.as_deref(), &job.url);
                    job.reply.try_send(result).ok();
                    let (lock, ready) = &*shared;
                    let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
                    queue.done(&job);
                    ready.notify_all();
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "no thread for remote images");
        }
    }
}

impl RemoteFetch for RemoteImages {
    fn fetch(&self, url: &str) -> async_channel::Receiver<Result<Vec<u8>>> {
        self.enqueue(url, false)
    }

    fn fetch_background(&self, url: &str) -> async_channel::Receiver<Result<Vec<u8>>> {
        self.enqueue(url, true)
    }
}

impl RemoteImages {
    fn enqueue(&self, url: &str, background: bool) -> async_channel::Receiver<Result<Vec<u8>>> {
        let (reply, receiver) = async_channel::bounded(1);
        let host = url::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default();
        let start_thread = {
            let (lock, ready) = &*self.shared;
            let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
            let job = Job {
                url: url.to_owned(),
                host,
                reply,
                background,
            };
            if background {
                queue.background.push_back(job);
            } else {
                queue.jobs.push_back(job);
            }
            ready.notify_all();
            let more = queue.threads < FETCH_THREADS;
            if more {
                queue.threads += 1;
            }
            more
        };
        if start_thread {
            self.spawn_thread();
        }
        receiver
    }
}

fn fetch_one(
    client: &rumomail_avatars::net::Client,
    cache: Option<&DiskCache>,
    url: &str,
) -> Result<Vec<u8>> {
    if let Some(bytes) = cache.and_then(|cache| cache.get(url)) {
        return Ok(bytes);
    }
    match client.get(url, MAX_IMAGE_BYTES, None)? {
        rumomail_avatars::net::Fetch::Body(body) => {
            if let Some(cache) = cache {
                cache.put(url, &body.bytes);
            }
            Ok(body.bytes)
        }
        rumomail_avatars::net::Fetch::Missing => Err(Error::invalid("image not found")),
        rumomail_avatars::net::Fetch::NotModified => Err(Error::invalid("image not modified")),
    }
}

/// Fetched image bytes by URL: one file per URL, named by its SHA-256,
/// trimmed oldest first to [`CACHE_BYTES`].
pub struct DiskCache {
    dir: PathBuf,
    /// Bytes on disk, once counted.
    used: Mutex<Option<u64>>,
}

impl DiskCache {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            used: Mutex::new(None),
        }
    }

    fn path(&self, url: &str) -> PathBuf {
        let digest = Sha256::digest(url.as_bytes());
        let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        self.dir.join(name)
    }

    pub fn get(&self, url: &str) -> Option<Vec<u8>> {
        let path = self.path(url);
        let bytes = std::fs::read(&path).ok()?;
        if bytes.len() > MAX_IMAGE_BYTES {
            return None;
        }
        // Used: keep it longer.
        if let Ok(file) = std::fs::File::options().write(true).open(&path) {
            file.set_modified(SystemTime::now()).ok();
        }
        Some(bytes)
    }

    pub fn put(&self, url: &str, bytes: &[u8]) {
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let path = self.path(url);
        let temporary = path.with_extension("part");
        if std::fs::write(&temporary, bytes).is_err() || std::fs::rename(&temporary, &path).is_err()
        {
            std::fs::remove_file(&temporary).ok();
            return;
        }
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        let total = *used.get_or_insert_with(|| dir_size(&self.dir)) + bytes.len() as u64;
        *used = Some(total);
        if total > CACHE_BYTES {
            *used = Some(trim(&self.dir, CACHE_BYTES * 3 / 4));
        }
    }
}

fn entries(dir: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| {
                    let entry = entry.ok()?;
                    let meta = entry.metadata().ok()?;
                    meta.is_file().then(|| {
                        (
                            entry.path(),
                            meta.len(),
                            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                        )
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn dir_size(dir: &Path) -> u64 {
    entries(dir).iter().map(|(_, len, _)| len).sum()
}

/// Delete the oldest files until at most `budget` bytes remain; returns
/// what remains.
fn trim(dir: &Path, budget: u64) -> u64 {
    let mut files = entries(dir);
    files.sort_by_key(|(_, _, modified)| *modified);
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    for (path, len, _) in files {
        if total <= budget {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(cid: &str, part_id: &str) -> Attachment {
        Attachment {
            id: part_id.into(),
            part_id: part_id.into(),
            filename: "logo.png".into(),
            mime_type: "image/png".into(),
            size: 100,
            content_id: Some(format!("<{cid}>")),
            inline: true,
        }
    }

    #[test]
    fn sources_are_classified_and_remote_ones_blocked_on_request() {
        let parts = [part("Logo@X", "2")];
        assert_eq!(
            classify("data:image/png;base64,AA==", &parts, false),
            Source::Data
        );
        assert_eq!(
            classify("cid:logo@x", &parts, false),
            Source::Inline {
                part_id: "2".into(),
                size: 100
            }
        );
        assert_eq!(classify("cid:other", &parts, true), Source::Unsupported);
        assert_eq!(
            classify("https://cdn.example/a.png", &parts, true),
            Source::Remote("https://cdn.example/a.png".into())
        );
        // Upgraded, never downgraded.
        assert_eq!(
            classify("HTTP://cdn.example/A.png", &parts, true),
            Source::Remote("https://cdn.example/A.png".into())
        );
        assert_eq!(
            classify("//cdn.example/a.png", &parts, true),
            Source::Remote("https://cdn.example/a.png".into())
        );
        // Off: nothing remote.
        for src in [
            "https://cdn.example/a.png",
            "http://x.example/p.gif",
            "//x.example/y",
        ] {
            assert_eq!(classify(src, &parts, false), Source::Blocked, "{src}");
        }
        for src in [
            "/relative.png",
            "file:///etc/passwd",
            "about:blank",
            "https://",
            "x.png",
        ] {
            assert_eq!(classify(src, &parts, true), Source::Unsupported, "{src}");
        }
    }

    fn job(url: &str, background: bool) -> (Job, async_channel::Receiver<Result<Vec<u8>>>) {
        let (reply, receiver) = async_channel::bounded(1);
        let host = url::Url::parse(url).unwrap().host_str().unwrap().to_owned();
        let job = Job {
            url: url.into(),
            host,
            reply,
            background,
        };
        (job, receiver)
    }

    #[test]
    fn background_fetches_wait_behind_ordinary_ones_a_few_at_a_time() {
        let mut queue = Queue::default();
        let mut receivers = Vec::new();
        for n in 0..4 {
            let (job, receiver) = job(&format!("https://b{n}.example/x.png"), true);
            queue.background.push_back(job);
            receivers.push(receiver);
        }
        let (ordinary, _ordinary) = job("https://open.example/x.png", false);
        queue.jobs.push_back(ordinary);
        // The open conversation's image first, though asked for last.
        let first = queue.next().unwrap();
        assert_eq!(first.url, "https://open.example/x.png");
        // Then at most `BACKGROUND_FETCHES` background ones at a time.
        let started: Vec<Job> = std::iter::from_fn(|| queue.next()).collect();
        assert_eq!(started.len(), BACKGROUND_FETCHES);
        assert!(started.iter().all(|job| job.background));
        queue.done(&started[0]);
        // One that nobody waits for any more is dropped, never fetched.
        drop(receivers.remove(2));
        let next = queue.next().unwrap();
        assert_eq!(next.url, "https://b3.example/x.png");
        assert!(queue.next().is_none());
        assert!(queue.background.is_empty());
    }

    #[test]
    fn the_disk_cache_keeps_bytes_by_url_and_trims_oldest_first() {
        let dir = std::env::temp_dir().join(format!("rumomail-mail-images-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let cache = DiskCache::new(dir.clone());
        assert_eq!(cache.get("https://a.example/1.png"), None);
        cache.put("https://a.example/1.png", b"one");
        cache.put("https://a.example/2.png", b"two!");
        assert_eq!(
            cache.get("https://a.example/1.png").as_deref(),
            Some(&b"one"[..])
        );
        assert_eq!(
            cache.get("https://a.example/2.png").as_deref(),
            Some(&b"two!"[..])
        );
        assert_eq!(dir_size(&dir), 7);
        // Make the first the oldest, then trim to fit the second only.
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(cache.path("https://a.example/1.png"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(trim(&dir, 5), 4);
        assert_eq!(cache.get("https://a.example/1.png"), None);
        assert!(cache.get("https://a.example/2.png").is_some());
        std::fs::remove_dir_all(&dir).ok();
    }
}
