//! `ChangeService.RevertChange` (R3.47, ADR 0107): read and check the
//! revert, check a web caller's passkey touch over what it read, then write
//! the reversing change, proposed in the same operation, through
//! `crate::lifecycle::revert`.

use std::sync::Arc;

use futures::FutureExt as _;
use reef_api::v1::{OperationKind, RevertChangeRequest, RevertChangeResponse};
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
/// anything is written.
async fn read(
    state: &AppState,
    target: &Target,
    request: &RevertChangeRequest,
) -> Result<Read, Status> {
    let (named, expected, commits) = (
        request.destination.trim().to_owned(),
        request.expected_destination_commit.clone(),
        request.commits.clone(),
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
    for revert::RevertedCommit {
        commit,
        change,
        description,
    } in reverted
    {
        let (commit, change) = (commit.to_string(), change.to_string());
        // Landed by Reef only when a landing's row landed this very commit.
        let landing = state
            .db
            .landed_landing_of(target.repo.id, &change, &commit)
            .map_err(status)?
            .filter(|landing| {
                landing.changes.iter().any(|row| {
                    row.change_id == change && row.landed_commit.as_deref() == Some(commit.as_str())
                })
            })
            .map(|landing| (landing.row.id, landing.row.operation_id));
        commits.push(Reverted {
            commit,
            change,
            description,
            landing,
        });
    }
    Ok(Read {
        destination,
        change_id,
        commits,
    })
}

/// Whether `error` is one of a revert's refusals, all made before it
/// writes; any other error may come after its operation.
fn refused_before_writing(error: &Status) -> bool {
    use reef_api::error as reason;
    crate::error::detail_of(error).is_some_and(|detail| {
        [
            reason::REVISION_REQUIRED,
            reason::RANGE_TOO_LARGE,
            reason::INVALID_COMMIT_ID,
            reason::INVALID_DESTINATION,
            reason::NO_DESTINATION,
            reason::INVALID_REASON,
            reason::INVALID_DESCRIPTION,
            reason::EXPECTED_COMMIT_MISMATCH,
            reason::NOT_ON_DESTINATION,
            reason::REVERT_CONFLICTED,
            reason::REVERT_EMPTY,
        ]
        .contains(&detail.reason.as_str())
    })
}

/// `RevertChange`.
pub(super) async fn revert_change(
    state: &Arc<AppState>,
    request: Request<RevertChangeRequest>,
) -> Result<Response<RevertChangeResponse>, Status> {
    let agent = super::caller_of(&request)?;
    let remote = super::remote_of(&request)
        .map(|caller| (caller.token_id.clone(), caller.token_name.clone()));
    // R3.47: through the web listener a revert is a person's, proposed, at
    // the head the page showed, with a touch; `presence` is the web UI's
    // alone.
    let channel = super::identity::channel_of(state, &request);
    crate::web::rules::check_revert(super::web_of(&request).is_some(), request.get_ref())
        .map_err(status)?;
    if request.get_ref().presence.is_some() {
        crate::identity::passkeys::web_only(&channel, "RevertChange").map_err(status)?;
    }
    let request = request.into_inner();
    let target = target(state, &request.repo, "")?;
    let read = read(state, &target, &request).await?;
    let mut spent = None;
    if let Channel::Web { session } = &channel {
        // The touch approves this revert of these commits onto the head
        // the page showed, on the destination as resolved.
        let origin = state.web.origin().unwrap_or_default();
        spent = state
            .identity
            .verify_revert(
                (session, origin),
                &target.repo.id.as_hex(),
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
    )
    .await
    .map_err(status);
    let outcome = match written {
        Ok(outcome) => outcome,
        Err(refused) => {
            if let Some(spent) = spent
                && refused_before_writing(&refused)
            {
                // Nothing was written: the approval stays the person's.
                state.identity.unspend(spent);
            }
            return Err(refused);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    // R3.47: a synced passkey's approval comes back only for a revert's
    // refusals, never for an error that may follow its write.
    #[test]
    fn only_refusals_give_an_approval_back() {
        use reef_lib::jj::revert::RevertError;
        for refused in [
            RevertError::Empty,
            RevertError::Conflicted {
                paths: vec!["a.txt".into()],
                total: 1,
            },
            RevertError::Moved {
                expected: "ab".repeat(20).parse().unwrap(),
                head: "cd".repeat(20).parse().unwrap(),
            },
            RevertError::NotOnDestination {
                commit: "ab".repeat(20).parse().unwrap(),
                walked_out: false,
            },
            RevertError::InvalidCommit("x".into()),
            RevertError::TooMany(33),
        ] {
            let error = status(crate::workspace::ManagerError::Revert(refused));
            assert!(refused_before_writing(&error), "{error:?}");
        }
        for failed in [
            Status::internal("database or disk is full"),
            Status::failed_precondition("no detail"),
        ] {
            assert!(!refused_before_writing(&failed), "{failed:?}");
        }
    }
}
