//! **Full HTML** ("Show emails as designed", `[reading] full_html`).
//!
//! An HTML message can be shown as its sender designed it instead of in the
//! readable renderer. On by default; the readable view is one click away
//! on the toolbar's Designed / Readable switch (for the whole
//! conversation); a message that cannot be laid out falls back to readable.
//!
//! * **Opening** never flashes: a message of normal size (an HTML part of
//!   up to [`PRELAY_MAX_BYTES`]) is laid out with its thread, on the
//!   thread's background load at the pane's width ([`prelay`]: about 2 to
//!   3 ms for the corpus' newsletters and receipts), so it appears laid
//!   out. Larger mail shows the white page at a placeholder height until
//!   its layout is ready; it never shows the readable view first. The
//!   conversations next to the list's cursor are warmed ahead of time
//!   (`super::warm`): laid out, their images decoded, darkened; opening
//!   one takes that document as it is.
//! * **Budgets** ([`slow`]): laying out with the thread stops after
//!   [`slow::PRELAY_BUDGET`] (the message is then laid out on demand), a
//!   layout on demand after about two seconds; mail that slow (deeply
//!   nested tables) is shown readable with a note, remembered across
//!   launches, until "Show designed anyway".
//!
//! * **Layout** is litehtml's (`rumomail-html`): the sender's HTML goes
//!   through litehtml's email preparation (charset, legacy attributes, the
//!   sanitiser), then litehtml lays it out at the card's width with text
//!   measured by GPUI ([`measure`]), on the background executor. Its draw
//!   calls are recorded as a display list ([`rumomail_html::Layout`]).
//! * **Painting** is GPUI's ([`element::DesignedBody`]): quads, borders,
//!   gradients, images and text shaped by the window's text system. Only
//!   what is on screen is painted; the display list is kept per message and
//!   width, and litehtml runs again only when the width changes or images
//!   arrive.
//! * **Nothing in a message runs**: there is no script engine, forms and
//!   frames are removed by the sanitiser, external style sheets are never
//!   fetched (`import_css` returns nothing), and a link opens only on an
//!   explicit click, through the reader's link path (`body::open_link`:
//!   `http(s)` and `mailto:` only).
//! * **Images** ([`images`]): `cid:` parts of the message, `data:` URIs,
//!   and remote `http(s)` images (HTTPS only, no cookies) unless Settings >
//!   Reading "Load remote images" (on by default) is off.
//! * The page is the sender's: in light mode it is drawn on a white
//!   "paper" card as designed. In dark mode ("Darken emails in dark mode",
//!   `[reading] darken_emails`, on by default) its colours are remapped for
//!   a dark page by `rumomail_html::dark` (light backgrounds dark, dark text
//!   light, brand colours kept, contrast held at AA, images never inverted:
//!   photos are dimmed a little and dark logos on transparency get a light
//!   plate), and the page is drawn on the card's own colour so the mail
//!   sits in the app. The remapped display list is made once per layout
//!   and kept; the original stays as it is (printing never sees colours at
//!   all, see `extras::print_thread`). The toolbar's sun / moon button
//!   (`shift-d`, palette "Show original colours") keeps a sender's mail in
//!   its original colours, remembered per sender on this Mac
//!   (`ui-state.json`), as Dark Reader does per site.

pub mod element;
pub mod images;
pub mod measure;
pub mod slow;
pub(super) mod warm_doc;

use super::{LoadedThread, Reader, ReaderRow, body};
use crate::state::AppState;
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y;
use element::{DesignedBody, Paint, ViewState};
use gpui::{
    AnyElement, App, AppContext as _, Context, InteractiveElement, IntoElement, ParentElement,
    Role, StatefulInteractiveElement as _, Styled, Task, Window, div, prelude::FluentBuilder, px,
};
use images::{ImageState, Source};
use rumomail_core::{AccountId, Attachment, MessageId};
use rumomail_html::{DarkPalette, Layout, Prepared, Rgba};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Height of a message shown as designed until it is laid out (only large
/// mail: the rest is laid out with the thread, [`prelay`]).
pub const PLACEHOLDER_HEIGHT: f32 = 480.;
/// HTML parts up to this size are laid out with the thread, before it is
/// shown; larger ones show a placeholder until their layout is ready.
pub const PRELAY_MAX_BYTES: usize = 256 * 1024;
/// Between the card's border and the page, each side: thin, so the page
/// gets nearly the whole width.
const PAGE_PADDING: gpui::Pixels = px(4.);
/// The reader's card around the page, each side: margin, padding, border.
const CARD_INSET: f32 = 12. + 4. + 1.;
/// Largest HTML part shown as designed; bigger ones stay readable.
pub const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
/// Layouts (widths) kept per message.
const LAYOUTS_KEPT: usize = 3;

/// Full HTML in the reader: the settings as of the last draw, per-message
/// choices and the documents of the messages shown as designed.
pub(super) struct DesignedState {
    /// Settings > Reading "Show emails as designed".
    pub(super) by_default: bool,
    /// Settings > Reading "Load remote images".
    pub(super) remote: bool,
    /// The toolbar's Designed / Readable switch (or a per-message choice),
    /// over the setting (this visit of the conversation).
    pub(super) choice: HashMap<MessageId, bool>,
    /// Messages that could not be laid out: readable.
    pub(super) failed: HashSet<MessageId>,
    /// Settings > Reading "Darken emails in dark mode", and the appearance
    /// is dark (as of the last draw).
    pub(super) darken: bool,
    /// Senders (lower-case addresses) kept in their original colours: the
    /// toolbar's sun / moon button, persisted in `ui-state.json`.
    pub(super) originals: BTreeSet<String>,
    /// [`DesignedState::originals`] was read from the saved state.
    originals_loaded: bool,
    docs: HashMap<MessageId, Doc>,
    next_id: u64,
    /// Messages too slow to lay out (kept across conversations).
    pub(super) slow: slow::SlowLayouts,
}

impl DesignedState {
    pub(super) fn new() -> Self {
        Self {
            by_default: false,
            remote: true,
            choice: HashMap::new(),
            failed: HashSet::new(),
            darken: false,
            originals: BTreeSet::new(),
            originals_loaded: false,
            docs: HashMap::new(),
            next_id: 0,
            slow: slow::SlowLayouts::default(),
        }
    }

    /// A different conversation: no choices, no documents.
    pub(super) fn reset(&mut self) {
        self.choice.clear();
        self.failed.clear();
        self.docs.clear();
    }
}

/// What laying out with the thread needs (made on the UI thread).
#[derive(Clone)]
pub struct Prelay {
    /// The width the page will be drawn at (from the reader's pane).
    width: f32,
    measure: measure::GpuiMeasure,
    /// Messages ([`slow::key`]) known to be too slow: not laid out.
    skip: Arc<HashSet<String>>,
}

/// A message laid out with its thread.
pub struct Prelaid {
    prepared: Arc<Prepared>,
    layout: Arc<Layout>,
    width: f32,
    /// Preparing and laying it out took this long.
    elapsed: Duration,
}

impl Prelaid {
    /// The layout made with the thread.
    pub fn layout(&self) -> &Arc<Layout> {
        &self.layout
    }

    /// How long preparing and laying it out took.
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }
}

/// Lay out, with the thread and off the UI thread, the messages that will
/// be shown as designed as it opens (expanded by default, an HTML part of
/// at most [`PRELAY_MAX_BYTES`], not known to be too slow), within
/// [`slow::PRELAY_BUDGET`] for them all: what does not fit is laid out on
/// demand once the thread is on screen.
pub fn prelay(mut thread: LoadedThread, prelay: Option<&Prelay>) -> LoadedThread {
    let Some(prelay) = prelay else {
        return thread;
    };
    let until = Instant::now() + slow::PRELAY_BUDGET;
    let expanded = super::default_expanded(&thread.detail);
    thread.prelaid = thread
        .messages
        .iter()
        .zip(&thread.detail.messages)
        .zip(expanded)
        .map(|((display, entry), open)| {
            let html = display
                .html
                .as_ref()
                .filter(|html| html.len() <= PRELAY_MAX_BYTES);
            let html = html.filter(|_| open)?;
            if prelay
                .skip
                .contains(&slow::key(entry.message.account_id, &entry.message.id))
                || Instant::now() >= until
            {
                return None;
            }
            let started = Instant::now();
            let prepared = Arc::new(guarded(|| rumomail_html::prepare(html))?);
            let layout = guarded(|| {
                rumomail_html::layout(
                    &prepared,
                    prelay.width,
                    &prelay.measure,
                    &|_| None,
                    rumomail_html::Budget::until(until),
                )
            })?
            .ok()?;
            Some(Arc::new(Prelaid {
                prepared,
                layout: Arc::new(layout),
                width: prelay.width,
                elapsed: started.elapsed(),
            }))
        })
        .collect();
    thread
}

/// `work`'s result, or `None` if it panicked. Mail HTML is untrusted
/// input to third-party parsers; a panic in a background task (or a
/// render) aborts the whole app, so each step is caught and the message
/// falls back to readable (or to its own colours).
pub(super) fn guarded<T>(work: impl FnOnce() -> T) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).ok()
}

/// A layout with its colours remapped for a dark page.
struct DarkLayout {
    /// The layout it was made from (by pointer).
    source: Arc<Layout>,
    palette: DarkPalette,
    layout: Arc<Layout>,
    /// What the page is drawn on.
    page: Rgba,
}

/// What a darkened page is mapped towards: the card it sits on and the
/// app's text.
pub fn dark_palette(theme: &Theme) -> DarkPalette {
    DarkPalette {
        surface: to_rgba(crate::theme::composite(theme.surface, theme.background)),
        text: to_rgba(theme.text),
    }
}

fn to_rgba(color: gpui::Hsla) -> Rgba {
    let rgba = gpui::Rgba::from(color);
    let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
    Rgba {
        r: byte(rgba.r),
        g: byte(rgba.g),
        b: byte(rgba.b),
        a: byte(rgba.a),
    }
}

/// How a sender is remembered for "Show original colours".
pub(super) fn sender_key(entry: &rumomail_core::MessageWithBody) -> String {
    entry.message.from.email.trim().to_lowercase()
}

/// One laid-out width of a document.
struct Laid {
    width: f32,
    /// [`Doc::epoch`] it was laid out with.
    epoch: u64,
    layout: Arc<Layout>,
}

/// One message shown as designed.
struct Doc {
    id: u64,
    /// Made with remote images allowed.
    remote: bool,
    account: AccountId,
    attachments: Arc<[Attachment]>,
    prepared: Option<Arc<Prepared>>,
    _prepare: Option<Task<()>>,
    /// The width the element was last drawn at.
    width: Option<f32>,
    /// Most recent first.
    layouts: Vec<Laid>,
    /// The layout drawn now.
    shown: Option<Arc<Layout>>,
    /// [`Doc::shown`] darkened, once it was drawn darkened.
    dark: Option<DarkLayout>,
    /// The layout running now (at most one per message).
    job: Option<Task<()>>,
    /// Bumped when an image arrives (its size can change the layout).
    epoch: u64,
    images: Rc<HashMap<String, ImageState>>,
    image_tasks: Vec<Task<()>>,
    image_bytes: usize,
    view: Rc<RefCell<ViewState>>,
    /// When the document was asked for, until its first layout is ready.
    opened: Option<Instant>,
    /// How long the first layout took to be ready (prepare + layout).
    pub(super) first_layout: Option<Duration>,
}

impl Doc {
    fn laid(&self, width: f32) -> Option<&Laid> {
        self.layouts
            .iter()
            .find(|laid| (laid.width - width).abs() <= 0.5 && laid.epoch == self.epoch)
    }

    fn blocked_images(&self) -> usize {
        self.images
            .values()
            .filter(|state| matches!(state, ImageState::Blocked))
            .count()
    }
}

impl Reader {
    /// Whether message `index` of `thread` is shown as designed: it has an
    /// HTML part to show, it did not fail, and the setting (or the
    /// message's own choice) says so.
    pub(super) fn shows_designed_in(&self, thread: &LoadedThread, index: usize) -> bool {
        let (Some(display), Some(entry)) = (
            thread.messages.get(index),
            thread.detail.messages.get(index),
        ) else {
            return false;
        };
        let id = &entry.message.id;
        display.html.is_some()
            && !self.designed.failed.contains(id)
            && !self
                .designed
                .slow
                .contains(&slow::key(entry.message.account_id, id))
            && self
                .designed
                .choice
                .get(id)
                .copied()
                .unwrap_or(self.designed.by_default)
    }

    /// Whether message `index` is shown as designed (full HTML).
    pub fn shows_designed(&self, index: usize) -> bool {
        self.thread
            .as_deref()
            .is_some_and(|thread| self.shows_designed_in(thread, index))
    }

    /// Whether message `index` can switch between the readable view and
    /// the designed one.
    pub fn can_show_designed(&self, index: usize) -> bool {
        self.thread.as_deref().is_some_and(|thread| {
            thread
                .messages
                .get(index)
                .is_some_and(|display| display.html.is_some())
        })
    }

    fn designed_doc(&self, index: usize) -> Option<&Doc> {
        let id = &self
            .thread
            .as_deref()?
            .detail
            .messages
            .get(index)?
            .message
            .id;
        self.designed.docs.get(id)
    }

    /// The layout message `index` is drawn with, once there is one.
    pub fn designed_layout(&self, index: usize) -> Option<Arc<Layout>> {
        self.designed_doc(index)?.shown.clone()
    }

    /// Whether message `index` is drawn darkened: it is shown as designed,
    /// the appearance is dark, "Darken emails in dark mode" is on and its
    /// sender is not kept in original colours.
    pub fn designed_darkened(&self, index: usize) -> bool {
        self.thread
            .as_deref()
            .is_some_and(|thread| self.darkens_in(thread, index))
    }

    fn darkens_in(&self, thread: &LoadedThread, index: usize) -> bool {
        self.designed.darken
            && self.shows_designed_in(thread, index)
            && thread
                .detail
                .messages
                .get(index)
                .is_some_and(|entry| !self.designed.originals.contains(&sender_key(entry)))
    }

    /// What message `index` was last drawn with: the layout (darkened or
    /// as designed) and the colour of the page under it.
    pub fn designed_painted(&self, index: usize) -> Option<(Arc<Layout>, Rgba)> {
        let doc = self.designed_doc(index)?;
        let shown = doc.shown.clone()?;
        if self.designed_darkened(index)
            && let Some(dark) = doc
                .dark
                .as_ref()
                .filter(|dark| Arc::ptr_eq(&dark.source, &shown))
        {
            return Some((dark.layout.clone(), dark.page));
        }
        Some((shown, rumomail_html::dark::CANVAS))
    }

    /// Whether the sender of message `index` is kept in original colours.
    pub fn sender_shows_original(&self, index: usize) -> bool {
        self.thread.as_deref().is_some_and(|thread| {
            thread
                .detail
                .messages
                .get(index)
                .is_some_and(|entry| self.designed.originals.contains(&sender_key(entry)))
        })
    }

    /// The message the toolbar's view buttons speak for: the one at the
    /// cursor when it has HTML, else the first one that does.
    fn conversation_html_index(&self) -> Option<usize> {
        let thread = self.thread.as_deref()?;
        let html = |index: &usize| {
            thread
                .messages
                .get(*index)
                .is_some_and(|display| display.html.is_some())
        };
        Some(self.message_cursor)
            .filter(html)
            .or_else(|| (0..thread.messages.len()).find(html))
    }

    /// What the toolbar's sun / moon button shows: `None` when it is not
    /// offered (light mode, the setting off, nothing shown as designed);
    /// else whether the message it speaks for is darkened.
    pub fn conversation_darkened(&self) -> Option<bool> {
        if !self.designed.darken || self.conversation_designed() != Some(true) {
            return None;
        }
        Some(self.designed_darkened(self.conversation_html_index()?))
    }

    /// The sun / moon button (`shift-d`): keep the sender of the message
    /// it speaks for in its original colours, or darken its mail again.
    /// Remembered per sender.
    pub fn toggle_original_colors(&mut self, cx: &mut Context<Self>) {
        if self.conversation_darkened().is_none() {
            return;
        }
        let Some(thread) = self.thread.clone() else {
            return;
        };
        let Some(entry) = self
            .conversation_html_index()
            .and_then(|index| thread.detail.messages.get(index))
        else {
            return;
        };
        let sender = sender_key(entry);
        if sender.is_empty() {
            return;
        }
        let original = !self.designed.originals.remove(&sender);
        if original {
            self.designed.originals.insert(sender.clone());
        }
        let originals = self.designed.originals.clone();
        crate::persist::update(cx, |state| state.original_colors = originals);
        let message = if original {
            format!("Mail from {sender} keeps its original colours")
        } else {
            format!("Mail from {sender} is darkened again")
        };
        crate::ui::components::toast::show(crate::ui::components::toast::Toast::new(message), cx);
        cx.notify();
    }

    /// The laid-out height of message `index` (app pixels), once known.
    pub fn designed_height(&self, index: usize) -> Option<f32> {
        Some(self.designed_layout(index)?.height)
    }

    /// What the reader knows about each image of message `index`.
    pub fn designed_images(&self, index: usize) -> HashMap<String, ImageState> {
        self.designed_doc(index)
            .map(|doc| (*doc.images).clone())
            .unwrap_or_default()
    }

    /// How long message `index` took from being asked for to its first
    /// layout (prepare and layout, both off the UI thread).
    pub fn designed_open_time(&self, index: usize) -> Option<Duration> {
        self.designed_doc(index)?.first_layout
    }

    /// The text selected in message `index`, if any.
    pub fn designed_selection(&self, index: usize) -> Option<String> {
        let doc = self.designed_doc(index)?;
        let layout = doc.shown.as_ref()?;
        doc.view.borrow().selected_text(layout)
    }

    /// Select from `start` to `end` (text items and byte offsets) in
    /// message `index`, as a drag would (tests).
    pub fn select_designed(&mut self, index: usize, start: element::Caret, end: element::Caret) {
        if let Some(doc) = self.designed_doc(index) {
            doc.view.borrow_mut().selection = Some((start, end));
        }
    }

    /// What the toolbar's Designed / Readable switch shows: `None` when no
    /// message of the conversation has HTML; else whether it reads as
    /// designed (the message at the cursor when it has HTML, else the
    /// first one that does).
    pub fn conversation_designed(&self) -> Option<bool> {
        let thread = self.thread.as_deref()?;
        let index = self.conversation_html_index()?;
        Some(self.shows_designed_in(thread, index))
    }

    /// The toolbar switch: every HTML message of the conversation as
    /// designed (`true`) or in the readable view.
    pub fn set_conversation_designed(&mut self, designed: bool, cx: &mut Context<Self>) {
        let Some(thread) = self.thread.clone() else {
            return;
        };
        for (display, entry) in thread.messages.iter().zip(&thread.detail.messages) {
            if display.html.is_some() {
                // Asking again after a failure tries again.
                self.designed.failed.remove(&entry.message.id);
                // Even a message that was too slow ("Show designed anyway").
                if designed {
                    self.force_designed(slow::key(entry.message.account_id, &entry.message.id), cx);
                }
            }
        }
        // The switch is the user's preference, not a one-off: every
        // conversation opens this way from now on (the same setting as
        // Settings > Reading > "Show emails as designed"), and earlier
        // per-message choices give way to it.
        self.designed.choice.clear();
        self.designed.by_default = designed;
        crate::ui::settings::prefs::update_config(cx, |config| {
            config.reading.full_html = designed;
        });
        cx.notify();
    }

    /// "Show as designed" / "Readable view" on message `index`.
    pub fn toggle_designed(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.can_show_designed(index) {
            return;
        }
        let Some(thread) = self.thread.clone() else {
            return;
        };
        let now = self.shows_designed_in(&thread, index);
        let entry = &thread.detail.messages[index];
        let id = entry.message.id.clone();
        self.message_cursor = index;
        // Asking again after a failure tries again (even one that was too
        // slow: "Show designed anyway").
        self.designed.failed.remove(&id);
        if !now {
            self.force_designed(slow::key(entry.message.account_id, &id), cx);
        }
        self.designed.choice.insert(id, !now);
        cx.notify();
    }

    /// What [`prelay`] needs, when HTML mail opens as designed and the
    /// pane's width is known.
    pub(super) fn designed_prelay(&mut self, cx: &mut App) -> Option<Prelay> {
        let reading = &AppState::get(cx).config.reading;
        let width = self.pane_width - 2. * CARD_INSET;
        (reading.full_html && width > 1.).then(|| Prelay {
            width,
            measure: measure::GpuiMeasure::new(cx),
            skip: Arc::new(self.prelay_skipped(cx)),
        })
    }

    /// Before the rows are built: the settings as they are now.
    pub(super) fn sync_designed_settings(&mut self, cx: &App) {
        let reading = &AppState::get(cx).config.reading;
        self.designed.by_default = reading.full_html;
        self.designed.remote = reading.load_remote_images;
        self.designed.darken = reading.darken_emails && Theme::get(cx).dark;
        self.designed.slow.load(cx);
        if !self.designed.originals_loaded {
            self.designed.originals_loaded = true;
            self.designed.originals = crate::persist::get(cx).original_colors;
            // Screenshots of "Show original colours" (nothing is saved in
            // a screenshot run): the sender named here starts original.
            #[cfg(feature = "screenshot")]
            if let Ok(sender) = rumomail_core::config::env::var_result("RUMOMAIL_ORIGINAL_COLORS") {
                self.designed.originals.insert(sender.trim().to_lowercase());
            }
        }
    }

    /// After the rows are built: drop the documents no row shows any more
    /// (collapsed, switched to readable, other conversation) or made with
    /// the other remote-images setting.
    pub(super) fn release_designed(&mut self) {
        let wanted: HashSet<MessageId> = match &self.thread {
            Some(thread) => self
                .rows
                .iter()
                .filter_map(|row| match row {
                    ReaderRow::Designed(index) => thread
                        .detail
                        .messages
                        .get(*index)
                        .map(|entry| entry.message.id.clone()),
                    _ => None,
                })
                .collect(),
            None => HashSet::new(),
        };
        let remote = self.designed.remote;
        self.designed
            .docs
            .retain(|id, doc| wanted.contains(id) && doc.remote == remote);
    }

    /// Start preparing message `index`'s document (off the UI thread).
    fn ensure_designed(
        &mut self,
        thread: &Arc<LoadedThread>,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        let (Some(display), Some(entry)) = (
            thread.messages.get(index),
            thread.detail.messages.get(index),
        ) else {
            return;
        };
        let id = entry.message.id.clone();
        if self.designed.docs.contains_key(&id) {
            return;
        }
        let Some(html) = display.html.clone() else {
            return;
        };
        self.designed.next_id += 1;
        let doc_id = self.designed.next_id;
        // Laid out with the thread: ready now.
        if let Some(prelaid) = thread.prelaid.get(index).cloned().flatten() {
            let wanted = prelaid.layout.images.clone();
            let mut doc = self.new_doc(doc_id, entry, None);
            doc.prepared = Some(prelaid.prepared.clone());
            doc.width = Some(prelaid.width);
            doc.layouts.push(Laid {
                width: prelaid.width,
                epoch: 0,
                layout: prelaid.layout.clone(),
            });
            doc.shown = Some(prelaid.layout.clone());
            doc.opened = None;
            doc.first_layout = Some(prelaid.elapsed);
            self.designed.docs.insert(id.clone(), doc);
            self.load_designed_images(&id, wanted, cx);
            return;
        }
        let message = id.clone();
        let task = cx.spawn(async move |this, cx| {
            let prepared = cx
                .background_spawn(
                    async move { guarded(|| rumomail_html::prepare(&html)).map(Arc::new) },
                )
                .await;
            this.update(cx, |this, cx| {
                let Some(doc) = this.designed.docs.get_mut(&message) else {
                    return;
                };
                if doc.id != doc_id {
                    return;
                }
                let Some(prepared) = prepared else {
                    tracing::warn!(
                        "a message shown as designed could not be prepared; shown readable"
                    );
                    this.designed.docs.remove(&message);
                    this.designed.failed.insert(message.clone());
                    cx.notify();
                    return;
                };
                doc.prepared = Some(prepared);
                this.lay_out_designed(&message, cx);
            })
            .ok();
        });
        let doc = self.new_doc(doc_id, entry, Some(task));
        self.designed.docs.insert(id, doc);
    }

    fn new_doc(
        &self,
        id: u64,
        entry: &rumomail_core::MessageWithBody,
        prepare: Option<Task<()>>,
    ) -> Doc {
        Doc {
            id,
            remote: self.designed.remote,
            account: entry.message.account_id,
            attachments: entry.message.attachments.clone().into(),
            prepared: None,
            _prepare: prepare,
            width: None,
            layouts: Vec::new(),
            shown: None,
            dark: None,
            job: None,
            epoch: 0,
            images: Rc::default(),
            image_tasks: Vec::new(),
            image_bytes: 0,
            view: Rc::default(),
            opened: Some(Instant::now()),
            first_layout: None,
        }
    }

    /// The element of `message` was drawn `width` wide.
    fn designed_width(&mut self, message: &MessageId, width: f32, cx: &mut Context<Self>) {
        let Some(doc) = self.designed.docs.get_mut(message) else {
            return;
        };
        if doc.width.is_some_and(|known| (known - width).abs() <= 0.5) {
            return;
        }
        doc.width = Some(width);
        self.lay_out_designed(message, cx);
    }

    /// Make `message`'s layout current: a kept one for this width and
    /// these images, or a new one (background). One layout runs at a time
    /// per message; when it ends this runs again, so the latest width wins.
    fn lay_out_designed(&mut self, message: &MessageId, cx: &mut Context<Self>) {
        let Some(doc) = self.designed.docs.get_mut(message) else {
            return;
        };
        let (Some(prepared), Some(width)) = (doc.prepared.clone(), doc.width) else {
            return;
        };
        if doc.job.is_some() {
            return;
        }
        if let Some(laid) = doc.laid(width) {
            if !doc
                .shown
                .as_ref()
                .is_some_and(|shown| Arc::ptr_eq(shown, &laid.layout))
            {
                doc.shown = Some(laid.layout.clone());
                self.designed_resized(message, cx);
            }
            return;
        }
        let epoch = doc.epoch;
        let sizes: HashMap<String, (f32, f32)> = doc
            .images
            .iter()
            .filter_map(|(src, state)| match state {
                ImageState::Ready(picture) => {
                    Some((src.clone(), (picture.width as f32, picture.height as f32)))
                }
                _ => None,
            })
            .collect();
        let measure = measure::GpuiMeasure::new(cx);
        let doc_id = doc.id;
        let account = doc.account;
        let budget = slow::on_demand_budget(
            prepared.html.len(),
            self.designed.slow.forced(&slow::key(account, message)),
        );
        let message = message.clone();
        doc.job = Some(cx.spawn(async move |this, cx| {
            let laid = cx
                .background_spawn(async move {
                    guarded(|| {
                        rumomail_html::layout(
                            &prepared,
                            width,
                            &measure,
                            &|src| sizes.get(src).copied(),
                            budget,
                        )
                    })
                    .unwrap_or_else(|| {
                        Err(rumomail_html::Error::Document("the layout panicked".into()))
                    })
                })
                .await;
            this.update(cx, |this, cx| {
                let Some(doc) = this.designed.docs.get_mut(&message) else {
                    return;
                };
                if doc.id != doc_id {
                    return;
                }
                doc.job = None;
                match laid {
                    Ok(layout) => {
                        let layout = Arc::new(layout);
                        let wanted = layout.images.clone();
                        doc.layouts.insert(
                            0,
                            Laid {
                                width,
                                epoch,
                                layout: layout.clone(),
                            },
                        );
                        doc.layouts.truncate(LAYOUTS_KEPT);
                        doc.shown = Some(layout);
                        if let Some(opened) = doc.opened.take() {
                            doc.first_layout = Some(opened.elapsed());
                            tracing::debug!(
                                elapsed = ?doc.first_layout,
                                "a message shown as designed is laid out"
                            );
                        }
                        this.load_designed_images(&message, wanted, cx);
                        this.designed_resized(&message, cx);
                        // The width may have changed meanwhile.
                        this.lay_out_designed(&message, cx);
                    }
                    Err(error) => {
                        this.designed.docs.remove(&message);
                        if error.is_too_slow() {
                            this.designed_too_slow_now(account, &message, &error, cx);
                        } else if matches!(error, rumomail_html::Error::Busy) {
                            this.designed_engine_busy(account, &message, cx);
                        } else {
                            tracing::warn!(
                                %error,
                                "a message shown as designed fell back to readable"
                            );
                            this.designed.failed.insert(message.clone());
                            cx.notify();
                        }
                    }
                }
            })
            .ok();
        }));
    }

    /// `message`'s layout changed: its row is measured again.
    fn designed_resized(&mut self, message: &MessageId, cx: &mut Context<Self>) {
        let index = self.thread.as_deref().and_then(|thread| {
            thread
                .detail
                .messages
                .iter()
                .position(|entry| &entry.message.id == message)
        });
        if let Some(ix) = index.and_then(|index| {
            self.rows
                .iter()
                .position(|row| *row == ReaderRow::Designed(index))
        }) {
            self.list.remeasure_items(ix..ix + 1);
        }
        cx.notify();
    }

    /// Start loading the images `srcs` of `message` it has not asked for.
    fn load_designed_images(
        &mut self,
        message: &MessageId,
        srcs: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let service = self.service.clone();
        let cancel = self.cancel.clone();
        let remote = images::remote(cx);
        let Some(doc) = self.designed.docs.get_mut(message) else {
            return;
        };
        let mut added = false;
        for src in srcs {
            if doc.images.contains_key(&src) {
                continue;
            }
            if doc.images.len() >= images::MAX_IMAGES_PER_MESSAGE {
                break;
            }
            let state = match images::classify(&src, &doc.attachments, doc.remote) {
                Source::Blocked => ImageState::Blocked,
                Source::Unsupported => ImageState::Failed,
                source => {
                    let bytes: Task<rumomail_core::Result<Vec<u8>>> = match source {
                        Source::Data => {
                            let src = src.clone();
                            cx.background_spawn(async move { images::data_bytes(&src) })
                        }
                        Source::Inline { part_id, size } => {
                            let (service, cancel) = (service.clone(), cancel.clone());
                            let (account, message) = (doc.account, message.clone());
                            cx.background_spawn(async move {
                                images::inline_bytes(
                                    service.as_ref(),
                                    account,
                                    &message,
                                    &part_id,
                                    size,
                                    &cancel,
                                )
                            })
                        }
                        Source::Remote(url) => {
                            let receiver = remote.fetch(&url);
                            cx.background_spawn(async move {
                                receiver.recv().await.unwrap_or_else(|_| {
                                    Err(rumomail_core::Error::invalid("image fetch ended"))
                                })
                            })
                        }
                        Source::Blocked | Source::Unsupported => unreachable!(),
                    };
                    let (doc_id, message, src) = (doc.id, message.clone(), src.clone());
                    doc.image_tasks.push(cx.spawn(async move |this, cx| {
                        let bytes = bytes.await;
                        let decoded = cx
                            .background_spawn(async move {
                                let bytes = bytes?;
                                let length = bytes.len();
                                images::decode(&bytes).map(|picture| (picture, length))
                            })
                            .await;
                        this.update(cx, |this, cx| {
                            this.designed_image_arrived(&message, doc_id, src, decoded, cx);
                        })
                        .ok();
                    }));
                    ImageState::Loading
                }
            };
            Rc::make_mut(&mut doc.images).insert(src, state);
            added = true;
        }
        if added {
            cx.notify();
        }
    }

    fn designed_image_arrived(
        &mut self,
        message: &MessageId,
        doc_id: u64,
        src: String,
        decoded: rumomail_core::Result<(images::Picture, usize)>,
        cx: &mut Context<Self>,
    ) {
        let Some(doc) = self.designed.docs.get_mut(message) else {
            return;
        };
        if doc.id != doc_id {
            return;
        }
        let state = match decoded {
            Ok((picture, length)) if doc.image_bytes + length <= images::MAX_MESSAGE_BYTES => {
                doc.image_bytes += length;
                ImageState::Ready(picture)
            }
            Ok(_) => {
                tracing::debug!("a message's images are over their budget");
                ImageState::Failed
            }
            Err(error) => {
                tracing::debug!(%error, "an image of a message shown as designed was not loaded");
                ImageState::Failed
            }
        };
        let ready = matches!(state, ImageState::Ready(_));
        Rc::make_mut(&mut doc.images).insert(src, state);
        if ready {
            // Its size can move everything under it: lay out again. Images
            // that arrive while that runs are taken by the next one (one
            // layout at a time per message).
            doc.epoch += 1;
            self.lay_out_designed(message, cx);
        }
        cx.notify();
    }

    /// Remote images message `index` did not load ("Load remote images"
    /// off), once known.
    pub(super) fn designed_blocked_images(&self, index: usize) -> Option<usize> {
        Some(self.designed_doc(index)?.blocked_images())
    }

    /// The body of a message shown as designed: the laid-out page on its
    /// white card, as tall as the content (a placeholder until then).
    pub(super) fn render_designed(
        &mut self,
        thread: &Arc<LoadedThread>,
        index: usize,
        focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let _ = window;
        self.ensure_designed(thread, index, cx);
        let theme = Theme::get(cx).clone();
        let Some(message) = thread
            .detail
            .messages
            .get(index)
            .map(|entry| entry.message.id.clone())
        else {
            return div().into_any_element();
        };
        let darken = self.darkens_in(thread, index);
        // Darkened: the remapped copy of the layout (made once per layout
        // and palette), on a page the colour of the card.
        let mut page_color = theme.mail_page;
        if darken {
            let palette = dark_palette(&theme);
            page_color = element::color(palette.surface);
            if let Some(doc) = self.designed.docs.get_mut(&message)
                && let Some(shown) = doc.shown.clone()
            {
                let fresh = doc.dark.as_ref().is_some_and(|dark| {
                    Arc::ptr_eq(&dark.source, &shown) && dark.palette == palette
                });
                if !fresh {
                    // A panic here would take the app down: the mail keeps
                    // its own colours instead.
                    let (layout, page) = match guarded(|| rumomail_html::darken(&shown, &palette)) {
                        Some(darkened) => (Arc::new(darkened.layout), darkened.page),
                        None => (shown.clone(), rumomail_html::dark::CANVAS),
                    };
                    doc.dark = Some(DarkLayout {
                        source: shown,
                        palette,
                        layout,
                        page,
                    });
                }
                if let Some(dark) = &doc.dark {
                    page_color = element::color(dark.page);
                }
            }
        }
        let doc = self.designed.docs.get(&message);
        let layout = doc.and_then(|doc| match (&doc.dark, &doc.shown) {
            (Some(dark), Some(shown)) if darken && Arc::ptr_eq(&dark.source, shown) => {
                Some(dark.layout.clone())
            }
            (_, shown) => shown.clone(),
        });
        let view = doc.map(|doc| doc.view.clone()).unwrap_or_default();
        let paint = Paint {
            images: doc.map(|doc| doc.images.clone()).unwrap_or_default(),
            fonts: measure::FontRegistry::global(cx),
            missing_image: theme.mail_page_placeholder,
            selection: theme.mail_page_selection,
            clear: theme.clear,
            dark: darken,
            veil: theme.mail_page_dark_veil,
            plate: theme.mail_page_dark_plate,
        };
        let entity = cx.entity().downgrade();
        let width_message = message.clone();
        let on_width: element::OnWidth = Rc::new(move |width, _, cx| {
            entity
                .update(cx, |this, cx| {
                    this.designed_width(&width_message, width, cx)
                })
                .ok();
        });
        let on_link: element::OnLink = Rc::new(body::open_link);
        // Where a hovered link really goes, under it (as the readable
        // view's link tooltip).
        let hovered = layout.as_ref().and_then(|layout| {
            let (link, rect) = view.borrow().hovered?;
            let href = &layout.links.get(link)?.href;
            Some((body::link_tooltip("", href), rect, layout.scale))
        });
        let loading = layout.is_none();
        let page = DesignedBody::new(
            ("message-designed-body", index),
            layout,
            PLACEHOLDER_HEIGHT,
            paint,
            view,
            on_width,
            on_link,
        );
        div()
            .mx(super::CARD_MARGIN)
            .px(PAGE_PADDING)
            .pb(PAGE_PADDING)
            .border_l_1()
            .border_r_1()
            .border_color(self.card_ring(index, focused, &theme))
            .bg(theme.surface)
            .child(
                div()
                    .id(("message-designed", index))
                    .debug_selector(|| "message-designed".to_owned())
                    .role(Role::Document)
                    .aria_label("Message as designed")
                    .relative()
                    .w_full()
                    .rounded(radius::SM)
                    .bg(page_color)
                    .child(page)
                    .when(loading, |page| {
                        page.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(text::SM)
                                .text_color(if darken {
                                    theme.text_muted
                                } else {
                                    theme.mail_page_text
                                })
                                .child(a11y::text(("message-designed-loading", index), "Loading…")),
                        )
                    })
                    .children(hovered.map(|(tip, rect, scale)| {
                        div()
                            .absolute()
                            .left(px(rect.x * scale))
                            .top(px(rect.bottom() * scale + 4.))
                            .max_w(px(480.))
                            .px(space::S2)
                            .py(space::S1)
                            .rounded(radius::SM)
                            .bg(theme.elevated)
                            .border_1()
                            .border_color(theme.border)
                            .text_size(text::XS)
                            .text_color(theme.text)
                            .shadow_md()
                            .child(tip)
                    })),
            )
            .into_any_element()
    }
}
