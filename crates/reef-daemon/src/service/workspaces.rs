//! `reef.api.v1.WorkspaceService`: create, list, get, release, snapshot,
//! renew, move.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use reef_api::v1::workspace_service_server::WorkspaceService;
use reef_api::v1::{
    self, CreateWorkspaceRequest, CreateWorkspaceResponse, GetBuildEnvironmentRequest,
    GetBuildEnvironmentResponse, GetWorkspaceMapRequest, GetWorkspaceMapResponse,
    GetWorkspaceRequest, GetWorkspaceResponse, ListWorkspacesRequest, ListWorkspacesResponse,
    MoveWorkspaceRequest, MoveWorkspaceResponse, OperationKind, ReleaseWorkspaceRequest,
    ReleaseWorkspaceResponse, RenewLeaseRequest, RenewLeaseResponse, SnapshotWorkspaceRequest,
    SnapshotWorkspaceResponse, Workspace, create_workspace_request, move_workspace_request,
};
use reef_lib::jj::diff::{self, DiffBase, DiffFormat, DiffOptions};
use reef_lib::jj::files;
use reef_lib::jj::revset::{self, RevisionError, RevsetScope};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};
use tracing::Instrument as _;

use super::at_operation::{self, ReplayError};
use super::convert::{
    WorkspaceView, Written, backend_choice, known, lease, missing_stores, request_duration,
    state_of,
};
use super::page::{PageRequest, newest_first};
use super::written_operation;
use crate::daemon::AppState;
use crate::error::status;
use crate::model::{
    Attention, LeaseId, LeaseRecord, ReclaimReason, RepoId, Timestamp, WorkspaceId,
    WorkspaceRecord, WorkspaceState,
};
use crate::snapshot::{SnapshotKind, index};
use crate::workspace::{CreateSpec, ManagerError, MissingStores, ReleaseSpec, Start};

/// Serves `WorkspaceService`.
#[derive(Debug)]
pub struct WorkspacesService {
    state: Arc<AppState>,
}

impl WorkspacesService {
    /// A service over `state`.
    pub fn new(state: Arc<AppState>) -> WorkspacesService {
        WorkspacesService { state }
    }

    /// `ListWorkspaces` at an operation (R2.12): the workspaces whose
    /// working copy its view holds, as of then.
    async fn list_workspaces_at(
        &self,
        request: ListWorkspacesRequest,
    ) -> Result<Response<ListWorkspacesResponse>, Status> {
        let page = PageRequest::new(
            "/reef.api.v1.WorkspaceService/ListWorkspaces",
            request.page_size,
            &request.page_token,
            &ListWorkspacesRequest {
                page_size: 0,
                page_token: String::new(),
                changed_file_counts: false,
                ..request.clone()
            },
        )
        .map_err(status)?;
        if request.repo.trim().is_empty() {
            return Err(status(ReplayError::NeedsRepo));
        }
        let target = super::reading::target(&self.state, &request.repo, "")?;
        let states: Vec<WorkspaceState> = request
            .states
            .iter()
            .map(|state| known("states", *state))
            .collect::<Result<Vec<_>, _>>()
            .map_err(status)?
            .into_iter()
            .filter_map(state_of)
            .collect();
        // Only active workspaces have a working copy in a view.
        let active = states.is_empty() || states.contains(&WorkspaceState::Active);
        let owner = non_empty(request.owner);
        let view = at_operation::view_at(
            &self.state,
            &target.handle,
            target.repo.id,
            &request.at_operation,
        )
        .await?;
        let rows: Vec<_> = at_operation::rows_at(&self.state, view.copies)?
            .into_iter()
            .filter(|(_, record)| {
                active
                    && owner.as_ref().is_none_or(|owner| {
                        record.as_ref().is_some_and(|record| record.owner == *owner)
                    })
            })
            .collect();
        let (rows, next_page_token) = page.page(rows, |row| {
            newest_first(at_operation::created_at(row), &row.0.id.as_hex())
        });
        let mut workspaces =
            at_operation::workspaces_at(&self.state, target.repo.id, &rows, view.end)?;
        if request.changed_file_counts {
            // Each working copy at the operation, against its parents.
            let names = rows
                .iter()
                .map(|(copy, _)| copy.id.jj_workspace_name())
                .collect();
            let at = Some(view.id.clone());
            match tokio::time::timeout(
                COUNT_TIMEOUT,
                changed_counts(&self.state, target.repo.id, names, at),
            )
            .await
            {
                Ok(Ok(counts)) => {
                    for (workspace, count) in workspaces.iter_mut().zip(counts) {
                        workspace.changed_file_count = count;
                    }
                }
                Ok(Err(error)) => tracing::warn!(
                    error = %error.message(),
                    "could not count workspaces' changed files"
                ),
                Err(_) => tracing::warn!(
                    timeout_ms = COUNT_TIMEOUT.as_millis(),
                    "counting workspaces' changed files timed out; listed without counts"
                ),
            }
        }
        Ok(Response::new(ListWorkspacesResponse {
            workspaces,
            next_page_token,
            at_operation: view.id,
            disk_status: None,
        }))
    }

    /// `GetWorkspace` at an operation (R2.12): `record` as of then.
    async fn get_workspace_at(
        &self,
        record: WorkspaceRecord,
        text: &str,
    ) -> Result<Response<GetWorkspaceResponse>, Status> {
        let state = &self.state;
        let handle = state.manager.handle(record.repo_id).map_err(status)?;
        let view = at_operation::view_at(state, &handle, record.repo_id, text).await?;
        let Some(copy) = view
            .copies
            .iter()
            .find(|copy| copy.id == record.id)
            .cloned()
        else {
            return Err(status(RevisionError::WorkingCopyNotFound {
                workspace: record.id.jj_workspace_name(),
                at_operation: view.id,
            }));
        };
        let others = at_operation::others_on_change(&view.copies, record.id, &copy.change_id);
        let (snapshot_count, _) =
            index::counts_at(&state.db, record.id, view.end).map_err(status)?;
        let recent = index::recent_at(&state.db, record.id, view.end, 10).map_err(status)?;
        let repo = record.repo_id;
        let workspace =
            at_operation::workspaces_at(state, repo, &[(copy, Some(record))], view.end)?.pop();
        Ok(Response::new(GetWorkspaceResponse {
            workspace,
            disk_usage: None,
            other_workspaces_on_change: others,
            snapshot: None,
            snapshot_count,
            recent_snapshots: recent.iter().map(v1::SnapshotEntry::from).collect(),
            at_operation: view.id,
            disk_status: None,
        }))
    }

    /// `record` as a message, its lease state computed at `now`.
    fn lease_message(&self, record: Option<&LeaseRecord>, now: Timestamp) -> Option<v1::Lease> {
        record.map(|record| lease(record, self.state.manager.leases(), now))
    }
}

/// Workspace rows and their leases as messages, as `ListWorkspaces` lists
/// them; `repo` scopes the local snapshot counts read.
pub(super) fn listed(
    state: &AppState,
    repo: Option<RepoId>,
    rows: &[(WorkspaceRecord, Option<LeaseRecord>)],
) -> Result<Vec<Workspace>, Status> {
    let manager = &state.manager;
    let now = Timestamp::now();
    let local_counts = index::local_counts(&state.db, repo).map_err(status)?;
    Ok(rows
        .iter()
        .map(|(record, lease_record)| {
            let entry = manager.entry(record.id);
            let stores = entry
                .as_ref()
                .filter(|_| record.state == WorkspaceState::Active)
                .map(|entry| entry.stores())
                .unwrap_or_default();
            Workspace::from(WorkspaceView {
                record,
                lease: lease_record
                    .as_ref()
                    .map(|record| lease(record, manager.leases(), now)),
                local_snapshot_count: local_counts.get(&record.id).copied().unwrap_or(0),
                stores: &stores,
                watch_pending: manager.scheduler().watch_pending(record.id),
                loaded: entry.is_some(),
            })
        })
        .collect())
}

/// How long `ListWorkspaces` waits for one repository's changed-file
/// counts before listing its workspaces without them.
const COUNT_TIMEOUT: Duration = Duration::from_secs(5);

/// Fills each active or releasing workspace's `changed_file_count` from
/// `rows`, which `workspaces` was built from in order (`ListWorkspaces` with
/// `changed_file_counts`, issue #114): one job per repository on its read
/// thread, at its head, counting what `@` changes against its parents as
/// `GetStatus` does; repositories at once. Best effort: `ws list` is a
/// recovery tool, so a repository whose job fails, or takes longer than
/// [`COUNT_TIMEOUT`] (behind a long snapshot or GC on its thread), leaves
/// its counts unset and the list stands.
async fn count_changed_files(
    state: &AppState,
    rows: &[(WorkspaceRecord, Option<LeaseRecord>)],
    workspaces: &mut [Workspace],
) {
    let mut by_repo: BTreeMap<RepoId, Vec<usize>> = BTreeMap::new();
    for (index, (record, _)) in rows.iter().enumerate() {
        if matches!(
            record.state,
            WorkspaceState::Active | WorkspaceState::Releasing
        ) {
            by_repo.entry(record.repo_id).or_default().push(index);
        }
    }
    let jobs = by_repo.into_iter().map(|(repo, indexes)| async move {
        let names = indexes
            .iter()
            .map(|&index| rows[index].0.id.jj_workspace_name())
            .collect();
        let counted =
            tokio::time::timeout(COUNT_TIMEOUT, changed_counts(state, repo, names, None)).await;
        (repo, indexes, counted)
    });
    for (repo, indexes, counted) in futures::future::join_all(jobs).await {
        match counted {
            Ok(Ok(counts)) => {
                for (index, count) in indexes.into_iter().zip(counts) {
                    workspaces[index].changed_file_count = count;
                }
            }
            Ok(Err(error)) => tracing::warn!(
                repo = %repo,
                error = %error.message(),
                "could not count workspaces' changed files"
            ),
            Err(_) => tracing::warn!(
                repo = %repo,
                timeout_ms = COUNT_TIMEOUT.as_millis(),
                "counting workspaces' changed files timed out; listed without counts"
            ),
        }
    }
}

/// How many paths `@` changes in each of the jj workspaces `names` of
/// `repo`, in order, at head or at the operation `at` names (R2.12); `None`
/// for one whose `@` does not resolve.
async fn changed_counts(
    state: &AppState,
    repo: RepoId,
    names: Vec<String>,
    at: Option<String>,
) -> Result<Vec<Option<u32>>, Status> {
    let repo_id = repo;
    let reads = Arc::clone(&state.reads);
    let root = state.db.repository(repo).map_err(status)?.root;
    let handle = state.manager.handle(repo).map_err(status)?;
    let head = state.reads.current(&handle).await.map_err(status)?;
    let user_email = state.settings.user_email().to_owned();
    // Dropped with this future, at the timeout too, which stops the diffs.
    let (stop, _guard) = state.reads.stop();
    state
        .reads
        .run(&handle, move || async move {
            let repo = &match at {
                Some(text) => reads.at(repo_id, &head, &text).await.map_err(status)?,
                None => head,
            };
            let options = DiffOptions {
                format: DiffFormat::Summary,
                context: 0,
                max_lines: 0,
                max_hunk_bytes: 0,
                max_file_bytes: 0,
                paths: Vec::new(),
                after: None,
                // `total` counts every file whatever the limit.
                limit: 1,
                pairs: false,
                sizes: false,
            };
            let mut counts = Vec::with_capacity(names.len());
            for name in &names {
                let scope = RevsetScope {
                    workspace: Some(name),
                    user_email: &user_email,
                    root: &root,
                };
                let count = match revset::resolve_revision(repo, "@", &scope).await {
                    Ok(wc) => {
                        diff::diff_page(repo, &DiffBase::Parents, &wc.commit_id, &options, &|| {
                            stop.requested()
                        })
                        .await
                        .ok()
                        .map(|page| u32::try_from(page.total).unwrap_or(u32::MAX))
                    }
                    Err(_) => None,
                };
                counts.push(count);
            }
            Ok(counts)
        })
        .await
        .map_err(status)?
}

fn record_ids(repo: impl std::fmt::Display, workspace: impl std::fmt::Display) {
    let span = tracing::Span::current();
    span.record("repo", tracing::field::display(repo));
    span.record("workspace_id", tracing::field::display(workspace));
}

fn non_empty(text: String) -> Option<String> {
    if text.is_empty() { None } else { Some(text) }
}

/// Each active workspace's kept disk figure (#272): read from the
/// database, never walked here.
fn attach_disk(
    state: &AppState,
    repo: Option<RepoId>,
    rows: &[WorkspaceRecord],
    workspaces: &mut [Workspace],
) {
    let figures = state.manager.disk_figures(repo, rows);
    for (record, workspace) in rows.iter().zip(workspaces) {
        workspace.disk = figures
            .get(&record.id)
            .map(|figure| Box::new(v1::WorkspaceDisk::from(figure)));
    }
}

/// The machine's disk status for a list or a get (#272): free space read
/// with `statvfs`, purgeable space only under twice the floor.
async fn disk_status(state: &AppState) -> Option<Box<v1::DiskStatus>> {
    let status = state
        .manager
        .disk_status(crate::disk::Purgeable::NearFloor)
        .await;
    Some(Box::new(v1::DiskStatus::from(&status)))
}

/// Sets each of `workspaces`' `provenance` to its live session (R3.04), in
/// one query; nothing when provenance is disabled.
async fn attach_provenance(state: &AppState, workspaces: &mut [Workspace]) -> Result<(), Status> {
    if !state.provenance.enabled() || workspaces.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = workspaces.iter().map(|w| w.id.clone()).collect();
    let provenance = Arc::clone(&state.provenance);
    let db = Arc::clone(&state.db);
    let sessions = crate::work::blocking(move || {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        db.live_provenance_sessions(&ids)?
            .into_iter()
            .map(|(workspace, (row, records))| {
                Ok((workspace, provenance.session_message(&row, records)?))
            })
            .collect::<Result<std::collections::HashMap<_, _>, crate::db::DbError>>()
    })
    .await
    .map_err(|error| Status::internal(error.to_string()))?
    .map_err(status)?;
    for workspace in workspaces {
        workspace.provenance = sessions.get(&workspace.id).cloned().map(Box::new);
    }
    Ok(())
}

impl WorkspacesService {
    /// `CreateWorkspace`, on the task [`WorkspaceService::create_workspace`]
    /// spawns.
    #[expect(
        clippy::too_many_lines,
        reason = "the create, its provenance session and its response, in order"
    )]
    async fn create(
        &self,
        request: Request<CreateWorkspaceRequest>,
        agent: Option<String>,
        abandoned: CancellationToken,
    ) -> Result<(WorkspaceId, CreateWorkspaceResponse), Status> {
        let arrived = std::time::Instant::now();
        let remote = super::remote_of(&request).cloned();
        let channel = super::identity::channel_of(&self.state, &request);
        let request = request.into_inner();
        crate::remote::rules::check_create(remote.as_ref(), &request.path)?;
        // Before anything is created: an identity or actor the rules refuse
        // fails the creation (R3.04).
        let plan = self
            .state
            .provenance
            .plan(&channel, request.provenance.as_ref())
            .map_err(status)?;
        let manager = &self.state.manager;
        let repo = manager.resolve_repo(&request.repo).map_err(status)?;
        let missing_stores = missing_stores(
            known("missing_stores", request.missing_stores).map_err(status)?,
            MissingStores::Skip,
        );
        let backend = backend_choice(known("backend", request.backend).map_err(status)?);
        let start = match request.start {
            Some(create_workspace_request::Start::Change(text)) => Start::Change(text),
            Some(create_workspace_request::Start::NewOn(text)) => Start::NewOn(text),
            None => Start::Default,
        };
        if let Start::NewOn(revision) = &start {
            let target = super::reading::target(&self.state, &request.repo, "")?;
            let _ = super::backpressure::new_on(
                &self.state,
                &target,
                revision,
                super::backpressure::Operation::Create,
                arrived,
                agent.clone(),
                None,
            )
            .await?;
        }
        let created = manager
            .create(CreateSpec {
                repo: repo.id,
                start,
                owner: request.owner,
                purpose: request.purpose,
                backend,
                path: non_empty(request.path).map(PathBuf::from),
                lease: request_duration(request.lease_length.as_ref()),
                missing_stores,
                skip_store: None,
                agent: agent.clone(),
                remote: remote.map(|caller| reef_lib::jj::oplog::RemoteToken {
                    id: caller.token_id,
                    name: caller.token_name,
                }),
                abandoned,
            })
            .await
            .map_err(status)?;
        record_ids(repo.id, created.record.id);
        let session = match &plan {
            Some(plan) => {
                let provenance = Arc::clone(&self.state.provenance);
                let (plan, record, agent) = (plan.clone(), created.record.clone(), agent.clone());
                let begun = tokio::task::spawn_blocking(move || {
                    let row = provenance.begin(
                        &plan,
                        crate::provenance::session::For {
                            repo_id: record.repo_id,
                            workspace_id: record.id,
                            owner: &record.owner,
                            remote_token_id: record.remote_token_id.as_deref(),
                        },
                        agent.as_deref(),
                    )?;
                    Ok::<_, crate::provenance::ProvenanceError>(
                        provenance.session_message(&row, 0)?,
                    )
                })
                .await
                .map_err(|error| Status::internal(error.to_string()))?;
                match begun {
                    Ok(session) => Some(session),
                    Err(error) => {
                        // The workspace stands; its first record starts a
                        // session by the rules.
                        tracing::warn!(
                            workspace_id = %created.record.id,
                            error = %reef_lib::error::ErrorChain(&error),
                            "could not start the workspace's provenance session"
                        );
                        None
                    }
                }
            }
            None => None,
        };
        let workspace_id = created.record.id.as_hex();
        let operation = written_operation(
            &self.state,
            repo.id,
            Some(&created.op_id),
            Written {
                kind: OperationKind::CreateWorkspace,
                snapshot: None,
                workspace: Some(&workspace_id),
                agent: agent.as_deref().unwrap_or(&created.record.owner),
            },
        )
        .await?;
        let mut workspace = Workspace::from(WorkspaceView {
            record: &created.record,
            lease: self.lease_message(Some(&created.lease), Timestamp::now()),
            local_snapshot_count: 0,
            stores: &created.stores,
            watch_pending: manager.scheduler().watch_pending(created.record.id),
            loaded: true,
        });
        workspace.provenance = session.map(Box::new);
        let response = CreateWorkspaceResponse {
            workspace: Some(workspace),
            operation,
            shared_change: created.shared_change,
            base_was_cached: created.base_was_cached,
            timings: Some(v1::CreateTimings::from(&created.timings)),
            start: created.default_start.unwrap_or_default(),
            missing_stores: created
                .missing_stores
                .iter()
                .map(v1::MissingStore::from)
                .collect(),
        };
        Ok((created.record.id, response))
    }

    /// Releases workspace `id`, which a create made for a client that
    /// stopped waiting before its response (#198), unless someone attached
    /// it since: renewed its lease, as a retried `ws provider create --name`
    /// does when it finds it. A failure is logged, and the lease ends it
    /// then.
    async fn release_undelivered(&self, id: WorkspaceId, agent: Option<String>) {
        let released = self
            .state
            .manager
            .leases()
            .reclaim(
                id,
                ReclaimReason::Released,
                ReleaseSpec {
                    detail: Some("client gone"),
                    agent,
                    unless_renewed: true,
                    ..ReleaseSpec::default()
                },
            )
            .await;
        match released {
            Ok(_) => tracing::info!(
                workspace_id = %id,
                "released a workspace whose client stopped waiting for its create"
            ),
            Err(ManagerError::LeaseRenewed(_)) => tracing::info!(
                workspace_id = %id,
                "kept a workspace whose client stopped waiting for its create: someone attached it since"
            ),
            Err(error) => tracing::warn!(
                workspace_id = %id,
                error = %reef_lib::error::ErrorChain(&error),
                "cannot release a workspace whose client stopped waiting for its create; its lease will end it"
            ),
        }
    }
}

#[tonic::async_trait]
impl WorkspaceService for WorkspacesService {
    /// Runs the create on a task of its own (#198): hyper drops this future
    /// when the client resets the stream, which would stop the create at
    /// any await and leave what it made. Dropping it cancels the create's
    /// [`CreateSpec::abandoned`] instead, and a create that finished anyway
    /// is released.
    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn create_workspace(
        &self,
        mut request: Request<CreateWorkspaceRequest>,
    ) -> Result<Response<CreateWorkspaceResponse>, Status> {
        let agent = super::caller_of(&request)?;
        let slot = super::take_slot(&mut request);
        let abandoned = CancellationToken::new();
        let _cancel_when_dropped = abandoned.clone().drop_guard();
        let (reply, created) = oneshot::channel();
        let service = WorkspacesService::new(Arc::clone(&self.state));
        tokio::spawn(
            async move {
                // A remote request's token slot stays held until the
                // create's work, including a release, ends (#592).
                let _slot = slot;
                let created = service.create(request, agent.clone(), abandoned).await;
                if let Err(Ok((id, _))) = reply.send(created) {
                    service.release_undelivered(id, agent).await;
                }
            }
            .in_current_span(),
        );
        let (_, response) = created
            .await
            .map_err(|_| Status::internal("the create's task stopped"))??;
        Ok(Response::new(response))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn list_workspaces(
        &self,
        request: Request<ListWorkspacesRequest>,
    ) -> Result<Response<ListWorkspacesResponse>, Status> {
        let request = request.into_inner();
        if !request.at_operation.trim().is_empty() {
            return self.list_workspaces_at(request).await;
        }
        let page = PageRequest::new(
            "/reef.api.v1.WorkspaceService/ListWorkspaces",
            request.page_size,
            &request.page_token,
            &ListWorkspacesRequest {
                page_size: 0,
                page_token: String::new(),
                changed_file_counts: false,
                ..request.clone()
            },
        )
        .map_err(status)?;
        let manager = &self.state.manager;
        let repo = if request.repo.trim().is_empty() {
            None
        } else {
            let record = manager.resolve_repo(&request.repo).map_err(status)?;
            tracing::Span::current().record("repo", tracing::field::display(record.id));
            Some(record.id)
        };
        let states: Vec<WorkspaceState> = request
            .states
            .iter()
            .map(|state| known("states", *state))
            .collect::<Result<Vec<_>, _>>()
            .map_err(status)?
            .into_iter()
            .filter_map(state_of)
            .collect();
        let owner = non_empty(request.owner);
        let (rows, next_page_token) = page.page(
            manager
                .list(repo, &states, owner.as_deref())
                .map_err(status)?,
            |(record, _)| newest_first(record.created_at.0, &record.id.as_hex()),
        );
        let mut workspaces = listed(&self.state, repo, &rows)?;
        crate::base_moves::attach(&self.state, &mut workspaces);
        attach_provenance(&self.state, &mut workspaces).await?;
        let records: Vec<WorkspaceRecord> = rows.iter().map(|(record, _)| record.clone()).collect();
        attach_disk(&self.state, repo, &records, &mut workspaces);
        if request.changed_file_counts {
            count_changed_files(&self.state, &rows, &mut workspaces).await;
        }
        Ok(Response::new(ListWorkspacesResponse {
            workspaces,
            next_page_token,
            at_operation: String::new(),
            disk_status: disk_status(&self.state).await,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn get_workspace(
        &self,
        request: Request<GetWorkspaceRequest>,
    ) -> Result<Response<GetWorkspaceResponse>, Status> {
        let arrived = std::time::Instant::now();
        let agent = super::caller_of(&request)?;
        let request = request.into_inner();
        let manager = &self.state.manager;
        let record = manager
            .resolve_workspace(&request.repo, &request.workspace)
            .map_err(status)?;
        record_ids(record.repo_id, record.id);
        if !request.at_operation.trim().is_empty() {
            if request.snapshot_first || request.sync_first {
                return Err(status(ReplayError::SnapshotFirst));
            }
            return self.get_workspace_at(record, &request.at_operation).await;
        }
        // #262: the step covers what is on disk, through the status index.
        // A sync that fails (an unmounted overlay, a full disk) leaves the
        // last snapshot's answer, whose health fields say what is wrong.
        let synced = if request.sync_first && !request.snapshot_first {
            let target = super::reading::target(&self.state, "", &record.id.as_hex())?;
            match super::reading::snapshot_first(
                &self.state,
                &target,
                true,
                arrived,
                agent.clone(),
                None,
            )
            .await
            {
                Ok(taken) => taken.operation,
                Err(error) => {
                    tracing::warn!(workspace_id = %record.id, error = %error.message(), "cannot sync the workspace before reading it");
                    None
                }
            }
        } else {
            None
        };
        let workspace_id = record.id.as_hex();
        let inspected = manager
            .inspect(
                record.id,
                request.snapshot_first,
                !request.skip_disk_usage,
                agent.clone(),
            )
            .await
            .map_err(status)?;
        let snapshot = written_operation(
            &self.state,
            record.repo_id,
            inspected.op_id.as_deref(),
            Written {
                kind: OperationKind::Snapshot,
                snapshot: Some(SnapshotKind::Explicit),
                workspace: Some(&workspace_id),
                agent: agent.as_deref().unwrap_or(&record.owner),
            },
        )
        .await?
        .or(synced);
        let mut workspace = vec![Workspace::from(WorkspaceView {
            record: &inspected.record,
            lease: self.lease_message(inspected.lease.as_ref(), Timestamp::now()),
            local_snapshot_count: inspected.local_snapshot_count,
            stores: &inspected.stores,
            watch_pending: manager.scheduler().watch_pending(inspected.record.id),
            loaded: manager.entry(inspected.record.id).is_some(),
        })];
        attach_provenance(&self.state, &mut workspace).await?;
        attach_disk(
            &self.state,
            Some(record.repo_id),
            std::slice::from_ref(&inspected.record),
            &mut workspace,
        );
        if let Some(workspace) = workspace.first_mut() {
            let (behind, (overlaps, count), stepped) = tokio::join!(
                crate::rebase::behind_trunk(&self.state, record.repo_id, &workspace.commit_id),
                crate::overlap::of_workspace(&self.state, &inspected.record),
                super::step::of_workspace(&self.state, &inspected.record),
            );
            workspace.behind_trunk = behind;
            (workspace.overlaps, workspace.overlap_count) = (overlaps, count);
            if let Some(stepped) = stepped {
                workspace.set_step(stepped.step);
                workspace.lifecycle = Some(Box::new(stepped.lifecycle));
                workspace.changed_file_count = Some(stepped.changed_file_count);
                workspace.conflicted_path_count = stepped.conflicted_path_count;
                workspace.help_request_id = stepped.help_request_id.unwrap_or_default();
                workspace.conflict_assignment_id =
                    stepped.conflict_assignment_id.unwrap_or_default();
                if let Some(reason) = stepped.conflict_block_reason {
                    workspace.set_conflict_block_reason(reason);
                }
                workspace.missing_dependency = stepped.missing_dependency.map(Box::new);
                workspace.undone_operation = stepped.undone_operation.map(Box::new);
            }
            // #424: its notice, and who is built on its change.
            workspace.base_move = crate::base_moves::of_workspace(&self.state, inspected.record.id);
            let (above, count) =
                crate::base_moves::above(&self.state, &inspected.record, None).await?;
            workspace.workspaces_above = above;
            workspace.workspaces_above_count = count;
            // #602: the stores it has not mounted.
            if inspected.record.state == WorkspaceState::Active
                && inspected.record.attention == Some(Attention::StoreMissing)
                && let Some(entry) = manager.entry(inspected.record.id)
            {
                workspace.missing_stores = manager
                    .unmounted_stores(&entry)
                    .await
                    .iter()
                    .map(v1::MissingStore::from)
                    .collect();
            }
        }
        Ok(Response::new(GetWorkspaceResponse {
            workspace: workspace.pop(),
            disk_usage: inspected.disk_usage.as_ref().map(Into::into),
            other_workspaces_on_change: inspected
                .other_workspaces_on_change
                .iter()
                .map(WorkspaceId::as_hex)
                .collect(),
            snapshot,
            snapshot_count: inspected.snapshot_count,
            recent_snapshots: inspected
                .recent_snapshots
                .iter()
                .map(v1::SnapshotEntry::from)
                .collect(),
            at_operation: String::new(),
            disk_status: disk_status(&self.state).await,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn get_workspace_map(
        &self,
        request: Request<GetWorkspaceMapRequest>,
    ) -> Result<Response<GetWorkspaceMapResponse>, Status> {
        let request = request.into_inner();
        let target = super::reading::target(&self.state, &request.repo, "")?;
        let text = request.path.trim_end_matches('/');
        let dir = if text.is_empty() {
            None
        } else {
            Some(
                files::check_path(text, false)
                    .map_err(status)?
                    .as_internal_file_string()
                    .to_owned(),
            )
        };
        let response = crate::map::read(&self.state, &target, dir).await?;
        Ok(Response::new(response))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn release_workspace(
        &self,
        mut request: Request<ReleaseWorkspaceRequest>,
    ) -> Result<Response<ReleaseWorkspaceResponse>, Status> {
        #[cfg(any(test, feature = "testing"))]
        let _caller_gone = crate::testing::snapshot_caller(self.state.manager.scheduler());
        let agent = super::caller_of(&request)?;
        let remote = super::remote_of(&request).cloned();
        let slot = super::take_slot(&mut request);
        let request = request.into_inner();
        let manager = &self.state.manager;
        let record = manager
            .resolve_workspace(&request.repo, &request.workspace)
            .map_err(status)?;
        record_ids(record.repo_id, record.id);
        crate::remote::rules::check_owned(remote.as_ref(), &record)?;
        let workspace_id = record.id.as_hex();
        let spec = ReleaseSpec {
            force: request.force,
            final_snapshot: !request.skip_final_snapshot,
            detail: None,
            agent: agent.clone(),
            ..ReleaseSpec::default()
        };
        let state = Arc::clone(&self.state);
        let released = super::with_slot(
            slot,
            async move {
                state
                    .manager
                    .leases()
                    .reclaim(record.id, ReclaimReason::Released, spec)
                    .await
            },
            ManagerError::Task,
        )
        .await
        .map_err(status)?;
        let operation = written_operation(
            &self.state,
            record.repo_id,
            released.release_op_id.as_deref(),
            Written {
                kind: OperationKind::ReleaseWorkspace,
                snapshot: None,
                workspace: Some(&workspace_id),
                agent: agent.as_deref().unwrap_or(&record.owner),
            },
        )
        .await?;
        let final_snapshot = written_operation(
            &self.state,
            record.repo_id,
            released.final_op_id.as_deref(),
            Written {
                kind: OperationKind::Snapshot,
                snapshot: Some(SnapshotKind::Final),
                workspace: Some(&workspace_id),
                agent: agent.as_deref().unwrap_or(&record.owner),
            },
        )
        .await?;
        Ok(Response::new(ReleaseWorkspaceResponse {
            workspace_id: record.id.as_hex(),
            operation,
            final_snapshot,
            snapshot_taken: released.snapshot_taken,
            freed_bytes: released.freed_bytes.unwrap_or(0),
        }))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn snapshot_workspace(
        &self,
        mut request: Request<SnapshotWorkspaceRequest>,
    ) -> Result<Response<SnapshotWorkspaceResponse>, Status> {
        #[cfg(any(test, feature = "testing"))]
        let _caller_gone = crate::testing::snapshot_caller(self.state.manager.scheduler());
        let agent = super::caller_of(&request)?;
        let slot = super::take_slot(&mut request);
        let request = request.into_inner();
        let manager = &self.state.manager;
        let record = manager
            .resolve_workspace(&request.repo, &request.workspace)
            .map_err(status)?;
        record_ids(record.repo_id, record.id);
        let workspace_id = record.id.as_hex();
        let state = Arc::clone(&self.state);
        let snapshot_agent = agent.clone();
        let description = request.description;
        let snapshot = super::with_slot(
            slot,
            async move {
                state
                    .manager
                    .snapshot(
                        record.id,
                        SnapshotKind::Explicit,
                        &description,
                        snapshot_agent,
                    )
                    .await
            },
            ManagerError::Task,
        )
        .await
        .map_err(status)?;
        let op_id = snapshot.op_id.to_string();
        let operation = written_operation(
            &self.state,
            record.repo_id,
            snapshot.changed.then_some(op_id.as_str()),
            Written {
                kind: OperationKind::Snapshot,
                snapshot: Some(SnapshotKind::Explicit),
                workspace: Some(&workspace_id),
                agent: agent.as_deref().unwrap_or(&record.owner),
            },
        )
        .await?;
        Ok(Response::new(SnapshotWorkspaceResponse {
            operation,
            changed: snapshot.changed,
            commit_id: snapshot.commit_id.to_string(),
            scan_ms: snapshot.scan_ms,
            started_on: snapshot
                .started_on
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
        }))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn renew_lease(
        &self,
        request: Request<RenewLeaseRequest>,
    ) -> Result<Response<RenewLeaseResponse>, Status> {
        let remote = super::remote_of(&request).cloned();
        let request = request.into_inner();
        let manager = &self.state.manager;
        let record = manager
            .resolve_workspace(&request.repo, &request.workspace)
            .map_err(status)?;
        record_ids(record.repo_id, record.id);
        crate::remote::rules::check_owned(remote.as_ref(), &record)?;
        let lease_id: LeaseId = request.lease_id.trim().parse().map_err(status)?;
        // A quiesce holds the database still (R1.18); its resume extends
        // every lease, so the holder loses nothing by waiting.
        self.state.quiesce.check().map_err(status)?;
        let renewed = manager
            .leases()
            .heartbeat(record.id, lease_id)
            .map_err(status)?;
        Ok(Response::new(RenewLeaseResponse {
            lease: self.lease_message(Some(&renewed), Timestamp::now()),
        }))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn move_workspace(
        &self,
        mut request: Request<MoveWorkspaceRequest>,
    ) -> Result<Response<MoveWorkspaceResponse>, Status> {
        #[cfg(any(test, feature = "testing"))]
        let _caller_gone = crate::testing::snapshot_caller(self.state.manager.scheduler());
        let arrived = std::time::Instant::now();
        let agent = super::caller_of(&request)?;
        let remote = super::remote_of(&request).cloned();
        let slot = super::take_slot(&mut request);
        let request = request.into_inner();
        let manager = &self.state.manager;
        let record = manager
            .resolve_workspace(&request.repo, &request.workspace)
            .map_err(status)?;
        record_ids(record.repo_id, record.id);
        crate::remote::rules::check_owned(remote.as_ref(), &record)?;
        let workspace_id = record.id.as_hex();
        let missing_stores = missing_stores(
            known("missing_stores", request.missing_stores).map_err(status)?,
            MissingStores::Fail,
        );
        let start = match request.target {
            Some(move_workspace_request::Target::Change(text)) => Start::Change(text),
            Some(move_workspace_request::Target::NewOn(text)) => Start::NewOn(text),
            None => Start::Default,
        };
        let checked_snapshot = if let Start::NewOn(revision) = &start {
            let target = super::reading::target(&self.state, &request.repo, &request.workspace)?;
            super::backpressure::new_on(
                &self.state,
                &target,
                revision,
                super::backpressure::Operation::Move,
                arrived,
                agent.clone(),
                slot.clone(),
            )
            .await?
        } else {
            None
        };
        let state = Arc::clone(&self.state);
        let move_agent = agent.clone();
        let moved = super::with_slot(
            slot,
            async move {
                state
                    .manager
                    .move_to(record.id, start, missing_stores, move_agent)
                    .await
            },
            ManagerError::Task,
        )
        .await
        .map_err(status)?;
        let (_, local_snapshot_count) = index::counts(&self.state.db, record.id).map_err(status)?;
        let operation = written_operation(
            &self.state,
            record.repo_id,
            moved.op_id.as_deref(),
            Written {
                kind: OperationKind::MoveWorkspace,
                snapshot: None,
                workspace: Some(&workspace_id),
                agent: agent.as_deref().unwrap_or(&record.owner),
            },
        )
        .await?;
        // The backpressure check snapshots the change the move leaves first
        // (R3.30); when that recorded it, the move has nothing left to
        // snapshot and reports the check's as its final one.
        let final_snapshot = match (&moved.final_op_id, checked_snapshot) {
            (Some(op), _) => {
                written_operation(
                    &self.state,
                    record.repo_id,
                    Some(op),
                    Written {
                        kind: OperationKind::Snapshot,
                        snapshot: Some(SnapshotKind::Move),
                        workspace: Some(&workspace_id),
                        agent: agent.as_deref().unwrap_or(&record.owner),
                    },
                )
                .await?
            }
            (None, checked) => checked,
        };
        Ok(Response::new(MoveWorkspaceResponse {
            workspace: Some(Workspace::from(WorkspaceView {
                record: &moved.record,
                lease: self.lease_message(moved.lease.as_ref(), Timestamp::now()),
                local_snapshot_count,
                stores: &moved.stores,
                watch_pending: manager.scheduler().watch_pending(moved.record.id),
                loaded: true,
            })),
            operation,
            final_snapshot,
            files_updated: moved.checkout.updated,
            files_added: moved.checkout.added,
            files_removed: moved.checkout.removed,
            tree_replaced: moved.tree_replaced,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo, workspace_id))]
    async fn get_build_environment(
        &self,
        request: Request<GetBuildEnvironmentRequest>,
    ) -> Result<Response<GetBuildEnvironmentResponse>, Status> {
        let remote = super::remote_of(&request).is_some();
        let request = request.into_inner();
        let limit = Arc::clone(&self.state.build);
        if remote {
            return Ok(Response::new(limit.remote_environment()));
        }
        let workspace = if request.workspace.trim().is_empty() {
            None
        } else {
            let manager = &self.state.manager;
            let record = manager
                .resolve_workspace(&request.repo, &request.workspace)
                .map_err(status)?;
            record_ids(record.repo_id, record.id);
            if record.state != WorkspaceState::Active {
                return Err(status(crate::db::DbError::NotFound {
                    what: "workspace",
                    id: record.id.as_hex(),
                }));
            }
            let spec = if let Some(spec) = limit.cached_spec(&record.base_tree_id) {
                spec
            } else {
                let handle = manager.handle(record.repo_id).map_err(status)?;
                // A read that failed is not remembered: the next asks again.
                match crate::workspace::base_reef_spec(&handle, &record).await {
                    Some(spec) => {
                        let spec = spec.unwrap_or_default().build;
                        limit.remember_spec(&record.base_tree_id, spec.clone());
                        spec
                    }
                    None => reef_lib::spec::BuildSpec::default(),
                }
            };
            Some((record.path, record.id, spec))
        };
        let response = tokio::task::spawn_blocking(move || match &workspace {
            Some((path, id, spec)) => limit.environment(Some((path, *id)), spec),
            None => limit.environment(None, &reef_lib::spec::BuildSpec::default()),
        })
        .await
        .map_err(|error| Status::internal(format!("the build environment task failed: {error}")))?;
        Ok(Response::new(response))
    }
}
