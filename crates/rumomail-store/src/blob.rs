//! On-disk cache for downloaded attachment bytes, with a size cap.
//!
//! Layout: `<root>/<account id>/<message id>/<file name>`, matching
//! `rumomail_core::config::Paths::attachments_dir`. Every path component that
//! comes from mail (message id, part id, file name) is sanitised, so nothing
//! a sender chooses can make a file land outside the cache directory.
//!
//! Eviction is least-recently-used by modification time: reading an entry
//! through [`BlobCache::get`] refreshes it, and [`BlobCache::put`] evicts the
//! stalest files once the total exceeds the cap. All calls block on file I/O
//! and belong on background threads.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use parking_lot::Mutex;
use rumomail_core::Result;
use rumomail_core::ids::{AccountId, MessageId};

/// Longest file name (bytes) the cache will create.
const MAX_FILENAME_BYTES: usize = 120;

pub struct BlobCache {
    root: PathBuf,
    max_bytes: u64,
    /// Total size of cached files; `None` until first measured.
    total: Mutex<Option<u64>>,
}

/// Make a file name from untrusted text: no path separators, no control
/// characters, no leading dots, length-capped (the extension is kept), never
/// empty. The result is always a single normal path component.
pub fn sanitize_filename(name: &str) -> String {
    let mut clean: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '\0' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    clean = clean.trim().trim_start_matches('.').trim().to_owned();
    if clean.len() > MAX_FILENAME_BYTES {
        let extension = clean
            .rfind('.')
            .map(|dot| clean[dot..].to_owned())
            .filter(|ext| ext.len() <= 16 && ext.len() > 1);
        let keep = MAX_FILENAME_BYTES - extension.as_ref().map_or(0, String::len);
        let mut end = keep;
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        clean.truncate(end);
        if let Some(extension) = extension {
            clean.push_str(&extension);
        }
    }
    if clean.is_empty() {
        clean.push_str("attachment");
    }
    clean
}

impl BlobCache {
    /// A cache rooted at `root` holding at most `max_bytes` (0 = unlimited).
    /// The directory is created on first write.
    pub fn new(root: impl Into<PathBuf>, max_bytes: u64) -> BlobCache {
        BlobCache {
            root: root.into(),
            max_bytes,
            total: Mutex::new(None),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the entry lives (whether or not it exists).
    pub fn path_for(&self, account: AccountId, message: &MessageId, filename: &str) -> PathBuf {
        self.root
            .join(account.0.to_string())
            .join(sanitize_filename(message.as_str()))
            .join(sanitize_filename(filename))
    }

    /// The cached file, if present. Marks it as recently used.
    pub fn get(&self, account: AccountId, message: &MessageId, filename: &str) -> Option<PathBuf> {
        let path = self.path_for(account, message, filename);
        let file = fs::File::open(&path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        // Best effort: a failed touch only makes the entry look older.
        let _ = file.set_modified(SystemTime::now());
        Some(path)
    }

    /// Write `bytes` atomically (temp file + rename), then evict the least
    /// recently used entries if the cache is over its cap. The entry just
    /// written is never evicted.
    pub fn put(
        &self,
        account: AccountId,
        message: &MessageId,
        filename: &str,
        bytes: &[u8],
    ) -> Result<PathBuf> {
        let path = self.path_for(account, message, filename);
        let dir = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(dir)?;
        let replaced = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let temp = dir.join(format!(".tmp-{}-{:x}", std::process::id(), temp_nonce()));
        {
            let mut file = fs::File::create(&temp)?;
            file.write_all(bytes)?;
            file.flush()?;
        }
        if let Err(e) = fs::rename(&temp, &path) {
            let _ = fs::remove_file(&temp);
            return Err(e.into());
        }
        let mut total = self.total.lock();
        let current = match *total {
            Some(known) => known.saturating_sub(replaced) + bytes.len() as u64,
            None => scan(&self.root).iter().map(|e| e.size).sum(),
        };
        *total = Some(current);
        if self.max_bytes > 0 && current > self.max_bytes {
            *total = Some(evict(&self.root, self.max_bytes, Some(&path)));
        }
        Ok(path)
    }

    /// Bytes currently held.
    pub fn total_bytes(&self) -> u64 {
        let mut total = self.total.lock();
        *total.get_or_insert_with(|| scan(&self.root).iter().map(|e| e.size).sum())
    }

    /// Evict down to the cap now (e.g. after lowering it in settings).
    /// Returns the bytes left.
    pub fn enforce_cap(&self) -> u64 {
        let mut total = self.total.lock();
        let left = if self.max_bytes > 0 {
            evict(&self.root, self.max_bytes, None)
        } else {
            scan(&self.root).iter().map(|e| e.size).sum()
        };
        *total = Some(left);
        left
    }

    /// Remove everything cached for one account (when it is deleted).
    pub fn remove_account(&self, account: AccountId) -> Result<()> {
        let dir = self.root.join(account.0.to_string());
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        *self.total.lock() = None;
        Ok(())
    }
}

fn temp_nonce() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

struct Entry {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
}

/// Every regular file under `root` (three levels deep at most). Symlinks are
/// not followed.
fn scan(root: &Path) -> Vec<Entry> {
    fn walk(dir: &Path, depth: u8, out: &mut Vec<Entry>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                if depth < 2 {
                    walk(&entry.path(), depth + 1, out);
                }
            } else if meta.is_file() {
                out.push(Entry {
                    path: entry.path(),
                    size: meta.len(),
                    modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                });
            }
        }
    }
    let mut out = Vec::new();
    walk(root, 0, &mut out);
    out
}

/// Delete the stalest files until at most `max_bytes` remain; returns the
/// bytes left. `keep` is exempt.
fn evict(root: &Path, max_bytes: u64, keep: Option<&Path>) -> u64 {
    let mut entries = scan(root);
    let mut total: u64 = entries.iter().map(|e| e.size).sum();
    entries.sort_by(|a, b| {
        a.modified
            .cmp(&b.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    for entry in entries {
        if total <= max_bytes {
            break;
        }
        if keep == Some(entry.path.as_path()) {
            continue;
        }
        if fs::remove_file(&entry.path).is_ok() {
            total -= entry.size;
            // Drop the per-message directory once it is empty.
            if let Some(parent) = entry.path.parent() {
                let _ = fs::remove_dir(parent);
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn filenames_from_mail_cannot_escape() {
        assert_eq!(sanitize_filename("report.pdf"), "report.pdf");
        assert_eq!(sanitize_filename("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(sanitize_filename("..\\..\\evil.exe"), "_.._evil.exe");
        assert_eq!(sanitize_filename(".bashrc"), "bashrc");
        assert_eq!(sanitize_filename("  ... "), "attachment");
        assert_eq!(sanitize_filename(""), "attachment");
        assert_eq!(sanitize_filename("a\u{0}b\nc"), "a_b_c");
        assert_eq!(sanitize_filename("C:\\x"), "C__x");
        let long = format!("{}.pdf", "é".repeat(400));
        let clean = sanitize_filename(&long);
        assert!(clean.len() <= MAX_FILENAME_BYTES && clean.ends_with(".pdf"));
        for name in ["../x", "/abs", "a/b", "..", ".", "~/.ssh/id"] {
            let clean = sanitize_filename(name);
            let mut components = Path::new(&clean).components();
            assert!(
                matches!(components.next(), Some(std::path::Component::Normal(_)))
                    && components.next().is_none(),
                "{name:?} -> {clean:?}"
            );
        }
    }

    #[test]
    fn put_get_and_paths_stay_inside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let cache = BlobCache::new(dir.path().join("attachments"), 0);
        let account = AccountId(7);
        let message = MessageId::new("../../18c2");
        assert!(cache.get(account, &message, "a.txt").is_none());
        let path = cache.put(account, &message, "../a.txt", b"hello").unwrap();
        assert!(path.starts_with(cache.root()));
        assert_eq!(fs::read(&path).unwrap(), b"hello");
        assert_eq!(cache.get(account, &message, "../a.txt"), Some(path.clone()));
        assert_eq!(cache.total_bytes(), 5);
        // Overwriting replaces, it does not double count.
        cache.put(account, &message, "../a.txt", b"hi").unwrap();
        assert_eq!(cache.total_bytes(), 2);
        // No temp files are left behind.
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1);
        cache.remove_account(account).unwrap();
        cache.remove_account(account).unwrap();
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn evicts_least_recently_used_down_to_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let cache = BlobCache::new(dir.path(), 250);
        let account = AccountId(1);
        let old = SystemTime::now() - Duration::from_secs(3600);
        let put_aged = |id: &str, age_rank: u64| {
            let path = cache
                .put(account, &MessageId::new(id), "f.bin", &[0u8; 100])
                .unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(old + Duration::from_secs(age_rank))
                .unwrap();
            path
        };
        let a = put_aged("a", 1);
        let b = put_aged("b", 2);
        assert_eq!(cache.total_bytes(), 200);
        // Reading `a` makes `b` the stalest entry.
        assert!(cache.get(account, &MessageId::new("a"), "f.bin").is_some());
        let c = cache
            .put(account, &MessageId::new("c"), "f.bin", &[0u8; 100])
            .unwrap();
        assert!(a.exists() && c.exists() && !b.exists());
        assert!(
            !b.parent().unwrap().exists(),
            "empty message dir is removed"
        );
        assert_eq!(cache.total_bytes(), 200);
        // An entry larger than the whole cap is still kept (it was just
        // asked for), everything else goes.
        let big = cache
            .put(account, &MessageId::new("big"), "f.bin", &[0u8; 400])
            .unwrap();
        assert!(big.exists() && !a.exists() && !c.exists());
        assert_eq!(cache.total_bytes(), 400);
        // A fresh instance measures the directory.
        let reopened = BlobCache::new(dir.path(), 250);
        assert_eq!(reopened.total_bytes(), 400);
        assert_eq!(reopened.enforce_cap(), 0);
        assert!(!big.exists());
    }
}
