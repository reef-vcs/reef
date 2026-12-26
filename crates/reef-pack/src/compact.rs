//! Compaction of under-full sealed packs (ADR 0128 decision 10).

use std::fs::OpenOptions;
use std::os::unix::fs::FileExt as _;

use reef_objects::{ObjectId, kind_of};
use rusqlite::{Connection, params};

use crate::cache::{ActivePack, CacheError, LockedFile, ObjectCache, remove_file_synced};
use crate::hook::{self, HookPoint};
use crate::pack::{self, PACK_SEAL_BYTES, RecordReadError};

#[derive(Clone)]
struct LiveRow {
    id: ObjectId,
    offset: i64,
    stored: i64,
}

/// Restores `PRAGMA synchronous = NORMAL` on every exit, even an early return.
struct FullSync<'a> {
    conn: &'a Connection,
    active: bool,
}

impl<'a> FullSync<'a> {
    fn start(conn: &'a Connection) -> Result<Self, CacheError> {
        conn.execute_batch("PRAGMA synchronous = FULL")?;
        Ok(FullSync { conn, active: true })
    }

    fn finish(mut self) {
        self.active = false;
        let _ = self.conn.execute_batch("PRAGMA synchronous = NORMAL");
    }
}

impl Drop for FullSync<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.conn.execute_batch("PRAGMA synchronous = NORMAL");
        }
    }
}

fn restore_active_length(active: &mut ActivePack, length: i64) {
    let _ = active.file.set_len(u64::try_from(length).unwrap_or(0));
    let _ = active.file.sync_data();
}

pub(crate) fn compact(cache: &ObjectCache) -> Result<u32, CacheError> {
    let packs_dir = cache.dir.join("packs");
    crate::recover::run(&cache.index, &packs_dir)?;
    let mut compacted = 0u32;
    loop {
        let candidates: Vec<(i64, String)> = {
            let conn = cache.index.conn();
            let mut statement = conn.prepare(
                "SELECT pack, name FROM packs WHERE state = 1 AND live * 2 < length ORDER BY pack",
            )?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let mut candidates = Vec::new();
            for row in rows {
                candidates.push(row?);
            }
            candidates
        };
        let mut progressed = false;
        for (pack_id, name) in candidates {
            if compact_one(cache, &packs_dir, pack_id, &name)? {
                compacted = compacted.saturating_add(1);
                progressed = true;
                break;
            }
        }
        if !progressed {
            break;
        }
    }
    Ok(compacted)
}

#[allow(
    clippy::too_many_lines,
    reason = "one compaction sequence: lock, copy, sync, one full-sync transaction, unlink"
)]
fn compact_one(
    cache: &ObjectCache,
    packs_dir: &std::path::Path,
    pack_id: i64,
    name: &str,
) -> Result<bool, CacheError> {
    let old_path = packs_dir.join(format!("{name}.pack"));
    let mut old_file = match OpenOptions::new().read(true).write(true).open(&old_path) {
        Ok(file) => LockedFile::new(file),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    match old_file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    hook::hit(HookPoint::CompactionLockHeld);

    let rows: Vec<LiveRow> = {
        let conn = cache.index.conn();
        let mut statement =
            conn.prepare("SELECT id, offset, stored FROM objects WHERE pack = ?1 ORDER BY offset")?;
        let mapped = statement.query_map(params![pack_id], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut rows = Vec::new();
        for row in mapped {
            let (id, offset, stored) = row?;
            let id = ObjectId::from_bytes(&id)
                .map_err(|error| CacheError::Corrupt(format!("objects.id: {error}")))?;
            rows.push(LiveRow { id, offset, stored });
        }
        rows
    };

    let mut copies: Vec<(LiveRow, Vec<u8>, i64)> = Vec::new();
    let mut corrupt: Vec<LiveRow> = Vec::new();
    for row in rows {
        let offset = u64::try_from(row.offset)
            .map_err(|_| CacheError::Corrupt("negative object offset".to_owned()))?;
        let stored = u32::try_from(row.stored)
            .map_err(|_| CacheError::Corrupt("object stored length exceeds u32".to_owned()))?;
        match pack::read_record_from(&mut old_file, offset, stored, &row.id) {
            Ok(raw) => {
                kind_of(&raw)?;
                let record = pack::encode_record(&row.id, &raw)?;
                let new_stored = i64::try_from(record.len())
                    .map_err(|_| CacheError::Corrupt("a record exceeds i64".to_owned()))?;
                copies.push((row, record, new_stored));
            }
            Err(RecordReadError::Io(error)) => return Err(error.into()),
            Err(RecordReadError::Corrupt(reason)) => {
                tracing::warn!(
                    id = %row.id.hex(),
                    pack = %name,
                    "dropping a corrupt row while compacting: {reason}"
                );
                corrupt.push(row);
            }
        }
    }

    if copies.is_empty() {
        return retire_empty(cache, packs_dir, pack_id, &corrupt, &old_path);
    }

    let mut writer = cache
        .writer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.ensure_pack(&mut writer)?;
    let Some(active) = writer.pack.as_mut() else {
        return Err(CacheError::Corrupt("no active pack".to_owned()));
    };
    let base_length = active.length;
    let mut copied_bytes = 0i64;
    let mut new_rows: Vec<(LiveRow, i64, i64)> = Vec::with_capacity(copies.len());
    let copy_result = (|| -> Result<(), CacheError> {
        for (row, record, new_stored) in &copies {
            let new_offset = base_length.saturating_add(copied_bytes);
            let at = u64::try_from(new_offset)
                .map_err(|_| CacheError::Corrupt("negative object offset".to_owned()))?;
            active.file.write_all_at(record, at)?;
            copied_bytes = copied_bytes.saturating_add(*new_stored);
            new_rows.push((row.clone(), new_offset, *new_stored));
        }
        active.file.sync_data()?;
        Ok(())
    })();
    if let Err(error) = copy_result {
        restore_active_length(active, base_length);
        return Err(error);
    }
    hook::hit(HookPoint::CompactionCopied);

    let active_pack_id = active.pack_id;
    let conn = cache.index.conn();
    let full_sync = match FullSync::start(&conn) {
        Ok(guard) => guard,
        Err(error) => {
            restore_active_length(active, base_length);
            return Err(error);
        }
    };
    if let Err(error) = conn.execute_batch("BEGIN IMMEDIATE") {
        drop(full_sync);
        restore_active_length(active, base_length);
        return Err(error.into());
    }
    let body = (|| -> Result<(i64, i64), CacheError> {
        let mut moved_live = 0i64;
        for (old, new_offset, new_stored) in &new_rows {
            let changed = conn.execute(
                "UPDATE objects SET pack = ?1, offset = ?2, stored = ?3 \
                 WHERE id = ?4 AND pack = ?5 AND offset = ?6",
                params![
                    active_pack_id,
                    new_offset,
                    new_stored,
                    old.id.as_bytes().as_slice(),
                    pack_id,
                    old.offset
                ],
            )?;
            if changed == 1 {
                moved_live = moved_live.saturating_add(*new_stored);
            }
        }
        for old in &corrupt {
            conn.execute(
                "DELETE FROM objects WHERE id = ?1 AND pack = ?2 AND offset = ?3",
                params![old.id.as_bytes().as_slice(), pack_id, old.offset],
            )?;
        }
        let new_length = base_length.saturating_add(copied_bytes);
        conn.execute(
            "UPDATE packs SET length = ?1, live = live + ?2 WHERE pack = ?3",
            params![new_length, moved_live, active_pack_id],
        )?;
        conn.execute(
            "UPDATE packs SET state = 2, live = 0 WHERE pack = ?1",
            params![pack_id],
        )?;
        hook::hit(HookPoint::CompactionInsideTransaction);
        Ok((new_length, moved_live))
    })();
    let values = match body {
        Ok(values) => {
            if let Err(error) = conn.execute_batch("COMMIT") {
                let _ = conn.execute_batch("ROLLBACK");
                drop(full_sync);
                restore_active_length(active, base_length);
                return Err(error.into());
            }
            hook::hit(HookPoint::CompactionAfterCommit);
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
            full_sync.finish();
            values
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            drop(full_sync);
            restore_active_length(active, base_length);
            return Err(error);
        }
    };
    drop(conn);
    active.length = values.0;
    active.live = active.live.saturating_add(values.1);
    let needs_seal = active.length >= PACK_SEAL_BYTES;
    if needs_seal {
        cache.seal_active(&mut writer)?;
    }
    drop(writer);
    hook::hit(HookPoint::CompactionBeforeUnlink);
    remove_file_synced(packs_dir, &old_path)?;
    Ok(true)
}

fn retire_empty(
    cache: &ObjectCache,
    packs_dir: &std::path::Path,
    pack_id: i64,
    corrupt: &[LiveRow],
    old_path: &std::path::Path,
) -> Result<bool, CacheError> {
    let conn = cache.index.conn();
    let full_sync = FullSync::start(&conn)?;
    if let Err(error) = conn.execute_batch("BEGIN IMMEDIATE") {
        drop(full_sync);
        return Err(error.into());
    }
    let body = (|| -> Result<(), CacheError> {
        for old in corrupt {
            conn.execute(
                "DELETE FROM objects WHERE id = ?1 AND pack = ?2 AND offset = ?3",
                params![old.id.as_bytes().as_slice(), pack_id, old.offset],
            )?;
        }
        conn.execute(
            "UPDATE packs SET state = 2, live = 0 WHERE pack = ?1",
            params![pack_id],
        )?;
        hook::hit(HookPoint::CompactionInsideTransaction);
        Ok(())
    })();
    match body {
        Ok(()) => {
            if let Err(error) = conn.execute_batch("COMMIT") {
                let _ = conn.execute_batch("ROLLBACK");
                drop(full_sync);
                return Err(error.into());
            }
            hook::hit(HookPoint::CompactionAfterCommit);
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
            full_sync.finish();
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            drop(full_sync);
            return Err(error);
        }
    }
    drop(conn);
    hook::hit(HookPoint::CompactionBeforeUnlink);
    remove_file_synced(packs_dir, old_path)?;
    Ok(true)
}
