//! GC of the local cache and its partial walks (ADR 0128 decision 10).

use std::collections::HashSet;

use reef_objects::object::{EntryValue, Object};
use reef_objects::{ObjectId, decode};
use rusqlite::{OptionalExtension as _, params};

use crate::cache::{CacheError, ObjectCache};
use crate::hook::{self, HookPoint};

/// What one [`ObjectCache::gc`] call did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GcStats {
    /// Present objects the walk marked.
    pub marked: u64,
    /// Object rows the walk deleted.
    pub deleted: u64,
    /// Whether an absent object ended a path of the walk.
    pub partial: bool,
    /// Sealed packs compaction moved and retired.
    pub packs_compacted: u32,
}

const DELETE_BATCH: usize = 1_000;

#[allow(
    clippy::too_many_lines,
    reason = "one GC sequence: mark, delete object rows, delete file sizes, compact"
)]
pub(crate) fn gc(
    cache: &ObjectCache,
    heads: &[ObjectId],
    keep_newer_ms: i64,
) -> Result<GcStats, CacheError> {
    cache.flush()?;

    // Mark from the heads through present objects along decision 5's references.
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut marked: HashSet<ObjectId> = HashSet::new();
    let mut marked_files: HashSet<ObjectId> = HashSet::new();
    let mut queue: Vec<ObjectId> = heads.to_vec();
    let mut partial = false;
    while let Some(id) = queue.pop() {
        if id == ObjectId::ROOT_COMMIT || id == ObjectId::EMPTY_TREE {
            continue;
        }
        if !seen.insert(id) {
            continue;
        }
        let Some(encoding) = cache.get(&id)? else {
            partial = true;
            continue;
        };
        let object = decode(&encoding)?;
        marked.insert(id);
        match &object {
            Object::Blob(_) | Object::ChunkList(_) => {
                marked_files.insert(id);
            }
            Object::Tree(tree) => {
                for entry in &tree.entries {
                    if let EntryValue::File { id: file_id, .. } = &entry.value {
                        marked_files.insert(*file_id);
                    }
                }
            }
            _ => {}
        }
        queue.extend(object.references());
    }
    hook::hit(HookPoint::GcAfterMark);

    // Select candidate rows with added_at <= keep_newer at the snapshot.
    let mut candidates: Vec<Vec<u8>> = Vec::new();
    {
        let conn = cache.index.conn();
        let sql = if partial {
            "SELECT id FROM objects WHERE added_at <= ?1 AND on_store = 1 ORDER BY id"
        } else {
            "SELECT id FROM objects WHERE added_at <= ?1 ORDER BY id"
        };
        let mut statement = conn.prepare(sql)?;
        let rows = statement.query_map(params![keep_newer_ms], |row| row.get::<_, Vec<u8>>(0))?;
        for row in rows {
            let id_bytes = row?;
            let id = ObjectId::from_bytes(&id_bytes)
                .map_err(|error| CacheError::Corrupt(format!("objects.id: {error}")))?;
            if !marked.contains(&id) {
                candidates.push(id_bytes);
            }
        }
    }
    hook::hit(HookPoint::GcBeforeDelete);

    let mut deleted = 0u64;
    for chunk in candidates.chunks(DELETE_BATCH) {
        cache.index.immediate(|conn| {
            for id_bytes in chunk {
                let row: Option<(i64, i64, i64, i64)> = conn
                    .query_row(
                        "SELECT pack, stored, added_at, on_store FROM objects WHERE id = ?1",
                        params![id_bytes.as_slice()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?;
                let Some((pack, stored, added_at, on_store)) = row else {
                    continue;
                };
                if added_at > keep_newer_ms {
                    // Written again after the snapshot: it survives.
                    continue;
                }
                if partial && on_store == 0 {
                    // `on_store` was cleared after the snapshot: this may be the only copy.
                    continue;
                }
                let changed = conn.execute(
                    "DELETE FROM objects WHERE id = ?1",
                    params![id_bytes.as_slice()],
                )?;
                if changed == 1 {
                    deleted = deleted.saturating_add(1);
                    // `kind IN` so the primary key is searched, not scanned.
                    conn.execute(
                        "DELETE FROM git_exports WHERE kind IN (1, 3, 4, 5) AND reef_id = ?1",
                        params![id_bytes.as_slice()],
                    )?;
                    conn.execute(
                        "UPDATE packs SET live = MAX(live - ?1, 0) WHERE pack = ?2",
                        params![stored, pack],
                    )?;
                }
            }
            Ok(())
        })?;
    }

    // Delete file_sizes rows of file ids no marked walk named. A partial walk keeps the sizes
    // of local-only objects that are still present.
    let mut stale_sizes: Vec<Vec<u8>> = Vec::new();
    {
        let conn = cache.index.conn();
        let mut statement = conn.prepare("SELECT id FROM file_sizes ORDER BY id")?;
        let rows = statement.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        for row in rows {
            let id_bytes = row?;
            let id = ObjectId::from_bytes(&id_bytes)
                .map_err(|error| CacheError::Corrupt(format!("file_sizes.id: {error}")))?;
            if !marked_files.contains(&id) {
                stale_sizes.push(id_bytes);
            }
        }
    }
    for chunk in stale_sizes.chunks(DELETE_BATCH) {
        cache.index.immediate(|conn| {
            for id_bytes in chunk {
                let present: Option<i64> = conn
                    .query_row(
                        "SELECT added_at FROM objects WHERE id = ?1",
                        params![id_bytes.as_slice()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if partial && present.is_some() {
                    continue;
                }
                if !partial && present.is_some_and(|added_at| added_at > keep_newer_ms) {
                    // Written during the walk: keep its content size.
                    continue;
                }
                conn.execute(
                    "DELETE FROM file_sizes WHERE id = ?1",
                    params![id_bytes.as_slice()],
                )?;
            }
            Ok(())
        })?;
    }

    let packs_compacted = crate::compact::compact(cache)?;
    Ok(GcStats {
        marked: u64::try_from(marked.len()).unwrap_or(u64::MAX),
        deleted,
        partial,
        packs_compacted,
    })
}
