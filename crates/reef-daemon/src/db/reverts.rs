//! Queries on `reverts` (R3.47, ADR 0107): the changes `RevertChange`
//! made, by change id, which a rewrite keeps.

use rusqlite::{OptionalExtension as _, params};

use super::{Db, DbError};
use crate::model::{RepoId, Timestamp};

impl Db {
    /// Records that `change`, onto `destination`, reverts `commits`. Written
    /// before the revert's operation, and kept if that operation never
    /// commits; recording it again keeps the first row.
    pub fn record_revert(
        &self,
        repo: RepoId,
        change: &str,
        destination: &str,
        commits: &[String],
    ) -> Result<(), DbError> {
        self.with(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO reverts(repo_id, change_id, destination, commits, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![repo, change, destination, commits.join(" "), Timestamp::now()],
            )?;
            Ok(())
        })
    }

    /// Whether `RevertChange` made `change`.
    pub fn is_revert(&self, repo: RepoId, change: &str) -> Result<bool, DbError> {
        self.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT 1 FROM reverts WHERE repo_id = ?1 AND change_id = ?2",
                    params![repo, change],
                    |_| Ok(()),
                )
                .optional()?
                .is_some())
        })
    }
}
