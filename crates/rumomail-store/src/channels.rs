//! Channels: the `channels` and `channel_threads` tables
//! (`rumomail_core::channels`).
//!
//! `channel_threads` says where a conversation is filed; what a channel
//! *lists* is the pseudo-label `write::channel_label`, maintained by
//! `write::recompute_thread`, so every change here recomputes its threads.

use rumomail_core::Error;
use rumomail_core::channels::{
    Channel, ChannelExample, ChannelSpec, DESCRIPTION_MAX_CHARS, FiledBy, Filing, GENERAL,
    STARTERS, normalize_name,
};
use rumomail_core::ids::{AccountId, ChannelId, ThreadId, ThreadKey};
use rumomail_core::model::system_labels;
use rumomail_core::query::AccountScope;
use rumomail_core::store::ChangeSet;
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;

use crate::db::R;
use crate::write::{Tracker, channel_label};

pub(crate) fn channel_of(
    conn: &Connection,
    account: AccountId,
    thread: &str,
) -> R<Option<ChannelId>> {
    Ok(conn
        .prepare_cached(
            "SELECT channel_id FROM channel_threads WHERE account_id = ?1 AND thread_id = ?2",
        )?
        .query_row(params![account.0, thread], |r| Ok(ChannelId(r.get(0)?)))
        .optional()?)
}

pub(crate) fn list_channels(conn: &Connection, scope: AccountScope) -> R<Vec<Channel>> {
    let mut channels: Vec<Channel> = {
        let mut stmt = conn.prepare_cached(
            "SELECT id, name, description, fallback, learned FROM channels ORDER BY position, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Channel {
                id: ChannelId(r.get(0)?),
                name: r.get(1)?,
                description: r.get(2)?,
                fallback: r.get(3)?,
                learned: r.get(4)?,
                threads_total: 0,
                threads_unread: 0,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let account = match scope {
        AccountScope::All => None,
        AccountScope::One(id) => Some(id.0),
    };
    let mut stmt = conn.prepare_cached(
        "SELECT COALESCE(SUM(total), 0), COALESCE(SUM(unread), 0) FROM label_counts
         WHERE label_id = ?1 AND (?2 IS NULL OR account_id = ?2)",
    )?;
    for channel in &mut channels {
        let (total, unread): (i64, i64) = stmt
            .query_row(params![channel_label(channel.id), account], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        channel.threads_total = total.max(0) as u32;
        channel.threads_unread = unread.max(0) as u32;
    }
    Ok(channels)
}

fn get(conn: &Connection, id: ChannelId) -> R<Channel> {
    list_channels(conn, AccountScope::All)?
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| Error::not_found(format!("channel {id}")).into())
}

/// The normalised name and trimmed description, or why they cannot be used.
fn checked(conn: &Connection, spec: &ChannelSpec, own: Option<ChannelId>) -> R<(String, String)> {
    let name = normalize_name(&spec.name)
        .ok_or_else(|| Error::Invalid("A channel needs a name.".into()))?;
    let taken: Option<i64> = conn
        .prepare_cached("SELECT id FROM channels WHERE name = ?1")?
        .query_row([&name], |r| r.get(0))
        .optional()?;
    if taken.is_some_and(|id| Some(ChannelId(id)) != own) {
        return Err(Error::Invalid(format!("#{name} already exists.")).into());
    }
    let description = spec.description.split_whitespace().collect::<Vec<_>>();
    let description = description
        .join(" ")
        .chars()
        .take(DESCRIPTION_MAX_CHARS)
        .collect();
    Ok((name, description))
}

fn insert(conn: &Connection, name: &str, description: &str, fallback: bool) -> R<ChannelId> {
    conn.prepare_cached(
        "INSERT INTO channels (name, description, fallback, position)
         VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(position) + 1, 0) FROM channels))",
    )?
    .execute(params![name, description, fallback])?;
    Ok(ChannelId(conn.last_insert_rowid()))
}

pub(crate) fn ensure_starter_channels(conn: &Connection) -> R<bool> {
    if conn.prepare_cached("SELECT 1 FROM channels")?.exists([])? {
        return Ok(false);
    }
    for (index, (name, description)) in STARTERS.iter().enumerate() {
        insert(conn, name, description, index == 0)?;
    }
    Ok(true)
}

pub(crate) fn create_channel(conn: &Connection, spec: &ChannelSpec) -> R<Channel> {
    // `#general` always exists beside a custom channel.
    ensure_starter_channels(conn)?;
    let (name, description) = checked(conn, spec, None)?;
    let id = insert(conn, &name, &description, false)?;
    get(conn, id)
}

pub(crate) fn update_channel(conn: &Connection, id: ChannelId, spec: &ChannelSpec) -> R<Channel> {
    let current = get(conn, id)?;
    let (name, description) = checked(conn, spec, Some(id))?;
    if current.fallback && name != current.name {
        return Err(Error::Invalid(format!("{} cannot be renamed.", current.title())).into());
    }
    conn.prepare_cached("UPDATE channels SET name = ?2, description = ?3 WHERE id = ?1")?
        .execute(params![id.0, name, description])?;
    get(conn, id)
}

fn recompute(conn: &Connection, threads: BTreeMap<AccountId, Vec<String>>) -> R<Vec<ChangeSet>> {
    let mut changes = Vec::new();
    for (account, threads) in threads {
        let mut tracker = Tracker::new(account);
        for thread in threads {
            tracker.touch(&thread);
        }
        changes.push(tracker.finish(conn)?);
    }
    Ok(changes)
}

pub(crate) fn delete_channel(conn: &Connection, id: ChannelId) -> R<Vec<ChangeSet>> {
    let channel = get(conn, id)?;
    if channel.fallback {
        return Err(Error::Invalid(format!("{} cannot be deleted.", channel.title())).into());
    }
    let held = unfile(conn, "channel_id = ?1", id.0)?;
    conn.execute("DELETE FROM channels WHERE id = ?1", [id.0])?;
    recompute(conn, held)
}

pub(crate) fn unfile_sorted(conn: &Connection) -> R<Vec<ChangeSet>> {
    let held = unfile(conn, "by_user = ?1", 0)?;
    recompute(conn, held)
}

/// Delete the filings `condition` (over `?1`) picks; the threads they held.
fn unfile(
    conn: &Connection,
    condition: &'static str,
    value: i64,
) -> R<BTreeMap<AccountId, Vec<String>>> {
    let mut held: BTreeMap<AccountId, Vec<String>> = BTreeMap::new();
    let mut stmt = conn.prepare_cached(&format!(
        "DELETE FROM channel_threads WHERE {condition} RETURNING account_id, thread_id"
    ))?;
    let mut rows = stmt.query([value])?;
    while let Some(row) = rows.next()? {
        held.entry(AccountId(row.get(0)?))
            .or_default()
            .push(row.get(1)?);
    }
    Ok(held)
}

pub(crate) fn file_threads(
    conn: &Connection,
    threads: &[(ThreadKey, ChannelId)],
    by: FiledBy,
) -> R<Vec<ChangeSet>> {
    let user = by == FiledBy::User;
    let known: Vec<ChannelId> = list_channels(conn, AccountScope::All)?
        .iter()
        .map(|c| c.id)
        .collect();
    let now = Timestamp::now().0;
    let mut touched: BTreeMap<AccountId, Vec<String>> = BTreeMap::new();
    for (key, channel) in threads {
        if !known.contains(channel) {
            if user {
                return Err(Error::not_found(format!("channel {channel}")).into());
            }
            continue;
        }
        let account = key.account_id;
        let thread = key.thread_id.as_str();
        // `WHERE EXISTS`: a thread that left the cache meanwhile is skipped.
        let written = conn
            .prepare_cached(if user {
                "INSERT INTO channel_threads (account_id, thread_id, channel_id, by_user, filed_at)
                 SELECT ?1, ?2, ?3, 1, ?4
                 WHERE EXISTS (SELECT 1 FROM threads WHERE account_id = ?1 AND id = ?2)
                 ON CONFLICT (account_id, thread_id) DO UPDATE SET
                     channel_id = excluded.channel_id, by_user = 1, filed_at = excluded.filed_at"
            } else {
                "INSERT INTO channel_threads (account_id, thread_id, channel_id, by_user, filed_at)
                 SELECT ?1, ?2, ?3, 0, ?4
                 WHERE EXISTS (SELECT 1 FROM threads WHERE account_id = ?1 AND id = ?2)
                 ON CONFLICT (account_id, thread_id) DO NOTHING"
            })?
            .execute(params![account.0, thread, channel.0, now])?;
        if written > 0 {
            touched.entry(account).or_default().push(thread.to_owned());
        }
    }
    recompute(conn, touched)
}

pub(crate) fn channel_filings(conn: &Connection, account: AccountId) -> R<Vec<Filing>> {
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, thread_id, channel_id, by_user, filed_at FROM channel_threads
         WHERE account_id = ?1",
    )?;
    let rows = stmt.query_map([account.0], |r| {
        Ok(Filing {
            thread: key_at(r)?,
            channel: Some(ChannelId(r.get(2)?)),
            by: if r.get(3)? {
                FiledBy::User
            } else {
                FiledBy::Sorter
            },
            at: Timestamp(r.get(4)?),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn put_channel_filings(conn: &Connection, filings: &[Filing]) -> R<Vec<ChangeSet>> {
    let mut touched: BTreeMap<AccountId, Vec<String>> = BTreeMap::new();
    for filing in filings {
        let account = filing.thread.account_id;
        let thread = filing.thread.thread_id.as_str();
        match filing.channel {
            Some(channel) => conn
                .prepare_cached(
                    "INSERT INTO channel_threads (account_id, thread_id, channel_id, by_user, filed_at)
                     SELECT ?1, ?2, ?3, ?4, ?5 WHERE EXISTS (SELECT 1 FROM channels WHERE id = ?3)
                     ON CONFLICT (account_id, thread_id) DO UPDATE SET
                         channel_id = excluded.channel_id, by_user = excluded.by_user,
                         filed_at = excluded.filed_at",
                )?
                .execute(params![
                    account.0,
                    thread,
                    channel.0,
                    filing.by == FiledBy::User,
                    filing.at.0
                ])?,
            None => conn
                .prepare_cached(
                    "DELETE FROM channel_threads WHERE account_id = ?1 AND thread_id = ?2",
                )?
                .execute(params![account.0, thread])?,
        };
        // Recomputing a thread that is not cached would forget its filing;
        // it is listed in the channel when its mail arrives.
        let cached = conn
            .prepare_cached("SELECT 1 FROM threads WHERE account_id = ?1 AND id = ?2")?
            .exists(params![account.0, thread])?;
        if cached {
            touched.entry(account).or_default().push(thread.to_owned());
        }
    }
    recompute(conn, touched)
}

pub(crate) fn channel_places(conn: &Connection) -> R<Vec<(ChannelSpec, u32)>> {
    let mut stmt = conn
        .prepare_cached("SELECT name, description, position FROM channels ORDER BY position, id")?;
    let rows = stmt.query_map([], |r| {
        let name = r.get(0)?;
        let description = r.get(1)?;
        Ok((ChannelSpec { name, description }, r.get(2)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn put_channel(conn: &Connection, spec: &ChannelSpec, position: u32) -> R<()> {
    let own: Option<i64> = conn
        .prepare_cached("SELECT id FROM channels WHERE name = ?1")?
        .query_row([&spec.name], |r| r.get(0))
        .optional()?;
    let (name, description) = checked(conn, spec, own.map(ChannelId))?;
    let id = match own {
        Some(id) => ChannelId(id),
        None => insert(conn, &name, &description, name == GENERAL)?,
    };
    conn.prepare_cached("UPDATE channels SET description = ?2, position = ?3 WHERE id = ?1")?
        .execute(params![id.0, description, position])?;
    if !conn
        .prepare_cached("SELECT 1 FROM channels WHERE fallback = 1")?
        .exists([])?
    {
        insert(conn, GENERAL, STARTERS[0].1, true)?;
    }
    Ok(())
}

pub(crate) fn channels_of(
    conn: &Connection,
    threads: &[ThreadKey],
) -> R<Vec<(ThreadKey, ChannelId)>> {
    let mut out = Vec::new();
    for key in threads {
        if let Some(channel) = channel_of(conn, key.account_id, key.thread_id.as_str())? {
            out.push((key.clone(), channel));
        }
    }
    Ok(out)
}

fn key_at(r: &rusqlite::Row<'_>) -> rusqlite::Result<ThreadKey> {
    Ok(ThreadKey::new(
        AccountId(r.get(0)?),
        ThreadId(r.get::<_, String>(1)?),
    ))
}

pub(crate) fn unfiled_threads(
    conn: &Connection,
    since: Option<Timestamp>,
    window: Option<usize>,
    limit: usize,
) -> R<Vec<ThreadKey>> {
    let mut stmt = conn.prepare_cached(
        "SELECT i.account_id, i.thread_id FROM (
             SELECT account_id, thread_id, last_date FROM thread_labels
             WHERE label_id = ?1 AND last_date >= ?4 ORDER BY last_date DESC LIMIT ?2
         ) i
         WHERE NOT EXISTS (SELECT 1 FROM channel_threads c
                           WHERE c.account_id = i.account_id AND c.thread_id = i.thread_id)
         ORDER BY i.last_date DESC LIMIT ?3",
    )?;
    let rows = stmt.query_map(
        params![
            system_labels::INBOX,
            // -1: no limit.
            window.map_or(-1, |n| n as i64),
            limit as i64,
            since.map_or(i64::MIN, |t| t.0)
        ],
        key_at,
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn channel_notes_due(conn: &Connection) -> R<Option<Timestamp>> {
    let newest: Option<i64> = conn
        .prepare_cached(
            "SELECT CASE WHEN MAX(new > 0 AND new * 10 >= total) THEN MAX(newest) END FROM (
                 SELECT MAX(filed_at) AS newest, COUNT(*) AS total,
                        SUM(filed_at > (SELECT COALESCE(MAX(learned_upto), 0) FROM channels))
                            AS new
                 FROM channel_threads WHERE by_user = 1 GROUP BY channel_id)",
        )?
        .query_row([], |r| r.get(0))?;
    Ok(newest.map(Timestamp))
}

pub(crate) fn save_channel_notes(
    conn: &Connection,
    notes: &[(ChannelId, String)],
    upto: Timestamp,
) -> R<()> {
    conn.prepare_cached("UPDATE channels SET learned = '', learned_upto = ?1")?
        .execute([upto.0])?;
    let mut stmt = conn.prepare_cached("UPDATE channels SET learned = ?2 WHERE id = ?1")?;
    for (id, note) in notes {
        stmt.execute(params![id.0, note])?;
    }
    Ok(())
}

pub(crate) fn channel_left_alone(conn: &Connection, limit: usize) -> R<Vec<ChannelExample>> {
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, thread_id, channel_id FROM channel_threads
         WHERE by_user = 0 ORDER BY filed_at DESC, thread_id LIMIT ?1",
    )?;
    let rows = stmt.query_map([limit as i64], |r| {
        Ok(ChannelExample {
            channel: ChannelId(r.get(2)?),
            thread: key_at(r)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn channel_examples(conn: &Connection, per_channel: usize) -> R<Vec<ChannelExample>> {
    let mut out = Vec::new();
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, thread_id FROM channel_threads
         WHERE channel_id = ?1 AND by_user = 1 ORDER BY filed_at DESC, thread_id LIMIT ?2",
    )?;
    for channel in list_channels(conn, AccountScope::All)? {
        let rows = stmt.query_map(params![channel.id.0, per_channel as i64], key_at)?;
        for thread in rows {
            out.push(ChannelExample {
                channel: channel.id,
                thread: thread?,
            });
        }
    }
    Ok(out)
}
