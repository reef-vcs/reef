//! `ChangeService.RevertChange` (R3.47, ADR 0107): read and check the
//! revert, check a web caller's passkey touch over what it read, then write
//! the reversing change, proposed in the same operation, through
//! `crate::lifecycle::revert`.

use std::sync::Arc;

use futures::FutureExt as _;
use reef_api::v1::{
    OperationKind, RevertChangeRequest, RevertChangeResponse, StartRevertRequest,
    StartRevertResponse,
};
use reef_lib::jj::ChangeIdHex;
use reef_lib::jj::revert;
use tonic::{Request, Response, Status};

use super::convert::{self, Written};
use super::page::fit_one_change;
use super::reading::{Target, target};
use super::written_operation;
use crate::daemon::AppState;
use crate::error::status;
use crate::identity::issue::Channel;
use crate::lifecycle::revert::{Proposal, RevertRequest};
use crate::revert::Reverted;

/// What the revert read before the touch is checked: the destination as
/// resolved, the change id to write, and each commit, newest first.
struct Read {
    destination: String,
    change_id: ChangeIdHex,
    commits: Vec<Reverted>,
}

/// Resolves the destination and plans the revert at the repository's head:
/// every refusal but a race is made here, before any touch is checked or
/// anything is written. `StartRevert` and `RevertChange` both run it.
async fn read(
    state: &AppState,
    target: &Target,
    (destination, expected, commits): (&str, &str, &[String]),
) -> Result<Read, Status> {
    let (named, expected, commits) = (
        destination.trim().to_owned(),
        expected.to_owned(),
        commits.to_vec(),
    );
    let read = target
        .handle
        .call_async(move |head| {
            async move {
                crate::workspace::refresh_for_resolve(
                    head,
                    &crate::workspace::import_meta(None, None),
                )
                .await?;
                let repo = head.repo.readonly();
                let destination = revert::destination(&repo, &named)?;
                let plan = revert::plan(&repo, &destination, &expected, &commits, None).await?;
                Ok::<_, crate::workspace::ManagerError>((
                    destination,
                    plan.reverted(),
                    plan.change_id,
                ))
            }
            .boxed_local()
        })
        .await
        .map_err(status)?
        .map_err(status)?;
    let (destination, reverted, change_id) = read;
    let mut commits = Vec::with_capacity(reverted.len());
    let old = crate::old_ids::of(state, target.repo.id).await?;
    for revert::RevertedCommit {
        commit,
        change,
        description,
    } in reverted
    {
        let (commit, change) = (commit.to_string(), change.to_string());
        // A landing recorded under git names its commit by a git id.
        let known_as = crate::old_ids::commit_and_old_names(old.as_ref(), &commit);
        let landing = state
            .db
            .landed_landing_of(target.repo.id, &change, &known_as)
            .map_err(status)?
            .filter(|landing| {
                landing.changes.iter().any(|row| {
                    row.change_id == change
                        && row
                            .landed_commit
                            .as_ref()
                            .is_some_and(|landed| known_as.contains(landed))
                })
            })
            .map(|landing| (landing.row.id, landing.row.operation_id));
        let group = match landing.as_ref().and_then(|(_, op)| op.as_deref()) {
            Some(op) => state
                .db
                .landed_by_operation(target.repo.id, op)
                .map_err(status)?,
            None => 0,
        };
        commits.push(Reverted {
            commit,
            change,
            description,
            landing,
            group,
        });
    }
    Ok(Read {
        destination,
        change_id,
        commits,
    })
}

/// `StartRevert` (#478): the one-use challenge a web revert is made with.
/// Every refusal the revert's own read makes is made here, before any
/// challenge, so a revert that conflicts, is empty, or meets a moved head
/// costs no touch.
pub(super) async fn start_revert(
    state: &Arc<AppState>,
    request: Request<StartRevertRequest>,
) -> Result<Response<StartRevertResponse>, Status> {
    let channel = super::identity::channel_of(state, &request);
    let request_ref = request.get_ref();
    let target = target(state, &request_ref.repo, "")?;
    let read = read(
        state,
        &target,
        (
            &request_ref.destination,
            &request_ref.expected_destination_commit,
            &request_ref.commits,
        ),
    )
    .await?;
    let origin = state.web.origin().unwrap_or_default();
    let started = state
        .identity
        .start_revert(
            &channel,
            origin,
            target.repo.id,
            (&read.destination, &request_ref.expected_destination_commit),
            &request_ref.commits,
        )
        .map_err(status)?;
    Ok(Response::new(StartRevertResponse {
        challenge: started.nonce.to_vec(),
        expires_at: Some(convert::timestamp(started.expires)),
        assertion_challenge: started.assertion_challenge.to_vec(),
        rp_id: started.rp_id,
        credential_ids: started.credential_ids,
        destination: read.destination,
    }))
}

/// `RevertChange`.
pub(super) async fn revert_change(
    state: &Arc<AppState>,
    mut request: Request<RevertChangeRequest>,
) -> Result<Response<RevertChangeResponse>, Status> {
    let agent = super::caller_of(&request)?;
    let remote = super::remote_of(&request)
        .map(|caller| (caller.token_id.clone(), caller.token_name.clone()));
    let channel = super::identity::channel_of(state, &request);
    crate::web::rules::check_revert(super::web_of(&request).is_some(), request.get_ref())
        .map_err(status)?;
    if request.get_ref().presence.is_some() {
        crate::identity::passkeys::web_only(&channel, "RevertChange").map_err(status)?;
    }
    let slot = super::take_slot(&mut request);
    let request = request.into_inner();
    let target = target(state, &request.repo, "")?;
    let read = read(
        state,
        &target,
        (
            &request.destination,
            &request.expected_destination_commit,
            &request.commits,
        ),
    )
    .await?;
    if matches!(channel, Channel::Web { .. }) {
        // The touch approves the revert over the challenge `StartRevert`
        // issued this page (#478).
        let origin = state.web.origin().unwrap_or_default();
        let nonce = crate::identity::passkeys::challenge_of(&request.challenge).map_err(status)?;
        state
            .identity
            .verify_revert(
                &channel,
                origin,
                (&nonce, &target.repo.id.as_hex()),
                (&read.destination, &request.expected_destination_commit),
                &request.commits,
                request.presence.as_ref(),
            )
            .map_err(status)?;
    }
    let reverted_commit_ids: Vec<String> = read
        .commits
        .iter()
        .map(|commit| commit.commit.clone())
        .collect();
    let written = crate::lifecycle::revert::revert(
        state,
        RevertRequest {
            repo: target.repo.id,
            destination: read.destination,
            expected: request.expected_destination_commit.clone(),
            commits: request.commits.clone(),
            change_id: read.change_id,
            description: crate::revert::description(&read.commits),
            agent: agent.clone(),
            propose: request.propose.then(|| Proposal {
                reason: request.reason.clone(),
                actor: crate::lifecycle::messages::actor_of(request.actor),
                remote,
                scope: (target.user_email.clone(), target.repo.root.clone()),
            }),
        },
        slot,
    )
    .await
    .map_err(status);
    let outcome = match written {
        Ok(outcome) => outcome,
        // A refused write spends its touch; the next try is a new challenge.
        Err(refused) => return Err(refused),
    };
    let op_id = outcome.op_id.as_ref().map(ToString::to_string);
    let operation = written_operation(
        state,
        target.repo.id,
        op_id.as_deref(),
        Written {
            kind: OperationKind::Revert,
            snapshot: None,
            workspace: None,
            agent: agent.as_deref().unwrap_or_default(),
        },
    )
    .await?;
    let mut change = outcome.change.as_ref().map(convert::change);
    crate::lifecycle::messages::fill(state, target.repo.id, change.iter_mut(), None).await;
    let response = RevertChangeResponse {
        change,
        operation,
        transition: outcome
            .transition
            .as_ref()
            .map(crate::lifecycle::messages::transition_message),
        reverted_commit_ids,
    };
    Ok(Response::new(fit_one_change(response, |response| {
        response.change.as_mut()
    })))
}
