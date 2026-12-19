//! The mailbox of one mock user.
//!
//! Two models share the structures. In the Gmail model a message exists
//! once, with labels and a place (All Mail, Trash or Spam), and every
//! mailbox is a *view* computed from that, as on the real service: Inbox
//! and label folders show the messages carrying the label, All Mail shows
//! everything outside Trash and Spam. In the plain model each mailbox
//! owns its messages.
//!
//! Every mailbox keeps UIDVALIDITY, UIDNEXT, a mod-sequence per message
//! and a log of expunged UIDs (for QRESYNC's `VANISHED (EARLIER)`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

pub(crate) const ALL: &str = "[Gmail]/All Mail";
pub(crate) const TRASH: &str = "[Gmail]/Trash";
pub(crate) const SPAM: &str = "[Gmail]/Spam";
pub(crate) const DRAFTS: &str = "[Gmail]/Drafts";
pub(crate) const SENT: &str = "[Gmail]/Sent Mail";
pub(crate) const STARRED: &str = "[Gmail]/Starred";
pub(crate) const IMPORTANT: &str = "[Gmail]/Important";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    All,
    Trash,
    Spam,
}

#[derive(Clone, Debug)]
pub(crate) struct Msg {
    pub raw: Arc<Vec<u8>>,
    pub internal_date: i64,
    pub thrid: u64,
    /// `\Seen`, `\Flagged`, `\Draft`, `\Answered` (shared by all views).
    pub flags: BTreeSet<String>,
    /// Gmail model: `\Inbox`, `\Sent`, `\Draft`, `\Important`, user labels.
    pub labels: BTreeSet<String>,
    pub place: Place,
    pub message_id: Option<String>,
    /// Mailbox -> UID, wherever the message is currently visible.
    pub uids: HashMap<String, u32>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Slot {
    pub id: u64,
    pub modseq: u64,
    /// `\Deleted` is per mailbox.
    pub deleted: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Mbox {
    pub uid_validity: u32,
    pub uid_next: u32,
    pub highest_modseq: u64,
    /// SPECIAL-USE attributes (`\All`, `\Trash`, …) and `\Noselect`.
    pub attrs: Vec<&'static str>,
    pub entries: BTreeMap<u32, Slot>,
    /// (mod-sequence of the removal, uid)
    pub expunged: Vec<(u64, u32)>,
}

impl Mbox {
    fn new(uid_validity: u32, modseq: u64, attrs: &[&'static str]) -> Self {
        Mbox {
            uid_validity,
            uid_next: 1,
            highest_modseq: modseq,
            attrs: attrs.to_vec(),
            entries: BTreeMap::new(),
            expunged: Vec::new(),
        }
    }
    pub fn selectable(&self) -> bool {
        !self.attrs.contains(&"\\Noselect")
    }
}

/// What a test sees of a stored message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MockMessage {
    pub id: u64,
    pub thread_id: u64,
    pub message_id: Option<String>,
    pub flags: Vec<String>,
    pub labels: Vec<String>,
    /// The mailboxes the message is visible in.
    pub mailboxes: Vec<String>,
    pub size: usize,
}

impl MockMessage {
    pub fn in_mailbox(&self, name: &str) -> bool {
        self.mailboxes.iter().any(|m| m == name)
    }
    pub fn has_flag(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f.eq_ignore_ascii_case(flag))
    }
    pub fn has_label(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }
}

pub(crate) struct Store {
    pub gmail: bool,
    pub delimiter: char,
    next_id: u64,
    next_uid_validity: u32,
    pub modseq: u64,
    pub msgs: HashMap<u64, Msg>,
    pub boxes: BTreeMap<String, Mbox>,
    /// Bumped on every change; IDLE sessions watch it.
    pub version: u64,
}

fn header_ids(raw: &[u8]) -> (Option<String>, Vec<String>) {
    let fields = crate::mime::parse_headers(raw);
    let mut refs = fields.references;
    refs.extend(fields.in_reply_to);
    (fields.message_id, refs)
}

impl Store {
    pub fn new(gmail: bool, delimiter: char) -> Self {
        let mut store = Store {
            gmail,
            delimiter,
            // Looks like a Gmail id: 16 hex digits.
            next_id: 0x18c2_f0a1_0000_0000,
            next_uid_validity: 600,
            modseq: 1,
            msgs: HashMap::new(),
            boxes: BTreeMap::new(),
            version: 0,
        };
        if gmail {
            store.add_box("INBOX", &[]);
            store.add_box("[Gmail]", &["\\Noselect", "\\HasChildren"]);
            store.add_box(ALL, &["\\All"]);
            store.add_box(DRAFTS, &["\\Drafts"]);
            store.add_box(IMPORTANT, &["\\Important"]);
            store.add_box(SENT, &["\\Sent"]);
            store.add_box(SPAM, &["\\Junk"]);
            store.add_box(STARRED, &["\\Flagged"]);
            store.add_box(TRASH, &["\\Trash"]);
        } else {
            store.add_box("INBOX", &[]);
            for (name, attr) in [
                ("Sent", "\\Sent"),
                ("Drafts", "\\Drafts"),
                ("Trash", "\\Trash"),
                ("Junk", "\\Junk"),
            ] {
                store.add_box(name, &[attr]);
            }
        }
        store
    }

    fn add_box(&mut self, name: &str, attrs: &[&'static str]) {
        self.next_uid_validity += 1;
        self.boxes.insert(
            name.to_owned(),
            Mbox::new(self.next_uid_validity, self.modseq, attrs),
        );
    }

    fn bump(&mut self) -> u64 {
        self.modseq += 1;
        self.version += 1;
        self.modseq
    }

    fn new_id(&mut self) -> u64 {
        self.next_id += 0x1_0001;
        self.next_id
    }

    /// Gmail threads by references; a message that refers to nothing known
    /// starts a thread of its own.
    fn thread_for(&self, id: u64, refs: &[String]) -> u64 {
        if !self.gmail {
            return id;
        }
        for reference in refs.iter().rev() {
            if let Some(parent) = self
                .msgs
                .values()
                .find(|m| m.message_id.as_deref() == Some(reference.as_str()))
            {
                return parent.thrid;
            }
        }
        id
    }

    // ----- Gmail views ---------------------------------------------------------

    fn wants(name: &str, msg: &Msg) -> bool {
        match name {
            ALL => msg.place == Place::All,
            TRASH => msg.place == Place::Trash,
            SPAM => msg.place == Place::Spam,
            _ if msg.place != Place::All => false,
            "INBOX" => msg.labels.contains("\\Inbox"),
            DRAFTS => msg.labels.contains("\\Draft"),
            SENT => msg.labels.contains("\\Sent"),
            IMPORTANT => msg.labels.contains("\\Important"),
            STARRED => msg.flags.contains("\\Flagged"),
            label => msg.labels.contains(label),
        }
    }

    fn show(&mut self, name: &str, id: u64) -> u32 {
        let modseq = self.bump();
        let Some(mbox) = self.boxes.get_mut(name) else {
            return 0;
        };
        let uid = mbox.uid_next;
        mbox.uid_next += 1;
        mbox.highest_modseq = modseq;
        mbox.entries.insert(
            uid,
            Slot {
                id,
                modseq,
                deleted: false,
            },
        );
        if let Some(msg) = self.msgs.get_mut(&id) {
            msg.uids.insert(name.to_owned(), uid);
        }
        uid
    }

    fn hide(&mut self, name: &str, id: u64) {
        let modseq = self.bump();
        let uid = self.msgs.get_mut(&id).and_then(|m| m.uids.remove(name));
        if let (Some(uid), Some(mbox)) = (uid, self.boxes.get_mut(name)) {
            mbox.entries.remove(&uid);
            mbox.expunged.push((modseq, uid));
            mbox.highest_modseq = modseq;
        }
    }

    /// Recompute where a Gmail message is visible after a change; with
    /// `changed`, its flags or labels changed (mod-sequences move on).
    fn refresh(&mut self, id: u64, changed: bool) {
        let Some(msg) = self.msgs.get(&id).cloned() else {
            return;
        };
        let names: Vec<String> = self
            .boxes
            .iter()
            .filter(|(_, b)| b.selectable())
            .map(|(n, _)| n.clone())
            .collect();
        for name in names {
            let wanted = !self.gmail || Self::wants(&name, &msg);
            let shown = msg.uids.contains_key(&name);
            match (wanted && self.gmail, shown) {
                (true, false) => {
                    self.show(&name, id);
                }
                (false, true) if self.gmail => self.hide(&name, id),
                (_, true) if changed => {
                    let modseq = self.bump();
                    if let (Some(uid), Some(mbox)) =
                        (msg.uids.get(&name), self.boxes.get_mut(&name))
                        && let Some(slot) = mbox.entries.get_mut(uid)
                    {
                        slot.modseq = modseq;
                        mbox.highest_modseq = modseq;
                    }
                }
                _ => {}
            }
        }
    }

    // ----- storing messages ----------------------------------------------------

    /// Put a message into `mailbox` (as `APPEND` or delivery does).
    /// Returns (message id, uid in that mailbox).
    pub fn append(
        &mut self,
        mailbox: &str,
        raw: Vec<u8>,
        flags: &[String],
        internal_date: i64,
    ) -> Option<(u64, u32)> {
        if !self.boxes.get(mailbox)?.selectable() {
            return None;
        }
        let id = self.new_id();
        let (message_id, refs) = header_ids(&raw);
        let thrid = self.thread_for(id, &refs);
        let mut msg = Msg {
            raw: Arc::new(raw),
            internal_date,
            thrid,
            flags: flags
                .iter()
                .filter(|f| {
                    !f.eq_ignore_ascii_case("\\Deleted") && !f.eq_ignore_ascii_case("\\Recent")
                })
                .cloned()
                .collect(),
            labels: BTreeSet::new(),
            place: Place::All,
            message_id,
            uids: HashMap::new(),
        };
        if self.gmail {
            match mailbox {
                ALL | STARRED => {}
                TRASH => msg.place = Place::Trash,
                SPAM => msg.place = Place::Spam,
                "INBOX" => {
                    msg.labels.insert("\\Inbox".into());
                }
                DRAFTS => {
                    msg.labels.insert("\\Draft".into());
                    msg.flags.insert("\\Draft".into());
                }
                SENT => {
                    msg.labels.insert("\\Sent".into());
                }
                IMPORTANT => {
                    msg.labels.insert("\\Important".into());
                }
                label => {
                    msg.labels.insert(label.to_owned());
                }
            }
            if mailbox == STARRED {
                msg.flags.insert("\\Flagged".into());
            }
            self.msgs.insert(id, msg);
            self.refresh(id, false);
        } else {
            self.msgs.insert(id, msg);
            self.show(mailbox, id);
        }
        let uid = self.msgs.get(&id)?.uids.get(mailbox).copied()?;
        Some((id, uid))
    }

    /// Gmail: a message with exactly these labels, in All Mail.
    pub fn insert_gmail(
        &mut self,
        raw: Vec<u8>,
        labels: &[&str],
        flags: &[&str],
        internal_date: i64,
    ) -> u64 {
        let id = self.new_id();
        let (message_id, refs) = header_ids(&raw);
        let thrid = self.thread_for(id, &refs);
        self.msgs.insert(
            id,
            Msg {
                raw: Arc::new(raw),
                internal_date,
                thrid,
                flags: flags.iter().map(|f| (*f).to_owned()).collect(),
                labels: labels.iter().map(|l| (*l).to_owned()).collect(),
                place: Place::All,
                message_id,
                uids: HashMap::new(),
            },
        );
        for label in labels {
            if !label.starts_with('\\') && !self.boxes.contains_key(*label) {
                self.create(label);
            }
        }
        self.refresh(id, false);
        id
    }

    // ----- changes -------------------------------------------------------------

    pub fn change_flags(&mut self, id: u64, add: &[String], remove: &[String]) {
        let Some(msg) = self.msgs.get_mut(&id) else {
            return;
        };
        let before = msg.flags.clone();
        for flag in remove {
            msg.flags.retain(|f| !f.eq_ignore_ascii_case(flag));
        }
        for flag in add {
            if !msg.flags.iter().any(|f| f.eq_ignore_ascii_case(flag)) {
                msg.flags.insert(flag.clone());
            }
        }
        if msg.flags != before {
            self.refresh(id, true);
            self.version += 1;
        }
    }

    pub fn change_labels(&mut self, id: u64, add: &[String], remove: &[String]) {
        for label in add {
            if !label.starts_with('\\') && !self.boxes.contains_key(label) {
                self.create(label);
            }
        }
        let Some(msg) = self.msgs.get_mut(&id) else {
            return;
        };
        let before = msg.labels.clone();
        for label in remove {
            msg.labels.remove(label);
        }
        for label in add {
            msg.labels.insert(label.clone());
        }
        if msg.labels != before {
            self.refresh(id, true);
            self.version += 1;
        }
    }

    pub fn set_place(&mut self, id: u64, place: Place) {
        if let Some(msg) = self.msgs.get_mut(&id)
            && msg.place != place
        {
            msg.place = place;
            self.refresh(id, true);
        }
    }

    /// Remove a message from the mailbox for good.
    pub fn destroy(&mut self, id: u64) {
        let names: Vec<String> = self
            .msgs
            .get(&id)
            .map(|m| m.uids.keys().cloned().collect())
            .unwrap_or_default();
        for name in names {
            self.hide(&name, id);
        }
        self.msgs.remove(&id);
        self.version += 1;
    }

    /// `\Deleted` on one mailbox entry.
    pub fn set_deleted(&mut self, mailbox: &str, uid: u32, deleted: bool) {
        let modseq = self.bump();
        if let Some(mbox) = self.boxes.get_mut(mailbox)
            && let Some(slot) = mbox.entries.get_mut(&uid)
            && slot.deleted != deleted
        {
            slot.deleted = deleted;
            slot.modseq = modseq;
            mbox.highest_modseq = modseq;
        }
    }

    /// Expunge one entry, with the meaning it has in this model.
    pub fn expunge(&mut self, mailbox: &str, uid: u32) {
        let Some(id) = self
            .boxes
            .get(mailbox)
            .and_then(|b| b.entries.get(&uid))
            .map(|s| s.id)
        else {
            return;
        };
        if !self.gmail {
            self.destroy(id);
            return;
        }
        match mailbox {
            // Only Trash and Spam delete for good.
            TRASH | SPAM => self.destroy(id),
            // Expunging from All Mail sends the message to the Trash.
            ALL => self.set_place(id, Place::Trash),
            // Anywhere else the label comes off and the message stays in
            // All Mail ("archive", Gmail's default for IMAP expunges).
            "INBOX" => self.change_labels(id, &[], &["\\Inbox".into()]),
            DRAFTS => self.change_labels(id, &[], &["\\Draft".into()]),
            SENT => self.change_labels(id, &[], &["\\Sent".into()]),
            IMPORTANT => self.change_labels(id, &[], &["\\Important".into()]),
            STARRED => self.change_flags(id, &[], &["\\Flagged".into()]),
            label => self.change_labels(id, &[], &[label.to_owned()]),
        }
    }

    /// `COPY`: the UID of the copy in `target`.
    pub fn copy(&mut self, mailbox: &str, uid: u32, target: &str) -> Option<u32> {
        let id = self.boxes.get(mailbox)?.entries.get(&uid)?.id;
        if !self.boxes.get(target)?.selectable() {
            return None;
        }
        if !self.gmail {
            let msg = self.msgs.get(&id)?.clone();
            let flags: Vec<String> = msg.flags.iter().cloned().collect();
            let (_, uid) = self.append(target, msg.raw.to_vec(), &flags, msg.internal_date)?;
            return Some(uid);
        }
        match target {
            TRASH => self.set_place(id, Place::Trash),
            SPAM => self.set_place(id, Place::Spam),
            ALL => self.set_place(id, Place::All),
            "INBOX" => {
                self.set_place(id, Place::All);
                self.change_labels(id, &["\\Inbox".into()], &[]);
            }
            STARRED => self.change_flags(id, &["\\Flagged".into()], &[]),
            IMPORTANT => self.change_labels(id, &["\\Important".into()], &[]),
            DRAFTS | SENT => return None,
            label => {
                self.set_place(id, Place::All);
                self.change_labels(id, &[label.to_owned()], &[]);
            }
        }
        self.msgs.get(&id)?.uids.get(target).copied()
    }

    /// `MOVE`: the UID in `target`.
    pub fn move_to(&mut self, mailbox: &str, uid: u32, target: &str) -> Option<u32> {
        let id = self.boxes.get(mailbox)?.entries.get(&uid)?.id;
        if !self.gmail {
            let new = self.copy(mailbox, uid, target)?;
            self.destroy(id);
            return Some(new);
        }
        let new = self.copy(mailbox, uid, target);
        // Leaving a label folder takes the label off.
        if mailbox != target {
            match mailbox {
                ALL | TRASH | SPAM | STARRED => {}
                "INBOX" => self.change_labels(id, &[], &["\\Inbox".into()]),
                DRAFTS | SENT | IMPORTANT => {}
                label => self.change_labels(id, &[], &[label.to_owned()]),
            }
        }
        new.or_else(|| self.msgs.get(&id)?.uids.get(target).copied())
    }

    // ----- mailboxes -----------------------------------------------------------

    pub fn create(&mut self, name: &str) -> bool {
        if self.boxes.contains_key(name) || name.is_empty() {
            return false;
        }
        self.add_box(name, &[]);
        self.version += 1;
        true
    }

    pub fn delete_box(&mut self, name: &str) -> bool {
        match self.boxes.get(name) {
            Some(mbox) if mbox.attrs.is_empty() && name != "INBOX" => {}
            _ => return false,
        }
        let ids: Vec<u64> = self.boxes[name].entries.values().map(|s| s.id).collect();
        for id in ids {
            if self.gmail {
                // Deleting a label takes it off its messages.
                self.change_labels(id, &[], &[name.to_owned()]);
            } else {
                self.destroy(id);
            }
        }
        self.boxes.remove(name);
        self.version += 1;
        true
    }

    pub fn rename_box(&mut self, from: &str, to: &str) -> bool {
        if self.boxes.contains_key(to) || to.is_empty() {
            return false;
        }
        match self.boxes.get(from) {
            Some(mbox) if mbox.attrs.is_empty() && from != "INBOX" => {}
            _ => return false,
        }
        let Some(mbox) = self.boxes.remove(from) else {
            return false;
        };
        let ids: Vec<u64> = mbox.entries.values().map(|s| s.id).collect();
        self.boxes.insert(to.to_owned(), mbox);
        for id in ids {
            let modseq = self.bump();
            if let Some(msg) = self.msgs.get_mut(&id) {
                if let Some(uid) = msg.uids.remove(from) {
                    msg.uids.insert(to.to_owned(), uid);
                }
                if msg.labels.remove(from) {
                    msg.labels.insert(to.to_owned());
                }
                // The label set changed: every view of the message moves on.
                let uids: Vec<(String, u32)> =
                    msg.uids.iter().map(|(n, u)| (n.clone(), *u)).collect();
                for (name, uid) in uids {
                    if let Some(mbox) = self.boxes.get_mut(&name)
                        && let Some(slot) = mbox.entries.get_mut(&uid)
                    {
                        slot.modseq = modseq;
                        mbox.highest_modseq = modseq;
                    }
                }
            }
        }
        self.version += 1;
        true
    }

    /// Give `mailbox` a new UIDVALIDITY and renumber its messages, as a
    /// server does after rebuilding a mailbox.
    pub fn renumber(&mut self, mailbox: &str) {
        self.next_uid_validity += 1;
        let uid_validity = self.next_uid_validity;
        let modseq = self.bump();
        let Some(mbox) = self.boxes.get_mut(mailbox) else {
            return;
        };
        let slots: Vec<Slot> = mbox.entries.values().copied().collect();
        mbox.entries.clear();
        mbox.expunged.clear();
        mbox.uid_validity = uid_validity;
        mbox.highest_modseq = modseq;
        // Not from 1: a client that kept old UIDs must not find them.
        mbox.uid_next = 1000;
        let mut moved = Vec::new();
        for slot in slots {
            let uid = mbox.uid_next;
            mbox.uid_next += 1;
            mbox.entries.insert(uid, Slot { modseq, ..slot });
            moved.push((slot.id, uid));
        }
        for (id, uid) in moved {
            if let Some(msg) = self.msgs.get_mut(&id) {
                msg.uids.insert(mailbox.to_owned(), uid);
            }
        }
    }

    // ----- reading -------------------------------------------------------------

    pub fn describe(&self, id: u64) -> Option<MockMessage> {
        let msg = self.msgs.get(&id)?;
        let mut mailboxes: Vec<String> = msg.uids.keys().cloned().collect();
        mailboxes.sort();
        Some(MockMessage {
            id,
            thread_id: msg.thrid,
            message_id: msg.message_id.clone(),
            flags: msg.flags.iter().cloned().collect(),
            labels: msg.labels.iter().cloned().collect(),
            mailboxes,
            size: msg.raw.len(),
        })
    }

    pub fn all_messages(&self) -> Vec<MockMessage> {
        let mut ids: Vec<u64> = self.msgs.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter().filter_map(|id| self.describe(id)).collect()
    }

    /// The labels of a message as `X-GM-LABELS` lists them in `mailbox`
    /// (the label of the mailbox itself is left out, as Gmail does).
    pub fn gm_labels(&self, msg: &Msg, mailbox: &str) -> Vec<String> {
        let own = match mailbox {
            "INBOX" => "\\Inbox",
            DRAFTS => "\\Draft",
            SENT => "\\Sent",
            IMPORTANT => "\\Important",
            other => other,
        };
        let mut labels: Vec<String> = msg
            .labels
            .iter()
            .filter(|l| l.as_str() != own)
            .cloned()
            .collect();
        if msg.flags.contains("\\Flagged") && mailbox != STARRED {
            labels.push("\\Starred".into());
        }
        labels
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::mail::MockMail;

    fn mail(subject: &str) -> Vec<u8> {
        MockMail::new(("A", "a@example.com"), "me@example.com", subject, "body").to_rfc822()
    }

    #[test]
    fn gmail_mailboxes_are_views_of_one_message() {
        let mut store = Store::new(true, '/');
        let id = store.insert_gmail(mail("one"), &["\\Inbox", "Work"], &[], 1);
        let m = store.describe(id).unwrap();
        assert_eq!(m.mailboxes, vec!["INBOX", "Work", ALL]);
        // Archive: out of the Inbox view, still in All Mail.
        let all_modseq = store.boxes[ALL].highest_modseq;
        store.change_labels(id, &[], &["\\Inbox".into()]);
        let m = store.describe(id).unwrap();
        assert_eq!(m.mailboxes, vec!["Work", ALL]);
        assert_eq!(store.boxes["INBOX"].expunged.len(), 1);
        assert!(
            store.boxes[ALL].highest_modseq > all_modseq,
            "labels changed"
        );
        // Trash: only in Trash, with a new UID there; labels are kept.
        let uid = store.msgs[&id].uids[ALL];
        assert!(store.move_to(ALL, uid, TRASH).is_some());
        let m = store.describe(id).unwrap();
        assert_eq!(m.mailboxes, vec![TRASH]);
        assert!(m.has_label("Work"));
        // Expunging in Trash deletes for good.
        let uid = store.msgs[&id].uids[TRASH];
        store.expunge(TRASH, uid);
        assert!(store.describe(id).is_none());
        assert!(store.boxes[TRASH].entries.is_empty());
    }

    #[test]
    fn gmail_expunge_outside_trash_only_removes_the_label() {
        let mut store = Store::new(true, '/');
        let (id, uid) = store
            .append(DRAFTS, mail("draft"), &["\\Seen".into()], 1)
            .unwrap();
        assert!(store.describe(id).unwrap().has_flag("\\Draft"));
        store.expunge(DRAFTS, uid);
        let m = store.describe(id).unwrap();
        assert_eq!(m.mailboxes, vec![ALL], "still in All Mail");
        assert!(!m.has_label("\\Draft"));
    }

    #[test]
    fn gmail_threads_follow_references() {
        let mut store = Store::new(true, '/');
        let first = MockMail::new(("A", "a@example.com"), "me@example.com", "s", "b");
        let reply = MockMail::new(("Me", "me@example.com"), "a@example.com", "Re: s", "ok")
            .reply_to(&first);
        let a = store.insert_gmail(first.to_rfc822(), &["\\Inbox"], &[], 1);
        let b = store.insert_gmail(reply.to_rfc822(), &["\\Sent"], &["\\Seen"], 2);
        let c = store.insert_gmail(mail("other"), &["\\Inbox"], &[], 3);
        assert_eq!(store.msgs[&a].thrid, store.msgs[&b].thrid);
        assert_ne!(store.msgs[&a].thrid, store.msgs[&c].thrid);
        // X-GM-LABELS leaves out the label of the mailbox being read.
        let labels = store.gm_labels(&store.msgs[&a], "INBOX");
        assert!(labels.is_empty());
        assert_eq!(store.gm_labels(&store.msgs[&a], ALL), vec!["\\Inbox"]);
    }

    #[test]
    fn plain_mailboxes_own_their_messages() {
        let mut store = Store::new(false, '/');
        let (id, uid) = store.append("INBOX", mail("one"), &[], 1).unwrap();
        let moved = store.move_to("INBOX", uid, "Trash").unwrap();
        assert!(store.describe(id).is_none(), "the original is gone");
        assert_eq!(store.boxes["INBOX"].expunged.len(), 1);
        assert_eq!(store.boxes["Trash"].entries.len(), 1);
        store.set_deleted("Trash", moved, true);
        assert!(store.boxes["Trash"].entries[&moved].deleted);
        store.expunge("Trash", moved);
        assert!(store.msgs.is_empty());
        assert!(store.create("Projects"));
        assert!(!store.create("Projects"));
        assert!(store.rename_box("Projects", "Work"));
        assert!(!store.delete_box("INBOX"));
        assert!(store.delete_box("Work"));
    }

    #[test]
    fn renumbering_changes_uidvalidity_and_uids() {
        let mut store = Store::new(true, '/');
        let id = store.insert_gmail(mail("one"), &["\\Inbox"], &[], 1);
        let before = (store.boxes[ALL].uid_validity, store.msgs[&id].uids[ALL]);
        store.renumber(ALL);
        let after = (store.boxes[ALL].uid_validity, store.msgs[&id].uids[ALL]);
        assert_ne!(before.0, after.0);
        assert_ne!(before.1, after.1);
        assert!(store.boxes[ALL].entries.contains_key(&after.1));
    }
}
