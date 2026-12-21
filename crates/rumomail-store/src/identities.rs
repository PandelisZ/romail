//! Sender identities (`rumomail_core::identity`): the `identities` table.
//!
//! Rows are imported Gmail send-as addresses (`source` 1, replaced on every
//! refresh) and identities the user added (`source` 2). The primary address
//! of an account needs no row; `resolve_identities` synthesises it.
//!
//! An address that becomes one of the user's stops being a contact and
//! moves the conversations it wrote last into Waiting (and back out when it
//! is removed): [`after_change`].

use rumomail_core::Error;
use rumomail_core::contacts::normalize_email;
use rumomail_core::identity::{
    Identity, IdentitySource, Me, RemoteIdentity, default_identity_key, resolve_identities,
};
use rumomail_core::ids::{AccountId, ThreadId};
use rumomail_core::query::AccountScope;
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::codec::flags;
use crate::db::R;

const COLS: &str =
    "account_id, email, name, reply_to, signature, source, is_default, verified, position";

fn row_to_identity(r: &Row<'_>) -> rusqlite::Result<Identity> {
    Ok(Identity {
        account_id: AccountId(r.get(0)?),
        email: r.get(1)?,
        name: r.get(2)?,
        reply_to: r.get(3)?,
        signature: r.get(4)?,
        source: IdentitySource::from_code(r.get(5)?),
        is_default: r.get(6)?,
        verified: r.get(7)?,
        position: r.get::<_, i64>(8)?.max(0) as u32,
    })
}

/// The stored rows (unresolved), every account.
fn stored(conn: &Connection) -> R<Vec<Identity>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {COLS} FROM identities ORDER BY account_id, position, email"
    ))?;
    let rows = stmt.query_map([], row_to_identity)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn setting(conn: &Connection, key: &str) -> R<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT value FROM settings WHERE key = ?1")?
        .query_row([key], |r| r.get(0))
        .optional()?)
}

pub(crate) fn list_identities(conn: &Connection, scope: AccountScope) -> R<Vec<Identity>> {
    let accounts = crate::accounts::list_accounts(conn)?;
    let rows = stored(conn)?;
    let mut out = Vec::new();
    for account in accounts.iter().filter(|a| scope.includes(a.id)) {
        let local = setting(conn, &default_identity_key(account.id))?;
        out.extend(resolve_identities(account, &rows, local.as_deref()));
    }
    Ok(out)
}

/// Every address of the user (accounts and identity rows).
pub(crate) fn me(conn: &Connection) -> R<Me> {
    let mut stmt = conn.prepare_cached(
        "SELECT email, id FROM accounts
         UNION ALL SELECT email, account_id FROM identities",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    let pairs = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Me::from_emails(
        pairs
            .iter()
            .map(|(email, id)| (email.as_str(), AccountId(*id))),
    ))
}

fn existing(conn: &Connection, account: AccountId, email: &str) -> R<Option<Identity>> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {COLS} FROM identities WHERE account_id = ?1 AND email = ?2"
        ))?
        .query_row(params![account.0, email], row_to_identity)
        .optional()?)
}

pub(crate) fn save_identity(conn: &Connection, identity: &Identity) -> R<()> {
    let email = normalize_email(&identity.email);
    let exists: bool = conn
        .prepare_cached("SELECT 1 FROM accounts WHERE id = ?1")?
        .exists([identity.account_id.0])?;
    if !exists {
        return Err(Error::not_found(format!("account {}", identity.account_id)).into());
    }
    let mut identity = identity.clone();
    identity.email = email.clone();
    identity.validate()?;
    let before = me(conn)?;
    let position = match existing(conn, identity.account_id, &email)? {
        Some(old) if old.source == IdentitySource::Gmail => {
            return Err(Error::Invalid(
                "this address comes from Gmail's \"Send mail as\" settings; change it there".into(),
            )
            .into());
        }
        Some(old) => old.position,
        None => {
            let max: Option<i64> = conn
                .prepare_cached("SELECT MAX(position) FROM identities WHERE account_id = ?1")?
                .query_row([identity.account_id.0], |r| r.get(0))?;
            max.map_or(1, |m| m + 1).max(1) as u32
        }
    };
    let clean = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    conn.prepare_cached(
        "INSERT INTO identities (account_id, email, name, reply_to, signature, source,
             is_default, verified, position, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 1, ?7, ?8)
         ON CONFLICT (account_id, email) DO UPDATE SET
             name = excluded.name, reply_to = excluded.reply_to,
             signature = excluded.signature, updated_at = excluded.updated_at",
    )?
    .execute(params![
        identity.account_id.0,
        email,
        identity.name.trim(),
        clean(&identity.reply_to),
        // A signature is kept as typed (an empty one means "none").
        identity.signature,
        IdentitySource::Manual.code(),
        position,
        Timestamp::now().0,
    ])?;
    after_change(conn, &before, &[email])
}

pub(crate) fn delete_identity(conn: &Connection, account: AccountId, email: &str) -> R<bool> {
    let email = normalize_email(email);
    let before = me(conn)?;
    let removed = conn
        .prepare_cached(
            "DELETE FROM identities WHERE account_id = ?1 AND email = ?2 AND source = ?3",
        )?
        .execute(params![account.0, email, IdentitySource::Manual.code()])?
        > 0;
    if removed {
        let key = default_identity_key(account);
        if setting(conn, &key)?.as_deref() == Some(email.as_str()) {
            conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
        }
        after_change(conn, &before, &[email])?;
    }
    Ok(removed)
}

pub(crate) fn replace_remote_identities(
    conn: &Connection,
    account: AccountId,
    remote: &[RemoteIdentity],
) -> R<bool> {
    let gmail = IdentitySource::Gmail.code();
    let before: Vec<Identity> = stored(conn)?
        .into_iter()
        .filter(|i| i.account_id == account && i.source == IdentitySource::Gmail)
        .collect();
    let mut wanted: Vec<Identity> = Vec::new();
    for (index, r) in remote.iter().enumerate() {
        let email = normalize_email(&r.email);
        if email.is_empty() || wanted.iter().any(|w| w.email == email) {
            continue;
        }
        // A manual identity for the same address stays the user's.
        if existing(conn, account, &email)?.is_some_and(|i| i.source == IdentitySource::Manual) {
            continue;
        }
        wanted.push(Identity {
            account_id: account,
            email,
            name: r.name.trim().to_owned(),
            reply_to: r
                .reply_to
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
            signature: None,
            source: IdentitySource::Gmail,
            is_default: r.is_default,
            verified: r.verified || r.is_primary,
            // The primary address first, then Gmail's order.
            position: if r.is_primary { 0 } else { index as u32 + 1 },
        });
    }
    let same = before.len() == wanted.len() && wanted.iter().all(|w| before.iter().any(|b| b == w));
    if same {
        return Ok(false);
    }
    let me_before = me(conn)?;
    let mut touched: Vec<String> = before.iter().map(|b| b.email.clone()).collect();
    conn.prepare_cached("DELETE FROM identities WHERE account_id = ?1 AND source = ?2")?
        .execute(params![account.0, gmail])?;
    let mut insert = conn.prepare_cached(
        "INSERT OR IGNORE INTO identities (account_id, email, name, reply_to, signature, source,
             is_default, verified, position, updated_at)
         VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9)",
    )?;
    let now = Timestamp::now().0;
    for w in &wanted {
        insert.execute(params![
            account.0,
            w.email,
            w.name,
            w.reply_to,
            gmail,
            w.is_default,
            w.verified,
            w.position,
            now
        ])?;
        if !touched.contains(&w.email) {
            touched.push(w.email.clone());
        }
    }
    after_change(conn, &me_before, &touched)?;
    Ok(true)
}

/// Count an address that stopped being the user's towards contacts again,
/// from the cached mail (the rule of `write::record_contacts`: sent mail
/// counts for its recipients, anything else for its sender; drafts, Spam
/// and Trash for nobody).
fn recount_contact(conn: &Connection, email: &str) -> R<()> {
    let hidden = flags::TRASH | flags::SPAM | flags::DRAFT;
    conn.prepare_cached(
        "INSERT INTO contacts (account_id, email, name, sent_count, received_count, last_seen)
         SELECT account_id, ?1,
                (SELECT from_name FROM messages n
                 WHERE n.account_id = x.account_id AND lower(trim(n.from_email)) = ?1
                   AND n.from_name IS NOT NULL AND trim(n.from_name) <> ''
                 ORDER BY n.date DESC LIMIT 1),
                SUM(sent), SUM(received), MAX(date)
         FROM (
             SELECT account_id, 0 AS sent, 1 AS received, date FROM messages
             WHERE lower(trim(from_email)) = ?1 AND (flags & ?2) = 0 AND (flags & ?3) = 0
             UNION ALL
             SELECT m.account_id, 1, 0, m.date FROM messages m
             WHERE (m.flags & ?2) = 0 AND (m.flags & ?3) <> 0
               AND EXISTS (
                   SELECT 1 FROM json_each(m.to_json) j
                   WHERE lower(trim(json_extract(j.value, '$.email'))) = ?1
                   UNION ALL
                   SELECT 1 FROM json_each(m.cc_json) j
                   WHERE lower(trim(json_extract(j.value, '$.email'))) = ?1
                   UNION ALL
                   SELECT 1 FROM json_each(m.bcc_json) j
                   WHERE lower(trim(json_extract(j.value, '$.email'))) = ?1)
         ) x
         GROUP BY account_id",
    )?
    .execute(params![email, hidden, flags::SENT])?;
    Ok(())
}

/// The user's addresses changed (`emails` may have been added or
/// removed; `before` is who the user was): an address that became theirs
/// stops counting as a contact, and conversations written last by an
/// address whose status changed are re-evaluated for Waiting.
fn after_change(conn: &Connection, before: &Me, emails: &[String]) -> R<()> {
    let me = me(conn)?;
    let emails: Vec<&String> = emails
        .iter()
        .filter(|e| me.is_me(e) != before.is_me(e))
        .collect();
    if emails.is_empty() {
        return Ok(());
    }
    let mut forget = conn.prepare_cached("DELETE FROM contacts WHERE email = ?1")?;
    for email in &emails {
        forget.execute([email])?;
        if !me.is_me(email) {
            recount_contact(conn, email)?;
        }
    }
    let hidden = flags::TRASH | flags::SPAM | flags::DRAFT;
    let mut by_account: std::collections::BTreeMap<i64, Vec<String>> = Default::default();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT account_id, thread_id FROM messages
             WHERE lower(trim(from_email)) = ?1 AND (flags & ?2) = 0",
        )?;
        for email in &emails {
            let rows = stmt.query_map(params![email, hidden], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (account, thread) = row?;
                by_account.entry(account).or_default().push(thread);
            }
        }
    }
    for (account, threads) in by_account {
        let mut tracker = crate::write::Tracker::new(AccountId(account));
        for thread in threads {
            crate::write::recompute_thread(conn, &mut tracker, &ThreadId(thread))?;
        }
        tracker.finish(conn)?;
    }
    Ok(())
}
