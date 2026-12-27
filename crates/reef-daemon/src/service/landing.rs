//! `reef.api.v1.LandingService` (R3.13, ADR 0064): landing proposed changes
//! onto a local bookmark, and reading landings. The service resolves the
//! request; [`crate::landing`] judges, queues and lands.

use std::sync::Arc;

use futures::FutureExt as _;
use std::time::{Duration, Instant};

use reef_api::v1::landing_service_server::LandingService;
use reef_api::v1::{
    self, GetBatchRequest, GetBatchResponse, GetLandingRequest, GetLandingResponse,
    LandChangeRequest, LandChangeResponse, ListBatchesRequest, ListBatchesResponse,
    ListLandingsRequest, ListLandingsResponse, ListPushesRequest, ListPushesResponse,
    OperationKind, PushLandedRequest, PushLandedResponse,
};
use tonic::{Request, Response, Status};

use super::convert::{self, Written};
use super::page::{PageRequest, fit_one_change};
use super::reading::{bad_token, snapshot_first, target, uses_working_copy};
use super::written_operation;
use crate::daemon::AppState;
use crate::db::{LandingFilter, StoredLanding};
use crate::error::status;
use crate::landing::messages::{
    batch_message, destination_push_message, fill_pushes, landing_message, landing_push, outcome_of,
};
use crate::landing::{LandRequest, LandingError};
use crate::model::{RepoId, Timestamp};

const LIST_LANDINGS: &str = "/reef.api.v1.LandingService/ListLandings";
const LIST_BATCHES: &str = "/reef.api.v1.LandingService/ListBatches";
const LIST_PUSHES: &str = "/reef.api.v1.LandingService/ListPushes";

/// Serves `LandingService`.
#[derive(Debug)]
pub struct LandingHandler {
    state: Arc<AppState>,
}

impl LandingHandler {
    /// A service over `state`.
    pub fn new(state: Arc<AppState>) -> LandingHandler {
        LandingHandler { state }
    }
}

/// A timestamp as milliseconds since the Unix epoch.
fn millis(at: &prost_types::Timestamp) -> i64 {
    at.seconds
        .saturating_mul(1000)
        .saturating_add(i64::from(at.nanos) / 1_000_000)
}

#[tonic::async_trait]
impl LandingService for LandingHandler {
    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn land_change(
        &self,
        mut request: Request<LandChangeRequest>,
    ) -> Result<Response<LandChangeResponse>, Status> {
        let arrived = Instant::now();
        let agent = super::caller_of(&request)?;
        let remote = super::remote_of(&request)
            .map(|caller| (caller.token_id.clone(), caller.token_name.clone()));
        let page = super::page_of(&request);
        let (web, device) = (page.is_some(), page.is_some_and(super::Page::is_device));
        // R4.01, ADR 0127 decision 14: the caller is the token id through the
        // remote listener, `web:<session id>` through the web listener, and
        // empty on the socket.
        let request_caller = if let Some(caller) = super::web_of(&request) {
            format!("web:{}", caller.session)
        } else {
            super::remote_of(&request)
                .map(|caller| caller.token_id.clone())
                .unwrap_or_default()
        };
        let slot = super::take_slot(&mut request);
        let request = request.into_inner();
        crate::web::rules::check_land(web, &request).map_err(status)?;
        let state = &self.state;
        let wait = Duration::from_millis(u64::from(request.wait_ms));
        if wait > crate::landing::MAX_WAIT {
            return Err(status(LandingError::InvalidWait));
        }
        let request_id = request.request_id.clone();
        if !valid_request_id(&request_id) {
            return Err(status(LandingError::InvalidRequestId));
        }
        // Held from the lookup until the row is written, so concurrent calls
        // with one key run one after the other. It is moved into the judged
        // task below, as the token slot is, so a cancelled handler cannot
        // release it while that task still judges and writes (review B1).
        let request_lock = if request_id.is_empty() {
            None
        } else {
            Some(
                state
                    .landings
                    .lock_request(request_caller.clone(), request_id.clone())
                    .await,
            )
        };
        let target = target(state, &request.repo, &request.workspace)?;
        // First in the handling: before the gate judges anything and before
        // the snapshot, so a repeat does nothing else (ADR 0127 decision 14).
        if !request_id.is_empty()
            && let Some(row) = state
                .db
                .landing_request(&request_caller, &request_id)
                .map_err(status)?
            && Timestamp::now().0 - row.created_at.0 <= crate::db::LANDING_REQUEST_TTL_MS
        {
            let same = row.repo_id == target.repo.id
                && row.workspace == request.workspace
                && row.revision == request.revision
                && (request.expected_commit_id.is_empty()
                    || request.expected_commit_id == row.commit_id);
            if !same {
                return Err(status(LandingError::RequestIdReused { request_id }));
            }
            let stored = state
                .db
                .landing(target.repo.id, &row.landing_id)
                .map_err(status)?
                .ok_or_else(|| status(LandingError::NotFound(row.landing_id.clone())))?;
            let (landing, stack) = landing_and_stack(state, target.repo.id, &stored)?;
            return Ok(Response::new(LandChangeResponse {
                landing: Some(landing),
                stack,
                ..LandChangeResponse::default()
            }));
        }
        let mut snapshot = None;
        if !request.skip_snapshot && !request.revision.trim().is_empty() {
            let needed = uses_working_copy(state, &target, vec![request.revision.clone()]).await?;
            snapshot = snapshot_first(state, &target, needed, arrived, agent.clone(), slot.clone())
                .await?
                .operation;
        }
        let outcome = crate::landing::land_change(
            state,
            LandRequest {
                repo: target.repo.id,
                workspace: target.workspace.clone(),
                user_email: target.user_email.clone(),
                root: target.repo.root.clone(),
                revision: request.revision.clone(),
                expected_commit: request.expected_commit_id.clone(),
                wait,
                actor: crate::lifecycle::messages::actor_of(request.actor),
                agent: agent.clone(),
                remote,
                automatic_key: None,
                needs_touch: web,
                device,
                person_waits: false,
                request_key: (!request_id.is_empty()).then(|| crate::landing::LandingRequestKey {
                    caller: request_caller,
                    request_id,
                    workspace: request.workspace.clone(),
                    revision: request.revision.clone(),
                }),
            },
            slot,
            request_lock,
        )
        .await
        .map_err(status)?;
        let outcome = match outcome {
            crate::landing::Landed::Judged(outcome) => *outcome,
            crate::landing::Landed::Waiting { status, change } => {
                let mut change = Some(convert::change(&change));
                crate::lifecycle::messages::fill(state, target.repo.id, change.iter_mut(), None)
                    .await;
                return Ok(Response::new(fit_one_change(
                    LandChangeResponse {
                        landing: None,
                        enqueue: None,
                        operation: None,
                        snapshot,
                        change,
                        stack: Vec::new(),
                        waiting: Some(crate::landing::messages::automatic_message(&status)),
                    },
                    |response| response.change.as_mut(),
                )));
            }
        };
        let workspace_id = target.workspace.as_ref().map(|record| record.id.as_hex());
        let owner = target
            .workspace
            .as_ref()
            .map(|record| record.owner.as_str());
        let enqueue = written_operation(
            state,
            target.repo.id,
            outcome.enqueue.as_ref().map(ToString::to_string).as_deref(),
            Written {
                kind: OperationKind::Transition,
                snapshot: None,
                workspace: workspace_id.as_deref(),
                agent: agent.as_deref().or(owner).unwrap_or_default(),
            },
        )
        .await?;
        let finished = outcome.landing.row.outcome != "queued" && outcome.enqueue.is_some();
        let operation = if finished {
            let kind = if outcome.landing.row.outcome == "landed" {
                OperationKind::Land
            } else {
                OperationKind::Transition
            };
            written_operation(
                state,
                target.repo.id,
                outcome.landing.row.operation_id.as_deref(),
                Written {
                    kind,
                    snapshot: None,
                    workspace: None,
                    agent: agent.as_deref().or(owner).unwrap_or_default(),
                },
            )
            .await?
        } else {
            None
        };
        let mut change = outcome.change.as_ref().map(convert::change);
        crate::lifecycle::messages::fill(state, target.repo.id, change.iter_mut(), None).await;
        let now = Timestamp::now();
        let mut landing = landing_message(&outcome.landing, true, now);
        // A landing onto a pushing destination waits, within its own wait,
        // for the push that carries it (R3.17); its outcome is the
        // landing's either way.
        if outcome.landing.row.outcome == "landed" {
            let deadline = tokio::time::Instant::from_std(arrived + wait);
            match crate::landing::push::wait_for_push(
                state,
                target.repo.id,
                &outcome.landing.row.id,
                deadline,
            )
            .await
            {
                Ok(Some((row, push))) => landing.push = landing_push(&row, Some(&push)),
                Ok(None) => {}
                // The landing landed: its outcome is the answer.
                Err(error) => {
                    tracing::warn!(error = %reef_lib::error::ErrorChain(&error), "cannot read a landing's push");
                }
            }
        }
        let mut stack: Vec<v1::Landing> = outcome
            .stack
            .iter()
            .map(|member| landing_message(member, true, now))
            .collect();
        fill_pushes(
            state,
            outcome
                .stack
                .iter()
                .map(|member| &member.row)
                .zip(stack.iter_mut()),
        );
        Ok(Response::new(fit_one_change(
            LandChangeResponse {
                landing: Some(landing),
                enqueue,
                operation,
                snapshot,
                change,
                stack,
                waiting: None,
            },
            |response| response.change.as_mut(),
        )))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn get_landing(
        &self,
        request: Request<GetLandingRequest>,
    ) -> Result<Response<GetLandingResponse>, Status> {
        let request = request.into_inner();
        let state = &self.state;
        let id = request.id.trim();
        let change = request.change.trim();
        if id.is_empty() == change.is_empty() {
            return Err(status(LandingError::Selector));
        }
        let target = target(state, &request.repo, "")?;
        let found = if id.is_empty() {
            let prefix = super::operations::change_prefix(change).ok_or_else(|| {
                status(super::operations::InvalidChangeFilter {
                    change: change.to_owned(),
                })
            })?;
            state
                .db
                .latest_landing_of(target.repo.id, &prefix)
                .map_err(status)?
        } else {
            state.db.landing(target.repo.id, id).map_err(status)?
        };
        let Some(landing) = found else {
            let what = if id.is_empty() { change } else { id };
            return Err(status(LandingError::NotFound(what.to_owned())));
        };
        let policy = if request.include_policy {
            match landing.row.policy_sha256.as_deref() {
                Some(sha) => state
                    .db
                    .landing_policy(target.repo.id, sha)
                    .map_err(status)?
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_default(),
                None => String::new(),
            }
        } else {
            String::new()
        };
        let (message, stack) = landing_and_stack(state, target.repo.id, &landing)?;
        Ok(Response::new(GetLandingResponse {
            landing: Some(message),
            policy,
            stack,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn list_landings(
        &self,
        request: Request<ListLandingsRequest>,
    ) -> Result<Response<ListLandingsResponse>, Status> {
        let request = request.into_inner();
        let state = &self.state;
        let page = PageRequest::new(
            LIST_LANDINGS,
            request.page_size,
            &request.page_token,
            &ListLandingsRequest {
                page_size: 0,
                page_token: String::new(),
                ..request.clone()
            },
        )
        .map_err(status)?;
        let queued = queue_order(&request)?;
        let target = target(state, &request.repo, "")?;
        let filter = filter_of(&request)?;
        let (now, rows, next_page_token) = if queued {
            queue_page(state, target.repo.id, &filter, &page)?
        } else {
            let size = page.size();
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
            let mut rows = state
                .db
                .landing_page(
                    target.repo.id,
                    &filter,
                    cursor.as_ref().map(|(at, id)| (*at, id.as_str())),
                    size + 1,
                )
                .map_err(status)?;
            let more = rows.len() > size;
            rows.truncate(size);
            let next_page_token = match (more, rows.last()) {
                (true, Some(last)) => {
                    page.token_at(&format!("{}:{}", last.row.created_at.0, last.row.id), "")
                }
                _ => String::new(),
            };
            (Timestamp::now(), rows, next_page_token)
        };
        let mut landings = rows
            .iter()
            .map(|landing| landing_message(landing, false, now))
            .collect::<Vec<v1::Landing>>();
        fill_pushes(
            state,
            rows.iter()
                .map(|landing| &landing.row)
                .zip(landings.iter_mut()),
        );
        Ok(Response::new(ListLandingsResponse {
            landings,
            next_page_token,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn get_batch(
        &self,
        request: Request<GetBatchRequest>,
    ) -> Result<Response<GetBatchResponse>, Status> {
        let request = request.into_inner();
        let state = &self.state;
        let id = request.id.trim();
        let change = request.change.trim();
        if id.is_empty() == change.is_empty() {
            return Err(status(LandingError::Selector));
        }
        let target = target(state, &request.repo, "")?;
        let found = if id.is_empty() {
            let prefix = super::operations::change_prefix(change).ok_or_else(|| {
                status(super::operations::InvalidChangeFilter {
                    change: change.to_owned(),
                })
            })?;
            state
                .db
                .latest_batch_of(target.repo.id, &prefix)
                .map_err(status)?
        } else {
            state.db.batch(target.repo.id, id).map_err(status)?
        };
        let Some(batch) = found else {
            let what = if id.is_empty() { change } else { id };
            return Err(status(LandingError::BatchNotFound(what.to_owned())));
        };
        Ok(Response::new(GetBatchResponse {
            batch: Some(batch_message(&batch)),
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn list_batches(
        &self,
        request: Request<ListBatchesRequest>,
    ) -> Result<Response<ListBatchesResponse>, Status> {
        let request = request.into_inner();
        let state = &self.state;
        let page = PageRequest::new(
            LIST_BATCHES,
            request.page_size,
            &request.page_token,
            &ListBatchesRequest {
                page_size: 0,
                page_token: String::new(),
                ..request.clone()
            },
        )
        .map_err(status)?;
        let target = target(state, &request.repo, "")?;
        let filter = crate::db::BatchFilter {
            destinations: request.destinations.clone(),
            open_only: request.open_only,
            finished_after: request
                .finished_after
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
            .batch_page(
                target.repo.id,
                &filter,
                cursor.as_ref().map(|(at, id)| (*at, id.as_str())),
                size + 1,
            )
            .map_err(status)?;
        let more = rows.len() > size;
        rows.truncate(size);
        let next_page_token = match (more, rows.last()) {
            (true, Some(last)) => {
                page.token_at(&format!("{}:{}", last.row.created_at.0, last.row.id), "")
            }
            _ => String::new(),
        };
        Ok(Response::new(ListBatchesResponse {
            batches: rows.iter().map(batch_message).collect(),
            next_page_token,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn list_pushes(
        &self,
        request: Request<ListPushesRequest>,
    ) -> Result<Response<ListPushesResponse>, Status> {
        let request = request.into_inner();
        let state = &self.state;
        let page = PageRequest::new(
            LIST_PUSHES,
            request.page_size,
            &request.page_token,
            &ListPushesRequest {
                page_size: 0,
                page_token: String::new(),
                ..request.clone()
            },
        )
        .map_err(status)?;
        let target = target(state, &request.repo, "")?;
        let after = page.cursor().map(str::to_owned);
        let size = page.size();
        let mut rows: Vec<_> = state
            .db
            .destination_pushes(Some(target.repo.id))
            .map_err(status)?
            .into_iter()
            .filter(|row| {
                after
                    .as_deref()
                    .is_none_or(|after| row.destination.as_str() > after)
            })
            .take(size + 1)
            .collect();
        let more = rows.len() > size;
        rows.truncate(size);
        let next_page_token = match (more, rows.last()) {
            (true, Some(last)) => page.token_at(&last.destination, ""),
            _ => String::new(),
        };
        Ok(Response::new(ListPushesResponse {
            pushes: rows.iter().map(destination_push_message).collect(),
            next_page_token,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn push_landed(
        &self,
        request: Request<PushLandedRequest>,
    ) -> Result<Response<PushLandedResponse>, Status> {
        if super::remote_of(&request).is_some() {
            let context = crate::publish::Context::default();
            return Err(crate::publish::status(
                &crate::publish::PublishError::RemoteDenied,
                &context,
            ));
        }
        let agent = super::caller_of(&request)?;
        let request = request.into_inner();
        let state = &self.state;
        let target = target(state, &request.repo, "")?;
        let repo = target.repo.id;
        // A Reef-backend repository has no git object store: pushing landed
        // history to a git branch answers NO_GIT_BACKEND (ADR 0128 decision
        // 17), before any destination lookup.
        if target
            .handle
            .call(|head| head.repo.backend_kind())
            .await
            .map_err(status)?
            == reef_lib::jj::BackendKind::Reef
        {
            let context = crate::publish::Context::new(state, target.repo.root.clone(), "");
            return Err(crate::publish::status(
                &crate::publish::PublishError::Push(reef_lib::jj::push::PushError::NoGitBackend),
                &context,
            ));
        }
        // Git's refs first (the destination may be a git branch jj has not
        // imported yet), then the destination: the one named, else
        // `trunk()`'s bookmark; whether it exists; and `trunk()`'s name.
        let named = request.destination.trim().to_owned();
        let (destination, exists, trunk) = target
            .handle
            .call_async(move |head| {
                async move {
                    crate::workspace::refresh_for_resolve(
                        head,
                        &crate::workspace::import_meta(None, Some(crate::landing::BATCH_AGENT)),
                    )
                    .await?;
                    let repo = head.refresh().await?;
                    let trunk = reef_lib::jj::revset::trunk(&repo).map(|trunk| trunk.bookmark);
                    let destination = if named.is_empty() {
                        trunk.clone().unwrap_or_default()
                    } else {
                        named
                    };
                    let exists = !destination.is_empty()
                        && reef_lib::jj::lifecycle::local_bookmark_exists(&repo, &destination);
                    Ok::<_, crate::workspace::ManagerError>((destination, exists, trunk))
                }
                .boxed_local()
            })
            .await
            .map_err(status)?
            .map_err(status)?;
        if !exists {
            let name = if destination.is_empty() {
                "trunk()".to_owned()
            } else {
                destination
            };
            return Err(crate::landing::push::not_found(&name));
        }
        // Only a landing destination is pushed: one with a push state, a
        // landing, or `trunk()`'s bookmark; never any branch that happens to
        // carry the policy file.
        let known = state
            .db
            .destination_push(repo, &destination)
            .map_err(status)?
            .is_some()
            || state.db.has_landings(repo, &destination).map_err(status)?
            || trunk.as_deref() == Some(destination.as_str());
        if !known {
            return Err(crate::landing::push::not_pushed(&destination));
        }
        let before = state
            .db
            .destination_push(repo, &destination)
            .map_err(status)?
            .and_then(|row| row.operation_id);
        let row = if request.wait {
            let deadline = tokio::time::Instant::now()
                + state.config.file.publish.timeout
                + Duration::from_secs(30);
            crate::landing::push::push_now(state, repo, &destination, deadline)
                .await
                .map_err(status)?
        } else {
            crate::landing::push::wake(
                state,
                repo,
                &destination,
                crate::landing::push::Trigger::Request,
            );
            crate::landing::push::current(state, repo, &destination)
                .await
                .map_err(status)?
        };
        let Some(row) = row else {
            return Err(crate::landing::push::not_pushed(&destination));
        };
        let operation = match row.operation_id.as_deref() {
            Some(id) if before.as_deref() != Some(id) => {
                written_operation(
                    state,
                    repo,
                    Some(id),
                    Written {
                        kind: OperationKind::Publish,
                        snapshot: None,
                        workspace: None,
                        agent: agent.as_deref().unwrap_or(crate::landing::BATCH_AGENT),
                    },
                )
                .await?
            }
            _ => None,
        };
        Ok(Response::new(PushLandedResponse {
            push: Some(destination_push_message(&row)),
            operation,
        }))
    }
}

/// A `request_id` that is empty or 16 to 64 characters of `[A-Za-z0-9_-]`
/// (R4.01, ADR 0127 decision 14).
fn valid_request_id(request_id: &str) -> bool {
    request_id.is_empty()
        || ((16..=64).contains(&request_id.len())
            && request_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'))
}

/// One landing and its stack as `GetLanding` and a repeated `LandChange`
/// read them now: with the pushes of the moment, and the other landings of
/// its stack bottom first (R4.01, ADR 0127 decision 14).
fn landing_and_stack(
    state: &AppState,
    repo: RepoId,
    landing: &StoredLanding,
) -> Result<(v1::Landing, Vec<v1::Landing>), Status> {
    let now = Timestamp::now();
    let mut message = landing_message(landing, true, now);
    fill_pushes(state, [(&landing.row, &mut message)]);
    let members = match &landing.row.stack {
        Some(stack) => state
            .db
            .landings_of_stack(repo, stack)
            .map_err(status)?
            .into_iter()
            .filter(|member| member.row.id != landing.row.id)
            .collect(),
        None => Vec::new(),
    };
    let mut stack: Vec<v1::Landing> = members
        .iter()
        .map(|member| landing_message(member, true, now))
        .collect();
    fill_pushes(
        state,
        members
            .iter()
            .map(|member| &member.row)
            .zip(stack.iter_mut()),
    );
    Ok((message, stack))
}

/// Whether `request` asks for the queue's order, and, when it does, that it
/// names no other filter: `outcomes` must be empty or QUEUED, and
/// `finished_after` unset (R3.34). Runs before the first read.
fn queue_order(request: &ListLandingsRequest) -> Result<bool, Status> {
    if !request.queue_order {
        return Ok(false);
    }
    if request.finished_after.is_some() {
        return Err(status(LandingError::QueueOrder("finished_after")));
    }
    if request
        .outcomes
        .iter()
        .any(|value| *value != i32::from(v1::LandingOutcome::Queued))
    {
        return Err(status(LandingError::QueueOrder("outcomes")));
    }
    Ok(true)
}

/// The filter `request` asks for; a value that names no outcome or change is
/// refused.
fn filter_of(request: &ListLandingsRequest) -> Result<LandingFilter, Status> {
    let mut outcomes = Vec::new();
    for value in &request.outcomes {
        let outcome = outcome_of(*value)
            .ok_or_else(|| Status::invalid_argument(format!("{value} is not a landing outcome")))?;
        outcomes.push(outcome.to_owned());
    }
    let mut changes = Vec::new();
    for change in &request.changes {
        changes.push(super::operations::change_prefix(change).ok_or_else(|| {
            status(super::operations::InvalidChangeFilter {
                change: change.clone(),
            })
        })?);
    }
    Ok(LandingFilter {
        destinations: request.destinations.clone(),
        outcomes,
        changes,
        finished_after: request
            .finished_after
            .as_ref()
            .map(|after| Timestamp(millis(after))),
    })
}

/// A `queue_order` page: the queued landings `filter` keeps, in the order the
/// worker takes them at one instant, after the page's cursor; and the token
/// for the next page (R3.34). The first page takes `now`, and its token's
/// cursor carries it, so every page orders at the same instant.
fn queue_page(
    state: &AppState,
    repo: RepoId,
    filter: &LandingFilter,
    page: &PageRequest,
) -> Result<(Timestamp, Vec<StoredLanding>, String), Status> {
    let (now, after) = match page.cursor() {
        None => (Timestamp::now(), None),
        Some(text) => {
            let (at, effective, created_at, id) = parse_queue_cursor(text)?;
            (at, Some((std::cmp::Reverse(effective), created_at, id)))
        }
    };
    let mut rows = state.db.open_landings(repo).map_err(status)?;
    rows.retain(|landing| {
        filter.matches(landing)
            && after
                .as_ref()
                .is_none_or(|after| crate::landing::priority::queue_key(landing, now) > *after)
    });
    rows.sort_by_cached_key(|landing| crate::landing::priority::queue_key(landing, now));
    let more = rows.len() > page.size();
    rows.truncate(page.size());
    let next_page_token = match (more, rows.last()) {
        (true, Some(last)) => page.token_at(&queue_cursor(now, last), ""),
        _ => String::new(),
    };
    Ok((now, rows, next_page_token))
}

/// The cursor of a `queue_order` page: the instant it orders at, the last
/// row's effective priority, its `created_at` and its id (R3.34).
fn queue_cursor(now: Timestamp, landing: &StoredLanding) -> String {
    format!(
        "{}:{}:{}:{}",
        now.0,
        crate::landing::priority::effective_of(landing, now),
        landing.row.created_at.0,
        landing.row.id
    )
}

/// [`queue_cursor`] read back; anything else is `INVALID_PAGE_TOKEN`.
fn parse_queue_cursor(text: &str) -> Result<(Timestamp, i64, Timestamp, String), Status> {
    let mut parts = text.splitn(4, ':');
    let now = parts.next().ok_or_else(bad_token)?;
    let effective = parts.next().ok_or_else(bad_token)?;
    let created_at = parts.next().ok_or_else(bad_token)?;
    let id = parts.next().ok_or_else(bad_token)?;
    Ok((
        Timestamp(now.parse().map_err(|_| bad_token())?),
        effective.parse().map_err(|_| bad_token())?,
        Timestamp(created_at.parse().map_err(|_| bad_token())?),
        id.to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::LandingRow;
    use crate::model::RepoId;

    fn landing(id: &str, created: Timestamp) -> StoredLanding {
        StoredLanding {
            row: LandingRow {
                repo_id: RepoId::generate(),
                id: id.to_owned(),
                destination: "main".to_owned(),
                destination_before: None,
                destination_after: None,
                outcome: "queued".to_owned(),
                reason: None,
                message: None,
                policy_commit: None,
                policy_blob: None,
                policy_sha256: None,
                attempts: 1,
                enqueue_operation_id: None,
                operation_id: None,
                operation_collected: false,
                agent: None,
                actor: None,
                identity_name: None,
                remote_token: None,
                remote_token_name: None,
                web_session: None,
                created_at: created,
                finished_at: None,
                batch_id: None,
                history: None,
                pushed_at: None,
                push_operation_id: None,
                stack: None,
                stack_position: None,
                automatic_key: None,
                priority_add: 0,
                priority_human: reef_policy::DEFAULT_HUMAN_PRIORITY,
                waiting: String::new(),
                priority_rules: Vec::new(),
            },
            changes: Vec::new(),
            pinned: Vec::new(),
        }
    }

    // R3.34 review: the filter the queue applies in memory is the SQL's.
    #[test]
    fn landing_filter_matches_by_destination_and_change_prefix() {
        let mut row = landing("lnd_0000000000000001", Timestamp(0));
        row.changes = vec![crate::db::LandingChangeRow {
            change_id: "abcd1234ef".to_owned(),
            ..crate::db::LandingChangeRow::default()
        }];
        let filter = |destinations: &[&str], changes: &[&str]| LandingFilter {
            destinations: destinations.iter().map(|one| (*one).to_owned()).collect(),
            changes: changes.iter().map(|one| (*one).to_owned()).collect(),
            ..LandingFilter::default()
        };

        assert!(LandingFilter::default().matches(&row));
        assert!(filter(&["main"], &[]).matches(&row));
        assert!(!filter(&["release"], &[]).matches(&row));
        assert!(filter(&[], &["abcd"]).matches(&row));
        assert!(!filter(&[], &["bbbb"]).matches(&row));
    }

    // Test 2.
    #[test]
    fn queue_cursor_round_trips() {
        let now = Timestamp(2_000 * 60_000);
        let row = landing("lnd_0000000000000001", Timestamp(now.0 - 2 * 60_000));
        let (at, effective, created_at, id) = parse_queue_cursor(&queue_cursor(now, &row)).unwrap();
        assert_eq!(at, now);
        assert_eq!(effective, 2);
        assert_eq!(created_at, row.row.created_at);
        assert_eq!(id, row.row.id);

        for text in ["x", "1:2:3", "1:a:3:lnd_x"] {
            let error = parse_queue_cursor(text).unwrap_err();
            assert_eq!(
                crate::error::detail_of(&error).unwrap().reason,
                reef_api::error::INVALID_PAGE_TOKEN,
                "{text}"
            );
        }
    }
}
