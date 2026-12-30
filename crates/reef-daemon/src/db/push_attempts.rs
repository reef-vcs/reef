//! `push_attempts` (R4.14, ADR 0070): one row per commit a push tried to put
//! on a branch and no record has followed yet.

use rusqlite::params;

use super::{Db, DbError};
use crate::model::{RepoId, Timestamp};

/// The most rows kept per branch: the newest.
const KEPT: i64 = 20;

/// One unrecorded push.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushAttempt {
    /// The repository.
    pub repo_id: RepoId,
    /// The git remote.
    pub git_remote: String,
    /// The remote branch.
    pub branch: String,
    /// The commit pushed.
    pub commit_id: String,
    /// What recording it needs (`PushPlan::to_record`).
    pub record: String,
    /// When git was started.
    pub started_at: Timestamp,
}

impl Db {
    /// Keeps `row`, dropping the branch's oldest past `KEPT`.
    pub fn put_push_attempt(&self, row: &PushAttempt) -> Result<(), DbError> {
        self.with(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO push_attempts
                     (repo_id, git_remote, branch, commit_id, record, started_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    row.repo_id,
                    row.git_remote,
                    row.branch,
                    row.commit_id,
                    row.record,
                    row.started_at,
                ],
            )?;
            conn.execute(
                "DELETE FROM push_attempts
                 WHERE repo_id = ?1 AND git_remote = ?2 AND branch = ?3 AND commit_id NOT IN (
                     SELECT commit_id FROM push_attempts
                     WHERE repo_id = ?1 AND git_remote = ?2 AND branch = ?3
                     ORDER BY started_at DESC LIMIT ?4)",
                params![row.repo_id, row.git_remote, row.branch, KEPT],
            )?;
            Ok(())
        })
    }

    /// The unrecorded pushes of `branch` to `remote`, newest first.
    pub fn push_attempts(
        &self,
        repo: RepoId,
        remote: &str,
        branch: &str,
    ) -> Result<Vec<PushAttempt>, DbError> {
        self.with(|conn| {
            conn.prepare(
                "SELECT commit_id, record, started_at FROM push_attempts
                 WHERE repo_id = ?1 AND git_remote = ?2 AND branch = ?3
                 ORDER BY started_at DESC",
            )?
            .query_map(params![repo, remote, branch], |row| {
                Ok(PushAttempt {
                    repo_id: repo,
                    git_remote: remote.to_owned(),
                    branch: branch.to_owned(),
                    commit_id: row.get(0)?,
                    record: row.get(1)?,
                    started_at: row.get(2)?,
                })
            })?
            .collect()
        })
    }

    /// Forgets the push of `commit` to `branch`: it changed nothing.
    pub fn delete_push_attempt(
        &self,
        repo: RepoId,
        remote: &str,
        branch: &str,
        commit: &str,
    ) -> Result<(), DbError> {
        self.with(|conn| {
            conn.execute(
                "DELETE FROM push_attempts
                 WHERE repo_id = ?1 AND git_remote = ?2 AND branch = ?3 AND commit_id = ?4",
                params![repo, remote, branch, commit],
            )?;
            Ok(())
        })
    }

    /// Forgets `branch`'s unrecorded pushes to `remote`: one was recorded.
    pub fn delete_push_attempts(
        &self,
        repo: RepoId,
        remote: &str,
        branch: &str,
    ) -> Result<(), DbError> {
        self.with(|conn| {
            conn.execute(
                "DELETE FROM push_attempts
                 WHERE repo_id = ?1 AND git_remote = ?2 AND branch = ?3",
                params![repo, remote, branch],
            )?;
            Ok(())
        })
    }
}
