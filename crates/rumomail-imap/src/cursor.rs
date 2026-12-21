//! The opaque sync cursor of an IMAP account.
//!
//! `rumomail-core` only stores and returns a [`SyncCursor`] string; this
//! module defines what is inside it for IMAP accounts: per synced mailbox,
//! the three numbers incremental sync needs.
//!
//! * Gmail: `[Gmail]/All Mail`, plus Trash and Spam (messages there are not
//!   in All Mail).
//! * Other servers: every selectable folder that is synced.
//!
//! A changed UIDVALIDITY invalidates every UID of that mailbox: the backend
//! answers `Error::HistoryExpired` and the engine runs a full resync.

use rumomail_core::account::SyncCursor;
use serde::{Deserialize, Serialize};

/// Version of the cursor format; a cursor of another version cannot be
/// continued (full resync).
pub const CURSOR_VERSION: u32 = 1;

/// Where incremental sync stands in one mailbox.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MailboxPosition {
    /// The mailbox's server name (decoded from modified UTF-7).
    pub mailbox: String,
    pub uid_validity: u32,
    /// `HIGHESTMODSEQ` when the cursor was taken; 0 on a server without
    /// CONDSTORE (changes are then found by comparing flags).
    #[serde(default)]
    pub highest_modseq: u64,
    /// `UIDNEXT` when the cursor was taken: UIDs from here on are new.
    pub uid_next: u32,
    /// Number of messages when the cursor was taken. Together with the new
    /// UIDs it tells whether anything was expunged, on servers that do not
    /// report removals (no QRESYNC; Gmail is one of them).
    #[serde(default)]
    pub exists: u32,
}

/// The decoded form of an IMAP account's [`SyncCursor`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImapCursor {
    pub v: u32,
    /// Generation of the removals reported with this cursor (see
    /// `crate::index`): once the engine comes back with it, those removals
    /// are known to be committed.
    #[serde(default, rename = "g")]
    pub generation: u64,
    pub mailboxes: Vec<MailboxPosition>,
}

impl ImapCursor {
    pub fn new(mut mailboxes: Vec<MailboxPosition>, generation: u64) -> Self {
        mailboxes.sort_by(|a, b| a.mailbox.cmp(&b.mailbox));
        Self {
            v: CURSOR_VERSION,
            generation,
            mailboxes,
        }
    }

    pub fn position(&self, mailbox: &str) -> Option<&MailboxPosition> {
        self.mailboxes.iter().find(|m| m.mailbox == mailbox)
    }

    /// The cursor string handed to the engine (compact JSON; stable field
    /// order, so equal positions give equal strings).
    pub fn encode(&self) -> SyncCursor {
        SyncCursor(serde_json::to_string(self).unwrap_or_default())
    }

    /// `None` for anything that is not an IMAP cursor of this version
    /// (a Gmail API history id, a cursor of a newer build, garbage): the
    /// caller answers `Error::HistoryExpired`.
    pub fn decode(cursor: &SyncCursor) -> Option<Self> {
        let parsed: ImapCursor = serde_json::from_str(cursor.as_str()).ok()?;
        (parsed.v == CURSOR_VERSION).then_some(parsed)
    }

    /// Whether `now` (the server's current state of the same mailbox) can
    /// be reached incrementally from this cursor: the mailbox is known and
    /// its UIDVALIDITY is unchanged.
    pub fn continues_to(&self, now: &MailboxPosition) -> bool {
        self.position(&now.mailbox)
            .is_some_and(|then| then.uid_validity == now.uid_validity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::ids::HistoryId;

    fn position(mailbox: &str, uid_validity: u32) -> MailboxPosition {
        MailboxPosition {
            mailbox: mailbox.into(),
            uid_validity,
            highest_modseq: 9_001,
            uid_next: 4_242,
            exists: 17,
        }
    }

    #[test]
    fn cursor_round_trips_and_is_canonical() {
        let a = ImapCursor::new(
            vec![
                position("[Gmail]/Trash", 7),
                position("[Gmail]/All Mail", 3),
            ],
            4,
        );
        let b = ImapCursor::new(
            vec![
                position("[Gmail]/All Mail", 3),
                position("[Gmail]/Trash", 7),
            ],
            4,
        );
        assert_eq!(a.encode(), b.encode(), "order does not matter");
        let decoded = ImapCursor::decode(&a.encode()).unwrap();
        assert_eq!(decoded, a);
        assert_eq!(
            decoded.position("[Gmail]/All Mail").unwrap().uid_next,
            4_242
        );
        assert_eq!(decoded.generation, 4);
        assert!(decoded.position("INBOX").is_none());
        // A cursor written before `exists` and the generation were added.
        let old = SyncCursor(
            r#"{"v":1,"mailboxes":[{"mailbox":"INBOX","uid_validity":1,"uid_next":5}]}"#.into(),
        );
        let decoded = ImapCursor::decode(&old).unwrap();
        assert_eq!(decoded.generation, 0);
        assert_eq!(decoded.position("INBOX").unwrap().exists, 0);
    }

    #[test]
    fn foreign_cursors_are_rejected() {
        // A Gmail API history id is not an IMAP cursor, and vice versa.
        let api = SyncCursor::gmail_history(HistoryId(123));
        assert!(ImapCursor::decode(&api).is_none());
        let imap = ImapCursor::new(vec![position("INBOX", 1)], 0).encode();
        assert_eq!(imap.as_gmail_history(), None);
        assert!(ImapCursor::decode(&SyncCursor("{\"v\":99,\"mailboxes\":[]}".into())).is_none());
        assert!(ImapCursor::decode(&SyncCursor(String::new())).is_none());
    }

    #[test]
    fn a_changed_uidvalidity_cannot_be_continued() {
        let cursor = ImapCursor::new(vec![position("INBOX", 5)], 0);
        assert!(cursor.continues_to(&position("INBOX", 5)));
        assert!(!cursor.continues_to(&position("INBOX", 6)));
        assert!(!cursor.continues_to(&position("Archive", 5)));
    }
}
