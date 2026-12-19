//! Real avatars: profile pictures for people and senders.
//!
//! Owner: **avatars** (`crates/romail-avatars/**` and
//! `crates/romail-app/src/ui/components/avatar*`). Contract:
//! ARCHITECTURE.md section 21.4.
//!
//! * No GPUI here: the resolver hands out ready-to-draw, premultiplied BGRA
//!   bitmaps sized for a [`AvatarSlot`] (at 2x); the app turns them into
//!   `gpui::RenderImage`s and keeps an in-memory LRU of textures. Until a
//!   picture is known the UI shows the initials bubble (`Avatar::new`), so
//!   nothing ever waits on the network.
//! * Sources, in order ([`Source`]): an image the user picked for one of
//!   their own accounts → the mail's own `BIMI-Indicator` header (already
//!   validated by the receiving server) → `Face` header → macOS Contacts →
//!   (remote, `AvatarConfig::remote_lookups`, **on by default**) BIMI DNS
//!   record + HTTPS SVG → Gravatar (`d=404`) → the Google profile photo of
//!   the user's own accounts → the sender domain's icon. First hit wins;
//!   misses are cached too ([`cache`]).
//! * Untrusted bytes: every image is decoded with [`decode::decode_bounded`]
//!   (dimension, allocation and byte caps; SVG without external references,
//!   scripts or text shaping) off the UI thread.
//! * Privacy: lookups never carry cookies, send only the hashed address to
//!   Gravatar, the domain (never the address) for BIMI and icons, and are
//!   rate limited by a single fetcher thread. Nothing is looked up for
//!   addresses on the user's own domains unless they are contacts.
//!
//! Status: types, slots, [`decode`] and the in-memory part of [`cache`] are
//! real and tested; [`DefaultResolver`] is a STUB (avatars) that answers
//! `Unknown` for everything (initials), never panics.

pub mod cache;
pub mod decode;
pub mod sources;

use romail_core::Result;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub use sources::Source;

/// Where an avatar is drawn; decides the bitmap size (points; bitmaps are
/// made at 2x).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AvatarSlot {
    /// Thread list row (density dependent; the comfortable size).
    ListRow,
    /// Reader message header.
    ReaderHeader,
    /// Composer recipient chip.
    Chip,
    /// Contact view / hover card.
    Contact,
    /// Canvas sender stack.
    CanvasStack,
    /// Notification attachment.
    Notification,
    /// The WidgetKit snapshot (written as PNG files next to the snapshot by
    /// the platform owner; the widget never fetches).
    Widget,
}

impl AvatarSlot {
    pub const ALL: [AvatarSlot; 7] = [
        AvatarSlot::ListRow,
        AvatarSlot::ReaderHeader,
        AvatarSlot::Chip,
        AvatarSlot::Contact,
        AvatarSlot::CanvasStack,
        AvatarSlot::Notification,
        AvatarSlot::Widget,
    ];

    /// Size in points.
    pub fn points(self) -> u32 {
        match self {
            AvatarSlot::Chip => 16,
            AvatarSlot::ListRow => 28,
            AvatarSlot::Widget => 32,
            AvatarSlot::CanvasStack => 28,
            AvatarSlot::ReaderHeader => 36,
            AvatarSlot::Notification => 64,
            AvatarSlot::Contact => 72,
        }
    }

    /// Bitmap edge in pixels (2x).
    pub fn pixels(self) -> u32 {
        self.points() * 2
    }
}

/// What to find a picture for. Addresses are lower-cased and trimmed by
/// [`AvatarKey::for_email`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AvatarKey {
    pub email: String,
    /// The validated BIMI logo URL from the message's `BIMI-Location` /
    /// `BIMI-Indicator`, when the newest message from this sender had one.
    #[serde(default)]
    pub bimi_hint: Option<String>,
}

impl AvatarKey {
    pub fn for_email(email: &str) -> AvatarKey {
        AvatarKey {
            email: email.trim().to_lowercase(),
            bimi_hint: None,
        }
    }
    /// The sender's domain (lower case), if the address has one.
    pub fn domain(&self) -> Option<&str> {
        self.email
            .rsplit_once('@')
            .map(|(_, d)| d)
            .filter(|d| !d.is_empty())
    }
}

/// A decoded, ready-to-draw bitmap: premultiplied BGRA, row-major,
/// `width * height * 4` bytes. Shared, immutable.
#[derive(Clone, PartialEq, Eq)]
pub struct AvatarBitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Arc<[u8]>,
    pub source: Source,
    /// Logos (BIMI, domain icons) draw on a rounded square; faces on a
    /// circle.
    pub shape: AvatarShape,
}

impl std::fmt::Debug for AvatarBitmap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AvatarBitmap")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AvatarShape {
    Circle,
    RoundedSquare,
}

/// The resolver's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// A picture is known.
    Found(AvatarBitmap),
    /// Known to have no picture (cached miss): draw initials, do not ask
    /// again until the miss expires.
    None,
    /// Not known yet; a lookup was queued. An [`AvatarEvent::Resolved`]
    /// follows. Draw initials meanwhile.
    Pending,
}

/// Change notifications (the app re-renders rows showing `key`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AvatarEvent {
    Resolved {
        key: AvatarKey,
    },
    /// Settings changed or the cache was cleared: drop all textures.
    Invalidated,
}

/// The resolver the app installs as a GPUI global. `lookup` is cheap and
/// non-blocking (in-memory only): safe in `render`. Everything else happens
/// on the resolver's own thread.
pub trait AvatarResolver: Send + Sync + 'static {
    fn lookup(&self, key: &AvatarKey, slot: AvatarSlot) -> Lookup;
    /// Warm the cache for keys about to be shown (visible rows + one
    /// screen), lowest priority.
    fn prefetch(&self, keys: &[AvatarKey]);
    fn subscribe(&self) -> async_channel::Receiver<AvatarEvent>;
    fn set_config(&self, config: romail_core::config::AvatarConfig);
    /// Settings > Privacy "Clear picture cache".
    fn clear(&self) -> Result<()>;
}

/// The production resolver. STUB (avatars): everything is `Lookup::None`
/// (initials), prefetch does nothing.
pub struct DefaultResolver {
    events: (
        async_channel::Sender<AvatarEvent>,
        async_channel::Receiver<AvatarEvent>,
    ),
    config: parking_lot::Mutex<romail_core::config::AvatarConfig>,
}

impl DefaultResolver {
    /// `cache_dir` = `Paths::avatar_cache_dir()`.
    pub fn open(
        cache_dir: &std::path::Path,
        config: romail_core::config::AvatarConfig,
    ) -> Result<DefaultResolver> {
        let _ = cache_dir;
        Ok(DefaultResolver {
            events: async_channel::unbounded(),
            config: parking_lot::Mutex::new(config),
        })
    }
}

impl AvatarResolver for DefaultResolver {
    fn lookup(&self, _key: &AvatarKey, _slot: AvatarSlot) -> Lookup {
        Lookup::None
    }
    fn prefetch(&self, _keys: &[AvatarKey]) {}
    fn subscribe(&self) -> async_channel::Receiver<AvatarEvent> {
        self.events.1.clone()
    }
    fn set_config(&self, config: romail_core::config::AvatarConfig) {
        *self.config.lock() = config;
        let _ = self.events.0.try_send(AvatarEvent::Invalidated);
    }
    fn clear(&self) -> Result<()> {
        let _ = self.events.0.try_send(AvatarEvent::Invalidated);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_slots() {
        let key = AvatarKey::for_email("  Ada@Example.COM ");
        assert_eq!(key.email, "ada@example.com");
        assert_eq!(key.domain(), Some("example.com"));
        assert_eq!(AvatarKey::for_email("nobody").domain(), None);
        for slot in AvatarSlot::ALL {
            assert_eq!(slot.pixels(), slot.points() * 2);
            assert!(slot.pixels() <= 256, "bitmaps stay small");
        }
        let resolver =
            DefaultResolver::open(std::path::Path::new("/nonexistent"), Default::default())
                .unwrap();
        assert_eq!(resolver.lookup(&key, AvatarSlot::ListRow), Lookup::None);
    }
}
