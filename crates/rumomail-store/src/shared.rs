//! Shared labels: app-level labels linked to one Gmail label per account.
//!
//! Only the definitions live here; the merged thread list is in `query`
//! (`Source::Pairs`).

use rumomail_core::Error;
use rumomail_core::ids::{AccountId, LabelId, SharedLabelId};
use rumomail_core::labels::label_names_match;
use rumomail_core::model::LabelColor;
use rumomail_core::shared::{SharedLabel, SharedLabelLink, SharedLabelSpec};
use rusqlite::{Connection, OptionalExtension, params};

use crate::accounts::pair_to_color;
use crate::db::R;

pub(crate) fn list_shared_labels(conn: &Connection) -> R<Vec<SharedLabel>> {
    let mut shared: Vec<SharedLabel> = {
        let mut stmt = conn.prepare_cached(
            "SELECT id, name, color_bg, color_text, position, show_in_sidebar
             FROM shared_labels ORDER BY position, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SharedLabel {
                id: SharedLabelId(r.get(0)?),
                name: r.get(1)?,
                color: pair_to_color(r.get(2)?, r.get(3)?),
                position: r.get::<_, i64>(4)?.max(0) as u32,
                show_in_sidebar: r.get(5)?,
                links: Vec::new(),
                threads_total: 0,
                threads_unread: 0,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if shared.is_empty() {
        return Ok(shared);
    }
    // Links in account order, each with its label's maintained counts.
    let mut stmt = conn.prepare_cached(
        "SELECT k.shared_id, k.account_id, k.label_id,
                COALESCE(c.total, 0), COALESCE(c.unread, 0)
         FROM shared_label_links k
         JOIN accounts a ON a.id = k.account_id
         LEFT JOIN label_counts c ON c.account_id = k.account_id AND c.label_id = k.label_id
         ORDER BY a.position, a.id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let shared_id: i64 = row.get(0)?;
        let Some(label) = shared.iter_mut().find(|s| s.id.0 == shared_id) else {
            continue;
        };
        label.links.push(SharedLabelLink {
            account_id: AccountId(row.get(1)?),
            label_id: LabelId(row.get(2)?),
        });
        label.threads_total += row.get::<_, i64>(3)?.max(0) as u32;
        label.threads_unread += row.get::<_, i64>(4)?.max(0) as u32;
    }
    Ok(shared)
}

/// The trimmed name, or `Error::Invalid` if it is empty or taken by a shared
/// label other than `own`.
fn checked_name(conn: &Connection, name: &str, own: Option<SharedLabelId>) -> R<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::Invalid("A shared label needs a name.".into()).into());
    }
    let mut stmt = conn.prepare_cached("SELECT id, name FROM shared_labels")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let other: String = row.get(1)?;
        if Some(SharedLabelId(id)) != own && label_names_match(&other, name) {
            return Err(Error::Invalid(format!(
                "A shared label named \"{other}\" already exists."
            ))
            .into());
        }
    }
    Ok(name.to_owned())
}

fn color_parts(color: Option<&LabelColor>) -> (Option<&str>, Option<&str>) {
    (
        color.map(|c| c.background.as_str()),
        color.map(|c| c.text.as_str()),
    )
}

fn ordered_ids(conn: &Connection) -> R<Vec<i64>> {
    let mut stmt = conn.prepare_cached("SELECT id FROM shared_labels ORDER BY position, id")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Make positions `0..n` in the given order.
fn write_order(conn: &Connection, ids: &[i64]) -> R<()> {
    let mut stmt = conn.prepare_cached(
        "UPDATE shared_labels SET position = ?2 WHERE id = ?1 AND position <> ?2",
    )?;
    for (position, id) in ids.iter().enumerate() {
        stmt.execute(params![id, position as i64])?;
    }
    Ok(())
}

fn get(conn: &Connection, id: SharedLabelId) -> R<Option<SharedLabel>> {
    Ok(list_shared_labels(conn)?.into_iter().find(|s| s.id == id))
}

pub(crate) fn create_shared_label(conn: &Connection, spec: &SharedLabelSpec) -> R<SharedLabel> {
    let name = checked_name(conn, &spec.name, None)?;
    let position = ordered_ids(conn)?.len() as i64;
    let (background, text) = color_parts(spec.color.as_ref());
    conn.prepare_cached(
        "INSERT INTO shared_labels (name, color_bg, color_text, position, show_in_sidebar)
         VALUES (?1, ?2, ?3, ?4, 1)",
    )?
    .execute(params![name, background, text, position])?;
    let id = SharedLabelId(conn.last_insert_rowid());
    get(conn, id)?.ok_or_else(|| Error::internal("inserted shared label vanished").into())
}

pub(crate) fn update_shared_label(conn: &Connection, label: &SharedLabel) -> R<()> {
    let mut order = ordered_ids(conn)?;
    let Some(current) = order.iter().position(|id| *id == label.id.0) else {
        return Err(Error::not_found(format!("shared label {}", label.id.0)).into());
    };
    let name = checked_name(conn, &label.name, Some(label.id))?;
    let (background, text) = color_parts(label.color.as_ref());
    conn.prepare_cached(
        "UPDATE shared_labels SET name = ?2, color_bg = ?3, color_text = ?4, show_in_sidebar = ?5
         WHERE id = ?1",
    )?
    .execute(params![
        label.id.0,
        name,
        background,
        text,
        label.show_in_sidebar
    ])?;
    // `position` is a move: the others close the gap and make room, so
    // positions stay dense whatever the caller passes.
    order.remove(current);
    let target = (label.position as usize).min(order.len());
    order.insert(target, label.id.0);
    write_order(conn, &order)
}

pub(crate) fn delete_shared_label(conn: &Connection, id: SharedLabelId) -> R<bool> {
    // Links go with it (ON DELETE CASCADE); the Gmail labels stay.
    let existed = conn
        .prepare_cached("DELETE FROM shared_labels WHERE id = ?1")?
        .execute([id.0])?
        > 0;
    if existed {
        write_order(conn, &ordered_ids(conn)?)?;
    }
    Ok(existed)
}

pub(crate) fn link_shared_label(
    conn: &Connection,
    id: SharedLabelId,
    account: AccountId,
    label: &LabelId,
) -> R<()> {
    let exists: bool = conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM shared_labels WHERE id = ?1)")?
        .query_row([id.0], |r| r.get(0))?;
    if !exists {
        return Err(Error::not_found(format!("shared label {}", id.0)).into());
    }
    let kind: Option<i64> = conn
        .prepare_cached("SELECT kind FROM labels WHERE account_id = ?1 AND id = ?2")?
        .query_row(params![account.0, label.as_str()], |r| r.get(0))
        .optional()?;
    match kind {
        None => return Err(Error::not_found(format!("label {label}")).into()),
        Some(0) => {
            return Err(Error::Invalid(format!(
                "{label} is a system label and cannot be part of a shared label"
            ))
            .into());
        }
        Some(_) => {}
    }
    let owner: Option<i64> = conn
        .prepare_cached(
            "SELECT shared_id FROM shared_label_links WHERE account_id = ?1 AND label_id = ?2",
        )?
        .query_row(params![account.0, label.as_str()], |r| r.get(0))
        .optional()?;
    if owner.is_some_and(|owner| owner != id.0) {
        return Err(
            Error::Invalid("That label already belongs to another shared label.".into()).into(),
        );
    }
    conn.prepare_cached(
        "INSERT INTO shared_label_links (shared_id, account_id, label_id) VALUES (?1, ?2, ?3)
         ON CONFLICT (shared_id, account_id) DO UPDATE SET label_id = excluded.label_id",
    )?
    .execute(params![id.0, account.0, label.as_str()])?;
    Ok(())
}

pub(crate) fn unlink_shared_label(
    conn: &Connection,
    id: SharedLabelId,
    account: AccountId,
) -> R<bool> {
    Ok(conn
        .prepare_cached("DELETE FROM shared_label_links WHERE shared_id = ?1 AND account_id = ?2")?
        .execute(params![id.0, account.0])?
        > 0)
}

/// `(account, label id)` of the shared label's links inside `scope`.
pub(crate) fn links_in_scope(
    conn: &Connection,
    id: SharedLabelId,
    account: Option<AccountId>,
) -> R<Vec<(AccountId, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, label_id FROM shared_label_links
         WHERE shared_id = ?1 AND (?2 IS NULL OR account_id = ?2) ORDER BY account_id",
    )?;
    let rows = stmt.query_map(params![id.0, account.map(|a| a.0)], |r| {
        Ok((AccountId(r.get(0)?), r.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Links of every shared label whose name satisfies `matches`.
pub(crate) fn links_by_name(
    conn: &Connection,
    account: Option<AccountId>,
    matches: impl Fn(&str) -> bool,
) -> R<Vec<(AccountId, String)>> {
    let named: Vec<i64> = {
        let mut stmt = conn.prepare_cached("SELECT id, name FROM shared_labels")?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            if matches(&row.get::<_, String>(1)?) {
                out.push(row.get(0)?);
            }
        }
        out
    };
    let mut out = Vec::new();
    for id in named {
        out.extend(links_in_scope(conn, SharedLabelId(id), account)?);
    }
    Ok(out)
}
