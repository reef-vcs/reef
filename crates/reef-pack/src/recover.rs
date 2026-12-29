//! Crash recovery under pack locks (ADR 0128 decision 9): only a pack whose lock this instance
//! can take is scanned, truncated, sealed or unlinked.

use std::collections::HashSet;
use std::fs::{OpenOptions, TryLockError};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use reef_objects::{Kind, ObjectId, kind_of};
use rusqlite::{OptionalExtension as _, params};

use crate::cache::{CacheError, LockedFile, now_ms};
use crate::index::Index;
use crate::pack::{self, RECORD_HEADER_LEN};

/// Recovers the packs in `packs_dir` whose locks are free.
pub(crate) fn run(index: &Index, packs_dir: &Path) -> Result<(), CacheError> {
    std::fs::create_dir_all(packs_dir)?;
    let mut names: Vec<String> = std::fs::read_dir(packs_dir)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, io::Error>>()?;
    names.sort();
    for name in names {
        if name.strip_suffix(".pack.tmp").is_some() {
            recover_tmp(packs_dir, &name)?;
        } else if name.strip_suffix(".pack").is_some() {
            recover_pack(index, packs_dir, &name)?;
        }
    }
    // Retired packs never keep object rows; once their file is gone the row is plain garbage.
    index.immediate(|conn| {
        conn.execute(
            "DELETE FROM packs WHERE state = 2 \
             AND NOT EXISTS (SELECT 1 FROM objects WHERE objects.pack = packs.pack)",
            [],
        )?;
        Ok(())
    })?;
    Ok(())
}

fn recover_tmp(packs_dir: &Path, name: &str) -> Result<(), CacheError> {
    let path = packs_dir.join(name);
    let file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => LockedFile::new(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    match file.try_lock() {
        Ok(()) => crate::cache::remove_file_synced(packs_dir, &path),
        Err(TryLockError::WouldBlock) => Ok(()),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

struct PackRow {
    pack: i64,
    state: i64,
    length: i64,
}

#[allow(
    clippy::too_many_lines,
    reason = "recovery's whole lock, length check, tail scan and truncation order"
)]
fn recover_pack(index: &Index, packs_dir: &Path, name: &str) -> Result<(), CacheError> {
    let pack_name = name.strip_suffix(".pack").unwrap_or(name);
    let path = packs_dir.join(name);
    let mut file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => LockedFile::new(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    let row: Option<PackRow> = {
        let conn = index.conn();
        conn.query_row(
            "SELECT pack, state, length FROM packs WHERE name = ?1",
            params![pack_name],
            |row| {
                Ok(PackRow {
                    pack: row.get(0)?,
                    state: row.get(1)?,
                    length: row.get(2)?,
                })
            },
        )
        .optional()?
    };
    let Some(row) = row else {
        crate::cache::remove_file_synced(packs_dir, &path)?;
        return Ok(());
    };
    if row.state == 2 {
        crate::cache::remove_file_synced(packs_dir, &path)?;
        index.immediate(|conn| {
            conn.execute(
                "DELETE FROM packs WHERE pack = ?1 AND state = 2 \
                 AND NOT EXISTS (SELECT 1 FROM objects WHERE objects.pack = packs.pack)",
                params![row.pack],
            )?;
            Ok(())
        })?;
        return Ok(());
    }
    let file_len = i64::try_from(file.metadata()?.len())
        .map_err(|_| CacheError::Corrupt("a pack exceeds i64 bytes".to_owned()))?;
    if file_len < row.length {
        tracing::error!(
            pack = %name,
            indexed = row.length,
            file_len,
            "a pack is shorter than its index length; its rows past the end are lost"
        );
        let new_length = file_len.max(0);
        index.immediate(|conn| {
            let mut removed = 0i64;
            let mut ids = Vec::new();
            {
                let mut statement =
                    conn.prepare("SELECT id, offset, stored FROM objects WHERE pack = ?1")?;
                let rows = statement.query_map(params![row.pack], |line| {
                    Ok((
                        line.get::<_, Vec<u8>>(0)?,
                        line.get::<_, i64>(1)?,
                        line.get::<_, i64>(2)?,
                    ))
                })?;
                for line in rows {
                    let (id, offset, stored) = line?;
                    if offset < i64::try_from(pack::PACK_HEADER_LEN).unwrap_or(32)
                        || stored < 0
                        || offset.saturating_add(stored) > new_length
                    {
                        ids.push((id, stored));
                    }
                }
            }
            for (id, stored) in ids {
                conn.execute("DELETE FROM objects WHERE id = ?1", params![id])?;
                removed = removed.saturating_add(stored);
            }
            conn.execute(
                "UPDATE packs SET length = ?1, live = MAX(live - ?2, 0), state = 1 \
                 WHERE pack = ?3",
                params![new_length, removed, row.pack],
            )?;
            Ok(())
        })?;
        return Ok(());
    }
    if file_len == row.length {
        index.immediate(|conn| {
            conn.execute(
                "UPDATE packs SET state = 1 WHERE pack = ?1",
                params![row.pack],
            )?;
            Ok(())
        })?;
        return Ok(());
    }

    // The file is longer than the index covers: scan the tail from `row.length`.
    let now = now_ms();
    let mut pos = row.length;
    let mut recovered: Vec<(ObjectId, Kind, i64, i64, i64)> = Vec::new();
    loop {
        if pos >= file_len {
            break;
        }
        let remaining = file_len - pos;
        if remaining < i64::try_from(RECORD_HEADER_LEN).unwrap_or(48) {
            break;
        }
        if file
            .seek(SeekFrom::Start(u64::try_from(pos).unwrap_or(0)))
            .is_err()
        {
            break;
        }
        let mut header_bytes = [0u8; RECORD_HEADER_LEN];
        if file.read_exact(&mut header_bytes).is_err() {
            break;
        }
        let Ok(header) = pack::parse_record_header(&header_bytes) else {
            break;
        };
        let stored_len = usize::try_from(header.stored_len).unwrap_or(usize::MAX);
        let record_len = i64::try_from(RECORD_HEADER_LEN)
            .unwrap_or(48)
            .saturating_add(i64::from(header.stored_len));
        if remaining < record_len {
            break;
        }
        let mut payload = vec![0u8; stored_len];
        if file.read_exact(&mut payload).is_err() {
            break;
        }
        let Ok(raw) = pack::decode_record(&header, &payload, &header.id) else {
            break;
        };
        let Ok(kind) = kind_of(&raw) else {
            break;
        };
        recovered.push((header.id, kind, pos, record_len, i64::from(header.raw_len)));
        pos = pos.saturating_add(record_len);
    }
    let new_length = pos;
    // The dead writer may not have synced these records, and a row must not outlast its bytes.
    file.sync_data()?;
    let mut added_live = 0i64;
    index.immediate(|conn| {
        for (id, kind, offset, stored, raw_len) in &recovered {
            let changed = conn.execute(
                "INSERT OR IGNORE INTO objects \
                 (id, kind, pack, offset, stored, raw_len, added_at, on_store) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                params![
                    id.as_bytes().as_slice(),
                    i64::from(kind.byte()),
                    row.pack,
                    offset,
                    stored,
                    raw_len,
                    now
                ],
            )?;
            if changed == 1 {
                added_live = added_live.saturating_add(*stored);
            }
        }
        conn.execute(
            "UPDATE packs SET length = ?1, live = live + ?2, state = 1 WHERE pack = ?3",
            params![new_length, added_live, row.pack],
        )?;
        Ok(())
    })?;
    if new_length < file_len {
        // A crashed rebuild can leave `.pack.damaged` hard-linked to this pack; truncating the
        // shared inode would shorten that evidence, so leave the unindexed tail in place.
        let links = file.metadata()?.nlink();
        if links == 1 {
            file.set_len(u64::try_from(new_length).unwrap_or(0))?;
            file.sync_data()?;
        } else {
            note_shared_tail_once(&path, name, new_length, file_len, links);
        }
    }
    Ok(())
}

fn note_shared_tail_once(path: &Path, name: &str, new_length: i64, file_len: i64, links: u64) {
    static LOGGED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let mut logged = LOGGED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if logged.insert(path.to_path_buf()) {
        tracing::info!(
            pack = %name,
            indexed = new_length,
            file_len,
            links,
            "a pack shares its inode with another hard link; leaving its unindexed tail in place"
        );
    }
}
