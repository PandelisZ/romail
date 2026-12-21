//! **Warming** the conversations next to the open one, so that moving to
//! one (`j` / `k`, archive moving on, `n` / `p` past the ends, search
//! results in the list) shows the finished reader in the very next frame:
//! no spinner, no blank page, no images filling in, no layout jump.
//!
//! * **What.** The list publishes the conversations around its cursor,
//!   nearest first ([`crate::state::Mailbox::upcoming`]): the next
//!   [`WARM_AHEAD`] the way the cursor last moved and [`WARM_BEHIND`] the
//!   other way. For each, off the UI thread and at low priority, the reader
//!   loads the thread as it would open (bodies and display data), lays out
//!   each message that opens as designed at the pane's width (as opening
//!   it would: `designed::warm_doc::lay_out_thread`), loads and decodes its images, lays it out again
//!   with their sizes and darkens it when it would be darkened. The readable
//!   view's inline (`cid:`) pictures are decoded too. Opening a warmed
//!   conversation takes all of it as it is ([`Reader::adopt_warm`]); the
//!   conversation being left is kept the same way while it is still near
//!   the cursor ([`Reader::stash_current`]).
//! * **Privacy.** Fetching a remote image tells its sender the mail was
//!   opened, so warming fetches less than opening would, never more:
//!   nothing remote unless Settings > Reading "Load remote images" is on
//!   (the only remote-image policy there is: no per-sender choice exists),
//!   nothing remote for mail in Spam or Trash, nothing for a message that
//!   would open readable (the readable view never loads remote content),
//!   and never an image that could be a tracking pixel: only images the mail
//!   itself sizes larger than 2 px on both sides (`warm_doc::early_remote`,
//!   the readable renderer's pixel rule). Everything else loads when the
//!   message is opened, as it always did. `cid:` and `data:` images come
//!   from the message itself (the account's server, never the sender's).
//!   Warming never marks anything read, never tells the activity log a
//!   conversation was seen and never counts towards learning: all of that
//!   follows what the reader shows (`Reader::render`), and a warmed
//!   conversation is not shown. IMAP bodies are fetched with `BODY.PEEK`.
//! * **Priority.** Work starts once the cursor has rested for [`SETTLE`]
//!   and the open conversation has loaded; one conversation at a time,
//!   nearest first, on low-priority background tasks; remote fetches wait
//!   behind every ordinary one ([`images::RemoteFetch::fetch_background`],
//!   at most [`images::BACKGROUND_FETCHES`] at a time). A conversation that
//!   is no longer near the cursor is given up between steps, and its queued
//!   fetches are dropped. Nothing runs when nothing is left to warm (no
//!   polling, no redraws: warming never notifies the view).
//! * **The layout engine** (one document at a time) is the open
//!   conversation's first. Warming waits while it loads or lays out, and
//!   every warm layout yields (`rumomail_html::Budget::yields`): it does not
//!   start while one of the open conversation's layouts waits for the
//!   engine, stops as soon as one starts waiting, and waits at most
//!   `warm_doc::WARM_WAIT` itself. Then warming ends the round, marking
//!   nothing, and starts again with the next cursor move or load.
//! * **Slow mail.** A warm layout has a layout on demand's time. Mail too
//!   slow for it (deeply nested tables) joins the slow set, as it would on
//!   opening (`designed::slow`): it opens readable with its note at once,
//!   instead of after the two seconds. Mail already in the set is not laid
//!   out.
//! * **Budgets.** At most [`BUDGET_BYTES`] for all warmed conversations
//!   together (the farthest go first), and only conversations near the
//!   cursor are kept; per image at most [`MAX_IMAGE_BYTES`] (encoded), per
//!   message at most [`MAX_IMAGES_PER_MESSAGE`] images, per conversation at
//!   most [`MAX_THREAD_PIXEL_BYTES`] of decoded pixels; attachments that
//!   are not shown inline are never fetched. A warmed conversation is used
//!   for [`FRESH_FOR`]; any change to it in the cache drops it.
//! * **Width.** Warmed pages are laid out at the pane's width. When it
//!   changes the open conversation is laid out again first (as always);
//!   warmed ones again in turn, nearest first, once the pane has settled.

use super::designed::{self, Prelay, guarded, images, warm_doc, warm_doc::Outcome};
use super::inline_images::{self, InlinePicture, InlineRequest};
use super::{LoadedThread, Reader};
use crate::state::AppState;
use crate::theme::Theme;
use gpui::{App, AsyncApp, Context, Priority, SharedString, Task, WeakEntity};
use images::{ImageState, Picture, RemoteFetch, Source};
use rumomail_core::model::system_labels;
use rumomail_core::service::MailService;
use rumomail_core::store::ChangeSet;
use rumomail_core::{CancelToken, MessageId, RenderOptions, ThreadKey};
use rumomail_html::{DarkPalette, Layout, Prepared, Rgba};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Conversations warmed the way the cursor last moved.
pub const WARM_AHEAD: usize = 10;
/// Conversations warmed the other way.
pub const WARM_BEHIND: usize = 2;
/// The cursor rests this long before warming starts (holding `j` down
/// warms nothing it passes).
pub const SETTLE: Duration = Duration::from_millis(120);
/// What all warmed conversations may hold together (decoded pixels,
/// layouts, display data; an estimate).
pub const BUDGET_BYTES: usize = 160 * 1024 * 1024;
/// Largest image (encoded bytes) warmed; larger ones load when opened.
pub const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
/// Images warmed per message; the rest load when it is opened.
pub const MAX_IMAGES_PER_MESSAGE: usize = 32;
/// Decoded pixels warmed per conversation.
pub const MAX_THREAD_PIXEL_BYTES: usize = 48 * 1024 * 1024;
/// Images fetched and decoded at a time for one conversation.
const IMAGE_CONCURRENCY: usize = 4;
/// How often warming looks whether the open conversation's own layouts
/// are done, and how long it waits for them before giving up a round.
const OPEN_POLL: Duration = Duration::from_millis(50);
const OPEN_WAIT: Duration = Duration::from_secs(5);
/// A warmed conversation older than this is loaded afresh when opened.
pub const FRESH_FOR: Duration = Duration::from_secs(5 * 60);

/// The budget of each of warming's layouts of an HTML document `bytes`
/// long (as long as a layout on demand, yielding to it).
pub fn layout_budget(bytes: usize) -> rumomail_html::Budget {
    warm_doc::warm_budget(bytes)
}

/// The settings a warmed conversation was made under; opening it with
/// others loads it afresh.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Under {
    options: RenderOptions,
    full_html: bool,
    remote: bool,
    /// Darkening applies (dark appearance, "Darken emails" on): towards
    /// these colours.
    palette: Option<DarkPalette>,
}

/// A message shown as designed, warmed: what `designed::Doc` is made of.
pub(super) struct WarmDoc {
    pub(super) prepared: Arc<Prepared>,
    /// Laid out with the sizes of [`WarmDoc::images`].
    pub(super) layout: Arc<Layout>,
    pub(super) width: f32,
    /// Made with remote images allowed.
    pub(super) remote: bool,
    /// Ready images only.
    pub(super) images: HashMap<String, ImageState>,
    /// Encoded bytes of those images.
    pub(super) image_bytes: usize,
    /// `layout` darkened, when it is drawn darkened.
    pub(super) dark: Option<(DarkPalette, Arc<Layout>, Rgba)>,
    pub(super) first_layout: Option<Duration>,
}

/// A warmed conversation.
pub(super) struct Entry {
    thread: Arc<LoadedThread>,
    docs: Vec<(MessageId, WarmDoc)>,
    /// The readable view's inline pictures.
    pictures: Vec<(MessageId, SharedString, InlinePicture)>,
    under: Under,
    /// The width [`Entry::docs`] are laid out at.
    width: Option<f32>,
    made: Instant,
    bytes: usize,
}

impl Entry {
    fn estimate(&mut self) {
        let thread: usize = self
            .thread
            .messages
            .iter()
            .map(|display| {
                4 * 1024
                    + display.html.as_ref().map_or(0, |html| html.len())
                    + display.snippet.len()
            })
            .sum();
        let docs: usize = self
            .docs
            .iter()
            .map(|(_, doc)| {
                doc.prepared.html.len()
                    + layout_bytes(&doc.layout)
                    + doc
                        .dark
                        .as_ref()
                        .map_or(0, |(_, dark, _)| layout_bytes(dark))
                    + doc
                        .images
                        .values()
                        .map(|state| match state {
                            ImageState::Ready(picture) => picture.pixel_bytes(),
                            _ => 0,
                        })
                        .sum::<usize>()
            })
            .sum();
        let pictures: usize = self
            .pictures
            .iter()
            .map(|(_, _, picture)| picture.width as usize * picture.height as usize * 4)
            .sum();
        self.bytes = thread + docs + pictures;
    }
}

fn layout_bytes(layout: &Layout) -> usize {
    let text: usize = layout
        .items
        .iter()
        .map(|item| match item {
            rumomail_html::Item::Text { text, .. } => text.len(),
            rumomail_html::Item::Image { src, .. } => src.len(),
            _ => 0,
        })
        .sum();
    layout.items.len() * std::mem::size_of::<rumomail_html::Item>() + text + layout.links.len() * 64
}

/// What warming knows: the conversations near the cursor and what was made
/// for them.
#[derive(Default)]
pub(super) struct WarmState {
    entries: HashMap<ThreadKey, Entry>,
    /// Near the cursor, nearest first ([`crate::state::Mailbox::upcoming`]).
    wanted: Vec<ThreadKey>,
    /// The driver ([`Reader::schedule_warm`]) is running.
    running: bool,
    _task: Option<Task<()>>,
    /// The conversation being warmed now.
    in_flight: Option<ThreadKey>,
    /// Bumped when work in flight turns stale.
    generation: u64,
    /// Could not be warmed (tried again once it leaves and comes back).
    failed: HashSet<ThreadKey>,
    /// The page width last seen by the driver.
    width: Option<f32>,
    /// The pane width at the last frame.
    pane: f32,
    /// Cancels downloads of conversations given up.
    cancel: CancelToken,
    hits: u64,
    /// [`BUDGET_BYTES`] unless a test set another.
    budget: Option<usize>,
    /// The last conversation warmed did not fit: nothing more until the
    /// cursor moves.
    full: bool,
    /// When the cursor last moved (warming waits for it to rest).
    moved_at: Option<Instant>,
}

impl WarmState {
    fn bytes(&self) -> usize {
        self.entries.values().map(|entry| entry.bytes).sum()
    }

    fn budget(&self) -> usize {
        self.budget.unwrap_or(BUDGET_BYTES)
    }

    /// Keep only conversations near the cursor (and `keep`), then drop the
    /// farthest until all fit in [`BUDGET_BYTES`].
    fn evict(&mut self, keep: &[ThreadKey]) {
        let wanted = &self.wanted;
        self.entries
            .retain(|key, _| wanted.contains(key) || keep.contains(key));
        let mut total = self.bytes();
        let budget = self.budget();
        for key in self.wanted.iter().rev() {
            if total <= budget {
                break;
            }
            if keep.contains(key) {
                continue;
            }
            if let Some(entry) = self.entries.remove(key) {
                total -= entry.bytes;
            }
        }
    }
}

/// Where an image warmed comes from.
#[derive(Clone)]
enum Fetch {
    Data,
    Inline {
        part_id: String,
        size: u64,
    },
    Remote(String),
    /// A readable view's inline picture.
    Readable(InlineRequest),
}

/// One image to warm: the message (by index) and its `src` (the
/// Content-ID for readable pictures).
#[derive(Clone)]
struct Work {
    message: usize,
    src: String,
    fetch: Fetch,
}

enum Decoded {
    Designed(Picture, usize),
    Readable(InlinePicture),
}

struct LoadJob {
    key: ThreadKey,
    service: Arc<dyn MailService>,
    me: Option<rumomail_core::identity::Me>,
    under: Under,
    prelay: Option<Prelay>,
    remote: Arc<dyn RemoteFetch>,
    originals: BTreeSet<String>,
    cancel: CancelToken,
}

/// A warmed page to lay out again: the message, the page, its images'
/// sizes and whether it is darkened.
type RelayDoc = (MessageId, Arc<Prepared>, HashMap<String, (f32, f32)>, bool);

struct RelayJob {
    key: ThreadKey,
    prelay: Prelay,
    docs: Vec<RelayDoc>,
    palette: Option<DarkPalette>,
}

enum Job {
    Load(Box<LoadJob>),
    Relay(RelayJob),
}

impl Job {
    fn key(&self) -> &ThreadKey {
        match self {
            Job::Load(job) => &job.key,
            Job::Relay(job) => &job.key,
        }
    }
}

type Relaid = Vec<(
    MessageId,
    Option<(Arc<Layout>, Option<(DarkPalette, Arc<Layout>, Rgba)>)>,
)>;

enum Built {
    Entry(Box<Entry>),
    Relaid {
        width: f32,
        docs: Relaid,
    },
    /// The open conversation kept litehtml busy for too long: this round
    /// ends, nothing is marked failed, and the next cursor move or load
    /// starts warming again.
    Deferred,
}

impl Reader {
    /// The settings warmed conversations are made under now.
    fn warm_under(&self, cx: &App) -> Under {
        let reading = &AppState::get(cx).config.reading;
        let options = crate::integration::ui::backend(cx)
            .map(|backend| backend.config().reading.render_options())
            .unwrap_or_default();
        let theme = Theme::get(cx);
        Under {
            options,
            full_html: reading.full_html,
            remote: reading.load_remote_images,
            palette: (reading.darken_emails && theme.dark).then(|| designed::dark_palette(theme)),
        }
    }

    /// The list's cursor moved, or its rows did: warm what is near it now
    /// and drop what is not.
    pub(super) fn warm_upcoming_changed(&mut self, cx: &mut Context<Self>) {
        let mailbox = self.mailbox.read(cx);
        self.warm.wanted = mailbox.upcoming().to_vec();
        let keep: Vec<ThreadKey> = mailbox
            .cursor()
            .into_iter()
            .chain(mailbox.open_thread())
            .cloned()
            .collect();
        let wanted = &self.warm.wanted;
        self.warm.failed.retain(|key| wanted.contains(key));
        if self
            .warm
            .in_flight
            .as_ref()
            .is_some_and(|key| !self.warm.wanted.contains(key))
        {
            // Its downloads are not wanted any more.
            self.warm.cancel.cancel();
            self.warm.cancel = CancelToken::new();
        }
        self.warm.evict(&keep);
        self.warm.full = false;
        self.warm.moved_at = Some(cx.background_executor().now());
        self.schedule_warm(cx);
    }

    /// Conversations changed in the cache: what was warmed of them is stale.
    pub(super) fn warm_threads_changed(&mut self, changes: &ChangeSet, cx: &mut Context<Self>) {
        let hit = |key: &ThreadKey| {
            key.account_id == changes.account_id
                && (changes.threads_changed.contains(&key.thread_id)
                    || changes.threads_removed.contains(&key.thread_id))
        };
        let before = self.warm.entries.len();
        self.warm.entries.retain(|key, _| !hit(key));
        if self.warm.in_flight.as_ref().is_some_and(hit) {
            self.warm.generation += 1;
        }
        if self.warm.entries.len() != before {
            self.warm.full = false;
            self.schedule_warm(cx);
        }
    }

    /// The user's own addresses changed: every warmed conversation was
    /// made with the old set ("me", Waiting), so none can be shown.
    pub(super) fn warm_me_changed(&mut self, cx: &mut Context<Self>) {
        self.warm.entries.clear();
        self.warm.generation += 1;
        self.warm.full = false;
        self.schedule_warm(cx);
    }

    /// The warmed conversation `key`, taken to be shown, when it is fresh
    /// and made under the settings in effect.
    pub(super) fn take_warm(&mut self, key: &ThreadKey, cx: &mut Context<Self>) -> Option<Entry> {
        let entry = self.warm.entries.remove(key)?;
        let now = cx.background_executor().now();
        let fresh = now.saturating_duration_since(entry.made) < FRESH_FOR;
        (fresh && entry.under == self.warm_under(cx)).then_some(entry)
    }

    /// Show a warmed conversation: everything it needs is there, so the
    /// next frame is the finished one.
    pub(super) fn adopt_warm(&mut self, entry: Entry, cx: &mut Context<Self>) {
        let Entry {
            thread,
            docs,
            pictures,
            ..
        } = entry;
        self.warm.hits += 1;
        self.show_shared(thread.clone(), pictures, cx);
        for (id, doc) in docs {
            if let Some(message) = thread
                .detail
                .messages
                .iter()
                .find(|entry| entry.message.id == id)
            {
                self.adopt_warm_doc(message, doc, cx);
            }
        }
    }

    /// The conversation being left, kept as warmed while it is near the
    /// cursor (going back to it is then instant too).
    pub(super) fn stash_current(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.thread.clone() else {
            return;
        };
        let key = thread.detail.summary.key.clone();
        if !self.warm.wanted.contains(&key)
            || self.fetching_bodies
            || thread.messages.iter().any(|display| display.body_missing)
        {
            return;
        }
        let under = self.warm_under(cx);
        let docs = self.stash_designed_docs(under.remote);
        let pictures = self.pictures.take_ready();
        let mut entry = Entry {
            width: docs.first().map(|(_, doc)| doc.width),
            thread,
            docs,
            pictures,
            under,
            made: cx.background_executor().now(),
            bytes: 0,
        };
        entry.estimate();
        self.warm.entries.insert(key, entry);
        let keep: Vec<ThreadKey> = self
            .mailbox
            .read(cx)
            .open_thread()
            .cloned()
            .into_iter()
            .collect();
        self.warm.evict(&keep);
    }

    /// Warm what is near the cursor, once it has rested ([`SETTLE`]); one
    /// conversation at a time, nearest first, until all are warm.
    pub(super) fn schedule_warm(&mut self, cx: &mut Context<Self>) {
        if self.warm.running {
            return;
        }
        self.warm.running = true;
        self.warm._task = Some(cx.spawn(async move |this, cx| {
            // Until the cursor has rested for `SETTLE`.
            let mut wait = SETTLE;
            while !wait.is_zero() {
                cx.background_executor().timer(wait).await;
                let rested = this.update(cx, |this, cx| {
                    let now = cx.background_executor().now();
                    this.warm
                        .moved_at
                        .map_or(SETTLE, |at| now.saturating_duration_since(at))
                });
                let Ok(rested) = rested else {
                    return;
                };
                wait = SETTLE.saturating_sub(rested);
            }
            loop {
                let job = this.update(cx, |this, cx| this.next_warm_job(cx));
                let Ok(Some((job, generation))) = job else {
                    break;
                };
                let key = job.key().clone();
                let built = match job {
                    Job::Load(job) => warm_load(*job, &this, cx).await,
                    Job::Relay(job) => warm_relay(job, &this, cx).await,
                };
                let deferred = matches!(built, Some(Built::Deferred));
                if this
                    .update(cx, |this, cx| this.finish_warm(key, generation, built, cx))
                    .is_err()
                {
                    return;
                }
                if deferred {
                    break;
                }
            }
            this.update(cx, |this, _| {
                this.warm.running = false;
                this.warm.in_flight = None;
            })
            .ok();
        }));
    }

    /// The nearest conversation that is not warm (or not at the pane's
    /// width), when there is one and room for it.
    fn next_warm_job(&mut self, cx: &mut Context<Self>) -> Option<(Job, u64)> {
        // The open conversation's own load comes first; its end starts
        // warming again.
        if self.loading {
            return None;
        }
        let under = self.warm_under(cx);
        self.warm.entries.retain(|_, entry| entry.under == under);
        let open = self.mailbox.read(cx).open_thread().cloned();
        let keep: Vec<ThreadKey> = open.iter().cloned().collect();
        self.warm.evict(&keep);
        if self.warm.full || self.warm.bytes() >= self.warm.budget() {
            return None;
        }
        let prelay = self.designed_prelay(cx);
        self.warm.width = prelay.as_ref().map(Prelay::width);
        let key = self.warm.wanted.iter().find(|key| {
            Some(*key) != open.as_ref()
                && !self.warm.failed.contains(*key)
                && match self.warm.entries.get(*key) {
                    None => true,
                    Some(entry) => stale_width(entry, prelay.as_ref()),
                }
        })?;
        let key = key.clone();
        self.warm.in_flight = Some(key.clone());
        let generation = self.warm.generation;
        if let Some(entry) = self.warm.entries.get(&key) {
            let prelay = prelay?;
            let docs = entry
                .docs
                .iter()
                // Slow to lay out: left at its width (laid out again when
                // opened).
                .filter(|(_, doc)| {
                    doc.first_layout
                        .is_none_or(|took| took <= warm_doc::SLOW_LAYOUT)
                })
                .map(|(id, doc)| {
                    let sizes = doc
                        .images
                        .iter()
                        .filter_map(|(src, state)| match state {
                            ImageState::Ready(picture) => {
                                Some((src.clone(), (picture.width as f32, picture.height as f32)))
                            }
                            _ => None,
                        })
                        .collect();
                    (id.clone(), doc.prepared.clone(), sizes, doc.dark.is_some())
                })
                .collect();
            return Some((
                Job::Relay(RelayJob {
                    key,
                    prelay,
                    docs,
                    palette: under.palette,
                }),
                generation,
            ));
        }
        // Every address and alias of every account counts as me, as in
        // `Reader::load`.
        let me = Some(self.mailbox.read(cx).me().clone());
        Some((
            Job::Load(Box::new(LoadJob {
                key,
                service: self.service.clone(),
                me,
                under,
                prelay,
                remote: images::remote(cx),
                originals: self.designed.originals.clone(),
                cancel: self.warm.cancel.clone(),
            })),
            generation,
        ))
    }

    fn finish_warm(
        &mut self,
        key: ThreadKey,
        generation: u64,
        built: Option<Built>,
        cx: &mut Context<Self>,
    ) {
        self.warm.in_flight = None;
        if generation != self.warm.generation {
            // Changed meanwhile: made again on the next round.
            return;
        }
        let open = self.mailbox.read(cx).open_thread().cloned();
        match built {
            // Given up because the cursor moved on: tried again if it
            // comes back.
            None if !self.warm.wanted.contains(&key) => {}
            None => {
                self.warm.failed.insert(key);
            }
            Some(Built::Deferred) => {}
            Some(Built::Entry(entry)) => {
                if self.warm.wanted.contains(&key) && open.as_ref() != Some(&key) {
                    self.warm.entries.insert(key.clone(), *entry);
                    self.warm.evict(&open.into_iter().collect::<Vec<_>>());
                    // It did not fit: farther ones will not either.
                    self.warm.full = !self.warm.entries.contains_key(&key);
                }
            }
            Some(Built::Relaid { width, docs }) => {
                let Some(entry) = self.warm.entries.get_mut(&key) else {
                    return;
                };
                for (id, relaid) in docs {
                    match relaid {
                        Some((layout, dark)) => {
                            if let Some((_, doc)) =
                                entry.docs.iter_mut().find(|(doc_id, _)| *doc_id == id)
                            {
                                doc.layout = layout;
                                doc.width = width;
                                doc.dark = dark;
                            }
                        }
                        None => entry.docs.retain(|(doc_id, _)| *doc_id != id),
                    }
                }
                entry.width = Some(width);
                entry.estimate();
            }
        }
    }

    /// After a frame: a new pane width lays warmed pages out again (the
    /// driver waits for the pane to settle first).
    pub(super) fn warm_frame(&mut self, cx: &mut Context<Self>) {
        if (self.warm.pane - self.pane_width).abs() > 0.5 {
            self.warm.pane = self.pane_width;
            if !self.warm.entries.is_empty() {
                self.schedule_warm(cx);
            }
        }
    }

    /// Conversations warmed now, nearest first (tests, the perf overlay).
    pub fn warmed(&self) -> Vec<ThreadKey> {
        self.warm
            .wanted
            .iter()
            .filter(|key| self.warm.entries.contains_key(*key))
            .cloned()
            .collect()
    }

    /// Message `index` of warmed conversation `key` as it will be drawn:
    /// its layout and, when darkened, the darkened copy (tests).
    pub fn warmed_layout(
        &self,
        key: &ThreadKey,
        index: usize,
    ) -> Option<(Arc<Layout>, Option<Arc<Layout>>)> {
        let entry = self.warm.entries.get(key)?;
        let id = &entry.thread.detail.messages.get(index)?.message.id;
        let (_, doc) = entry.docs.iter().find(|(doc_id, _)| doc_id == id)?;
        Some((
            doc.layout.clone(),
            doc.dark.as_ref().map(|(_, dark, _)| dark.clone()),
        ))
    }

    /// What the warmed conversations hold (an estimate, bytes).
    pub fn warm_bytes(&self) -> usize {
        self.warm.bytes()
    }

    /// Conversations opened from what was warmed.
    pub fn warm_hits(&self) -> u64 {
        self.warm.hits
    }

    /// Hold warmed conversations to `bytes` instead of [`BUDGET_BYTES`]
    /// (tests).
    pub fn set_warm_budget(&mut self, bytes: usize) {
        self.warm.budget = Some(bytes);
        let keep: Vec<ThreadKey> = self
            .thread
            .iter()
            .map(|thread| thread.detail.summary.key.clone())
            .collect();
        self.warm.evict(&keep);
    }

    /// Whether warming has work running or waiting.
    pub fn is_warming(&self) -> bool {
        self.warm.running
    }
}

fn stale_width(entry: &Entry, prelay: Option<&Prelay>) -> bool {
    match (entry.width, prelay) {
        (Some(width), Some(prelay)) => {
            !entry.docs.is_empty() && (width - prelay.width()).abs() > 0.5
        }
        _ => false,
    }
}

/// Wait while the open conversation is loading or laying its pages out:
/// litehtml lays out one document at a time, and warming must not queue
/// ahead of what is on screen. False when that takes longer than
/// [`OPEN_WAIT`] (this round gives up) or the reader is gone.
async fn wait_for_open(this: &WeakEntity<Reader>, cx: &mut AsyncApp) -> bool {
    let started = cx.background_executor().now();
    loop {
        match this.update(cx, |this, _| this.loading || this.designed_busy()) {
            Ok(false) => return true,
            Ok(true) => {}
            Err(_) => return false,
        }
        let waited = cx
            .background_executor()
            .now()
            .saturating_duration_since(started);
        if waited >= OPEN_WAIT {
            return false;
        }
        cx.background_executor().timer(OPEN_POLL).await;
    }
}

fn still_wanted(this: &WeakEntity<Reader>, key: &ThreadKey, cx: &mut AsyncApp) -> bool {
    this.update(cx, |this, _| this.warm.wanted.contains(key))
        .unwrap_or(false)
}

/// Load, lay out and fill in one conversation (see the module docs).
async fn warm_load(job: LoadJob, this: &WeakEntity<Reader>, cx: &mut AsyncApp) -> Option<Built> {
    let executor = cx.background_executor().clone();
    let LoadJob {
        key,
        service,
        me,
        under,
        prelay,
        remote,
        originals,
        cancel,
    } = job;
    let allow_remote = under.remote;
    let options = under.options;
    if !wait_for_open(this, cx).await {
        return Some(Built::Deferred);
    }
    // The thread as it would open, its designed messages laid out.
    let (thread, early, spam, laid) = executor
        .spawn_with_priority(Priority::Low, {
            let (service, key, prelay) = (service.clone(), key.clone(), prelay.clone());
            async move {
                // Mail nobody opened yet must not take the app down: the
                // body renderer runs under the guard too.
                let thread =
                    guarded(|| super::load_thread(service.as_ref(), &key, me.as_ref(), &options))?
                        .ok()?;
                let mut thread = thread;
                let laid = match &prelay {
                    Some(prelay) => warm_doc::lay_out_thread(&mut thread, prelay),
                    None => warm_doc::ThreadLaid::default(),
                };
                let spam = thread.detail.summary.label_ids.iter().any(|label| {
                    label.as_str() == system_labels::SPAM || label.as_str() == system_labels::TRASH
                });
                let early: Vec<HashSet<String>> = thread
                    .prelaid
                    .iter()
                    .map(|prelaid| match (prelaid, &prelay) {
                        (Some(prelaid), Some(prelay)) if allow_remote && !spam && !laid.not_now => {
                            warm_doc::early_remote(prelaid, prelay.measure())
                        }
                        _ => HashSet::new(),
                    })
                    .collect();
                Some((thread, early, spam, laid))
            }
        })
        .await?;
    // Too slow to lay out: readable with the note when opened, at once.
    if !laid.too_slow.is_empty() {
        this.update(cx, |this, cx| {
            for (account, message, error) in &laid.too_slow {
                this.warm_found_too_slow(*account, message, error, cx);
            }
        })
        .ok()?;
    }
    if laid.not_now {
        return Some(Built::Deferred);
    }
    // Offline with bodies missing: opening it has to fetch them.
    if thread.messages.iter().any(|display| display.body_missing) || !still_wanted(this, &key, cx) {
        return None;
    }

    // What to fetch: the images of the pages it opens with, and the
    // readable view's inline pictures.
    let expanded = super::default_expanded(&thread.detail);
    let mut work = Vec::new();
    let mut readable: HashSet<&MessageId> = HashSet::new();
    for (index, ((display, entry), open)) in thread
        .messages
        .iter()
        .zip(&thread.detail.messages)
        .zip(&expanded)
        .enumerate()
    {
        if !*open {
            continue;
        }
        if !(under.full_html && display.html.is_some()) {
            readable.insert(&entry.message.id);
            continue;
        }
        // Slow to lay out: no more layouts from warming (opened, it shows
        // the layout it already has).
        let Some(prelaid) = thread
            .prelaid
            .get(index)
            .and_then(Option::as_ref)
            .filter(|prelaid| warm_doc::warmable(prelaid))
        else {
            continue;
        };
        for src in prelaid.layout().images.iter().take(MAX_IMAGES_PER_MESSAGE) {
            let fetch =
                match images::classify(src, &entry.message.attachments, allow_remote && !spam) {
                    Source::Data => Fetch::Data,
                    Source::Inline { part_id, size } if size <= MAX_IMAGE_BYTES as u64 => {
                        Fetch::Inline { part_id, size }
                    }
                    // Never a possible tracking pixel (`early_remote`).
                    Source::Remote(url) if early[index].contains(src) => Fetch::Remote(url),
                    _ => continue,
                };
            work.push(Work {
                message: index,
                src: src.clone(),
                fetch,
            });
        }
    }
    for request in &thread.inline_requests {
        if readable.contains(&request.message) && request.size <= MAX_IMAGE_BYTES as u64 {
            let Some(index) = thread
                .detail
                .messages
                .iter()
                .position(|entry| entry.message.id == request.message)
            else {
                continue;
            };
            work.push(Work {
                message: index,
                src: request.content_id.to_string(),
                fetch: Fetch::Readable(request.clone()),
            });
        }
    }

    let mut ready: HashMap<usize, Vec<(String, Picture, usize)>> = HashMap::new();
    let mut pictures = Vec::new();
    let mut pixels = 0usize;
    for chunk in work.chunks(IMAGE_CONCURRENCY) {
        if pixels >= MAX_THREAD_PIXEL_BYTES || !still_wanted(this, &key, cx) {
            break;
        }
        let tasks: Vec<_> = chunk
            .iter()
            .map(|work| {
                let work = work.clone();
                let entry = &thread.detail.messages[work.message];
                let (account, message) = (entry.message.account_id, entry.message.id.clone());
                let (service, cancel) = (service.clone(), cancel.clone());
                // Asked for here, so a give-up drops it from the queue.
                let fetched = match &work.fetch {
                    Fetch::Remote(url) => Some(remote.fetch_background(url)),
                    _ => None,
                };
                executor.spawn_with_priority(Priority::Low, async move {
                    let bytes = match work.fetch {
                        Fetch::Data => guarded(|| images::data_bytes(&work.src))?.ok()?,
                        Fetch::Inline { part_id, size } => guarded(|| {
                            images::inline_bytes(
                                service.as_ref(),
                                account,
                                &message,
                                &part_id,
                                size,
                                &cancel,
                            )
                        })?
                        .ok()?,
                        Fetch::Remote(_) => fetched?.recv().await.ok()?.ok()?,
                        Fetch::Readable(request) => {
                            let picture = guarded(|| {
                                let decoded =
                                    inline_images::load(service.as_ref(), &request, &cancel)
                                        .ok()?;
                                inline_images::picture(decoded)
                            })
                            .flatten()?;
                            return Some((work.message, work.src, Decoded::Readable(picture)));
                        }
                    };
                    if bytes.len() > MAX_IMAGE_BYTES {
                        return None;
                    }
                    let picture = guarded(|| images::decode(&bytes)).and_then(Result::ok)?;
                    Some((
                        work.message,
                        work.src,
                        Decoded::Designed(picture, bytes.len()),
                    ))
                })
            })
            .collect();
        for task in tasks {
            let Some((message, src, decoded)) = task.await else {
                continue;
            };
            match decoded {
                Decoded::Designed(picture, length) => {
                    // Over the conversation's share: left for opening.
                    if pixels + picture.pixel_bytes() > MAX_THREAD_PIXEL_BYTES {
                        continue;
                    }
                    pixels += picture.pixel_bytes();
                    ready
                        .entry(message)
                        .or_default()
                        .push((src, picture, length));
                }
                Decoded::Readable(picture) => {
                    let bytes = picture.width as usize * picture.height as usize * 4;
                    if pixels + bytes > MAX_THREAD_PIXEL_BYTES {
                        continue;
                    }
                    pixels += bytes;
                    let id = thread.detail.messages[message].message.id.clone();
                    pictures.push((id, SharedString::from(src), picture));
                }
            }
        }
    }
    if !still_wanted(this, &key, cx) {
        return None;
    }

    // Laid out again with the images' sizes, and darkened, as it will be
    // drawn.
    let inputs: Vec<_> = thread
        .prelaid
        .iter()
        .enumerate()
        .filter_map(|(index, prelaid)| {
            let prelaid = prelaid
                .as_ref()
                .filter(|prelaid| warm_doc::warmable(prelaid))?;
            let entry = &thread.detail.messages[index];
            let images = ready.remove(&index).unwrap_or_default();
            let darken =
                under.palette.is_some() && !originals.contains(&designed::sender_key(entry));
            Some((
                entry.message.id.clone(),
                prelaid.prepared().clone(),
                prelaid.layout().clone(),
                prelaid.width(),
                prelaid.elapsed(),
                images,
                darken,
            ))
        })
        .collect();
    let palette = under.palette;
    let measure = prelay.as_ref().map(|prelay| prelay.measure().clone());
    if !wait_for_open(this, cx).await {
        return Some(Built::Deferred);
    }
    let docs = executor
        .spawn_with_priority(Priority::Low, {
            async move {
                let mut docs = Vec::new();
                for (id, prepared, first, width, elapsed, images, darken) in inputs {
                    let sizes: HashMap<&str, (f32, f32)> = images
                        .iter()
                        .map(|(src, picture, _)| {
                            (src.as_str(), (picture.width as f32, picture.height as f32))
                        })
                        .collect();
                    let layout = if sizes.is_empty() {
                        first
                    } else {
                        let Some(measure) = &measure else {
                            continue;
                        };
                        let size = |src: &str| sizes.get(src).copied();
                        match warm_doc::lay_out(&prepared, width, measure, &size) {
                            Outcome::Done(layout) => Arc::new(layout),
                            // The open conversation wants the engine: the
                            // round ends, nothing marked.
                            Outcome::NotNow => return None,
                            // Not warmed (laid out when opened), never
                            // tried again here.
                            Outcome::TooSlow(_) | Outcome::Failed => continue,
                        }
                    };
                    let dark = palette
                        .filter(|_| darken)
                        .and_then(|palette| warm_doc::darkened(&layout, palette));
                    let image_bytes = images.iter().map(|(_, _, length)| length).sum();
                    let images = images
                        .into_iter()
                        .map(|(src, picture, _)| (src, ImageState::Ready(picture)))
                        .collect();
                    docs.push((
                        id,
                        WarmDoc {
                            prepared,
                            layout,
                            width,
                            remote: allow_remote,
                            images,
                            image_bytes,
                            dark,
                            first_layout: Some(elapsed),
                        },
                    ));
                }
                Some(docs)
            }
        })
        .await;
    let Some(docs) = docs else {
        return Some(Built::Deferred);
    };
    let width = docs.first().map(|(_, doc)| doc.width);
    let mut entry = Entry {
        thread: Arc::new(thread),
        docs,
        pictures,
        under,
        width,
        made: executor.now(),
        bytes: 0,
    };
    entry.estimate();
    Some(Built::Entry(Box::new(entry)))
}

/// Lay a warmed conversation's pages out again at the pane's new width.
async fn warm_relay(job: RelayJob, this: &WeakEntity<Reader>, cx: &mut AsyncApp) -> Option<Built> {
    if !wait_for_open(this, cx).await {
        return Some(Built::Deferred);
    }
    let RelayJob {
        prelay,
        docs,
        palette,
        ..
    } = job;
    let width = prelay.width();
    let docs = cx
        .background_executor()
        .spawn_with_priority(Priority::Low, async move {
            let mut relaid_docs = Vec::new();
            for (id, prepared, sizes, darken) in docs {
                let size = |src: &str| sizes.get(src).copied();
                let relaid = match warm_doc::lay_out(&prepared, width, prelay.measure(), &size) {
                    Outcome::Done(layout) => {
                        let layout = Arc::new(layout);
                        let dark = palette
                            .filter(|_| darken)
                            .and_then(|palette| warm_doc::darkened(&layout, palette));
                        Some((layout, dark))
                    }
                    // The open conversation wants the engine: kept at the
                    // old width for now.
                    Outcome::NotNow => return None,
                    // Dropped from what was warmed.
                    Outcome::TooSlow(_) | Outcome::Failed => None,
                };
                relaid_docs.push((id, relaid));
            }
            Some(relaid_docs)
        })
        .await;
    match docs {
        Some(docs) => Some(Built::Relaid { width, docs }),
        None => Some(Built::Deferred),
    }
}
