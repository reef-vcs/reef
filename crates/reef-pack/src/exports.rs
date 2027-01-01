//! `git_exports` (R4.16): git's ids of objects, as this machine computed them. It is a cache.
//! An id depends on the object alone, so a row that is gone is computed again and comes out
//! the same, and a row grants nothing: no reader may take one as a check of anything else.

use reef_objects::ObjectId;
use rusqlite::{OptionalExtension as _, params};

use crate::cache::{CacheError, ObjectCache};
use crate::gitmap::MapKind;

impl ObjectCache {
    /// The git id computed for `reef` before, if it is remembered. It is 20 or 32 bytes: the
    /// caller asks for one hash and takes a row of that length only.
    pub fn exported(&self, kind: MapKind, reef: &ObjectId) -> Result<Option<Vec<u8>>, CacheError> {
        let conn = self.index.conn();
        let mut statement =
            conn.prepare_cached("SELECT git_id FROM git_exports WHERE kind = ?1 AND reef_id = ?2")?;
        Ok(statement
            .query_row(params![kind.as_u8(), reef.as_bytes().as_slice()], |row| {
                row.get(0)
            })
            .optional()?)
    }

    /// Remembers the git ids of `rows`, in one transaction.
    pub fn remember_exports(
        &self,
        rows: &[(MapKind, ObjectId, Vec<u8>)],
    ) -> Result<(), CacheError> {
        if rows.is_empty() {
            return Ok(());
        }
        self.index.immediate(|conn| {
            let mut statement = conn.prepare_cached(
                "INSERT OR REPLACE INTO git_exports (kind, reef_id, git_id) VALUES (?1, ?2, ?3)",
            )?;
            for (kind, reef, git_id) in rows {
                statement.execute(params![
                    kind.as_u8(),
                    reef.as_bytes().as_slice(),
                    git_id.as_slice()
                ])?;
            }
            Ok(())
        })
    }
}
