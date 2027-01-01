//! `ObjectService` over [`crate::Store`]. `ConfirmObjects` is not served yet.

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_api::store::v1::object_service_server::ObjectService;
use reef_store_core::errors::unavailable_cause;
use reef_store_core::fetch::{validate_fetch_commits, validate_fetch_objects};
use reef_store_core::names::RepoId;
use tonic::codegen::BoxStream;
use tonic::{Request, Response, Status};

use super::repository::{Served, caller};
use crate::limits::Peer;
use crate::store::RETRY_AFTER_MS;

const CHECK_OBJECTS: &str = "/reef.store.v1.ObjectService/CheckObjects";
const PUT_OBJECTS: &str = "/reef.store.v1.ObjectService/PutObjects";
const CONFIRM_OBJECTS: &str = "/reef.store.v1.ObjectService/ConfirmObjects";
const FETCH_OBJECTS: &str = "/reef.store.v1.ObjectService/FetchObjects";
const FETCH_COMMITS: &str = "/reef.store.v1.ObjectService/FetchCommits";

impl Served {
    /// The repository `reference` names, for a fetch by `caller`, with its id
    /// put in `reference`. A replica that does not own the bucket answers too:
    /// what it holds under an id is that object.
    async fn readable(
        &self,
        caller: &Caller,
        reference: &mut String,
        method: &str,
    ) -> Result<RepoId, Status> {
        let replica = &self.store.replica;
        let granted = replica.repository(caller, reference, method).await?;
        let repository = granted.repository();
        if repository.blocked {
            return Err(unavailable_cause("repository_blocked", RETRY_AFTER_MS));
        }
        *reference = repository.id.to_string();
        Ok(repository.id)
    }
}

#[tonic::async_trait]
impl ObjectService for Served {
    async fn check_objects(
        &self,
        request: Request<v1::CheckObjectsRequest>,
    ) -> Result<Response<v1::CheckObjectsResponse>, Status> {
        let caller = caller(&request)?;
        let replica = &self.store.replica;
        let request = request.into_inner();
        let granted = replica
            .repository(&caller, &request.repository, CHECK_OBJECTS)
            .await?;
        let _write = self.write_permit(&granted.repository().id.to_string())?;
        replica
            .check_objects(&granted, request)
            .await
            .map(Response::new)
    }

    async fn put_objects(
        &self,
        request: Request<v1::PutObjectsRequest>,
    ) -> Result<Response<v1::PutObjectsResponse>, Status> {
        let caller = caller(&request)?;
        let replica = &self.store.replica;
        let request = request.into_inner();
        let granted = replica
            .repository(&caller, &request.repository, PUT_OBJECTS)
            .await?;
        let _write = self.write_permit(&granted.repository().id.to_string())?;
        replica
            .put_objects(&caller, &granted, request)
            .await
            .map(Response::new)
    }

    async fn confirm_objects(
        &self,
        request: Request<v1::ConfirmObjectsRequest>,
    ) -> Result<Response<v1::ConfirmObjectsResponse>, Status> {
        let caller = caller(&request)?;
        // Who may not read the repository learns that, not what is served.
        self.store
            .replica
            .repository(&caller, &request.into_inner().repository, CONFIRM_OBJECTS)
            .await?;
        Err(Status::unimplemented(
            "this store does not serve ConfirmObjects yet",
        ))
    }

    type FetchObjectsStream = BoxStream<v1::FetchObjectsResponse>;

    async fn fetch_objects(
        &self,
        request: Request<v1::FetchObjectsRequest>,
    ) -> Result<Response<Self::FetchObjectsStream>, Status> {
        let caller = caller(&request)?;
        let peer = request.extensions().get::<Peer>().cloned();
        let mut request = request.into_inner();
        let repository = self
            .readable(&caller, &mut request.repository, FETCH_OBJECTS)
            .await?;
        let valid = validate_fetch_objects(&request)?;
        let opened = self.streams.open(caller, repository, FETCH_OBJECTS, peer)?;
        Ok(Response::new(
            self.store.replica.fetch_objects(opened, valid),
        ))
    }

    type FetchCommitsStream = BoxStream<v1::FetchCommitsResponse>;

    async fn fetch_commits(
        &self,
        request: Request<v1::FetchCommitsRequest>,
    ) -> Result<Response<Self::FetchCommitsStream>, Status> {
        let caller = caller(&request)?;
        let peer = request.extensions().get::<Peer>().cloned();
        let mut request = request.into_inner();
        let repository = self
            .readable(&caller, &mut request.repository, FETCH_COMMITS)
            .await?;
        let valid = validate_fetch_commits(&request)?;
        let opened = self.streams.open(caller, repository, FETCH_COMMITS, peer)?;
        Ok(Response::new(
            self.store.replica.fetch_commits(opened, valid),
        ))
    }
}
