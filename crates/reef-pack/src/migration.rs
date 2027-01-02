//! The migrator's record (ADR 0128, amendment of 2026-12-29): which git commit or tree was
//! converted to which Reef object, and whether the two were checked to be a pair. It is kept
//! beside the store, in `migration.sqlite3`.
//!
//! It grants nothing. Only `git_map` pairs a git id with a Reef object, so no reader may treat
//! a row here, checked or not, as evidence that something passed. It does say what an id
//! Reef recorded before the migration names, which is enough to refuse, protect or show
//! (amendment of 2027-01-01). A row is a memo: it commits after the object it names is
//! durable, and like a `git_map` row it says nothing about whether the object is still here.

use std::path::Path;
use std::sync::{Mutex, PoisonError};

use reef_objects::ObjectId;
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::cache::{CacheError, sync_dir};
use crate::gitmap::MapKind;
use crate::index::{self, Sharing};

/// The record's file in a store directory.
const FILE: &str = "migration.sqlite3";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS converted (
  kind    INTEGER NOT NULL,
  git_id  BLOB    NOT NULL,
  reef_id BLOB    NOT NULL,
  checked INTEGER NOT NULL,
  PRIMARY KEY (kind, git_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS converted_reef ON converted(kind, reef_id);
";

/// One converted object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Converted {
    /// What kind of object the pair is.
    pub kind: MapKind,
    /// The git object id, 20 or 32 bytes.
    pub git_id: Vec<u8>,
    /// The Reef object it was converted to.
    pub reef_id: ObjectId,
    /// Whether git's id, recomputed from the Reef object and everything below it, was the
    /// git id. A record of what the migrator found, not a grant: see the module.
    pub checked: bool,
}

/// The migrator's record in one store directory.
#[derive(Debug)]
pub struct MigrationRecord {
    conn: Mutex<Connection>,
}

impl MigrationRecord {
    /// Opens the record in the store directory `dir`, creating it when absent, with the
    /// object index's durability: a committed transaction survives a power loss. No other
    /// process may have the directory open: the record is the migrator's, which holds it.
    pub fn open(dir: &Path) -> Result<Self, CacheError> {
        let conn = index::connect_as(&dir.join(FILE), Sharing::Unshared)?;
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        conn.execute_batch(SCHEMA)?;
        sync_dir(dir)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// The record in the store directory `dir`, if the store has one: a repository that was
    /// migrated. Nothing is created, and others may read it meanwhile.
    pub(crate) fn existing(dir: &Path) -> Result<Option<Self>, CacheError> {
        let path = dir.join(FILE);
        if !path.try_exists()? {
            return Ok(None);
        }
        Ok(Some(Self {
            conn: Mutex::new(index::connect(&path)?),
        }))
    }

    /// The git ids of `kind` that were converted to `reef_id`.
    pub fn git_ids(&self, kind: MapKind, reef_id: &ObjectId) -> Result<Vec<Vec<u8>>, CacheError> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let mut statement =
            conn.prepare_cached("SELECT git_id FROM converted WHERE kind = ?1 AND reef_id = ?2")?;
        let ids = statement
            .query_map(
                params![kind.as_u8(), reef_id.as_bytes().as_slice()],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// The Reef object the git object `git_id` of `kind` was converted to, if it was.
    pub fn get(&self, kind: MapKind, git_id: &[u8]) -> Result<Option<Converted>, CacheError> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let row: Option<(Vec<u8>, bool)> = conn
            .query_row(
                "SELECT reef_id, checked FROM converted WHERE kind = ?1 AND git_id = ?2",
                params![kind.as_u8(), git_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(reef_id, checked)| {
            let reef_id = ObjectId::from_bytes(&reef_id).map_err(|_| {
                CacheError::Corrupt("a migration record id is not 32 bytes".to_owned())
            })?;
            Ok(Converted {
                kind,
                git_id: git_id.to_vec(),
                reef_id,
                checked,
            })
        })
        .transpose()
    }

    /// How many rows the record holds.
    pub fn count(&self) -> Result<u64, CacheError> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let rows: i64 = conn.query_row("SELECT count(*) FROM converted", [], |row| row.get(0))?;
        Ok(rows.unsigned_abs())
    }

    /// Writes `rows` in one transaction, replacing any row for the same git object. The
    /// objects they name must already be durable: flush their cache first.
    pub fn put(&self, rows: &[Converted]) -> Result<(), CacheError> {
        let mut conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let transaction = conn.transaction()?;
        {
            let mut insert = transaction.prepare(
                "INSERT OR REPLACE INTO converted (kind, git_id, reef_id, checked) \
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for row in rows {
                insert.execute(params![
                    row.kind.as_u8(),
                    row.git_id,
                    row.reef_id.as_bytes().as_slice(),
                    row.checked,
                ])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }
}

/// Copies the record in the store directory `dir`, if there is one, into `dest` with
/// SQLite's backup API.
pub(crate) fn backup(dir: &Path, dest: &Path) -> Result<(), CacheError> {
    let source = dir.join(FILE);
    if !source.try_exists()? {
        return Ok(());
    }
    let source = index::connect(&source)?;
    let mut target = index::connect(&dest.join(FILE))?;
    let backup = rusqlite::backup::Backup::new(&source, &mut target)?;
    // One step, as the index's copy is made.
    if backup.step(-1)? != rusqlite::backup::StepResult::Done {
        return Err(CacheError::Busy(
            "the migration record's backup did not finish in one step; run the backup again"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Runs SQLite's own check over the object index and the migrator's record in the store
/// directory `dir`. A read by id answers from one b-tree, so a damaged one of the others shows
/// only here. No other process may have the directory open.
pub fn check_databases(dir: &Path) -> Result<(), CacheError> {
    for file in ["index.sqlite3", FILE] {
        let conn = index::connect_as(&dir.join(file), Sharing::Unshared)?;
        let found: String = conn.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?;
        if found != "ok" {
            return Err(CacheError::Corrupt(format!("{file}: {found}")));
        }
    }
    Ok(())
}
