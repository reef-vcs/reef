//! Recording a move of another workspace's change (#424, ADR 0117 decisions
//! 2 to 5): the notice the moved workspace carries, and the workspaces a
//! write's answer names.
//!
//! Both paths record from `crate::db::base_moves` after the move is in the
//! view: a snapshot's follow of a workspace its rebase of descendants moved
//! (`kind = SNAPSHOT`), and an explicit write's follow in
//! [`super::Manager::rewrite`]. Recording never fails the write: the move
//! has happened.

use reef_api::v1::OperationKind;

use crate::db::{BaseMoveRow, Db};
use crate::model::{RepoId, Timestamp, WorkspaceId};

/// One move of a workspace's change onto a new parent.
pub(crate) struct BaseMove<'a> {
    /// The repository.
    pub(crate) repo: RepoId,
    /// The moved workspace.
    pub(crate) workspace: WorkspaceId,
    /// The workspace the move was recorded for; `None` when it named none.
    pub(crate) by_workspace: Option<WorkspaceId>,
    /// That workspace's owner, else the operation's agent, else empty.
    pub(crate) by_owner: &'a str,
    /// What the move was: a snapshot, describe, abandon, rebase or edit.
    pub(crate) kind: OperationKind,
    /// The operation that moved it, full hex.
    pub(crate) operation_id: &'a str,
    /// The change below whose write moved it.
    pub(crate) below_change: &'a str,
    /// Its commit before this move.
    pub(crate) from_commit: &'a str,
    /// Its commit after it.
    pub(crate) to_commit: &'a str,
}

/// A workspace a write moved, as its answer names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedWorkspace {
    /// The moved workspace.
    pub id: WorkspaceId,
    /// Its owner, untrusted text.
    pub owner: String,
    /// Its commit before the write.
    pub from_commit_id: String,
    /// And after it.
    pub to_commit_id: String,
}

/// Records `moved`, keeping an open notice's first commit and start time and
/// counting the move. A failure is logged: the move has happened either way.
pub(crate) fn record(db: &Db, moved: &BaseMove<'_>) {
    let now = Timestamp::now();
    let row = BaseMoveRow {
        repo_id: moved.repo,
        workspace_id: moved.workspace,
        by_workspace_id: moved.by_workspace,
        by_owner: cut_owner(moved.by_owner),
        kind: moved.kind.as_str_name().to_owned(),
        operation_id: moved.operation_id.to_owned(),
        below_change_id: moved.below_change.to_owned(),
        from_commit_id: moved.from_commit.to_owned(),
        to_commit_id: moved.to_commit.to_owned(),
        moves: 1,
        first_at: now,
        last_at: now,
    };
    if let Err(error) = db.record_base_move(&row) {
        tracing::warn!(
            workspace_id = %moved.workspace,
            error = %reef_lib::error::ErrorChain(&error),
            "cannot record the move of a workspace's change"
        );
    }
}

/// Clears `workspace`'s notice: its own write moved its change, its change
/// was abandoned, or it is released. A failure is logged.
pub(crate) fn clear(db: &Db, workspace: WorkspaceId) {
    if let Err(error) = db.clear_base_move(workspace) {
        tracing::warn!(
            workspace_id = %workspace,
            error = %reef_lib::error::ErrorChain(&error),
            "cannot clear a workspace's base move"
        );
    }
}

/// `owner` cut to a workspace owner's limit, at a character boundary.
fn cut_owner(owner: &str) -> String {
    let end = owner.floor_char_boundary(super::MAX_OWNER_BYTES);
    owner.get(..end).unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_owner_is_cut_to_the_limit() {
        let long = "é".repeat(super::super::MAX_OWNER_BYTES);
        let cut = cut_owner(&long);
        assert!(cut.len() <= super::super::MAX_OWNER_BYTES);
        assert!(long.starts_with(&cut));
    }
}
