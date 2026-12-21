//! [`SqliteCanvasStore`]: the canvas engine's own database
//! (`canvas/canvas.db`, schema [`super::SCHEMA_V1`]).
//!
//! * One connection behind a mutex. The canvas writes little (a streamed
//!   batch is one transaction touching the changed rows only) and never
//!   shares the mail store's writer.
//! * Blocks are stored one row each with **gapped integer positions**
//!   (multiples of [`GAP`]). [`SqliteCanvasStore::save`] diffs the document
//!   against the stored rows: blocks that keep their relative order keep
//!   their position, a block inserted between two others takes a position
//!   in the gap, and only when a gap is exhausted is the whole document
//!   renumbered. A streamed append therefore writes one `blocks` row plus
//!   the `docs` row.
//! * A row whose JSON no longer parses (a newer RumoMail wrote it, or the file
//!   was damaged) is skipped with a warning instead of failing the document.

use super::{CanvasStore, SCHEMA_V1};
use crate::actions::{ActionId, ActionRecord, StoredAction};
use crate::doc::{BlockNode, CanvasDoc, DocId, DocKind, LocalDay};
use crate::engine::{DocSummary, RunId, RunInfo, RunKind, RunState};
use parking_lot::Mutex;
use rumomail_core::time::Timestamp;
use rumomail_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;

/// Distance between neighbouring block positions after a renumber.
pub const GAP: i64 = 1024;

/// Current schema version (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 1;

pub struct SqliteCanvasStore {
    conn: Mutex<Connection>,
}

fn db(e: rusqlite::Error) -> Error {
    Error::Storage(format!("canvas database: {e}"))
}

fn json_err(e: serde_json::Error) -> Error {
    Error::Storage(format!("canvas database: {e}"))
}

impl SqliteCanvasStore {
    /// Open (creating the file and its private parent directory) and
    /// migrate.
    pub fn open(path: &Path) -> Result<SqliteCanvasStore> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::Storage(format!("canvas directory: {e}")))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let conn = Connection::open(path).map_err(db)?;
        Self::init(conn)
    }

    /// A private in-memory database (tests).
    pub fn open_in_memory() -> Result<SqliteCanvasStore> {
        Self::init(Connection::open_in_memory().map_err(db)?)
    }

    fn init(conn: Connection) -> Result<SqliteCanvasStore> {
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(db)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;",
        )
        .map_err(db)?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(db)?;
        if version > SCHEMA_VERSION {
            return Err(Error::Storage(format!(
                "canvas database is version {version}, newer than this RumoMail understands ({SCHEMA_VERSION})"
            )));
        }
        if version < 1 {
            conn.execute_batch(&format!(
                "BEGIN; {SCHEMA_V1} PRAGMA user_version = 1; COMMIT;"
            ))
            .map_err(db)?;
        }
        Ok(SqliteCanvasStore {
            conn: Mutex::new(conn),
        })
    }

    /// Rows in `blocks` for `doc` (tests and diagnostics).
    pub fn block_positions(&self, doc: &DocId) -> Result<Vec<(String, i64)>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached("SELECT id, position FROM blocks WHERE doc_id = ?1 ORDER BY position")
            .map_err(db)?;
        let rows = stmt
            .query_map([doc.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db)?;
        rows.collect::<std::result::Result<_, _>>().map_err(db)
    }
}

fn kind_columns(kind: &DocKind) -> (&'static str, Option<String>) {
    match kind {
        DocKind::Briefing { day } => ("briefing", Some(day.to_string())),
        DocKind::Page => ("page", None),
    }
}

fn kind_from_columns(kind: &str, day: Option<String>) -> Option<DocKind> {
    match (kind, day) {
        ("briefing", Some(day)) => LocalDay::parse(&day).map(|day| DocKind::Briefing { day }),
        ("page", _) => Some(DocKind::Page),
        _ => None,
    }
}

fn state_text(state: RunState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "failed".into())
}

fn state_from_text(text: &str) -> RunState {
    serde_json::from_value(serde_json::Value::String(text.to_owned())).unwrap_or(RunState::Failed)
}

/// New positions for `old` (the stored position of each block in the new
/// order, `None` for new blocks). Keeps every position that still fits the
/// order; returns `None` when a gap is too small (renumber everything).
fn plan_positions(old: &[Option<i64>]) -> Option<Vec<i64>> {
    // Keep a stored position if it is above the last kept one.
    let mut kept = vec![false; old.len()];
    let mut last = i64::MIN;
    for (i, p) in old.iter().enumerate() {
        if let Some(p) = p
            && *p > last
        {
            kept[i] = true;
            last = *p;
        }
    }
    let mut out = vec![0i64; old.len()];
    let mut i = 0;
    let mut lo = 0i64; // position of the previous block (0 = before the first)
    while i < old.len() {
        if kept[i] {
            let p = old[i]?;
            if p <= lo {
                return None;
            }
            out[i] = p;
            lo = p;
            i += 1;
            continue;
        }
        // A run of blocks that need new positions: [i, j).
        let mut j = i;
        while j < old.len() && !kept[j] {
            j += 1;
        }
        let count = (j - i) as i64;
        let hi = if j < old.len() {
            old[j]?
        } else {
            lo.checked_add((count + 1).checked_mul(GAP)?)?
        };
        let room = hi.checked_sub(lo)?;
        if room <= count {
            return None;
        }
        let step = room / (count + 1);
        for (k, slot) in out[i..j].iter_mut().enumerate() {
            *slot = lo + step * (k as i64 + 1);
        }
        lo = out[j - 1];
        i = j;
    }
    Some(out)
}

impl CanvasStore for SqliteCanvasStore {
    fn list_docs(&self, limit: usize) -> Result<Vec<DocSummary>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, kind, day, title, updated_at, generated_at, badge FROM docs \
                 ORDER BY updated_at DESC, id DESC LIMIT ?1",
            )
            .map_err(db)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt
            .query_map([limit], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })
            .map_err(db)?;
        let mut out = Vec::new();
        for row in rows {
            let (id, kind, day, title, updated_at, generated_at, badge) = row.map_err(db)?;
            let Some(kind) = kind_from_columns(&kind, day) else {
                tracing::warn!(doc = %id, "canvas: skipping a document of unknown kind");
                continue;
            };
            out.push(DocSummary {
                id: DocId(id),
                kind,
                title,
                updated_at: Timestamp(updated_at),
                generated_at: generated_at.map(Timestamp),
                badge,
            });
        }
        Ok(out)
    }

    fn load(&self, id: &DocId) -> Result<Option<CanvasDoc>> {
        let conn = self.conn.lock();
        let head = conn
            .query_row(
                "SELECT kind, day, title, version, created_at, updated_at, generated_at \
                 FROM docs WHERE id = ?1",
                [id.as_str()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                    ))
                },
            )
            .optional()
            .map_err(db)?;
        let Some((kind, day, title, version, created_at, updated_at, generated_at)) = head else {
            return Ok(None);
        };
        let kind = kind_from_columns(&kind, day)
            .ok_or_else(|| Error::Storage(format!("canvas document {id} has an unknown kind")))?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, json, origin, updated_at FROM blocks WHERE doc_id = ?1 ORDER BY position",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map([id.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(db)?;
        let mut blocks = Vec::new();
        for row in rows {
            let (block_id, json, origin, at) = row.map_err(db)?;
            match (serde_json::from_str(&json), serde_json::from_str(&origin)) {
                (Ok(block), Ok(origin)) => blocks.push(BlockNode {
                    id: crate::doc::BlockId(block_id),
                    block,
                    origin,
                    updated_at: Timestamp(at),
                }),
                _ => {
                    tracing::warn!(doc = %id, block = %block_id, "canvas: skipping an unreadable block")
                }
            }
        }
        Ok(Some(CanvasDoc {
            id: id.clone(),
            kind,
            title,
            blocks,
            version: u64::try_from(version).unwrap_or(0),
            created_at: Timestamp(created_at),
            updated_at: Timestamp(updated_at),
            generated_at: generated_at.map(Timestamp),
        }))
    }

    fn save(&self, doc: &CanvasDoc) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction().map_err(db)?;
        let (kind, day) = kind_columns(&doc.kind);
        let badge = crate::briefing::badge(doc);
        tx.execute(
            "INSERT INTO docs (id, kind, day, title, version, created_at, updated_at, generated_at, badge) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(id) DO UPDATE SET title = excluded.title, version = excluded.version, \
             updated_at = excluded.updated_at, generated_at = excluded.generated_at, badge = excluded.badge",
            params![
                doc.id.as_str(),
                kind,
                day,
                doc.title,
                i64::try_from(doc.version).unwrap_or(i64::MAX),
                doc.created_at.0,
                doc.updated_at.0,
                doc.generated_at.map(|t| t.0),
                badge,
            ],
        )
        .map_err(db)?;

        let mut stored: HashMap<String, (i64, String, String)> = HashMap::new();
        {
            let mut stmt = tx
                .prepare_cached("SELECT id, position, json, origin FROM blocks WHERE doc_id = ?1")
                .map_err(db)?;
            let rows = stmt
                .query_map([doc.id.as_str()], |r| {
                    Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
                })
                .map_err(db)?;
            for row in rows {
                let (id, rest) = row.map_err(db)?;
                stored.insert(id, rest);
            }
        }
        // Removed blocks.
        {
            let mut delete = tx
                .prepare_cached("DELETE FROM blocks WHERE doc_id = ?1 AND id = ?2")
                .map_err(db)?;
            let keep: std::collections::HashSet<&str> =
                doc.blocks.iter().map(|n| n.id.0.as_str()).collect();
            for id in stored.keys() {
                if !keep.contains(id.as_str()) {
                    delete.execute(params![doc.id.as_str(), id]).map_err(db)?;
                }
            }
        }
        let old: Vec<Option<i64>> = doc
            .blocks
            .iter()
            .map(|n| stored.get(&n.id.0).map(|(p, _, _)| *p))
            .collect();
        let positions = match plan_positions(&old) {
            Some(p) => p,
            // A gap is exhausted: renumber the whole document (positions
            // are not unique in the schema, so the order of updates within
            // the transaction does not matter).
            None => (1..=doc.blocks.len() as i64).map(|i| i * GAP).collect(),
        };
        {
            let mut upsert = tx
                .prepare_cached(
                    "INSERT INTO blocks (doc_id, id, position, json, origin, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                     ON CONFLICT(doc_id, id) DO UPDATE SET position = excluded.position, \
                     json = excluded.json, origin = excluded.origin, updated_at = excluded.updated_at",
                )
                .map_err(db)?;
            for (node, position) in doc.blocks.iter().zip(positions) {
                let json = serde_json::to_string(&node.block).map_err(json_err)?;
                let origin = serde_json::to_string(&node.origin).map_err(json_err)?;
                let unchanged = stored
                    .get(&node.id.0)
                    .is_some_and(|(p, j, o)| *p == position && *j == json && *o == origin);
                if !unchanged {
                    upsert
                        .execute(params![
                            doc.id.as_str(),
                            node.id.0,
                            position,
                            json,
                            origin,
                            node.updated_at.0
                        ])
                        .map_err(db)?;
                }
            }
        }
        tx.commit().map_err(db)
    }

    fn delete(&self, id: &DocId) -> Result<()> {
        self.conn
            .lock()
            .execute("DELETE FROM docs WHERE id = ?1", [id.as_str()])
            .map_err(db)?;
        Ok(())
    }

    fn put_run(&self, run: &RunInfo) -> Result<()> {
        let kind = serde_json::to_string(&run.kind).map_err(json_err)?;
        self.conn
            .lock()
            .execute(
                "INSERT INTO runs (id, doc_id, kind, state, model, started_at, finished_at, error) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT(id) DO UPDATE SET state = excluded.state, model = excluded.model, \
                 finished_at = excluded.finished_at, error = excluded.error",
                params![
                    run.id.0,
                    run.doc.as_str(),
                    kind,
                    state_text(run.state),
                    run.model,
                    run.started_at.0,
                    run.finished_at.map(|t| t.0),
                    run.error,
                ],
            )
            .map_err(db)?;
        Ok(())
    }

    fn runs(&self, doc: &DocId) -> Result<Vec<RunInfo>> {
        query_runs(
            &self.conn.lock(),
            "SELECT id, doc_id, kind, state, model, started_at, finished_at, error FROM runs \
             WHERE doc_id = ?1 ORDER BY started_at DESC, id DESC",
            Some(doc.as_str()),
        )
    }

    fn append_action(
        &self,
        run: &RunId,
        doc: &DocId,
        at: Timestamp,
        record: &ActionRecord,
    ) -> Result<ActionId> {
        let json = serde_json::to_string(record).map_err(json_err)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO actions (run_id, doc_id, at, record) VALUES (?1, ?2, ?3, ?4)",
            params![run.0, doc.as_str(), at.0, json],
        )
        .map_err(db)?;
        Ok(ActionId(conn.last_insert_rowid()))
    }

    fn actions(&self, doc: &DocId) -> Result<Vec<StoredAction>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, run_id, doc_id, at, record, undone_at FROM actions \
                 WHERE doc_id = ?1 ORDER BY id",
            )
            .map_err(db)?;
        let rows = stmt.query_map([doc.as_str()], action_row).map_err(db)?;
        collect_actions(rows)
    }

    fn action(&self, id: ActionId) -> Result<Option<StoredAction>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, run_id, doc_id, at, record, undone_at FROM actions WHERE id = ?1",
            )
            .map_err(db)?;
        let rows = stmt.query_map([id.0], action_row).map_err(db)?;
        Ok(collect_actions(rows)?.into_iter().next())
    }

    fn mark_undone(&self, id: ActionId, at: Timestamp) -> Result<()> {
        let conn = self.conn.lock();
        let changed = conn
            .execute(
                "UPDATE actions SET undone_at = ?2 WHERE id = ?1 AND undone_at IS NULL",
                params![id.0, at.0],
            )
            .map_err(db)?;
        if changed == 1 {
            return Ok(());
        }
        let exists: bool = conn
            .query_row("SELECT 1 FROM actions WHERE id = ?1", [id.0], |_| Ok(true))
            .optional()
            .map_err(db)?
            .unwrap_or(false);
        if exists {
            Err(Error::invalid("this action was already undone"))
        } else {
            Err(Error::not_found(format!("canvas action {}", id.0)))
        }
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .lock()
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .map_err(db)
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn
            .lock()
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(db)?;
        Ok(())
    }

    fn prune_briefings(&self, before_day: LocalDay) -> Result<usize> {
        self.conn
            .lock()
            .execute(
                "DELETE FROM docs WHERE kind = 'briefing' AND day IS NOT NULL AND day < ?1",
                [before_day.to_string()],
            )
            .map_err(db)
    }

    fn unfinished_runs(&self) -> Result<Vec<RunInfo>> {
        query_runs(
            &self.conn.lock(),
            "SELECT id, doc_id, kind, state, model, started_at, finished_at, error FROM runs \
             WHERE state IN ('queued', 'running') ORDER BY started_at",
            None,
        )
    }
}

fn query_runs(conn: &Connection, sql: &str, doc: Option<&str>) -> Result<Vec<RunInfo>> {
    let mut stmt = conn.prepare_cached(sql).map_err(db)?;
    let map = |r: &rusqlite::Row<'_>| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, Option<i64>>(6)?,
            r.get::<_, Option<String>>(7)?,
        ))
    };
    let rows = match doc {
        Some(doc) => stmt.query_map([doc], map),
        None => stmt.query_map([], map),
    }
    .map_err(db)?;
    let mut out = Vec::new();
    for row in rows {
        let (id, doc, kind, state, model, started_at, finished_at, error) = row.map_err(db)?;
        let Ok(kind) = serde_json::from_str::<RunKind>(&kind) else {
            tracing::warn!(run = %id, "canvas: skipping a run of unknown kind");
            continue;
        };
        out.push(RunInfo {
            id: RunId(id),
            doc: DocId(doc),
            kind,
            state: state_from_text(&state),
            started_at: Timestamp(started_at),
            finished_at: finished_at.map(Timestamp),
            model,
            error,
        });
    }
    Ok(out)
}

type ActionRow = (i64, String, String, i64, String, Option<i64>);

fn action_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ActionRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

fn collect_actions(
    rows: impl Iterator<Item = rusqlite::Result<ActionRow>>,
) -> Result<Vec<StoredAction>> {
    let mut out = Vec::new();
    for row in rows {
        let (id, run, doc, at, record, undone_at) = row.map_err(db)?;
        match serde_json::from_str(&record) {
            Ok(record) => out.push(StoredAction {
                id: ActionId(id),
                run: RunId(run),
                doc: DocId(doc),
                at: Timestamp(at),
                record,
                undone_at: undone_at.map(Timestamp),
            }),
            Err(_) => tracing::warn!(action = id, "canvas: skipping an unreadable action"),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::{Block, Span};
    use crate::doc::{Author, BlockId, CanvasOp, Position, apply_ops};

    fn para(text: &str) -> Block {
        Block::Paragraph {
            text: vec![Span::plain(text)],
        }
    }

    fn briefing(day: &str) -> CanvasDoc {
        let day = LocalDay::parse(day).unwrap();
        CanvasDoc::new(
            DocId::briefing(day),
            DocKind::Briefing { day },
            day.to_string(),
            Timestamp(10),
        )
    }

    #[test]
    fn position_planning_keeps_gaps_and_renumbers_when_full() {
        // Append at the end of a stored document: only the new block moves.
        assert_eq!(
            plan_positions(&[Some(1024), Some(2048), None]),
            Some(vec![1024, 2048, 3072])
        );
        // Insert between two: midpoint.
        assert_eq!(
            plan_positions(&[Some(1024), None, Some(2048)]),
            Some(vec![1024, 1536, 2048])
        );
        // Three into a gap of 1024.
        assert_eq!(
            plan_positions(&[Some(1024), None, None, None, Some(2048)]),
            Some(vec![1024, 1280, 1536, 1792, 2048])
        );
        // No room left: renumber.
        assert_eq!(plan_positions(&[Some(1), None, Some(2)]), None);
        // Moved block (out of order): re-placed, others kept.
        assert_eq!(
            plan_positions(&[Some(3072), Some(1024), Some(2048)]),
            Some(vec![3072, 4096, 5120])
        );
        // Empty and all-new documents.
        assert_eq!(plan_positions(&[]), Some(vec![]));
        assert_eq!(plan_positions(&[None, None]), Some(vec![1024, 2048]));
    }

    #[test]
    fn sqlite_store_round_trips_and_streams_one_row_per_append() {
        let store = SqliteCanvasStore::open_in_memory().unwrap();
        let mut doc = briefing("2026-12-19");
        store.save(&doc).unwrap();
        let run = Author::Agent(RunId("r1".into()));
        for i in 0..3 {
            apply_ops(
                &mut doc,
                &run,
                &[CanvasOp::Insert {
                    position: Position::End,
                    blocks: vec![(Some(BlockId(format!("a-{i}"))), para(&format!("p{i}")))],
                }],
                Timestamp(20 + i),
            )
            .unwrap();
            store.save(&doc).unwrap();
        }
        let before = store.block_positions(&doc.id).unwrap();
        assert_eq!(
            before,
            vec![
                ("a-0".into(), 1024),
                ("a-1".into(), 2048),
                ("a-2".into(), 3072)
            ]
        );
        // Insert in the middle: the neighbours keep their positions.
        apply_ops(
            &mut doc,
            &Author::User,
            &[CanvasOp::Insert {
                position: Position::After {
                    id: BlockId("a-0".into()),
                },
                blocks: vec![(Some(BlockId("u-1".into())), para("mine"))],
            }],
            Timestamp(30),
        )
        .unwrap();
        store.save(&doc).unwrap();
        let after = store.block_positions(&doc.id).unwrap();
        assert_eq!(after[1], ("u-1".into(), 1536));
        assert_eq!(after[0].1, 1024);
        assert_eq!(after[2].1, 2048);
        // Load gives the same document back.
        let loaded = store.load(&doc.id).unwrap().unwrap();
        assert_eq!(loaded, doc);
        // Move and remove survive a round trip.
        apply_ops(
            &mut doc,
            &Author::User,
            &[
                CanvasOp::Move {
                    id: BlockId("a-2".into()),
                    position: Position::Start,
                },
                CanvasOp::Remove {
                    id: BlockId("a-1".into()),
                },
            ],
            Timestamp(40),
        )
        .unwrap();
        store.save(&doc).unwrap();
        assert_eq!(store.load(&doc.id).unwrap().unwrap(), doc);
        assert_eq!(store.list_docs(10).unwrap()[0].id, doc.id);
    }

    #[test]
    fn sqlite_store_runs_actions_meta_prune_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canvas").join("canvas.db");
        let old = briefing("2026-09-01");
        let today = briefing("2026-12-19");
        let page = CanvasDoc::new(DocId::new_page(), DocKind::Page, "Notes", Timestamp(5));
        let run = RunInfo {
            id: RunId("run_1".into()),
            doc: today.id.clone(),
            kind: RunKind::Briefing {
                day: LocalDay::parse("2026-12-19").unwrap(),
                scheduled: true,
            },
            state: RunState::Running,
            started_at: Timestamp(11),
            finished_at: None,
            model: Some("roder/codex/x".into()),
            error: None,
        };
        let action_id;
        {
            let store = SqliteCanvasStore::open(&path).unwrap();
            for d in [&old, &today, &page] {
                store.save(d).unwrap();
            }
            store.put_run(&run).unwrap();
            assert_eq!(store.unfinished_runs().unwrap(), vec![run.clone()]);
            action_id = store
                .append_action(
                    &run.id,
                    &today.id,
                    Timestamp(12),
                    &ActionRecord::Shell {
                        command: "ls".into(),
                        cwd: "/w".into(),
                        exit_code: Some(0),
                        output: "a\nb".into(),
                        output_truncated: false,
                        duration_ms: 4,
                    },
                )
                .unwrap();
            store.set_meta("last_seen_at", "42").unwrap();
            store.set_meta("last_seen_at", "43").unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        // Reopen: everything is still there and the schema is not re-applied.
        let store = SqliteCanvasStore::open(&path).unwrap();
        assert_eq!(store.meta("last_seen_at").unwrap().as_deref(), Some("43"));
        let mut finished = run.clone();
        finished.state = RunState::Done;
        finished.finished_at = Some(Timestamp(13));
        store.put_run(&finished).unwrap();
        assert_eq!(store.runs(&today.id).unwrap(), vec![finished]);
        assert!(store.unfinished_runs().unwrap().is_empty());
        let actions = store.actions(&today.id).unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(store.action(action_id).unwrap().unwrap(), actions[0]);
        store.mark_undone(action_id, Timestamp(14)).unwrap();
        assert!(store.mark_undone(action_id, Timestamp(15)).is_err());
        assert!(matches!(
            store.mark_undone(ActionId(999), Timestamp(15)),
            Err(Error::NotFound(_))
        ));
        // Pruning removes old briefings with their runs and actions; pages stay.
        assert_eq!(
            store
                .prune_briefings(LocalDay::parse("2026-10-01").unwrap())
                .unwrap(),
            1
        );
        let ids: Vec<DocId> = store
            .list_docs(10)
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect();
        assert!(ids.contains(&today.id) && ids.contains(&page.id) && !ids.contains(&old.id));
        // Deleting a document cascades.
        store.delete(&today.id).unwrap();
        assert!(store.load(&today.id).unwrap().is_none());
        assert!(store.actions(&today.id).unwrap().is_empty());
        assert!(store.runs(&today.id).unwrap().is_empty());
    }

    #[test]
    fn a_newer_schema_is_refused_and_bad_rows_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canvas.db");
        {
            let store = SqliteCanvasStore::open(&path).unwrap();
            let mut doc = briefing("2026-12-19");
            apply_ops(
                &mut doc,
                &Author::User,
                &[CanvasOp::Insert {
                    position: Position::End,
                    blocks: vec![(None, para("ok")), (None, para("will break"))],
                }],
                Timestamp(1),
            )
            .unwrap();
            store.save(&doc).unwrap();
            let conn = store.conn.lock();
            conn.execute(
                "UPDATE blocks SET json = '{\"type\":\"hologram\"}' WHERE position = 2048",
                [],
            )
            .unwrap();
        }
        let store = SqliteCanvasStore::open(&path).unwrap();
        let doc = store
            .load(&DocId::briefing(LocalDay::parse("2026-12-19").unwrap()))
            .unwrap()
            .unwrap();
        assert_eq!(doc.blocks.len(), 1, "the unreadable block is skipped");
        store
            .conn
            .lock()
            .execute_batch("PRAGMA user_version = 9;")
            .unwrap();
        drop(store);
        assert!(SqliteCanvasStore::open(&path).is_err());
    }
}
