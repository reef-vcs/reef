//! Rebuilding the SQLite index from the packs (ADR 0128 decision 8).

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use reef_objects::git::{self, GitEntry, GitHash};
use reef_objects::object::{EntryValue, Object};
use reef_objects::{Kind, ObjectId, decode, kind_of};
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::cache::{CacheError, now_ms};
use crate::gitmap::MapKind;
use crate::index::Index;
use crate::pack::{self, PACK_HEADER_LEN, RECORD_HEADER_LEN};

/// What one [`crate::ObjectCache::rebuild_index`] call rebuilt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebuildStats {
    /// Valid packs whose records were scanned.
    pub packs: u64,
    /// Object rows rebuilt from those packs.
    pub objects: u64,
    /// Bytes of valid record prefixes covered by the rebuilt index.
    pub bytes: u64,
}

pub(crate) fn rebuild_index(dir: &Path) -> Result<RebuildStats, CacheError> {
    let packs_dir = dir.join("packs");
    std::fs::create_dir_all(&packs_dir)?;
    let format_path = dir.join("format");
    if !format_path.exists() {
        std::fs::write(&format_path, b"1\n")?;
    }
    let mut old_git_map: Vec<(i64, Vec<u8>, Vec<u8>)> = Vec::new();
    if let Ok(conn) = Connection::open(dir.join("index.sqlite3"))
        && let Ok(mut statement) = conn.prepare("SELECT kind, git_id, reef_id FROM git_map")
        && let Ok(rows) = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })
    {
        for row in rows.flatten() {
            old_git_map.push(row);
        }
    }
    for suffix in ["index.sqlite3", "index.sqlite3-wal", "index.sqlite3-shm"] {
        let _ = std::fs::remove_file(dir.join(suffix));
    }
    let index = Index::create(dir)?;
    let now = now_ms();
    let mut names: Vec<String> = std::fs::read_dir(&packs_dir)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, std::io::Error>>()?
        .into_iter()
        .filter(|name| name.strip_suffix(".pack").is_some())
        .collect();
    names.sort();
    let mut stats = RebuildStats {
        packs: 0,
        objects: 0,
        bytes: 0,
    };
    let mut present: HashSet<ObjectId> = HashSet::new();
    index.immediate(|conn| {
        for name in &names {
            scan_pack(conn, &packs_dir, name, now, &mut stats, &mut present)?;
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
    })?;
    Ok(stats)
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
        let mut modes: Vec<u32> = Vec::with_capacity(tree.entries.len());
        for entry in &tree.entries {
            let canonical = match &entry.value {
                EntryValue::File { executable, .. } => {
                    if *executable {
                        0o100_755
                    } else {
                        0o100_644
                    }
                }
                EntryValue::Symlink(_) => 0o120_000,
                EntryValue::Tree(_) => 0o40_000,
                EntryValue::GitSubmodule(_) => 0o160_000,
            };
            let mode = entry.git_mode.unwrap_or(canonical);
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
            modes.push(mode);
        }
        let entries: Vec<GitEntry<'_>> = names
            .iter()
            .zip(ids.iter())
            .zip(modes.iter())
            .map(|((name, id), mode)| GitEntry {
                name: name.as_slice(),
                mode: *mode,
                id: id.as_slice(),
            })
            .collect();
        match git::tree_id(hash_kind, &entries) {
            Ok(tree_id) => Ok(Some(tree_id)),
            Err(_) => Ok(None),
        }
    }
}

fn scan_pack(
    conn: &Connection,
    packs_dir: &Path,
    name: &str,
    now: i64,
    stats: &mut RebuildStats,
    present: &mut HashSet<ObjectId>,
) -> Result<(), CacheError> {
    let Some(stem) = name.strip_suffix(".pack") else {
        return Ok(());
    };
    let path = packs_dir.join(name);
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let file_len = i64::try_from(file.metadata()?.len())
        .map_err(|_| CacheError::Corrupt("a pack exceeds i64 bytes".to_owned()))?;
    if file_len < i64::try_from(PACK_HEADER_LEN).unwrap_or(32) {
        return Ok(());
    }
    let mut header = [0u8; PACK_HEADER_LEN];
    file.read_exact(&mut header)?;
    let Ok(header_id) = pack::parse_pack_header(&header) else {
        return Ok(());
    };
    if pack::pack_name(&header_id) != stem {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO packs (name, state, length, live) VALUES (?1, 1, ?2, 0)",
        params![stem, i64::try_from(PACK_HEADER_LEN).unwrap_or(32)],
    )?;
    let pack_id = conn.last_insert_rowid();
    let mut pos = i64::try_from(PACK_HEADER_LEN).unwrap_or(32);
    let mut live = 0i64;
    while pos < file_len {
        let remaining = file_len - pos;
        if remaining < i64::try_from(RECORD_HEADER_LEN).unwrap_or(48) {
            break;
        }
        file.seek(SeekFrom::Start(u64::try_from(pos).unwrap_or(0)))?;
        let mut header_bytes = [0u8; RECORD_HEADER_LEN];
        if file.read_exact(&mut header_bytes).is_err() {
            break;
        }
        let Ok(record_header) = pack::parse_record_header(&header_bytes) else {
            break;
        };
        let record_len = i64::try_from(RECORD_HEADER_LEN)
            .unwrap_or(48)
            .saturating_add(i64::from(record_header.stored_len));
        if record_len > remaining {
            break;
        }
        let Ok(stored_len) = usize::try_from(record_header.stored_len) else {
            break;
        };
        let mut payload = vec![0u8; stored_len];
        if file.read_exact(&mut payload).is_err() {
            break;
        }
        let Ok(raw) = pack::decode_record(&record_header, &payload, &record_header.id) else {
            break;
        };
        let Ok(kind) = kind_of(&raw) else {
            break;
        };
        let changed = conn.execute(
            "INSERT OR IGNORE INTO objects \
             (id, kind, pack, offset, stored, raw_len, added_at, on_store) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
            params![
                record_header.id.as_bytes().as_slice(),
                i64::from(kind.byte()),
                pack_id,
                pos,
                record_len,
                i64::from(record_header.raw_len),
                now
            ],
        )?;
        if changed == 1 {
            live = live.saturating_add(record_len);
            stats.objects = stats.objects.saturating_add(1);
            present.insert(record_header.id);
            apply_rebuilt_metadata(conn, record_header.id, &raw)?;
        }
        pos = pos.saturating_add(record_len);
    }
    conn.execute(
        "UPDATE packs SET length = ?1, live = ?2 WHERE pack = ?3",
        params![pos, live, pack_id],
    )?;
    stats.packs = stats.packs.saturating_add(1);
    stats.bytes = stats.bytes.saturating_add(u64::try_from(pos).unwrap_or(0));
    Ok(())
}

fn apply_rebuilt_metadata(conn: &Connection, id: ObjectId, raw: &[u8]) -> Result<(), CacheError> {
    let object = decode(raw)?;
    let mut content_size = None;
    let mut tree_entries: Vec<(ObjectId, u64)> = Vec::new();
    let mut claims: Vec<(i64, Vec<u8>, ObjectId)> = Vec::new();
    match &object {
        Object::Blob(content) => {
            content_size = Some(u64::try_from(content.len()).unwrap_or(u64::MAX));
        }
        Object::ChunkList(list) => content_size = Some(list.total_size),
        Object::Tree(tree) => {
            for entry in &tree.entries {
                if let EntryValue::File { id, size, .. } = &entry.value {
                    tree_entries.push((*id, *size));
                }
            }
        }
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
    for (file_id, size) in tree_entries {
        let size = i64::try_from(size)
            .map_err(|_| CacheError::Corrupt("a tree file size exceeds i64".to_owned()))?;
        conn.execute(
            "INSERT OR IGNORE INTO file_sizes (id, size, source) VALUES (?1, ?2, 2)",
            params![file_id.as_bytes().as_slice(), size],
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
            encoding.push(state as u8);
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
            mode: 0o100_644,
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
    cache.mark_on_store(&[commit_id]).unwrap();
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
    let init_error = match ObjectCache::init(dir.path()) {
        Ok(_) => panic!("init must refuse while packs exist without an index"),
        Err(error) => error,
    };
    assert!(
        init_error.to_string().contains("rebuild"),
        "init's error must point at rebuild: {init_error}"
    );
    let open_error = match ObjectCache::open(dir.path()) {
        Ok(_) => panic!("open must refuse while the index is missing"),
        Err(error) => error,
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
