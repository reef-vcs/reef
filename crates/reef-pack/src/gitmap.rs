//! `git_map` and `git_claims` (ADR 0128 decision 15): checked pairings and claims kept apart.

use reef_objects::ObjectId;
use rusqlite::{OptionalExtension as _, params};

use crate::cache::{CacheError, hex};
use crate::index::Index;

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
        /// The Reef object that kept the pairing.
        kept: ObjectId,
    },
}

/// The checked pairings and claims of one object cache.
#[derive(Debug)]
pub struct GitMap<'a> {
    index: &'a Index,
}

impl<'a> GitMap<'a> {
    pub(crate) fn new(index: &'a Index) -> GitMap<'a> {
        GitMap { index }
    }

    /// Records a pairing only after this machine checked it. The first checked pairing for a
    /// git id and kind wins; a later one is refused, stays a claim and is logged. A matching
    /// claim is removed when its pairing is checked.
    pub fn record_checked(
        &self,
        kind: MapKind,
        git_id: &[u8],
        reef: &ObjectId,
    ) -> Result<Recorded, CacheError> {
        check_git_id(git_id)?;
        let kind_byte = kind.as_u8();
        let recorded = self.index.immediate(|conn| {
            let existing: Option<Vec<u8>> = conn
                .query_row(
                    "SELECT reef_id FROM git_map WHERE kind = ?1 AND git_id = ?2",
                    params![kind_byte, git_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(existing) = existing {
                let kept = ObjectId::from_bytes(&existing)
                    .map_err(|error| CacheError::Corrupt(format!("git_map reef_id: {error}")))?;
                if kept == *reef {
                    conn.execute(
                        "DELETE FROM git_claims WHERE kind = ?1 AND git_id = ?2 AND reef_id = ?3",
                        params![kind_byte, git_id, reef.as_bytes().as_slice()],
                    )?;
                    Ok(Recorded::Same)
                } else {
                    conn.execute(
                        "INSERT OR IGNORE INTO git_claims (kind, git_id, reef_id) \
                         VALUES (?1, ?2, ?3)",
                        params![kind_byte, git_id, reef.as_bytes().as_slice()],
                    )?;
                    Ok(Recorded::RefusedSecond { kept })
                }
            } else {
                conn.execute(
                    "INSERT INTO git_map (kind, git_id, reef_id) VALUES (?1, ?2, ?3)",
                    params![kind_byte, git_id, reef.as_bytes().as_slice()],
                )?;
                conn.execute(
                    "DELETE FROM git_claims WHERE kind = ?1 AND git_id = ?2 AND reef_id = ?3",
                    params![kind_byte, git_id, reef.as_bytes().as_slice()],
                )?;
                Ok(Recorded::New)
            }
        })?;
        if let Recorded::RefusedSecond { kept } = recorded {
            tracing::warn!(
                kind = kind_byte,
                git_id = %hex(git_id),
                kept = %kept.hex(),
                refused = %reef.hex(),
                "a later checked pairing lost to the first"
            );
        }
        Ok(recorded)
    }

    /// Records a claim read from a commit's `git_origin`. Claims are never read to resolve,
    /// alias or export an id.
    pub fn record_claim(
        &self,
        kind: MapKind,
        git_id: &[u8],
        reef: &ObjectId,
    ) -> Result<(), CacheError> {
        check_git_id(git_id)?;
        let conn = self.index.conn();
        conn.execute(
            "INSERT OR IGNORE INTO git_claims (kind, git_id, reef_id) VALUES (?1, ?2, ?3)",
            params![kind.as_u8(), git_id, reef.as_bytes().as_slice()],
        )?;
        Ok(())
    }

    /// The checked Reef object for a git id, if this machine checked one.
    pub fn to_reef(&self, kind: MapKind, git_id: &[u8]) -> Result<Option<ObjectId>, CacheError> {
        let conn = self.index.conn();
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

    /// Every claim naming a git id and kind, ordered by Reef id. Reads committed state only:
    /// claims from pending inserts become visible after a flush, so a caller in the instance that
    /// inserted them must flush first.
    pub fn claims(&self, kind: MapKind, git_id: &[u8]) -> Result<Vec<ObjectId>, CacheError> {
        let conn = self.index.conn();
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

    /// The checked git ids for a Reef object and kind, ordered by git id.
    pub fn to_git(&self, kind: MapKind, reef: &ObjectId) -> Result<Vec<Vec<u8>>, CacheError> {
        let conn = self.index.conn();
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
