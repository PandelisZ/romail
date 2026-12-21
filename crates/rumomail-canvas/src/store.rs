//! Canvas persistence: the engine's **own** SQLite file
//! (`Paths::canvas_database_file()`, `canvas/canvas.db`), not a migration of
//! the mail cache. Decision and reasons: `docs/CANVAS.md`, "Build contract",
//! section 2. In short: the mail cache can be cleared or rebuilt without
//! losing the user's canvases, the canvas engine ships without waiting on the
//! mail store's migration, and a briefing being written never takes the mail
//! store's writer lock.
//!
//! Schema version 1 is [`SCHEMA_V1`]; migrations are forward-only and tracked
//! by `PRAGMA user_version` like `rumomail-store`. WAL, `synchronous=NORMAL`,
//! `foreign_keys=ON`.

use crate::actions::{ActionId, ActionRecord, StoredAction};
use crate::doc::{CanvasDoc, DocId};
use crate::engine::{DocSummary, RunId, RunInfo, RunState};
use parking_lot::Mutex;
use rumomail_core::time::Timestamp;
use rumomail_core::{Error, Result};
use std::collections::BTreeMap;

/// Version 1 of the canvas database.
///
/// * `docs`: one row per document; `day` is set for briefings (unique).
/// * `blocks`: one row per block, ordered by `position` (gapped integers;
///   renumbered when a gap closes) so streaming inserts touch one row.
///   `json` is `serde_json(Block)`; `origin` is `serde_json(Origin)`.
/// * `runs`: agent runs with their request and outcome (`kind` is
///   `serde_json(RunKind)`; it holds the user's prompt, never mail text).
/// * `actions`: the actions log (`record` is `serde_json(ActionRecord)`,
///   shell output included, capped). Pruned with its document.
/// * `meta`: `last_seen_at`, `last_briefing_day`, …
///
/// `docs.badge` is the briefing's sidebar badge ("3 need you"), computed
/// by [`crate::briefing::badge`] whenever the document is saved, so the
/// day list never has to load blocks.
pub const SCHEMA_V1: &str = "
CREATE TABLE docs (
    id           TEXT PRIMARY KEY,
    kind         TEXT NOT NULL,
    day          TEXT,
    title        TEXT NOT NULL,
    version      INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    generated_at INTEGER,
    badge        TEXT
);
CREATE UNIQUE INDEX docs_day ON docs (day) WHERE day IS NOT NULL;
CREATE INDEX docs_updated ON docs (updated_at DESC);

CREATE TABLE blocks (
    doc_id     TEXT NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    id         TEXT NOT NULL,
    position   INTEGER NOT NULL,
    json       TEXT NOT NULL,
    origin     TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (doc_id, id)
) WITHOUT ROWID;
CREATE INDEX blocks_order ON blocks (doc_id, position);

CREATE TABLE runs (
    id          TEXT PRIMARY KEY,
    doc_id      TEXT NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    kind        TEXT NOT NULL,
    state       TEXT NOT NULL,
    model       TEXT,
    started_at  INTEGER NOT NULL,
    finished_at INTEGER,
    error       TEXT,
    usage       TEXT
);
CREATE INDEX runs_doc ON runs (doc_id, started_at DESC);

CREATE TABLE actions (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id    TEXT NOT NULL,
    doc_id    TEXT NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    at        INTEGER NOT NULL,
    record    TEXT NOT NULL,
    undone_at INTEGER
);
CREATE INDEX actions_doc ON actions (doc_id, id);

CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
";

/// Storage behind the engine. Blocking; `Send + Sync`.
pub trait CanvasStore: Send + Sync + 'static {
    fn list_docs(&self, limit: usize) -> Result<Vec<DocSummary>>;
    fn load(&self, id: &DocId) -> Result<Option<CanvasDoc>>;
    /// Write the whole document (used after a batch; the SQLite store diffs
    /// by block id and `updated_at`, so a streaming insert writes one row).
    fn save(&self, doc: &CanvasDoc) -> Result<()>;
    fn delete(&self, id: &DocId) -> Result<()>;
    fn put_run(&self, run: &RunInfo) -> Result<()>;
    fn runs(&self, doc: &DocId) -> Result<Vec<RunInfo>>;
    fn append_action(
        &self,
        run: &RunId,
        doc: &DocId,
        at: Timestamp,
        record: &ActionRecord,
    ) -> Result<ActionId>;
    fn actions(&self, doc: &DocId) -> Result<Vec<StoredAction>>;
    fn action(&self, id: ActionId) -> Result<Option<StoredAction>>;
    fn mark_undone(&self, id: ActionId, at: Timestamp) -> Result<()>;
    fn meta(&self, key: &str) -> Result<Option<String>>;
    fn set_meta(&self, key: &str, value: &str) -> Result<()>;
    /// Remove briefings older than `keep_days` (pages are kept).
    fn prune_briefings(&self, before_day: crate::doc::LocalDay) -> Result<usize>;
    /// Runs still marked queued or running (left behind when RumoMail quit
    /// mid-run); the engine marks them failed on open.
    fn unfinished_runs(&self) -> Result<Vec<RunInfo>>;
}

/// In-memory store: tests, `FakeCanvas`, and the demo until the SQLite store
/// exists. Complete and correct (not a stub).
#[derive(Default)]
pub struct MemoryCanvasStore {
    inner: Mutex<MemoryInner>,
}

#[derive(Default)]
struct MemoryInner {
    docs: BTreeMap<DocId, CanvasDoc>,
    runs: Vec<RunInfo>,
    actions: Vec<StoredAction>,
    meta: BTreeMap<String, String>,
}

impl MemoryCanvasStore {
    pub fn new() -> MemoryCanvasStore {
        MemoryCanvasStore::default()
    }
}

impl CanvasStore for MemoryCanvasStore {
    fn list_docs(&self, limit: usize) -> Result<Vec<DocSummary>> {
        let inner = self.inner.lock();
        let mut docs: Vec<DocSummary> = inner
            .docs
            .values()
            .map(|d| DocSummary {
                id: d.id.clone(),
                kind: d.kind.clone(),
                title: d.title.clone(),
                updated_at: d.updated_at,
                generated_at: d.generated_at,
                badge: crate::briefing::badge(d),
            })
            .collect();
        docs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(b.id.cmp(&a.id)));
        docs.truncate(limit);
        Ok(docs)
    }
    fn load(&self, id: &DocId) -> Result<Option<CanvasDoc>> {
        Ok(self.inner.lock().docs.get(id).cloned())
    }
    fn save(&self, doc: &CanvasDoc) -> Result<()> {
        self.inner.lock().docs.insert(doc.id.clone(), doc.clone());
        Ok(())
    }
    fn delete(&self, id: &DocId) -> Result<()> {
        let mut inner = self.inner.lock();
        inner.docs.remove(id);
        inner.runs.retain(|r| &r.doc != id);
        inner.actions.retain(|a| &a.doc != id);
        Ok(())
    }
    fn put_run(&self, run: &RunInfo) -> Result<()> {
        let mut inner = self.inner.lock();
        match inner.runs.iter_mut().find(|r| r.id == run.id) {
            Some(existing) => *existing = run.clone(),
            None => inner.runs.push(run.clone()),
        }
        Ok(())
    }
    fn runs(&self, doc: &DocId) -> Result<Vec<RunInfo>> {
        let mut runs: Vec<RunInfo> = self
            .inner
            .lock()
            .runs
            .iter()
            .filter(|r| &r.doc == doc)
            .cloned()
            .collect();
        runs.sort_by_key(|r| std::cmp::Reverse(r.started_at));
        Ok(runs)
    }
    fn append_action(
        &self,
        run: &RunId,
        doc: &DocId,
        at: Timestamp,
        record: &ActionRecord,
    ) -> Result<ActionId> {
        let mut inner = self.inner.lock();
        let id = ActionId(inner.actions.last().map_or(1, |a| a.id.0 + 1));
        inner.actions.push(StoredAction {
            id,
            run: run.clone(),
            doc: doc.clone(),
            at,
            record: record.clone(),
            undone_at: None,
        });
        Ok(id)
    }
    fn actions(&self, doc: &DocId) -> Result<Vec<StoredAction>> {
        Ok(self
            .inner
            .lock()
            .actions
            .iter()
            .filter(|a| &a.doc == doc)
            .cloned()
            .collect())
    }
    fn action(&self, id: ActionId) -> Result<Option<StoredAction>> {
        Ok(self
            .inner
            .lock()
            .actions
            .iter()
            .find(|a| a.id == id)
            .cloned())
    }
    fn mark_undone(&self, id: ActionId, at: Timestamp) -> Result<()> {
        let mut inner = self.inner.lock();
        let action = inner
            .actions
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::not_found(format!("canvas action {}", id.0)))?;
        if action.undone_at.is_some() {
            return Err(Error::invalid("this action was already undone"));
        }
        action.undone_at = Some(at);
        Ok(())
    }
    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self.inner.lock().meta.get(key).cloned())
    }
    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.inner
            .lock()
            .meta
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }
    fn prune_briefings(&self, before_day: crate::doc::LocalDay) -> Result<usize> {
        let mut inner = self.inner.lock();
        let old: Vec<DocId> = inner
            .docs
            .values()
            .filter(|d| matches!(d.kind, crate::doc::DocKind::Briefing { day } if day < before_day))
            .map(|d| d.id.clone())
            .collect();
        for id in &old {
            inner.docs.remove(id);
            inner.runs.retain(|r| &r.doc != id);
            inner.actions.retain(|a| &a.doc != id);
        }
        Ok(old.len())
    }
    fn unfinished_runs(&self) -> Result<Vec<RunInfo>> {
        Ok(self
            .inner
            .lock()
            .runs
            .iter()
            .filter(|r| matches!(r.state, RunState::Queued | RunState::Running))
            .cloned()
            .collect())
    }
}

pub use sqlite::SqliteCanvasStore;

mod sqlite;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{DocKind, LocalDay};

    #[test]
    fn memory_store_round_trips_docs_actions_and_prunes_old_briefings() {
        let store = MemoryCanvasStore::new();
        let day = |d: u8| LocalDay {
            year: 2026,
            month: 12,
            day: d,
        };
        for d in [17, 18, 19] {
            let doc = CanvasDoc::new(
                DocId::briefing(day(d)),
                DocKind::Briefing { day: day(d) },
                format!("Dec {d}"),
                Timestamp(i64::from(d)),
            );
            store.save(&doc).unwrap();
        }
        let page = CanvasDoc::new(DocId::new_page(), DocKind::Page, "Notes", Timestamp(1));
        store.save(&page).unwrap();
        let listed = store.list_docs(10).unwrap();
        assert_eq!(listed[0].title, "Dec 19");
        let run = RunId("r".into());
        let id = store
            .append_action(
                &run,
                &listed[0].id,
                Timestamp(5),
                &ActionRecord::File {
                    path: "notes.md".into(),
                    summary: "wrote notes".into(),
                },
            )
            .unwrap();
        store.mark_undone(id, Timestamp(6)).unwrap();
        assert!(
            store.mark_undone(id, Timestamp(7)).is_err(),
            "undo is single-use"
        );
        assert_eq!(store.prune_briefings(day(19)).unwrap(), 2);
        assert_eq!(
            store.list_docs(10).unwrap().len(),
            2,
            "today and the page remain"
        );
        assert_eq!(store.actions(&DocId::briefing(day(19))).unwrap().len(), 1);
    }

    #[test]
    fn schema_v1_applies_and_enforces_one_briefing_per_day() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn.execute_batch(SCHEMA_V1).unwrap();
        let insert = |id: &str| {
            conn.execute(
                "INSERT INTO docs (id, kind, day, title, created_at, updated_at) \
                 VALUES (?1, 'briefing', '2026-12-19', 't', 0, 0)",
                [id],
            )
        };
        insert("brief-2026-12-19").unwrap();
        assert!(insert("brief-duplicate").is_err(), "docs_day is unique");
        conn.execute(
            "INSERT INTO blocks (doc_id, id, position, json, origin, updated_at) \
             VALUES ('brief-2026-12-19', 'b_1', 1024, '{\"type\":\"divider\"}', '{\"by\":\"user\"}', 0)",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM docs", []).unwrap();
        let left: i64 = conn
            .query_row("SELECT count(*) FROM blocks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0, "blocks go with their document");
    }
}
