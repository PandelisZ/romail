//! The MCP audit trail (Settings > MCP > Activity). Entries carry no
//! message content; they are written by the MCP server and outlive accounts.

use rumomail_core::ids::AccountId;
use rumomail_core::mcp::{AuditOutcome, McpAuditEntry};
use rumomail_core::time::Timestamp;
use rusqlite::{Connection, params};

use crate::db::R;

/// The serde name of the outcome (`snake_case`), so the column reads the
/// same as the JSON the MCP server emits.
fn outcome_name(outcome: AuditOutcome) -> String {
    match serde_json::to_value(outcome) {
        Ok(serde_json::Value::String(name)) => name,
        _ => "error".to_owned(),
    }
}

/// An outcome written by a newer build reads as `Error` rather than hiding
/// the entry.
fn outcome_from_name(name: String) -> AuditOutcome {
    serde_json::from_value(serde_json::Value::String(name)).unwrap_or(AuditOutcome::Error)
}

pub(crate) fn append(conn: &Connection, entry: &McpAuditEntry) -> R<i64> {
    conn.prepare_cached(
        "INSERT INTO mcp_audit (at, tool, client, account_id, outcome, summary, duration_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        entry.at.0,
        entry.tool,
        entry.client,
        entry.account_id.map(|a| a.0),
        outcome_name(entry.outcome),
        entry.summary,
        i64::from(entry.duration_ms),
    ])?;
    Ok(conn.last_insert_rowid())
}

pub(crate) fn list(conn: &Connection, before: Option<i64>, limit: u32) -> R<Vec<McpAuditEntry>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, at, tool, client, account_id, outcome, summary, duration_ms
         FROM mcp_audit WHERE ?1 IS NULL OR id < ?1 ORDER BY id DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![before, i64::from(limit.clamp(1, 500))], |r| {
        Ok(McpAuditEntry {
            id: r.get(0)?,
            at: Timestamp(r.get(1)?),
            tool: r.get(2)?,
            client: r.get(3)?,
            account_id: r.get::<_, Option<i64>>(4)?.map(AccountId),
            outcome: outcome_from_name(r.get(5)?),
            summary: r.get(6)?,
            duration_ms: r.get::<_, i64>(7)?.clamp(0, i64::from(u32::MAX)) as u32,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn prune(conn: &Connection, keep: u32) -> R<u64> {
    let deleted = conn
        .prepare_cached(
            "DELETE FROM mcp_audit WHERE id NOT IN
                 (SELECT id FROM mcp_audit ORDER BY id DESC LIMIT ?1)",
        )?
        .execute([i64::from(keep)])?;
    Ok(deleted as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_round_trip_by_their_serde_names() {
        for outcome in [
            AuditOutcome::Ok,
            AuditOutcome::Error,
            AuditOutcome::InvalidArguments,
            AuditOutcome::Unauthorized,
            AuditOutcome::ForbiddenOrigin,
            AuditOutcome::ReadOnly,
            AuditOutcome::PolicyDenied,
            AuditOutcome::ConfirmationPending,
            AuditOutcome::ConfirmationDenied,
            AuditOutcome::RateLimited,
        ] {
            assert_eq!(outcome_from_name(outcome_name(outcome)), outcome);
        }
        assert_eq!(
            outcome_name(AuditOutcome::ConfirmationPending),
            "confirmation_pending"
        );
        assert_eq!(
            outcome_from_name("from_the_future".into()),
            AuditOutcome::Error
        );
    }
}
