//! A revert of landed work, proposed in the operation that makes it
//! (R3.47, decision 7): the PROPOSED row names the change by the id the
//! revert's plan drew, before the change exists, and takes its commit from
//! the write (`record_in_write`). One undo takes both back. The change is
//! recorded as a revert first (`Db::record_revert`), so the gate knows it
//! by its id across rewrites, undo and restarts.

use std::sync::Arc;

use reef_lib::jj::lifecycle::LifecycleState;
use reef_lib::jj::log::ChangeInfo;
use reef_lib::jj::{ChangeIdHex, OperationIdHex};
use tracing::Instrument as _;

use super::{
    Actor, Facts, LifecycleError, Planned, TransitionRequest, plan_member, record_in_write,
    valid_reason,
};
use crate::daemon::AppState;
use crate::db::TransitionRow;
use crate::model::RepoId;
use crate::remote::tokens::Use;
use crate::repo::RepoThreadError;
use crate::workspace::{Write, WriteRequest};

/// A revert to write, its request checked and its plan read.
#[derive(Clone, Debug)]
pub struct RevertRequest {
    /// The repository.
    pub repo: RepoId,
    /// The local bookmark.
    pub destination: String,
    /// Its head as the caller read it, a full commit id.
    pub expected: String,
    /// The commits, full hex, in request order.
    pub commits: Vec<String>,
    /// The new change's id, from the plan.
    pub change_id: ChangeIdHex,
    /// Its description.
    pub description: String,
    /// The call's agent, marked as `TransitionRequest::agent` is.
    pub agent: Option<String>,
    /// The proposal, when asked for.
    pub propose: Option<Proposal>,
}

/// The proposal a revert asks for.
#[derive(Clone, Debug)]
pub struct Proposal {
    /// The reason.
    pub reason: String,
    /// The declared actor.
    pub actor: Option<Actor>,
    /// The remote token, `(id, name)`.
    pub remote: Option<(String, String)>,
    /// The user email and root the request's revsets read.
    pub scope: (String, std::path::PathBuf),
}

/// What [`revert`] wrote.
#[derive(Debug)]
pub struct RevertOutcome {
    /// The operation.
    pub op_id: Option<OperationIdHex>,
    /// The new change, as written.
    pub change: Option<ChangeInfo>,
    /// Its PROPOSED transition, with a proposal.
    pub transition: Option<TransitionRow>,
}

/// Writes `request`'s revert, with its proposal in the same operation.
/// Runs as its own task, as a transition does, so a caller that stops
/// waiting cannot cut it between its operation and its row. `slot` is a
/// remote request's token slot, held until the task, including its
/// rewrite, ends (#614); `None` for a local caller.
pub async fn revert(
    state: &Arc<AppState>,
    request: RevertRequest,
    slot: Option<Use>,
) -> Result<RevertOutcome, LifecycleError> {
    let state = Arc::clone(state);
    let repo = request.repo;
    // Before the operation, so no revert exists that the gate does not
    // know: a row whose operation never commits names no change.
    state.db.record_revert(
        repo,
        &request.change_id.to_string(),
        &request.destination,
        &request.commits,
    )?;
    crate::old_ids::spawn(
        async move {
            // The request's token slot stays held until the revert's work,
            // including its rewrite, ends (#614).
            let _slot = slot;
            revert_inner(&state, request).await
        }
        .in_current_span(),
    )
    .await
    .map_err(|_| LifecycleError::Thread(RepoThreadError::Panicked { id: repo }))?
}

async fn revert_inner(
    state: &Arc<AppState>,
    request: RevertRequest,
) -> Result<RevertOutcome, LifecycleError> {
    let repo = request.repo;
    let write = |transitions| Write::Revert {
        destination: request.destination.clone(),
        expected: request.expected.clone(),
        commits: request.commits.clone(),
        change_id: request.change_id.clone(),
        description: request.description.clone(),
        transitions,
    };
    let Some(proposal) = &request.propose else {
        let written = state
            .manager
            .rewrite(
                WriteRequest {
                    repo,
                    workspace: None,
                    agent: request.agent.clone(),
                    write: write(Vec::new()),
                },
                None,
            )
            .await?;
        return Ok(RevertOutcome {
            op_id: written.op_id.as_deref().and_then(|id| id.parse().ok()),
            change: written.change,
            transition: None,
        });
    };
    if !valid_reason(&proposal.reason) {
        return Err(LifecycleError::InvalidReason);
    }
    let shared = Arc::new(state.manager.repo_lock(repo).read_owned().await);
    let lifecycle_lock = state.lifecycle.lock(repo);
    let _held = lifecycle_lock.lock().await;
    let change = request.change_id.to_string();
    let transition = TransitionRequest {
        repo,
        workspace: None,
        user_email: proposal.scope.0.clone(),
        root: proposal.scope.1.clone(),
        revision: change.clone(),
        to: LifecycleState::Proposed,
        expected_state: None,
        expected_commit: String::new(),
        reason: proposal.reason.clone(),
        superseded_by: String::new(),
        destination: request.destination.clone(),
        actor: proposal.actor,
        agent: request.agent.clone(),
        remote: proposal.remote.clone(),
        device: false,
        stack: false,
    };
    let facts = Facts {
        info: None,
        change: change.clone(),
        commit: String::new(),
        superseded_by: None,
        destination: Some(request.destination.clone()),
    };
    let row = plan_member(
        state,
        &transition,
        &facts,
        None,
        facts.destination.as_ref(),
        false,
    )?
    .ok_or(LifecycleError::NotWritten)?;
    let planned = Planned { row, owner: None };
    let write_request = WriteRequest {
        repo,
        workspace: None,
        agent: request.agent.clone(),
        write: write(vec![planned.record()]),
    };
    let (recorded, written) = record_in_write(
        state,
        repo,
        std::slice::from_ref(&planned),
        write_request,
        shared,
    )
    .await?;
    tracing::info!(
        change_id = %change,
        op_id = %recorded.op_id,
        "revert proposed"
    );
    Ok(RevertOutcome {
        op_id: Some(recorded.op_id),
        change: written.change,
        transition: recorded
            .rows
            .into_iter()
            .find(|row| row.change_id == change),
    })
}
