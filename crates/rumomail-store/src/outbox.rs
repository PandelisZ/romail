//! The outbox of pending mutations, local drafts and the contact table.

use rumomail_core::Error;
use rumomail_core::ids::{AccountId, DraftId, MutationId};
use rumomail_core::model::{Address, Draft};
use rumomail_core::mutation::{
    FailureKind, Mutation, MutationKind, MutationState, PendingMutation,
};
use rumomail_core::query::AccountScope;
use rumomail_core::store::LocalMutationResult;
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::codec::to_json;
use crate::db::R;
use crate::write::{Tracker, apply_mutation_effect};

// ---------------------------------------------------------------------------
// Outbox
// ---------------------------------------------------------------------------

const OUTBOX_COLS: &str =
    "id, account_id, mutation, state, created_at, attempts, next_attempt_at, last_error, failure";

fn row_to_pending(r: &Row<'_>) -> rusqlite::Result<Option<PendingMutation>> {
    let json: String = r.get(2)?;
    // An entry written by a newer build that this one cannot read is
    // skipped rather than failing the whole queue.
    let Ok(mutation) = serde_json::from_str::<Mutation>(&json) else {
        return Ok(None);
    };
    Ok(Some(PendingMutation {
        id: MutationId(r.get(0)?),
        account_id: AccountId(r.get(1)?),
        mutation,
        state: if r.get::<_, i64>(3)? == 0 {
            MutationState::Pending
        } else {
            MutationState::Failed
        },
        created_at: Timestamp(r.get(4)?),
        attempts: r.get::<_, i64>(5)?.max(0) as u32,
        next_attempt_at: Timestamp(r.get(6)?),
        last_error: r.get(7)?,
        failure: r
            .get::<_, Option<String>>(8)?
            .and_then(|text| serde_json::from_value(serde_json::Value::String(text)).ok()),
    }))
}

fn collect_pending(
    rows: impl Iterator<Item = rusqlite::Result<Option<PendingMutation>>>,
) -> R<Vec<PendingMutation>> {
    let mut out = Vec::new();
    for row in rows {
        if let Some(entry) = row? {
            out.push(entry);
        }
    }
    Ok(out)
}

pub(crate) fn apply_local_mutation(
    conn: &Connection,
    account: AccountId,
    mutation: &Mutation,
    next_attempt_at: Timestamp,
) -> R<LocalMutationResult> {
    let now = Timestamp::now();
    // Mutations that write rows of their own: checked first so a missing
    // account is reported as such rather than as a foreign-key failure.
    let writes_rows = !matches!(mutation.kind(), MutationKind::Labels | MutationKind::Trash)
        && mutation.draft_id().is_none();
    if writes_rows && crate::accounts::get_account(conn, account)?.is_none() {
        return Err(Error::not_found(format!("account {account}")).into());
    }
    let changes = if mutation.is_label_edit() {
        crate::accounts::apply_label_edit(conn, account, mutation)?
            .unwrap_or_else(|| rumomail_core::store::ChangeSet::empty(account))
    } else if crate::rules::apply_rule_edit(conn, account, mutation)? {
        // Filters and the vacation responder are not mail: no thread or
        // label changes to report.
        rumomail_core::store::ChangeSet::empty(account)
    } else {
        let mut tracker = Tracker::new(account);
        crate::local::apply_snooze_effect(conn, &mut tracker, account, mutation, now)?;
        apply_mutation_effect(conn, &mut tracker, mutation)?;
        tracker.finish(conn)?
    };
    conn.prepare_cached(
        "INSERT INTO outbox (account_id, mutation, state, created_at, next_attempt_at)
         VALUES (?1, ?2, 0, ?3, ?4)",
    )?
    .execute(params![
        account.0,
        to_json(mutation),
        now.0,
        next_attempt_at.0
    ])
    .map_err(|e| match e {
        // The only constraint an outbox insert can violate is the account
        // foreign key.
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            crate::db::StoreError::Core(Error::not_found(format!("account {account}")))
        }
        other => other.into(),
    })?;
    Ok(LocalMutationResult {
        mutation_id: MutationId(conn.last_insert_rowid()),
        changes,
    })
}

pub(crate) fn due_mutations(
    conn: &Connection,
    account: AccountId,
    now: Timestamp,
    limit: u32,
) -> R<Vec<PendingMutation>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {OUTBOX_COLS} FROM outbox
         WHERE account_id = ?1 AND state = 0 AND next_attempt_at <= ?2
         ORDER BY id LIMIT ?3"
    ))?;
    let rows = stmt.query_map(params![account.0, now.0, i64::from(limit)], row_to_pending)?;
    collect_pending(rows)
}

pub(crate) fn list_mutations(conn: &Connection, scope: AccountScope) -> R<Vec<PendingMutation>> {
    let account = match scope {
        AccountScope::All => None,
        AccountScope::One(id) => Some(id.0),
    };
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {OUTBOX_COLS} FROM outbox WHERE ?1 IS NULL OR account_id = ?1 ORDER BY id"
    ))?;
    let rows = stmt.query_map([account], row_to_pending)?;
    collect_pending(rows)
}

pub(crate) fn get_mutation(conn: &Connection, id: MutationId) -> R<Option<PendingMutation>> {
    Ok(conn
        .prepare_cached(&format!("SELECT {OUTBOX_COLS} FROM outbox WHERE id = ?1"))?
        .query_row([id.0], row_to_pending)
        .optional()?
        .flatten())
}

pub(crate) fn complete_mutation(conn: &Connection, id: MutationId) -> R<bool> {
    Ok(conn
        .prepare_cached("DELETE FROM outbox WHERE id = ?1")?
        .execute([id.0])?
        > 0)
}

pub(crate) fn retry_mutation(
    conn: &Connection,
    id: MutationId,
    error: &str,
    next_attempt_at: Timestamp,
) -> R<()> {
    conn.prepare_cached(
        "UPDATE outbox SET attempts = attempts + 1, last_error = ?2, next_attempt_at = ?3
         WHERE id = ?1",
    )?
    .execute(params![id.0, error, next_attempt_at.0])?;
    Ok(())
}

pub(crate) fn fail_mutation(conn: &Connection, id: MutationId, error: &str) -> R<()> {
    fail_mutation_as(conn, id, error, None)
}

/// Mark failed, recording the failure class (`None` = unknown).
pub(crate) fn fail_mutation_as(
    conn: &Connection,
    id: MutationId,
    error: &str,
    kind: Option<FailureKind>,
) -> R<()> {
    let kind = kind.and_then(|k| match serde_json::to_value(k) {
        Ok(serde_json::Value::String(text)) => Some(text),
        _ => None,
    });
    conn.prepare_cached(
        "UPDATE outbox SET state = 1, attempts = attempts + 1, last_error = ?2, failure = ?3
         WHERE id = ?1",
    )?
    .execute(params![id.0, error, kind])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Drafts
// ---------------------------------------------------------------------------

pub(crate) fn save_draft(conn: &Connection, draft: &Draft) -> R<()> {
    conn.prepare_cached(
        "INSERT INTO drafts (account_id, id, json, updated_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (account_id, id) DO UPDATE SET
             json = excluded.json, updated_at = excluded.updated_at",
    )?
    .execute(params![
        draft.account_id.0,
        draft.id.as_str(),
        to_json(draft),
        draft.updated_at.0
    ])
    .map_err(|e| match e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            crate::db::StoreError::Core(Error::not_found(format!("account {}", draft.account_id)))
        }
        other => other.into(),
    })?;
    Ok(())
}

fn parse_draft(json: &str) -> R<Draft> {
    serde_json::from_str(json)
        .map_err(|e| Error::Storage(format!("stored draft is unreadable: {e}")).into())
}

pub(crate) fn get_draft(conn: &Connection, account: AccountId, id: &DraftId) -> R<Option<Draft>> {
    let json: Option<String> = conn
        .prepare_cached("SELECT json FROM drafts WHERE account_id = ?1 AND id = ?2")?
        .query_row(params![account.0, id.as_str()], |r| r.get(0))
        .optional()?;
    json.as_deref().map(parse_draft).transpose()
}

pub(crate) fn list_drafts(conn: &Connection, scope: AccountScope) -> R<Vec<Draft>> {
    let account = match scope {
        AccountScope::All => None,
        AccountScope::One(id) => Some(id.0),
    };
    let mut stmt = conn.prepare_cached(
        "SELECT json FROM drafts WHERE ?1 IS NULL OR account_id = ?1
         ORDER BY updated_at DESC, account_id, id",
    )?;
    let rows = stmt.query_map([account], |r| r.get::<_, String>(0))?;
    let mut drafts = Vec::new();
    for json in rows {
        // One unreadable draft must not hide the others.
        if let Ok(draft) = parse_draft(&json?) {
            drafts.push(draft);
        }
    }
    Ok(drafts)
}

pub(crate) fn delete_draft(conn: &Connection, account: AccountId, id: &DraftId) -> R<bool> {
    Ok(conn
        .prepare_cached("DELETE FROM drafts WHERE account_id = ?1 AND id = ?2")?
        .execute(params![account.0, id.as_str()])?
        > 0)
}

pub(crate) fn rebind_draft(
    conn: &Connection,
    account: AccountId,
    local_id: &DraftId,
    remote_id: &DraftId,
) -> R<()> {
    if local_id == remote_id {
        return Ok(());
    }
    if let Some(mut draft) = get_draft(conn, account, local_id)? {
        draft.id = remote_id.clone();
        delete_draft(conn, account, local_id)?;
        save_draft(conn, &draft)?;
    }
    // Outbox entries (pending and failed) that still name the local id.
    let entries: Vec<(i64, String)> = {
        let mut stmt = conn
            .prepare_cached("SELECT id, mutation FROM outbox WHERE account_id = ?1 ORDER BY id")?;
        let rows = stmt.query_map([account.0], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, json) in entries {
        let Ok(mutation) = serde_json::from_str::<Mutation>(&json) else {
            continue;
        };
        let rebound = match mutation {
            Mutation::SaveDraft { draft_id } if &draft_id == local_id => Mutation::SaveDraft {
                draft_id: remote_id.clone(),
            },
            Mutation::DeleteDraft { draft_id } if &draft_id == local_id => Mutation::DeleteDraft {
                draft_id: remote_id.clone(),
            },
            Mutation::SendDraft {
                draft_id,
                not_before,
            } if &draft_id == local_id => Mutation::SendDraft {
                draft_id: remote_id.clone(),
                not_before,
            },
            Mutation::SendScheduled { draft_id, send_at } if &draft_id == local_id => {
                Mutation::SendScheduled {
                    draft_id: remote_id.clone(),
                    send_at,
                }
            }
            _ => continue,
        };
        conn.prepare_cached("UPDATE outbox SET mutation = ?2 WHERE id = ?1")?
            .execute(params![id, to_json(&rebound)])?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Contacts
// ---------------------------------------------------------------------------

pub(crate) fn escape_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Whether `haystack` contains a word that starts with `prefix` (both
/// lower-case). Words are runs of letters and digits.
pub(crate) fn has_word_with_prefix(haystack: &str, prefix: &str) -> bool {
    let mut search_from = 0;
    while let Some(found) = haystack[search_from..].find(prefix) {
        let at = search_from + found;
        let at_word_start = haystack[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        if at_word_start {
            return true;
        }
        search_from = at + haystack[at..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// **(A25)** Addresses that send mail nobody answers: no-reply,
/// notification and bounce senders, by their local part.
pub(crate) fn is_automated_address(email: &str) -> bool {
    let local = email
        .rsplit_once('@')
        .map_or(email, |(local, _)| local)
        .to_ascii_lowercase();
    // `no-reply`, `noreply`, `no_reply`, `do-not-reply`, `donotreply`, and
    // the same with a suffix (`noreply-12`, `no-reply+abc`).
    let squashed: String = local
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    [
        "noreply",
        "donotreply",
        "mailerdaemon",
        "notifications",
        "notification",
    ]
    .iter()
    .any(|word| squashed.starts_with(word))
        || local == "postmaster"
        || local.starts_with("bounce")
}

pub(crate) fn suggest_contacts(
    conn: &Connection,
    scope: AccountScope,
    prefix: &str,
    limit: u32,
) -> R<Vec<Address>> {
    let prefix = prefix.trim().to_lowercase();
    if !prefix.is_empty() && !prefix.chars().any(char::is_alphanumeric) {
        // Punctuation alone is not the start of any word.
        return Ok(Vec::new());
    }
    let account = match scope {
        AccountScope::All => None,
        AccountScope::One(id) => Some(id.0),
    };
    // One row per address (merged across accounts in the unified scope),
    // best first: people the user wrote to, then frequency, then recency.
    // CRM: addresses the user hid are left out (per address: a hidden
    // alias does not hide the person's other addresses), and the user's
    // display name for the person finds them too. The name offered stays
    // the one seen in mail: an accepted suggestion becomes a recipient
    // chip, which goes into the headers of the message, and what the user
    // calls someone privately must never be sent.
    let mut stmt = conn.prepare_cached(
        "SELECT email,
                (SELECT c2.name FROM contacts c2
                  WHERE c2.email = c.email AND c2.name IS NOT NULL
                    AND (?1 IS NULL OR c2.account_id = ?1)
                  ORDER BY c2.last_seen DESC LIMIT 1),
                SUM(sent_count) AS sent, SUM(received_count) AS received,
                MAX(last_seen) AS seen,
                (SELECT m.display_name FROM contact_meta m
                  WHERE m.email = COALESCE(
                    (SELECT a.email FROM contact_aliases a WHERE a.alias = lower(c.email)),
                    lower(c.email)))
         FROM contacts c
         WHERE (?1 IS NULL OR account_id = ?1)
           AND lower(email) NOT IN (SELECT email FROM contact_hidden)
           AND (?2 = '' OR email LIKE ?3 ESCAPE '\\' OR name LIKE ?3 ESCAPE '\\'
                OR COALESCE(
                     (SELECT a.email FROM contact_aliases a WHERE a.alias = lower(c.email)),
                     lower(c.email))
                   IN (SELECT m.email FROM contact_meta m
                        WHERE m.display_name LIKE ?3 ESCAPE '\\'))
         GROUP BY email
         ORDER BY (sent > 0) DESC, sent DESC, received DESC, seen DESC, email",
    )?;
    // SQLite's LIKE only folds ASCII case, so it pre-filters ASCII prefixes
    // only; the word-boundary check below is the real test either way.
    let sql_prefix = if prefix.is_ascii() {
        prefix.as_str()
    } else {
        ""
    };
    let pattern = format!("%{}%", escape_like(sql_prefix));
    let mut rows = stmt.query(params![account, sql_prefix, pattern])?;
    let mut out = Vec::new();
    while out.len() < limit as usize {
        let Some(row) = rows.next()? else { break };
        let email: String = row.get(0)?;
        let name: Option<String> = row.get(1)?;
        let sent: i64 = row.get(2)?;
        let crm_name: Option<String> = row.get(5)?;
        // A25: robots are suggested only once the user has written to them.
        if sent == 0 && is_automated_address(&email) {
            continue;
        }
        let matches = prefix.is_empty()
            || has_word_with_prefix(&email.to_lowercase(), &prefix)
            || name
                .as_deref()
                .is_some_and(|n| has_word_with_prefix(&n.to_lowercase(), &prefix))
            || crm_name
                .as_deref()
                .is_some_and(|n| has_word_with_prefix(&n.to_lowercase(), &prefix));
        if matches {
            out.push(Address { name, email });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_prefix_matching() {
        assert!(has_word_with_prefix("ada lovelace", "lov"));
        assert!(has_word_with_prefix("ada.lovelace@example.com", "exam"));
        assert!(has_word_with_prefix("ada", "ada"));
        assert!(!has_word_with_prefix("ada lovelace", "ovel"));
        assert!(!has_word_with_prefix("ada", "adam"));
        assert!(has_word_with_prefix("aada ada", "ada"));
        assert!(has_word_with_prefix("émile zola", "zo"));
        assert_eq!(escape_like("50%_off\\"), "50\\%\\_off\\\\");
    }

    #[test]
    fn automated_addresses_are_recognised() {
        for robot in [
            "no-reply@github.com",
            "noreply@x.io",
            "No_Reply@bank.example",
            "do-not-reply@shop.example",
            "donotreply+abc@x.example",
            "notifications@github.com",
            "notification@slack.example",
            "MAILER-DAEMON@mx.example",
            "postmaster@example.com",
            "bounces+123@mail.example",
        ] {
            assert!(is_automated_address(robot), "{robot}");
        }
        for person in [
            "nora@example.com",
            "ada@example.com",
            "notes@example.com",
            "reply@example.com",
        ] {
            assert!(!is_automated_address(person), "{person}");
        }
    }
}
