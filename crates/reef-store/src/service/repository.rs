//! `RepositoryService` over [`Store`].

use std::sync::Arc;

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_api::store::v1::repository_service_server::RepositoryService;
use reef_store_core::errors::exhausted;
use reef_store_core::names::MAX_REPOSITORY_NAME_BYTES;
use tonic::{Request, Response, Status};

use crate::limits::{Permit, Slots};
use crate::metrics::Metrics;
use crate::store::{RETRY_AFTER_MS, Store};
use crate::streams::Streams;

/// What the services answer from.
#[derive(Clone)]
pub(crate) struct Served {
    pub(crate) store: Arc<Store>,
    /// The fetch streams open.
    pub(crate) streams: Arc<Streams>,
    /// The write calls each repository has in flight, by the name or id the
    /// call gives it.
    pub(crate) writes: Arc<Slots>,
    pub(crate) metrics: Arc<Metrics>,
}

impl Served {
    /// One of the places a repository has for write calls in flight, under its
    /// id, or under the name a creation gives it.
    pub(super) fn write_permit(&self, repository: &str) -> Result<Permit, Status> {
        self.writes.take(repository).ok_or_else(|| {
            self.metrics.refused("writes_per_repository", None);
            exhausted("writes_per_repository", RETRY_AFTER_MS)
        })
    }
}

/// The caller the auth layer put in the request.
pub(super) fn caller<T>(request: &Request<T>) -> Result<Caller, Status> {
    request
        .extensions()
        .get::<Caller>()
        .cloned()
        .ok_or_else(|| Status::internal("the auth seam put no caller in the request"))
}

#[tonic::async_trait]
impl RepositoryService for Served {
    async fn get_store_info(
        &self,
        request: Request<v1::GetStoreInfoRequest>,
    ) -> Result<Response<v1::GetStoreInfoResponse>, Status> {
        let caller = caller(&request)?;
        self.store.store_info(&caller).await.map(Response::new)
    }

    async fn create_repository(
        &self,
        request: Request<v1::CreateRepositoryRequest>,
    ) -> Result<Response<v1::CreateRepositoryResponse>, Status> {
        let caller = caller(&request)?;
        let name = &request.get_ref().name;
        // A longer one names no repository, and is refused for that below.
        let _write = if name.len() <= MAX_REPOSITORY_NAME_BYTES {
            Some(self.write_permit(name)?)
        } else {
            None
        };
        self.store
            .create_repository(&caller, request.into_inner())
            .await
            .map(Response::new)
    }

    async fn get_repository(
        &self,
        request: Request<v1::GetRepositoryRequest>,
    ) -> Result<Response<v1::GetRepositoryResponse>, Status> {
        let caller = caller(&request)?;
        self.store
            .get_repository(&caller, request.into_inner())
            .await
            .map(Response::new)
    }
}
