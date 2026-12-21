//! Accounts, per-account sync state and labels.

use std::collections::BTreeMap;

use rumomail_core::Error;
use rumomail_core::backend::LabelSpec;
use rumomail_core::backend::RemoteLabel;
use rumomail_core::color::normalize_hex;
use rumomail_core::ids::{AccountId, HistoryId, LabelId};
use rumomail_core::labels::ReservedLabel;
use rumomail_core::model::{
    Account, Label, LabelColor, LabelKind, LabelPrefs, NewAccount, SyncState, system_labels,
};
use rumomail_core::mutation::Mutation;
use rumomail_core::notify::NotifyRule;
use rumomail_core::store::ChangeSet;
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::codec::{flags, from_json, label_flags, label_needle, to_json};
use crate::db::R;
use crate::write::Tracker;

// ---------------------------------------------------------------------------
// Accounts
// ---------------------------------------------------------------------------

const ACCOUNT_COLS: &str = "id, email, display_name, position, color_index, signature, \
     authenticated, created_at, alias, color, notify, connection";

/// `NotifyRule` as stored in `accounts.notify` / `labels.notify`.
pub(crate) fn notify_code(rule: NotifyRule) -> i64 {
    match rule {
        NotifyRule::All => 0,
        NotifyRule::InboxOnly => 1,
        NotifyRule::Important => 2,
        NotifyRule::None => 3,
    }
}

/// Unknown codes (written by a newer build) read as the default rule.
pub(crate) fn notify_from_code(code: i64) -> NotifyRule {
    match code {
        0 => NotifyRule::All,
        1 => NotifyRule::InboxOnly,
        2 => NotifyRule::Important,
        3 => NotifyRule::None,
        _ => NotifyRule::default(),
    }
}

/// A colour to store: canonical `#rrggbb`, or `Error::Invalid`.
fn checked_color(what: &str, color: &str) -> R<String> {
    normalize_hex(color)
        .ok_or_else(|| Error::Invalid(format!("{what} \"{color}\" is not a #rrggbb colour")).into())
}

fn checked_label_color(what: &str, color: Option<&LabelColor>) -> R<Option<LabelColor>> {
    color
        .map(|c| {
            Ok(LabelColor {
                background: checked_color(what, &c.background)?,
                text: checked_color(what, &c.text)?,
            })
        })
        .transpose()
}

fn row_to_account(r: &Row<'_>) -> rusqlite::Result<Account> {
    Ok(Account {
        id: AccountId(r.get(0)?),
        email: r.get(1)?,
        display_name: r.get(2)?,
        position: r.get::<_, i64>(3)?.max(0) as u32,
        color_index: r.get::<_, i64>(4)?.clamp(0, 255) as u8,
        alias: r.get(8)?,
        color: r.get(9)?,
        notify: notify_from_code(r.get(10)?),
        signature: r.get(5)?,
        authenticated: r.get(6)?,
        created_at: Timestamp(r.get(7)?),
        // NULL (accounts created before v4) and unreadable values are Gmail
        // API accounts: that was the only kind.
        connection: r
            .get::<_, Option<String>>(11)?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default(),
    })
}

/// `Account::connection` as stored in `accounts.connection` (JSON; no
/// secrets: `Connection` cannot hold one).
fn connection_json(connection: &rumomail_core::account::Connection) -> R<String> {
    serde_json::to_string(connection)
        .map_err(|e| Error::internal(format!("connection settings: {e}")).into())
}

pub(crate) fn list_accounts(conn: &Connection) -> R<Vec<Account>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {ACCOUNT_COLS} FROM accounts ORDER BY position, id"
    ))?;
    let rows = stmt.query_map([], row_to_account)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn get_account(conn: &Connection, id: AccountId) -> R<Option<Account>> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {ACCOUNT_COLS} FROM accounts WHERE id = ?1"
        ))?
        .query_row([id.0], row_to_account)
        .optional()?)
}

pub(crate) fn find_account_by_email(conn: &Connection, email: &str) -> R<Option<Account>> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {ACCOUNT_COLS} FROM accounts WHERE email = ?1"
        ))?
        .query_row([email.trim().to_lowercase()], row_to_account)
        .optional()?)
}

pub(crate) fn insert_account(conn: &Connection, new: &NewAccount) -> R<Account> {
    let email = new.email.trim().to_lowercase();
    if email.is_empty() {
        return Err(Error::Invalid("account e-mail is empty".into()).into());
    }
    if find_account_by_email(conn, &email)?.is_some() {
        return Err(Error::Invalid(format!("an account for {email} already exists")).into());
    }
    let existing = list_accounts(conn)?;
    let position = existing.len() as i64;
    let color_index = (0..=u8::MAX)
        .find(|c| !existing.iter().any(|a| a.color_index == *c))
        .unwrap_or(0);
    let created_at = Timestamp::now();
    conn.execute(
        "INSERT INTO accounts (email, display_name, position, color_index, created_at, connection)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            email,
            new.display_name,
            position,
            i64::from(color_index),
            created_at.0,
            connection_json(&new.connection)?
        ],
    )?;
    let id = AccountId(conn.last_insert_rowid());
    get_account(conn, id)?.ok_or_else(|| Error::internal("inserted account vanished").into())
}

pub(crate) fn update_account(conn: &Connection, account: &Account) -> R<()> {
    let color = account
        .color
        .as_deref()
        .map(|c| checked_color("account colour", c))
        .transpose()?;
    let changed = conn.execute(
        "UPDATE accounts SET display_name = ?2, position = ?3, color_index = ?4,
             signature = ?5, authenticated = ?6, alias = ?7, color = ?8, notify = ?9,
             connection = ?10
         WHERE id = ?1",
        params![
            account.id.0,
            account.display_name,
            i64::from(account.position),
            i64::from(account.color_index),
            account.signature,
            account.authenticated,
            account.alias,
            color,
            notify_code(account.notify),
            connection_json(&account.connection)?,
        ],
    )?;
    if changed == 0 {
        return Err(Error::not_found(format!("account {}", account.id)).into());
    }
    Ok(())
}

pub(crate) fn delete_account(conn: &Connection, id: AccountId) -> R<()> {
    // The FTS index has no foreign key: clear it by hand, the rest cascades.
    conn.execute(
        "DELETE FROM messages_fts WHERE rowid IN (SELECT rowid FROM messages WHERE account_id = ?1)",
        [id.0],
    )?;
    conn.execute("DELETE FROM accounts WHERE id = ?1", [id.0])?;
    // The account's own "how much mail to keep" setting.
    conn.execute(
        "DELETE FROM settings WHERE key = ?1",
        [rumomail_core::syncpolicy::backfill_policy_key(id)],
    )?;
    conn.execute(
        "DELETE FROM settings WHERE key = ?1",
        [rumomail_core::identity::default_identity_key(id)],
    )?;
    let remaining: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT id FROM accounts ORDER BY position, id")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (position, account) in remaining.iter().enumerate() {
        conn.execute(
            "UPDATE accounts SET position = ?2 WHERE id = ?1 AND position <> ?2",
            params![account, position as i64],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Sync state
// ---------------------------------------------------------------------------

pub(crate) fn sync_state(conn: &Connection, account: AccountId) -> R<SyncState> {
    let state = conn
        .prepare_cached(
            "SELECT history_id, initial_sync_done, initial_page_token, initial_threads_synced,
                    last_synced_at, last_error, cursor, backfill
             FROM sync_state WHERE account_id = ?1",
        )?
        .query_row([account.0], |r| {
            Ok(SyncState {
                history_id: r.get::<_, Option<i64>>(0)?.map(|h| HistoryId(h as u64)),
                initial_sync_done: r.get(1)?,
                initial_page_token: r.get(2)?,
                initial_threads_synced: r.get::<_, i64>(3)?.max(0) as u64,
                last_synced_at: r.get::<_, Option<i64>>(4)?.map(Timestamp),
                last_error: r.get(5)?,
                cursor: r
                    .get::<_, Option<String>>(6)?
                    .map(rumomail_core::account::SyncCursor),
                backfill: r
                    .get::<_, Option<String>>(7)?
                    .and_then(|json| serde_json::from_str(&json).ok())
                    .unwrap_or_default(),
            })
        })
        .optional()?;
    Ok(state.unwrap_or_default())
}

pub(crate) fn set_sync_state(conn: &Connection, account: AccountId, state: &SyncState) -> R<()> {
    conn.prepare_cached(
        "INSERT INTO sync_state (account_id, history_id, initial_sync_done, initial_page_token,
             initial_threads_synced, last_synced_at, last_error, cursor, backfill)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (account_id) DO UPDATE SET
             history_id = excluded.history_id,
             initial_sync_done = excluded.initial_sync_done,
             initial_page_token = excluded.initial_page_token,
             initial_threads_synced = excluded.initial_threads_synced,
             last_synced_at = excluded.last_synced_at,
             last_error = excluded.last_error,
             cursor = excluded.cursor,
             backfill = excluded.backfill",
    )?
    .execute(params![
        account.0,
        state.history_id.map(|h| h.0 as i64),
        state.initial_sync_done,
        state.initial_page_token,
        state.initial_threads_synced.min(i64::MAX as u64) as i64,
        state.last_synced_at.map(|t| t.0),
        state.last_error,
        state.cursor.as_ref().map(|c| c.as_str()),
        backfill_json(&state.backfill)?,
    ])?;
    Ok(())
}

fn backfill_json(state: &rumomail_core::syncpolicy::BackfillState) -> R<String> {
    serde_json::to_string(state).map_err(|e| Error::internal(format!("backfill state: {e}")).into())
}

/// `RemoteBatch::cursor`: the opaque sync position, written in the batch's
/// transaction.
pub(crate) fn set_sync_cursor(
    conn: &Connection,
    account: AccountId,
    cursor: &rumomail_core::account::SyncCursor,
) -> R<()> {
    conn.prepare_cached(
        "INSERT INTO sync_state (account_id, cursor) VALUES (?1, ?2)
         ON CONFLICT (account_id) DO UPDATE SET cursor = excluded.cursor",
    )?
    .execute(params![account.0, cursor.as_str()])?;
    Ok(())
}

/// `RemoteBatch::backfill`: the backfill resume point, written in the
/// batch's transaction.
pub(crate) fn set_backfill_state(
    conn: &Connection,
    account: AccountId,
    state: &rumomail_core::syncpolicy::BackfillState,
) -> R<()> {
    conn.prepare_cached(
        "INSERT INTO sync_state (account_id, backfill) VALUES (?1, ?2)
         ON CONFLICT (account_id) DO UPDATE SET backfill = excluded.backfill",
    )?
    .execute(params![account.0, backfill_json(state)?])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Labels
// ---------------------------------------------------------------------------

/// Gmail's conventional sidebar order for system labels.
const SYSTEM_ORDER: &[&str] = &[
    system_labels::INBOX,
    system_labels::STARRED,
    system_labels::SENT,
    system_labels::DRAFT,
    system_labels::IMPORTANT,
    system_labels::SPAM,
    system_labels::TRASH,
    system_labels::CATEGORY_PERSONAL,
    system_labels::CATEGORY_SOCIAL,
    system_labels::CATEGORY_PROMOTIONS,
    system_labels::CATEGORY_UPDATES,
    system_labels::CATEGORY_FORUMS,
];

/// Ids of the account's `[Romail/Snoozed, Romail/Muted]` labels, found by
/// name among its user labels (the same rule as `ReservedLabel::find_in`).
pub(crate) fn reserved_label_ids(conn: &Connection, account: AccountId) -> R<[Option<LabelId>; 2]> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, name FROM labels WHERE account_id = ?1 AND kind = 1 AND name LIKE 'Romail/%'",
    )?;
    let mut rows = stmt.query([account.0])?;
    let mut out = [None, None];
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        let slot = match ReservedLabel::from_name(&name) {
            Some(ReservedLabel::Snoozed) => 0,
            Some(ReservedLabel::Muted) => 1,
            None => continue,
        };
        if out[slot].is_none() {
            out[slot] = Some(LabelId(row.get(0)?));
        }
    }
    Ok(out)
}

/// The label a reserved view shows in each account of the scope.
pub(crate) fn reserved_pairs(
    conn: &Connection,
    scope: Option<AccountId>,
    which: ReservedLabel,
) -> R<Vec<(AccountId, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, id, name FROM labels
         WHERE (?1 IS NULL OR account_id = ?1) AND kind = 1 AND name LIKE 'Romail/%'
         ORDER BY account_id, id",
    )?;
    let mut rows = stmt.query([scope.map(|a| a.0)])?;
    let mut out: Vec<(AccountId, String)> = Vec::new();
    while let Some(row) = rows.next()? {
        let account = AccountId(row.get(0)?);
        let name: String = row.get(2)?;
        if ReservedLabel::from_name(&name) == Some(which)
            && !out.iter().any(|(seen, _)| *seen == account)
        {
            out.push((account, row.get(1)?));
        }
    }
    Ok(out)
}

fn kind_code(kind: LabelKind) -> i64 {
    match kind {
        LabelKind::System => 0,
        LabelKind::User => 1,
    }
}

pub(crate) fn pair_to_color(
    background: Option<String>,
    text: Option<String>,
) -> Option<LabelColor> {
    match (background, text) {
        (Some(background), Some(text)) => Some(LabelColor { background, text }),
        _ => None,
    }
}

fn row_to_label(account: AccountId, r: &Row<'_>) -> rusqlite::Result<Label> {
    let background: Option<String> = r.get(3)?;
    let text: Option<String> = r.get(4)?;
    Ok(Label {
        account_id: account,
        id: LabelId(r.get(0)?),
        name: r.get(1)?,
        kind: if r.get::<_, i64>(2)? == 0 {
            LabelKind::System
        } else {
            LabelKind::User
        },
        color: pair_to_color(background, text),
        show_in_sidebar: r.get(5)?,
        threads_total: r.get::<_, i64>(6)?.max(0) as u32,
        threads_unread: r.get::<_, i64>(7)?.max(0) as u32,
        local: LabelPrefs {
            color_override: pair_to_color(r.get(8)?, r.get(9)?),
            notify: r.get::<_, Option<i64>>(10)?.map(notify_from_code),
        },
    })
}

const LABEL_SELECT: &str = "SELECT l.id, l.name, l.kind, l.color_bg, l.color_text, \
     l.show_in_sidebar, COALESCE(c.total, 0), COALESCE(c.unread, 0), \
     l.override_bg, l.override_text, l.notify \
     FROM labels l LEFT JOIN label_counts c \
       ON c.account_id = l.account_id AND c.label_id = l.id \
     WHERE l.account_id = ?1";

pub(crate) fn list_labels(conn: &Connection, account: AccountId) -> R<Vec<Label>> {
    let mut stmt = conn.prepare_cached(LABEL_SELECT)?;
    let rows = stmt.query_map([account.0], |r| row_to_label(account, r))?;
    let mut labels = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    labels.sort_by_cached_key(|l| {
        let system_rank = SYSTEM_ORDER
            .iter()
            .position(|id| *id == l.id.as_str())
            .unwrap_or(SYSTEM_ORDER.len());
        match l.kind {
            LabelKind::System => (0, system_rank, l.id.0.to_lowercase(), String::new()),
            LabelKind::User => (1, 0, l.name.to_lowercase(), l.id.0.clone()),
        }
    });
    Ok(labels)
}

pub(crate) fn get_label(conn: &Connection, account: AccountId, id: &LabelId) -> R<Option<Label>> {
    let found = conn
        .prepare_cached(&format!("{LABEL_SELECT} AND l.id = ?2"))?
        .query_row(params![account.0, id.as_str()], |r| {
            row_to_label(account, r)
        })
        .optional()?;
    if found.is_some() || id.as_str() != system_labels::ALL_MAIL {
        return Ok(found);
    }
    // The synthetic "All Mail" label is not a Gmail label, so it has no row;
    // answer with its maintained counts.
    let (total, unread): (i64, i64) = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(total), 0), COALESCE(SUM(unread), 0) FROM label_counts
             WHERE account_id = ?1 AND label_id = ?2",
        )?
        .query_row(params![account.0, id.as_str()], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    Ok(Some(Label {
        account_id: account,
        id: id.clone(),
        name: "All Mail".to_owned(),
        kind: LabelKind::System,
        color: None,
        show_in_sidebar: true,
        threads_total: total.max(0) as u32,
        threads_unread: unread.max(0) as u32,
        local: LabelPrefs::default(),
    }))
}

pub(crate) fn upsert_label(conn: &Connection, account: AccountId, label: &RemoteLabel) -> R<()> {
    conn.prepare_cached(
        "INSERT INTO labels (account_id, id, name, kind, color_bg, color_text, show_in_sidebar)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (account_id, id) DO UPDATE SET
             name = excluded.name, kind = excluded.kind, color_bg = excluded.color_bg,
             color_text = excluded.color_text, show_in_sidebar = excluded.show_in_sidebar",
    )?
    .execute(params![
        account.0,
        label.id.as_str(),
        label.name,
        kind_code(label.kind),
        label.color.as_ref().map(|c| c.background.as_str()),
        label.color.as_ref().map(|c| c.text.as_str()),
        label.show_in_sidebar,
    ])?;
    Ok(())
}

/// The `labels` columns a sync or a label edit writes (everything but the
/// local preferences).
fn label_row(conn: &Connection, account: AccountId, id: &str) -> R<Option<RemoteLabel>> {
    Ok(conn
        .prepare_cached(
            "SELECT id, name, kind, color_bg, color_text, show_in_sidebar FROM labels
             WHERE account_id = ?1 AND id = ?2",
        )?
        .query_row(params![account.0, id], row_to_remote_label)
        .optional()?)
}

fn row_to_remote_label(r: &Row<'_>) -> rusqlite::Result<RemoteLabel> {
    Ok(RemoteLabel {
        id: LabelId(r.get(0)?),
        name: r.get(1)?,
        kind: if r.get::<_, i64>(2)? == 0 {
            LabelKind::System
        } else {
            LabelKind::User
        },
        color: pair_to_color(r.get(3)?, r.get(4)?),
        show_in_sidebar: r.get(5)?,
    })
}

/// Pending (not failed) label-definition edits of the account, oldest first.
fn pending_label_edits(conn: &Connection, account: AccountId) -> R<Vec<Mutation>> {
    let mut stmt = conn.prepare_cached(
        "SELECT mutation FROM outbox WHERE account_id = ?1 AND state = 0 ORDER BY id",
    )?;
    let rows = stmt.query_map([account.0], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for json in rows {
        if let Ok(mutation) = serde_json::from_str::<Mutation>(&json?)
            && mutation.is_label_edit()
        {
            out.push(mutation);
        }
    }
    Ok(out)
}

fn drop_label_row(conn: &Connection, account: AccountId, id: &str) -> R<bool> {
    conn.prepare_cached("DELETE FROM shared_label_links WHERE account_id = ?1 AND label_id = ?2")?
        .execute(params![account.0, id])?;
    Ok(conn
        .prepare_cached("DELETE FROM labels WHERE account_id = ?1 AND id = ?2")?
        .execute(params![account.0, id])?
        > 0)
}

pub(crate) fn replace_labels(
    conn: &Connection,
    account: AccountId,
    labels: &[RemoteLabel],
) -> R<bool> {
    // What the label set should be: the server's, with the local effects of
    // edits that have not reached the server yet re-applied on top.
    let mut wanted: BTreeMap<LabelId, RemoteLabel> =
        labels.iter().map(|l| (l.id.clone(), l.clone())).collect();
    for edit in pending_label_edits(conn, account)? {
        match edit {
            Mutation::UpdateLabel { label_id, spec } => {
                if let Some(label) = wanted.get_mut(&label_id) {
                    label.name = spec.name;
                    label.color = spec.color;
                    label.show_in_sidebar = spec.show_in_sidebar;
                }
            }
            Mutation::DeleteLabel { label_id } => {
                wanted.remove(&label_id);
            }
            // A queued creation lives under its `local:` id, kept below.
            _ => {}
        }
    }

    let existing: BTreeMap<LabelId, RemoteLabel> = {
        let mut stmt = conn.prepare_cached(
            "SELECT id, name, kind, color_bg, color_text, show_in_sidebar FROM labels
             WHERE account_id = ?1",
        )?;
        let rows = stmt.query_map([account.0], row_to_remote_label)?;
        rows.map(|r| r.map(|l| (l.id.clone(), l)))
            .collect::<rusqlite::Result<_>>()?
    };
    let mut changed = false;
    for (id, label) in &wanted {
        if existing.get(id) != Some(label) {
            upsert_label(conn, account, label)?;
            changed = true;
        }
    }
    for id in existing.keys() {
        if !wanted.contains_key(id) && !id.is_local() {
            drop_label_row(conn, account, id.as_str())?;
            changed = true;
        }
    }
    Ok(changed)
}

pub(crate) fn set_label_prefs(
    conn: &Connection,
    account: AccountId,
    id: &LabelId,
    prefs: &LabelPrefs,
) -> R<()> {
    let color = checked_label_color("label colour", prefs.color_override.as_ref())?;
    let changed = conn
        .prepare_cached(
            "UPDATE labels SET override_bg = ?3, override_text = ?4, notify = ?5
             WHERE account_id = ?1 AND id = ?2",
        )?
        .execute(params![
            account.0,
            id.as_str(),
            color.as_ref().map(|c| c.background.as_str()),
            color.as_ref().map(|c| c.text.as_str()),
            prefs.notify.map(notify_code),
        ])?;
    if changed == 0 {
        return Err(Error::not_found(format!("label {id}")).into());
    }
    Ok(())
}

/// `(rowid, thread_id, label_ids, flags)` of the messages carrying `id`.
fn label_carriers(
    conn: &Connection,
    account: AccountId,
    id: &LabelId,
) -> R<Vec<(i64, String, String, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT rowid, thread_id, label_ids, flags FROM messages
         WHERE account_id = ?1 AND instr(label_ids, ?2) > 0",
    )?;
    let rows = stmt.query_map(params![account.0, label_needle(id.as_str())], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn write_message_labels(
    conn: &Connection,
    rowid: i64,
    labels: &[LabelId],
    old_flags: i64,
) -> R<()> {
    conn.prepare_cached("UPDATE messages SET label_ids = ?2, flags = ?3 WHERE rowid = ?1")?
        .execute(params![
            rowid,
            to_json(labels),
            label_flags(labels) | (old_flags & flags::ATTACHMENT)
        ])?;
    Ok(())
}

pub(crate) fn delete_label(conn: &Connection, account: AccountId, id: &LabelId) -> R<ChangeSet> {
    drop_label_row(conn, account, id.as_str())?;
    let mut tracker = Tracker::new(account);
    for (rowid, thread, labels, old_flags) in label_carriers(conn, account, id)? {
        let mut labels: Vec<LabelId> = from_json(&labels);
        let before = labels.len();
        labels.retain(|l| l != id);
        if labels.len() == before {
            continue;
        }
        write_message_labels(conn, rowid, &labels, old_flags)?;
        tracker.touch(&thread);
    }
    let mut changes = tracker.finish(conn)?;
    if !changes.labels_changed.contains(id) {
        changes.labels_changed.push(id.clone());
    }
    Ok(changes)
}

pub(crate) fn rebind_label(
    conn: &Connection,
    account: AccountId,
    local_id: &LabelId,
    remote_id: &LabelId,
) -> R<ChangeSet> {
    if local_id == remote_id {
        return Ok(ChangeSet::empty(account));
    }
    let mut touched_anything = false;

    // The label row. If the sync already created the remote row, the two
    // merge: Gmail's fields come from the remote row, preferences from the
    // local one where it has any.
    let local_row = conn
        .prepare_cached(
            "SELECT override_bg, override_text, notify FROM labels
             WHERE account_id = ?1 AND id = ?2",
        )?
        .query_row(params![account.0, local_id.as_str()], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })
        .optional()?;
    if let Some((override_bg, override_text, notify)) = local_row {
        touched_anything = true;
        if label_row(conn, account, remote_id.as_str())?.is_some() {
            conn.prepare_cached(
                "UPDATE labels SET
                     override_bg = CASE WHEN ?3 IS NOT NULL AND ?4 IS NOT NULL THEN ?3 ELSE override_bg END,
                     override_text = CASE WHEN ?3 IS NOT NULL AND ?4 IS NOT NULL THEN ?4 ELSE override_text END,
                     notify = COALESCE(?5, notify)
                 WHERE account_id = ?1 AND id = ?2",
            )?
            .execute(params![
                account.0,
                remote_id.as_str(),
                override_bg,
                override_text,
                notify
            ])?;
            conn.prepare_cached("DELETE FROM labels WHERE account_id = ?1 AND id = ?2")?
                .execute(params![account.0, local_id.as_str()])?;
        } else {
            conn.prepare_cached("UPDATE labels SET id = ?3 WHERE account_id = ?1 AND id = ?2")?
                .execute(params![account.0, local_id.as_str(), remote_id.as_str()])?;
        }
    }

    // Shared-label links. A label belongs to at most one shared label: if the
    // remote id is already linked, that link stands and the local one goes.
    let remote_linked: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM shared_label_links WHERE account_id = ?1 AND label_id = ?2)",
        )?
        .query_row(params![account.0, remote_id.as_str()], |r| r.get(0))?;
    let relinked = if remote_linked {
        conn.prepare_cached(
            "DELETE FROM shared_label_links WHERE account_id = ?1 AND label_id = ?2",
        )?
        .execute(params![account.0, local_id.as_str()])?
    } else {
        conn.prepare_cached(
            "UPDATE shared_label_links SET label_id = ?3 WHERE account_id = ?1 AND label_id = ?2",
        )?
        .execute(params![account.0, local_id.as_str(), remote_id.as_str()])?
    };
    touched_anything |= relinked > 0;

    // Messages; thread membership and counts follow through the tracker.
    let mut tracker = Tracker::new(account);
    for (rowid, thread, labels, old_flags) in label_carriers(conn, account, local_id)? {
        let old: Vec<LabelId> = from_json(&labels);
        let mut new: Vec<LabelId> = Vec::with_capacity(old.len());
        for label in &old {
            let label = if label == local_id { remote_id } else { label };
            if !new.contains(label) {
                new.push(label.clone());
            }
        }
        if new != old {
            write_message_labels(conn, rowid, &new, old_flags)?;
            tracker.touch(&thread);
        }
    }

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
        if mutation.rebind_label(local_id, remote_id) {
            conn.prepare_cached("UPDATE outbox SET mutation = ?2 WHERE id = ?1")?
                .execute(params![id, to_json(&mutation)])?;
            touched_anything = true;
        }
    }

    let mut changes = tracker.finish(conn)?;
    if touched_anything || !changes.is_empty() {
        for id in [local_id, remote_id] {
            if !changes.labels_changed.contains(id) {
                changes.labels_changed.push(id.clone());
            }
        }
    }
    Ok(changes)
}

/// The local effect of a label-definition mutation (`Mutation::CreateLabel`,
/// `UpdateLabel`, `DeleteLabel`); `None` for every other mutation.
pub(crate) fn apply_label_edit(
    conn: &Connection,
    account: AccountId,
    mutation: &Mutation,
) -> R<Option<ChangeSet>> {
    let write_spec = |id: &LabelId, spec: &LabelSpec, kind: LabelKind| -> R<()> {
        upsert_label(
            conn,
            account,
            &RemoteLabel {
                id: id.clone(),
                name: spec.name.clone(),
                kind,
                color: spec.color.clone(),
                show_in_sidebar: spec.show_in_sidebar,
            },
        )
    };
    let only = |id: &LabelId| {
        let mut changes = ChangeSet::empty(account);
        changes.labels_changed.push(id.clone());
        changes
    };
    Ok(Some(match mutation {
        Mutation::CreateLabel { label_id, spec } => {
            if label_row(conn, account, label_id.as_str())?.is_some() {
                return Err(Error::Invalid(format!("label {label_id} already exists")).into());
            }
            write_spec(label_id, spec, LabelKind::User)?;
            only(label_id)
        }
        Mutation::UpdateLabel { label_id, spec } => {
            let Some(row) = label_row(conn, account, label_id.as_str())? else {
                return Err(Error::not_found(format!("label {label_id}")).into());
            };
            write_spec(label_id, spec, row.kind)?;
            only(label_id)
        }
        Mutation::DeleteLabel { label_id } => delete_label(conn, account, label_id)?,
        _ => return Ok(None),
    }))
}
