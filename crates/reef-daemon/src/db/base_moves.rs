//! Queries on `workspace_base_moves` (#424): the notice a workspace carries
//! while another write has moved its change onto a new parent, as ADR 0117
//! decisions 2 to 5 have it.
//!
//! One open row per moved workspace, keyed by its id. The upsert keeps the
//! first move's `from_commit_id` and `first_at` and counts `moves`; the row
//! is cleared when the workspace decides about its own base, its change is
//! abandoned, or it is released or reclaimed.

use rusqlite::{OptionalExtension as _, params};

use super::{Db, DbError};
use crate::model::{RepoId, Timestamp, ids::WorkspaceId};

/// The columns of `workspace_base_moves`, in the order
/// [`BaseMoveRow::from_row`] reads them.
const COLUMNS: &str = "repo_id, workspace_id, by_workspace_id, by_owner, kind, operation_id, \
     below_change_id, from_commit_id, to_commit_id, moves, first_at, last_at";

/// A workspace's open notice that another write moved its change (#424).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseMoveRow {
    /// The repository.
    pub repo_id: RepoId,
    /// The moved workspace.
    pub workspace_id: WorkspaceId,
    /// The workspace the moving operation was recorded for; `None` when it
    /// named none.
    pub by_workspace_id: Option<WorkspaceId>,
    /// That workspace's owner, else the operation's agent, else empty.
    /// Untrusted text, at most 256 bytes.
    pub by_owner: String,
    /// The moving operation's kind, as `v1::OperationKind`'s name:
    /// `OPERATION_KIND_SNAPSHOT` and the like.
    pub kind: String,
    /// The latest moving operation, full hex.
    pub operation_id: String,
    /// The change below whose write moved it.
    pub below_change_id: String,
    /// Its commit before the first move.
    pub from_commit_id: String,
    /// Its commit after the latest move.
    pub to_commit_id: String,
    /// How many moves since the row opened.
    pub moves: u32,
    /// When the row opened.
    pub first_at: Timestamp,
    /// When the latest move was recorded.
    pub last_at: Timestamp,
}

impl BaseMoveRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BaseMoveRow> {
        Ok(BaseMoveRow {
            repo_id: row.get(0)?,
            workspace_id: row.get(1)?,
            by_workspace_id: row.get(2)?,
            by_owner: row.get(3)?,
            kind: row.get(4)?,
            operation_id: row.get(5)?,
            below_change_id: row.get(6)?,
            from_commit_id: row.get(7)?,
            to_commit_id: row.get(8)?,
            moves: row.get(9)?,
            first_at: Timestamp(row.get(10)?),
            last_at: Timestamp(row.get(11)?),
        })
    }
}

impl Db {
    /// Records one move of `row`'s workspace: an insert with `moves = 1`,
    /// or, into an open row, everything but `from_commit_id` and
    /// `first_at`, and `moves + 1`. One statement, on the primary key.
    pub fn record_base_move(&self, row: &BaseMoveRow) -> Result<(), DbError> {
        self.with(|conn| {
            conn.execute(
                "INSERT INTO workspace_base_moves(repo_id, workspace_id, by_workspace_id, by_owner,
                     kind, operation_id, below_change_id, from_commit_id, to_commit_id, moves,
                     first_at, last_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, ?10)
                 ON CONFLICT(workspace_id) DO UPDATE SET
                     repo_id = excluded.repo_id,
                     by_workspace_id = excluded.by_workspace_id,
                     by_owner = excluded.by_owner,
                     kind = excluded.kind,
                     operation_id = excluded.operation_id,
                     below_change_id = excluded.below_change_id,
                     to_commit_id = excluded.to_commit_id,
                     moves = workspace_base_moves.moves + 1,
                     last_at = excluded.last_at",
                params![
                    row.repo_id,
                    row.workspace_id,
                    row.by_workspace_id,
                    row.by_owner,
                    row.kind,
                    row.operation_id,
                    row.below_change_id,
                    row.from_commit_id,
                    row.to_commit_id,
                    row.last_at.0,
                ],
            )?;
            Ok(())
        })
    }

    /// The open notice of `workspace`, if it has one.
    pub fn base_move(&self, workspace: WorkspaceId) -> Result<Option<BaseMoveRow>, DbError> {
        self.with(|conn| {
            conn.query_row(
                &format!("SELECT {COLUMNS} FROM workspace_base_moves WHERE workspace_id = ?1"),
                [workspace],
                BaseMoveRow::from_row,
            )
            .optional()
        })
    }

    /// The open notices of `workspaces`, in one query, for a page.
    pub fn base_moves_for(&self, workspaces: &[WorkspaceId]) -> Result<Vec<BaseMoveRow>, DbError> {
        if workspaces.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = workspaces.iter().map(WorkspaceId::as_hex).collect();
        let json = serde_json::to_string(&ids).unwrap_or_default();
        self.with(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM workspace_base_moves
                 WHERE workspace_id IN (SELECT value FROM json_each(?1))
                 ORDER BY last_at DESC, workspace_id"
            ))?;
            statement
                .query_map([json], BaseMoveRow::from_row)?
                .collect::<Result<_, _>>()
        })
    }

    /// Every open notice of `repo`'s workspaces.
    pub fn base_moves(&self, repo: RepoId) -> Result<Vec<BaseMoveRow>, DbError> {
        self.with(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM workspace_base_moves
                 WHERE repo_id = ?1 ORDER BY last_at DESC, workspace_id"
            ))?;
            statement
                .query_map([repo], BaseMoveRow::from_row)?
                .collect::<Result<_, _>>()
        })
    }

    /// Clears `workspace`'s notice: its own write moved its change, its
    /// change was abandoned, or it is released.
    pub fn clear_base_move(&self, workspace: WorkspaceId) -> Result<usize, DbError> {
        self.with(|conn| {
            conn.execute(
                "DELETE FROM workspace_base_moves WHERE workspace_id = ?1",
                [workspace],
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ids::RepoId;

    /// A row for `workspace`, with the fields a test varies.
    fn row(workspace: WorkspaceId, from: &str, to: &str, at: i64) -> BaseMoveRow {
        BaseMoveRow {
            repo_id: "aaaa000000000001".parse::<RepoId>().unwrap(),
            workspace_id: workspace,
            by_workspace_id: Some("bbbb000000000002".parse().unwrap()),
            by_owner: "alice".to_owned(),
            kind: "OPERATION_KIND_SNAPSHOT".to_owned(),
            operation_id: "cc".repeat(32),
            below_change_id: "dd".repeat(32),
            from_commit_id: from.to_owned(),
            to_commit_id: to.to_owned(),
            moves: 1,
            first_at: Timestamp(at),
            last_at: Timestamp(at),
        }
    }

    // Test 10: the upsert keeps the first commit and the first time.
    #[test]
    fn an_upsert_keeps_the_first_commit() {
        let db = Db::open_in_memory().unwrap();
        let workspace: WorkspaceId = "eeee000000000003".parse().unwrap();
        // A workspace row, for the foreign key.
        db.with(|conn| {
            conn.execute(
                "INSERT INTO repositories(id, root, jj_repo_path, colocated, registered_at)
                 VALUES ('aaaa000000000001', '/src/app', '/src/app/.jj/repo', 0, 1000)",
                [],
            )?;
            conn.execute(
                "INSERT INTO workspaces(id, repo_id, owner, change_id, commit_id, base_tree_id,
                     backend, path, state_dir, state, created_at)
                 VALUES ('eeee000000000003', 'aaaa000000000001', 'bob', 'ab', 'cd', 'ef',
                     'apfs', '/ws/3', '/ws/3/state', 'active', 1000)",
                [],
            )
        })
        .unwrap();
        db.record_base_move(&row(workspace, "old", "first", 1000))
            .unwrap();
        let mut later = row(workspace, "other", "second", 2000);
        later.kind = "OPERATION_KIND_ABANDON".to_owned();
        later.to_commit_id = "second".to_owned();
        db.record_base_move(&later).unwrap();

        let kept = db.base_move(workspace).unwrap().unwrap();
        assert_eq!(kept.from_commit_id, "old", "the first move's commit stays");
        assert_eq!(kept.first_at, Timestamp(1000));
        assert_eq!(kept.to_commit_id, "second");
        assert_eq!(kept.moves, 2);
        assert_eq!(kept.last_at, Timestamp(2000));
        assert_eq!(kept.kind, "OPERATION_KIND_ABANDON");

        assert_eq!(db.base_moves(kept.repo_id).unwrap().len(), 1);
        assert_eq!(db.clear_base_move(workspace).unwrap(), 1);
        assert!(db.base_move(workspace).unwrap().is_none());
    }
}
