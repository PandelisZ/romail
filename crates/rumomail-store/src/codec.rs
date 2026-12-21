//! Row <-> domain type mapping shared by the query modules.

use rumomail_core::ids::{AccountId, HistoryId, LabelId, MessageId, ThreadId, ThreadKey};
use rumomail_core::model::{
    Address, Attachment, Message, ThreadLocal, ThreadSummary, system_labels,
};
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, Row};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::db::R;

/// Bits of `messages.flags`: the system labels (plus "has a real attachment")
/// that search filters on, so those filters are integer tests.
pub(crate) mod flags {
    pub const UNREAD: i64 = 1;
    pub const STARRED: i64 = 1 << 1;
    pub const IMPORTANT: i64 = 1 << 2;
    /// The message has at least one non-inline attachment.
    pub const ATTACHMENT: i64 = 1 << 3;
    pub const TRASH: i64 = 1 << 4;
    pub const SPAM: i64 = 1 << 5;
    pub const DRAFT: i64 = 1 << 6;
    pub const SENT: i64 = 1 << 7;
    pub const INBOX: i64 = 1 << 8;
}

/// The flag bit that mirrors a system label, if it has one.
pub(crate) fn flag_for_label(id: &str) -> Option<i64> {
    Some(match id {
        system_labels::UNREAD => flags::UNREAD,
        system_labels::STARRED => flags::STARRED,
        system_labels::IMPORTANT => flags::IMPORTANT,
        system_labels::TRASH => flags::TRASH,
        system_labels::SPAM => flags::SPAM,
        system_labels::DRAFT => flags::DRAFT,
        system_labels::SENT => flags::SENT,
        system_labels::INBOX => flags::INBOX,
        _ => return None,
    })
}

/// Label-derived flag bits (never includes [`flags::ATTACHMENT`]).
pub(crate) fn label_flags(labels: &[LabelId]) -> i64 {
    labels
        .iter()
        .filter_map(|l| flag_for_label(l.as_str()))
        .fold(0, |acc, bit| acc | bit)
}

pub(crate) fn to_json<T: Serialize + ?Sized>(value: &T) -> String {
    // Serialising our own plain data types cannot fail.
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

/// Lenient: a malformed cell decodes to the default instead of failing the
/// whole query (the next sync rewrites it).
pub(crate) fn from_json<T: DeserializeOwned + Default>(text: &str) -> T {
    serde_json::from_str(text).unwrap_or_default()
}

/// How a label id appears inside a `label_ids` JSON array; used with
/// `instr()` to test membership without parsing JSON in SQL.
pub(crate) fn label_needle(id: &str) -> String {
    to_json(id)
}

/// Maps a `threads` row selected in the column order of [`SUMMARY_BY_KEY`].
pub(crate) fn row_to_summary(r: &Row<'_>) -> rusqlite::Result<ThreadSummary> {
    Ok(ThreadSummary {
        key: ThreadKey {
            account_id: AccountId(r.get(0)?),
            thread_id: ThreadId(r.get(1)?),
        },
        subject: r.get(2)?,
        snippet: r.get(3)?,
        participants: from_json(&r.get::<_, String>(4)?),
        last_date: Timestamp(r.get(5)?),
        message_count: r.get::<_, i64>(6)? as u32,
        unread: r.get(7)?,
        starred: r.get(8)?,
        important: r.get(9)?,
        has_attachments: r.get(10)?,
        has_draft: r.get(11)?,
        label_ids: from_json(&r.get::<_, String>(12)?),
        // Denormalised from `thread_local` and the reserved labels by the
        // write path (`write::recompute_thread`).
        local: ThreadLocal {
            snoozed_until: r.get::<_, Option<i64>>(13)?.map(Timestamp),
            resurfaced_at: r.get::<_, Option<i64>>(14)?.map(Timestamp),
            muted: r.get(15)?,
        },
    })
}

pub(crate) fn get_summary(
    conn: &Connection,
    account: AccountId,
    thread: &str,
) -> R<Option<ThreadSummary>> {
    let mut stmt = conn.prepare_cached(SUMMARY_BY_KEY)?;
    let mut rows = stmt.query((account.0, thread))?;
    Ok(match rows.next()? {
        Some(row) => Some(row_to_summary(row)?),
        None => None,
    })
}

/// The statement behind [`get_summary`] (one primary-key lookup).
pub(crate) const SUMMARY_BY_KEY: &str = "SELECT account_id, id, subject, snippet, participants, \
     last_date, message_count, unread, starred, important, has_attachments, has_draft, \
     label_ids, snoozed_until, resurfaced_at, muted FROM threads WHERE account_id = ?1 AND id = ?2";

/// Columns of `messages` (aliased `m`) that make up a [`Message`], in the
/// order [`row_to_message`] expects. Column 0 is the rowid.
pub(crate) const MESSAGE_COLS: &str = "m.rowid, m.account_id, m.id, m.thread_id, m.from_name, \
     m.from_email, m.to_json, m.cc_json, m.bcc_json, m.reply_to_json, m.subject, m.snippet, \
     m.date, m.label_ids, m.size_estimate, m.rfc822_message_id, m.in_reply_to, \
     m.references_json, m.history_id, m.unsubscribe, m.delivered_json";

/// Number of columns in [`MESSAGE_COLS`]; extra columns start at this index.
pub(crate) const MESSAGE_COL_COUNT: usize = 21;

/// Maps a [`MESSAGE_COLS`] row; attachments are loaded separately.
pub(crate) fn row_to_message(r: &Row<'_>) -> rusqlite::Result<(i64, Message)> {
    let rowid: i64 = r.get(0)?;
    let message = Message {
        account_id: AccountId(r.get(1)?),
        id: MessageId(r.get(2)?),
        thread_id: ThreadId(r.get(3)?),
        from: Address {
            name: r.get(4)?,
            email: r.get(5)?,
        },
        to: from_json(&r.get::<_, String>(6)?),
        cc: from_json(&r.get::<_, String>(7)?),
        bcc: from_json(&r.get::<_, String>(8)?),
        reply_to: from_json(&r.get::<_, String>(9)?),
        subject: r.get(10)?,
        snippet: r.get(11)?,
        date: Timestamp(r.get(12)?),
        label_ids: from_json(&r.get::<_, String>(13)?),
        size_estimate: r.get::<_, i64>(14)?.max(0) as u64,
        rfc822_message_id: r.get(15)?,
        in_reply_to: r.get(16)?,
        references: from_json(&r.get::<_, String>(17)?),
        attachments: Vec::new(),
        history_id: r.get::<_, Option<i64>>(18)?.map(|h| HistoryId(h as u64)),
        unsubscribe: r
            .get::<_, Option<String>>(19)?
            .and_then(|json| serde_json::from_str(&json).ok()),
        delivered_to: r
            .get::<_, Option<String>>(20)?
            .map(|json| from_json(&json))
            .unwrap_or_default(),
    };
    Ok((rowid, message))
}

pub(crate) fn load_attachments(conn: &Connection, message_rowid: i64) -> R<Vec<Attachment>> {
    let mut stmt = conn.prepare_cached(
        "SELECT attachment_id, part_id, filename, mime_type, size, content_id, inline
         FROM attachments WHERE message_rowid = ?1 ORDER BY position",
    )?;
    let rows = stmt.query_map([message_rowid], |r| {
        Ok(Attachment {
            id: rumomail_core::ids::AttachmentId(r.get(0)?),
            part_id: r.get(1)?,
            filename: r.get(2)?,
            mime_type: r.get(3)?,
            size: r.get::<_, i64>(4)?.max(0) as u64,
            content_id: r.get(5)?,
            inline: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}
