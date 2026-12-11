//! Intent conflict escalation (R3.29, ADR 0114; `docs/conflicts.md`, "What
//! to build, or how").
//!
//! A resolver that finds the sides of its conflict disagree on what to
//! build does not pick one: it asks a person. The question is a help
//! request with reason `intent`, written by [`crate::comments`], and in the
//! same call the daemon blocks the assignment with reason `intent`,
//! whatever its tier, until a person gives the go-ahead after it. A
//! person's answer to the question is that go-ahead; `allow`, `assign` and
//! `take` still are theirs to give.
//!
//! The two writes keep R3.28's lock order: the comment is written under the
//! comment lock and the assignment under the assignment lock, never the
//! reverse, so a help request the row outran leaves the question open as an
//! ordinary one about the conflict.

use std::sync::Arc;

use super::{
    AssignError, Caller, Outcome, Reason, State, Target, destination, is_person, look_locked, moved,
};
use crate::daemon::AppState;
use crate::db::{AssignmentRow, CommentRow};
use crate::model::{RepoId, Timestamp, WorkspaceRecord};
use reef_lib::error::ErrorChain;

/// Blocks the assignment `help` escalated (R3.29), in `workspace`'s name.
///
/// The row moves to BLOCKED with reason INTENT and keeps its owner, and the
/// escalation is recorded. When the row moved in the meantime (a person took
/// it, its owner's session ended, the conflict closed), nothing changes and
/// the row is returned as it is: the question stays open, and the caller
/// sees which case it got.
pub async fn escalate(
    state: &Arc<AppState>,
    repo: RepoId,
    workspace: Option<&WorkspaceRecord>,
    help: &CommentRow,
    caller: &Caller,
) -> Result<Outcome, AssignError> {
    let mut unblocked = Vec::new();
    let result = async {
        let lock = state.assignments.lock(repo);
        let mut looked = lock.lock().await;
        look_locked(state, repo, &mut looked, &mut unblocked).await?;
        let row = escalated_row(state, repo, help)?;
        if !resolved_by(&row, workspace) {
            return Ok(Outcome { row, op_id: None });
        }
        let now = Timestamp::now();
        let mut next = moved(&row, State::Blocked, Reason::Intent, row.owner.clone(), now);
        next.intent.at = Some(now);
        next.intent.session_id.clone_from(&row.owner.session_id);
        next.intent
            .agent
            .clone_from(&row.owner.agent.clone().or_else(|| caller.agent.clone()));
        next.intent.comment_id = Some(help.id.clone());
        next.intent.answer_id = None;
        next.intent.escalations = row.intent.escalations.saturating_add(1);
        let note = format!("escalated: {}", help.id);
        let event = super::event_of(Some(&row), &next, Reason::Intent, Some(&note), caller, now);
        let op_id = super::record_and_announce(
            state,
            repo,
            vec![(next.clone(), event)],
            workspace.map(|workspace| workspace.id.as_hex()).as_deref(),
            caller.marked_agent.as_deref(),
            &mut unblocked,
        )
        .await?
        .last;
        Ok(Outcome { row: next, op_id })
    }
    .await;
    super::withdraw_help(state, repo, &unblocked).await;
    result
}

/// The row `help` escalated.
fn escalated_row(
    state: &AppState,
    repo: RepoId,
    help: &CommentRow,
) -> Result<AssignmentRow, AssignError> {
    let named = help
        .help
        .as_ref()
        .and_then(|columns| columns.assignment_id.clone());
    match named {
        Some(id) => state
            .db
            .assignment(repo, &id)?
            .ok_or(AssignError::NotFound { assignment: id }),
        None => state
            .db
            .assignment_of_change(repo, &help.change_id)?
            .ok_or_else(|| AssignError::NotFound {
                assignment: help.change_id.clone(),
            }),
    }
}

/// Whether `row` is still the assignment `workspace`'s session resolves: what
/// `release` tests before it lets an owner give one up.
fn resolved_by(row: &AssignmentRow, workspace: Option<&WorkspaceRecord>) -> bool {
    row.closed_at.is_none()
        && row.state == State::Assigned.as_str()
        && workspace.is_some_and(|workspace| {
            row.owner.workspace_id.as_deref() == Some(workspace.id.as_hex().as_str())
        })
}

/// Whether `help` is the question `row` is waiting on (R3.29).
fn waiting_on(row: &AssignmentRow, help: &CommentRow) -> bool {
    row.closed_at.is_none()
        && row.state == State::Blocked.as_str()
        && row.reason == Reason::Intent.as_str()
        && row.intent.comment_id.as_deref() == Some(help.id.as_str())
}

/// Takes `answer_id` as a person's answer to `help`, which lets the
/// escalation go on (R3.29): the go-ahead, recorded, and the assignment
/// back to its kept owner's live session, else the queue.
///
/// Acts only when `help` is the question its assignment waits on and
/// `caller` is a person: on the daemon's machine, or a paired device
/// verified within its window (R3.40, part B). Anything else, an agent's or
/// an unpaired token's, is delivered as R3.32 delivers an answer and
/// unblocks nothing.
pub async fn answered(
    state: &Arc<AppState>,
    repo: RepoId,
    help: &CommentRow,
    answer_id: &str,
    caller: &Caller,
) -> Result<Option<Outcome>, AssignError> {
    if !is_person(caller) && !caller.device_verified {
        return Ok(None);
    }
    let mut unblocked = Vec::new();
    let result = async {
        let lock = state.assignments.lock(repo);
        let mut looked = lock.lock().await;
        look_locked(state, repo, &mut looked, &mut unblocked).await?;
        let found = escalated_row(state, repo, help)?;
        if !waiting_on(&found, help) {
            return Ok(None);
        }
        let now = Timestamp::now();
        let mut row = found;
        // The go-ahead's identity is whoever gave it: the person on the
        // machine, or the device's person.
        let identity = if caller.device_verified {
            caller.device_identity_id.as_deref()
        } else {
            caller.person_identity_id.as_deref()
        };
        super::tier::grant(&mut row, identity, None, now);
        row.intent.answer_id = Some(answer_id.to_owned());
        let (to, why, owner) = destination(state, &row, &Target::Allow, caller)?;
        let next = moved(&row, to, why, owner, now);
        let note = format!("answered: {answer_id}");
        let event = super::event_of(Some(&row), &next, why, Some(&note), caller, now);
        let op_id = super::record_and_announce(
            state,
            repo,
            vec![(next.clone(), event)],
            caller.workspace.as_deref(),
            caller.marked_agent.as_deref(),
            &mut unblocked,
        )
        .await?
        .last;
        Ok(Some(Outcome { row: next, op_id }))
    }
    .await;
    super::withdraw_help(state, repo, &unblocked).await;
    result
}

/// What the service logs and does nothing about: the escalation the comment
/// made possible could not be recorded. The help request stands.
pub fn log_escalation_failure(repo: RepoId, error: &AssignError) {
    tracing::warn!(
        %repo,
        error = %ErrorChain(error),
        "cannot escalate the conflict; the help request stands"
    );
}
