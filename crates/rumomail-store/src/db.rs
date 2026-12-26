//! Connection management.
//!
//! One **writer** connection behind a mutex (SQLite allows a single writer)
//! and, for file databases, a small pool of **read-only** connections so list
//! queries never wait behind a sync transaction (WAL gives readers a
//! consistent snapshot). In-memory databases use the writer for everything.

use parking_lot::Mutex;
use rumomail_core::cancel::CancelToken;
use rumomail_core::{Error, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};

/// Bump when adding a migration to [`MIGRATIONS`].
pub const SCHEMA_VERSION: u32 = 14;

/// One schema step: SQL, then an optional Rust half for work SQL cannot
/// express, both inside the same transaction.
pub(crate) struct Migration {
    pub sql: &'static str,
    pub then: Option<fn(&Connection) -> R<()>>,
}

const fn sql(sql: &'static str) -> Migration {
    Migration { sql, then: None }
}

/// Forward-only migrations; index `i` upgrades `user_version` from `i` to
/// `i + 1`. Never edit a shipped migration: append a new one.
pub(crate) const MIGRATIONS: &[Migration] = &[
    sql(crate::schema::V1_SETTINGS),
    sql(crate::schema::V2_MAIL),
    sql(crate::schema::V3_TAGS_SHARED_AUDIT),
    sql(crate::schema::V4_CONNECTIONS_CURSOR),
    Migration {
        sql: crate::schema::V5_ROUND3,
        then: Some(v5_rebuild),
    },
    // v6: snippets whose length limit cut the quoted "On … wrote:" header
    // before "wrote:" (which v5 could not recognise): cleaned again.
    Migration {
        sql: "",
        then: Some(v6_clean_cut_snippets),
    },
    // v7 (round 4): the outbox failure class, the Waiting membership and
    // contacts that leave Spam and Trash out.
    Migration {
        sql: "",
        then: Some(v7_backfill),
    },
    // v8 (A18): VIP contacts.
    sql(crate::schema::V8_VIP),
    // v9 (learning): the activity log, suggestions, learned rules and the
    // heartbeat's run history.
    sql(crate::schema::V9_LEARNING),
    // v10: contacts CRM (metadata, tags, aliases, hidden addresses).
    sql(crate::schema::V10_CRM),
    // v11: sender identities, and the envelope recipients of a message.
    Migration {
        sql: crate::schema::V11_IDENTITIES,
        then: Some(v11_delivered_to),
    },
    // v12: channels and which conversation is in which.
    sql(crate::schema::V12_CHANNELS),
    // v13: what the sorter learned about each channel.
    Migration {
        sql: "",
        then: Some(v13_channel_notes),
    },
    // v14: what the rumomail.com sync knows.
    sql(crate::schema::V14_CLOUD),
];

/// v13: `channels.learned` (the note) and `learned_upto` (the newest filing by
/// the user it was written from), unless a rewound test database has them.
fn v13_channel_notes(conn: &Connection) -> R<()> {
    let has_column: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('channels') WHERE name = 'learned'")?
        .exists([])?;
    if !has_column {
        conn.execute_batch(
            "ALTER TABLE channels ADD COLUMN learned TEXT NOT NULL DEFAULT '';
             ALTER TABLE channels ADD COLUMN learned_upto INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    Ok(())
}

/// The Rust half of v11: `messages.delivered_json`, unless a rewound test
/// database already has it.
fn v11_delivered_to(conn: &Connection) -> R<()> {
    let has_column: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('messages') WHERE name = 'delivered_json'")?
        .exists([])?;
    if !has_column {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN delivered_json TEXT;")?;
    }
    Ok(())
}

/// The Rust half of v5: recreate the full-text index with prefix indexes
/// and refill it, after rewriting stored snippets that still start with or
/// end in a quoted "On … wrote:" header (`model::clean_snippet`; new rows
/// are cleaned on write). One pass
/// over the cached messages: about 25 us per message, so a 100k-message
/// cache upgrades in two to three seconds, once.
fn v5_rebuild(conn: &Connection) -> R<()> {
    use rumomail_core::model::clean_snippet;
    conn.execute_batch(crate::schema::FTS_TABLE)?;

    // Snippets first, so the rebuilt index is made from the cleaned text.
    // `threads.snippet` is a copy of the newest message's snippet, so
    // cleaning both gives the same result as recomputing the thread.
    let dirty = |sql: &str| -> R<Vec<(i64, String, String)>> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    };
    let mut cleaned = 0usize;
    for (rowid, _, snippet) in
        dirty("SELECT rowid, '', snippet FROM messages WHERE instr(snippet, ' wrote:') > 0")?
    {
        let clean = clean_snippet(&snippet);
        if clean != snippet {
            conn.execute(
                "UPDATE messages SET snippet = ?2 WHERE rowid = ?1",
                rusqlite::params![rowid, clean],
            )?;
            cleaned += 1;
        }
    }
    for (account, thread, snippet) in
        dirty("SELECT account_id, id, snippet FROM threads WHERE instr(snippet, ' wrote:') > 0")?
    {
        let clean = clean_snippet(&snippet);
        if clean != snippet {
            conn.execute(
                "UPDATE threads SET snippet = ?3 WHERE account_id = ?1 AND id = ?2",
                rusqlite::params![account, thread, clean],
            )?;
        }
    }

    let rowids: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT rowid FROM messages ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let started = std::time::Instant::now();
    for rowid in &rowids {
        crate::write::reindex_message(conn, *rowid)?;
    }
    if !rowids.is_empty() {
        tracing::info!(
            messages = rowids.len(),
            snippets_cleaned = cleaned,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "rebuilt the full-text index with prefix indexes"
        );
    }
    Ok(())
}

/// The Rust half of v6: run `model::clean_snippet`, which now also removes
/// an attribution the snippet length cut off before "wrote:", over every
/// stored snippet that has an "On " in it, and reindex the messages that
/// changed. Only snippets with that word are read.
fn v6_clean_cut_snippets(conn: &Connection) -> R<()> {
    use rumomail_core::model::clean_snippet;
    let read = |sql: &str| -> R<Vec<(i64, String, String)>> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    };
    let mut cleaned = 0usize;
    for (rowid, _, snippet) in
        read("SELECT rowid, '', snippet FROM messages WHERE instr(snippet, 'On ') > 0")?
    {
        let clean = clean_snippet(&snippet);
        if clean != snippet {
            conn.execute(
                "UPDATE messages SET snippet = ?2 WHERE rowid = ?1",
                rusqlite::params![rowid, clean],
            )?;
            crate::write::reindex_message(conn, rowid)?;
            cleaned += 1;
        }
    }
    for (account, thread, snippet) in
        read("SELECT account_id, id, snippet FROM threads WHERE instr(snippet, 'On ') > 0")?
    {
        let clean = clean_snippet(&snippet);
        if clean != snippet {
            conn.execute(
                "UPDATE threads SET snippet = ?3 WHERE account_id = ?1 AND id = ?2",
                rusqlite::params![account, thread, clean],
            )?;
        }
    }
    if cleaned > 0 {
        tracing::info!(snippets_cleaned = cleaned, "cleaned cut-off quote headers");
    }
    Ok(())
}

/// The Rust half of v7:
///
/// * A16: give every thread whose newest visible message (drafts aside) is
///   the user's own its `WAITING` membership, through the same recompute
///   that maintains it from now on. Only those threads are touched (one
///   index probe per thread finds them).
/// * A25: messages in Spam and Trash used to count towards contacts; from
///   v7 they count for nobody. Where any exist, the table is recounted from
///   the cached messages (about 10 us per message, once).
fn v7_backfill(conn: &Connection) -> R<()> {
    use crate::codec::flags;
    use rumomail_core::ids::{AccountId, ThreadId};
    let started = std::time::Instant::now();
    // Idempotent, like every step since v6 (a test may rewind
    // `user_version` over a database that already has the column).
    let has_failure: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('outbox') WHERE name = 'failure'")?
        .exists([])?;
    if !has_failure {
        conn.execute_batch(crate::schema::V7_ROUND4)?;
    }
    let hidden = flags::TRASH | flags::SPAM;
    let mut by_account: std::collections::BTreeMap<i64, Vec<String>> = Default::default();
    {
        let mut stmt = conn.prepare(
            "SELECT t.account_id, t.id FROM threads t JOIN accounts a ON a.id = t.account_id
             WHERE (SELECT (m.flags & ?1) <> 0
                           OR lower(trim(m.from_email)) = lower(trim(a.email))
                    FROM messages m
                    WHERE m.account_id = t.account_id AND m.thread_id = t.id
                      AND (m.flags & ?2) = 0
                    ORDER BY m.date DESC, m.rowid DESC LIMIT 1)",
        )?;
        let rows = stmt.query_map(rusqlite::params![flags::SENT, hidden | flags::DRAFT], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (account, thread) = row?;
            by_account.entry(account).or_default().push(thread);
        }
    }
    let mut waiting = 0usize;
    for (account, threads) in by_account {
        let mut tracker = crate::write::Tracker::new(AccountId(account));
        for thread in threads {
            crate::write::recompute_thread(conn, &mut tracker, &ThreadId(thread))?;
            waiting += 1;
        }
        tracker.finish(conn)?;
    }
    // Recount from the messages rather than subtracting, so the step is
    // idempotent; only needed where Spam or Trash holds anything at all.
    let any_hidden = conn
        .prepare("SELECT 1 FROM messages WHERE (flags & ?1) <> 0 AND (flags & ?2) = 0 LIMIT 1")?
        .exists(rusqlite::params![hidden, flags::DRAFT])?;
    let mut recounted = 0usize;
    if any_hidden {
        conn.execute("DELETE FROM contacts", [])?;
        let mut by_account: std::collections::BTreeMap<i64, Vec<i64>> = Default::default();
        {
            let mut stmt = conn.prepare(
                "SELECT account_id, rowid FROM messages WHERE (flags & ?1) = 0 ORDER BY rowid",
            )?;
            let rows = stmt.query_map(rusqlite::params![hidden | flags::DRAFT], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (account, rowid) = row?;
                by_account.entry(account).or_default().push(rowid);
            }
        }
        for (account, rowids) in by_account {
            let mut tracker = crate::write::Tracker::new(AccountId(account));
            for rowid in rowids {
                crate::write::count_stored_message(conn, &mut tracker, rowid, None, 1)?;
                recounted += 1;
            }
        }
    }
    tracing::info!(
        waiting,
        recounted,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "v7: waiting membership and contact counts"
    );
    Ok(())
}

/// Tunables that are not part of the on-disk format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreOptions {
    /// Upper bound for cached message bodies (plain + HTML bytes). When the
    /// cache grows past it, [`SqliteStore::optimize`](rumomail_core::MailStore::optimize)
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
/// converted to [`rumomail_core::Error`] at the public boundary.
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
            // The progress handler of a cancellable read stopped the
            // statement (`SqliteStore::read_cancellable`).
            StoreError::Sql(rusqlite::Error::SqliteFailure(f, _))
                if f.code == rusqlite::ErrorCode::OperationInterrupted =>
            {
                Error::Cancelled
            }
            StoreError::Sql(e) => Error::Storage(e.to_string()),
            StoreError::Core(e) => e,
        }
    }
}

/// Result type of the crate-internal query functions.
pub(crate) type R<T> = std::result::Result<T, StoreError>;

/// The SQLite-backed store.
pub struct SqliteStore {
    /// Idle read-only connections (empty for in-memory databases).
    ///
    /// Declared before `writer` so they are closed first: SQLite folds the
    /// write-ahead log back into the database and deletes it when the
    /// *last* connection closes, and only a read-write connection can do
    /// that. With the order reversed every clean exit left the whole log
    /// behind for the next start to replay.
    readers: Mutex<Vec<Connection>>,
    writer: Mutex<Connection>,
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
        if migrate(&writer)? {
            // A migration can write the whole database through the log
            // (v5 rebuilds the search index). Fold it back now, or every
            // start until the next large write replays it.
            checkpoint(&writer, "TRUNCATE");
        }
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
        self.with_reader_mut(|conn| f(conn))
    }

    fn with_reader_mut<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let Some(path) = &self.path else {
            let mut conn = self.writer.lock();
            return f(&mut conn);
        };
        let pooled = self.readers.lock().pop();
        let mut conn = match pooled {
            Some(conn) => conn,
            None => open_reader(path)?,
        };
        let result = f(&mut conn);
        let mut readers = self.readers.lock();
        if readers.len() < MAX_IDLE_READERS {
            readers.push(conn);
        }
        result
    }

    /// One read that stops when `cancel` is set: SQLite calls a progress
    /// handler every [`CANCEL_CHECK_OPS`] virtual-machine steps of whatever
    /// statement is running on this connection, and the handler interrupts
    /// it. The call then returns `Error::Cancelled`; the connection goes
    /// back to the pool without the handler and is as usable as before.
    pub(crate) fn read_cancellable<T>(
        &self,
        cancel: &CancelToken,
        f: impl FnOnce(&Connection) -> R<T>,
    ) -> Result<T> {
        cancel.check()?;
        self.with_reader_mut(|conn| {
            let token = cancel.clone();
            conn.progress_handler(CANCEL_CHECK_OPS, Some(move || token.is_cancelled()))
                .map_err(sql_err)?;
            let result = f(conn).map_err(Error::from);
            conn.progress_handler(0, None::<fn() -> bool>)
                .map_err(sql_err)?;
            match result {
                // A statement that finished just as the token was set still
                // belongs to a superseded request.
                Ok(_) if cancel.is_cancelled() => Err(Error::Cancelled),
                other => other,
            }
        })
    }

    /// Open one pooled reader ahead of time. The first read otherwise pays
    /// for opening the file, the pragmas and reading the schema (about a
    /// third of a millisecond); the app calls this from a background thread
    /// right after `open` so the first page query finds a warm connection.
    pub fn warm_reader(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let conn = open_reader(path)?;
        // Reading the schema is the expensive part of a new connection.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |_| Ok(()))
            .map_err(sql_err)?;
        let mut readers = self.readers.lock();
        if readers.len() < MAX_IDLE_READERS {
            readers.push(conn);
        }
        Ok(())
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

/// Virtual-machine steps between two looks at the cancel token. A step is
/// well under a microsecond, so a cancelled query stops within a fraction of
/// a millisecond while the check itself stays unmeasurable.
const CANCEL_CHECK_OPS: std::ffi::c_int = 1_000;

fn open_reader(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(sql_err)?;
    configure(&conn, true)?;
    Ok(conn)
}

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
    if !read_only {
        // Give the log's disk space back after a checkpoint instead of
        // keeping the high-water mark of the largest sync forever.
        conn.query_row("PRAGMA journal_size_limit = 16777216", [], |_| Ok(()))
            .map_err(sql_err)?;
    }
    conn.set_prepared_statement_cache_capacity(128);
    Ok(())
}

/// Best-effort WAL checkpoint; a busy reader only means "later".
fn checkpoint(conn: &Connection, mode: &str) {
    if let Err(e) = conn.query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |_| Ok(())) {
        tracing::debug!(error = %e, "wal checkpoint skipped");
    }
}

/// Bring the schema up to date. Returns whether anything was migrated.
fn migrate(conn: &Connection) -> Result<bool> {
    let current: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(sql_err)?;
    if current as usize > MIGRATIONS.len() {
        return Err(Error::Storage(format!(
            "database schema version {current} is newer than this build supports ({})",
            MIGRATIONS.len()
        )));
    }
    for (index, migration) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let version = index as u32 + 1;
        let failed = |e: String| Error::Storage(format!("migration to v{version} failed: {e}"));
        let run = || -> R<()> {
            conn.execute_batch(&format!("BEGIN IMMEDIATE;\n{}", migration.sql))?;
            if let Some(then) = migration.then {
                then(conn)?;
            }
            conn.execute_batch(&format!("PRAGMA user_version = {version};\nCOMMIT;"))?;
            Ok(())
        };
        if let Err(e) = run() {
            // Leave the file exactly as it was (the transaction may or may
            // not have been opened).
            let _ = conn.execute_batch("ROLLBACK");
            return Err(failed(Error::from(e).to_string()));
        }
        tracing::info!(version, "applied database migration");
    }
    Ok(current as usize != MIGRATIONS.len())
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
