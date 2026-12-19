//! Avatar cache.
//!
//! * Disk (STUB, avatars): `Paths::avatar_cache_dir()/index.db` (SQLite:
//!   `entries(email, source, fetched_at, expires_at, miss, file, etag)`)
//!   plus one premultiplied-BGRA file per (email, slot) under `bitmaps/`
//!   (≤ 50 MB total, LRU-evicted). Hits are served
//!   stale-while-revalidate: an expired entry is still drawn while one
//!   refetch is queued. Misses are cached for 7 days (24 h after a network
//!   error).
//! * Memory (real): [`MemoryCache`], a small LRU of decoded bitmaps keyed by
//!   (email, slot) that [`crate::AvatarResolver::lookup`] reads without
//!   blocking.

use crate::{AvatarBitmap, AvatarSlot};
use std::collections::{HashMap, VecDeque};

/// How long a miss is remembered.
pub const MISS_TTL_SECS: i64 = 7 * 24 * 3600;
/// How long a miss after a network error is remembered.
pub const ERROR_TTL_SECS: i64 = 24 * 3600;
/// Upper bound of the bitmap files on disk.
pub const DISK_BUDGET_BYTES: u64 = 50 * 1024 * 1024;
/// Upper bound of decoded bitmaps in memory.
pub const MEMORY_BUDGET_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Hit(AvatarBitmap),
    Miss,
}

impl Entry {
    fn bytes(&self) -> usize {
        let pixels = match self {
            Entry::Hit(b) => b.bgra.len(),
            Entry::Miss => 0,
        };
        pixels + 64
    }
}

/// Byte-bounded LRU.
pub struct MemoryCache {
    budget: usize,
    used: usize,
    map: HashMap<(String, AvatarSlot), Entry>,
    order: VecDeque<(String, AvatarSlot)>,
}

impl MemoryCache {
    pub fn new(budget: usize) -> MemoryCache {
        MemoryCache {
            budget,
            used: 0,
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn get(&mut self, email: &str, slot: AvatarSlot) -> Option<&Entry> {
        let key = (email.to_owned(), slot);
        if self.map.contains_key(&key) {
            self.order.retain(|k| k != &key);
            self.order.push_back(key.clone());
        }
        self.map.get(&key)
    }

    pub fn insert(&mut self, email: &str, slot: AvatarSlot, entry: Entry) {
        let key = (email.to_owned(), slot);
        if let Some(old) = self.map.remove(&key) {
            self.used -= old.bytes();
            self.order.retain(|k| k != &key);
        }
        self.used += entry.bytes();
        self.map.insert(key.clone(), entry);
        self.order.push_back(key);
        while self.used > self.budget {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.map.remove(&oldest) {
                self.used -= old.bytes();
            }
        }
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.used = 0;
    }

    pub fn used_bytes(&self) -> usize {
        self.used
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AvatarShape, Source};
    use std::sync::Arc;

    fn bitmap(px: u32) -> AvatarBitmap {
        AvatarBitmap {
            width: px,
            height: px,
            bgra: Arc::from(vec![0u8; (px * px * 4) as usize]),
            source: Source::Gravatar,
            shape: AvatarShape::Circle,
        }
    }

    #[test]
    fn memory_cache_is_byte_bounded_and_lru() {
        let one = 56 * 56 * 4 + 64;
        let mut cache = MemoryCache::new(one * 2);
        cache.insert("a@x", AvatarSlot::ListRow, Entry::Hit(bitmap(56)));
        cache.insert("b@x", AvatarSlot::ListRow, Entry::Hit(bitmap(56)));
        assert!(cache.get("a@x", AvatarSlot::ListRow).is_some()); // a is now newest
        cache.insert("c@x", AvatarSlot::ListRow, Entry::Hit(bitmap(56)));
        assert!(
            cache.get("b@x", AvatarSlot::ListRow).is_none(),
            "least recent evicted"
        );
        assert!(cache.get("a@x", AvatarSlot::ListRow).is_some());
        assert!(cache.used_bytes() <= one * 2);
        cache.insert("d@x", AvatarSlot::Chip, Entry::Miss);
        assert_eq!(cache.get("d@x", AvatarSlot::Chip), Some(&Entry::Miss));
        cache.clear();
        assert_eq!(cache.used_bytes(), 0);
    }
}
