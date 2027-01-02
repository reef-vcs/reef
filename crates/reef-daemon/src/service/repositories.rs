//! `reef.api.v1.RepositoryService`: register, get, list, forget.

use std::path::PathBuf;
use std::sync::Arc;

use reef_api::v1::repository_service_server::RepositoryService;
use reef_api::v1::{
    ForgetRepositoryRequest, ForgetRepositoryResponse, GetRepositoryRequest, GetRepositoryResponse,
    ListRepositoriesRequest, ListRepositoriesResponse, RegisterRepositoryRequest,
    RegisterRepositoryResponse, ResetStorePositionRequest, ResetStorePositionResponse,
};
use reef_lib::jj::BackendKind;
use tonic::{Request, Response, Status};

use super::convert::{self, known};
use super::page::{PageRequest, oldest_first};
use crate::daemon::AppState;
use crate::error::status;
use crate::model::RepositoryRecord;

/// Serves `RepositoryService`.
#[derive(Debug)]
pub struct RepositoriesService {
    state: Arc<AppState>,
}

/// The object backend of a registered repository, read from its loaded
/// repository (ADR 0128 decision 12): never a stored column. A repository
/// whose thread is not open (its directory is gone or unreadable) falls back
/// to the copied `store/type`, read on the blocking pool through the safe
/// helper, so listing and forgetting it still work; `None` when that cannot
/// name a backend, never a guess.
pub(super) async fn backend_kind(
    state: &AppState,
    record: &RepositoryRecord,
) -> Option<BackendKind> {
    if let Some(handle) = state.repos.get(record.id) {
        return Some(handle.backend_kind());
    }
    let jj = record.jj_repo_path.clone();
    tokio::task::spawn_blocking(move || crate::repo::read_store_type(&jj))
        .await
        .ok()
        .flatten()
}

fn count(length: usize) -> u32 {
    u32::try_from(length).unwrap_or(u32::MAX)
}

impl RepositoriesService {
    /// A service over `state`.
    pub fn new(state: Arc<AppState>) -> RepositoriesService {
        RepositoriesService { state }
    }
}

#[tonic::async_trait]
impl RepositoryService for RepositoriesService {
    #[tracing::instrument(skip_all, fields(path = %request.get_ref().path, repo))]
    async fn register_repository(
        &self,
        request: Request<RegisterRepositoryRequest>,
    ) -> Result<Response<RegisterRepositoryResponse>, Status> {
        let agent = super::caller_of(&request)?;
        let request = request.into_inner();
        let if_not_jj = known("if_not_jj", request.if_not_jj).map_err(status)?;
        let registered = self
            .state
            .manager
            .register_repository(
                PathBuf::from(request.path),
                if_not_jj,
                request.take_in_git,
                agent,
            )
            .await
            .map_err(status)?;
        let record = &registered.record;
        tracing::Span::current().record("repo", tracing::field::display(record.id));
        let backend = backend_kind(self.state.as_ref(), record).await;
        Ok(Response::new(RegisterRepositoryResponse {
            repository: Some(convert::repository(record, backend)),
            already_registered: registered.already_registered,
            initialized_jj: registered.initialized_jj,
            imported_branches: count(registered.imported.branches),
            imported_tags: count(registered.imported.tags),
            imported_head: registered.imported.head,
            abandoned_commits: count(registered.imported.abandoned),
            unreadable_refs: registered.imported.unreadable,
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn get_repository(
        &self,
        request: Request<GetRepositoryRequest>,
    ) -> Result<Response<GetRepositoryResponse>, Status> {
        let record = self
            .state
            .manager
            .resolve_repo(&request.into_inner().repo)
            .map_err(status)?;
        tracing::Span::current().record("repo", tracing::field::display(record.id));
        let backend = backend_kind(self.state.as_ref(), &record).await;
        Ok(Response::new(GetRepositoryResponse {
            repository: Some(convert::repository(&record, backend)),
        }))
    }

    #[tracing::instrument(skip_all)]
    async fn list_repositories(
        &self,
        request: Request<ListRepositoriesRequest>,
    ) -> Result<Response<ListRepositoriesResponse>, Status> {
        let request = request.into_inner();
        let page = PageRequest::new(
            "/reef.api.v1.RepositoryService/ListRepositories",
            request.page_size,
            &request.page_token,
            &ListRepositoriesRequest::default(),
        )
        .map_err(status)?;
        let (records, next_page_token) = page
            .page(self.state.db.repositories().map_err(status)?, |record| {
                oldest_first(record.registered_at.0, &record.id.as_hex())
            });
        let mut repositories = Vec::with_capacity(records.len());
        for record in &records {
            let backend = backend_kind(self.state.as_ref(), record).await;
            repositories.push(convert::repository(record, backend));
        }
        Ok(Response::new(ListRepositoriesResponse {
            repositories,
            next_page_token,
            own_git: crate::git::Guards::uses_own_git(&self.state.config),
        }))
    }

    #[tracing::instrument(skip_all, fields(repo))]
    async fn forget_repository(
        &self,
        request: Request<ForgetRepositoryRequest>,
    ) -> Result<Response<ForgetRepositoryResponse>, Status> {
        let manager = &self.state.manager;
        let record = manager
            .resolve_repo(&request.into_inner().repo)
            .map_err(status)?;
        tracing::Span::current().record("repo", tracing::field::display(record.id));
        // Closed first: the directory holding it goes next.
        self.state.symbols.forget(record.id);
        self.state.history.forget(record.id);
        // No upload commits meanwhile: its row and file would outlive the
        // repository (R3.02).
        let backend = backend_kind(self.state.as_ref(), &record).await;
        let artifacts = self.state.artifacts.lock(record.id);
        let forgotten = manager
            .forget_repository_holding(record.id, Some(artifacts))
            .await
            .map_err(status)?;
        self.state.artifacts.forget(record.id);
        Ok(Response::new(ForgetRepositoryResponse {
            repository: Some(convert::repository(&forgotten, backend)),
        }))
    }

    #[tracing::instrument(skip_all)]
    async fn reset_store_position(
        &self,
        _request: Request<ResetStorePositionRequest>,
    ) -> Result<Response<ResetStorePositionResponse>, Status> {
        // R4.01 PR 1 brief, decision 4: the messages are fixed now, and the
        // RPC answers UNIMPLEMENTED until R4.03's PR 11 implements it.
        Err(crate::error::not_implemented(
            "/reef.api.v1.RepositoryService/ResetStorePosition",
        ))
    }
}
