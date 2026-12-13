//! A moved workspace's notice (#424, ADR 0117 decisions 2 to 4), as
//! `GetWorkspace`, `GetStatus` and `ListWorkspaces` read it, and the
//! workspaces built on a workspace's change.
//!
//! The record is written off the repository thread by
//! [`crate::workspace::base_moves`]; this module answers the messages.
//! `workspaces_above` costs one `index().is_ancestor` lookup per other
//! active workspace of the repository, and never a revset over the graph.

use std::sync::Arc;

use reef_api::v1;
use reef_lib::jj::{CommitIdHex, ReadonlyRepo};

use crate::daemon::AppState;
use crate::db::BaseMoveRow;
use crate::model::{WorkspaceId, WorkspaceRecord, WorkspaceState};
use crate::service::convert::timestamp;
use crate::workspace::MovedWorkspace;

/// The workspaces `workspaces_above` lists at most.
const ABOVE_LIMIT: usize = 10;

/// Sets each workspace's `base_move` from one query over the page.
pub(crate) fn attach(state: &AppState, workspaces: &mut [v1::Workspace]) {
    let ids: Vec<WorkspaceId> = workspaces
        .iter()
        .filter_map(|workspace| workspace.id.parse().ok())
        .collect();
    let rows = match state.db.base_moves_for(&ids) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot read the workspaces' base moves");
            return;
        }
    };
    for row in rows {
        let id = row.workspace_id.as_hex();
        if let Some(workspace) = workspaces.iter_mut().find(|workspace| workspace.id == id) {
            workspace.base_move = Some(message(&row));
        }
    }
}

/// `workspace`'s notice, if it has one.
pub(crate) fn of_workspace(state: &AppState, workspace: WorkspaceId) -> Option<v1::BaseMove> {
    match state.db.base_move(workspace) {
        Ok(row) => row.as_ref().map(message),
        Err(error) => {
            tracing::warn!(workspace_id = %workspace, error = %reef_lib::error::ErrorChain(&error), "cannot read a workspace's base move");
            None
        }
    }
}

/// The repository's other active workspaces built on `record`'s change, at
/// most [`ABOVE_LIMIT`] newest first, and how many in all: their
/// working-copy commits descend from its own. Empty for a workspace that is
/// not active.
pub(crate) async fn above(
    state: &Arc<AppState>,
    record: &WorkspaceRecord,
    loaded: Option<Arc<ReadonlyRepo>>,
) -> (Vec<v1::WorkspaceAbove>, u32) {
    if record.state != WorkspaceState::Active {
        return (Vec::new(), 0);
    }
    let repo = record.repo_id;
    let others: Vec<WorkspaceRecord> = match state
        .db
        .workspaces(Some(repo), &[WorkspaceState::Active])
    {
        Ok(rows) => rows
            .into_iter()
            .filter(|row| row.id != record.id && row.change_id != record.change_id)
            .collect(),
        Err(error) => {
            tracing::warn!(%repo, error = %reef_lib::error::ErrorChain(&error), "cannot read the workspaces built on a change");
            return (Vec::new(), 0);
        }
    };
    if others.is_empty() {
        return (Vec::new(), 0);
    }
    let found = async {
        let handle = state.manager.handle(repo).ok()?;
        let this = record.commit_id.parse::<CommitIdHex>().ok()?;
        let head = match loaded {
            Some(head) => head,
            None => state.reads.current(&handle).await.ok()?,
        };
        let commits: Vec<(WorkspaceRecord, CommitIdHex)> = others
            .iter()
            .filter_map(|row| {
                let commit = row.commit_id.parse::<CommitIdHex>().ok()?;
                Some((row.clone(), commit))
            })
            .collect();
        let (stop, _guard) = state.reads.stop();
        state
            .reads
            .run(&handle, move || async move {
                let mut descendants = Vec::new();
                for (row, commit) in commits {
                    if stop.requested() {
                        break;
                    }
                    if reef_lib::jj::revset::is_ancestor(&head, &this, &commit)
                        .await
                        .unwrap_or(false)
                    {
                        descendants.push(row);
                    }
                }
                descendants
            })
            .await
            .ok()
    }
    .await
    .unwrap_or_default();
    let count = u32::try_from(found.len()).unwrap_or(u32::MAX);
    let mut rows = found;
    // Newest created first, ties by id descending, as the lists order.
    rows.sort_by_key(|row| std::cmp::Reverse((row.created_at.0, row.id.as_hex())));
    rows.truncate(ABOVE_LIMIT);
    let above = rows
        .iter()
        .map(|row| v1::WorkspaceAbove {
            workspace_id: row.id.as_hex(),
            owner: cut_owner(&row.owner),
            commit_id: row.commit_id.clone(),
        })
        .collect();
    (above, count)
}

/// The workspaces a write moved, as its answer names them.
pub(crate) fn messages(moved: &[MovedWorkspace]) -> Vec<v1::MovedWorkspace> {
    moved
        .iter()
        .map(|moved| v1::MovedWorkspace {
            workspace_id: moved.id.as_hex(),
            owner: cut_owner(&moved.owner),
            from_commit_id: moved.from_commit_id.clone(),
            to_commit_id: moved.to_commit_id.clone(),
        })
        .collect()
}

/// A row as its message.
fn message(row: &BaseMoveRow) -> v1::BaseMove {
    v1::BaseMove {
        by_workspace_id: row
            .by_workspace_id
            .map_or_else(String::new, |id| id.as_hex()),
        by_owner: cut_owner(&row.by_owner),
        kind: v1::OperationKind::from_str_name(&row.kind).map_or(0, |kind| kind as i32),
        operation_id: row.operation_id.clone(),
        below_change_id: row.below_change_id.clone(),
        from_commit_id: row.from_commit_id.clone(),
        to_commit_id: row.to_commit_id.clone(),
        moves: row.moves,
        first_at: Some(timestamp(row.first_at)),
        last_at: Some(timestamp(row.last_at)),
    }
}

/// `owner` cut to a workspace owner's limit, as a workspace's own is on a
/// read (#431).
fn cut_owner(owner: &str) -> String {
    let end = owner.floor_char_boundary(crate::workspace::MAX_OWNER_BYTES);
    owner.get(..end).unwrap_or_default().to_owned()
}
