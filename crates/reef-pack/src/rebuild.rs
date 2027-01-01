//! Rebuilding the SQLite index from the packs (ADR 0128 decision 8).

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use reef_objects::git::{self, GitEntry, GitHash};
use reef_objects::object::{EntryValue, Object};
use reef_objects::{Kind, ObjectId, decode, kind_of};
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::cache::{CacheError, LockedFile, now_ms, remove_file_synced, sync_dir};
use crate::gitmap::MapKind;
use crate::hook::{self, HookPoint};
use crate::index::{Index, Sharing};
use crate::pack::{self, PACK_HEADER_LEN, RECORD_HEADER_LEN};

/// What one [`crate::ObjectCache::rebuild_index`] call rebuilt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebuildStats {
    /// Packs whose records the rebuilt index covers (a damaged pack counts through the salvage
    /// pack that holds its intact records).
    pub packs: u64,
    /// Object rows rebuilt from those packs.
    pub objects: u64,
    /// Bytes of valid records covered by the rebuilt index.
    pub bytes: u64,
    /// The old index's `git_map` could not be read, so any commit pairs it held are gone:
    /// packs give back tree, file and symlink pairs, and no commit pair.
    pub commit_pairs_lost: bool,
}

struct DamagedPack {
    original: PathBuf,
}

struct ScannedRecord {
    id: ObjectId,
    kind: Kind,
    raw_len: u32,
    raw: Vec<u8>,
    offset: i64,
    stored: i64,
}

fn remove_sqlite_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}

fn reject_bad_rebuild_stage(packs_dir: &Path, temp: &Path, created_salvage: &[PathBuf]) {
    for path in created_salvage {
        let _ = std::fs::remove_file(path);
    }
    if !created_salvage.is_empty() {
        let _ = sync_dir(packs_dir);
    }
    remove_sqlite_files(temp);
}

#[allow(
    clippy::too_many_lines,
    reason = "one atomic rebuild sequence: lock, scan, verify, swap, quarantine"
)]
pub(crate) fn rebuild_index(dir: &Path) -> Result<RebuildStats, CacheError> {
    let format = std::fs::read(dir.join("format"))?;
    if format != b"1\n" {
        return Err(CacheError::UnsupportedFormat(format!(
            "format is {:?}, not \"1\\n\"",
            String::from_utf8_lossy(&format)
        )));
    }
    let packs_dir = dir.join("packs");
    std::fs::create_dir_all(&packs_dir)?;

    // Exclusive lock on `format`: no live ObjectCache instance (which holds it shared for its
    // life) may exist while the index file is replaced (N2).
    let format_lock = LockedFile::new(OpenOptions::new().read(true).open(dir.join("format"))?);
    match format_lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(CacheError::Busy(format!(
                "another cache instance holds {}; close all instances before rebuilding its index",
                dir.display()
            )));
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }

    let mut entries: Vec<String> = std::fs::read_dir(&packs_dir)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, io::Error>>()?;
    entries.sort();
    let mut pack_names: Vec<String> = Vec::new();
    let mut locked_packs: HashMap<String, LockedFile> = HashMap::new();
    let mut tmp_locks: Vec<LockedFile> = Vec::new();
    for name in &entries {
        let is_pack = name.strip_suffix(".pack").is_some();
        let is_tmp = name.strip_suffix(".pack.tmp").is_some();
        if !is_pack && !is_tmp {
            continue;
        }
        let path = packs_dir.join(name);
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => LockedFile::new(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(CacheError::Busy(format!(
                    "pack {name} is held by another live instance; close all instances before rebuilding the index"
                )));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        if is_pack {
            pack_names.push(name.clone());
            locked_packs.insert(name.clone(), file);
        } else {
            tmp_locks.push(file);
        }
    }

    // Stale salvage temp files are left by a killed rebuild; the exclusive lock makes
    // removing them safe. Quarantined `.damaged` files are evidence and are kept.
    for name in &entries {
        if name.strip_suffix(".pack.salvage").is_some() {
            remove_file_synced(&packs_dir, &packs_dir.join(name))?;
        }
    }

    let old_index_path = dir.join("index.sqlite3");
    let old_index_exists = old_index_path.exists();
    let mut old_git_map: Vec<(i64, Vec<u8>, Vec<u8>)> = Vec::new();
    let mut old_git_map_read = false;
    let mut old_pack_lengths: HashMap<String, i64> = HashMap::new();
    if old_index_exists && let Ok(conn) = crate::index::connect(&old_index_path) {
        if let Ok(mut statement) = conn.prepare("SELECT kind, git_id, reef_id FROM git_map")
            && let Ok(rows) = statement.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
        {
            old_git_map_read = true;
            for row in rows.flatten() {
                old_git_map.push(row);
            }
        }
        if let Ok(mut statement) = conn.prepare("SELECT name, length FROM packs")
            && let Ok(rows) = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
        {
            for row in rows.flatten() {
                old_pack_lengths.insert(row.0, row.1);
            }
        }
    }

    let temp = dir.join("index.sqlite3.rebuild");
    remove_sqlite_files(&temp);
    let index = match Index::create_at(&temp, Sharing::Shared) {
        Ok(index) => index,
        Err(error) => {
            remove_sqlite_files(&temp);
            return Err(error);
        }
    };
    let now = now_ms();
    let mut stats = RebuildStats {
        packs: 0,
        objects: 0,
        bytes: 0,
        commit_pairs_lost: !old_git_map_read,
    };
    let mut present: HashSet<ObjectId> = HashSet::new();
    let mut damaged: Vec<DamagedPack> = Vec::new();
    let mut created_salvage: Vec<PathBuf> = Vec::new();
    let scanned = index.immediate(|conn| {
        for name in &pack_names {
            let Some(file) = locked_packs.get_mut(name) else {
                continue;
            };
            scan_pack(
                conn,
                &packs_dir,
                name,
                file.file_mut(),
                old_pack_lengths
                    .get(name.strip_suffix(".pack").unwrap_or(name))
                    .copied(),
                now,
                &mut stats,
                &mut present,
                &mut damaged,
                &mut created_salvage,
            )?;
        }
        for (kind, git_id, reef_id) in &old_git_map {
            if let Ok(reef) = ObjectId::from_bytes(reef_id)
                && present.contains(&reef)
            {
                conn.execute(
                    "INSERT OR IGNORE INTO git_map (kind, git_id, reef_id) VALUES (?1, ?2, ?3)",
                    params![kind, git_id.as_slice(), reef_id.as_slice()],
                )?;
            }
        }
        rebuild_checked_pairings(conn, &packs_dir, &present)?;
        Ok(())
    });
    if let Err(error) = scanned {
        reject_bad_rebuild_stage(&packs_dir, &temp, &created_salvage);
        return Err(error);
    }
    if let Err(error) = index.finish() {
        reject_bad_rebuild_stage(&packs_dir, &temp, &created_salvage);
        return Err(error);
    }
    remove_sqlite_files_sidecars_only(&temp);

    // Old index's WAL must be folded in and removed before its main file is replaced.
    if old_index_exists {
        if let Ok(conn) = crate::index::connect(&old_index_path) {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = old_index_path.as_os_str().to_os_string();
            sidecar.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(sidecar));
        }
        sync_dir(dir)?;
    }

    if let Err(error) = std::fs::rename(&temp, &old_index_path) {
        reject_bad_rebuild_stage(&packs_dir, &temp, &created_salvage);
        return Err(error.into());
    }
    sync_dir(dir)?;
    hook::hit(HookPoint::RebuildIndexSwapped);
    for pack in &damaged {
        if let Err(error) = remove_file_synced(&packs_dir, &pack.original) {
            tracing::warn!(
                pack = %pack.original.display(),
                error = %error,
                "rebuild could not unlink a quarantined pack after the index swap; recovery removes it"
            );
        } else {
            hook::hit(HookPoint::RebuildQuarantineUnlinked);
        }
    }
    for file in &tmp_locks {
        let _ = file.unlock();
    }
    drop(tmp_locks);
    for file in locked_packs.values() {
        let _ = file.unlock();
    }
    drop(locked_packs);
    let _ = format_lock.unlock();
    drop(format_lock);
    Ok(stats)
}

fn remove_sqlite_files_sidecars_only(path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}

fn unique_quarantine_path(packs_dir: &Path, stem: &str) -> PathBuf {
    let mut counter = 0u32;
    loop {
        let name = if counter == 0 {
            format!("{stem}.pack.damaged")
        } else {
            format!("{stem}.pack.damaged.{counter}")
        };
        let candidate = packs_dir.join(name);
        if !candidate.exists() {
            return candidate;
        }
        counter = counter.saturating_add(1);
    }
}

fn quarantine_file_names_match(stem: &str, name: &str) -> bool {
    let prefix = format!("{stem}.pack.damaged");
    if name == prefix {
        return true;
    }
    name.strip_prefix(&prefix).is_some_and(|rest| {
        rest.strip_prefix('.')
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn read_block(file: &mut File, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => return Ok(filled),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn files_have_equal_contents(left: &Path, right: &Path) -> io::Result<bool> {
    let mut left = File::open(left)?;
    let mut right = File::open(right)?;
    let mut left_buffer = vec![0u8; 64 * 1024];
    let mut right_buffer = vec![0u8; 64 * 1024];
    loop {
        let left_read = read_block(&mut left, &mut left_buffer)?;
        let right_read = read_block(&mut right, &mut right_buffer)?;
        if left_read != right_read || left_buffer[..left_read] != right_buffer[..right_read] {
            return Ok(false);
        }
        if left_read == 0 {
            return Ok(true);
        }
    }
}

fn existing_identical_quarantine(
    packs_dir: &Path,
    stem: &str,
    original_path: &Path,
) -> Result<Option<PathBuf>, CacheError> {
    let original = std::fs::metadata(original_path)?;
    let mut names: Vec<String> = std::fs::read_dir(packs_dir)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, io::Error>>()?;
    names.sort();
    for name in names {
        if !quarantine_file_names_match(stem, &name) {
            continue;
        }
        let path = packs_dir.join(&name);
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() != original.len() {
            continue;
        }
        if meta.dev() == original.dev() && meta.ino() == original.ino() {
            return Ok(Some(path));
        }
        if matches!(files_have_equal_contents(original_path, &path), Ok(true)) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn ensure_quarantined(
    packs_dir: &Path,
    stem: &str,
    original_path: &Path,
) -> Result<PathBuf, CacheError> {
    if let Some(existing) = existing_identical_quarantine(packs_dir, stem, original_path)? {
        return Ok(existing);
    }
    let quarantine = unique_quarantine_path(packs_dir, stem);
    std::fs::hard_link(original_path, &quarantine)?;
    sync_dir(packs_dir)?;
    Ok(quarantine)
}

fn rebuild_checked_pairings(
    conn: &Connection,
    packs_dir: &Path,
    present: &HashSet<ObjectId>,
) -> Result<(), CacheError> {
    let mut ids: Vec<ObjectId> = present.iter().copied().collect();
    ids.sort();
    let mut resolver = GitResolver {
        conn,
        packs_dir,
        memo: HashMap::new(),
    };
    for id in ids {
        let kind: i64 = conn.query_row(
            "SELECT kind FROM objects WHERE id = ?1",
            params![id.as_bytes().as_slice()],
            |row| row.get(0),
        )?;
        let map_kind = match u8::try_from(kind).ok().and_then(Kind::from_byte) {
            Some(Kind::Blob | Kind::ChunkList) => MapKind::File,
            Some(Kind::Symlink) => MapKind::Symlink,
            Some(Kind::Tree) => MapKind::Tree,
            Some(Kind::Commit) | None => continue,
        };
        for sha256 in [false, true] {
            if let Some(git_id) = resolver.git_id(map_kind, &id, sha256)? {
                conn.execute(
                    "INSERT OR IGNORE INTO git_map (kind, git_id, reef_id) VALUES (?1, ?2, ?3)",
                    params![
                        map_kind.as_u8(),
                        git_id.as_slice(),
                        id.as_bytes().as_slice()
                    ],
                )?;
            }
        }
    }
    Ok(())
}

struct GitResolver<'a> {
    conn: &'a Connection,
    packs_dir: &'a Path,
    memo: HashMap<(u8, ObjectId, bool), Option<Vec<u8>>>,
}

impl GitResolver<'_> {
    fn load(&self, id: &ObjectId) -> Result<Option<Vec<u8>>, CacheError> {
        let row: Option<(String, i64, i64)> = self
            .conn
            .query_row(
                "SELECT p.name, o.offset, o.stored FROM objects o \
                 JOIN packs p ON p.pack = o.pack WHERE o.id = ?1",
                params![id.as_bytes().as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((name, offset, stored)) = row else {
            return Ok(None);
        };
        let path = self.packs_dir.join(format!("{name}.pack"));
        let offset = u64::try_from(offset)
            .map_err(|_| CacheError::Corrupt("negative object offset".to_owned()))?;
        let stored = u32::try_from(stored)
            .map_err(|_| CacheError::Corrupt("object stored length exceeds u32".to_owned()))?;
        match pack::read_record(&path, offset, stored, id) {
            Ok(raw) => Ok(Some(raw)),
            Err(pack::RecordReadError::Io(error)) => Err(error.into()),
            Err(pack::RecordReadError::Corrupt(_)) => Ok(None),
        }
    }

    fn git_id(
        &mut self,
        kind: MapKind,
        id: &ObjectId,
        sha256: bool,
    ) -> Result<Option<Vec<u8>>, CacheError> {
        let key = (kind.as_u8(), *id, sha256);
        if let Some(cached) = self.memo.get(&key) {
            return Ok(cached.clone());
        }
        let resolved = match kind {
            MapKind::File => self.file_git_id(id, sha256)?,
            MapKind::Symlink => match self.load(id)? {
                Some(raw) if kind_of(&raw) == Ok(Kind::Symlink) => {
                    Self::hash_blob(sha256, &raw[1..])
                }
                _ => None,
            },
            MapKind::Tree => self.tree_git_id(id, sha256)?,
            MapKind::Commit => None,
        };
        self.memo.insert(key, resolved.clone());
        Ok(resolved)
    }

    fn hash_kind(sha256: bool) -> GitHash {
        if sha256 {
            GitHash::Sha256
        } else {
            GitHash::Sha1
        }
    }

    fn hash_blob(sha256: bool, content: &[u8]) -> Option<Vec<u8>> {
        let kind = Self::hash_kind(sha256);
        let mut hasher =
            git::BlobHasher::new(kind, u64::try_from(content.len()).unwrap_or(u64::MAX));
        hasher.update(content);
        hasher.finish("rebuilt file").ok()
    }

    fn file_git_id(&mut self, id: &ObjectId, sha256: bool) -> Result<Option<Vec<u8>>, CacheError> {
        let Some(raw) = self.load(id)? else {
            return Ok(None);
        };
        match kind_of(&raw) {
            Ok(Kind::Blob) => Ok(Self::hash_blob(sha256, &raw[1..])),
            Ok(Kind::ChunkList) => {
                let object = decode(&raw)?;
                let Object::ChunkList(list) = object else {
                    return Ok(None);
                };
                let kind = Self::hash_kind(sha256);
                let mut hasher = git::BlobHasher::new(kind, list.total_size);
                for (child, _) in &list.children {
                    if !self.feed_content(child, &mut hasher)? {
                        return Ok(None);
                    }
                }
                Ok(hasher.finish("rebuilt file").ok())
            }
            _ => Ok(None),
        }
    }

    fn feed_content(
        &mut self,
        id: &ObjectId,
        hasher: &mut git::BlobHasher,
    ) -> Result<bool, CacheError> {
        let Some(raw) = self.load(id)? else {
            return Ok(false);
        };
        match kind_of(&raw) {
            Ok(Kind::Blob) => {
                hasher.update(&raw[1..]);
                Ok(true)
            }
            Ok(Kind::ChunkList) => {
                let object = decode(&raw)?;
                let Object::ChunkList(list) = object else {
                    return Ok(false);
                };
                for (child, _) in &list.children {
                    if !self.feed_content(child, hasher)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn tree_git_id(&mut self, id: &ObjectId, sha256: bool) -> Result<Option<Vec<u8>>, CacheError> {
        let Some(raw) = self.load(id)? else {
            return Ok(None);
        };
        if kind_of(&raw) != Ok(Kind::Tree) {
            return Ok(None);
        }
        let object = decode(&raw)?;
        let Object::Tree(tree) = object else {
            return Ok(None);
        };
        let hash_kind = Self::hash_kind(sha256);
        let mut names: Vec<Vec<u8>> = Vec::with_capacity(tree.entries.len());
        let mut ids: Vec<Vec<u8>> = Vec::with_capacity(tree.entries.len());
        let mut modes: Vec<&[u8]> = Vec::with_capacity(tree.entries.len());
        for entry in &tree.entries {
            let child = match &entry.value {
                EntryValue::File { id, .. } => self.git_id(MapKind::File, id, sha256)?,
                EntryValue::Symlink(sym) => self.git_id(MapKind::Symlink, sym, sha256)?,
                EntryValue::Tree(sub) => self.git_id(MapKind::Tree, sub, sha256)?,
                EntryValue::GitSubmodule(submodule) => {
                    if submodule.len() == hash_kind.id_len() {
                        Some(submodule.to_vec())
                    } else {
                        None
                    }
                }
            };
            let Some(child) = child else {
                return Ok(None);
            };
            names.push(entry.name.as_bytes().to_vec());
            ids.push(child);
            modes.push(entry.mode_bytes());
        }
        let entries: Vec<GitEntry<'_>> = names
            .iter()
            .zip(ids.iter())
            .zip(modes.iter())
            .map(|((name, id), mode)| GitEntry {
                name: name.as_slice(),
                mode,
                id: id.as_slice(),
            })
            .collect();
        match git::tree_id(hash_kind, &entries) {
            Ok(tree_id) => Ok(Some(tree_id)),
            Err(_) => Ok(None),
        }
    }
}

struct ScanOutcome {
    records: Vec<ScannedRecord>,
    clean: bool,
    torn_tail: bool,
    incomplete: bool,
    prefix_end: i64,
}

fn read_record_header_at(
    file: &mut File,
    offset: i64,
    file_len: i64,
) -> Result<Option<pack::RecordHeader>, CacheError> {
    let header_len = i64::try_from(RECORD_HEADER_LEN).unwrap_or(48);
    if offset < 0 || file_len.saturating_sub(offset) < header_len {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(u64::try_from(offset).unwrap_or(0)))?;
    let mut header_bytes = [0u8; RECORD_HEADER_LEN];
    match file.read_exact(&mut header_bytes) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    Ok(pack::parse_record_header(&header_bytes).ok())
}

fn read_record_at(
    file: &mut File,
    offset: i64,
    file_len: i64,
) -> Result<Option<ScannedRecord>, CacheError> {
    let header_len = i64::try_from(RECORD_HEADER_LEN).unwrap_or(48);
    if offset < 0 || file_len.saturating_sub(offset) < header_len {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(u64::try_from(offset).unwrap_or(0)))?;
    let mut header_bytes = [0u8; RECORD_HEADER_LEN];
    match file.read_exact(&mut header_bytes) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let Ok(record_header) = pack::parse_record_header(&header_bytes) else {
        return Ok(None);
    };
    let record_len = header_len.saturating_add(i64::from(record_header.stored_len));
    if record_len > file_len.saturating_sub(offset) {
        return Ok(None);
    }
    let stored_len = usize::try_from(record_header.stored_len).unwrap_or(usize::MAX);
    let mut payload = vec![0u8; stored_len];
    match file.read_exact(&mut payload) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let Ok(raw) = pack::decode_record(&record_header, &payload, &record_header.id) else {
        return Ok(None);
    };
    let Ok(kind) = kind_of(&raw) else {
        return Ok(None);
    };
    Ok(Some(ScannedRecord {
        id: record_header.id,
        kind,
        raw_len: record_header.raw_len,
        raw,
        offset,
        stored: record_len,
    }))
}

fn visit_resync_candidates(
    file: &mut File,
    from: i64,
    until: i64,
    file_len: i64,
    mut visit: impl FnMut(&mut File, i64) -> Result<bool, CacheError>,
) -> Result<(), CacheError> {
    let magic = pack::RECORD_MAGIC.to_be_bytes();
    let header_len = i64::try_from(RECORD_HEADER_LEN).unwrap_or(48);
    let min_start = i64::try_from(PACK_HEADER_LEN).unwrap_or(32);
    let mut scan = from.max(min_start);
    let limit = until.min(file_len);
    if scan.saturating_add(header_len) > file_len || scan >= limit {
        return Ok(());
    }
    let mut buffer = vec![0u8; 64 * 1024 + 3];
    while scan.saturating_add(header_len) <= file_len && scan < limit {
        let remaining = file_len.saturating_sub(scan);
        let take = usize::try_from(remaining.min(i64::try_from(buffer.len()).unwrap_or(i64::MAX)))
            .unwrap_or(buffer.len());
        file.seek(SeekFrom::Start(u64::try_from(scan).unwrap_or(0)))?;
        match file.read_exact(&mut buffer[..take]) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        for index in 0..=take.saturating_sub(4) {
            if buffer[index..index + 4] == magic {
                let candidate = scan.saturating_add(i64::try_from(index).unwrap_or(i64::MAX));
                if candidate >= limit {
                    return Ok(());
                }
                if candidate.saturating_add(header_len) > file_len {
                    return Ok(());
                }
                if visit(file, candidate)? {
                    return Ok(());
                }
            }
        }
        if take < buffer.len() {
            break;
        }
        scan = scan.saturating_add(i64::try_from(take.saturating_sub(3)).unwrap_or(1));
    }
    Ok(())
}

fn candidate_span(
    file: &mut File,
    candidate: i64,
    file_len: i64,
) -> Result<Option<(i64, i64)>, CacheError> {
    let header_len = i64::try_from(RECORD_HEADER_LEN).unwrap_or(48);
    let Some(record_header) = read_record_header_at(file, candidate, file_len)? else {
        return Ok(None);
    };
    let record_len = header_len.saturating_add(i64::from(record_header.stored_len));
    if record_len > file_len.saturating_sub(candidate) {
        return Ok(None);
    }
    Ok(Some((record_len, candidate.saturating_add(record_len))))
}

fn ends_at_clean_boundary(file: &mut File, end: i64, file_len: i64) -> Result<bool, CacheError> {
    if end == file_len {
        return Ok(true);
    }
    Ok(read_record_header_at(file, end, file_len)?.is_some())
}

fn verify_resync_candidate(
    file: &mut File,
    candidate: i64,
    file_len: i64,
    len: i64,
) -> Result<Option<ScannedRecord>, CacheError> {
    #[cfg(feature = "testing")]
    crate::testing::count_resync_candidate_hashed(u64::try_from(len).unwrap_or(0));
    #[cfg(not(feature = "testing"))]
    let _ = len;
    read_record_at(file, candidate, file_len)
}

struct ResyncOutcome {
    records: Vec<ScannedRecord>,
    stop_scan: bool,
    incomplete: bool,
}

/// Bytes a resync region may hash beyond the damaged span it has reached.
const RESYNC_BUDGET_SLACK: i64 = 16 * 1024 * 1024 + 48;

fn within_resync_budget(hashed_bytes: &mut i64, from: i64, end: i64, len: i64) -> bool {
    let budget = end.saturating_sub(from).saturating_add(RESYNC_BUDGET_SLACK);
    if hashed_bytes.saturating_add(len) > budget {
        return false;
    }
    *hashed_bytes = hashed_bytes.saturating_add(len);
    true
}

// Resync around a bad record hashes candidates in two phases. Phase 1 hashes candidates whose
// span ends at the file's end or at a parseable header, stopping at the first one that verifies
// (`r`). Phase 2 hashes, in file order, skipped candidates whose span ends at or before `r` (or
// the file's end when nothing verified). A candidate that crosses `r`, or starts inside an
// already verified record, cannot be a real record because real records do not overlap, so it is
// rejected without hashing. Each parseable candidate is hashed at most once: worst case is one
// hash per parseable candidate before `r` (or before EOF when nothing verifies); the 16 MiB fakes
// that cross the next real record cost no hashes. A region also has a byte budget measured
// against the farthest end hashed so far (`reach`): before hashing a candidate whose span ends
// at `e`, its span length must fit in `hashed_bytes + len <= (reach.max(e) - from) + 16 MiB +
// 48` (one maximal record). Honest records do not overlap and stay within `reach - from`, so
// they never fail the budget; an adversarial candidate that does not fit is skipped and the
// scan continues, marking the region incomplete, which forces quarantine instead of a
// torn-tail truncation, so total hashed bytes stay linear in the pack while later verified
// records are still salvaged.
fn find_records_after_damage(
    file: &mut File,
    from: i64,
    file_len: i64,
) -> Result<ResyncOutcome, CacheError> {
    let mut hashed_bytes = 0i64;
    let mut reach = from;
    let mut exhausted = false;
    let mut anchor: Option<ScannedRecord> = None;
    visit_resync_candidates(file, from, file_len, file_len, |file, candidate| {
        let Some((len, end)) = candidate_span(file, candidate, file_len)? else {
            return Ok(false);
        };
        if !ends_at_clean_boundary(file, end, file_len)? {
            return Ok(false);
        }
        if !within_resync_budget(&mut hashed_bytes, from, reach.max(end), len) {
            exhausted = true;
            return Ok(false);
        }
        reach = reach.max(end);
        if let Some(record) = verify_resync_candidate(file, candidate, file_len, len)? {
            anchor = Some(record);
            return Ok(true);
        }
        Ok(false)
    })?;

    let limit = anchor.as_ref().map_or(file_len, |record| record.offset);
    let mut records: Vec<ScannedRecord> = Vec::new();
    let mut last_end = from;
    visit_resync_candidates(file, from, limit, file_len, |file, candidate| {
        if candidate < last_end {
            return Ok(false);
        }
        let Some((len, end)) = candidate_span(file, candidate, file_len)? else {
            return Ok(false);
        };
        if end > limit || ends_at_clean_boundary(file, end, file_len)? {
            return Ok(false);
        }
        if !within_resync_budget(&mut hashed_bytes, from, reach.max(end), len) {
            exhausted = true;
            return Ok(false);
        }
        reach = reach.max(end);
        if let Some(record) = verify_resync_candidate(file, candidate, file_len, len)? {
            last_end = record.offset.saturating_add(record.stored);
            records.push(record);
        }
        Ok(false)
    })?;

    let stop_scan = anchor.is_none();
    if let Some(anchor) = anchor {
        records.push(anchor);
    }
    Ok(ResyncOutcome {
        records,
        stop_scan,
        incomplete: exhausted,
    })
}

fn scan_records(file: &mut File, file_len: i64) -> Result<ScanOutcome, CacheError> {
    let start = i64::try_from(PACK_HEADER_LEN).unwrap_or(32);
    let mut pos = start;
    let mut records = Vec::new();
    let mut saw_bad = false;
    let mut resynced = false;
    let mut incomplete = false;
    let mut prefix_end = start;
    if file_len >= start {
        while pos < file_len {
            if let Some(record) = read_record_at(file, pos, file_len)? {
                pos = record.offset.saturating_add(record.stored);
                records.push(record);
                continue;
            }
            if !saw_bad {
                saw_bad = true;
                prefix_end = pos;
            }
            let ResyncOutcome {
                records: recovered,
                stop_scan,
                incomplete: budget_exhausted,
            } = find_records_after_damage(file, pos.saturating_add(1), file_len)?;
            incomplete = incomplete || budget_exhausted;
            if recovered.is_empty() {
                break;
            }
            if let Some(last) = recovered.last() {
                pos = last.offset.saturating_add(last.stored);
            }
            resynced = true;
            records.extend(recovered);
            if stop_scan {
                break;
            }
        }
    }
    Ok(ScanOutcome {
        records,
        clean: !saw_bad && file_len >= start,
        torn_tail: saw_bad && !resynced,
        incomplete,
        prefix_end,
    })
}

fn insert_scanned(
    conn: &Connection,
    pack_id: i64,
    record: &ScannedRecord,
    now: i64,
    stats: &mut RebuildStats,
    present: &mut HashSet<ObjectId>,
) -> Result<i64, CacheError> {
    let changed = conn.execute(
        "INSERT OR IGNORE INTO objects \
         (id, kind, pack, offset, stored, raw_len, added_at, on_store) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
        params![
            record.id.as_bytes().as_slice(),
            i64::from(record.kind.byte()),
            pack_id,
            record.offset,
            record.stored,
            i64::from(record.raw_len),
            now
        ],
    )?;
    if changed == 1 {
        stats.objects = stats.objects.saturating_add(1);
        present.insert(record.id);
        apply_rebuilt_metadata(conn, record.id, &record.raw)?;
        Ok(record.stored)
    } else {
        Ok(0)
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "one pack scan threads the rebuild accumulators and its output lists"
)]
fn scan_pack(
    conn: &Connection,
    packs_dir: &Path,
    name: &str,
    file: &mut File,
    old_length: Option<i64>,
    now: i64,
    stats: &mut RebuildStats,
    present: &mut HashSet<ObjectId>,
    damaged: &mut Vec<DamagedPack>,
    created_salvage: &mut Vec<PathBuf>,
) -> Result<(), CacheError> {
    let Some(stem) = name.strip_suffix(".pack") else {
        return Ok(());
    };
    let original_path = packs_dir.join(name);
    let file_len = i64::try_from(file.metadata()?.len())
        .map_err(|_| CacheError::Corrupt("a pack exceeds i64 bytes".to_owned()))?;
    let mut header_ok = false;
    if file_len >= i64::try_from(PACK_HEADER_LEN).unwrap_or(32) {
        file.seek(SeekFrom::Start(0))?;
        let mut header = [0u8; PACK_HEADER_LEN];
        if file.read_exact(&mut header).is_ok()
            && let Ok(header_id) = pack::parse_pack_header(&header)
        {
            header_ok = pack::pack_name(&header_id) == stem;
        }
    }
    let outcome = scan_records(file, file_len)?;
    // A dead writer may not have synced what was just read, and a row must not outlast its bytes.
    file.sync_data()?;
    if outcome.incomplete {
        tracing::warn!(
            pack = %name,
            "rebuild stopped resyncing after reaching the resync hash budget; quarantining the pack so unsalvaged bytes stay in .damaged"
        );
    }
    if header_ok && outcome.clean {
        index_in_place(conn, stem, &outcome.records, file_len, now, stats, present)?;
        return Ok(());
    }
    // Only bytes past the recorded length are a torn tail; a bad record inside it is damage and
    // keeps its bytes as evidence. An exhausted resync budget always quarantines.
    let damage_inside_recorded_length =
        old_length.is_some_and(|length| outcome.prefix_end < length);
    if header_ok && outcome.torn_tail && !damage_inside_recorded_length && !outcome.incomplete {
        // A dead writer's torn tail is ordinary recovery state: keep the original pack and
        // index its intact prefix; recovery truncates the tail under the pack's lock.
        index_in_place(
            conn,
            stem,
            &outcome.records,
            outcome.prefix_end,
            now,
            stats,
            present,
        )?;
        return Ok(());
    }

    // The header is damaged, a bad record hides later intact ones, damage lies inside the
    // recorded length, or resync exhausted its budget: keep one quarantine copy as evidence, then
    // salvage every verified record, and only unlink the original after the swap.
    let _quarantine = ensure_quarantined(packs_dir, stem, &original_path)?;
    hook::hit(HookPoint::RebuildQuarantineLinked);
    if !outcome.records.is_empty() {
        let (new_name, final_path, offset, rows) = write_salvage_pack(packs_dir, &outcome.records)?;
        created_salvage.push(final_path);
        conn.execute(
            "INSERT INTO packs (name, state, length, live) VALUES (?1, 1, ?2, 0)",
            params![new_name, offset],
        )?;
        let pack_id = conn.last_insert_rowid();
        let mut live = 0i64;
        for record in &rows {
            live = live.saturating_add(insert_scanned(conn, pack_id, record, now, stats, present)?);
        }
        conn.execute(
            "UPDATE packs SET live = ?1 WHERE pack = ?2",
            params![live, pack_id],
        )?;
        stats.packs = stats.packs.saturating_add(1);
        stats.bytes = stats
            .bytes
            .saturating_add(u64::try_from(offset).unwrap_or(0));
    }
    damaged.push(DamagedPack {
        original: original_path,
    });
    Ok(())
}

fn index_in_place(
    conn: &Connection,
    stem: &str,
    records: &[ScannedRecord],
    length: i64,
    now: i64,
    stats: &mut RebuildStats,
    present: &mut HashSet<ObjectId>,
) -> Result<(), CacheError> {
    conn.execute(
        "INSERT INTO packs (name, state, length, live) VALUES (?1, 1, ?2, 0)",
        params![stem, length],
    )?;
    let pack_id = conn.last_insert_rowid();
    let mut live = 0i64;
    for record in records {
        live = live.saturating_add(insert_scanned(conn, pack_id, record, now, stats, present)?);
    }
    conn.execute(
        "UPDATE packs SET live = ?1 WHERE pack = ?2",
        params![live, pack_id],
    )?;
    stats.packs = stats.packs.saturating_add(1);
    stats.bytes = stats
        .bytes
        .saturating_add(u64::try_from(length).unwrap_or(0));
    Ok(())
}

fn write_salvage_pack(
    packs_dir: &Path,
    records: &[ScannedRecord],
) -> Result<(String, PathBuf, i64, Vec<ScannedRecord>), CacheError> {
    loop {
        let new_id = pack::random_pack_id();
        let new_name = pack::pack_name(&new_id);
        let tmp_path = packs_dir.join(format!("{new_name}.pack.salvage"));
        let final_path = packs_dir.join(format!("{new_name}.pack"));
        if final_path.exists() {
            continue;
        }
        let out = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        let mut offset = i64::try_from(PACK_HEADER_LEN).unwrap_or(32);
        out.write_all_at(&pack::pack_header(&new_id), 0)?;
        let mut rows = Vec::with_capacity(records.len());
        let mut write_error = None;
        for record in records {
            let encoded = match pack::encode_record(&record.id, &record.raw) {
                Ok(encoded) => encoded,
                Err(error) => {
                    write_error = Some(error);
                    break;
                }
            };
            let stored = i64::try_from(encoded.len())
                .map_err(|_| CacheError::Corrupt("a record exceeds i64".to_owned()))?;
            let at = u64::try_from(offset).unwrap_or(u64::MAX);
            if let Err(error) = out.write_all_at(&encoded, at) {
                write_error = Some(error.into());
                break;
            }
            rows.push(ScannedRecord {
                id: record.id,
                kind: record.kind,
                raw_len: record.raw_len,
                raw: record.raw.clone(),
                offset,
                stored,
            });
            offset = offset.saturating_add(stored);
        }
        if let Some(error) = write_error {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(error);
        }
        out.sync_data()?;
        drop(out);
        hook::hit(HookPoint::RebuildSalvageWritten);
        std::fs::rename(&tmp_path, &final_path)?;
        sync_dir(packs_dir)?;
        hook::hit(HookPoint::RebuildSalvageRenamed);
        return Ok((new_name, final_path, offset, rows));
    }
}

fn apply_rebuilt_metadata(conn: &Connection, id: ObjectId, raw: &[u8]) -> Result<(), CacheError> {
    let object = decode(raw)?;
    let mut content_size = None;
    let mut claims: Vec<(i64, Vec<u8>, ObjectId)> = Vec::new();
    match &object {
        Object::Blob(content) => {
            content_size = Some(u64::try_from(content.len()).unwrap_or(u64::MAX));
        }
        Object::ChunkList(list) => content_size = Some(list.total_size),
        Object::Commit(commit) if !commit.git_origin.is_empty() => {
            if let Ok(tree_git_id) = git::origin_tree(commit.git_origin) {
                let hash_kind = match tree_git_id.len() {
                    20 => Some(GitHash::Sha1),
                    32 => Some(GitHash::Sha256),
                    _ => None,
                };
                if let Some(hash_kind) = hash_kind
                    && let Ok(commit_git_id) = git::commit_id(hash_kind, commit.git_origin)
                    && let Some(first_tree) = commit.trees.first()
                {
                    claims.push((5, commit_git_id, id));
                    claims.push((4, tree_git_id, *first_tree));
                }
            }
        }
        _ => {}
    }
    if let Some(size) = content_size {
        let size = i64::try_from(size)
            .map_err(|_| CacheError::Corrupt("a content size exceeds i64".to_owned()))?;
        conn.execute(
            "INSERT INTO file_sizes (id, size, source) VALUES (?1, ?2, 1) \
             ON CONFLICT(id) DO UPDATE SET size = excluded.size, source = 1",
            params![id.as_bytes().as_slice(), size],
        )?;
    }
    for (kind, git_id, reef) in claims {
        conn.execute(
            "INSERT OR IGNORE INTO git_claims (kind, git_id, reef_id) VALUES (?1, ?2, ?3)",
            params![kind, git_id.as_slice(), reef.as_bytes().as_slice()],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod helpers {
    use reef_objects::ObjectId;
    use reef_objects::object::{Entry, EntryValue, Object, Person, Tree};

    pub(super) fn person() -> Person<'static> {
        Person {
            name: "Ada Lovelace",
            email: "ada@example.com",
            millis: 1_700_000_000_000,
            tz_minutes: 0,
        }
    }

    pub(super) fn blob(seed: u64, len: usize) -> (ObjectId, Vec<u8>) {
        let mut encoding = vec![1u8];
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            encoding.push(u8::try_from(state & 0xff).unwrap_or(0));
        }
        (ObjectId::of(&encoding), encoding)
    }

    pub(super) fn tree_with(file: ObjectId, size: u64) -> (ObjectId, Vec<u8>) {
        let mut encoding = Vec::new();
        Object::Tree(Tree {
            entries: vec![Entry {
                name: "f",
                value: EntryValue::File {
                    id: file,
                    executable: false,
                    size,
                },
                git_mode: None,
            }],
        })
        .encode(&mut encoding);
        (ObjectId::of(&encoding), encoding)
    }
}

#[cfg(test)]
#[test]
#[allow(clippy::too_many_lines, reason = "one end-to-end rebuild scenario")]
fn the_index_rebuilds_from_packs() {
    use reef_objects::git::{self, GitEntry, GitHash};
    use reef_objects::object::{Commit, Entry, EntryValue, Object, Tree};
    use reef_objects::{ObjectId, decode};

    use rusqlite::Connection;

    use crate::{MapKind, ObjectCache};

    use crate::rebuild::helpers::person;

    let dir = tempfile::tempdir().unwrap();
    let cache = ObjectCache::init(dir.path()).unwrap();

    let content = b"hello rebuild";
    let mut blob_encoding = vec![1];
    blob_encoding.extend_from_slice(content);
    let blob_id = ObjectId::of(&blob_encoding);

    let ghost_id = ObjectId::of(&[1, b'g', b'h', b'o', b's', b't']);
    let mut tree_encoding = Vec::new();
    Object::Tree(Tree {
        entries: vec![
            Entry {
                name: "a.txt",
                value: EntryValue::File {
                    id: blob_id,
                    executable: false,
                    size: content.len() as u64,
                },
                git_mode: None,
            },
            Entry {
                name: "ghost",
                value: EntryValue::File {
                    id: ghost_id,
                    executable: false,
                    size: 42,
                },
                git_mode: None,
            },
        ],
    })
    .encode(&mut tree_encoding);
    let tree_id = ObjectId::of(&tree_encoding);

    let blob_git = git::blob_id(GitHash::Sha1, &content[..]).unwrap();
    let tree_git = git::tree_id(
        GitHash::Sha1,
        &[GitEntry {
            name: b"a.txt",
            mode: b"100644",
            id: &blob_git,
        }],
    )
    .unwrap();
    let origin = format!(
        "tree {}\nauthor Ada <ada@example.com> 1700000000 +0000\n\
         committer Ada <ada@example.com> 1700000000 +0000\n\nmessage\n",
        git::hex(&tree_git)
    );
    let commit_git = git::commit_id(GitHash::Sha1, origin.as_bytes()).unwrap();
    let mut commit_encoding = Vec::new();
    Object::Commit(Commit {
        parents: vec![ObjectId::ROOT_COMMIT],
        predecessors: Vec::new(),
        trees: vec![tree_id],
        labels: Vec::new(),
        change_id: [0x44; 16],
        description: "message\n",
        author: person(),
        committer: person(),
        git_origin: origin.as_bytes(),
        signature: &[],
    })
    .encode(&mut commit_encoding);
    let commit_id = ObjectId::of(&commit_encoding);
    assert!(decode(&commit_encoding).is_ok());

    cache.insert(&blob_encoding, false).unwrap();
    cache.insert(&tree_encoding, true).unwrap();
    cache.insert(&commit_encoding, false).unwrap();
    cache
        .mark_on_store(&[commit_id], cache.clear_count().unwrap())
        .unwrap();
    cache.flush().unwrap();
    drop(cache);

    for name in ["index.sqlite3", "index.sqlite3-wal", "index.sqlite3-shm"] {
        let _ = std::fs::remove_file(dir.path().join(name));
    }
    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    assert_eq!(stats.objects, 3);
    assert_eq!(stats.packs, 1);

    let cache = ObjectCache::open(dir.path()).unwrap();
    for (id, encoding) in [
        (&blob_id, &blob_encoding),
        (&tree_id, &tree_encoding),
        (&commit_id, &commit_encoding),
    ] {
        assert_eq!(cache.get(id).unwrap().as_deref(), Some(encoding.as_slice()));
        let stat = cache.stat(id).unwrap().unwrap();
        assert!(!stat.on_store, "a rebuilt index has on_store 0");
        assert!(stat.added_at_ms > 0);
    }
    assert_eq!(
        cache.file_size(&blob_id).unwrap(),
        Some(content.len() as u64)
    );
    assert_eq!(cache.file_size(&ghost_id).unwrap(), None);

    let map = cache.git_map();
    assert_eq!(
        map.claims(MapKind::Commit, &commit_git).unwrap(),
        vec![commit_id]
    );
    assert_eq!(map.claims(MapKind::Tree, &tree_git).unwrap(), vec![tree_id]);
    assert_eq!(map.to_reef(MapKind::Commit, &commit_git).unwrap(), None);
    // The blob's content recomputes its checked file pairing; the tree names a missing file,
    // so its pairing cannot be recomputed.
    assert_eq!(
        map.to_reef(MapKind::File, &blob_git).unwrap(),
        Some(blob_id)
    );
    assert_eq!(map.to_reef(MapKind::Tree, &tree_git).unwrap(), None);

    let conn = Connection::open(dir.path().join("index.sqlite3")).unwrap();
    let mut stmt = conn
        .prepare("SELECT name, state, length FROM packs")
        .unwrap();
    let packs: Vec<(String, i64, i64)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(packs.len(), 1);
    assert_eq!(packs[0].1, 1, "pack {} is sealed", packs[0].0);
    assert!(packs[0].2 >= 32);
}

#[cfg(test)]
#[test]
fn a_failed_rebuild_keeps_the_old_index_and_packs() {
    use std::os::unix::fs::PermissionsExt as _;

    use crate::ObjectCache;

    use crate::rebuild::helpers::blob;

    let dir = tempfile::tempdir().unwrap();
    let (id_a, enc_a) = blob(21, 500);
    let (id_b, enc_b) = blob(22, 500);
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&enc_a, false).unwrap();
        cache.flush().unwrap();
    }
    {
        let cache = ObjectCache::open(dir.path()).unwrap();
        cache.insert(&enc_b, false).unwrap();
        cache.flush().unwrap();
    }
    let mut names: Vec<String> = std::fs::read_dir(dir.path().join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names.len(), 2);
    let unreadable = dir.path().join("packs").join(&names[1]);
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = ObjectCache::rebuild_index(dir.path());
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(result.is_err(), "an unreadable pack must fail the rebuild");
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&id_a).unwrap().as_deref(),
        Some(enc_a.as_slice()),
        "the old index and first pack must survive"
    );
    assert_eq!(
        cache.get(&id_b).unwrap().as_deref(),
        Some(enc_b.as_slice()),
        "the old index and second pack must survive"
    );
}

#[cfg(test)]
#[test]
fn init_and_open_without_an_index_refuse_and_point_to_rebuild() {
    use crate::ObjectCache;

    use crate::rebuild::helpers::blob;

    let dir = tempfile::tempdir().unwrap();
    let (id, encoding) = blob(31, 500);
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&encoding, false).unwrap();
        cache.flush().unwrap();
    }
    for name in ["index.sqlite3", "index.sqlite3-wal", "index.sqlite3-shm"] {
        let _ = std::fs::remove_file(dir.path().join(name));
    }
    let Err(init_error) = ObjectCache::init(dir.path()) else {
        panic!("init must refuse while packs exist without an index");
    };
    assert!(
        init_error.to_string().contains("rebuild"),
        "init's error must point at rebuild: {init_error}"
    );
    let Err(open_error) = ObjectCache::open(dir.path()) else {
        panic!("open must refuse while the index is missing");
    };
    assert!(
        open_error.to_string().contains("rebuild"),
        "open's error must point at rebuild: {open_error}"
    );
    let pack_count = std::fs::read_dir(dir.path().join("packs")).unwrap().count();
    assert_eq!(pack_count, 1, "neither init nor open may unlink the pack");

    ObjectCache::rebuild_index(dir.path()).unwrap();
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice())
    );
}

#[cfg(test)]
#[test]
fn a_damaged_header_is_quarantined_and_its_records_salvaged() {
    use crate::ObjectCache;

    use crate::rebuild::helpers::blob;

    let dir = tempfile::tempdir().unwrap();
    let (id, encoding) = blob(41, 500);
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&encoding, false).unwrap();
        cache.flush().unwrap();
    }
    let name = std::fs::read_dir(dir.path().join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .next()
        .unwrap();
    let stem = name.strip_suffix(".pack").unwrap().to_owned();
    let pack = dir.path().join("packs").join(&name);
    let mut damaged = std::fs::read(&pack).unwrap();
    damaged[3] ^= 0x01;
    std::fs::write(&pack, &damaged).unwrap();

    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    assert_eq!(stats.objects, 1, "the intact record must be salvaged");
    let quarantine = dir
        .path()
        .join("packs")
        .join(format!("{stem}.pack.damaged"));
    assert_eq!(
        std::fs::read(&quarantine).unwrap(),
        damaged,
        "the damaged pack is kept, renamed aside"
    );
    let pack_files: Vec<String> = std::fs::read_dir(dir.path().join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.strip_suffix(".pack").is_some())
        .collect();
    assert_eq!(pack_files.len(), 1, "salvage has one valid pack");

    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice()),
        "the salvaged record must be readable"
    );
    drop(cache);
    assert!(quarantine.exists());
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice())
    );
    assert!(
        quarantine.exists(),
        "recovery never deletes a quarantined pack"
    );
}

#[cfg(test)]
#[test]
fn rebuild_refuses_while_an_instance_is_live() {
    use crate::ObjectCache;

    use crate::rebuild::helpers::blob;

    let dir = tempfile::tempdir().unwrap();
    let (id, encoding) = blob(51, 500);
    let cache = ObjectCache::init(dir.path()).unwrap();
    cache.insert(&encoding, false).unwrap();
    cache.flush().unwrap();
    let refused = ObjectCache::rebuild_index(dir.path());
    assert!(
        refused.is_err(),
        "rebuild must refuse while a live instance holds the cache"
    );
    assert_eq!(
        cache.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice())
    );
    drop(cache);
    ObjectCache::rebuild_index(dir.path()).unwrap();
    let reopened = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        reopened.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice())
    );
}

#[cfg(test)]
#[test]
fn rebuild_takes_sizes_from_content_not_trusted_trees() {
    use crate::ObjectCache;

    use crate::rebuild::helpers::{blob, tree_with};

    let dir = tempfile::tempdir().unwrap();
    let (victim, _) = blob(61, 100);
    let (_, lying_tree) = tree_with(victim, 999_999);
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&lying_tree, false).unwrap();
        cache.flush().unwrap();
        assert_eq!(cache.file_size(&victim).unwrap(), None);
    }
    ObjectCache::rebuild_index(dir.path()).unwrap();
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.file_size(&victim).unwrap(),
        None,
        "a rebuilt index must not take file sizes from trees"
    );
}

#[cfg(test)]
#[test]
fn a_bad_record_does_not_hide_later_records() {
    use crate::ObjectCache;

    use crate::rebuild::helpers::blob;

    let dir = tempfile::tempdir().unwrap();
    let (id_a, enc_a) = blob(91, 2_000);
    let (id_b, enc_b) = blob(92, 2_000);
    let (id_c, enc_c) = blob(93, 2_000);
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        for encoding in [&enc_a, &enc_b, &enc_c] {
            cache.insert(encoding, false).unwrap();
        }
        cache.flush().unwrap();
    }
    let name = std::fs::read_dir(dir.path().join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .find(|name| name.strip_suffix(".pack").is_some())
        .unwrap();
    let pack = dir.path().join("packs").join(&name);
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[32 + 48 + 100] ^= 0x40;
    std::fs::write(&pack, bytes).unwrap();

    let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
    assert_eq!(
        stats.objects, 2,
        "both later intact records must be salvaged"
    );
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert!(cache.get(&id_a).unwrap().is_none());
    assert_eq!(cache.get(&id_b).unwrap().as_deref(), Some(enc_b.as_slice()));
    assert_eq!(cache.get(&id_c).unwrap().as_deref(), Some(enc_c.as_slice()));
}

#[cfg(test)]
#[test]
fn a_torn_tail_is_indexed_in_place_without_quarantine() {
    use std::io::Write as _;

    use crate::ObjectCache;

    use crate::rebuild::helpers::blob;

    let dir = tempfile::tempdir().unwrap();
    let (id, encoding) = blob(95, 2_000);
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&encoding, false).unwrap();
        cache.flush().unwrap();
    }
    let name = std::fs::read_dir(dir.path().join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .find(|name| name.strip_suffix(".pack").is_some())
        .unwrap();
    let pack = dir.path().join("packs").join(&name);
    let original_len = std::fs::metadata(&pack).unwrap().len();
    let mut file = OpenOptions::new().append(true).open(&pack).unwrap();
    file.write_all(&[0x52, 0x4f, 0x42, 0x4a, 0, 0]).unwrap();
    drop(file);

    ObjectCache::rebuild_index(dir.path()).unwrap();
    let files: Vec<String> = std::fs::read_dir(dir.path().join("packs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !files.iter().any(|name| name.contains("damaged")),
        "a torn tail was quarantined as damage: {files:?}"
    );
    assert_eq!(files, vec![name.clone()]);
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice())
    );
    assert_eq!(
        std::fs::metadata(dir.path().join("packs").join(&name))
            .unwrap()
            .len(),
        original_len,
        "recovery truncates the tail under the pack's lock"
    );
}

#[cfg(test)]
#[test]
fn rebuild_removes_stale_salvage_files_and_keeps_damaged_ones() {
    use crate::ObjectCache;

    use crate::rebuild::helpers::blob;

    let dir = tempfile::tempdir().unwrap();
    let (id, encoding) = blob(97, 500);
    {
        let cache = ObjectCache::init(dir.path()).unwrap();
        cache.insert(&encoding, false).unwrap();
        cache.flush().unwrap();
    }
    let packs = dir.path().join("packs");
    let stale = packs.join("stale.pack.salvage");
    let damaged = packs.join("kept.pack.damaged");
    std::fs::write(&stale, b"partial salvage").unwrap();
    std::fs::write(&damaged, b"operator evidence").unwrap();

    ObjectCache::rebuild_index(dir.path()).unwrap();
    assert!(!stale.exists(), "a stale salvage file must be removed");
    assert!(damaged.exists(), "a damaged file is operator evidence");
    let cache = ObjectCache::open(dir.path()).unwrap();
    assert_eq!(
        cache.get(&id).unwrap().as_deref(),
        Some(encoding.as_slice())
    );
}
