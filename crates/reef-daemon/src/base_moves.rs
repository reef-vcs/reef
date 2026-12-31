//! A moved workspace's notice (#424, ADR 0117 decisions 2 to 4), as
//! `GetWorkspace`, `GetStatus` and `ListWorkspaces` read it, and the
//! workspaces built on a workspace's change.
//!
//! The record is written off the repository thread by
//! [`crate::workspace::base_moves`]; this module answers the messages.
//! `workspaces_above` costs one `index().is_ancestor` lookup per other
//! active workspace of the repository, and a change lookup for one jj
//! forgot, and never a revset over the graph.

use std::error::Error;
use std::sync::Arc;

use reef_api::v1;
use reef_lib::jj::{ChangeIdHex, CommitIdHex, ReadonlyRepo, history, revset, view_wc_commit};

use crate::daemon::AppState;
use crate::db::BaseMoveRow;
use crate::model::{WorkspaceId, WorkspaceRecord, WorkspaceState};
use crate::read::ReadError;
use crate::repo::RepoHandle;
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

/// Sets `workspace`'s `workspaces_above` and `workspaces_above_count` for
/// `record`. When they cannot be read, logs why and sets
/// `workspaces_above_unread`, so the rest of the answer stands and no
/// caller takes the empty list for "none".
pub(crate) async fn attach_above(
    state: &Arc<AppState>,
    record: &WorkspaceRecord,
    loaded: Option<Arc<ReadonlyRepo>>,
    workspace: &mut v1::Workspace,
) {
    match above(state, record, loaded).await {
        Ok((above, count)) => {
            workspace.workspaces_above = above;
            workspace.workspaces_above_count = count;
        }
        Err(error) => {
            tracing::warn!(workspace_id = %record.id, error = %reef_lib::error::ErrorChain(&*error), "cannot read who is built on a workspace's change");
            workspace.workspaces_above_unread = true;
        }
    }
}

/// The repository's other active workspaces built on `record`'s change, at
/// most [`ABOVE_LIMIT`] newest first, and how many in all: their
/// working-copy commits descend from its own. Empty for a workspace that is
/// not active.
async fn above(
    state: &Arc<AppState>,
    record: &WorkspaceRecord,
    loaded: Option<Arc<ReadonlyRepo>>,
) -> Result<(Vec<v1::WorkspaceAbove>, u32), Box<dyn Error + Send + Sync>> {
    if record.state != WorkspaceState::Active {
        return Ok((Vec::new(), 0));
    }
    let repo = record.repo_id;
    let others: Vec<WorkspaceRecord> = state
        .db
        .workspaces(Some(repo), &[WorkspaceState::Active])?
        .into_iter()
        .filter(|row| row.id != record.id && row.change_id != record.change_id)
        .collect();
    if others.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let handle = state.manager.handle(repo)?;
    let others = Arc::new(others);
    let found = if let Some(head) = loaded {
        built_on(state, &handle, head, record, &others).await?.ok()
    } else {
        None
    };
    // A status's view may be older than a row it cannot place, as after a
    // forgotten workspace's next snapshot: the current one is asked then.
    let mut rows = if let Some(rows) = found {
        rows
    } else {
        let head = state.reads.current(&handle).await?;
        built_on(state, &handle, head, record, &others)
            .await?
            .map_err(|unplaced| {
                format!("the view cannot tell whether workspace {unplaced} is built on the change")
            })?
    };
    let count = u32::try_from(rows.len()).unwrap_or(u32::MAX);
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
    Ok((above, count))
}

/// The rows of `others` built on `record`'s change as `head` shows them, or
/// the first one `head` cannot tell about. A descendant is built on it
/// whichever commits were compared. Any other row is known not to be only
/// when `head` shows both sides ([`Commits::shown`]): a write rebases what it
/// shows, and leaves a hidden commit behind.
async fn built_on(
    state: &Arc<AppState>,
    handle: &RepoHandle,
    head: Arc<ReadonlyRepo>,
    record: &WorkspaceRecord,
    others: &Arc<Vec<WorkspaceRecord>>,
) -> Result<Result<Vec<WorkspaceRecord>, WorkspaceId>, Box<dyn Error + Send + Sync>> {
    let (record, others) = (record.clone(), Arc::clone(others));
    let (stop, _guard) = state.reads.stop();
    state
        .reads
        .run(handle, move || async move {
            let mut descendants = Vec::new();
            let this = commits_of(&head, &record).await?;
            for row in others.iter() {
                if stop.requested() {
                    return Err(ReadError::Cancelled.into());
                }
                let commits = commits_of(&head, row).await?;
                if descends(&head, &commits.ids, &this.ids).await? {
                    descendants.push(row.clone());
                } else if !(this.shown && commits.shown) {
                    return Ok(Err(row.id));
                }
            }
            Ok(Ok(descendants))
        })
        .await?
}

/// Whether any of `commits` descends from any of `below`.
async fn descends(
    head: &ReadonlyRepo,
    commits: &[CommitIdHex],
    below: &[CommitIdHex],
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    for below in below {
        for commit in commits {
            if revset::is_ancestor(head, below, commit).await? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The commits a workspace is on, as far as a view tells.
struct Commits {
    /// None when the view knows neither the workspace's commit nor its change.
    ids: Vec<CommitIdHex>,
    /// The view shows them as its working copy or its change. Otherwise `ids`
    /// holds only the row's commit, which no later write moves.
    shown: bool,
}

/// The commits `row`'s workspace is on in `head`. The view's working-copy
/// commit comes first, not the row's (#738): a row names the commit from
/// before a rebase until its workspace follows, and may be newer than `head`.
/// A workspace the view has no working copy for (`jj workspace forget`) never
/// follows, so its change's visible commits are asked next (#771), and its
/// row's commit last.
async fn commits_of(
    head: &ReadonlyRepo,
    row: &WorkspaceRecord,
) -> Result<Commits, Box<dyn Error + Send + Sync>> {
    if let Some(commit) = view_wc_commit(head, &row.id.jj_workspace_name()) {
        return Ok(Commits {
            ids: vec![commit],
            shown: true,
        });
    }
    let recorded = row.commit_id.parse::<CommitIdHex>()?;
    let change = (row.change_id.parse::<ChangeIdHex>()?, recorded.clone());
    let visible = history::change_states(head, &[change], None)
        .await?
        .into_iter()
        .flat_map(|state| state.visible)
        .collect::<Vec<_>>();
    if !visible.is_empty() {
        return Ok(Commits {
            ids: visible,
            shown: true,
        });
    }
    let known = revset::has_commit(head, &recorded).await?;
    Ok(Commits {
        ids: known.then_some(recorded).into_iter().collect(),
        shown: false,
    })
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
