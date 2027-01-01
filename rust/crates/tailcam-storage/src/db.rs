//! Database connections for the storage layer.
//!
//! The Python service gives every thread its own SQLite connection, and its
//! write paths depend on that: a transfer chunk is written and fsynced, and a
//! whole file is hashed, inside one `BEGIN IMMEDIATE` transaction. SQLite's
//! own lock then decides who waits: other writers wait up to the busy timeout
//! (5 s) and fail with "database is locked", readers are never blocked (WAL).
//!
//! One shared connection behind a mutex would change that: every reader in
//! the process would queue behind a multi-gigabyte hash. So this module keeps
//! Python's arrangement. An operation borrows a connection for as long as it
//! runs; everything the same thread does meanwhile, however deeply nested,
//! uses that same connection and therefore sees the open transaction, exactly
//! as code sharing a thread-local connection does. When the outermost borrow
//! ends the connection goes back to a small idle pool instead of staying with
//! the thread, because worker threads here are pooled and short-lived.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use rusqlite::Connection;

use crate::error::Result;

/// The storage tables, verbatim from `storage/catalog.py` and
/// `storage/migration.py`. `CREATE TABLE IF NOT EXISTS`: a database a Python
/// node already populated is opened as it is.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS storage_locations (
    id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, active INTEGER NOT NULL, data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS storage_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS storage_artifacts (
    id TEXT PRIMARY KEY, owner TEXT NOT NULL, origin TEXT NOT NULL, camera TEXT NOT NULL,
    kind TEXT NOT NULL, state TEXT NOT NULL, created REAL NOT NULL, data TEXT NOT NULL,
    local_path TEXT, location TEXT, size INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS storage_artifact_filter
ON storage_artifacts(origin,camera,kind,created DESC,id);
CREATE TABLE IF NOT EXISTS storage_aliases (
    namespace TEXT NOT NULL, legacy_id TEXT NOT NULL, variant TEXT NOT NULL,
    artifact_id TEXT NOT NULL, PRIMARY KEY(namespace,legacy_id,variant)
);
CREATE TABLE IF NOT EXISTS storage_copies (
    artifact_id TEXT NOT NULL, location TEXT NOT NULL, path TEXT NOT NULL,
    size INTEGER NOT NULL, PRIMARY KEY(artifact_id,location)
);
CREATE TABLE IF NOT EXISTS storage_changes (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT, artifact_id TEXT NOT NULL, data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS storage_reservations (
    id TEXT PRIMARY KEY, location TEXT NOT NULL, bytes INTEGER NOT NULL CHECK(bytes>=0),
    category TEXT NOT NULL, path TEXT, created REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS storage_transfers (
    id TEXT PRIMARY KEY, origin TEXT NOT NULL, idempotency_key TEXT NOT NULL,
    artifact_id TEXT NOT NULL, manifest TEXT NOT NULL, data TEXT NOT NULL,
    location TEXT NOT NULL, UNIQUE(origin,idempotency_key), UNIQUE(artifact_id,location)
);
CREATE TABLE IF NOT EXISTS storage_outbound (
    id TEXT PRIMARY KEY, artifact_id TEXT NOT NULL UNIQUE, data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS storage_migrations (id TEXT PRIMARY KEY, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS storage_migration_previews (id TEXT PRIMARY KEY, data TEXT NOT NULL);
";

/// Idle connections kept open between operations.
const MAX_IDLE: usize = 4;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// The connection each database is lending this thread right now.
    static BORROWED: RefCell<Vec<(u64, Rc<Connection>)>> = const { RefCell::new(Vec::new()) };
}

/// One SQLite database file, opened as many times as there are operations in
/// progress on it.
pub struct Db {
    id: u64,
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
}

/// Ends a thread's loan when the outermost [`Db::with`] returns or unwinds.
struct Loan<'a>(&'a Db);

impl Drop for Loan<'_> {
    fn drop(&mut self) {
        let lent = BORROWED.with(|borrowed| {
            let mut borrowed = borrowed.borrow_mut();
            let index = borrowed.iter().position(|(id, _)| *id == self.0.id)?;
            Some(borrowed.swap_remove(index).1)
        });
        // Every nested borrow has returned by now, so this is the last handle.
        let Some(Ok(conn)) = lent.map(Rc::try_unwrap) else { return };
        // A transaction still open here was abandoned by a panic; it must not
        // be handed to the next borrower.
        if !conn.is_autocommit() && conn.execute_batch("ROLLBACK").is_err() {
            return;
        }
        let mut idle = self.0.idle.lock();
        if idle.len() < MAX_IDLE {
            idle.push(conn);
        }
    }
}

impl Db {
    /// The database at `path`, with the storage tables present.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db = Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            path: path.as_ref().to_path_buf(),
            idle: Mutex::new(Vec::new()),
        };
        db.with(|conn| Ok(conn.execute_batch(SCHEMA)?))?;
        Ok(db)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn connect(&self) -> Result<Connection> {
        let conn = Connection::open(&self.path)?;
        // Python's sqlite3 module waits 5 s on a locked database by default.
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(conn)
    }

    fn borrowed(&self) -> Option<Rc<Connection>> {
        BORROWED.with(|borrowed| {
            borrowed.borrow().iter().find(|(id, _)| *id == self.id).map(|(_, conn)| conn.clone())
        })
    }

    /// Run `body` with this thread's connection to the database: the one an
    /// enclosing call already holds, otherwise one borrowed for the duration.
    pub fn with<T>(&self, body: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        if let Some(conn) = self.borrowed() {
            return body(&conn);
        }
        // Declared first so that it is dropped last, after `conn` below.
        let loan = Loan(self);
        let pooled = self.idle.lock().pop();
        let conn = Rc::new(match pooled {
            Some(conn) => conn,
            None => self.connect()?,
        });
        BORROWED.with(|borrowed| borrowed.borrow_mut().push((self.id, conn.clone())));
        let result = body(&conn);
        drop(conn);
        drop(loan);
        result
    }

    /// Run `body` inside `BEGIN IMMEDIATE`: commit if it succeeds, roll back
    /// if it fails or panics.
    ///
    /// IMMEDIATE takes the write lock at once instead of on the first write,
    /// so two operations that each read and then write (reserve space, check
    /// a quota, advance an offset) cannot both read the old state. Whatever
    /// `body` does on this thread, file I/O included, happens with that lock
    /// held; that is the point, not an accident.
    pub fn transaction<T>(&self, body: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        struct Rollback<'a>(Option<&'a Connection>);
        impl Drop for Rollback<'_> {
            fn drop(&mut self) {
                if let Some(conn) = self.0.take() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
            }
        }

        self.with(|conn| {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let mut guard = Rollback(Some(conn));
            let value = body(conn)?;
            conn.execute_batch("COMMIT")?;
            guard.0 = None;
            Ok(value)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use rusqlite::OptionalExtension;

    fn temp_db() -> (PathBuf, Db) {
        let path =
            std::env::temp_dir().join(format!("tailcam-storage-db-{}.db", uuid::Uuid::new_v4()));
        let db = Db::open(&path).unwrap();
        (path, db)
    }

    fn cleanup(path: &Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    fn setting(db: &Db, key: &str) -> Option<String> {
        db.with(|conn| {
            Ok(conn
                .query_row("SELECT value FROM storage_settings WHERE key=?1", [key], |row| {
                    row.get(0)
                })
                .optional()?)
        })
        .unwrap()
    }

    #[test]
    fn nested_use_shares_the_open_transaction() {
        let (path, db) = temp_db();
        db.transaction(|conn| {
            conn.execute("INSERT INTO storage_settings VALUES('a','1')", [])?;
            // A nested borrow on this thread sees the uncommitted row.
            assert_eq!(setting(&db, "a").as_deref(), Some("1"));
            Ok(())
        })
        .unwrap();
        assert_eq!(setting(&db, "a").as_deref(), Some("1"));
        // The loan ended: nothing is left with the thread.
        assert!(db.borrowed().is_none());
        assert_eq!(db.idle.lock().len(), 1);
        cleanup(&path);
    }

    #[test]
    fn a_failed_transaction_leaves_nothing_behind() {
        let (path, db) = temp_db();
        let result: Result<()> = db.transaction(|conn| {
            conn.execute("INSERT INTO storage_settings VALUES('a','1')", [])?;
            Err(Error::value("stop"))
        });
        assert!(result.is_err());
        assert_eq!(setting(&db, "a"), None);
        // The connection is usable again, including for another transaction.
        db.transaction(|conn| {
            conn.execute("INSERT INTO storage_settings VALUES('b','2')", [])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(setting(&db, "b").as_deref(), Some("2"));
        cleanup(&path);
    }

    #[test]
    fn a_panic_inside_a_transaction_rolls_back() {
        let (path, db) = temp_db();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<()> = db.transaction(|conn| {
                conn.execute("INSERT INTO storage_settings VALUES('a','1')", [])?;
                panic!("simulated bug");
            });
        }));
        assert!(outcome.is_err());
        assert_eq!(setting(&db, "a"), None);
        assert!(db.borrowed().is_none());
        cleanup(&path);
    }

    #[test]
    fn readers_on_other_threads_do_not_wait_for_a_writer() {
        let (path, db) = temp_db();
        db.transaction(|conn| {
            conn.execute("INSERT INTO storage_settings VALUES('a','1')", [])?;
            // Another thread reads at once, and does not see the open write.
            let seen =
                std::thread::scope(|scope| scope.spawn(|| setting(&db, "a")).join().unwrap());
            assert_eq!(seen, None);
            Ok(())
        })
        .unwrap();
        cleanup(&path);
    }

    #[test]
    fn a_second_handle_on_the_same_file_is_a_separate_connection() {
        let (path, db) = temp_db();
        let other = Db::open(&path).unwrap();
        db.transaction(|conn| {
            conn.execute("INSERT INTO storage_settings VALUES('a','1')", [])?;
            assert_eq!(setting(&other, "a"), None);
            Ok(())
        })
        .unwrap();
        assert_eq!(setting(&other, "a").as_deref(), Some("1"));
        cleanup(&path);
    }
}
