//! `git_map` and `git_claims` (ADR 0128 decision 15): checked pairings and claims kept apart.

use reef_objects::ObjectId;
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::cache::{CacheError, ObjectCache, WriterState, hex, lock_writer};

/// The object kinds `git_map` and `git_claims` pair with git ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MapKind {
    /// File content: a blob or chunk list (1).
    File = 1,
    /// A symlink target (3).
    Symlink = 3,
    /// A tree (4).
    Tree = 4,
    /// A commit (5).
    Commit = 5,
}

impl MapKind {
    /// The value stored in the `kind` column.
    pub(crate) fn as_u8(self) -> u8 {
        self as u8
    }
}

/// What [`GitMap::record_checked`] did with a pairing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recorded {
    /// The pairing is new in `git_map`.
    New,
    /// The same pairing was already checked.
    Same,
    /// Another Reef object already holds this git id and kind; the first checked pairing wins.
    RefusedSecond {
        /// The Reef object that kept the pairing. It need not be here.
        kept: ObjectId,
    },
}

/// The checked pairings and claims of one object cache. The two tables promise different
/// things. A `git_map` row says that its object was saved when the row committed: it commits
/// in the same transaction as the object, or later. It does not say that the object is here
/// now. GC, and the dropping of a damaged record, remove an object and keep its pairing: a
/// checked pairing must outlive a copy that the cache drops and can fetch again. A reader
/// that needs the object checks for it. A `git_claims` row is only a hint about what to check: it says
/// nothing about whether the object was ever here.
pub struct GitMap<'a> {
    cache: &'a ObjectCache,
}

impl std::fmt::Debug for GitMap<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitMap").finish_non_exhaustive()
    }
}

impl<'a> GitMap<'a> {
    pub(crate) fn new(cache: &'a ObjectCache) -> GitMap<'a> {
        GitMap { cache }
    }

    /// Records a pairing only after this machine checked it, for an object that is saved or
    /// pending here; any other object is refused. The pairing commits with the next flush,
    /// never before its object. The first checked pairing for a git id and kind wins, even
    /// after its object is gone, so that a near copy cannot displace it; a later one is
    /// refused, stays a claim and is logged. A matching claim is removed when its pairing
    /// commits.
    ///
    /// Every answer is provisional until the flush. A pairing another instance commits first
    /// wins over this one, and a flush drops a pairing whose object another instance's GC has
    /// collected. So `kept` can name an object that is not here.
    pub fn record_checked(
        &self,
        kind: MapKind,
        git_id: &[u8],
        reef: &ObjectId,
    ) -> Result<Recorded, CacheError> {
        check_git_id(git_id)?;
        let mut writer = lock_writer(&self.cache.writer);
        if !self.cache.holds(reef)? {
            return Err(CacheError::InvalidArgument(format!(
                "object {} is not saved, so git_map cannot name it",
                reef.hex()
            )));
        }
        let kept = self.pairing(&writer, kind, git_id)?;
        if let Some(kept) = kept
            && kept != *reef
        {
            self.record_claim(kind, git_id, reef)?;
            warn_refused(kind, git_id, &kept, reef);
            return Ok(Recorded::RefusedSecond { kept });
        }
        writer.pairings.insert((kind, git_id.to_vec()), *reef);
        self.cache.flush_if_full(&mut writer)?;
        Ok(if kept.is_some() {
            Recorded::Same
        } else {
            Recorded::New
        })
    }

    /// Records a claim read from a commit's `git_origin`. A claim is a hint about what to
    /// check, so its object need not be here. Claims are never read to resolve, alias or
    /// export an id, nothing may conclude from one that an object was saved or converted, and
    /// a migration never resumes from them.
    pub fn record_claim(
        &self,
        kind: MapKind,
        git_id: &[u8],
        reef: &ObjectId,
    ) -> Result<(), CacheError> {
        check_git_id(git_id)?;
        insert_claim(&self.cache.index.conn(), kind, git_id, reef)
    }

    /// The checked Reef object for a git id, if this machine checked one. The object need not
    /// be here.
    pub fn to_reef(&self, kind: MapKind, git_id: &[u8]) -> Result<Option<ObjectId>, CacheError> {
        let writer = lock_writer(&self.cache.writer);
        self.pairing(&writer, kind, git_id)
    }

    /// How long the git ids of `kind` are, from a checked pairing or else a claim; `None`
    /// when this cache pairs no git object of `kind` at all.
    pub fn id_len(&self, kind: MapKind) -> Result<Option<usize>, CacheError> {
        self.cache.flush_pairings()?;
        let conn = self.cache.index.conn();
        for query in [
            "SELECT length(git_id) FROM git_map WHERE kind = ?1 LIMIT 1",
            "SELECT length(git_id) FROM git_claims WHERE kind = ?1 LIMIT 1",
        ] {
            let found: Option<i64> = conn
                .query_row(query, params![kind.as_u8()], |row| row.get(0))
                .optional()?;
            if let Some(len) = found {
                return Ok(usize::try_from(len).ok());
            }
        }
        Ok(None)
    }

    /// The committed pairing, else the one waiting for this instance's flush.
    fn pairing(
        &self,
        writer: &WriterState,
        kind: MapKind,
        git_id: &[u8],
    ) -> Result<Option<ObjectId>, CacheError> {
        Ok(match committed(&self.cache.index.conn(), kind, git_id)? {
            Some(kept) => Some(kept),
            None => writer.pairings.get(&(kind, git_id.to_vec())).copied(),
        })
    }

    /// Every claim naming a git id and kind, ordered by Reef id. A claim says nothing about
    /// whether its object is here, so nothing may conclude from one that the object was saved
    /// or converted. Claims from pending inserts become visible after a flush, so a caller in
    /// the instance that inserted them must flush first.
    pub fn claims(&self, kind: MapKind, git_id: &[u8]) -> Result<Vec<ObjectId>, CacheError> {
        self.cache.flush_pairings()?;
        let conn = self.cache.index.conn();
        let mut statement = conn.prepare(
            "SELECT reef_id FROM git_claims WHERE kind = ?1 AND git_id = ?2 ORDER BY reef_id",
        )?;
        let rows = statement.query_map(params![kind.as_u8(), git_id], |row| {
            row.get::<_, Vec<u8>>(0)
        })?;
        let mut claims = Vec::new();
        for row in rows {
            claims
                .push(ObjectId::from_bytes(&row?).map_err(|error| {
                    CacheError::Corrupt(format!("git_claims reef_id: {error}"))
                })?);
        }
        Ok(claims)
    }

    /// Remembers that git cannot encode the tree `reef` where its ids are `id_len` bytes. The
    /// content of the tree decides that, so the row stays true and nothing removes it.
    pub fn remember_unencodable(&self, reef: &ObjectId, id_len: usize) -> Result<(), CacheError> {
        self.cache.index.conn().execute(
            "INSERT OR IGNORE INTO git_unencodable (reef_id, id_len) VALUES (?1, ?2)",
            params![
                reef.as_bytes().as_slice(),
                i64::try_from(id_len).unwrap_or(i64::MAX)
            ],
        )?;
        Ok(())
    }

    /// Whether [`GitMap::remember_unencodable`] recorded the tree `reef`.
    pub fn is_unencodable(&self, reef: &ObjectId, id_len: usize) -> Result<bool, CacheError> {
        let found: Option<i64> = self
            .cache
            .index
            .conn()
            .query_row(
                "SELECT 1 FROM git_unencodable WHERE reef_id = ?1 AND id_len = ?2",
                params![
                    reef.as_bytes().as_slice(),
                    i64::try_from(id_len).unwrap_or(i64::MAX)
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// The checked git ids for a Reef object and kind, ordered by git id.
    pub fn to_git(&self, kind: MapKind, reef: &ObjectId) -> Result<Vec<Vec<u8>>, CacheError> {
        self.cache.flush_pairings()?;
        let conn = self.cache.index.conn();
        let mut statement = conn.prepare(
            "SELECT git_id FROM git_map WHERE kind = ?1 AND reef_id = ?2 ORDER BY git_id",
        )?;
        let rows = statement
            .query_map(params![kind.as_u8(), reef.as_bytes().as_slice()], |row| {
                row.get::<_, Vec<u8>>(0)
            })?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        Ok(ids)
    }
}

/// Commits one checked pairing inside a flush's transaction, after the flush's object rows.
pub(crate) fn apply_pairing(
    conn: &Connection,
    kind: MapKind,
    git_id: &[u8],
    reef: &ObjectId,
) -> Result<(), CacheError> {
    // Another instance's GC can have collected the object since it was checked.
    let saved = *reef == ObjectId::EMPTY_TREE
        || conn
            .prepare_cached("SELECT 1 FROM objects WHERE id = ?1")?
            .exists(params![reef.as_bytes().as_slice()])?;
    if !saved {
        tracing::warn!(
            git_id = %hex(git_id),
            reef = %reef.hex(),
            "dropping a pairing whose object is no longer saved"
        );
        return Ok(());
    }
    if let Some(kept) = committed(conn, kind, git_id)?
        && kept != *reef
    {
        warn_refused(kind, git_id, &kept, reef);
        return insert_claim(conn, kind, git_id, reef);
    }
    conn.execute(
        "INSERT OR IGNORE INTO git_map (kind, git_id, reef_id) VALUES (?1, ?2, ?3)",
        params![kind.as_u8(), git_id, reef.as_bytes().as_slice()],
    )?;
    conn.execute(
        "DELETE FROM git_claims WHERE kind = ?1 AND git_id = ?2 AND reef_id = ?3",
        params![kind.as_u8(), git_id, reef.as_bytes().as_slice()],
    )?;
    Ok(())
}

fn committed(
    conn: &Connection,
    kind: MapKind,
    git_id: &[u8],
) -> Result<Option<ObjectId>, CacheError> {
    let found: Option<Vec<u8>> = conn
        .query_row(
            "SELECT reef_id FROM git_map WHERE kind = ?1 AND git_id = ?2",
            params![kind.as_u8(), git_id],
            |row| row.get(0),
        )
        .optional()?;
    found
        .map(|bytes| {
            ObjectId::from_bytes(&bytes)
                .map_err(|error| CacheError::Corrupt(format!("git_map reef_id: {error}")))
        })
        .transpose()
}

fn insert_claim(
    conn: &Connection,
    kind: MapKind,
    git_id: &[u8],
    reef: &ObjectId,
) -> Result<(), CacheError> {
    conn.execute(
        "INSERT OR IGNORE INTO git_claims (kind, git_id, reef_id) VALUES (?1, ?2, ?3)",
        params![kind.as_u8(), git_id, reef.as_bytes().as_slice()],
    )?;
    Ok(())
}

fn warn_refused(kind: MapKind, git_id: &[u8], kept: &ObjectId, refused: &ObjectId) {
    tracing::warn!(
        kind = kind.as_u8(),
        git_id = %hex(git_id),
        kept = %kept.hex(),
        refused = %refused.hex(),
        "a later checked pairing lost to the first"
    );
}

fn check_git_id(git_id: &[u8]) -> Result<(), CacheError> {
    if git_id.len() == 20 || git_id.len() == 32 {
        Ok(())
    } else {
        Err(CacheError::InvalidArgument(format!(
            "a git id is {} bytes, not 20 or 32",
            git_id.len()
        )))
    }
}
