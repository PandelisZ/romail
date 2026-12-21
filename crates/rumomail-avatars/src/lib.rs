//! Real avatars: profile pictures for people and senders.
//!
//! Owner: **avatars** (`crates/rumomail-avatars/**` and
//! `crates/rumomail-app/src/ui/components/avatar*`). Contract:
//! ARCHITECTURE.md section 21.4.
//!
//! * No GPUI here: the resolver hands out ready-to-draw, **straight-alpha**
//!   BGRA bitmaps (what GPUI's `BgraImage` takes) sized for an
//!   [`AvatarSlot`] (at 2x); the app turns them into `gpui::RenderImage`s and
//!   keeps an LRU of textures. Until a picture is known the UI shows the
//!   initials bubble, so nothing ever waits on the network.
//! * Sources ([`Source`], [`sources::plan`]): an image the user picked for
//!   one of their own accounts → the mail's own `BIMI-Indicator` / `Face`
//!   headers ([`headers`], trusted only with DMARC pass) → macOS Contacts
//!   ([`contacts`]) → (remote, `AvatarConfig::remote_lookups`, **on by
//!   default**) the user's own Google profile photo, Gravatar (hashed
//!   address), BIMI over DNS + HTTPS SVG, the sender domain's icon for
//!   organisational mail. First hit wins; misses are cached too
//!   ([`cache`]).
//! * Performance: [`AvatarResolver::lookup`] reads memory only (no disk, no
//!   network, no decoding) and is safe in `render`; everything else runs on
//!   the resolver thread (disk cache, Contacts, decoding) and one
//!   rate-limited fetcher thread (network), see [`resolver`].
//! * Untrusted bytes: every image is decoded with [`decode`] (dimension,
//!   allocation and byte caps; SVG without external references, embedded
//!   images, entities, text or scripts) off the UI thread.
//! * Privacy: lookups never carry cookies or a referer, send only the hashed
//!   address to Gravatar and only the domain for BIMI and icons, never
//!   connect to private-network addresses, and are rate limited by a
//!   single fetcher thread.

pub mod cache;
pub mod contacts;
pub mod decode;
pub mod dns;
pub mod fake;
pub mod headers;
pub mod net;
pub mod resolver;
pub mod sources;

use rumomail_core::Result;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub use headers::HeaderPicture;
pub use resolver::{DefaultResolver, ResolverOptions, ResolverStats};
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

    /// The smallest slot whose bitmap is at least `points` big (for views
    /// that draw an avatar at an arbitrary size).
    pub fn for_points(points: f32) -> AvatarSlot {
        let mut slots = AvatarSlot::ALL;
        slots.sort_by_key(|s| s.points());
        slots
            .into_iter()
            .find(|s| s.points() as f32 >= points - 0.5)
            .unwrap_or(AvatarSlot::Contact)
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
            email: normalize_email(email),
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

/// Trim, strip angle brackets, lower-case.
pub fn normalize_email(email: &str) -> String {
    email
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_lowercase()
}

/// `true` for strings that look like a single address (`local@domain.tld`),
/// the only thing worth looking a picture up for.
pub fn plausible_email(email: &str) -> bool {
    let Some((local, domain)) = email.rsplit_once('@') else {
        return false;
    };
    !local.is_empty()
        && local.len() <= 64
        && domain.len() <= 253
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
        && !domain.contains(['@', '/', '\\', '?', '#', ':'])
}

/// A decoded, ready-to-draw bitmap: **straight-alpha** BGRA, row-major,
/// `width * height * 4` bytes (GPUI's `BgraImage::from_bgra` input). Shared,
/// immutable.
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
/// on the resolver's own threads.
pub trait AvatarResolver: Send + Sync + 'static {
    fn lookup(&self, key: &AvatarKey, slot: AvatarSlot) -> Lookup;
    /// Warm the cache for keys about to be shown (visible rows + one
    /// screen), lowest priority, for the list-row slot.
    fn prefetch(&self, keys: &[AvatarKey]);
    /// [`AvatarResolver::prefetch`] for a specific slot.
    fn prefetch_slot(&self, keys: &[AvatarKey], slot: AvatarSlot) {
        let _ = slot;
        self.prefetch(keys);
    }
    fn subscribe(&self) -> async_channel::Receiver<AvatarEvent>;
    fn set_config(&self, config: rumomail_core::config::AvatarConfig);
    /// Settings > Privacy "Clear picture cache".
    fn clear(&self) -> Result<()>;
    /// The user's own addresses (their pictures come from the Google
    /// profile / the Contacts "me" card / a chosen image).
    fn set_own_accounts(&self, emails: Vec<String>) {
        let _ = emails;
    }
    /// Settings > Accounts "Choose picture…" (`None` removes it). Decodes
    /// the bytes on the calling thread: call it off the UI thread.
    fn set_user_picture(&self, email: &str, image: Option<&[u8]>) -> Result<()> {
        let _ = (email, image);
        Ok(())
    }
    /// A picture a message's headers carry for its sender
    /// ([`headers::picture_from_headers`]); cheap, queued.
    fn offer_header_picture(&self, email: &str, picture: HeaderPicture) {
        let _ = (email, picture);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_slots() {
        let key = AvatarKey::for_email("  <Ada@Example.COM> ");
        assert_eq!(key.email, "ada@example.com");
        assert_eq!(key.domain(), Some("example.com"));
        assert_eq!(AvatarKey::for_email("nobody").domain(), None);
        for slot in AvatarSlot::ALL {
            assert_eq!(slot.pixels(), slot.points() * 2);
            assert!(
                slot.pixels() <= cache::MASTER_PX,
                "masters cover every slot"
            );
        }
        assert_eq!(AvatarSlot::for_points(18.), AvatarSlot::ListRow);
        assert_eq!(AvatarSlot::for_points(16.), AvatarSlot::Chip);
        assert_eq!(AvatarSlot::for_points(30.), AvatarSlot::Widget);
        assert_eq!(AvatarSlot::for_points(36.), AvatarSlot::ReaderHeader);
        assert_eq!(AvatarSlot::for_points(500.), AvatarSlot::Contact);
        assert!(plausible_email("ada@example.com"));
        assert!(!plausible_email("Ada Lovelace"));
        assert!(!plausible_email("ada@localhost"));
        assert!(!plausible_email("a b@example.com"));
        assert!(!plausible_email("@example.com"));
        assert!(!plausible_email("ada@exa/mple.com"));
    }
}
