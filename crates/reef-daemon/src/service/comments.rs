//! `reef.api.v1.CommentService` (R3.12, ADR 0069): comments on changes,
//! and instructions to the session that made them. The service resolves
//! the request; [`crate::comments`] checks, routes and records.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use reef_api::v1::comment_service_server::CommentService;
use reef_api::v1::{
    self, ClaimInstructionRequest, ClaimInstructionResponse, CreateCommentRequest,
    CreateCommentResponse, GetCommentRequest, GetCommentResponse, ListCommentsRequest,
    ListCommentsResponse, OperationKind, UpdateInstructionRequest, UpdateInstructionResponse,
    WithdrawHelpRequestRequest, WithdrawHelpRequestResponse,
};
use reef_lib::jj::{ChangeIdHex, CommitIdHex};
use tonic::{Request, Response, Status};

use super::convert::Written;
use super::page::PageRequest;
use super::reading::{Target, bad_token, snapshot_first, target, uses_working_copy};
use super::written_operation;
use crate::comments::help::{self, WithdrawRequest};
use crate::comments::messages::{
    channel_of, comment_message, help_input_of, help_state_of, kind_of, state_of,
};
use crate::comments::{
    Anchor, Ceilings, ClaimRequest, CommentError, CreateRequest, MAX_REPLIES, UpdateRequest,
};
use crate::daemon::AppState;
use crate::db::{CommentFilter, CommentRow};
use crate::error::status;
use crate::model::Timestamp;
use crate::repo::RepoThreadError;

const LIST_COMMENTS: &str = "/reef.api.v1.CommentService/ListComments";

/// Serves `CommentService`.
#[derive(Debug)]
pub struct CommentHandler {
    state: Arc<AppState>,
}

impl CommentHandler {
    /// A service over `state`.
    pub fn new(state: Arc<AppState>) -> CommentHandler {
        CommentHandler { state }
    }
}

/// A timestamp as milliseconds since the Unix epoch.
fn millis(at: &prost_types::Timestamp) -> i64 {
    at.seconds
        .saturating_mul(1000)
        .saturating_add(i64::from(at.nanos) / 1_000_000)
}

/// `rows` as messages, each instruction with its target's last sighting,
/// each anchored comment with whether its file changed since, and each help
/// request about a conflict with whether that conflict moved.
pub(super) async fn messages(
    state: &AppState,
    target: &Target,
    rows: &[CommentRow],
) -> Vec<v1::Comment> {
    let mut seen: HashMap<String, Option<Timestamp>> = HashMap::new();
    let mut items = Vec::new();
    let mut anchored = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if let Some(path) = &row.path
            && let (Ok(change), Ok(commit)) = (
                row.change_id.parse::<ChangeIdHex>(),
                row.commit_id.parse::<CommitIdHex>(),
            )
        {
            items.push((change, commit, path.clone()));
            anchored.push(index);
        }
    }
    let mut conflicted = Vec::new();
    let mut asked = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if row
            .help
            .as_ref()
            .is_some_and(|columns| columns.conflict_id.is_some())
            && let Ok(change) = row.change_id.parse::<ChangeIdHex>()
        {
            conflicted.push(change);
            asked.push(index);
        }
    }
    let mut moved = vec![false; rows.len()];
    if !conflicted.is_empty() {
        let found = async {
            let head = state.reads.current(&target.handle).await.ok()?;
            state
                .reads
                .run(&target.handle, move || async move {
                    reef_lib::jj::assignment::current_conflict_ids(&head, &conflicted).await
                })
                .await
                .ok()
        }
        .await;
        if let Some(found) = found {
            for (index, now) in asked.into_iter().zip(found) {
                let then = rows[index]
                    .help
                    .as_ref()
                    .and_then(|columns| columns.conflict_id.as_deref());
                moved[index] = now.as_deref() != then;
            }
        }
    }
    let mut outdated = vec![false; rows.len()];
    if !items.is_empty() {
        let found = async {
            let head = state.reads.current(&target.handle).await.ok()?;
            state
                .reads
                .run(&target.handle, move || async move {
                    reef_lib::jj::comments::outdated(&head, &items).await
                })
                .await
                .ok()
        }
        .await;
        if let Some(found) = found {
            for (index, stale) in anchored.into_iter().zip(found) {
                outdated[index] = stale;
            }
        }
    }
    let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    let deliveries = state
        .db
        .webhook_deliveries_for(target.repo.id, &ids)
        .unwrap_or_default();
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let last_seen = row
                .instruction
                .as_ref()
                .and_then(|columns| columns.target_client_session.as_ref())
                .and_then(|session| {
                    *seen.entry(session.clone()).or_insert_with(|| {
                        state.db.client_session_last_seen(session).ok().flatten()
                    })
                });
            comment_message(
                row,
                last_seen,
                outdated[index],
                moved[index],
                deliveries.get(&row.id),
            )
        })
        .collect()
}

/// The agent and remote token of `request`.
/// A call's agent, and its remote token as `(id, name)`.
type Caller = (Option<String>, Option<(String, String)>);

fn caller<T>(request: &Request<T>) -> Result<Caller, Status> {
    let agent = super::caller_of(request)?;
    let remote = super::remote_of(request)
        .map(|caller| (caller.token_id.clone(), caller.token_name.clone()));
    Ok((agent, remote))
}

#[tonic::async_trait]
impl CommentService for CommentHandler {
    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn create_comment(
        &self,
        mut request: Request<CreateCommentRequest>,
    ) -> Result<Response<CreateCommentResponse>, Status> {
        #[cfg(any(test, feature = "testing"))]
        let _caller_gone = self.state.comments.test_hold.caller();
        let arrived = Instant::now();
        let (agent, remote) = caller(&request)?;
        let page = super::page_of(&request);
        let (web, device) = (page.is_some(), page.is_some_and(super::Page::is_device));
        // A paired device's call, as the gate admitted it (R3.40): its answer
        // is a person's, and its identity and token are recorded (R3.29).
        let device_caller = super::remote_of(&request).and_then(|caller| caller.device.clone());
        let slot = super::take_slot(&mut request);
        let request = request.into_inner();
        let declared = crate::lifecycle::messages::actor_of(request.actor);
        crate::web::rules::check_comment(web, &request).map_err(status)?;
        let state = &self.state;
        let target = target(state, &request.repo, &request.workspace)?;
        let mut snapshot = None;
        if !request.skip_snapshot && !request.revision.trim().is_empty() {
            let needed = uses_working_copy(state, &target, vec![request.revision.clone()]).await?;
            snapshot = snapshot_first(state, &target, needed, arrived, agent.clone(), slot.clone())
                .await?
                .operation;
        }
        let anchor = request
            .anchor
            .as_ref()
            .filter(|anchor| !anchor.path.is_empty() || anchor.start_line > 0)
            .map(|anchor| Anchor {
                path: anchor.path.clone(),
                old: anchor.side() == v1::LineSide::Old,
                start_line: anchor.start_line,
                end_line: anchor.end_line,
            });
        let ceilings = request.ceilings.as_ref().map(|ceilings| Ceilings {
            max_check_wall_ms: ceilings.max_check_wall_ms,
            max_agent_wall_ms: ceilings.max_agent_wall_ms,
            allow_unknown: ceilings.allow_unknown,
        });
        let create = CreateRequest {
            repo: target.repo.id,
            workspace: target.workspace.clone(),
            user_email: target.user_email.clone(),
            root: target.repo.root.clone(),
            revision: request.revision.clone(),
            expected_commit: request.expected_commit_id.clone(),
            anchor,
            reply_to: request.reply_to.clone(),
            kind: kind_of(request.kind),
            text: request.text.clone(),
            actor: crate::lifecycle::messages::actor_of(request.actor),
            confirm: request.confirm,
            ceilings,
            agent: agent.clone(),
            remote: remote.clone(),
            help: help_input_of(request.help.as_ref()),
            client_session: request.client_session.clone(),
            web,
            device,
        };
        let inner = Arc::clone(&self.state);
        let repo_id = target.repo.id;
        let outcome = super::with_slot(
            slot,
            async move { crate::comments::create(&inner, create).await },
            |_| CommentError::Thread(RepoThreadError::Panicked { id: repo_id }),
        )
        .await
        .map_err(status)?;
        // R3.29: the escalation is the assignment write, made after the
        // comment locks are dropped, so assignment writes never wait on the
        // comment lock. A failure other than a moved row leaves the question
        // standing as an ordinary one about the conflict.
        let assign_caller = crate::assign::caller_of(
            state,
            agent.clone(),
            remote,
            target.workspace.as_ref(),
            declared,
            device_caller.as_ref(),
        );
        let mut assignment = None;
        let escalated = outcome
            .comment
            .help
            .as_ref()
            .is_some_and(|columns| columns.reason == help::Reason::Intent.as_str());
        if escalated {
            match crate::assign::intent::escalate(
                state,
                target.repo.id,
                target.workspace.as_ref(),
                &outcome.comment,
                &assign_caller,
            )
            .await
            {
                Ok(outcome) => assignment = Some(outcome.row),
                Err(error) => crate::assign::intent::log_escalation_failure(target.repo.id, &error),
            }
        } else if let Some(help) = &outcome.answered {
            match crate::assign::intent::answered(
                state,
                target.repo.id,
                help,
                &outcome.comment.id,
                &assign_caller,
            )
            .await
            {
                Ok(Some(outcome)) => assignment = Some(outcome.row),
                Ok(None) => {}
                Err(error) => crate::assign::intent::log_escalation_failure(target.repo.id, &error),
            }
        }
        let workspace_id = target.workspace.as_ref().map(|record| record.id.as_hex());
        let owner = target
            .workspace
            .as_ref()
            .map(|record| record.owner.as_str());
        let operation = written_operation(
            state,
            target.repo.id,
            Some(outcome.op_id.as_str()),
            Written {
                kind: OperationKind::Comment,
                snapshot: None,
                workspace: workspace_id.as_deref(),
                agent: agent.as_deref().or(owner).unwrap_or_default(),
            },
        )
        .await?;
        let comment = messages(state, &target, std::slice::from_ref(&outcome.comment))
            .await
            .pop();
        let assignment = assignment.as_ref().map(|row| {
            crate::assign::messages::assignment_message(
                state,
                &mut crate::assign::messages::Names::default(),
                row,
                0,
            )
        });
        Ok(Response::new(CreateCommentResponse {
            comment,
            operation,
            snapshot,
            confirm_refused: outcome.confirm_refused.unwrap_or_default(),
            assignment,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn get_comment(
        &self,
        request: Request<GetCommentRequest>,
    ) -> Result<Response<GetCommentResponse>, Status> {
        let request = request.into_inner();
        let state = &self.state;
        let target = target(state, &request.repo, "")?;
        let id = request.id.trim();
        let row = state
            .db
            .comment(target.repo.id, id)
            .map_err(status)?
            .ok_or_else(|| status(CommentError::NotFound { id: id.to_owned() }))?;
        let replies = state
            .db
            .comment_replies(target.repo.id, id, MAX_REPLIES)
            .map_err(status)?;
        let mut all = vec![row];
        all.extend(replies);
        let mut messages = messages(state, &target, &all).await;
        let comment = messages.remove(0);
        Ok(Response::new(GetCommentResponse {
            comment: Some(comment),
            replies: messages,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn list_comments(
        &self,
        request: Request<ListCommentsRequest>,
    ) -> Result<Response<ListCommentsResponse>, Status> {
        let request = request.into_inner();
        let state = &self.state;
        let page = PageRequest::new(
            LIST_COMMENTS,
            request.page_size,
            &request.page_token,
            &ListCommentsRequest {
                page_size: 0,
                page_token: String::new(),
                ..request.clone()
            },
        )
        .map_err(status)?;
        let target = target(state, &request.repo, "")?;
        let mut changes = Vec::new();
        for change in &request.changes {
            changes.push(super::operations::change_prefix(change).ok_or_else(|| {
                status(super::operations::InvalidChangeFilter {
                    change: change.clone(),
                })
            })?);
        }
        let mut kinds = Vec::new();
        for value in &request.kinds {
            let kind = kind_of(*value).ok_or_else(|| {
                Status::invalid_argument(format!("{value} is not a comment kind"))
            })?;
            kinds.push(kind.as_str().to_owned());
        }
        let mut states = Vec::new();
        for value in &request.states {
            let state = state_of(*value).ok_or_else(|| {
                Status::invalid_argument(format!("{value} is not an instruction state"))
            })?;
            states.push(state.as_str().to_owned());
        }
        let mut help_states = Vec::new();
        for value in &request.help_states {
            let help = help_state_of(*value).ok_or_else(|| {
                Status::invalid_argument(format!("{value} is not a help request state"))
            })?;
            help_states.push(help.as_str().to_owned());
        }
        let filter = CommentFilter {
            changes,
            kinds,
            states,
            help_states,
            client_session: Some(request.client_session.trim().to_owned())
                .filter(|session| !session.is_empty()),
            created_after: request
                .created_after
                .as_ref()
                .map(|after| Timestamp(millis(after))),
        };
        let cursor = match page.cursor() {
            None => None,
            Some(text) => {
                let (at, id) = text.split_once(':').ok_or_else(bad_token)?;
                Some((
                    Timestamp(at.parse::<i64>().map_err(|_| bad_token())?),
                    id.to_owned(),
                ))
            }
        };
        let size = page.size();
        let mut rows = state
            .db
            .comment_page(
                target.repo.id,
                &filter,
                cursor.as_ref().map(|(at, id)| (*at, id.as_str())),
                size + 1,
            )
            .map_err(status)?;
        let more = rows.len() > size;
        rows.truncate(size);
        let next_page_token = match (more, rows.last()) {
            (true, Some(last)) => page.token_at(&format!("{}:{}", last.created_at.0, last.id), ""),
            _ => String::new(),
        };
        Ok(Response::new(ListCommentsResponse {
            comments: messages(state, &target, &rows).await,
            next_page_token,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn update_instruction(
        &self,
        mut request: Request<UpdateInstructionRequest>,
    ) -> Result<Response<UpdateInstructionResponse>, Status> {
        #[cfg(any(test, feature = "testing"))]
        let _caller_gone = self.state.comments.test_hold.caller();
        let (agent, remote) = caller(&request)?;
        let page = super::page_of(&request);
        let (web, device) = (page.is_some(), page.is_some_and(super::Page::is_device));
        let slot = super::take_slot(&mut request);
        let request = request.into_inner();
        crate::web::rules::check_confirm(web, &request).map_err(status)?;
        let state = &self.state;
        let target = target(state, &request.repo, &request.workspace)?;
        let update = UpdateRequest {
            repo: target.repo.id,
            id: request.id.clone(),
            to: state_of(request.to),
            expected: state_of(request.expected_state),
            summary: request.summary.clone(),
            actor: crate::lifecycle::messages::actor_of(request.actor),
            workspace: target.workspace.clone(),
            agent: agent.clone(),
            remote,
            web,
            device,
        };
        let inner = Arc::clone(&self.state);
        let repo_id = target.repo.id;
        let outcome = super::with_slot(
            slot,
            async move { crate::comments::update(&inner, update).await },
            |_| CommentError::Thread(RepoThreadError::Panicked { id: repo_id }),
        )
        .await
        .map_err(status)?;
        let workspace_id = target.workspace.as_ref().map(|record| record.id.as_hex());
        let owner = target
            .workspace
            .as_ref()
            .map(|record| record.owner.as_str());
        let operation = written_operation(
            state,
            target.repo.id,
            outcome.op_id.as_ref().map(ToString::to_string).as_deref(),
            Written {
                kind: OperationKind::Comment,
                snapshot: None,
                workspace: workspace_id.as_deref(),
                agent: agent.as_deref().or(owner).unwrap_or_default(),
            },
        )
        .await?;
        let comment = match &outcome.comment {
            Some(row) => messages(state, &target, std::slice::from_ref(row))
                .await
                .pop(),
            None => None,
        };
        Ok(Response::new(UpdateInstructionResponse {
            comment,
            operation,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn claim_instruction(
        &self,
        mut request: Request<ClaimInstructionRequest>,
    ) -> Result<Response<ClaimInstructionResponse>, Status> {
        #[cfg(any(test, feature = "testing"))]
        let _caller_gone = self.state.comments.test_hold.caller();
        let (agent, remote) = caller(&request)?;
        let slot = super::take_slot(&mut request);
        let request = request.into_inner();
        let state = &self.state;
        let target = target(state, &request.repo, &request.workspace)?;
        let claim = ClaimRequest {
            repo: target.repo.id,
            workspace: target.workspace.clone(),
            user_email: target.user_email.clone(),
            root: target.repo.root.clone(),
            client_session: request.client_session.clone(),
            change: request.change.clone(),
            comment_id: request.comment_id.clone(),
            take: request.take,
            start: request.start,
            channel: channel_of(request.channel),
            agent: agent.clone(),
            remote,
        };
        let inner = Arc::clone(&self.state);
        let repo_id = target.repo.id;
        let outcome = super::with_slot(
            slot,
            async move { crate::comments::claim(&inner, claim).await },
            |_| CommentError::Thread(RepoThreadError::Panicked { id: repo_id }),
        )
        .await
        .map_err(status)?;
        let workspace_id = target.workspace.as_ref().map(|record| record.id.as_hex());
        let owner = target
            .workspace
            .as_ref()
            .map(|record| record.owner.as_str());
        let operation = written_operation(
            state,
            target.repo.id,
            outcome.op_id.as_ref().map(ToString::to_string).as_deref(),
            Written {
                kind: OperationKind::Comment,
                snapshot: None,
                workspace: workspace_id.as_deref(),
                agent: agent.as_deref().or(owner).unwrap_or_default(),
            },
        )
        .await?;
        let comment = match &outcome.comment {
            Some(row) => messages(state, &target, std::slice::from_ref(row))
                .await
                .pop(),
            None => None,
        };
        Ok(Response::new(ClaimInstructionResponse {
            comment,
            operation,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn withdraw_help_request(
        &self,
        mut request: Request<WithdrawHelpRequestRequest>,
    ) -> Result<Response<WithdrawHelpRequestResponse>, Status> {
        #[cfg(any(test, feature = "testing"))]
        let _caller_gone = self.state.comments.test_hold.caller();
        let (agent, remote) = caller(&request)?;
        let slot = super::take_slot(&mut request);
        let request = request.into_inner();
        let state = &self.state;
        let target = target(state, &request.repo, &request.workspace)?;
        let withdraw = WithdrawRequest {
            repo: target.repo.id,
            id: request.id.clone(),
            summary: request.summary.clone(),
            actor: crate::lifecycle::messages::actor_of(request.actor),
            workspace: target.workspace.clone(),
            agent: agent.clone(),
            remote,
        };
        let inner = Arc::clone(&self.state);
        let repo_id = target.repo.id;
        let outcome = super::with_slot(
            slot,
            async move { help::withdraw(&inner, withdraw).await },
            |_| CommentError::Thread(RepoThreadError::Panicked { id: repo_id }),
        )
        .await
        .map_err(status)?;
        let workspace_id = target.workspace.as_ref().map(|record| record.id.as_hex());
        let owner = target
            .workspace
            .as_ref()
            .map(|record| record.owner.as_str());
        let operation = written_operation(
            state,
            target.repo.id,
            outcome.op_id.as_ref().map(ToString::to_string).as_deref(),
            Written {
                kind: OperationKind::Comment,
                snapshot: None,
                workspace: workspace_id.as_deref(),
                agent: agent.as_deref().or(owner).unwrap_or_default(),
            },
        )
        .await?;
        let comment = match &outcome.comment {
            Some(row) => messages(state, &target, std::slice::from_ref(row))
                .await
                .pop(),
            None => None,
        };
        Ok(Response::new(WithdrawHelpRequestResponse {
            comment,
            operation,
        }))
    }
}
