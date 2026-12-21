//! Avatar cache: a byte-bounded in-memory LRU in front of a persistent disk
//! cache of ready-to-draw bitmaps.
//!
//! * Memory ([`MemoryCache`]): decoded bitmaps keyed by (address, slot) that
//!   [`crate::AvatarResolver::lookup`] reads without blocking or touching
//!   the disk. Misses are kept per address, so an address is never looked
//!   up twice in a session.
//! * Disk ([`DiskCache`]): `Paths::avatar_cache_dir()/index.db` (SQLite) plus
//!   straight-alpha BGRA files under `bitmaps/`: one *master* per address
//!   (at [`MASTER_PX`]) and one file per slot size, so a row never resizes.
//!   Hits live [`HIT_TTL_SECS`] (server `max-age` may lengthen it up to
//!   [`HIT_TTL_MAX_SECS`]) and are served stale-while-revalidate: an expired
//!   hit is still drawn while one refetch is queued. Misses are cached for
//!   [`MISS_TTL_SECS`] ([`ERROR_TTL_SECS`] after a network error). Domain
//!   results (BIMI, icons) are cached per domain, so fifty senders at one
//!   company cost one lookup. Files are LRU-evicted above
//!   [`DISK_BUDGET_BYTES`]. Pictures the user chose live in `own/` and are
//!   never evicted.
//!
//! The disk cache is used only on the resolver thread.

use crate::decode::Decoded;
use crate::{AvatarBitmap, AvatarShape, AvatarSlot, Source};
use rumomail_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// How long a found picture is fresh (3 weeks).
pub const HIT_TTL_SECS: i64 = 21 * 24 * 3600;
/// Longest freshness a server's `max-age` can buy (60 days).
pub const HIT_TTL_MAX_SECS: i64 = 60 * 24 * 3600;
/// How long a miss is remembered.
pub const MISS_TTL_SECS: i64 = 7 * 24 * 3600;
/// How long a miss after a network error is remembered.
pub const ERROR_TTL_SECS: i64 = 24 * 3600;
/// Upper bound of the bitmap files on disk.
pub const DISK_BUDGET_BYTES: u64 = 50 * 1024 * 1024;
/// Upper bound of decoded bitmaps in memory.
pub const MEMORY_BUDGET_BYTES: usize = 16 * 1024 * 1024;
/// Edge of the master bitmap every slot is made from (the largest slot).
pub const MASTER_PX: u32 = 144;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Hit(AvatarBitmap),
    Miss,
}

fn slot_index(slot: AvatarSlot) -> usize {
    AvatarSlot::ALL
        .iter()
        .position(|s| *s == slot)
        .unwrap_or_default()
}

#[derive(Default)]
struct Record {
    miss: bool,
    slots: [Option<AvatarBitmap>; 7],
    tick: u64,
    bytes: usize,
}

/// Byte-bounded LRU. `get` is O(1) and allocation-free (safe on the render
/// path); eviction is amortised and only runs when an insert goes over
/// budget.
pub struct MemoryCache {
    budget: usize,
    used: usize,
    tick: u64,
    map: HashMap<String, Record>,
}

const MISS: Entry = Entry::Miss;

impl MemoryCache {
    pub fn new(budget: usize) -> MemoryCache {
        MemoryCache {
            budget,
            used: 0,
            tick: 0,
            map: HashMap::new(),
        }
    }

    /// The entry for (email, slot): a hit for that slot, a miss for the
    /// address, or `None` (unknown).
    pub fn get(&mut self, email: &str, slot: AvatarSlot) -> Option<Entry> {
        self.tick += 1;
        let tick = self.tick;
        let record = self.map.get_mut(email)?;
        record.tick = tick;
        if record.miss {
            return Some(MISS);
        }
        record.slots[slot_index(slot)].clone().map(Entry::Hit)
    }

    /// `true` if anything is known about the address.
    pub fn knows(&self, email: &str) -> bool {
        self.map.contains_key(email)
    }

    pub fn insert(&mut self, email: &str, slot: AvatarSlot, entry: Entry) {
        self.tick += 1;
        let tick = self.tick;
        let record = self.map.entry(email.to_owned()).or_default();
        self.used -= record.bytes;
        match entry {
            Entry::Miss => {
                record.miss = true;
                record.slots = Default::default();
                record.bytes = 64;
            }
            Entry::Hit(bitmap) => {
                record.miss = false;
                record.slots[slot_index(slot)] = Some(bitmap);
                record.bytes = 64
                    + record
                        .slots
                        .iter()
                        .flatten()
                        .map(|b| b.bgra.len() + 96)
                        .sum::<usize>();
            }
        }
        record.tick = tick;
        self.used += record.bytes;
        if self.used > self.budget {
            self.evict(email);
        }
    }

    fn evict(&mut self, keep: &str) {
        let target = self.budget - self.budget / 10;
        let mut order: Vec<(u64, String)> = self
            .map
            .iter()
            .filter(|(k, _)| k.as_str() != keep)
            .map(|(k, r)| (r.tick, k.clone()))
            .collect();
        order.sort_unstable();
        for (_, key) in order {
            if self.used <= target {
                break;
            }
            if let Some(record) = self.map.remove(&key) {
                self.used -= record.bytes;
            }
        }
    }

    pub fn remove(&mut self, email: &str) {
        if let Some(record) = self.map.remove(email) {
            self.used -= record.bytes;
        }
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.used = 0;
    }

    pub fn used_bytes(&self) -> usize {
        self.used
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// One row of the disk index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskEntry {
    /// `None` = a cached miss.
    pub source: Option<Source>,
    pub shape: AvatarShape,
    pub fetched_at: i64,
    pub expires_at: i64,
    /// Remote lookups were allowed when this was decided (a miss decided
    /// without them is not final once they are turned on).
    pub remote: bool,
    /// Decided as one of the user's own addresses (their own picture comes
    /// from other sources; an entry from before the address was known as
    /// theirs is not used).
    pub own: bool,
    pub etag: Option<String>,
}

impl DiskEntry {
    pub fn is_fresh(&self, now: i64) -> bool {
        now < self.expires_at
    }
}

/// A cached per-domain result (BIMI record / icon).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomainEntry {
    pub found: Option<Decoded>,
    pub source: Source,
    pub fresh: bool,
}

pub struct DiskCache {
    dir: PathBuf,
    db: Connection,
    own: std::collections::HashSet<String>,
}

const MAGIC: &[u8; 4] = b"RAV1";

fn hash_name(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn shape_str(shape: AvatarShape) -> &'static str {
    match shape {
        AvatarShape::Circle => "circle",
        AvatarShape::RoundedSquare => "rounded",
    }
}

fn parse_shape(s: &str) -> AvatarShape {
    if s == "rounded" {
        AvatarShape::RoundedSquare
    } else {
        AvatarShape::Circle
    }
}

fn storage(e: impl std::fmt::Display) -> Error {
    Error::storage(format!("avatar cache: {e}"))
}

/// Write a bitmap file (header + straight-alpha BGRA) atomically.
pub fn write_bitmap(path: &Path, bitmap: &Decoded) -> Result<u64> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(storage)?;
    }
    let mut bytes = Vec::with_capacity(12 + bitmap.bgra.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&bitmap.width.to_le_bytes());
    bytes.extend_from_slice(&bitmap.height.to_le_bytes());
    bytes.extend_from_slice(&bitmap.bgra);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &bytes).map_err(storage)?;
    std::fs::rename(&tmp, path).map_err(storage)?;
    Ok(bytes.len() as u64)
}

/// Read a bitmap file; `None` if missing or malformed (never trusted
/// blindly: dimensions must match the length and stay small).
pub fn read_bitmap(path: &Path) -> Option<Decoded> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < 12 || &bytes[..4] != MAGIC {
        return None;
    }
    let width = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if width == 0 || height == 0 || width > 1024 || height > 1024 {
        return None;
    }
    let len = (width as usize) * (height as usize) * 4;
    if bytes.len() != 12 + len {
        return None;
    }
    Some(Decoded {
        width,
        height,
        bgra: bytes[12..].to_vec(),
    })
}

impl DiskCache {
    pub fn open(dir: &Path) -> Result<DiskCache> {
        std::fs::create_dir_all(dir.join("bitmaps")).map_err(storage)?;
        let db = Connection::open(dir.join("index.db")).map_err(storage)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS entries(
                 email TEXT PRIMARY KEY,
                 source TEXT,
                 shape TEXT NOT NULL,
                 fetched_at INTEGER NOT NULL,
                 expires_at INTEGER NOT NULL,
                 remote INTEGER NOT NULL,
                 etag TEXT,
                 last_used INTEGER NOT NULL,
                 bytes INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS entries_lru ON entries(last_used);
             CREATE TABLE IF NOT EXISTS domains(
                 domain TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 found INTEGER NOT NULL,
                 expires_at INTEGER NOT NULL,
                 PRIMARY KEY(domain, kind)
             );
             PRAGMA user_version=1;",
        )
        .map_err(storage)?;
        Ok(DiskCache {
            dir: dir.to_owned(),
            db,
            own: Default::default(),
        })
    }

    /// The user's own addresses: entries written for them are flagged.
    pub fn set_own(&mut self, own: &std::collections::HashSet<String>) {
        self.own = own.clone();
    }

    /// The `remote` column holds flags: bit 0 remote lookups were allowed,
    /// bit 1 the address was one of the user's own.
    fn flags(&self, email: &str, remote: bool) -> i64 {
        i64::from(remote) | (i64::from(self.own.contains(email)) << 1)
    }

    fn entry_dir(&self, email: &str) -> PathBuf {
        let h = hash_name(email);
        self.dir.join("bitmaps").join(&h[..2]).join(h)
    }

    fn master_path(&self, email: &str) -> PathBuf {
        self.entry_dir(email).join("master.bgra")
    }

    fn slot_path(&self, email: &str, px: u32) -> PathBuf {
        self.entry_dir(email).join(format!("{px}.bgra"))
    }

    fn own_path(&self, email: &str) -> PathBuf {
        self.dir
            .join("own")
            .join(format!("{}.bgra", hash_name(email)))
    }

    fn domain_path(&self, domain: &str, kind: Source) -> PathBuf {
        self.dir.join("domains").join(format!(
            "{}.bgra",
            hash_name(&format!("{domain}\0{}", kind.as_str()))
        ))
    }

    pub fn get(&self, email: &str) -> Result<Option<DiskEntry>> {
        self.db
            .query_row(
                "SELECT source, shape, fetched_at, expires_at, remote, etag FROM entries WHERE email = ?1",
                params![email],
                |row| {
                    let source: Option<String> = row.get(0)?;
                    let shape: String = row.get(1)?;
                    Ok(DiskEntry {
                        source: source.as_deref().and_then(Source::parse),
                        shape: parse_shape(&shape),
                        fetched_at: row.get(2)?,
                        expires_at: row.get(3)?,
                        remote: row.get::<_, i64>(4)? & 1 != 0,
                        own: row.get::<_, i64>(4)? & 2 != 0,
                        etag: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(storage)
    }

    /// The slot bitmap for a cached hit, made from the master (and written)
    /// if this slot was not drawn before. Marks the entry used.
    pub fn load_slot(&self, email: &str, px: u32, now: i64) -> Option<Decoded> {
        let _ = self.db.execute(
            "UPDATE entries SET last_used = ?2 WHERE email = ?1",
            params![email, now],
        );
        if let Some(bitmap) = read_bitmap(&self.slot_path(email, px)) {
            return Some(bitmap);
        }
        let master = read_bitmap(&self.master_path(email))?;
        let slot = crate::decode::fit_square(&master, px, false);
        if let Ok(written) = write_bitmap(&self.slot_path(email, px), &slot) {
            let _ = self.db.execute(
                "UPDATE entries SET bytes = bytes + ?2 WHERE email = ?1",
                params![email, written as i64],
            );
        }
        Some(slot)
    }

    pub fn load_master(&self, email: &str) -> Option<Decoded> {
        read_bitmap(&self.master_path(email))
    }

    /// Store a found picture (replacing whatever was there).
    #[allow(clippy::too_many_arguments)]
    pub fn put_hit(
        &self,
        email: &str,
        source: Source,
        shape: AvatarShape,
        master: &Decoded,
        ttl: i64,
        remote: bool,
        etag: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let dir = self.entry_dir(email);
        let _ = std::fs::remove_dir_all(&dir);
        let bytes = write_bitmap(&self.master_path(email), master)?;
        self.db
            .execute(
                "INSERT OR REPLACE INTO entries(email, source, shape, fetched_at, expires_at, remote, etag, last_used, bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?4, ?8)",
                params![
                    email,
                    source.as_str(),
                    shape_str(shape),
                    now,
                    now + ttl,
                    self.flags(email, remote),
                    etag,
                    bytes as i64
                ],
            )
            .map_err(storage)?;
        Ok(())
    }

    pub fn put_miss(&self, email: &str, ttl: i64, remote: bool, now: i64) -> Result<()> {
        let _ = std::fs::remove_dir_all(self.entry_dir(email));
        self.db
            .execute(
                "INSERT OR REPLACE INTO entries(email, source, shape, fetched_at, expires_at, remote, etag, last_used, bytes)
                 VALUES (?1, NULL, 'circle', ?2, ?3, ?4, NULL, ?2, 0)",
                params![email, now, now + ttl, self.flags(email, remote)],
            )
            .map_err(storage)?;
        Ok(())
    }

    /// Keep a stale entry for another `ttl` (revalidation said "unchanged"
    /// or failed transiently).
    pub fn extend(&self, email: &str, ttl: i64, now: i64) -> Result<()> {
        self.db
            .execute(
                "UPDATE entries SET expires_at = ?2 WHERE email = ?1",
                params![email, now + ttl],
            )
            .map_err(storage)?;
        Ok(())
    }

    pub fn remove(&self, email: &str) -> Result<()> {
        let _ = std::fs::remove_dir_all(self.entry_dir(email));
        self.db
            .execute("DELETE FROM entries WHERE email = ?1", params![email])
            .map_err(storage)?;
        Ok(())
    }

    // ---- per-domain results ---------------------------------------------

    pub fn domain_get(&self, domain: &str, kind: Source, now: i64) -> Result<Option<DomainEntry>> {
        let row: Option<(i64, i64)> = self
            .db
            .query_row(
                "SELECT found, expires_at FROM domains WHERE domain = ?1 AND kind = ?2",
                params![domain, kind.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage)?;
        let Some((found, expires_at)) = row else {
            return Ok(None);
        };
        let found = if found != 0 {
            match read_bitmap(&self.domain_path(domain, kind)) {
                Some(bitmap) => Some(bitmap),
                None => return Ok(None), // file evicted or damaged: unknown
            }
        } else {
            None
        };
        Ok(Some(DomainEntry {
            found,
            source: kind,
            fresh: now < expires_at,
        }))
    }

    pub fn domain_put(
        &self,
        domain: &str,
        kind: Source,
        found: Option<&Decoded>,
        ttl: i64,
        now: i64,
    ) -> Result<()> {
        let path = self.domain_path(domain, kind);
        match found {
            Some(bitmap) => {
                write_bitmap(&path, bitmap)?;
            }
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
        self.db
            .execute(
                "INSERT OR REPLACE INTO domains(domain, kind, found, expires_at) VALUES (?1, ?2, ?3, ?4)",
                params![domain, kind.as_str(), found.is_some() as i64, now + ttl],
            )
            .map_err(storage)?;
        Ok(())
    }

    // ---- pictures the user chose -------------------------------------------

    pub fn own_get(&self, email: &str) -> Option<Decoded> {
        read_bitmap(&self.own_path(email))
    }

    pub fn own_put(&self, email: &str, master: Option<&Decoded>) -> Result<()> {
        let path = self.own_path(email);
        match master {
            Some(bitmap) => write_bitmap(&path, bitmap).map(|_| ()),
            None => {
                let _ = std::fs::remove_file(&path);
                Ok(())
            }
        }
    }

    // ---- housekeeping -------------------------------------------------------

    /// Bytes of address bitmaps on disk (per the index).
    pub fn used_bytes(&self) -> u64 {
        self.db
            .query_row("SELECT COALESCE(SUM(bytes), 0) FROM entries", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|b| b.max(0) as u64)
            .unwrap_or(0)
    }

    /// Drop least-recently-used address bitmaps until under `budget`.
    /// Returns the addresses whose pictures were removed.
    pub fn evict(&self, budget: u64) -> Result<Vec<String>> {
        let mut used = self.used_bytes();
        let mut removed = Vec::new();
        if used <= budget {
            return Ok(removed);
        }
        let victims: Vec<(String, i64)> = {
            let mut stmt = self
                .db
                .prepare("SELECT email, bytes FROM entries WHERE bytes > 0 ORDER BY last_used ASC LIMIT 512")
                .map_err(storage)?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(storage)?
                .filter_map(std::result::Result::ok)
                .collect()
        };
        for (email, bytes) in victims {
            if used <= budget - budget / 10 {
                break;
            }
            self.remove(&email)?;
            used = used.saturating_sub(bytes.max(0) as u64);
            removed.push(email);
        }
        Ok(removed)
    }

    /// Settings > Privacy "Clear picture cache": everything except the
    /// pictures the user chose for their own accounts.
    pub fn clear(&self) -> Result<()> {
        self.db
            .execute_batch("DELETE FROM entries; DELETE FROM domains;")
            .map_err(storage)?;
        let _ = std::fs::remove_dir_all(self.dir.join("bitmaps"));
        let _ = std::fs::remove_dir_all(self.dir.join("domains"));
        std::fs::create_dir_all(self.dir.join("bitmaps")).map_err(storage)?;
        Ok(())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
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

    fn decoded(px: u32, fill: u8) -> Decoded {
        Decoded {
            width: px,
            height: px,
            bgra: vec![fill; (px * px * 4) as usize],
        }
    }

    #[test]
    fn memory_cache_is_byte_bounded_and_lru() {
        let one = 56 * 56 * 4 + 96 + 64;
        // Room for two and a third: eviction frees down to 90 % of the budget.
        let mut cache = MemoryCache::new(one * 2 + one / 3);
        cache.insert("a@x", AvatarSlot::ListRow, Entry::Hit(bitmap(56)));
        cache.insert("b@x", AvatarSlot::ListRow, Entry::Hit(bitmap(56)));
        assert!(cache.get("a@x", AvatarSlot::ListRow).is_some()); // a is now newest
        cache.insert("c@x", AvatarSlot::ListRow, Entry::Hit(bitmap(56)));
        assert!(
            cache.get("b@x", AvatarSlot::ListRow).is_none(),
            "least recent evicted"
        );
        assert!(cache.get("a@x", AvatarSlot::ListRow).is_some());
        assert!(cache.get("c@x", AvatarSlot::ListRow).is_some());
        assert!(cache.used_bytes() <= one * 2 + one / 3);
        // A miss covers every slot of the address.
        cache.insert("d@x", AvatarSlot::Chip, Entry::Miss);
        assert_eq!(cache.get("d@x", AvatarSlot::Chip), Some(Entry::Miss));
        assert_eq!(cache.get("d@x", AvatarSlot::Contact), Some(Entry::Miss));
        // A hit in one slot says nothing about another.
        assert_eq!(cache.get("a@x", AvatarSlot::Contact), None);
        assert!(cache.knows("a@x"));
        cache.remove("a@x");
        assert!(!cache.knows("a@x"));
        cache.clear();
        assert_eq!(cache.used_bytes(), 0);
        assert!(cache.is_empty());
    }

    #[test]
    fn disk_cache_round_trips_hits_misses_slots_and_domains() {
        let dir = tempfile::tempdir().unwrap();
        let disk = DiskCache::open(dir.path()).unwrap();
        assert_eq!(disk.get("a@x").unwrap(), None);
        disk.put_hit(
            "a@x",
            Source::Gravatar,
            AvatarShape::Circle,
            &decoded(MASTER_PX, 200),
            HIT_TTL_SECS,
            true,
            Some("\"e1\""),
            1000,
        )
        .unwrap();
        let entry = disk.get("a@x").unwrap().unwrap();
        assert_eq!(entry.source, Some(Source::Gravatar));
        assert!(entry.is_fresh(1000 + HIT_TTL_SECS - 1));
        assert!(!entry.is_fresh(1000 + HIT_TTL_SECS));
        assert_eq!(entry.etag.as_deref(), Some("\"e1\""));
        let slot = disk.load_slot("a@x", 56, 2000).unwrap();
        assert_eq!((slot.width, slot.height), (56, 56));
        // The slot file is now on disk and reused.
        assert!(disk.slot_path("a@x", 56).exists());
        assert!(disk.used_bytes() > (MASTER_PX * MASTER_PX * 4) as u64);

        disk.put_miss("b@x", MISS_TTL_SECS, false, 1000).unwrap();
        let miss = disk.get("b@x").unwrap().unwrap();
        assert_eq!(miss.source, None);
        assert!(!miss.remote);
        assert!(!miss.own);
        let mut disk = disk;
        disk.set_own(&["me@x".to_owned()].into_iter().collect());
        disk.put_miss("me@x", MISS_TTL_SECS, true, 1000).unwrap();
        let mine = disk.get("me@x").unwrap().unwrap();
        assert!(mine.own && mine.remote);
        assert!(disk.load_slot("b@x", 56, 1000).is_none());

        disk.domain_put(
            "brand.example",
            Source::BimiDns,
            Some(&decoded(8, 1)),
            100,
            0,
        )
        .unwrap();
        disk.domain_put("other.example", Source::DomainIcon, None, 100, 0)
            .unwrap();
        let d = disk
            .domain_get("brand.example", Source::BimiDns, 50)
            .unwrap()
            .unwrap();
        assert!(d.fresh && d.found.is_some());
        let d = disk
            .domain_get("other.example", Source::DomainIcon, 150)
            .unwrap()
            .unwrap();
        assert!(!d.fresh && d.found.is_none());
        assert!(
            disk.domain_get("brand.example", Source::DomainIcon, 0)
                .unwrap()
                .is_none()
        );

        disk.own_put("me@x", Some(&decoded(MASTER_PX, 9))).unwrap();
        disk.clear().unwrap();
        assert_eq!(disk.get("a@x").unwrap(), None);
        assert!(
            disk.own_get("me@x").is_some(),
            "chosen pictures survive a clear"
        );
        disk.own_put("me@x", None).unwrap();
        assert!(disk.own_get("me@x").is_none());
    }

    #[test]
    fn disk_cache_evicts_least_recently_used_and_survives_damage() {
        let dir = tempfile::tempdir().unwrap();
        let disk = DiskCache::open(dir.path()).unwrap();
        let one = (MASTER_PX * MASTER_PX * 4 + 12) as u64;
        for (i, email) in ["a@x", "b@x", "c@x"].iter().enumerate() {
            disk.put_hit(
                email,
                Source::Face,
                AvatarShape::Circle,
                &decoded(MASTER_PX, 1),
                HIT_TTL_SECS,
                false,
                None,
                i as i64,
            )
            .unwrap();
        }
        // Touch a: b is now the least recently used.
        disk.load_master("a@x").unwrap();
        disk.db
            .execute("UPDATE entries SET last_used = 99 WHERE email = 'a@x'", [])
            .unwrap();
        let removed = disk.evict(one * 2 + one / 3).unwrap();
        assert_eq!(removed, vec!["b@x".to_owned()]);
        assert!(disk.get("b@x").unwrap().is_none());
        assert!(disk.get("a@x").unwrap().is_some());
        // A damaged file reads as "nothing", never as garbage pixels.
        std::fs::write(disk.master_path("a@x"), b"RAV1\xff\xff\xff\xff").unwrap();
        assert!(disk.load_master("a@x").is_none());
        // Reopening keeps the index.
        drop(disk);
        let disk = DiskCache::open(dir.path()).unwrap();
        assert!(disk.get("c@x").unwrap().is_some());
    }
}
