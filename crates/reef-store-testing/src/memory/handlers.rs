//! The five `reef.store.v1` services over [`Shared`].

use std::collections::BTreeMap;
use std::sync::Arc;

use reef_api::store::auth::{AuthError, Caller, Resource};
use reef_api::store::v1;
use reef_api::store::v1::{
    attestation_service_server::AttestationService, log_service_server::LogService,
    object_service_server::ObjectService, ref_service_server::RefService,
    repository_service_server::RepositoryService,
};
use reef_api::v1::Access;
use tonic::codegen::BoxStream;
use tonic::{Request, Response, Status};

use reef_store_core::errors::{invalid_argument, repository_not_found};
use reef_store_core::limits::{MAX_BATCH_BYTES, MAX_CHECK_IDS, MAX_OBJECT, MAX_PART};
use reef_store_core::repository::{
    Create, create_operation, decide_create, name_taken, validate_create,
};

use crate::memory::objects::{now_ms, ts};
use crate::memory::{Repo, Shared};

const GET_STORE_INFO: &str = "/reef.store.v1.RepositoryService/GetStoreInfo";
const CREATE_REPOSITORY: &str = "/reef.store.v1.RepositoryService/CreateRepository";
const GET_REPOSITORY: &str = "/reef.store.v1.RepositoryService/GetRepository";
const CHECK_OBJECTS: &str = "/reef.store.v1.ObjectService/CheckObjects";
const CONFIRM_OBJECTS: &str = "/reef.store.v1.ObjectService/ConfirmObjects";
const PUT_OBJECTS: &str = "/reef.store.v1.ObjectService/PutObjects";
const FETCH_OBJECTS: &str = "/reef.store.v1.ObjectService/FetchObjects";
const FETCH_COMMITS: &str = "/reef.store.v1.ObjectService/FetchCommits";
const LIST_REFS: &str = "/reef.store.v1.RefService/ListRefs";
const UPDATE_REFS: &str = "/reef.store.v1.RefService/UpdateRefs";
const LIST_STORE_OPERATIONS: &str = "/reef.store.v1.LogService/ListStoreOperations";
const SUBSCRIBE_STORE_OPERATIONS: &str = "/reef.store.v1.LogService/SubscribeStoreOperations";
const PUT_ATTESTATIONS: &str = "/reef.store.v1.AttestationService/PutAttestations";
const LIST_ATTESTATIONS: &str = "/reef.store.v1.AttestationService/ListAttestations";

/// The store's service implementation, shared by all five services.
#[derive(Clone)]
pub(crate) struct Store {
    pub(crate) shared: Arc<Shared>,
}

fn caller_of<T>(request: &Request<T>) -> Result<Caller, Status> {
    request
        .extensions()
        .get::<Caller>()
        .cloned()
        .ok_or_else(|| Status::internal("the auth seam put no caller in the request"))
}

/// Refuses a call on the store as a whole that the authorizer refuses.
fn on_store(shared: &Shared, caller: &Caller, method: &str) -> Result<(), Status> {
    shared
        .allow(caller, Resource::Store, method)
        .map_err(|error| error.status())
}

fn wire_repository(repo: &Repo, epoch: u64) -> v1::Repository {
    v1::Repository {
        id: repo.id.clone(),
        name: repo.name.clone(),
        object_format: repo.object_format,
        created_at: Some(ts(repo.created_at_ms)),
        head_sequence: repo.head_sequence,
        attestation_sequence: repo.attestation_sequence,
        epoch,
        default_bookmark: repo.default_bookmark.clone(),
    }
}

#[tonic::async_trait]
impl RepositoryService for Store {
    async fn get_store_info(
        &self,
        request: Request<v1::GetStoreInfoRequest>,
    ) -> Result<Response<v1::GetStoreInfoResponse>, Status> {
        let caller = caller_of(&request)?;
        on_store(&self.shared, &caller, GET_STORE_INFO)?;
        let data = self.shared.lock();
        Ok(Response::new(v1::GetStoreInfoResponse {
            store_revision: reef_api::STORE_REVISION,
            api_revision: reef_api::API_REVISION,
            object_formats: vec![1],
            max_object_bytes: u32::try_from(MAX_OBJECT).unwrap_or(u32::MAX),
            max_batch_bytes: u32::try_from(MAX_BATCH_BYTES).unwrap_or(u32::MAX),
            max_check_ids: u32::try_from(MAX_CHECK_IDS).unwrap_or(u32::MAX),
            version: format!("reef-store-testing {}", env!("CARGO_PKG_VERSION")),
            max_part_bytes: u32::try_from(MAX_PART).unwrap_or(u32::MAX),
            max_batch_entries: u32::try_from(self.shared.max_batch_entries).unwrap_or(u32::MAX),
            epoch: data.epoch,
            signing_public_key: self.shared.signing.public_key().spki().to_vec(),
            signing_key_id: self.shared.signing.public_key().id().to_string(),
        }))
    }

    async fn create_repository(
        &self,
        request: Request<v1::CreateRepositoryRequest>,
    ) -> Result<Response<v1::CreateRepositoryResponse>, Status> {
        let caller = caller_of(&request)?;
        on_store(&self.shared, &caller, CREATE_REPOSITORY)?;
        let request = request.into_inner();
        validate_create(&request)?;
        let mut data = self.shared.lock();
        let existing = data.repos.values().find(|repo| repo.name == request.name);
        if let Some(existing) = existing {
            // Before the format is judged, which would answer for a
            // repository the caller may not know of.
            self.shared
                .grant(&caller, &existing.id, Access::Read, CREATE_REPOSITORY)
                .map_err(|error| match error {
                    AuthError::Hidden => name_taken(&request.name),
                    error => error.status(),
                })?;
        }
        let found = existing.map(|repo| repo.object_format);
        if decide_create(found, &request)? == Create::Existing
            && let Some(existing) = existing
        {
            return Ok(Response::new(v1::CreateRepositoryResponse {
                repository: Some(wire_repository(existing, data.epoch)),
                operation: None,
                already_existed: true,
            }));
        }
        let now = now_ms(data.clock_offset);
        let id = format!("{:016x}", data.next_repo);
        data.next_repo += 1;
        let (operation, chain) = create_operation(&id, ts(now), &caller);
        let repo = Repo {
            id: id.clone(),
            name: request.name,
            object_format: 1,
            created_at_ms: now,
            default_bookmark: request.default_bookmark,
            head_sequence: 1,
            attestation_sequence: 0,
            operations: vec![operation.clone()],
            chain,
            ..Repo::default()
        };
        let response = v1::CreateRepositoryResponse {
            repository: Some(wire_repository(&repo, data.epoch)),
            operation: Some(operation),
            already_existed: false,
        };
        data.repos.insert(id, repo);
        drop(data);
        self.shared.bump();
        Ok(Response::new(response))
    }

    async fn get_repository(
        &self,
        request: Request<v1::GetRepositoryRequest>,
    ) -> Result<Response<v1::GetRepositoryResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let granted =
            self.shared
                .repository(&data, &caller, &request.repository, GET_REPOSITORY)?;
        let Some(repo) = data.repos.get(granted.id()) else {
            return Err(repository_not_found(&request.repository));
        };
        Ok(Response::new(v1::GetRepositoryResponse {
            repository: Some(wire_repository(repo, data.epoch)),
        }))
    }
}

#[tonic::async_trait]
impl ObjectService for Store {
    async fn check_objects(
        &self,
        request: Request<v1::CheckObjectsRequest>,
    ) -> Result<Response<v1::CheckObjectsResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted = self.shared.repository(
            &self.shared.lock(),
            &caller,
            &request.repository,
            CHECK_OBJECTS,
        )?;
        let response = crate::memory::objects::check_objects(&self.shared, &granted, request)?;
        Ok(Response::new(response))
    }

    async fn confirm_objects(
        &self,
        request: Request<v1::ConfirmObjectsRequest>,
    ) -> Result<Response<v1::ConfirmObjectsResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted = self.shared.repository(
            &self.shared.lock(),
            &caller,
            &request.repository,
            CONFIRM_OBJECTS,
        )?;
        let response = crate::memory::objects::confirm_objects(&self.shared, &granted, request)?;
        Ok(Response::new(response))
    }

    async fn put_objects(
        &self,
        request: Request<v1::PutObjectsRequest>,
    ) -> Result<Response<v1::PutObjectsResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted = self.shared.repository(
            &self.shared.lock(),
            &caller,
            &request.repository,
            PUT_OBJECTS,
        )?;
        let entries = request.objects.len() + request.parts.len();
        if entries > self.shared.max_batch_entries {
            return Err(invalid_argument(
                reef_api::error::BATCH_TOO_LARGE,
                format!(
                    "PutObjects names {entries} entries; at most {}",
                    self.shared.max_batch_entries
                ),
                BTreeMap::new(),
            ));
        }
        let response =
            crate::memory::objects::put_objects(&self.shared, &granted, &caller, request)?;
        Ok(Response::new(response))
    }

    type FetchObjectsStream = BoxStream<v1::FetchObjectsResponse>;

    async fn fetch_objects(
        &self,
        request: Request<v1::FetchObjectsRequest>,
    ) -> Result<Response<Self::FetchObjectsStream>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted = self.shared.repository(
            &self.shared.lock(),
            &caller,
            &request.repository,
            FETCH_OBJECTS,
        )?;
        let place = crate::memory::fetch::open(&self.shared, &caller)?;
        let stream = crate::memory::fetch::fetch_objects(&self.shared, &granted, request)?;
        Ok(Response::new(crate::memory::fetch::held(stream, place)))
    }

    type FetchCommitsStream = BoxStream<v1::FetchCommitsResponse>;

    async fn fetch_commits(
        &self,
        request: Request<v1::FetchCommitsRequest>,
    ) -> Result<Response<Self::FetchCommitsStream>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted = self.shared.repository(
            &self.shared.lock(),
            &caller,
            &request.repository,
            FETCH_COMMITS,
        )?;
        let place = crate::memory::fetch::open(&self.shared, &caller)?;
        let stream = crate::memory::fetch::fetch_commits(&self.shared, &granted, request)?;
        Ok(Response::new(crate::memory::fetch::held(stream, place)))
    }
}

#[tonic::async_trait]
impl RefService for Store {
    async fn list_refs(
        &self,
        request: Request<v1::ListRefsRequest>,
    ) -> Result<Response<v1::ListRefsResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted =
            self.shared
                .repository(&self.shared.lock(), &caller, &request.repository, LIST_REFS)?;
        let response = crate::memory::refs::list_refs(&self.shared, &granted, request)?;
        Ok(Response::new(response))
    }

    async fn update_refs(
        &self,
        request: Request<v1::UpdateRefsRequest>,
    ) -> Result<Response<v1::UpdateRefsResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted = self.shared.repository(
            &self.shared.lock(),
            &caller,
            &request.repository,
            UPDATE_REFS,
        )?;
        let response = crate::memory::refs::update_refs(&self.shared, &granted, &caller, request)?;
        Ok(Response::new(response))
    }
}

#[tonic::async_trait]
impl LogService for Store {
    async fn list_store_operations(
        &self,
        request: Request<v1::ListStoreOperationsRequest>,
    ) -> Result<Response<v1::ListStoreOperationsResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted = self.shared.repository(
            &self.shared.lock(),
            &caller,
            &request.repository,
            LIST_STORE_OPERATIONS,
        )?;
        let response = crate::memory::log::list_store_operations(&self.shared, &granted, request)?;
        Ok(Response::new(response))
    }

    type SubscribeStoreOperationsStream = BoxStream<v1::SubscribeStoreOperationsResponse>;

    async fn subscribe_store_operations(
        &self,
        request: Request<v1::SubscribeStoreOperationsRequest>,
    ) -> Result<Response<Self::SubscribeStoreOperationsStream>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted = self.shared.repository(
            &self.shared.lock(),
            &caller,
            &request.repository,
            SUBSCRIBE_STORE_OPERATIONS,
        )?;
        let stream = crate::memory::log::subscribe_store_operations(
            Arc::clone(&self.shared),
            &granted,
            request,
        )?;
        Ok(Response::new(stream))
    }
}

#[tonic::async_trait]
impl AttestationService for Store {
    async fn put_attestations(
        &self,
        request: Request<v1::PutAttestationsRequest>,
    ) -> Result<Response<v1::PutAttestationsResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted = self.shared.repository(
            &self.shared.lock(),
            &caller,
            &request.repository,
            PUT_ATTESTATIONS,
        )?;
        let response = crate::memory::attest::put_attestations(&self.shared, &granted, request)?;
        Ok(Response::new(response))
    }

    async fn list_attestations(
        &self,
        request: Request<v1::ListAttestationsRequest>,
    ) -> Result<Response<v1::ListAttestationsResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let granted = self.shared.repository(
            &self.shared.lock(),
            &caller,
            &request.repository,
            LIST_ATTESTATIONS,
        )?;
        let response = crate::memory::attest::list_attestations(&self.shared, &granted, request)?;
        Ok(Response::new(response))
    }
}
