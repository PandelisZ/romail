//! Caches of Gmail's server-side settings (filters, vacation responder) and
//! the local block rules. The server is the source of truth for the first
//! two; edits are optimistic (`apply_rule_edit`, the local effect of the
//! queued mutation) and survive a refresh that arrives before they reached
//! the server (`replace_filters` / `put_vacation` re-apply pending entries).

use std::collections::BTreeMap;

use rumomail_core::Error;
use rumomail_core::filters::{BlockedSender, Filter, FilterSpec, RemoteFilter, VacationSettings};
use rumomail_core::ids::{AccountId, FilterId};
use rumomail_core::mutation::Mutation;
use rumomail_core::query::AccountScope;
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};

use crate::codec::to_json;
use crate::db::R;

// ---------------------------------------------------------------------------
// Filters
// ---------------------------------------------------------------------------

fn parse_spec(json: &str) -> Option<FilterSpec> {
    serde_json::from_str(json).ok()
}

fn stored_filters(conn: &Connection, account: AccountId) -> R<BTreeMap<FilterId, FilterSpec>> {
    let mut stmt =
        conn.prepare_cached("SELECT id, spec FROM filters WHERE account_id = ?1 ORDER BY id")?;
    let mut rows = stmt.query([account.0])?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next()? {
        // A row this build cannot read is skipped; the next refresh
        // rewrites it.
        if let Some(spec) = parse_spec(&row.get::<_, String>(1)?) {
            out.insert(FilterId(row.get(0)?), spec);
        }
    }
    Ok(out)
}

pub(crate) fn list_filters(conn: &Connection, account: AccountId) -> R<Vec<Filter>> {
    Ok(stored_filters(conn, account)?
        .into_iter()
        .map(|(id, spec)| Filter {
            account_id: account,
            id,
            spec,
        })
        .collect())
}

fn write_filter(conn: &Connection, account: AccountId, id: &FilterId, spec: &FilterSpec) -> R<()> {
    conn.prepare_cached(
        "INSERT INTO filters (account_id, id, spec) VALUES (?1, ?2, ?3)
         ON CONFLICT (account_id, id) DO UPDATE SET spec = excluded.spec",
    )?
    .execute(params![account.0, id.as_str(), to_json(spec)])?;
    Ok(())
}

/// Delete a filter row and detach block rules from it (the rule itself is
/// the user's intent and stays). Returns whether the row existed.
fn drop_filter(conn: &Connection, account: AccountId, id: &FilterId) -> R<bool> {
    conn.prepare_cached(
        "UPDATE blocked_senders SET filter_id = NULL WHERE account_id = ?1 AND filter_id = ?2",
    )?
    .execute(params![account.0, id.as_str()])?;
    Ok(conn
        .prepare_cached("DELETE FROM filters WHERE account_id = ?1 AND id = ?2")?
        .execute(params![account.0, id.as_str()])?
        > 0)
}

/// Pending (not failed) mutations of the account, oldest first.
fn pending_mutations(conn: &Connection, account: AccountId) -> R<Vec<Mutation>> {
    let mut stmt = conn.prepare_cached(
        "SELECT mutation FROM outbox WHERE account_id = ?1 AND state = 0 ORDER BY id",
    )?;
    let rows = stmt.query_map([account.0], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for json in rows {
        if let Ok(mutation) = serde_json::from_str::<Mutation>(&json?) {
            out.push(mutation);
        }
    }
    Ok(out)
}

pub(crate) fn replace_filters(
    conn: &Connection,
    account: AccountId,
    filters: &[RemoteFilter],
) -> R<bool> {
    // What the cache should hold: the server's list, minus filters whose
    // deletion is still queued. Queued creations live under their `local:`
    // id and are kept below.
    let mut wanted: BTreeMap<FilterId, FilterSpec> = filters
        .iter()
        .map(|f| (f.id.clone(), f.spec.clone()))
        .collect();
    for mutation in pending_mutations(conn, account)? {
        if let Mutation::DeleteFilter { filter_id } = mutation {
            wanted.remove(&filter_id);
        }
    }
    let existing = stored_filters(conn, account)?;
    let mut changed = false;
    for (id, spec) in &wanted {
        if existing.get(id) != Some(spec) {
            write_filter(conn, account, id, spec)?;
            changed = true;
        }
    }
    for id in existing.keys() {
        if !wanted.contains_key(id) && !id.is_local() {
            drop_filter(conn, account, id)?;
            changed = true;
        }
    }
    // Block rules pointing at a filter that is gone (deleted in Gmail's own
    // settings, or a row this build could not read) lose the link.
    changed |= conn
        .prepare_cached(
            "UPDATE blocked_senders SET filter_id = NULL
             WHERE account_id = ?1 AND filter_id IS NOT NULL
               AND filter_id NOT IN (SELECT id FROM filters WHERE account_id = ?1)",
        )?
        .execute([account.0])?
        > 0;
    Ok(changed)
}

pub(crate) fn rebind_filter(
    conn: &Connection,
    account: AccountId,
    local_id: &FilterId,
    remote_id: &FilterId,
) -> R<()> {
    if local_id == remote_id {
        return Ok(());
    }
    let local_spec: Option<String> = conn
        .prepare_cached("SELECT spec FROM filters WHERE account_id = ?1 AND id = ?2")?
        .query_row(params![account.0, local_id.as_str()], |r| r.get(0))
        .optional()?;
    if let Some(spec) = local_spec {
        // If a refresh already stored the server's row, that one stands.
        conn.prepare_cached(
            "INSERT OR IGNORE INTO filters (account_id, id, spec) VALUES (?1, ?2, ?3)",
        )?
        .execute(params![account.0, remote_id.as_str(), spec])?;
        conn.prepare_cached("DELETE FROM filters WHERE account_id = ?1 AND id = ?2")?
            .execute(params![account.0, local_id.as_str()])?;
    }
    conn.prepare_cached(
        "UPDATE blocked_senders SET filter_id = ?3 WHERE account_id = ?1 AND filter_id = ?2",
    )?
    .execute(params![account.0, local_id.as_str(), remote_id.as_str()])?;
    // Outbox entries (pending and failed) that still name the local id.
    let entries: Vec<(i64, String)> = {
        let mut stmt = conn
            .prepare_cached("SELECT id, mutation FROM outbox WHERE account_id = ?1 ORDER BY id")?;
        let rows = stmt.query_map([account.0], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, json) in entries {
        let Ok(mut mutation) = serde_json::from_str::<Mutation>(&json) else {
            continue;
        };
        if mutation.rebind_filter(local_id, remote_id) {
            conn.prepare_cached("UPDATE outbox SET mutation = ?2 WHERE id = ?1")?
                .execute(params![id, to_json(&mutation)])?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Vacation responder
// ---------------------------------------------------------------------------

pub(crate) fn vacation(conn: &Connection, account: AccountId) -> R<Option<VacationSettings>> {
    let json: Option<String> = conn
        .prepare_cached("SELECT settings FROM vacation WHERE account_id = ?1")?
        .query_row([account.0], |r| r.get(0))
        .optional()?;
    Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
}

fn write_vacation(conn: &Connection, account: AccountId, settings: &VacationSettings) -> R<()> {
    conn.prepare_cached(
        "INSERT INTO vacation (account_id, settings) VALUES (?1, ?2)
         ON CONFLICT (account_id) DO UPDATE SET settings = excluded.settings",
    )?
    .execute(params![account.0, to_json(settings)])
    .map_err(|e| account_missing(e, account))?;
    Ok(())
}

pub(crate) fn put_vacation(
    conn: &Connection,
    account: AccountId,
    settings: &VacationSettings,
) -> R<()> {
    // An edit that has not reached the server yet wins over what the server
    // still says; the newest queued one is the user's current intent.
    let pending = pending_mutations(conn, account)?
        .into_iter()
        .rev()
        .find_map(|m| match m {
            Mutation::UpdateVacation { settings } => Some(settings),
            _ => None,
        });
    write_vacation(conn, account, pending.as_ref().unwrap_or(settings))
}

/// The local effect of `CreateFilter` / `DeleteFilter` / `UpdateVacation`;
/// `false` for every other mutation.
pub(crate) fn apply_rule_edit(
    conn: &Connection,
    account: AccountId,
    mutation: &Mutation,
) -> R<bool> {
    match mutation {
        Mutation::CreateFilter { filter_id, spec } => {
            let exists: bool = conn
                .prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM filters WHERE account_id = ?1 AND id = ?2)",
                )?
                .query_row(params![account.0, filter_id.as_str()], |r| r.get(0))?;
            if exists {
                return Err(Error::Invalid(format!("filter {filter_id} already exists")).into());
            }
            write_filter(conn, account, filter_id, spec)?;
        }
        Mutation::DeleteFilter { filter_id } => {
            drop_filter(conn, account, filter_id)?;
        }
        Mutation::UpdateVacation { settings } => write_vacation(conn, account, settings)?,
        _ => return Ok(false),
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Blocked senders
// ---------------------------------------------------------------------------

/// The one normal form of a blocked address (what `BlockedSender::new`
/// produces).
fn normalize_email(email: &str) -> String {
    email.trim().to_ascii_lowercase()
}

fn account_missing(e: rusqlite::Error, account: AccountId) -> crate::db::StoreError {
    match e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            crate::db::StoreError::Core(Error::not_found(format!("account {account}")))
        }
        other => other.into(),
    }
}

fn row_to_blocked(r: &rusqlite::Row<'_>) -> rusqlite::Result<BlockedSender> {
    Ok(BlockedSender {
        account_id: AccountId(r.get(0)?),
        email: r.get(1)?,
        created_at: Timestamp(r.get(2)?),
        filter_id: r.get::<_, Option<String>>(3)?.map(FilterId),
    })
}

pub(crate) fn list_blocked_senders(
    conn: &Connection,
    scope: AccountScope,
) -> R<Vec<BlockedSender>> {
    let account = match scope {
        AccountScope::All => None,
        AccountScope::One(id) => Some(id.0),
    };
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, email, created_at, filter_id FROM blocked_senders
         WHERE ?1 IS NULL OR account_id = ?1 ORDER BY email, account_id",
    )?;
    let rows = stmt.query_map([account], row_to_blocked)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn block_sender(conn: &Connection, sender: &BlockedSender) -> R<bool> {
    let email = normalize_email(&sender.email);
    if email.is_empty() {
        return Err(Error::Invalid("a blocked sender needs an address".into()).into());
    }
    let existed: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM blocked_senders WHERE account_id = ?1 AND email = ?2)",
        )?
        .query_row(params![sender.account_id.0, email], |r| r.get(0))?;
    // Blocking again keeps the original date and only moves the filter link.
    conn.prepare_cached(
        "INSERT INTO blocked_senders (account_id, email, created_at, filter_id)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (account_id, email) DO UPDATE SET filter_id = excluded.filter_id",
    )?
    .execute(params![
        sender.account_id.0,
        email,
        sender.created_at.0,
        sender.filter_id.as_ref().map(|id| id.as_str())
    ])
    .map_err(|e| account_missing(e, sender.account_id))?;
    Ok(!existed)
}

pub(crate) fn unblock_sender(
    conn: &Connection,
    account: AccountId,
    email: &str,
) -> R<Option<BlockedSender>> {
    let email = normalize_email(email);
    let row = conn
        .prepare_cached(
            "SELECT account_id, email, created_at, filter_id FROM blocked_senders
             WHERE account_id = ?1 AND email = ?2",
        )?
        .query_row(params![account.0, email], row_to_blocked)
        .optional()?;
    if row.is_some() {
        conn.prepare_cached("DELETE FROM blocked_senders WHERE account_id = ?1 AND email = ?2")?
            .execute(params![account.0, email])?;
    }
    Ok(row)
}

pub(crate) fn is_sender_blocked(conn: &Connection, account: AccountId, email: &str) -> R<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM blocked_senders WHERE account_id = ?1 AND email = ?2)",
        )?
        .query_row(params![account.0, normalize_email(email)], |r| r.get(0))?)
}
