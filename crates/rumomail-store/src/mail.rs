//! Thread and message reads, plus whole-mailbox maintenance.

use rumomail_core::ids::{AccountId, MessageId, ThreadKey};
use rumomail_core::model::{
    Address, Message, MessageBody, MessageWithBody, ThreadDetail, system_labels,
};
use rumomail_core::mutation::Mutation;
use rumomail_core::store::{ChangeSet, StoreStats};
use rumomail_core::syncpolicy::BackfillPolicy;
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};

use crate::codec::{
    MESSAGE_COL_COUNT, MESSAGE_COLS, from_json, get_summary, label_needle, load_attachments,
    row_to_message, to_json,
};
use crate::db::R;
use crate::write::Tracker;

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

/// The first `To` (else `Cc`) address of each thread's newest message that
/// is not its sender: one `messages_thread` index probe per thread.
pub(crate) fn thread_recipients(
    conn: &Connection,
    keys: &[ThreadKey],
) -> R<Vec<(ThreadKey, Address)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT from_email, to_json, cc_json FROM messages
         WHERE account_id = ?1 AND thread_id = ?2 ORDER BY date DESC, rowid DESC LIMIT 1",
    )?;
    let mut out = Vec::new();
    for key in keys {
        let newest = stmt
            .query_row(params![key.account_id.0, key.thread_id.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .optional()?;
        let Some((from, to, cc)) = newest else {
            continue;
        };
        let to: Vec<Address> = from_json(&to);
        let cc: Vec<Address> = from_json(&cc);
        if let Some(first) = to
            .into_iter()
            .chain(cc)
            .find(|a| !a.email.trim().is_empty() && !a.same_mailbox(&from))
        {
            out.push((key.clone(), first));
        }
    }
    Ok(out)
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
    // Contacts are derived from the cached messages and are rebuilt as the
    // resync brings them back. `thread_local` is deliberately not in this
    // list: snoozed threads must still wake on time after a full resync.
    for table in [
        "messages",
        "threads",
        "thread_labels",
        "label_counts",
        "contacts",
        "sync_state",
    ] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE account_id = ?1"),
            [account.0],
        )?;
    }
    Ok(())
}

/// Threads per `prune_mailbox` transaction: small enough that the writer is
/// released every few milliseconds for the sync worker and user actions.
pub(crate) const PRUNE_BATCH: usize = 200;

/// The date below which `policy` keeps nothing, if it has one for this
/// account right now: the policy's own cut-off, or (for a conversation cap)
/// the date of the last conversation inside the cap.
fn prune_cutoff(
    conn: &Connection,
    account: AccountId,
    policy: BackfillPolicy,
    now: Timestamp,
) -> R<Option<i64>> {
    if let Some(cutoff) = policy.cutoff(now) {
        return Ok(Some(cutoff.0));
    }
    let Some(cap) = policy.max_conversations() else {
        return Ok(None);
    };
    Ok(conn
        .prepare_cached(
            "SELECT last_date FROM thread_labels
             WHERE account_id = ?1 AND label_id = ?2
             ORDER BY last_date DESC, thread_id DESC LIMIT 1 OFFSET ?3",
        )?
        .query_row(
            params![
                account.0,
                system_labels::ALL_MAIL,
                cap.saturating_sub(1).min(i64::MAX as u64) as i64
            ],
            |r| r.get(0),
        )
        .optional()?)
}

/// One bounded step of `MailStore::prune_mailbox`: delete up to
/// [`PRUNE_BATCH`] cached threads that fall outside `policy`. Returns the
/// changes and whether more may be left.
///
/// Kept regardless of age: starred threads, threads with a draft, snoozed
/// threads (a wake time, or the `Romail/Snoozed` label), and threads an
/// outbox entry still refers to.
pub(crate) fn prune_step(
    conn: &Connection,
    account: AccountId,
    policy: BackfillPolicy,
    now: Timestamp,
) -> R<(ChangeSet, bool)> {
    let Some(cutoff) = prune_cutoff(conn, account, policy, now)? else {
        return Ok((ChangeSet::empty(account), false));
    };
    // Threads named by the outbox, directly or through one of their messages.
    let mut busy: Vec<String> = Vec::new();
    {
        let mut stmt =
            conn.prepare_cached("SELECT mutation FROM outbox WHERE account_id = ?1 ORDER BY id")?;
        let rows = stmt.query_map([account.0], |r| r.get::<_, String>(0))?;
        let mut thread_of = conn
            .prepare_cached("SELECT thread_id FROM messages WHERE account_id = ?1 AND id = ?2")?;
        for json in rows {
            let Ok(mutation) = serde_json::from_str::<Mutation>(&json?) else {
                continue;
            };
            busy.extend(mutation.thread_ids().iter().map(|t| t.0.clone()));
            for message in mutation.message_ids() {
                let thread: Option<String> = thread_of
                    .query_row(params![account.0, message.as_str()], |r| r.get(0))
                    .optional()?;
                busy.extend(thread);
            }
        }
    }
    let [snoozed_label, _] = crate::accounts::reserved_label_ids(conn, account)?;
    // An empty needle never matches (`instr(x, '')` is 1, hence the guard).
    let snoozed_needle = snoozed_label
        .map(|id| label_needle(id.as_str()))
        .unwrap_or_default();
    let victims: Vec<String> = {
        let mut stmt = conn.prepare_cached(
            "SELECT t.id FROM thread_labels tl
             JOIN threads t ON t.account_id = tl.account_id AND t.id = tl.thread_id
             WHERE tl.account_id = ?1 AND tl.label_id = ?2 AND tl.last_date < ?3
               AND t.starred = 0 AND t.has_draft = 0 AND t.snoozed_until IS NULL
               AND (?4 = '' OR instr(t.label_ids, ?4) = 0)
               AND NOT EXISTS (SELECT 1 FROM thread_local l
                                WHERE l.account_id = t.account_id AND l.thread_id = t.id
                                  AND l.snoozed_until IS NOT NULL)
               AND t.id NOT IN (SELECT value FROM json_each(?5))
             ORDER BY tl.last_date DESC, tl.thread_id DESC LIMIT ?6",
        )?;
        let busy_json = to_json(&busy);
        let mut victims: Vec<String> = Vec::new();
        // Every thread is listed under exactly one of All Mail, Trash and
        // Spam, or under several when its messages are split between them.
        for label in [
            system_labels::ALL_MAIL,
            system_labels::TRASH,
            system_labels::SPAM,
        ] {
            let room = PRUNE_BATCH - victims.len();
            if room == 0 {
                break;
            }
            let rows = stmt.query_map(
                params![
                    account.0,
                    label,
                    cutoff,
                    snoozed_needle,
                    busy_json,
                    room as i64
                ],
                |r| r.get::<_, String>(0),
            )?;
            for id in rows {
                let id = id?;
                if !victims.contains(&id) {
                    victims.push(id);
                }
            }
        }
        victims
    };
    let more = victims.len() >= PRUNE_BATCH;
    // Mail that is only dropped from this computer stays in its channel: the
    // user's other computers may keep it.
    let gone: std::collections::HashSet<&str> = victims.iter().map(String::as_str).collect();
    let mut filings = Vec::new();
    if !gone.is_empty() {
        filings = crate::channels::channel_filings(conn, account)?;
        filings.retain(|f| gone.contains(f.thread.thread_id.as_str()));
    }
    let mut tracker = Tracker::new(account);
    for thread in &victims {
        for (rowid, _) in crate::write::thread_message_ids(conn, account, thread)? {
            crate::write::delete_message_row(conn, &mut tracker, rowid)?;
        }
        tracker.touch(thread);
    }
    let changes = tracker.finish(conn)?;
    crate::channels::put_channel_filings(conn, &filings)?;
    Ok((changes, more))
}

/// After a prune removed threads: make the backfill bookkeeping describe
/// what is left. The resume token pointed into mail that is gone, so the
/// walk starts over from the top (pages already cached cost a listing, not
/// a download); how far back the walk once reached stays recorded, so a
/// narrowed date policy counts as satisfied straight away.
pub(crate) fn reset_backfill_after_prune(conn: &Connection, account: AccountId) -> R<()> {
    let mut state = crate::accounts::sync_state(conn, account)?.backfill;
    let left: i64 = conn
        .prepare_cached("SELECT COUNT(*) FROM threads WHERE account_id = ?1")?
        .query_row([account.0], |r| r.get(0))?;
    state.page_token = None;
    state.complete = false;
    state.threads_synced = left.max(0) as u64;
    crate::accounts::set_backfill_state(conn, account, &state)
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
