//! The SQLite object index (ADR 0128 decision 8): packs, objects, `file_sizes`, `git_map` and
//! `git_claims`.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use reef_objects::ObjectId;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};

use crate::cache::CacheError;

/// The index's `application_id`: `REEF` in ASCII.
const APPLICATION_ID: i32 = 0x5245_4546;
/// The index's schema version (`PRAGMA user_version`).
const USER_VERSION: i32 = 1;

const SCHEMA: &str = "
CREATE TABLE packs (
  pack     INTEGER PRIMARY KEY,
  name     TEXT NOT NULL UNIQUE,
  state    INTEGER NOT NULL,
  length   INTEGER NOT NULL,
  live     INTEGER NOT NULL
);
CREATE TABLE objects (
  id       BLOB PRIMARY KEY,
  kind     INTEGER NOT NULL,
  pack     INTEGER NOT NULL REFERENCES packs(pack),
  offset   INTEGER NOT NULL,
  stored   INTEGER NOT NULL,
  raw_len  INTEGER NOT NULL,
  added_at INTEGER NOT NULL,
  on_store INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX objects_pack ON objects(pack, offset);
CREATE TABLE file_sizes (
  id       BLOB PRIMARY KEY,
  size     INTEGER NOT NULL,
  source   INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE git_map (
  kind     INTEGER NOT NULL,
  git_id   BLOB NOT NULL,
  reef_id  BLOB NOT NULL,
  PRIMARY KEY (kind, git_id)
) WITHOUT ROWID;
CREATE INDEX git_map_reef ON git_map(reef_id);
CREATE TABLE git_claims (
  kind     INTEGER NOT NULL,
  git_id   BLOB NOT NULL,
  reef_id  BLOB NOT NULL,
  PRIMARY KEY (kind, git_id, reef_id)
) WITHOUT ROWID;
";

/// How often the `on_store` marks were cleared. Added to existing indexes on open, under the
/// same schema version: a build without it ignores the table.
const MARK_CLEARS: &str = "
CREATE TABLE IF NOT EXISTS mark_clears (
  id       INTEGER PRIMARY KEY CHECK (id = 0),
  clears   INTEGER NOT NULL
);
";

/// git's ids that this machine computed (R4.16), a cache: deleting it changes no id, and it
/// grants nothing. Added to existing indexes on open, like `mark_clears`.
const GIT_EXPORTS: &str = "
CREATE TABLE IF NOT EXISTS git_exports (
  kind     INTEGER NOT NULL,
  reef_id  BLOB NOT NULL,
  git_id   BLOB NOT NULL,
  PRIMARY KEY (kind, reef_id)
) WITHOUT ROWID;
";

/// One connection to `index.sqlite3`, shared under a mutex.
#[derive(Debug)]
pub(crate) struct Index {
    path: PathBuf,
    conn: Mutex<Connection>,
}

/// Whether other processes may have a database open at the same time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sharing {
    /// They may. In WAL mode SQLite then maps the log's index from a `-shm` file, and
    /// reading a map whose volume is gone kills the process with `SIGBUS`.
    Shared,
    /// They may not: SQLite's `unix-excl` VFS locks them out, and keeps the log's index in
    /// memory, so nothing of the database is mapped.
    Unshared,
}

/// Opens an index database at `path` with the pragmas every connection needs.
pub(crate) fn connect(path: &Path) -> Result<Connection, CacheError> {
    connect_as(path, Sharing::Shared)
}

/// [`connect`], saying whether other processes may open it too.
pub(crate) fn connect_as(path: &Path, sharing: Sharing) -> Result<Connection, CacheError> {
    let conn = match sharing {
        Sharing::Shared => Connection::open(path)?,
        Sharing::Unshared => {
            Connection::open_with_flags_and_vfs(path, OpenFlags::default(), "unix-excl")?
        }
    };
    configure(&conn)?;
    Ok(conn)
}

impl Index {
    /// Creates a new index database at `path` with ADR 0128 decision 8's pragmas and schema.
    pub(crate) fn create_at(path: &Path, sharing: Sharing) -> Result<Index, CacheError> {
        let conn = connect_as(path, sharing)?;
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        conn.pragma_update(None, "application_id", APPLICATION_ID)?;
        conn.pragma_update(None, "user_version", USER_VERSION)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        if let Err(error) = conn
            .execute_batch(SCHEMA)
            .and_then(|()| conn.execute_batch(MARK_CLEARS))
            .and_then(|()| conn.execute_batch(GIT_EXPORTS))
        {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(error.into());
        }
        conn.execute_batch("COMMIT")?;
        Ok(Index {
            path: path.to_path_buf(),
            conn: Mutex::new(conn),
        })
    }

    /// Checkpoints the WAL into the main file, closes the connection and syncs the file, so it
    /// can be renamed into place atomically.
    pub(crate) fn finish(self) -> Result<(), CacheError> {
        let Index { path, conn } = self;
        let conn = conn
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        drop(conn);
        if path.exists() {
            File::open(&path)?.sync_all()?;
        }
        Ok(())
    }

    /// Opens an existing index database in `dir`.
    pub(crate) fn open(dir: &Path, sharing: Sharing) -> Result<Index, CacheError> {
        let path = dir.join("index.sqlite3");
        if !path.exists() {
            return Err(CacheError::MissingIndex(format!(
                "{} is missing; rebuild it with ObjectCache::rebuild_index",
                path.display()
            )));
        }
        let conn = connect_as(&path, sharing)?;
        let application_id: i32 = conn.query_row("PRAGMA application_id", [], |row| row.get(0))?;
        let user_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if application_id != APPLICATION_ID || user_version != USER_VERSION {
            return Err(CacheError::UnsupportedFormat(format!(
                "index application_id {application_id:#x}, user_version {user_version}"
            )));
        }
        conn.execute_batch(MARK_CLEARS)?;
        conn.execute_batch(GIT_EXPORTS)?;
        Ok(Index {
            path,
            conn: Mutex::new(conn),
        })
    }

    /// Locks the index connection.
    pub(crate) fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs `body` inside one `BEGIN IMMEDIATE` transaction, rolling back on any error.
    pub(crate) fn immediate<T>(
        &self,
        body: impl FnOnce(&Connection) -> Result<T, CacheError>,
    ) -> Result<T, CacheError> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        match body(&conn) {
            Ok(value) => {
                if let Err(error) = conn.execute_batch("COMMIT") {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(error.into());
                }
                #[cfg(feature = "testing")]
                crate::testing::count_transaction();
                Ok(value)
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    /// The connection's `PRAGMA synchronous` value (2 is FULL), for the durability test.
    #[cfg(feature = "testing")]
    pub(crate) fn synchronous(&self) -> i64 {
        self.conn()
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap_or(-1)
    }

    /// The connection's `fullfsync` and `checkpoint_fullfsync` values, for the durability test.
    #[cfg(feature = "testing")]
    pub(crate) fn fullfsync(&self) -> (i64, i64) {
        let conn = self.conn();
        let full = conn
            .query_row("PRAGMA fullfsync", [], |row| row.get(0))
            .unwrap_or(-1);
        let checkpoint = conn
            .query_row("PRAGMA checkpoint_fullfsync", [], |row| row.get(0))
            .unwrap_or(-1);
        (full, checkpoint)
    }

    /// Whether `id` has a row in `objects`.
    pub(crate) fn exists(&self, id: &ObjectId) -> Result<bool, CacheError> {
        let conn = self.conn();
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM objects WHERE id = ?1",
                params![id.as_bytes().as_slice()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }
}

fn configure(conn: &Connection) -> Result<(), CacheError> {
    conn.busy_timeout(Duration::from_millis(5_000))?;
    // On macOS, synchronous = FULL ends in fsync(), which does not flush the drive's write cache;
    // fullfsync selects F_FULLFSYNC there. Both pragmas are no-ops on other platforms.
    conn.execute_batch(
        "PRAGMA synchronous = FULL; PRAGMA fullfsync = ON; PRAGMA checkpoint_fullfsync = ON; \
         PRAGMA foreign_keys = ON;",
    )?;
    Ok(())
}

#[cfg(test)]
mod helpers {
    use reef_objects::ObjectId;
    use reef_objects::object::{Entry, EntryValue, Object, Tree};

    pub(super) fn blob(content: &[u8]) -> (ObjectId, Vec<u8>) {
        let mut encoding = vec![1];
        encoding.extend_from_slice(content);
        (ObjectId::of(&encoding), encoding)
    }

    pub(super) fn tree(name: &str, id: ObjectId, size: u64) -> Vec<u8> {
        let mut encoding = Vec::new();
        Object::Tree(Tree {
            entries: vec![Entry {
                name,
                value: EntryValue::File {
                    id,
                    executable: false,
                    size,
                },
                git_mode: None,
            }],
        })
        .encode(&mut encoding);
        encoding
    }

    pub(super) fn source(dir: &std::path::Path, id: ObjectId) -> Option<(i64, i64)> {
        let conn = rusqlite::Connection::open(dir.join("index.sqlite3")).unwrap();
        conn.query_row(
            "SELECT size, source FROM file_sizes WHERE id = ?1",
            [id.as_bytes().as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
    }
}

#[cfg(test)]
#[test]
fn sizes_come_only_from_trusted_trees() {
    use reef_objects::{ObjectId, decode};

    use crate::ObjectCache;

    use crate::index::helpers::{blob, source, tree};

    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();
    let (blob_id, blob_encoding) = blob(b"hello");

    let untrusted = tree("a", blob_id, 123);
    cache.insert(&untrusted, false).unwrap();
    cache.flush().unwrap();
    assert_eq!(cache.file_size(&blob_id).unwrap(), None);

    let complete = tree("b", blob_id, 999);
    cache.insert(&complete, true).unwrap();
    cache.flush().unwrap();
    assert_eq!(cache.file_size(&blob_id).unwrap(), Some(999));
    assert_eq!(source(dir.path(), blob_id), Some((999, 2)));

    // Content replaces a tree-derived size with source 1, and a later tree does not undo it.
    cache.insert(&blob_encoding, false).unwrap();
    cache.flush().unwrap();
    assert_eq!(cache.file_size(&blob_id).unwrap(), Some(5));
    assert_eq!(source(dir.path(), blob_id), Some((5, 1)));
    let complete_again = tree("c", blob_id, 777);
    cache.insert(&complete_again, true).unwrap();
    cache.flush().unwrap();
    assert_eq!(cache.file_size(&blob_id).unwrap(), Some(5));
    assert_eq!(source(dir.path(), blob_id), Some((5, 1)));

    // A tree this machine wrote records its sizes even when it is not on the store.
    let (local_id, local_encoding) = blob(b"written here");
    let own_tree = tree("own", local_id, local_encoding.len() as u64 - 1);
    assert!(decode(&own_tree).is_ok());
    cache.insert_local(&own_tree, false).unwrap();
    cache.flush().unwrap();
    assert_eq!(cache.file_size(&local_id).unwrap(), Some(12));
    assert_eq!(source(dir.path(), local_id), Some((12, 2)));
    assert!(
        !cache
            .stat(&ObjectId::of(&own_tree))
            .unwrap()
            .unwrap()
            .on_store
    );
}
