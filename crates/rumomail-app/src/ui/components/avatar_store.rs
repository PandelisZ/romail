//! The app side of real avatars: the installed resolver, a bounded LRU of
//! GPU textures and the views waiting for a late picture.
//!
//! * [`install`] (integrator, once at start-up) makes the resolver a GPUI
//!   global and listens to its events on the foreground executor. Until it
//!   is called every [`super::Avatar`] is the initials bubble.
//! * In `render`, [`picture`] asks the resolver (memory only, never disk or
//!   network) and turns a found bitmap into a `RenderImage` once; later
//!   frames reuse the texture. When the answer is "pending", the view being
//!   drawn is remembered and only that view is notified when the picture
//!   arrives, so a late avatar swaps in on the next frame without touching
//!   other views; the bubble has a fixed size, so nothing moves.
//! * [`prefetch`] warms the cache for rows about to scroll into view (the
//!   list owner calls it with the next page's senders).

use gpui::{App, EntityId, Global, ImageFrame, RenderImage, Window};
use rumomail_avatars::{
    AvatarBitmap, AvatarEvent, AvatarKey, AvatarResolver, AvatarShape, AvatarSlot, Lookup,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// Textures kept alive (each ≤ 144×144×4 bytes; list rows are 56×56).
pub const TEXTURE_LIMIT: usize = 768;
/// Views remembered for invalidation (bounded; old ones are dropped).
const VIEW_LIMIT: usize = 512;

struct Texture {
    image: Arc<RenderImage>,
    /// Identity of the bitmap it was made from (a new picture for the same
    /// address and slot replaces the texture).
    pixels: Arc<[u8]>,
    shape: AvatarShape,
    tick: u64,
}

/// The installed resolver and its textures.
pub struct AvatarStore {
    resolver: Arc<dyn AvatarResolver>,
    textures: HashMap<(String, AvatarSlot), Texture>,
    waiters: HashMap<String, Vec<EntityId>>,
    views: HashSet<EntityId>,
    tick: u64,
    /// Counters for tests and the perf report.
    pub textures_created: u64,
    _events: Option<gpui::Task<()>>,
}

impl Global for AvatarStore {}

/// Install `resolver` (integrator: once at start-up; `--demo` and tests may
/// install a fake). Replaces a previous one.
pub fn install(cx: &mut App, resolver: Arc<dyn AvatarResolver>) {
    let events = resolver.subscribe();
    let task = cx.spawn(async move |cx| {
        while let Ok(event) = events.recv().await {
            // Coalesce a burst (a page of rows resolving together).
            let mut batch = vec![event];
            while let Ok(more) = events.try_recv() {
                batch.push(more);
            }
            cx.update(|cx| apply_events(batch, cx));
        }
    });
    if let Some(old) = cx.try_global::<AvatarStore>() {
        let images: Vec<Arc<RenderImage>> =
            old.textures.values().map(|t| t.image.clone()).collect();
        for image in images {
            cx.drop_image(image, None);
        }
    }
    cx.set_global(AvatarStore {
        resolver,
        textures: HashMap::new(),
        waiters: HashMap::new(),
        views: HashSet::new(),
        tick: 0,
        textures_created: 0,
        _events: Some(task),
    });
}

/// The installed resolver, if any.
pub fn resolver(cx: &App) -> Option<Arc<dyn AvatarResolver>> {
    cx.try_global::<AvatarStore>().map(|s| s.resolver.clone())
}

/// Warm the cache for addresses about to be shown (the next page of rows),
/// lowest priority, for `slot`. Cheap; call it from a scroll handler.
pub fn prefetch<'a>(cx: &App, emails: impl IntoIterator<Item = &'a str>, slot: AvatarSlot) {
    let Some(store) = cx.try_global::<AvatarStore>() else {
        return;
    };
    let keys: Vec<AvatarKey> = emails
        .into_iter()
        .map(AvatarKey::for_email)
        .filter(|k| rumomail_avatars::plausible_email(&k.email))
        .collect();
    if !keys.is_empty() {
        store.resolver.prefetch_slot(&keys, slot);
    }
}

/// Settings changed ([avatars] section).
pub fn set_config(cx: &App, config: rumomail_core::config::AvatarConfig) {
    if let Some(store) = cx.try_global::<AvatarStore>() {
        store.resolver.set_config(config);
    }
}

fn apply_events(events: Vec<AvatarEvent>, cx: &mut App) {
    let mut notify: HashSet<EntityId> = HashSet::new();
    let mut dropped: Vec<Arc<RenderImage>> = Vec::new();
    if !cx.has_global::<AvatarStore>() {
        return;
    }
    {
        let store = cx.global_mut::<AvatarStore>();
        for event in events {
            match event {
                AvatarEvent::Resolved { key } => {
                    if let Some(views) = store.waiters.remove(&key.email) {
                        notify.extend(views);
                    }
                    // A replaced picture (revalidation, header, user
                    // choice): drop textures whose bitmap is no longer the
                    // current one so the next frame rebuilds them.
                    let resolver = store.resolver.clone();
                    let stale: Vec<(String, AvatarSlot)> = store
                        .textures
                        .iter()
                        .filter(|((email, slot), texture)| {
                            *email == key.email
                                && !matches!(
                                    resolver.lookup(&key, *slot),
                                    Lookup::Found(b) if Arc::ptr_eq(&b.bgra, &texture.pixels)
                                )
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    if !stale.is_empty() {
                        notify.extend(store.views.iter().copied());
                    }
                    for k in stale {
                        if let Some(t) = store.textures.remove(&k) {
                            dropped.push(t.image);
                        }
                    }
                }
                AvatarEvent::Invalidated => {
                    dropped.extend(store.textures.drain().map(|(_, t)| t.image));
                    store.waiters.clear();
                    notify.extend(store.views.iter().copied());
                }
            }
        }
    }
    for image in dropped {
        cx.drop_image(image, None);
    }
    for view in notify {
        cx.notify(view);
    }
}

/// What [`picture`] answers.
pub struct Picture {
    pub image: Arc<RenderImage>,
    pub shape: AvatarShape,
}

/// The picture for `email` in `slot`, as a texture, or `None` (draw the
/// initials). Never blocks: memory lookup only. Call from `render`.
pub fn picture(
    window: &mut Window,
    cx: &mut App,
    email: &str,
    slot: AvatarSlot,
) -> Option<Picture> {
    if !cx.has_global::<AvatarStore>() {
        return None;
    }
    let key = AvatarKey::for_email(email);
    if !rumomail_avatars::plausible_email(&key.email) {
        return None;
    }
    let lookup = cx.global::<AvatarStore>().resolver.lookup(&key, slot);
    let view = window.current_view();
    let mut dropped = None;
    let answer = {
        let store = cx.global_mut::<AvatarStore>();
        if store.views.len() >= VIEW_LIMIT && !store.views.contains(&view) {
            store.views.clear();
        }
        store.views.insert(view);
        match lookup {
            Lookup::Found(bitmap) => {
                let (picture, old) = store.texture(key.email, slot, &bitmap);
                dropped = old;
                picture
            }
            Lookup::Pending => {
                let waiting = store.waiters.entry(key.email).or_default();
                if !waiting.contains(&view) {
                    waiting.push(view);
                }
                None
            }
            Lookup::None => None,
        }
    };
    for image in dropped.into_iter().flatten() {
        cx.drop_image(image, Some(window));
    }
    answer
}

impl AvatarStore {
    /// The texture for a bitmap, made once. Returns textures evicted to
    /// stay under [`TEXTURE_LIMIT`] (the caller frees them on the GPU).
    fn texture(
        &mut self,
        email: String,
        slot: AvatarSlot,
        bitmap: &AvatarBitmap,
    ) -> (Option<Picture>, Option<Vec<Arc<RenderImage>>>) {
        self.tick += 1;
        let tick = self.tick;
        let key = (email, slot);
        if let Some(t) = self.textures.get_mut(&key)
            && Arc::ptr_eq(&t.pixels, &bitmap.bgra)
        {
            t.tick = tick;
            return (
                Some(Picture {
                    image: t.image.clone(),
                    shape: t.shape,
                }),
                None,
            );
        }
        let Ok(frame) = ImageFrame::from_bgra(
            bitmap.width,
            bitmap.height,
            bitmap.bgra.to_vec(),
            Duration::ZERO,
        ) else {
            return (None, None);
        };
        let image = Arc::new(RenderImage::from_frames([frame]));
        self.textures_created += 1;
        let mut dropped = Vec::new();
        if let Some(old) = self.textures.insert(
            key,
            Texture {
                image: image.clone(),
                pixels: bitmap.bgra.clone(),
                shape: bitmap.shape,
                tick,
            },
        ) {
            dropped.push(old.image);
        }
        if self.textures.len() > TEXTURE_LIMIT {
            let mut order: Vec<(u64, (String, AvatarSlot))> = self
                .textures
                .iter()
                .map(|(k, t)| (t.tick, k.clone()))
                .collect();
            order.sort_unstable_by_key(|(tick, _)| *tick);
            let excess = self.textures.len() - TEXTURE_LIMIT * 9 / 10;
            for (_, k) in order.into_iter().take(excess) {
                if let Some(t) = self.textures.remove(&k) {
                    dropped.push(t.image);
                }
            }
        }
        (
            Some(Picture {
                image,
                shape: bitmap.shape,
            }),
            (!dropped.is_empty()).then_some(dropped),
        )
    }

    pub fn texture_count(&self) -> usize {
        self.textures.len()
    }

    pub fn waiting_views(&self, email: &str) -> usize {
        self.waiters.get(email).map_or(0, Vec::len)
    }
}
