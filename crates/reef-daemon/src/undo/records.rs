//! The daemon's record of an undo (R3.26): a pending row written before the
//! undo's operation, whose `reef.undo` attribute carries its id, committed
//! with the operation's id after. The next start confirms a pending row by
//! finding its operation, or drops it, as R3.09's transitions do.
//!
//! A dependent whose owner is not the caller gets a row here, which derives
//! its `undone_operation` conflict; the caller's own dependents are listed
//! in the response but marked nothing.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use futures::FutureExt as _;
use reef_lib::error::ErrorChain;
use reef_lib::jj::OperationIdHex;
use reef_lib::jj::oplog::{UndoAttr, UndoneDependent};
use reef_lib::jj::undo::find_undos;

use crate::daemon::AppState;
use crate::db::{DbError, OwnerColumns, UndoDependentRow, UndoRecordRow};
use crate::model::{RepoId, Timestamp, WorkspaceId};

/// How far before a pending row's creation its operation may have ended: a
/// clock that moved back, or an operation that took a while to commit.
const PENDING_SLACK: Duration = Duration::from_mins(5);

/// How long GC keeps a closed dependent row and a record with no row left,
/// as assignments are kept.
const RETENTION: Duration = Duration::from_hours(24 * 30);

/// How long a pending record can still be awaiting `confirm` for the carry
/// follower: an older row is a write that never happened (a client dropped
/// between `begin` and its operation), and `resolve_pending` drops it at
/// start. The only miss is a snapshot that takes longer than an hour.
const PENDING_CARRY_AGE: Duration = Duration::from_hours(1);

/// Writes the pending record of an undo of `undone_operation_id`, before
/// its operation, with who makes it. Blocking.
#[expect(
    clippy::too_many_arguments,
    reason = "the caller's facts, one each, beside the operation"
)]
pub(crate) fn begin(
    state: &AppState,
    repo: RepoId,
    undone_operation_id: &str,
    actor: &str,
    scope: &str,
    agent: Option<&str>,
    workspace: Option<WorkspaceId>,
    remote: Option<(&str, &str)>,
    web: Option<&str>,
) -> Result<UndoRecordRow, DbError> {
    let session = match workspace {
        Some(id) => state.db.live_provenance_session(&id.as_hex())?,
        None => None,
    };
    let record = UndoRecordRow {
        repo_id: repo,
        id: crate::identity::new_id("und_"),
        status: "pending".to_owned(),
        undone_operation_id: undone_operation_id.to_owned(),
        operation_id: None,
        actor: actor.to_owned(),
        scope: scope.to_owned(),
        agent: agent.map(str::to_owned),
        workspace_id: workspace.map(|id| id.as_hex()),
        session_id: session.as_ref().map(|row| row.session_id.clone()),
        identity_id: session.as_ref().and_then(|row| row.identity_id.clone()),
        client_session: session
            .as_ref()
            .and_then(|row| row.declared.client_session.clone())
            .filter(|session| !session.is_empty()),
        remote_token_id: remote.map(|(id, _)| id.to_owned()),
        remote_token_name: remote.map(|(_, name)| name.to_owned()),
        web_session: web.map(str::to_owned),
        operation_collected: false,
        created_at: Timestamp::now(),
    };
    state.db.insert_pending_undo(&record)?;
    Ok(record)
}

/// Deletes `record`: its undo was refused before writing anything.
pub(crate) fn abandon(state: &AppState, repo: RepoId, record: &UndoRecordRow) {
    if let Err(error) = state.db.delete_pending_undo(repo, &record.id) {
        tracing::warn!(%repo, undo = %record.id, error = %ErrorChain(&error), "cannot drop a pending undo record; the next start does");
    }
}

/// Commits `record` with its undo's operation, writes a row for each
/// dependent whose owner is not the caller, closes the mark of the undo it
/// undid (`redone`), and tells each proposed dependent's session. Returns
/// the changes it marked. Failures are logged: the undo has been written,
/// and a read that fails degrades the answer, not the write.
pub(crate) async fn confirm(
    state: &std::sync::Arc<AppState>,
    repo: RepoId,
    record: &UndoRecordRow,
    operation_id: &str,
    dependents: &[UndoneDependent],
) -> HashSet<String> {
    let now = Timestamp::now();
    let mut rows = Vec::new();
    let mut marked = HashSet::new();
    for dependent in dependents {
        let owner = match crate::assign::default_owner(state, repo, &dependent.change) {
            Ok(owner) => owner,
            Err(error) => {
                tracing::warn!(%repo, change = %dependent.change, error = %ErrorChain(&error), "cannot read a dependent's owner; marking it");
                None
            }
        };
        if is_the_callers(record, owner.as_ref()) {
            continue;
        }
        marked.insert(dependent.change.clone());
        rows.push(UndoDependentRow {
            repo_id: repo,
            undo_id: record.id.clone(),
            change_id: dependent.change.clone(),
            below_change_id: dependent.below.clone(),
            from_commit_id: dependent.from.clone(),
            to_commit_id: dependent.to.clone(),
            conflicted: dependent.conflicted,
            closed_at: None,
            close_reason: None,
            close_transition_id: None,
        });
    }
    if let Err(error) = state.db.commit_undo(repo, &record.id, operation_id, &rows) {
        tracing::warn!(%repo, undo = %record.id, error = %ErrorChain(&error), "cannot commit the undo record; the next start does");
        // Nothing was written, so nothing is marked.
        return HashSet::new();
    }
    // Undoing the undo restores the dependent exactly: its mark goes.
    if let Err(error) =
        state
            .db
            .close_undone_of_operation(repo, &record.undone_operation_id, "redone", now)
    {
        tracing::warn!(%repo, error = %ErrorChain(&error), "cannot close the marks of the undo undone");
    }
    // The instruction names the undo's operation, which the pending record
    // did not have yet.
    let committed = UndoRecordRow {
        operation_id: Some(operation_id.to_owned()),
        ..record.clone()
    };
    for row in &rows {
        let proposed = state
            .db
            .lifecycle_row(repo, &row.change_id)
            .ok()
            .flatten()
            .is_some_and(|lifecycle| lifecycle.state == "proposed" || lifecycle.state == "queued");
        if proposed {
            tell(state, repo, row, &committed).await;
        }
    }
    state.assignments.wake();
    marked
}

/// Writes the instruction for `row`'s change.
async fn tell(
    state: &std::sync::Arc<AppState>,
    repo: RepoId,
    row: &UndoDependentRow,
    record: &UndoRecordRow,
) {
    let held = crate::undo::dependents::Held {
        record: record.clone(),
        dependent: row.clone(),
    };
    let text = crate::undo::dependents::instruction(&held);
    crate::landing::instruct::write(
        state,
        repo,
        &row.change_id,
        (text, String::new()),
        ("reef-undo", Some(record.created_at)),
        "Undone",
    )
    .await;
}

/// Whether `owner` is the undo's own caller: its session, its workspace, or
/// a session of the same identity and declared client session (R3.27's
/// following). A person's undo has no owner of its own, so it marks every
/// dependent.
pub(crate) fn is_the_callers(record: &UndoRecordRow, owner: Option<&OwnerColumns>) -> bool {
    if record.actor != "agent" {
        return false;
    }
    let Some(owner) = owner else {
        return false;
    };
    let same_session = owner.session_id.is_some() && owner.session_id == record.session_id;
    let same_workspace = owner.workspace_id.is_some() && owner.workspace_id == record.workspace_id;
    let same_agent = match (
        owner.identity_id.as_deref(),
        record.identity_id.as_deref(),
        owner.client_session.as_deref(),
        record.client_session.as_deref(),
    ) {
        (Some(identity), Some(caller), Some(client), Some(session)) => {
            identity == caller && !client.is_empty() && client == session
        }
        _ => false,
    };
    same_session || same_workspace || same_agent
}

/// The operations of `rows`, a repository's pending records, by record id:
/// each with the operation's full id and its `reef.undo` attribute. `None`
/// when the repository is not open or the read fails, which is logged; the
/// rows then stay pending.
async fn operations_of(
    state: &std::sync::Arc<AppState>,
    repo: RepoId,
    rows: &[UndoRecordRow],
) -> Option<HashMap<String, (OperationIdHex, UndoAttr)>> {
    if rows.is_empty() {
        return Some(HashMap::new());
    }
    let handle = state.repos.get(repo)?;
    let ids: BTreeSet<String> = rows.iter().map(|row| row.id.clone()).collect();
    let oldest = rows
        .iter()
        .map(|row| row.created_at)
        .min()
        .unwrap_or(Timestamp(0));
    let not_before = (std::time::UNIX_EPOCH
        + Duration::from_millis(u64::try_from(oldest.0).unwrap_or(0)))
    .checked_sub(PENDING_SLACK)
    .unwrap_or(std::time::UNIX_EPOCH);
    let found = handle
        .call_async(move |head| {
            async move {
                let repo = head
                    .refresh()
                    .await
                    .map_err(|error| ErrorChain(&error).to_string())?;
                find_undos(&repo, &ids, not_before)
                    .await
                    .map_err(|error| ErrorChain(&error).to_string())
            }
            .boxed_local()
        })
        .await;
    match found {
        Ok(Ok(found)) => Some(found),
        Ok(Err(error)) => {
            tracing::warn!(%repo, %error, "cannot look for pending undos' operations");
            None
        }
        Err(error) => {
            tracing::warn!(%repo, error = %ErrorChain(&error), "cannot look for pending undos' operations");
            None
        }
    }
}

/// `repo`'s pending records whose operations exist, each with its
/// operation and `reef.undo` attribute: what the carry follower skips
/// before `confirm` writes the dependent rows.
pub(crate) async fn pending_operations(
    state: &std::sync::Arc<AppState>,
    repo: RepoId,
) -> Vec<(UndoRecordRow, OperationIdHex, UndoAttr)> {
    let rows: Vec<UndoRecordRow> = match state.db.pending_undos() {
        Ok(rows) => rows.into_iter().filter(|row| row.repo_id == repo).collect(),
        Err(error) => {
            tracing::warn!(%repo, error = %ErrorChain(&error), "cannot read pending undo records");
            return Vec::new();
        }
    };
    let rows = carry_candidates(rows, Timestamp::now());
    let Some(found) = operations_of(state, repo, &rows).await else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|row| {
            found
                .get(&row.id)
                .map(|(operation, attr)| (row, operation.clone(), attr.clone()))
        })
        .collect()
}

/// The pending rows young enough to be awaiting `confirm`; older ones are a
/// write that never happened.
fn carry_candidates(rows: Vec<UndoRecordRow>, now: Timestamp) -> Vec<UndoRecordRow> {
    let age = i64::try_from(PENDING_CARRY_AGE.as_millis()).unwrap_or(i64::MAX);
    let cutoff = Timestamp(now.0.saturating_sub(age));
    rows.into_iter()
        .filter(|row| row.created_at >= cutoff)
        .collect()
}

/// At start, before the socket serves: commits every pending undo record
/// whose operation exists, with the dependents its attribute names, and
/// drops the others. A repository that is not open keeps its rows for the
/// next start.
pub(crate) async fn resolve_pending(state: &std::sync::Arc<AppState>) {
    let pending = match state.db.pending_undos() {
        Ok(pending) => pending,
        Err(error) => {
            tracing::error!(error = %ErrorChain(&error), "cannot read pending undo records");
            return;
        }
    };
    let mut by_repo: HashMap<RepoId, Vec<UndoRecordRow>> = HashMap::new();
    for row in pending {
        by_repo.entry(row.repo_id).or_default().push(row);
    }
    for (repo, rows) in by_repo {
        let Some(found) = operations_of(state, repo, &rows).await else {
            continue;
        };
        let (mut committed, mut dropped) = (0, 0);
        for row in rows {
            if let Some((operation, attr)) = found.get(&row.id) {
                confirm(state, repo, &row, &operation.to_string(), &attr.dependents).await;
                committed += 1;
            } else {
                abandon(state, repo, &row);
                dropped += 1;
            }
        }
        if committed + dropped > 0 {
            tracing::info!(%repo, committed, dropped, "resolved pending undo records");
        }
    }
}

/// The `reef.undo` attribute for a record: who undid it, on whose
/// authority, and the record's id.
pub(crate) fn attribute(record: &UndoRecordRow) -> UndoAttr {
    UndoAttr::new(record.actor.clone(), record.scope.clone()).with_id(record.id.clone())
}

/// Maps the records' operation ids through GC's rewrite, beside the
/// lifecycle transitions' (R3.26).
pub(crate) fn map_operations(
    state: &AppState,
    repo: RepoId,
    rewritten: &[(OperationIdHex, OperationIdHex)],
) {
    let map: HashMap<String, String> = rewritten
        .iter()
        .map(|(old, new)| (old.to_string(), new.to_string()))
        .collect();
    match state.db.map_undo_operations(repo, &map) {
        Ok((mapped, collected)) if mapped + collected > 0 => {
            tracing::info!(%repo, mapped, collected, "mapped undo records' operation ids");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%repo, error = %ErrorChain(&error), "cannot map undo records' operation ids");
        }
    }
}

/// GC's step for the records (R3.26): closes an open mark whose change has
/// no visible commit (`abandoned`) or is immutable (`immutable`), then
/// deletes rows closed before `keep_newer` and records left with none.
pub(crate) async fn gc(
    state: &AppState,
    repo: RepoId,
    keep_newer: Timestamp,
) -> Result<(u64, u64), DbError> {
    if let Some(read) = crate::undo::dependents::try_held(state, repo, None, &[]).await {
        let open = state.db.open_undone(repo, None)?;
        for (record, dependent) in open {
            if read.held.contains_key(&dependent.change_id) {
                continue;
            }
            let reason = if read.immutable.contains(&dependent.change_id) {
                "immutable"
            } else if !read.visible.contains(&dependent.change_id) {
                "abandoned"
            } else {
                continue;
            };
            state.db.close_undone(
                repo,
                &record.id,
                &dependent.change_id,
                reason,
                Timestamp::now(),
            )?;
        }
    }
    let retention = i64::try_from(RETENTION.as_millis()).unwrap_or(i64::MAX);
    let before = Timestamp(Timestamp::now().0.saturating_sub(retention)).min(keep_newer);
    state.db.gc_undo(repo, before)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(id: &str, created_at: Timestamp) -> UndoRecordRow {
        UndoRecordRow {
            repo_id: "aaaa000000000001".parse().unwrap(),
            id: id.to_owned(),
            status: "pending".to_owned(),
            undone_operation_id: "00".repeat(32),
            operation_id: None,
            actor: "agent".to_owned(),
            scope: "own".to_owned(),
            agent: None,
            workspace_id: None,
            session_id: None,
            identity_id: None,
            client_session: None,
            remote_token_id: None,
            remote_token_name: None,
            web_session: None,
            operation_collected: false,
            created_at,
        }
    }

    #[test]
    fn a_stale_pending_row_is_not_a_carry_candidate() {
        let now = Timestamp(10_000_000);
        let stale = pending("und_0000000000000001", Timestamp(now.0 - 3_600_001));
        let fresh = pending("und_0000000000000002", Timestamp(now.0 - 60_000));
        let kept = carry_candidates(vec![stale, fresh.clone()], now);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, fresh.id);
    }
}
