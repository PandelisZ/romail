//! Connection management.
//!
//! One **writer** connection behind a mutex (SQLite allows a single writer)
//! and, for file databases, a small pool of **read-only** connections so list
//! queries never wait behind a sync transaction (WAL gives readers a
//! consistent snapshot). In-memory databases use the writer for everything.

use parking_lot::Mutex;
use romail_core::{Error, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};

/// Bump when adding a migration to [`MIGRATIONS`].
pub const SCHEMA_VERSION: u32 = 4;

/// Forward-only migrations; index `i` upgrades `user_version` from `i` to
/// `i + 1`. Never edit a shipped migration: append a new one.
pub(crate) const MIGRATIONS: &[&str] = &[
    crate::schema::V1_SETTINGS,
    crate::schema::V2_MAIL,
    crate::schema::V3_TAGS_SHARED_AUDIT,
    crate::schema::V4_CONNECTIONS_CURSOR,
    // v5: reserved for the store owner (see schema.rs).
];

/// Tunables that are not part of the on-disk format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreOptions {
    /// Upper bound for cached message bodies (plain + HTML bytes). When the
    /// cache grows past it, [`SqliteStore::optimize`](romail_core::MailStore::optimize)
    /// drops the bodies of the oldest messages first (they are re-fetched on
    /// demand). `0` disables the cap.
    pub body_cache_max_bytes: u64,
}

impl Default for StoreOptions {
    fn default() -> Self {
        StoreOptions {
            body_cache_max_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

/// Internal error: lets `?` work on both SQLite and domain errors and is
/// converted to [`romail_core::Error`] at the public boundary.
#[derive(Debug)]
pub(crate) enum StoreError {
    Sql(rusqlite::Error),
    Core(Error),
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sql(e)
    }
}

impl From<Error> for StoreError {
    fn from(e: Error) -> Self {
        StoreError::Core(e)
    }
}

impl From<StoreError> for Error {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Sql(e) => Error::Storage(e.to_string()),
            StoreError::Core(e) => e,
        }
    }
}

/// Result type of the crate-internal query functions.
pub(crate) type R<T> = std::result::Result<T, StoreError>;

/// The SQLite-backed store.
pub struct SqliteStore {
    writer: Mutex<Connection>,
    /// Idle read-only connections (empty for in-memory databases).
    readers: Mutex<Vec<Connection>>,
    path: Option<PathBuf>,
    pub(crate) options: StoreOptions,
}

fn sql_err(e: rusqlite::Error) -> Error {
    Error::Storage(e.to_string())
}

impl SqliteStore {
    /// Open (creating if necessary) the database at `path` and migrate it.
    pub fn open(path: impl AsRef<Path>) -> Result<SqliteStore> {
        Self::open_with(path, StoreOptions::default())
    }

    /// [`SqliteStore::open`] with explicit [`StoreOptions`].
    pub fn open_with(path: impl AsRef<Path>, options: StoreOptions) -> Result<SqliteStore> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let writer = Connection::open(&path).map_err(sql_err)?;
        configure(&writer, false)?;
        migrate(&writer)?;
        Ok(SqliteStore {
            writer: Mutex::new(writer),
            readers: Mutex::new(Vec::new()),
            path: Some(path),
            options,
        })
    }

    /// A private in-memory database (tests, benchmarks).
    pub fn open_in_memory() -> Result<SqliteStore> {
        let writer = Connection::open_in_memory().map_err(sql_err)?;
        configure(&writer, false)?;
        migrate(&writer)?;
        Ok(SqliteStore {
            writer: Mutex::new(writer),
            readers: Mutex::new(Vec::new()),
            path: None,
            options: StoreOptions::default(),
        })
    }

    /// Path of the database file; `None` for in-memory stores.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Run `f` with the writer connection. Wrap multi-statement work in a
    /// transaction inside `f`.
    pub fn with_writer<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut conn = self.writer.lock();
        f(&mut conn)
    }

    /// Run `f` with a read-only connection from the pool (or the writer for
    /// in-memory stores). Never blocks behind a write transaction on file
    /// databases.
    pub fn with_reader<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let Some(path) = &self.path else {
            let conn = self.writer.lock();
            return f(&conn);
        };
        let pooled = self.readers.lock().pop();
        let conn = match pooled {
            Some(conn) => conn,
            None => {
                let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                let conn = Connection::open_with_flags(path, flags).map_err(sql_err)?;
                configure(&conn, true)?;
                conn
            }
        };
        let result = f(&conn);
        let mut readers = self.readers.lock();
        if readers.len() < MAX_IDLE_READERS {
            readers.push(conn);
        }
        result
    }

    /// One read on a pooled read-only connection.
    pub(crate) fn read<T>(&self, f: impl FnOnce(&Connection) -> R<T>) -> Result<T> {
        self.with_reader(|conn| f(conn).map_err(Error::from))
    }

    /// One atomic write: `f` runs inside `BEGIN IMMEDIATE .. COMMIT` on the
    /// writer connection; an error rolls everything back.
    pub(crate) fn write<T>(&self, f: impl FnOnce(&Connection) -> R<T>) -> Result<T> {
        let mut conn = self.writer.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let value = f(&tx).map_err(Error::from)?;
        tx.commit().map_err(sql_err)?;
        Ok(value)
    }

    /// `PRAGMA user_version`.
    pub fn schema_version(&self) -> Result<u32> {
        self.with_reader(|c| {
            c.query_row("PRAGMA user_version", [], |r| r.get(0))
                .map_err(sql_err)
        })
    }

    /// `PRAGMA journal_mode` (`"wal"` for file databases).
    pub fn journal_mode(&self) -> Result<String> {
        self.with_reader(|c| {
            c.query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .map_err(sql_err)
        })
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        self.with_reader(|c| {
            c.prepare_cached("SELECT value FROM settings WHERE key = ?1")
                .and_then(|mut s| s.query_row([key], |r| r.get(0)).optional())
                .map_err(sql_err)
        })
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.with_writer(|c| {
            c.prepare_cached(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .and_then(|mut s| s.execute([key, value]))
            .map(|_| ())
            .map_err(sql_err)
        })
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.with_writer(|c| {
            c.execute("DELETE FROM settings WHERE key = ?1", [key])
                .map(|_| ())
                .map_err(sql_err)
        })
    }
}

const MAX_IDLE_READERS: usize = 4;

/// Per-connection pragmas. See ARCHITECTURE.md for the reasoning.
fn configure(conn: &Connection, read_only: bool) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(sql_err)?;
    if !read_only {
        // WAL: readers do not block the writer and vice versa. In-memory
        // databases report "memory" here, which is fine.
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .map_err(sql_err)?;
    }
    conn.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -32000;
         PRAGMA mmap_size = 268435456;",
    )
    .map_err(sql_err)?;
    conn.set_prepared_statement_cache_capacity(128);
    Ok(())
}

fn migrate(conn: &Connection) -> Result<()> {
    let current: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(sql_err)?;
    if current as usize > MIGRATIONS.len() {
        return Err(Error::Storage(format!(
            "database schema version {current} is newer than this build supports ({})",
            MIGRATIONS.len()
        )));
    }
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let version = index as u32 + 1;
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE;\n{sql}\nPRAGMA user_version = {version};\nCOMMIT;"
        ))
        .map_err(|e| Error::Storage(format!("migration to v{version} failed: {e}")))?;
        tracing::info!(version, "applied database migration");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_match_schema_version() {
        assert_eq!(MIGRATIONS.len() as u32, SCHEMA_VERSION);
    }

    #[test]
    fn opens_in_wal_mode_and_migrates_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("romail.db");
        {
            let store = SqliteStore::open(&path).unwrap();
            assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
            assert_eq!(store.journal_mode().unwrap(), "wal");
            store.set_setting("ui.theme", "dark").unwrap();
        }
        // Reopening keeps data and does not re-run migrations.
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            store.get_setting("ui.theme").unwrap().as_deref(),
            Some("dark")
        );
        assert_eq!(store.path(), Some(path.as_path()));
    }

    #[test]
    fn settings_round_trip() {
        let store = SqliteStore::open_in_memory().unwrap();
        assert_eq!(store.get_setting("k").unwrap(), None);
        store.set_setting("k", "1").unwrap();
        store.set_setting("k", "2").unwrap();
        assert_eq!(store.get_setting("k").unwrap().as_deref(), Some("2"));
        store.delete_setting("k").unwrap();
        assert_eq!(store.get_setting("k").unwrap(), None);
        assert!(store.path().is_none());
    }

    #[test]
    fn readers_see_committed_writes_while_a_write_transaction_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("romail.db")).unwrap();
        store.set_setting("a", "1").unwrap();
        store
            .with_writer(|conn| {
                let tx = conn.transaction().map_err(sql_err)?;
                tx.execute("UPDATE settings SET value = '2' WHERE key = 'a'", [])
                    .map_err(sql_err)?;
                // WAL: a reader on another connection is not blocked and still
                // sees the last committed value.
                assert_eq!(store.get_setting("a").unwrap().as_deref(), Some("1"));
                tx.commit().map_err(sql_err)
            })
            .unwrap();
        assert_eq!(store.get_setting("a").unwrap().as_deref(), Some("2"));
    }

    #[test]
    fn rejects_databases_from_the_future() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("romail.db");
        drop(SqliteStore::open(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .execute_batch("PRAGMA user_version = 9999")
            .unwrap();
        let err = SqliteStore::open(&path)
            .err()
            .expect("must refuse a newer schema");
        assert!(
            matches!(err, Error::Storage(ref m) if m.contains("newer")),
            "{err}"
        );
    }

    /// The bundled SQLite must have FTS5 (search depends on it), including
    /// prefix queries and the `porter unicode61` tokenizer we plan to use.
    #[test]
    fn bundled_sqlite_has_fts5() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .with_writer(|c| {
                c.execute_batch(
                    "CREATE VIRTUAL TABLE temp.probe USING fts5(
                         subject, body, tokenize = 'porter unicode61 remove_diacritics 2');
                     INSERT INTO temp.probe (rowid, subject, body) VALUES
                         (1, 'Quarterly invoices', 'Please find the invoice attached'),
                         (2, 'Lunch', 'Crème brûlée on Friday?');",
                )
                .map_err(sql_err)?;
                let hits = |q: &str| -> Vec<i64> {
                    let mut s = c
                        .prepare("SELECT rowid FROM temp.probe WHERE probe MATCH ?1 ORDER BY rowid")
                        .unwrap();
                    s.query_map([q], |r| r.get(0))
                        .unwrap()
                        .map(|r| r.unwrap())
                        .collect()
                };
                assert_eq!(hits("invoic*"), vec![1]);
                assert_eq!(hits("subject:lunch"), vec![2]);
                assert_eq!(hits("creme brulee"), vec![2]);
                assert_eq!(hits("\"invoice attached\""), vec![1]);
                assert!(hits("nothing").is_empty());
                Ok(())
            })
            .unwrap();
    }
}
