//! What only this Mac knows about a thread: snooze wake times and the
//! "resurfaced" sort boost (`thread_local`), and the views built on them.
//!
//! The table is written here (the local effect of `SnoozeThreads` /
//! `UnsnoozeThreads`) and reconciled in `write::recompute_thread`, which
//! forgets a wake time once the labels say the thread is no longer snoozed
//! and copies the state into the `threads` row the list reads.

use rumomail_core::ids::{AccountId, ThreadId, ThreadKey};
use rumomail_core::mutation::Mutation;
use rumomail_core::query::AccountScope;
use rumomail_core::snooze::SnoozedThread;
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, params};

use crate::db::R;
use crate::write::{Tracker, store_thread_local};

/// The wake-time half of `SnoozeThreads` / `UnsnoozeThreads` (the label
/// delta is applied by the caller afterwards, like for any mutation).
/// Every named thread is touched, so its summary is rewritten even when
/// only the wake time changed (re-snoozing a snoozed thread).
pub(crate) fn apply_snooze_effect(
    conn: &Connection,
    t: &mut Tracker,
    account: AccountId,
    mutation: &Mutation,
    now: Timestamp,
) -> R<()> {
    match mutation {
        Mutation::SnoozeThreads {
            thread_ids,
            label_id,
            wake_at,
        } => {
            t.hint_snooze_label(label_id);
            for thread in thread_ids {
                store_thread_local(
                    conn,
                    account,
                    thread.as_str(),
                    (Some(wake_at.0), Some(now.0), None),
                )?;
                t.touch(thread.as_str());
            }
        }
        Mutation::UnsnoozeThreads {
            thread_ids,
            resurfaced_at,
            ..
        } => {
            for thread in thread_ids {
                store_thread_local(
                    conn,
                    account,
                    thread.as_str(),
                    (None, None, resurfaced_at.map(|at| at.0)),
                )?;
                t.touch(thread.as_str());
            }
        }
        _ => {}
    }
    Ok(())
}

fn row_to_snoozed(r: &rusqlite::Row<'_>) -> rusqlite::Result<SnoozedThread> {
    Ok(SnoozedThread {
        key: ThreadKey {
            account_id: AccountId(r.get(0)?),
            thread_id: ThreadId(r.get(1)?),
        },
        wake_at: Timestamp(r.get(2)?),
        snoozed_at: Timestamp(r.get::<_, Option<i64>>(3)?.unwrap_or(0)),
    })
}

pub(crate) fn due_snoozes(
    conn: &Connection,
    account: AccountId,
    now: Timestamp,
    limit: u32,
) -> R<Vec<SnoozedThread>> {
    // Threads already on their way back (a queued un-snooze that has not
    // reached the server yet). Normally none: applying the un-snooze clears
    // the wake time; this covers a thread re-snoozed behind a queued one.
    let returning: Vec<ThreadId> = {
        let mut stmt = conn.prepare_cached(
            "SELECT mutation FROM outbox WHERE account_id = ?1 AND state = 0 ORDER BY id",
        )?;
        let rows = stmt.query_map([account.0], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for json in rows {
            if let Ok(Mutation::UnsnoozeThreads { thread_ids, .. }) =
                serde_json::from_str::<Mutation>(&json?)
            {
                out.extend(thread_ids);
            }
        }
        out
    };
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, thread_id, snoozed_until, snoozed_at FROM thread_local
         WHERE account_id = ?1 AND snoozed_until IS NOT NULL AND snoozed_until <= ?2
         ORDER BY snoozed_until, thread_id",
    )?;
    let mut rows = stmt.query(params![account.0, now.0])?;
    let mut out = Vec::new();
    while out.len() < limit as usize {
        let Some(row) = rows.next()? else { break };
        let snoozed = row_to_snoozed(row)?;
        if !returning.contains(&snoozed.key.thread_id) {
            out.push(snoozed);
        }
    }
    Ok(out)
}

pub(crate) fn list_snoozes(conn: &Connection, scope: AccountScope) -> R<Vec<SnoozedThread>> {
    let account = match scope {
        AccountScope::All => None,
        AccountScope::One(id) => Some(id.0),
    };
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, thread_id, snoozed_until, snoozed_at FROM thread_local
         WHERE (?1 IS NULL OR account_id = ?1) AND snoozed_until IS NOT NULL
         ORDER BY snoozed_until, account_id, thread_id",
    )?;
    let rows = stmt.query_map([account], row_to_snoozed)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}
