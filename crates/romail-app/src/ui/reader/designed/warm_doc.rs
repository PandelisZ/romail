//! What warming (`super::super::warm`) needs from full HTML, in one
//! place: every layout it runs, the tracking-pixel rule, and turning a
//! warmed page into the reader's document and back.
//!
//! Warming is a guest: every layout here is optional. One that fails,
//! panics or takes too long leaves the message "not warmed" (it is laid out
//! when opened, as before) and is never tried again in a loop; a message
//! whose first layout was slow ([`SLOW_LAYOUT`]) gets no further layouts
//! from warming at all, and one known to be too slow ([`super::slow`]) is
//! not laid out with the thread (`Prelay` skips it), so not warmed either.
//! Warming's own layouts ([`WARM_BUDGET`]) never queue for the engine:
//! when another layout (the open conversation's) holds it, warming steps
//! aside (an idle timer, the thread freed) and tries again a few times
//! ([`BUSY_TRIES`]), and the message is not warmed if it stays busy. A warm
//! layout that runs out of time does not mark the
//! message too slow: only a layout on demand decides that.

use super::{DarkLayout, Doc, Laid, Prelaid, Prelay, guarded, measure, slow};
use crate::ui::reader::Reader;
use crate::ui::reader::warm::WarmDoc;
use gpui::{BackgroundExecutor, Context};
use romail_core::MessageId;
use romail_html::{Budget, DarkPalette, Layout, Prepared, Rgba};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use super::images::ImageState;

/// A message whose first layout took longer than this is not warmed any
/// further (no probe, no second layout): it is laid out when opened.
pub(in crate::ui::reader) const SLOW_LAYOUT: Duration = Duration::from_millis(100);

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

/// The budget of each of warming's layouts: no wait for the engine (it
/// goes to the open conversation first), and no longer than laying out a
/// whole thread with it may take.
pub(in crate::ui::reader) const WARM_BUDGET: Budget = Budget {
    wait: Duration::ZERO,
    run: slow::PRELAY_BUDGET,
    max_depth: Some(romail_html::MAX_TABLE_DEPTH),
    until: None,
};

/// How often, and how many times, a warm layout that found the engine
/// busy tries again (about half a second in all).
const BUSY_POLL: Duration = Duration::from_millis(20);
const BUSY_TRIES: usize = 25;

/// Whether warming may lay `prelaid` out again (its first layout was
/// quick).
pub(in crate::ui::reader) fn warmable(prelaid: &Prelaid) -> bool {
    prelaid.elapsed <= SLOW_LAYOUT
}

/// One layout for warming, within [`WARM_BUDGET`]: `None` when it fails,
/// panics, runs out of time or the engine stays busy. Runs on a background
/// thread; while the engine is busy it waits on a timer, not on the engine.
pub(in crate::ui::reader) async fn lay_out(
    executor: &BackgroundExecutor,
    prepared: &Prepared,
    width: f32,
    measure: &measure::GpuiMeasure,
    image_size: &(dyn Fn(&str) -> Option<(f32, f32)> + Sync),
) -> Option<Layout> {
    for _ in 0..BUSY_TRIES {
        match guarded(|| romail_html::layout(prepared, width, measure, image_size, WARM_BUDGET))? {
            Ok(layout) => return Some(layout),
            Err(romail_html::Error::Busy) => executor.timer(BUSY_POLL).await,
            // Broken or too slow: opened, the reader decides.
            Err(_) => return None,
        }
    }
    None
}

/// `layout` darkened towards `palette`; `None` when that fails.
pub(in crate::ui::reader) fn darkened(
    layout: &Layout,
    palette: DarkPalette,
) -> Option<(DarkPalette, Arc<Layout>, Rgba)> {
    let darkened = guarded(|| romail_html::darken(layout, &palette))?;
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
/// The readable renderer's rule (`romail_gmail::mime::render::html`)
/// treats an image with a declared side of 2 px or less as a tracking
/// pixel or spacer. Here the page is laid out once more with every image
/// pretending to be 1x1: an image keeps that size unless the mail itself
/// gives it a larger one on both sides (a declared side keeps the other in
/// proportion), so a pixel with `width=1 height=1`, an image with no size
/// at all, one hidden (`display:none`, inside a box of no size) and a
/// spacer all stay at 2 px or less and are never fetched early. They load,
/// as before, when the message is opened. Nothing when the probe fails or
/// the page was slow to lay out. Blocking (background).
pub(in crate::ui::reader) async fn early_remote(
    executor: &BackgroundExecutor,
    prelaid: &Prelaid,
    measure: &measure::GpuiMeasure,
) -> HashSet<String> {
    if !warmable(prelaid) || !prelaid.layout.images.iter().any(|src| is_remote(src)) {
        return HashSet::new();
    }
    let Some(probe) = lay_out(executor, &prelaid.prepared, prelaid.width, measure, &|_| {
        Some((1., 1.))
    })
    .await
    else {
        return HashSet::new();
    };
    let mut big = HashSet::new();
    let mut small = HashSet::new();
    for item in &probe.items {
        if let romail_html::Item::Image { src, rect, .. } = item {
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
    /// Message `entry`'s document as warming made it ([`WarmDoc`]): laid
    /// out at its width with its images and, when it is darkened,
    /// darkened. It becomes the reader's as it is; the images warming left
    /// out (tracking pixels, images of no known size, anything that failed)
    /// load as on any open.
    pub(in crate::ui::reader) fn adopt_warm_doc(
        &mut self,
        entry: &romail_core::MessageWithBody,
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
