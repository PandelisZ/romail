//! Thread and message reads, plus whole-mailbox maintenance.

use romail_core::ids::{AccountId, MessageId, ThreadKey};
use romail_core::model::{Message, MessageBody, MessageWithBody, ThreadDetail};
use romail_core::store::StoreStats;
use rusqlite::{Connection, OptionalExtension, params};

use crate::codec::{
    MESSAGE_COL_COUNT, MESSAGE_COLS, get_summary, load_attachments, row_to_message,
};
use crate::db::R;

pub(crate) fn get_thread(conn: &Connection, key: &ThreadKey) -> R<Option<ThreadDetail>> {
    let Some(summary) = get_summary(conn, key.account_id, key.thread_id.as_str())? else {
        return Ok(None);
    };
    let mut rows: Vec<(i64, MessageWithBody)> = {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {MESSAGE_COLS}, m.has_body, b.plain, b.html
             FROM messages m LEFT JOIN bodies b ON b.message_rowid = m.rowid AND m.has_body = 1
             WHERE m.account_id = ?1 AND m.thread_id = ?2
             ORDER BY m.date, m.rowid"
        ))?;
        let rows = stmt.query_map(params![key.account_id.0, key.thread_id.as_str()], |r| {
            let (rowid, message) = row_to_message(r)?;
            let has_body: bool = r.get(MESSAGE_COL_COUNT)?;
            let body = has_body
                .then(|| -> rusqlite::Result<MessageBody> {
                    Ok(MessageBody {
                        plain: r.get(MESSAGE_COL_COUNT + 1)?,
                        html: r.get(MESSAGE_COL_COUNT + 2)?,
                    })
                })
                .transpose()?;
            Ok((rowid, MessageWithBody { message, body }))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (rowid, entry) in &mut rows {
        entry.message.attachments = load_attachments(conn, *rowid)?;
    }
    Ok(Some(ThreadDetail {
        summary,
        messages: rows.into_iter().map(|(_, m)| m).collect(),
    }))
}

pub(crate) fn get_message(
    conn: &Connection,
    account: AccountId,
    id: &MessageId,
) -> R<Option<Message>> {
    let found = conn
        .prepare_cached(&format!(
            "SELECT {MESSAGE_COLS} FROM messages m WHERE m.account_id = ?1 AND m.id = ?2"
        ))?
        .query_row(params![account.0, id.as_str()], row_to_message)
        .optional()?;
    let Some((rowid, mut message)) = found else {
        return Ok(None);
    };
    message.attachments = load_attachments(conn, rowid)?;
    Ok(Some(message))
}

pub(crate) fn get_body(
    conn: &Connection,
    account: AccountId,
    id: &MessageId,
) -> R<Option<MessageBody>> {
    Ok(conn
        .prepare_cached(
            "SELECT b.plain, b.html FROM messages m JOIN bodies b ON b.message_rowid = m.rowid
             WHERE m.account_id = ?1 AND m.id = ?2 AND m.has_body = 1",
        )?
        .query_row(params![account.0, id.as_str()], |r| {
            Ok(MessageBody {
                plain: r.get(0)?,
                html: r.get(1)?,
            })
        })
        .optional()?)
}

pub(crate) fn messages_missing_body(conn: &Connection, key: &ThreadKey) -> R<Vec<MessageId>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM messages
         WHERE account_id = ?1 AND thread_id = ?2 AND has_body = 0 ORDER BY date, rowid",
    )?;
    let rows = stmt.query_map(params![key.account_id.0, key.thread_id.as_str()], |r| {
        Ok(MessageId(r.get(0)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn clear_mailbox(conn: &Connection, account: AccountId) -> R<()> {
    conn.execute(
        "DELETE FROM messages_fts WHERE rowid IN (SELECT rowid FROM messages WHERE account_id = ?1)",
        [account.0],
    )?;
    for table in [
        "messages",
        "threads",
        "thread_labels",
        "label_counts",
        "sync_state",
    ] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE account_id = ?1"),
            [account.0],
        )?;
    }
    Ok(())
}

/// Drop cached bodies, oldest messages first, until at most `max_bytes` of
/// body text remain. Returns the number of bodies dropped. The affected
/// messages stay searchable through their snippet.
pub(crate) fn prune_bodies(conn: &Connection, max_bytes: u64) -> R<u64> {
    let total: i64 = conn.query_row(
        "SELECT COALESCE(SUM(body_size), 0) FROM messages WHERE has_body = 1",
        [],
        |r| r.get(0),
    )?;
    let mut excess = total - max_bytes.min(i64::MAX as u64) as i64;
    if excess <= 0 {
        return Ok(0);
    }
    let victims: Vec<i64> = {
        let mut stmt = conn.prepare(
            "SELECT rowid, body_size FROM messages WHERE has_body = 1 ORDER BY date, rowid",
        )?;
        let mut rows = stmt.query([])?;
        let mut victims = Vec::new();
        while excess > 0 {
            let Some(row) = rows.next()? else { break };
            victims.push(row.get(0)?);
            excess -= row.get::<_, i64>(1)?.max(1);
        }
        victims
    };
    for rowid in &victims {
        conn.prepare_cached("DELETE FROM bodies WHERE message_rowid = ?1")?
            .execute([rowid])?;
        conn.prepare_cached("UPDATE messages SET has_body = 0, body_size = 0 WHERE rowid = ?1")?
            .execute([rowid])?;
        crate::write::reindex_message(conn, *rowid)?;
    }
    Ok(victims.len() as u64)
}

pub(crate) fn stats(conn: &Connection) -> R<StoreStats> {
    let count = |sql: &str| -> R<u64> {
        let n: i64 = conn.query_row(sql, [], |r| r.get(0))?;
        Ok(n.max(0) as u64)
    };
    Ok(StoreStats {
        accounts: count("SELECT COUNT(*) FROM accounts")?,
        threads: count("SELECT COUNT(*) FROM threads")?,
        messages: count("SELECT COUNT(*) FROM messages")?,
        bodies: count("SELECT COUNT(*) FROM bodies")?,
        pending_mutations: count("SELECT COUNT(*) FROM outbox WHERE state = 0")?,
        db_bytes: 0,
        schema_version: count("PRAGMA user_version")? as u32,
    })
}
