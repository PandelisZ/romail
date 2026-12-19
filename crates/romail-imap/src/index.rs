//! The UID index: which messages of each mailbox this backend has reported
//! to the engine, by UID, with their ids.
//!
//! IMAP identifies a removed message only by its UID (`VANISHED`, or a UID
//! that is simply gone), while the contract reports removals by message and
//! thread id; a UID that no longer exists cannot be asked for its ids. The
//! index answers that, lets a server without CONDSTORE be diffed (the
//! `sig` of the last reported label set), and on servers without Gmail's
//! thread ids records which messages form a thread.
//!
//! Removals are kept as tombstones carrying the cursor generation in which
//! they were reported, and are only dropped once the engine comes back with
//! a cursor of at least that generation, i.e. after it has committed the
//! page that reported them. A crash between reporting and committing
//! therefore replays the removal instead of losing it.
//!
//! With a state directory the index is persisted as an append-only journal
//! (compacted when it grows); without one it lives in memory and is rebuilt
//! from the server once per session.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// `X-GM-MSGID`; 0 on servers without Gmail's extensions (the message
    /// id is then derived from mailbox, UIDVALIDITY and UID).
    pub msgid: u64,
    /// `X-GM-THRID`, or the hash of the thread's root `Message-ID`.
    pub thrid: u64,
    /// Hash of the label set last reported (see [`label_sig`]).
    pub sig: u32,
    /// 0 while the message exists; else the cursor generation whose page
    /// reported its removal.
    pub gone: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MailboxIndex {
    pub uid_validity: u32,
    pub entries: BTreeMap<u32, Entry>,
    /// The index covers every message of this mailbox that was reported to
    /// the engine (loaded from disk, started with the mailbox's first sync,
    /// or rebuilt from the server).
    pub authoritative: bool,
}

impl MailboxIndex {
    pub fn live(&self) -> impl Iterator<Item = (u32, &Entry)> {
        self.entries
            .iter()
            .filter(|(_, e)| e.gone == 0)
            .map(|(uid, e)| (*uid, e))
    }
}

const MAGIC: &[u8; 6] = b"RMIX1\n";

/// See the module docs.
#[derive(Debug, Default)]
pub struct UidIndex {
    mailboxes: HashMap<String, MailboxIndex>,
    /// Highest cursor generation handed out.
    generation: u64,
    journal: Option<Journal>,
}

#[derive(Debug)]
struct Journal {
    path: PathBuf,
    file: Option<File>,
    /// Mailbox name -> number used in records.
    numbers: HashMap<String, u16>,
    pending: Vec<u8>,
    records: usize,
}

enum Record<'a> {
    Mailbox {
        number: u16,
        name: &'a str,
        uid_validity: u32,
    },
    Add {
        number: u16,
        uid: u32,
        entry: Entry,
    },
    Purge {
        number: u16,
        uid: u32,
    },
    Authoritative {
        number: u16,
    },
    Generation(u64),
}

fn encode(record: &Record<'_>, out: &mut Vec<u8>) {
    match record {
        Record::Mailbox {
            number,
            name,
            uid_validity,
        } => {
            out.push(b'M');
            out.extend_from_slice(&number.to_le_bytes());
            out.extend_from_slice(&uid_validity.to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
        }
        Record::Add { number, uid, entry } => {
            out.push(b'A');
            out.extend_from_slice(&number.to_le_bytes());
            out.extend_from_slice(&uid.to_le_bytes());
            out.extend_from_slice(&entry.msgid.to_le_bytes());
            out.extend_from_slice(&entry.thrid.to_le_bytes());
            out.extend_from_slice(&entry.sig.to_le_bytes());
            out.extend_from_slice(&entry.gone.to_le_bytes());
        }
        Record::Purge { number, uid } => {
            out.push(b'P');
            out.extend_from_slice(&number.to_le_bytes());
            out.extend_from_slice(&uid.to_le_bytes());
        }
        Record::Authoritative { number } => {
            out.push(b'X');
            out.extend_from_slice(&number.to_le_bytes());
        }
        Record::Generation(generation) => {
            out.push(b'G');
            out.extend_from_slice(&generation.to_le_bytes());
        }
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let slice = self.buf.get(self.pos..self.pos + n)?;
        self.pos += n;
        Some(slice)
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

impl UidIndex {
    /// An index that lives in memory only.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Load (or start) the journal at `path`. A damaged tail is ignored;
    /// an unreadable file starts an empty index.
    pub fn open(path: &Path) -> Self {
        let mut index = UidIndex::default();
        let mut numbers: HashMap<String, u16> = HashMap::new();
        let mut records = 0;
        let mut bytes = Vec::new();
        if let Ok(mut file) = File::open(path) {
            let _ = file.read_to_end(&mut bytes);
        }
        if bytes.starts_with(MAGIC) {
            let mut names: HashMap<u16, String> = HashMap::new();
            let mut r = Reader {
                buf: &bytes,
                pos: MAGIC.len(),
            };
            // Stops at the first incomplete or unknown record.
            let _: Option<()> = (|| {
                loop {
                    let tag = r.take(1)?[0];
                    records += 1;
                    match tag {
                        b'M' => {
                            let number = r.u16()?;
                            let uid_validity = r.u32()?;
                            let len = r.u16()? as usize;
                            let name = String::from_utf8(r.take(len)?.to_vec()).ok()?;
                            let mailbox = index.mailboxes.entry(name.clone()).or_default();
                            if mailbox.uid_validity != uid_validity {
                                *mailbox = MailboxIndex {
                                    uid_validity,
                                    ..Default::default()
                                };
                            }
                            numbers.insert(name.clone(), number);
                            names.insert(number, name);
                        }
                        b'A' => {
                            let number = r.u16()?;
                            let uid = r.u32()?;
                            let entry = Entry {
                                msgid: r.u64()?,
                                thrid: r.u64()?,
                                sig: r.u32()?,
                                gone: r.u64()?,
                            };
                            let name = names.get(&number)?;
                            index.mailboxes.get_mut(name)?.entries.insert(uid, entry);
                        }
                        b'P' => {
                            let number = r.u16()?;
                            let uid = r.u32()?;
                            let name = names.get(&number)?;
                            index.mailboxes.get_mut(name)?.entries.remove(&uid);
                        }
                        b'X' => {
                            let number = r.u16()?;
                            let name = names.get(&number)?;
                            index.mailboxes.get_mut(name)?.authoritative = true;
                        }
                        b'G' => index.generation = index.generation.max(r.u64()?),
                        _ => return None,
                    }
                }
            })();
        }
        index.journal = Some(Journal {
            path: path.to_owned(),
            file: None,
            numbers,
            pending: Vec::new(),
            records,
        });
        // Start from a clean file: drops a damaged tail and dead records.
        index.compact();
        index
    }

    fn log(&mut self, mailbox: &str, make: impl FnOnce(u16) -> Record<'static>) {
        let Some(journal) = &mut self.journal else {
            return;
        };
        let Some(number) = journal.numbers.get(mailbox).copied() else {
            return;
        };
        encode(&make(number), &mut journal.pending);
        journal.records += 1;
    }

    fn declare(&mut self, mailbox: &str, uid_validity: u32) {
        let Some(journal) = &mut self.journal else {
            return;
        };
        let next = journal.numbers.len() as u16;
        let number = *journal.numbers.entry(mailbox.to_owned()).or_insert(next);
        encode(
            &Record::Mailbox {
                number,
                name: mailbox,
                uid_validity,
            },
            &mut journal.pending,
        );
        journal.records += 1;
    }

    /// The index of `mailbox` under `uid_validity`; a different
    /// UIDVALIDITY empties it first (its UIDs mean nothing any more).
    pub fn mailbox(&mut self, mailbox: &str, uid_validity: u32) -> &mut MailboxIndex {
        let known = self
            .mailboxes
            .get(mailbox)
            .is_some_and(|m| m.uid_validity == uid_validity);
        if !known {
            self.mailboxes.insert(
                mailbox.to_owned(),
                MailboxIndex {
                    uid_validity,
                    ..Default::default()
                },
            );
            self.declare(mailbox, uid_validity);
        }
        self.mailboxes.entry(mailbox.to_owned()).or_default()
    }

    pub fn get(&self, mailbox: &str) -> Option<&MailboxIndex> {
        self.mailboxes.get(mailbox)
    }

    pub fn mailbox_names(&self) -> Vec<String> {
        self.mailboxes.keys().cloned().collect()
    }

    /// Record a message as reported (or update its ids / signature). A
    /// tombstone for the same UID is revived.
    pub fn put(&mut self, mailbox: &str, uid_validity: u32, uid: u32, entry: Entry) {
        let index = self.mailbox(mailbox, uid_validity);
        if index.entries.get(&uid) == Some(&entry) {
            return;
        }
        index.entries.insert(uid, entry);
        self.log(mailbox, |number| Record::Add { number, uid, entry });
    }

    /// Turn a live entry into a tombstone of `generation`.
    pub fn mark_gone(&mut self, mailbox: &str, uid: u32, generation: u64) -> Option<Entry> {
        let entry = self.mailboxes.get_mut(mailbox)?.entries.get_mut(&uid)?;
        if entry.gone == 0 {
            entry.gone = generation;
        }
        let entry = *entry;
        self.log(mailbox, |number| Record::Add { number, uid, entry });
        Some(entry)
    }

    /// Drop tombstones the engine has committed (generation <= `committed`).
    pub fn purge_committed(&mut self, committed: u64) {
        let mut dropped: Vec<(String, u32)> = Vec::new();
        for (name, mailbox) in &mut self.mailboxes {
            mailbox.entries.retain(|uid, entry| {
                let keep = entry.gone == 0 || entry.gone > committed;
                if !keep {
                    dropped.push((name.clone(), *uid));
                }
                keep
            });
        }
        for (name, uid) in dropped {
            self.log(&name, |number| Record::Purge { number, uid });
        }
    }

    pub fn set_authoritative(&mut self, mailbox: &str, uid_validity: u32) {
        let index = self.mailbox(mailbox, uid_validity);
        if !index.authoritative {
            index.authoritative = true;
            self.log(mailbox, |number| Record::Authoritative { number });
        }
    }

    /// Forget a mailbox entirely (deleted folder, changed UIDVALIDITY).
    pub fn forget(&mut self, mailbox: &str) {
        if self.mailboxes.remove(mailbox).is_some() {
            // Re-declaring with UIDVALIDITY 0 resets it on replay.
            self.declare(mailbox, 0);
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// A new generation, above `at_least`.
    pub fn next_generation(&mut self, at_least: u64) -> u64 {
        self.generation = self.generation.max(at_least) + 1;
        if let Some(journal) = &mut self.journal {
            encode(&Record::Generation(self.generation), &mut journal.pending);
            journal.records += 1;
        }
        self.generation
    }

    /// Every live message of thread `thrid`: (mailbox, uid).
    pub fn thread_members(&self, thrid: u64) -> Vec<(String, u32)> {
        let mut out = Vec::new();
        for (name, mailbox) in &self.mailboxes {
            for (uid, entry) in mailbox.live() {
                if entry.thrid == thrid {
                    out.push((name.clone(), uid));
                }
            }
        }
        out.sort();
        out
    }

    fn live_records(&self) -> usize {
        self.mailboxes.values().map(|m| m.entries.len() + 2).sum()
    }

    /// Write what changed since the last flush. Called before a result
    /// that depends on it is handed to the engine.
    pub fn flush(&mut self) {
        let live = self.live_records();
        let Some(journal) = &mut self.journal else {
            return;
        };
        if journal.records > live * 2 + 4096 {
            self.compact();
            return;
        }
        if journal.pending.is_empty() {
            return;
        }
        if journal.file.is_none() {
            journal.file = OpenOptions::new()
                .append(true)
                .create(true)
                .open(&journal.path)
                .ok();
        }
        match &mut journal.file {
            Some(file) => {
                if file.write_all(&journal.pending).is_err() {
                    tracing::warn!("the IMAP UID index could not be written");
                }
            }
            None => tracing::warn!("the IMAP UID index could not be opened for writing"),
        }
        journal.pending.clear();
    }

    /// Rewrite the journal as a snapshot.
    fn compact(&mut self) {
        let Some(mut journal) = self.journal.take() else {
            return;
        };
        let mut out = MAGIC.to_vec();
        let mut numbers = HashMap::new();
        let mut records = 0;
        encode(&Record::Generation(self.generation), &mut out);
        let mut names: Vec<&String> = self.mailboxes.keys().collect();
        names.sort();
        for (number, name) in names.into_iter().enumerate() {
            let number = number as u16;
            let mailbox = &self.mailboxes[name];
            numbers.insert(name.clone(), number);
            encode(
                &Record::Mailbox {
                    number,
                    name,
                    uid_validity: mailbox.uid_validity,
                },
                &mut out,
            );
            if mailbox.authoritative {
                encode(&Record::Authoritative { number }, &mut out);
            }
            for (uid, entry) in &mailbox.entries {
                encode(
                    &Record::Add {
                        number,
                        uid: *uid,
                        entry: *entry,
                    },
                    &mut out,
                );
                records += 1;
            }
            records += 2;
        }
        let tmp = journal.path.with_extension("tmp");
        let written = (|| -> std::io::Result<()> {
            if let Some(parent) = journal.path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = File::create(&tmp)?;
            file.write_all(&out)?;
            file.sync_all()?;
            std::fs::rename(&tmp, &journal.path)
        })();
        if written.is_err() {
            tracing::warn!("the IMAP UID index could not be saved");
        }
        journal.file = None;
        journal.numbers = numbers;
        journal.pending.clear();
        journal.records = records;
        self.journal = Some(journal);
    }
}

/// FNV-1a of a label set, order-independent.
pub fn label_sig<S: AsRef<str>>(labels: &[S]) -> u32 {
    let mut sorted: Vec<&str> = labels.iter().map(AsRef::as_ref).collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut hash: u32 = 0x811c_9dc5;
    for label in sorted {
        for b in label.bytes().chain(std::iter::once(0)) {
            hash ^= u32::from(b);
            hash = hash.wrapping_mul(0x0100_0193);
        }
    }
    // 0 is never a valid signature, so "unknown" can be told apart.
    hash.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(msgid: u64) -> Entry {
        Entry {
            msgid,
            thrid: msgid / 10,
            sig: 7,
            gone: 0,
        }
    }

    #[test]
    fn tombstones_survive_until_the_engine_has_committed_them() {
        let mut index = UidIndex::in_memory();
        index.put("All", 1, 5, entry(50));
        index.put("All", 1, 6, entry(60));
        let generation = index.next_generation(0);
        assert_eq!(generation, 1);
        assert_eq!(index.mark_gone("All", 5, generation).unwrap().msgid, 50);
        assert!(index.mark_gone("All", 99, generation).is_none());
        // Replay with the old cursor: still there.
        index.purge_committed(0);
        assert_eq!(index.get("All").unwrap().entries[&5].gone, 1);
        assert_eq!(index.get("All").unwrap().live().count(), 1);
        // Committed: dropped.
        index.purge_committed(1);
        assert!(!index.get("All").unwrap().entries.contains_key(&5));
        assert_eq!(index.next_generation(10), 11);
    }

    #[test]
    fn a_new_uidvalidity_empties_the_mailbox() {
        let mut index = UidIndex::in_memory();
        index.put("INBOX", 1, 5, entry(50));
        index.set_authoritative("INBOX", 1);
        assert!(index.get("INBOX").unwrap().authoritative);
        index.put("INBOX", 2, 1, entry(10));
        let mailbox = index.get("INBOX").unwrap();
        assert_eq!(mailbox.uid_validity, 2);
        assert_eq!(mailbox.entries.len(), 1);
        assert!(!mailbox.authoritative);
    }

    #[test]
    fn threads_are_found_across_mailboxes() {
        let mut index = UidIndex::in_memory();
        index.put("INBOX", 1, 5, entry(50));
        index.put("Sent", 9, 2, entry(51));
        index.put("Sent", 9, 3, entry(70));
        assert_eq!(
            index.thread_members(5),
            vec![("INBOX".to_owned(), 5), ("Sent".to_owned(), 2)]
        );
        index.mark_gone("Sent", 2, 1);
        assert_eq!(index.thread_members(5), vec![("INBOX".to_owned(), 5)]);
    }

    #[test]
    fn the_journal_round_trips_and_tolerates_a_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.bin");
        {
            let mut index = UidIndex::open(&path);
            index.put("[Gmail]/All Mail", 3, 5, entry(50));
            index.put("[Gmail]/All Mail", 3, 6, entry(60));
            index.put("Entwürfe", 8, 1, entry(10));
            index.set_authoritative("[Gmail]/All Mail", 3);
            let generation = index.next_generation(4);
            index.mark_gone("[Gmail]/All Mail", 6, generation);
            index.flush();
            index.put("Entwürfe", 8, 2, entry(20));
            index.purge_committed(0);
            index.flush();
        }
        // A torn write at the end.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"A\x00");
        std::fs::write(&path, &bytes).unwrap();

        let mut index = UidIndex::open(&path);
        assert_eq!(index.generation(), 5);
        let all = index.get("[Gmail]/All Mail").unwrap();
        assert!(all.authoritative);
        assert_eq!(all.uid_validity, 3);
        assert_eq!(all.entries[&5], entry(50));
        assert_eq!(all.entries[&6].gone, 5);
        assert_eq!(index.get("Entwürfe").unwrap().entries.len(), 2);
        // Purging and forgetting are journalled too.
        index.purge_committed(5);
        index.forget("Entwürfe");
        index.flush();
        let index = UidIndex::open(&path);
        assert!(
            !index
                .get("[Gmail]/All Mail")
                .unwrap()
                .entries
                .contains_key(&6)
        );
        assert!(index.get("Entwürfe").is_none_or(|m| m.entries.is_empty()));
    }

    #[test]
    fn the_journal_is_compacted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.bin");
        let mut index = UidIndex::open(&path);
        for round in 0..6 {
            for uid in 1..=2000u32 {
                index.put(
                    "INBOX",
                    1,
                    uid,
                    Entry {
                        msgid: u64::from(uid),
                        thrid: 1,
                        sig: round + 1,
                        gone: 0,
                    },
                );
            }
            index.flush();
        }
        let size = std::fs::metadata(&path).unwrap().len();
        // 2000 live entries of 35 bytes, not six times that.
        assert!(size < 2000 * 35 * 4, "{size}");
        let reloaded = UidIndex::open(&path);
        assert_eq!(reloaded.get("INBOX").unwrap().entries.len(), 2000);
        assert_eq!(reloaded.get("INBOX").unwrap().entries[&7].sig, 6);
    }

    #[test]
    fn label_signatures_ignore_order() {
        assert_eq!(
            label_sig(&["INBOX", "UNREAD"]),
            label_sig(&["UNREAD", "INBOX"])
        );
        assert_ne!(label_sig(&["INBOX"]), label_sig(&["INBOX", "UNREAD"]));
        assert_ne!(label_sig(&["AB", "C"]), label_sig(&["A", "BC"]));
        assert_ne!(label_sig::<&str>(&[]), 0);
    }
}
