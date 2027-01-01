//! `ObjectService` over [`crate::Store`]. `ConfirmObjects` and the two
//! download streams are not served yet.

use reef_api::store::v1;
use reef_api::store::v1::object_service_server::ObjectService;
use tonic::codegen::BoxStream;
use tonic::{Request, Response, Status};

use super::repository::{Served, caller};

const CHECK_OBJECTS: &str = "/reef.store.v1.ObjectService/CheckObjects";
const PUT_OBJECTS: &str = "/reef.store.v1.ObjectService/PutObjects";
const CONFIRM_OBJECTS: &str = "/reef.store.v1.ObjectService/ConfirmObjects";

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
        _request: Request<v1::FetchObjectsRequest>,
    ) -> Result<Response<Self::FetchObjectsStream>, Status> {
        Err(Status::unimplemented(
            "this store does not serve FetchObjects yet",
        ))
    }

    type FetchCommitsStream = BoxStream<v1::FetchCommitsResponse>;

    async fn fetch_commits(
        &self,
        _request: Request<v1::FetchCommitsRequest>,
    ) -> Result<Response<Self::FetchCommitsStream>, Status> {
        Err(Status::unimplemented(
            "this store does not serve FetchCommits yet",
        ))
    }
}
