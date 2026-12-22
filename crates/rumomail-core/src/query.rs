//! Thread-list queries and paging.
//!
//! The thread list is virtualised: the UI knows the total row count
//! ([`crate::store::MailStore::count_threads`]) and fetches windows of rows
//! ([`crate::store::MailStore::list_threads`]) as they scroll into view.
//! Ordering is always newest first: `(last_date DESC, account_id DESC,
//! thread_id DESC)`, which is a total order, so keyset cursors are stable
//! while mail arrives.

use crate::ids::{AccountId, ChannelId, LabelId, SharedLabelId, ThreadId};
use crate::model::{ThreadSummary, system_labels};
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// Which accounts a query covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountScope {
    /// Unified view across every account.
    All,
    One(AccountId),
}

impl AccountScope {
    pub fn includes(&self, account: AccountId) -> bool {
        match self {
            AccountScope::All => true,
            AccountScope::One(id) => *id == account,
        }
    }
}

/// What the list shows.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailboxView {
    /// Threads carrying a label (see the membership rule on
    /// [`crate::store::MailStore::list_threads`]). With `AccountScope::All`
    /// only system label ids make sense (user label ids differ per account).
    /// `system_labels::ALL_MAIL` selects everything outside Trash and Spam.
    Label(LabelId),
    /// Local full-text search with Gmail-style operators; the string is
    /// parsed with [`crate::search::SearchQuery::parse`].
    ///
    /// `label:<name>` resolves the name per account (case-insensitively,
    /// `-` matching space, by name or id), so with `AccountScope::All` it
    /// spans every account that has such a label; a shared label's name
    /// resolves to its linked labels. See [`crate::shared`].
    Search(String),
    /// One merged list across accounts: the union of the threads of the
    /// Gmail labels linked to this shared label, restricted to the query's
    /// scope. Same ordering and paging as any other view.
    SharedLabel(SharedLabelId),
    /// Threads carrying one of RumoMail's own labels (`Romail/Snoozed`,
    /// `Romail/Muted`), resolved per account with
    /// `MailStore::reserved_label`; accounts where the label does not exist
    /// yet contribute nothing. This is what the sidebar's "Snoozed" row
    /// shows (soonest wake time first is **not** applied: the usual order).
    Reserved(crate::labels::ReservedLabel),
    /// Every conversation with a correspondent: threads outside Trash and
    /// Spam in which some message is from, to or cc the address (lower-case;
    /// see [`crate::contacts`]).
    Contact(String),
    /// **(A16, round 4)** "Waiting for a reply": threads outside Trash and
    /// Spam whose newest message is from one of the account's own addresses
    /// and is older than `older_than_days` days (default
    /// [`WAITING_DEFAULT_DAYS`]). One indexed, keyset-paged query in the
    /// usual order: the SQLite store keeps a `WAITING` pseudo-label
    /// membership per thread (v7) and bounds `thread_labels.last_date`, so
    /// it is the ordinary label-list query; `MemoryStore` applies the same
    /// rule.
    Waiting { older_than_days: u32 },
    /// The Inbox conversations filed in a channel (see [`crate::channels`]).
    Channel(ChannelId),
}

/// Default age for [`MailboxView::Waiting`].
pub const WAITING_DEFAULT_DAYS: u32 = 3;

impl MailboxView {
    pub fn inbox() -> Self {
        MailboxView::Label(LabelId::new(system_labels::INBOX))
    }
    pub fn label(id: &str) -> Self {
        MailboxView::Label(LabelId::new(id))
    }
    pub fn shared(id: SharedLabelId) -> Self {
        MailboxView::SharedLabel(id)
    }
    /// **(A16)** The Waiting view with the default age.
    pub fn waiting() -> Self {
        MailboxView::Waiting {
            older_than_days: WAITING_DEFAULT_DAYS,
        }
    }
}

/// A list query without paging information. Cheap to clone and compare; the
/// UI uses it as the identity of "what the list is currently showing".
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ThreadQuery {
    pub scope: AccountScope,
    pub view: MailboxView,
}

impl ThreadQuery {
    pub fn new(scope: AccountScope, view: MailboxView) -> Self {
        Self { scope, view }
    }
    pub fn inbox(scope: AccountScope) -> Self {
        Self {
            scope,
            view: MailboxView::inbox(),
        }
    }
}

/// Keyset cursor: the sort key of the last row of the previous page.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ThreadCursor {
    /// The row's **sort date** (`ThreadSummary::sort_date`: its newest
    /// message, or the later time a snooze brought it back).
    pub last_date: Timestamp,
    pub account_id: AccountId,
    pub thread_id: ThreadId,
}

impl ThreadCursor {
    pub fn after(row: &ThreadSummary) -> Self {
        Self {
            last_date: row.sort_date(),
            account_id: row.key.account_id,
            thread_id: row.key.thread_id.clone(),
        }
    }
}

/// Where a page starts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageStart {
    /// The newest rows.
    #[default]
    Top,
    /// Rows strictly after this cursor. O(log n); use for sequential paging.
    After(ThreadCursor),
    /// Skip this many rows. O(offset) but index-only; use for random access
    /// when the user drags the scrollbar or jumps (`G`).
    Offset(u64),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PageRequest {
    pub start: PageStart,
    /// Maximum rows to return. The store clamps this to `1..=MAX_PAGE_SIZE`.
    pub limit: u32,
}

impl PageRequest {
    /// Upper bound on `limit` honoured by stores.
    pub const MAX_PAGE_SIZE: u32 = 500;
    /// The page size the thread list uses by default.
    pub const DEFAULT_PAGE_SIZE: u32 = 100;

    pub fn top(limit: u32) -> Self {
        Self {
            start: PageStart::Top,
            limit,
        }
    }
    pub fn after(cursor: ThreadCursor, limit: u32) -> Self {
        Self {
            start: PageStart::After(cursor),
            limit,
        }
    }
    pub fn offset(offset: u64, limit: u32) -> Self {
        Self {
            start: PageStart::Offset(offset),
            limit,
        }
    }
    pub fn clamped_limit(&self) -> u32 {
        self.limit.clamp(1, Self::MAX_PAGE_SIZE)
    }
}

impl Default for PageRequest {
    fn default() -> Self {
        Self::top(Self::DEFAULT_PAGE_SIZE)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadPage {
    /// Rows in display order (newest first).
    pub threads: Vec<ThreadSummary>,
    /// Cursor for the following page; `None` when this page reached the end.
    pub next: Option<ThreadCursor>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_and_limits() {
        assert!(AccountScope::All.includes(AccountId(9)));
        assert!(AccountScope::One(AccountId(1)).includes(AccountId(1)));
        assert!(!AccountScope::One(AccountId(1)).includes(AccountId(2)));
        assert_eq!(PageRequest::top(0).clamped_limit(), 1);
        assert_eq!(
            PageRequest::top(10_000).clamped_limit(),
            PageRequest::MAX_PAGE_SIZE
        );
        assert_eq!(PageRequest::default().limit, PageRequest::DEFAULT_PAGE_SIZE);
        assert_eq!(MailboxView::inbox(), MailboxView::label("INBOX"));
        assert_eq!(
            serde_json::to_string(&MailboxView::shared(SharedLabelId(2))).unwrap(),
            r#"{"shared_label":2}"#
        );
    }
}
