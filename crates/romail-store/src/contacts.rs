//! The contacts view: correspondents aggregated by address across accounts.
//!
//! The per-account rows (`contacts` table) are maintained incrementally by
//! the write path: a message counts when it enters the cache and is taken
//! out again when it leaves (`write::record_contacts`), so the numbers
//! always describe the cached mail. Ranking depends on the current time
//! (`Contact::score` has a recency boost), so it is applied when reading,
//! with `contacts::sort_contacts`, the rule every store must reproduce.

use romail_core::contacts::{Contact, ContactQuery, normalize_email, sort_contacts};
use romail_core::ids::AccountId;
use romail_core::query::AccountScope;
use romail_core::time::Timestamp;
use rusqlite::{Connection, params};

use crate::db::R;
use crate::outbox::{escape_like, has_word_with_prefix};

/// One row per address within the scope. `?1` = account or NULL, `?2` =
/// exact address or NULL, `?3` = ASCII pre-filter or `''`, `?4` = its LIKE
/// pattern.
const AGGREGATE: &str = "SELECT email,
        (SELECT c2.name FROM contacts c2
          WHERE c2.email = c.email AND c2.name IS NOT NULL
            AND (?1 IS NULL OR c2.account_id = ?1)
          ORDER BY c2.last_seen DESC LIMIT 1),
        SUM(sent_count), SUM(received_count), MAX(last_seen), group_concat(account_id),
        EXISTS (SELECT 1 FROM vip_contacts v WHERE v.email = c.email)
 FROM contacts c
 WHERE (?1 IS NULL OR account_id = ?1)
   AND (?2 IS NULL OR email = ?2)
   AND (?3 = '' OR email LIKE ?4 ESCAPE '\\' OR name LIKE ?4 ESCAPE '\\')
 GROUP BY email";

fn row_to_contact(r: &rusqlite::Row<'_>) -> rusqlite::Result<Contact> {
    let clamp = |n: i64| n.clamp(0, i64::from(u32::MAX)) as u32;
    let mut accounts: Vec<AccountId> = r
        .get::<_, String>(5)?
        .split(',')
        .filter_map(|id| id.parse().ok().map(AccountId))
        .collect();
    accounts.sort();
    accounts.dedup();
    Ok(Contact {
        email: r.get(0)?,
        name: r.get(1)?,
        sent_count: clamp(r.get(2)?),
        received_count: clamp(r.get(3)?),
        last_seen: Timestamp(r.get(4)?),
        accounts,
        vip: r.get(6)?,
    })
}

fn scope_param(scope: AccountScope) -> Option<i64> {
    match scope {
        AccountScope::All => None,
        AccountScope::One(id) => Some(id.0),
    }
}

pub(crate) fn list_contacts(conn: &Connection, query: &ContactQuery) -> R<Vec<Contact>> {
    let filter = query.filter.trim().to_lowercase();
    if !filter.is_empty() && !filter.chars().any(char::is_alphanumeric) {
        // Punctuation alone is not the start of any word.
        return Ok(Vec::new());
    }
    // SQLite's LIKE only folds ASCII case, so it pre-filters ASCII text
    // only; the word-prefix check below is the real test either way.
    let sql_filter = if filter.is_ascii() {
        filter.as_str()
    } else {
        ""
    };
    let pattern = format!("%{}%", escape_like(sql_filter));
    let mut stmt = conn.prepare_cached(AGGREGATE)?;
    let mut rows = stmt.query(params![
        scope_param(query.scope),
        None::<String>,
        sql_filter,
        pattern
    ])?;
    let mut contacts = Vec::new();
    while let Some(row) = rows.next()? {
        let contact = row_to_contact(row)?;
        let matches = filter.is_empty()
            || has_word_with_prefix(&contact.email.to_lowercase(), &filter)
            || contact
                .name
                .as_deref()
                .is_some_and(|n| has_word_with_prefix(&n.to_lowercase(), &filter));
        if matches && (query.include_automated || !contact.is_automated()) {
            contacts.push(contact);
        }
    }
    sort_contacts(&mut contacts, query.order, Timestamp::now());
    let limit = query.limit.clamp(1, 500) as usize;
    Ok(contacts
        .into_iter()
        .skip(query.offset as usize)
        .take(limit)
        .collect())
}

pub(crate) fn get_contact(
    conn: &Connection,
    scope: AccountScope,
    email: &str,
) -> R<Option<Contact>> {
    let email = email.trim().to_lowercase();
    let mut stmt = conn.prepare_cached(AGGREGATE)?;
    let mut rows = stmt.query(params![scope_param(scope), email, "", "%%"])?;
    Ok(match rows.next()? {
        Some(row) => Some(row_to_contact(row)?),
        None => None,
    })
}

// ---- VIPs (A18) ----

pub(crate) fn list_vips(conn: &Connection) -> R<Vec<String>> {
    let mut stmt = conn.prepare_cached("SELECT email FROM vip_contacts ORDER BY email")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn set_vip(conn: &Connection, email: &str, vip: bool) -> R<bool> {
    let email = normalize_email(email);
    if email.is_empty() {
        return Err(romail_core::Error::Invalid("a VIP needs an address".into()).into());
    }
    let changed = if vip {
        conn.prepare_cached(
            "INSERT INTO vip_contacts (email, created_at) VALUES (?1, ?2)
             ON CONFLICT (email) DO NOTHING",
        )?
        .execute(params![email, Timestamp::now().0])?
    } else {
        conn.prepare_cached("DELETE FROM vip_contacts WHERE email = ?1")?
            .execute(params![email])?
    };
    Ok(changed > 0)
}

pub(crate) fn is_vip(conn: &Connection, email: &str) -> R<bool> {
    Ok(conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM vip_contacts WHERE email = ?1)")?
        .query_row(params![normalize_email(email)], |r| r.get(0))?)
}
