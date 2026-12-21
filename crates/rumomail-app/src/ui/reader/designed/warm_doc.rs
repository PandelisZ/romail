//! What warming (`super::super::warm`) needs from full HTML, in one
//! place: every layout it runs, the tracking-pixel rule, and turning a
//! warmed page into the reader's document and back.
//!
//! Warming lays a message out the way opening it would, so that opening it
//! has nothing left to do, but it is a guest of the layout engine:
//!
//! * Every layout yields ([`warm_budget`], `rumomail_html::Budget::yields`):
//!   it waits [`WARM_WAIT`] at most for the engine, does not start while a
//!   layout of the open conversation is waiting for it, and stops at once
//!   when one starts waiting. That is "not now" ([`Outcome::NotNow`]):
//!   warming ends its round, marks nothing, and starts again with the next
//!   cursor move or load (never a retry loop).
//! * It runs as long as a layout on demand may ([`slow::on_demand_budget`])
//!   and reports mail too slow for that the same way
//!   ([`Outcome::TooSlow`]): it joins the slow set ([`super::slow`]), so
//!   the message opens readable with its note at once instead of spending
//!   the two seconds then. Messages already in the set are not laid out.
//! * A layout that fails otherwise (or panics) leaves the message not
//!   warmed: it is laid out when opened, as before.
//! * A message whose first layout was slow ([`SLOW_LAYOUT`]) gets no further
//!   layouts from warming (no probe for tracking pixels, no second layout
//!   with its images' sizes).

use super::{DarkLayout, Doc, Laid, LoadedThread, Prelaid, Prelay, guarded, measure, slow};
use crate::ui::reader::Reader;
use crate::ui::reader::warm::WarmDoc;
use gpui::Context;
use rumomail_core::{AccountId, MessageId};
use rumomail_html::{Budget, DarkPalette, Layout, Prepared, Rgba};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::images::ImageState;

/// A message whose first layout took longer than this is not warmed any
/// further (no probe, no second layout): it is laid out when opened.
pub(in crate::ui::reader) const SLOW_LAYOUT: Duration = Duration::from_millis(100);

/// Longest a warm layout waits for the engine while another layout holds
/// it.
pub(in crate::ui::reader) const WARM_WAIT: Duration = Duration::from_millis(50);

impl Prelay {
    pub(in crate::ui::reader) fn width(&self) -> f32 {
        self.width
    }

    pub(in crate::ui::reader) fn measure(&self) -> &measure::GpuiMeasure {
        &self.measure
    }
}

impl Prelaid {
    pub(in crate::ui::reader) fn prepared(&self) -> &Arc<Prepared> {
        &self.prepared
    }

    pub(in crate::ui::reader) fn width(&self) -> f32 {
        self.width
    }
}

/// The budget of a warm layout of an HTML document `bytes` long: as long
/// as a layout on demand, but yielding to it and hardly waiting.
pub(in crate::ui::reader) fn warm_budget(bytes: usize) -> Budget {
    Budget {
        wait: WARM_WAIT,
        yields: true,
        ..slow::on_demand_budget(bytes, false)
    }
}

/// How a warm layout went.
pub(in crate::ui::reader) enum Outcome {
    Done(Layout),
    /// The engine is the open conversation's now: try again later.
    NotNow,
    /// Too slow for a layout on demand: the message belongs in the slow
    /// set.
    TooSlow(rumomail_html::Error),
    /// Broken (or a panic): not warmed.
    Failed,
}

/// Whether warming may lay `prelaid` out again (its first layout was
/// quick).
pub(in crate::ui::reader) fn warmable(prelaid: &Prelaid) -> bool {
    prelaid.elapsed <= SLOW_LAYOUT
}

/// One warm layout ([`warm_budget`]). Blocking (background).
pub(in crate::ui::reader) fn lay_out(
    prepared: &Prepared,
    width: f32,
    measure: &measure::GpuiMeasure,
    image_size: &dyn Fn(&str) -> Option<(f32, f32)>,
) -> Outcome {
    let budget = warm_budget(prepared.html.len());
    match guarded(|| rumomail_html::layout(prepared, width, measure, image_size, budget)) {
        Some(Ok(layout)) => Outcome::Done(layout),
        Some(Err(rumomail_html::Error::Busy | rumomail_html::Error::GaveWay)) => Outcome::NotNow,
        Some(Err(error)) if error.is_too_slow() => Outcome::TooSlow(error),
        _ => Outcome::Failed,
    }
}

/// What [`lay_out_thread`] found besides the layouts.
#[derive(Default)]
pub(in crate::ui::reader) struct ThreadLaid {
    /// Messages too slow to lay out: for the slow set.
    pub too_slow: Vec<(AccountId, MessageId, rumomail_html::Error)>,
    /// The engine was wanted for the open conversation: the rest was not
    /// laid out.
    pub not_now: bool,
}

/// Lay out, as opening it would, the messages of `thread` that open as
/// designed ([`super::prelay`]'s, at any size, and with a layout on
/// demand's budget): into `thread.prelaid`. Messages in the slow set are
/// left out. Blocking (background).
pub(in crate::ui::reader) fn lay_out_thread(
    thread: &mut LoadedThread,
    prelay: &Prelay,
) -> ThreadLaid {
    let mut found = ThreadLaid::default();
    let expanded = crate::ui::reader::default_expanded(&thread.detail);
    let mut prelaid = Vec::with_capacity(thread.messages.len());
    for ((display, entry), open) in thread
        .messages
        .iter()
        .zip(&thread.detail.messages)
        .zip(expanded)
    {
        let account = entry.message.account_id;
        let id = &entry.message.id;
        let html = display
            .html
            .as_ref()
            .filter(|_| open && !found.not_now && !prelay.skip.contains(&slow::key(account, id)));
        let Some(html) = html else {
            prelaid.push(None);
            continue;
        };
        let started = Instant::now();
        let Some(prepared) = guarded(|| rumomail_html::prepare(html)).map(Arc::new) else {
            prelaid.push(None);
            continue;
        };
        prelaid.push(
            match lay_out(&prepared, prelay.width, &prelay.measure, &|_| None) {
                Outcome::Done(layout) => Some(Arc::new(Prelaid {
                    prepared,
                    layout: Arc::new(layout),
                    width: prelay.width,
                    elapsed: started.elapsed(),
                })),
                Outcome::NotNow => {
                    found.not_now = true;
                    None
                }
                Outcome::TooSlow(error) => {
                    found.too_slow.push((account, id.clone(), error));
                    None
                }
                Outcome::Failed => None,
            },
        );
    }
    thread.prelaid = prelaid;
    found
}

/// `layout` darkened towards `palette`; `None` when that fails.
pub(in crate::ui::reader) fn darkened(
    layout: &Layout,
    palette: DarkPalette,
) -> Option<(DarkPalette, Arc<Layout>, Rgba)> {
    let darkened = guarded(|| rumomail_html::darken(layout, &palette))?;
    Some((palette, Arc::new(darkened.layout), darkened.page))
}

fn is_remote(src: &str) -> bool {
    let lower = src.trim().to_ascii_lowercase();
    ["https://", "http://", "//"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
}

/// The remote images of `prelaid` that may be fetched before the message
/// is opened: those drawn larger than a tracking pixel.
///
/// The readable renderer's rule (`rumomail_gmail::mime::render::html`)
/// treats an image with a declared side of 2 px or less as a tracking
/// pixel or spacer. Here the page is laid out once more with every image
/// pretending to be 1x1: an image keeps that size unless the mail itself
/// gives it a larger one on both sides (a declared side keeps the other in
/// proportion), so a pixel with `width=1 height=1`, an image with no size
/// at all, one hidden (`display:none`, inside a box of no size) and a
/// spacer all stay at 2 px or less and are never fetched early. They load,
/// as before, when the message is opened. Nothing when the probe fails or
/// the page was slow to lay out. Blocking (background).
pub(in crate::ui::reader) fn early_remote(
    prelaid: &Prelaid,
    measure: &measure::GpuiMeasure,
) -> HashSet<String> {
    if !warmable(prelaid) || !prelaid.layout.images.iter().any(|src| is_remote(src)) {
        return HashSet::new();
    }
    let Outcome::Done(probe) = lay_out(&prelaid.prepared, prelaid.width, measure, &|_| {
        Some((1., 1.))
    }) else {
        return HashSet::new();
    };
    let mut big = HashSet::new();
    let mut small = HashSet::new();
    for item in &probe.items {
        if let rumomail_html::Item::Image { src, rect, .. } = item {
            if rect.width > 2. && rect.height > 2. {
                big.insert(src.clone());
            } else {
                small.insert(src.clone());
            }
        }
    }
    // Drawn small anywhere (the same pixel also drawn large elsewhere):
    // still a pixel.
    big.retain(|src| !small.contains(src) && is_remote(src));
    big
}

impl Reader {
    /// Warming found `message` too slow to lay out: into the slow set, as
    /// a layout on demand would have put it (it opens readable with the
    /// note).
    pub(in crate::ui::reader) fn warm_found_too_slow(
        &mut self,
        account: AccountId,
        message: &MessageId,
        error: &rumomail_html::Error,
        cx: &mut Context<Self>,
    ) {
        if !self.designed.slow.contains(&slow::key(account, message)) {
            self.designed_too_slow_now(account, message, error, cx);
        }
    }

    /// Message `entry`'s document as warming made it ([`WarmDoc`]): laid
    /// out at its width with its images and, when it is darkened,
    /// darkened. It becomes the reader's as it is; the images warming left
    /// out (tracking pixels, images of no known size, anything that failed)
    /// load as on any open.
    pub(in crate::ui::reader) fn adopt_warm_doc(
        &mut self,
        entry: &rumomail_core::MessageWithBody,
        warm: WarmDoc,
        cx: &mut Context<Self>,
    ) {
        let id = entry.message.id.clone();
        // Found too slow since it was warmed: shown readable with its note.
        if self.designed.docs.contains_key(&id)
            || self
                .designed
                .slow
                .contains(&slow::key(entry.message.account_id, &id))
        {
            return;
        }
        self.designed.next_id += 1;
        let mut doc: Doc = self.new_doc(self.designed.next_id, entry, None);
        doc.remote = warm.remote;
        doc.prepared = Some(warm.prepared);
        doc.width = Some(warm.width);
        doc.layouts.push(Laid {
            width: warm.width,
            epoch: 0,
            layout: warm.layout.clone(),
        });
        doc.shown = Some(warm.layout.clone());
        doc.dark = warm.dark.map(|(palette, layout, page)| DarkLayout {
            source: warm.layout.clone(),
            palette,
            layout,
            page,
        });
        doc.images = Rc::new(warm.images);
        doc.image_bytes = warm.image_bytes;
        doc.opened = None;
        doc.first_layout = warm.first_layout;
        let wanted = warm.layout.images.clone();
        self.designed.docs.insert(id.clone(), doc);
        self.load_designed_images(&id, wanted, cx);
    }

    /// The documents of the conversation being left, as warming keeps
    /// them (laid out, with the images that arrived); the rest is dropped.
    pub(in crate::ui::reader) fn stash_designed_docs(
        &mut self,
        remote: bool,
    ) -> Vec<(MessageId, WarmDoc)> {
        self.designed
            .docs
            .drain()
            .filter_map(|(id, doc)| {
                let (prepared, layout, width) = (doc.prepared?, doc.shown?, doc.width?);
                if doc.remote != remote || (layout.width - width).abs() > 0.5 {
                    return None;
                }
                let images: HashMap<String, ImageState> = doc
                    .images
                    .iter()
                    .filter(|(_, state)| matches!(state, ImageState::Ready(_)))
                    .map(|(src, state)| (src.clone(), state.clone()))
                    .collect();
                let dark = doc
                    .dark
                    .filter(|dark| Arc::ptr_eq(&dark.source, &layout))
                    .map(|dark| (dark.palette, dark.layout, dark.page));
                Some((
                    id,
                    WarmDoc {
                        prepared,
                        layout,
                        width,
                        remote,
                        images,
                        image_bytes: doc.image_bytes,
                        dark,
                        first_layout: doc.first_layout,
                    },
                ))
            })
            .collect()
    }

    /// Whether the open conversation still has pages being prepared or
    /// laid out: warming then waits, so as not to queue ahead of them
    /// (litehtml lays out one document at a time).
    pub(in crate::ui::reader) fn designed_busy(&self) -> bool {
        self.designed
            .docs
            .values()
            .any(|doc| doc.job.is_some() || (doc.prepared.is_none() && doc.shown.is_none()))
    }
}
