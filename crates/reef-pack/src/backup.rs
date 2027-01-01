//! Backups of the local cache: the index with SQLite's backup API, then each listed pack up to
//! the copied index's length (ADR 0128 decision 11). Every file and the directories naming them
//! are synced before the backup is reported, so a power loss cannot take part of it.

use std::io::Read as _;
use std::path::Path;

use crate::cache::{CacheError, ObjectCache};
use crate::hook::{self, HookPoint};
use crate::index;

/// What one [`ObjectCache::backup_to`] call copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupStats {
    /// Packs copied.
    pub packs: u64,
    /// Payload and header bytes copied across those packs.
    pub bytes: u64,
}

pub(crate) fn backup_to(cache: &ObjectCache, dest: &Path) -> Result<BackupStats, CacheError> {
    cache.flush()?;
    // One level at a time: a `dest` whose parent went away is not made again.
    for dir in [dest.to_owned(), dest.join("packs")] {
        match std::fs::create_dir(&dir) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(error.into());
            }
            _ => {}
        }
    }
    let format = cache.dir.join("format");
    if format.exists() {
        let copy = dest.join("format");
        std::fs::copy(&format, &copy)?;
        std::fs::File::open(&copy)?.sync_all()?;
    }
    let dest_index = dest.join("index.sqlite3");
    {
        let source = cache.index.conn();
        let mut target = index::connect(&dest_index)?;
        let backup = rusqlite::backup::Backup::new(&source, &mut target)?;
        // Copy in one step: one read transaction over the source. In WAL
        // mode live writers keep committing meanwhile, and unlike a chunked
        // run_to_completion, another connection's commit cannot restart the
        // copy from page 1.
        if backup.step(-1)? != rusqlite::backup::StepResult::Done {
            return Err(CacheError::Busy(
                "the index backup did not finish in one step; run the backup again".to_owned(),
            ));
        }
        drop(backup);
        target.execute_batch(
            "UPDATE objects SET on_store = 0; \
             DELETE FROM packs WHERE state = 2 \
             AND NOT EXISTS (SELECT 1 FROM objects WHERE objects.pack = packs.pack);",
        )?;
    }
    hook::hit(HookPoint::BackupAfterIndexCopy);
    crate::migration::backup(&cache.dir, dest)?;

    let pack_rows: Vec<(String, i64)> = {
        let conn = index::connect(&dest_index)?;
        let mut statement =
            conn.prepare("SELECT name, length FROM packs WHERE state != 2 ORDER BY pack")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut rows_out = Vec::new();
        for row in rows {
            rows_out.push(row?);
        }
        rows_out
    };
    let mut packs = 0u64;
    let mut bytes = 0u64;
    for (name, length) in pack_rows {
        let length = u64::try_from(length)
            .map_err(|_| CacheError::Corrupt("a pack length is negative".to_owned()))?;
        let source_path = cache.dir.join("packs").join(format!("{name}.pack"));
        let target_path = dest.join("packs").join(format!("{name}.pack"));
        let source = match std::fs::File::open(&source_path) {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(CacheError::Busy(format!(
                    "pack {name} was retired while the backup was running; run the backup again"
                )));
            }
            Err(error) => return Err(error.into()),
        };
        let mut limited = source.take(length);
        let mut target = std::fs::File::create(&target_path)?;
        let copied = std::io::copy(&mut limited, &mut target)?;
        if copied != length {
            return Err(CacheError::Corrupt(format!(
                "pack {name} has {copied} bytes, less than its index length {length}"
            )));
        }
        target.sync_data()?;
        packs = packs.saturating_add(1);
        bytes = bytes.saturating_add(copied);
    }
    crate::cache::sync_dir(&dest.join("packs"))?;
    crate::cache::sync_dir(dest)?;
    Ok(BackupStats { packs, bytes })
}
