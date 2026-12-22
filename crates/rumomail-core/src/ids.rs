//! Strongly typed identifiers.
//!
//! Gmail ids (`ThreadId`, `MessageId`, `LabelId`, `AttachmentId`, `DraftId`)
//! are opaque strings chosen by Google and are only unique *within one
//! account*. Anything that crosses accounts must carry an [`AccountId`] too;
//! [`ThreadKey`] is the usual pairing.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Local identifier of a signed-in account. Assigned by the store
/// (`MailStore::insert_account`) as the SQLite rowid; never reused.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct AccountId(pub i64);

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Gmail `historyId`: a monotonically increasing mailbox version. Gmail sends
/// it as a decimal string; we store it as an integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HistoryId(pub u64);

impl fmt::Display for HistoryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Local identifier of a shared label (an app-level label spanning accounts;
/// see [`crate::shared`]). Assigned by the store; never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SharedLabelId(pub i64);

impl fmt::Display for SharedLabelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Local identifier of a channel (see [`crate::channels`]). Assigned by the
/// store; never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChannelId(pub i64);

impl fmt::Display for ChannelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Local identifier of an outbox entry (SQLite rowid; ordering = replay order).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MutationId(pub i64);

impl fmt::Display for MutationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                Self(s.to_owned())
            }
        }
        impl From<String> for $name {
            fn from(s: String) -> Self {
                Self(s)
            }
        }
        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

string_id!(
    /// Gmail thread id (hex string, e.g. `"18c2f0a1b2c3d4e5"`).
    ThreadId
);
string_id!(
    /// Gmail message id. For a message that only exists locally (queued send
    /// not yet accepted by Gmail) the id is `"local:<uuid>"`; see
    /// [`MessageId::is_local`].
    MessageId
);
string_id!(
    /// Gmail label id. System labels use fixed upper-case ids (see
    /// [`crate::model::system_labels`]); user labels look like `"Label_12"`.
    /// A label created locally whose `labels.create` is still queued in the
    /// outbox has a `"local:<uuid>"` id ([`LabelId::is_local`]) until the
    /// store rewrites it (`MailStore::rebind_label`).
    LabelId
);
string_id!(
    /// Gmail attachment id (long opaque token, only valid with its message id).
    AttachmentId
);
string_id!(
    /// Draft id. Drafts are created locally first with a `"local:<uuid>"` id
    /// and get their Gmail id (`"r-123..."`) once the outbox has pushed them;
    /// the store rewrites the id in place (`MailStore::rebind_draft`).
    DraftId
);

string_id!(
    /// Gmail filter id (`users.settings.filters`). A filter created locally
    /// whose `filters.create` is still queued has a `"local:<uuid>"` id
    /// ([`FilterId::is_local`]) until `MailStore::rebind_filter`.
    FilterId
);

/// Prefix of ids minted locally before Gmail has assigned a real one.
pub const LOCAL_ID_PREFIX: &str = "local:";

impl MessageId {
    pub fn is_local(&self) -> bool {
        self.0.starts_with(LOCAL_ID_PREFIX)
    }
}

impl DraftId {
    pub fn is_local(&self) -> bool {
        self.0.starts_with(LOCAL_ID_PREFIX)
    }
}

impl LabelId {
    pub fn is_local(&self) -> bool {
        self.0.starts_with(LOCAL_ID_PREFIX)
    }
}

impl FilterId {
    pub fn is_local(&self) -> bool {
        self.0.starts_with(LOCAL_ID_PREFIX)
    }
}

/// A thread in a specific account: the unit the list, the reader and every
/// thread-level action operate on.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ThreadKey {
    pub account_id: AccountId,
    pub thread_id: ThreadId,
}

impl ThreadKey {
    pub fn new(account_id: AccountId, thread_id: impl Into<ThreadId>) -> Self {
        Self {
            account_id,
            thread_id: thread_id.into(),
        }
    }
}

impl fmt::Display for ThreadKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.account_id, self.thread_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_serialize_transparently() {
        let key = ThreadKey::new(AccountId(3), "abc");
        let json = serde_json::to_string(&key).unwrap();
        assert_eq!(json, r#"{"account_id":3,"thread_id":"abc"}"#);
        assert_eq!(serde_json::from_str::<ThreadKey>(&json).unwrap(), key);
        assert_eq!(key.to_string(), "3/abc");
    }

    #[test]
    fn local_ids_are_recognised() {
        assert!(MessageId::new("local:1234").is_local());
        assert!(!MessageId::new("18c2f0a1").is_local());
        assert!(DraftId::new(format!("{LOCAL_ID_PREFIX}x")).is_local());
        assert!(!DraftId::new("r-99").is_local());
        assert!(LabelId::new("local:abc").is_local());
        assert!(!LabelId::new("Label_12").is_local());
        assert!(!LabelId::new("INBOX").is_local());
        assert_eq!(serde_json::to_string(&SharedLabelId(4)).unwrap(), "4");
    }
}
