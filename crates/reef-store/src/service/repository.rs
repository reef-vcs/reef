//! `RepositoryService` over [`Store`].

use std::sync::Arc;

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_api::store::v1::repository_service_server::RepositoryService;
use tonic::{Request, Response, Status};

use crate::store::Store;

pub(super) struct Repositories(pub(super) Arc<Store>);

/// The caller the auth layer put in the request.
fn caller<T>(request: &Request<T>) -> Result<Caller, Status> {
    request
        .extensions()
        .get::<Caller>()
        .cloned()
        .ok_or_else(|| Status::internal("the auth seam put no caller in the request"))
}

#[tonic::async_trait]
impl RepositoryService for Repositories {
    async fn get_store_info(
        &self,
        request: Request<v1::GetStoreInfoRequest>,
    ) -> Result<Response<v1::GetStoreInfoResponse>, Status> {
        let caller = caller(&request)?;
        self.0.store_info(&caller).await.map(Response::new)
    }

    async fn create_repository(
        &self,
        request: Request<v1::CreateRepositoryRequest>,
    ) -> Result<Response<v1::CreateRepositoryResponse>, Status> {
        let caller = caller(&request)?;
        self.0
            .create_repository(&caller, request.into_inner())
            .await
            .map(Response::new)
    }

    async fn get_repository(
        &self,
        request: Request<v1::GetRepositoryRequest>,
    ) -> Result<Response<v1::GetRepositoryResponse>, Status> {
        let caller = caller(&request)?;
        self.0
            .get_repository(&caller, request.into_inner())
            .await
            .map(Response::new)
    }
}
