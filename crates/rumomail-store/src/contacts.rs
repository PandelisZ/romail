//! The contacts view: correspondents aggregated by address across accounts.
//!
//! The per-account rows (`contacts` table) are maintained incrementally by
//! the write path: a message counts when it enters the cache and is taken
//! out again when it leaves (`write::record_contacts`), so the numbers
//! always describe the cached mail. Ranking depends on the current time
//! (`Contact::score` has a recency boost), so it is applied when reading,
//! with `contacts::sort_contacts`, the rule every store must reproduce.

use std::collections::{BTreeSet, HashMap, HashSet};

use rumomail_core::Error;
use rumomail_core::contacts::{
    Contact, ContactAttachment, ContactField, ContactMeta, ContactQuery, ContactStats, CrmEntry,
    PeopleKind, PersonContext, ReplySample, normalize_email, person_contexts, reply_medians,
    sort_contacts, sort_crm,
};
use rumomail_core::ids::{AccountId, MessageId, ThreadId};
use rumomail_core::query::AccountScope;
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};

use crate::codec::{flags, from_json, to_json};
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

/// Every VIP address: the flagged ones and the aliases of a flagged person
/// (a merged address is the person it belongs to), so a pane that checks
/// an address against this list agrees with [`is_vip`].
pub(crate) fn list_vips(conn: &Connection) -> R<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT email FROM vip_contacts
         UNION
         SELECT a.alias FROM contact_aliases a JOIN vip_contacts v ON v.email = a.email
         ORDER BY 1",
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn set_vip(conn: &Connection, email: &str, vip: bool) -> R<bool> {
    let email = normalize_email(email);
    if email.is_empty() {
        return Err(rumomail_core::Error::Invalid("a VIP needs an address".into()).into());
    }
    // A merged address is the person it belongs to.
    let email = resolve_primary(conn, &email)?;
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

/// The address itself or the person it was merged into.
pub(crate) fn is_vip(conn: &Connection, email: &str) -> R<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM vip_contacts WHERE email = ?1
                 OR email = (SELECT a.email FROM contact_aliases a WHERE a.alias = ?1))",
        )?
        .query_row(params![normalize_email(email)], |r| r.get(0))?)
}

// ---- CRM ----
//
// The user's data about people (`contact_meta`, `contact_tags`) and merged
// addresses (`contact_aliases`), all keyed by the normalised address and
// local to this Mac. Every function here runs inside the caller's
// transaction (`SqliteStore::write`) or on a reader.

fn invalid(message: impl Into<String>) -> crate::db::StoreError {
    Error::Invalid(message.into()).into()
}

/// The primary address of the person `email` belongs to (`email` itself,
/// normalised, when it is not an alias).
pub(crate) fn resolve_primary(conn: &Connection, email: &str) -> R<String> {
    let email = normalize_email(email);
    let primary: Option<String> = conn
        .prepare_cached("SELECT email FROM contact_aliases WHERE alias = ?1")?
        .query_row(params![email], |r| r.get(0))
        .optional()?;
    Ok(primary.unwrap_or(email))
}

/// Every address of the person `email` belongs to: the primary first, then
/// the aliases, sorted.
pub(crate) fn emails_of(conn: &Connection, email: &str) -> R<Vec<String>> {
    let primary = resolve_primary(conn, email)?;
    let mut stmt =
        conn.prepare_cached("SELECT alias FROM contact_aliases WHERE email = ?1 ORDER BY alias")?;
    let aliases = stmt.query_map(params![primary], |r| r.get::<_, String>(0))?;
    let mut out = vec![primary];
    for alias in aliases {
        out.push(alias?);
    }
    Ok(out)
}

/// Case-insensitive order of tags, as `ContactMeta::sanitized` keeps them.
fn sort_tags(tags: &mut [String]) {
    tags.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
}

const META_COLS: &str = "email, display_name, company, title, phone, website, notes, \
     fields_json, created_at, updated_at";

fn row_to_meta(r: &rusqlite::Row<'_>) -> rusqlite::Result<ContactMeta> {
    Ok(ContactMeta {
        email: r.get(0)?,
        display_name: r.get(1)?,
        company: r.get(2)?,
        title: r.get(3)?,
        phone: r.get(4)?,
        website: r.get(5)?,
        notes: r.get(6)?,
        fields: from_json::<Vec<ContactField>>(&r.get::<_, String>(7)?),
        tags: Vec::new(),
        hide_from_suggestions: false,
        created_at: Timestamp(r.get(8)?),
        updated_at: Timestamp(r.get(9)?),
    })
}

/// Whether exactly `email` is hidden from composer suggestions.
fn is_hidden(conn: &Connection, email: &str) -> R<bool> {
    Ok(conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM contact_hidden WHERE email = ?1)")?
        .query_row(params![email], |r| r.get(0))?)
}

/// Hide exactly `email` from suggestions, or show it again. Returns
/// whether anything changed.
fn set_hidden_row(conn: &Connection, email: &str, hidden: bool) -> R<bool> {
    let changed = if hidden {
        conn.prepare_cached(
            "INSERT INTO contact_hidden (email, created_at) VALUES (?1, ?2)
             ON CONFLICT (email) DO NOTHING",
        )?
        .execute(params![email, Timestamp::now().0])?
    } else {
        conn.prepare_cached("DELETE FROM contact_hidden WHERE email = ?1")?
            .execute(params![email])?
    };
    Ok(changed > 0)
}

fn hidden_set(conn: &Connection) -> R<HashSet<String>> {
    let mut stmt = conn.prepare_cached("SELECT email FROM contact_hidden")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<HashSet<_>>>()?)
}

/// The stored record of exactly `primary` (no alias resolution), with
/// `hide_from_suggestions` telling whether that address is hidden (a
/// hidden address without other data reads as a record holding only the
/// flag).
fn load_meta(conn: &Connection, primary: &str) -> R<Option<ContactMeta>> {
    let meta = conn
        .prepare_cached(&format!(
            "SELECT {META_COLS} FROM contact_meta WHERE email = ?1"
        ))?
        .query_row(params![primary], row_to_meta)
        .optional()?;
    let hidden = is_hidden(conn, primary)?;
    let Some(mut meta) = meta else {
        return Ok(hidden.then(|| {
            let mut meta = ContactMeta::new(primary, Timestamp::ZERO);
            meta.hide_from_suggestions = true;
            meta
        }));
    };
    meta.hide_from_suggestions = hidden;
    let mut stmt = conn.prepare_cached("SELECT tag FROM contact_tags WHERE email = ?1")?;
    let tags = stmt.query_map(params![primary], |r| r.get::<_, String>(0))?;
    meta.tags = tags.collect::<rusqlite::Result<Vec<_>>>()?;
    sort_tags(&mut meta.tags);
    Ok(Some(meta))
}

/// Every stored record, by primary address.
fn load_all_metas(conn: &Connection) -> R<HashMap<String, ContactMeta>> {
    let mut stmt = conn.prepare_cached(&format!("SELECT {META_COLS} FROM contact_meta"))?;
    let rows = stmt.query_map([], row_to_meta)?;
    let mut metas = HashMap::new();
    for meta in rows {
        let meta = meta?;
        metas.insert(meta.email.clone(), meta);
    }
    let mut stmt = conn.prepare_cached("SELECT email, tag FROM contact_tags")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (email, tag) = row?;
        if let Some(meta) = metas.get_mut(&email) {
            meta.tags.push(tag);
        }
    }
    for meta in metas.values_mut() {
        sort_tags(&mut meta.tags);
    }
    Ok(metas)
}

pub(crate) fn get_contact_meta(conn: &Connection, email: &str) -> R<Option<ContactMeta>> {
    let primary = resolve_primary(conn, email)?;
    if primary.is_empty() {
        return Ok(None);
    }
    load_meta(conn, &primary)
}

fn delete_meta_rows(conn: &Connection, primary: &str) -> R<bool> {
    let deleted = conn
        .prepare_cached("DELETE FROM contact_meta WHERE email = ?1")?
        .execute(params![primary])?;
    conn.prepare_cached("DELETE FROM contact_tags WHERE email = ?1")?
        .execute(params![primary])?;
    Ok(deleted > 0)
}

/// Store `meta` sanitised under the primary address (`updated_at` = now,
/// `created_at` kept), or delete the record when it holds no data.
pub(crate) fn put_contact_meta(conn: &Connection, meta: &ContactMeta) -> R<ContactMeta> {
    let mut meta = meta.clone().sanitized();
    if meta.email.is_empty() {
        return Err(invalid("A contact needs an e-mail address."));
    }
    meta.email = resolve_primary(conn, &meta.email)?;
    let now = Timestamp::now();
    let created: Option<i64> = conn
        .prepare_cached("SELECT created_at FROM contact_meta WHERE email = ?1")?
        .query_row(params![meta.email], |r| r.get(0))
        .optional()?;
    meta.created_at = match created {
        Some(at) => Timestamp(at),
        None if meta.created_at == Timestamp::ZERO => now,
        None => meta.created_at,
    };
    meta.updated_at = now.max(meta.created_at);
    // The flag is the primary address's own row in `contact_hidden`.
    set_hidden_row(conn, &meta.email, meta.hide_from_suggestions)?;
    if meta.is_empty() {
        delete_meta_rows(conn, &meta.email)?;
        return Ok(meta);
    }
    let mut data = meta.clone();
    data.hide_from_suggestions = false;
    if data.is_empty() {
        // Only the flag: no record row.
        delete_meta_rows(conn, &meta.email)?;
        return Ok(meta);
    }
    conn.prepare_cached(
        "INSERT INTO contact_meta (email, display_name, company, title, phone, website, notes,
                                   fields_json, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (email) DO UPDATE SET
             display_name = excluded.display_name, company = excluded.company,
             title = excluded.title, phone = excluded.phone, website = excluded.website,
             notes = excluded.notes, fields_json = excluded.fields_json,
             updated_at = excluded.updated_at",
    )?
    .execute(params![
        meta.email,
        meta.display_name,
        meta.company,
        meta.title,
        meta.phone,
        meta.website,
        meta.notes,
        to_json(&meta.fields),
        meta.created_at.0,
        meta.updated_at.0,
    ])?;
    conn.prepare_cached("DELETE FROM contact_tags WHERE email = ?1")?
        .execute(params![meta.email])?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO contact_tags (email, tag) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
    )?;
    for tag in &meta.tags {
        insert.execute(params![meta.email, tag])?;
    }
    Ok(meta)
}

pub(crate) fn delete_contact_meta(conn: &Connection, email: &str) -> R<bool> {
    let primary = resolve_primary(conn, email)?;
    delete_meta_rows(conn, &primary)
}

pub(crate) fn list_contact_tags(conn: &Connection) -> R<Vec<(String, u32)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT tag, COUNT(*) AS n FROM contact_tags GROUP BY tag ORDER BY n DESC, tag",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?.clamp(0, i64::from(u32::MAX)) as u32,
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Per address: aliases are not resolved, so hiding a dead alias leaves
/// the person's other addresses suggested.
pub(crate) fn set_suggestions_hidden(conn: &Connection, email: &str, hidden: bool) -> R<bool> {
    let email = normalize_email(email);
    if email.is_empty() {
        return Err(invalid("A contact needs an e-mail address."));
    }
    set_hidden_row(conn, &email, hidden)
}

pub(crate) fn merge_contacts(conn: &Connection, primary: &str, alias: &str) -> R<()> {
    let primary = normalize_email(primary);
    let alias = normalize_email(alias);
    if primary.is_empty() || alias.is_empty() {
        return Err(invalid("Choose two addresses to merge."));
    }
    if primary == alias {
        return Err(invalid("A contact cannot be merged with itself."));
    }
    let primary_of_primary = resolve_primary(conn, &primary)?;
    if primary_of_primary != primary {
        return Err(invalid(format!(
            "{primary} is already an address of {primary_of_primary}; merge into {primary_of_primary} instead."
        )));
    }
    let owner = resolve_primary(conn, &alias)?;
    if owner == primary {
        return Ok(());
    }
    if owner != alias {
        return Err(invalid(format!(
            "{alias} is already an address of {owner}; unmerge it first."
        )));
    }
    // Check the folded record before anything is written: storing it
    // would cut what does not fit, and the alias's row is deleted.
    let merged = match load_meta(conn, &alias)? {
        Some(theirs) => {
            let mine = load_meta(conn, &primary)?
                .unwrap_or_else(|| ContactMeta::new(&primary, Timestamp::ZERO));
            let merged = mine.merged_with(theirs);
            if merged.exceeds_caps() {
                return Err(invalid(format!(
                    "Merging would cut what you wrote about {alias} and {primary} (too many notes, \
                     tags or fields for one contact). Shorten one of them first."
                )));
            }
            Some(merged)
        }
        None => None,
    };
    let now = Timestamp::now();
    // The alias's own aliases become the primary's.
    conn.prepare_cached("UPDATE contact_aliases SET email = ?1 WHERE email = ?2")?
        .execute(params![primary, alias])?;
    conn.prepare_cached(
        "INSERT INTO contact_aliases (alias, email, created_at) VALUES (?1, ?2, ?3)",
    )?
    .execute(params![alias, primary, now.0])?;
    if let Some(merged) = merged {
        // Hidden flags are per address and stay where they are.
        delete_meta_rows(conn, &alias)?;
        put_contact_meta(conn, &merged)?;
    }
    let vip = |email: &str| -> R<bool> {
        Ok(conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM vip_contacts WHERE email = ?1)")?
            .query_row(params![email], |r| r.get(0))?)
    };
    if vip(&alias)? {
        if !vip(&primary)? {
            conn.prepare_cached(
                "INSERT INTO vip_contacts (email, created_at) VALUES (?1, ?2)
                 ON CONFLICT (email) DO NOTHING",
            )?
            .execute(params![primary, now.0])?;
        }
        // The flag lives on the primary only: `set_vip` resolves aliases,
        // so a row left here could never be removed while merged.
        conn.prepare_cached("DELETE FROM vip_contacts WHERE email = ?1")?
            .execute(params![alias])?;
    }
    Ok(())
}

pub(crate) fn unmerge_contact(conn: &Connection, alias: &str) -> R<bool> {
    Ok(conn
        .prepare_cached("DELETE FROM contact_aliases WHERE alias = ?1")?
        .execute(params![normalize_email(alias)])?
        > 0)
}

/// Every alias, to its primary.
fn load_aliases(conn: &Connection) -> R<HashMap<String, String>> {
    let mut stmt = conn.prepare_cached("SELECT alias, email FROM contact_aliases")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
}

pub(crate) fn list_crm(conn: &Connection, query: &ContactQuery) -> R<Vec<CrmEntry>> {
    let filter = query.filter.trim().to_lowercase();
    if !filter.is_empty() && !filter.chars().any(char::is_alphanumeric) {
        return Ok(Vec::new());
    }
    let aliases = load_aliases(conn)?;
    let metas = load_all_metas(conn)?;
    let vips: HashSet<String> = list_vips(conn)?.into_iter().collect();
    let hidden = hidden_set(conn)?;

    // One pass over the per-address aggregate, folded into primaries.
    struct Folded {
        contact: Contact,
        /// The name came from the primary's own row.
        primary_name: bool,
        name_seen: Timestamp,
    }
    let mut people: HashMap<String, Folded> = HashMap::new();
    let mut stmt = conn.prepare_cached(AGGREGATE)?;
    let mut rows = stmt.query(params![scope_param(query.scope), None::<String>, "", "%%"])?;
    while let Some(row) = rows.next()? {
        let c = row_to_contact(row)?;
        let primary = aliases
            .get(&c.email)
            .cloned()
            .unwrap_or_else(|| c.email.clone());
        let is_primary = primary == c.email;
        let f = people.entry(primary.clone()).or_insert_with(|| Folded {
            contact: Contact {
                email: primary.clone(),
                ..Default::default()
            },
            primary_name: false,
            name_seen: Timestamp::ZERO,
        });
        f.contact.sent_count = f.contact.sent_count.saturating_add(c.sent_count);
        f.contact.received_count = f.contact.received_count.saturating_add(c.received_count);
        f.contact.last_seen = f.contact.last_seen.max(c.last_seen);
        f.contact.accounts.extend(c.accounts.iter().copied());
        if c.name.is_some() {
            if is_primary {
                f.contact.name = c.name;
                f.primary_name = true;
            } else if !f.primary_name && (f.contact.name.is_none() || c.last_seen >= f.name_seen) {
                f.contact.name = c.name;
                f.name_seen = c.last_seen;
            }
        }
    }
    let mut contacts: HashMap<String, Contact> = people
        .into_iter()
        .map(|(email, f)| (email, f.contact))
        .collect();
    // People the user wrote about but has no (cached) mail with.
    for email in metas.keys() {
        contacts.entry(email.clone()).or_insert_with(|| Contact {
            email: email.clone(),
            ..Default::default()
        });
    }
    let mut alias_lists: HashMap<&str, Vec<String>> = HashMap::new();
    for (alias, primary) in &aliases {
        alias_lists
            .entry(primary.as_str())
            .or_default()
            .push(alias.clone());
    }

    let mut kind_filter = query.filter_by.clone();
    if query.include_automated && kind_filter.kind == PeopleKind::People {
        kind_filter.kind = PeopleKind::All;
    }
    let words = |text: &str| has_word_with_prefix(&text.to_lowercase(), &filter);
    let mut entries = Vec::new();
    for (email, mut contact) in contacts {
        contact.accounts.sort();
        contact.accounts.dedup();
        contact.vip = vips.contains(&email);
        let meta = metas.get(&email);
        let mut aliases = alias_lists.remove(email.as_str()).unwrap_or_default();
        aliases.sort();
        let entry = CrmEntry {
            display_name: meta.and_then(|m| m.display_name.clone()),
            company: meta.and_then(|m| m.company.clone()),
            title: meta.and_then(|m| m.title.clone()),
            tags: meta.map(|m| m.tags.clone()).unwrap_or_default(),
            has_notes: meta.is_some_and(|m| !m.notes.trim().is_empty()),
            hide_from_suggestions: hidden.contains(&email),
            aliases,
            contact,
        };
        let matches = filter.is_empty()
            || words(&entry.contact.email)
            || entry.contact.name.as_deref().is_some_and(words)
            || entry.display_name.as_deref().is_some_and(words)
            || entry.company.as_deref().is_some_and(words)
            || entry.tags.iter().any(|t| words(t))
            || entry.aliases.iter().any(|a| words(a));
        if matches && kind_filter.matches(&entry) {
            entries.push(entry);
        }
    }
    sort_crm(&mut entries, query.order, Timestamp::now());
    let limit = query.limit.clamp(1, 500) as usize;
    Ok(entries
        .into_iter()
        .skip(query.offset as usize)
        .take(limit)
        .collect())
}

/// One message of the correspondence with a person.
struct PersonMessage {
    rowid: i64,
    account: i64,
    thread: String,
    id: String,
    date: i64,
    /// Sent by the user to them; `Some(false)`: from them; `None`: they are
    /// only a co-recipient.
    from_me: Option<bool>,
    message_id: Option<String>,
    in_reply_to: Option<String>,
}

/// The messages of the scope that `emails` sent or received (Trash, Spam
/// and drafts left out), found through the full-text index like the
/// contact list view and checked exactly on the stored addresses.
fn person_messages(
    conn: &Connection,
    scope: AccountScope,
    emails: &[String],
) -> R<Vec<PersonMessage>> {
    let Some(expr) = crate::query::contact_fts_expr(emails) else {
        return Ok(Vec::new());
    };
    let needles: Vec<String> = emails
        .iter()
        .map(|e| format!("\"email\":{}", to_json(e)))
        .collect();
    let mut stmt = conn.prepare_cached(
        "SELECT m.rowid, m.account_id, m.thread_id, m.id, m.date, m.flags,
                m.rfc822_message_id, m.in_reply_to, lower(m.from_email),
                lower(m.to_json) || lower(m.cc_json) || lower(m.bcc_json)
         FROM messages m
         WHERE m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?1)
           AND (?2 IS NULL OR m.account_id = ?2)
           AND (m.flags & ?3) = 0
         ORDER BY m.date, m.rowid",
    )?;
    let mut rows = stmt.query(params![
        expr,
        scope_param(scope),
        flags::TRASH | flags::SPAM | flags::DRAFT
    ])?;
    let mut out: Vec<PersonMessage> = Vec::new();
    // One message stored more than once (sent to two of the user's
    // accounts, or kept in two folders) counts once: keyed by its
    // Message-ID, the copy that says who wrote to whom wins.
    let mut by_id: HashMap<String, usize> = HashMap::new();
    while let Some(r) = rows.next()? {
        let message_flags: i64 = r.get(5)?;
        let from: String = r.get(8)?;
        let recipients: String = r.get(9)?;
        let from_them = emails.iter().any(|e| from.trim() == e);
        let to_them = needles.iter().any(|n| recipients.contains(n.as_str()));
        if !from_them && !to_them {
            continue;
        }
        let sent = message_flags & flags::SENT != 0;
        let from_me = if sent && to_them {
            Some(true)
        } else if !sent && from_them {
            Some(false)
        } else {
            None
        };
        let message = PersonMessage {
            rowid: r.get(0)?,
            account: r.get(1)?,
            thread: r.get(2)?,
            id: r.get(3)?,
            date: r.get(4)?,
            from_me,
            message_id: r.get(6)?,
            in_reply_to: r.get(7)?,
        };
        let key = message
            .message_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        match key {
            Some(key) => match by_id.get(&key) {
                Some(&at) => {
                    if out[at].from_me.is_none() && message.from_me.is_some() {
                        out[at] = message;
                    }
                }
                None => {
                    by_id.insert(key, out.len());
                    out.push(message);
                }
            },
            None => out.push(message),
        }
    }
    Ok(out)
}

pub(crate) fn contact_stats(
    conn: &Connection,
    scope: AccountScope,
    email: &str,
) -> R<ContactStats> {
    let emails = emails_of(conn, email)?;
    let messages = person_messages(conn, scope, &emails)?;
    let clamp = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let mut stats = ContactStats {
        emails: emails.clone(),
        ..Default::default()
    };
    let mut threads: BTreeSet<(i64, &str)> = BTreeSet::new();
    let mut samples = Vec::new();
    let mut direction: HashMap<i64, bool> = HashMap::new();
    for m in &messages {
        let date = Timestamp(m.date);
        threads.insert((m.account, m.thread.as_str()));
        stats.first_contact = Some(stats.first_contact.map_or(date, |d| d.min(date)));
        match m.from_me {
            Some(true) => {
                stats.sent_messages = stats.sent_messages.saturating_add(1);
                stats.last_sent = Some(stats.last_sent.map_or(date, |d| d.max(date)));
            }
            Some(false) => {
                stats.received_messages = stats.received_messages.saturating_add(1);
                stats.last_received = Some(stats.last_received.map_or(date, |d| d.max(date)));
            }
            None => continue,
        }
        let from_me = m.from_me == Some(true);
        direction.insert(m.rowid, from_me);
        samples.push(ReplySample {
            date,
            from_me,
            message_id: m.message_id.clone(),
            in_reply_to: m.in_reply_to.clone(),
        });
    }
    stats.threads = clamp(threads.len());
    (stats.their_reply_secs, stats.my_reply_secs) = reply_medians(&samples);
    if !direction.is_empty() {
        let rowids: Vec<i64> = direction.keys().copied().collect();
        let mut stmt = conn.prepare_cached(
            "SELECT message_rowid, size FROM attachments
             WHERE inline = 0 AND message_rowid IN (SELECT value FROM json_each(?1))",
        )?;
        let mut rows = stmt.query(params![to_json(&rowids)])?;
        while let Some(r) = rows.next()? {
            let rowid: i64 = r.get(0)?;
            let size = u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
            if direction.get(&rowid) == Some(&true) {
                stats.attachments_sent = stats.attachments_sent.saturating_add(1);
                stats.attachments_sent_bytes = stats.attachments_sent_bytes.saturating_add(size);
            } else {
                stats.attachments_received = stats.attachments_received.saturating_add(1);
                stats.attachments_received_bytes =
                    stats.attachments_received_bytes.saturating_add(size);
            }
        }
    }
    Ok(stats)
}

pub(crate) fn contact_attachments(
    conn: &Connection,
    scope: AccountScope,
    email: &str,
    limit: u32,
) -> R<Vec<ContactAttachment>> {
    let emails = emails_of(conn, email)?;
    let received: HashMap<i64, PersonMessage> = person_messages(conn, scope, &emails)?
        .into_iter()
        .filter(|m| m.from_me == Some(false))
        .map(|m| (m.rowid, m))
        .collect();
    if received.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let rowids: Vec<i64> = received.keys().copied().collect();
    let mut stmt = conn.prepare_cached(
        "SELECT a.message_rowid, a.filename, a.mime_type, a.size
         FROM attachments a JOIN messages m ON m.rowid = a.message_rowid
         WHERE a.inline = 0 AND a.message_rowid IN (SELECT value FROM json_each(?1))
         ORDER BY m.date DESC, m.rowid DESC, a.position
         LIMIT ?2",
    )?;
    let mut rows = stmt.query(params![to_json(&rowids), i64::from(limit)])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let rowid: i64 = r.get(0)?;
        let Some(m) = received.get(&rowid) else {
            continue;
        };
        out.push(ContactAttachment {
            account_id: AccountId(m.account),
            thread_id: ThreadId::new(m.thread.clone()),
            message_id: MessageId::new(m.id.clone()),
            filename: r.get(1)?,
            mime_type: r.get(2)?,
            size: u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
            date: Timestamp(m.date),
        });
    }
    Ok(out)
}

pub(crate) fn people_context(
    conn: &Connection,
    emails: &[String],
    budget: usize,
) -> R<Vec<PersonContext>> {
    let mut seen = HashSet::new();
    let mut metas = Vec::new();
    for email in emails {
        let primary = resolve_primary(conn, email)?;
        if primary.is_empty() || !seen.insert(primary.clone()) {
            continue;
        }
        if let Some(meta) = load_meta(conn, &primary)? {
            metas.push(meta);
        }
    }
    Ok(person_contexts(&metas, budget))
}
