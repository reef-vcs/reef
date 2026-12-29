//! The five `reef.store.v1` services over [`Shared`].

use std::collections::BTreeMap;
use std::sync::Arc;

use reef_api::store::auth::Caller;
use reef_api::store::v1;
use reef_api::store::v1::{
    attestation_service_server::AttestationService, log_service_server::LogService,
    object_service_server::ObjectService, ref_service_server::RefService,
    repository_service_server::RepositoryService,
};
use tonic::codegen::BoxStream;
use tonic::{Request, Response, Status};

use reef_store_core::errors::{failure, invalid_argument};
use reef_store_core::limits::{MAX_BATCH_BYTES, MAX_CHECK_IDS, MAX_OBJECT, MAX_PART};
use reef_store_core::log::{CHAIN_START, op_chain};
use reef_store_core::names::{hex_of, is_bookmark_ref, is_repository_name};

use crate::memory::objects::{now_ms, ts};
use crate::memory::{Repo, Shared, resolved_repo};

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
        let _caller = caller_of(&request)?;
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
        let request = request.into_inner();
        if !is_repository_name(&request.name) {
            return Err(invalid_argument(
                "",
                "name is not one to four [a-z0-9][a-z0-9._-]{0,62} segments joined by /",
                BTreeMap::new(),
            ));
        }
        if !request.default_bookmark.is_empty() && !is_bookmark_ref(&request.default_bookmark) {
            return Err(invalid_argument(
                "",
                "default_bookmark is not a bookmark name",
                BTreeMap::new(),
            ));
        }
        let mut data = self.shared.lock();
        if let Some(existing) = data
            .repos
            .values()
            .find(|repo| repo.name == request.name)
            .cloned()
        {
            if existing.object_format == request.object_format {
                let response = v1::CreateRepositoryResponse {
                    repository: Some(wire_repository(&existing, data.epoch)),
                    operation: None,
                    already_existed: true,
                };
                return Ok(Response::new(response));
            }
            return Err(failure(
                tonic::Code::AlreadyExists,
                reef_api::v1::ErrorKind::AlreadyExists,
                reef_api::error::REPOSITORY_EXISTS,
                format!(
                    "repository {} already exists with object format {}",
                    request.name, existing.object_format
                ),
                BTreeMap::from([("name".to_owned(), request.name.clone())]),
            ));
        }
        if request.object_format != 1 {
            return Err(failure(
                tonic::Code::Unimplemented,
                reef_api::v1::ErrorKind::Unsupported,
                reef_api::error::FORMAT_UNSUPPORTED,
                format!("object format {} is not supported", request.object_format),
                BTreeMap::from([(
                    "object_format".to_owned(),
                    request.object_format.to_string(),
                )]),
            ));
        }
        let now = now_ms(data.clock_offset);
        let id = format!("{:016x}", data.next_repo);
        data.next_repo += 1;
        let mut operation = v1::StoreOperation {
            id: String::new(),
            repository_id: id.clone(),
            sequence: 1,
            kind: v1::StoreOperationKind::Repository.into(),
            recorded_at: Some(ts(now)),
            description: String::new(),
            identity_id: String::new(),
            token_id: caller.token_id,
            agent: String::new(),
            ref_changes: Vec::new(),
            attributes: BTreeMap::new(),
        };
        let chain = op_chain(&CHAIN_START, &operation);
        operation.id = hex_of(&chain);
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
        let _caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let repo_id = resolved_repo(&data, &request.repository)?;
        let repo = &data.repos[&repo_id];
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
        let _caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let repo_id = resolved_repo(&data, &request.repository)?;
        drop(data);
        let response = crate::memory::objects::check_objects(&self.shared, &repo_id, request)?;
        Ok(Response::new(response))
    }

    async fn put_objects(
        &self,
        request: Request<v1::PutObjectsRequest>,
    ) -> Result<Response<v1::PutObjectsResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let repo_id = resolved_repo(&data, &request.repository)?;
        drop(data);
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
            crate::memory::objects::put_objects(&self.shared, &repo_id, &caller, request)?;
        Ok(Response::new(response))
    }

    type FetchObjectsStream = BoxStream<v1::FetchObjectsResponse>;

    async fn fetch_objects(
        &self,
        request: Request<v1::FetchObjectsRequest>,
    ) -> Result<Response<Self::FetchObjectsStream>, Status> {
        let _caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let repo_id = resolved_repo(&data, &request.repository)?;
        drop(data);
        let stream = crate::memory::fetch::fetch_objects(&self.shared, &repo_id, request)?;
        Ok(Response::new(stream))
    }

    type FetchCommitsStream = BoxStream<v1::FetchCommitsResponse>;

    async fn fetch_commits(
        &self,
        request: Request<v1::FetchCommitsRequest>,
    ) -> Result<Response<Self::FetchCommitsStream>, Status> {
        let _caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let repo_id = resolved_repo(&data, &request.repository)?;
        drop(data);
        let stream = crate::memory::fetch::fetch_commits(&self.shared, &repo_id, request)?;
        Ok(Response::new(stream))
    }
}

#[tonic::async_trait]
impl RefService for Store {
    async fn list_refs(
        &self,
        request: Request<v1::ListRefsRequest>,
    ) -> Result<Response<v1::ListRefsResponse>, Status> {
        let _caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let _ = resolved_repo(&data, &request.repository)?;
        drop(data);
        let response = crate::memory::refs::list_refs(&self.shared, request)?;
        Ok(Response::new(response))
    }

    async fn update_refs(
        &self,
        request: Request<v1::UpdateRefsRequest>,
    ) -> Result<Response<v1::UpdateRefsResponse>, Status> {
        let caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let _ = resolved_repo(&data, &request.repository)?;
        drop(data);
        let response = crate::memory::refs::update_refs(&self.shared, &caller, request)?;
        Ok(Response::new(response))
    }
}

#[tonic::async_trait]
impl LogService for Store {
    async fn list_store_operations(
        &self,
        request: Request<v1::ListStoreOperationsRequest>,
    ) -> Result<Response<v1::ListStoreOperationsResponse>, Status> {
        let _caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let _ = resolved_repo(&data, &request.repository)?;
        drop(data);
        let response = crate::memory::log::list_store_operations(&self.shared, request)?;
        Ok(Response::new(response))
    }

    type SubscribeStoreOperationsStream = BoxStream<v1::SubscribeStoreOperationsResponse>;

    async fn subscribe_store_operations(
        &self,
        request: Request<v1::SubscribeStoreOperationsRequest>,
    ) -> Result<Response<Self::SubscribeStoreOperationsStream>, Status> {
        let _caller = caller_of(&request)?;
        let request = request.into_inner();
        let stream =
            crate::memory::log::subscribe_store_operations(Arc::clone(&self.shared), request)?;
        Ok(Response::new(stream))
    }
}

#[tonic::async_trait]
impl AttestationService for Store {
    async fn put_attestations(
        &self,
        request: Request<v1::PutAttestationsRequest>,
    ) -> Result<Response<v1::PutAttestationsResponse>, Status> {
        let _caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let _ = resolved_repo(&data, &request.repository)?;
        drop(data);
        let response = crate::memory::attest::put_attestations(&self.shared, request)?;
        Ok(Response::new(response))
    }

    async fn list_attestations(
        &self,
        request: Request<v1::ListAttestationsRequest>,
    ) -> Result<Response<v1::ListAttestationsResponse>, Status> {
        let _caller = caller_of(&request)?;
        let request = request.into_inner();
        let data = self.shared.lock();
        let _ = resolved_repo(&data, &request.repository)?;
        drop(data);
        let response = crate::memory::attest::list_attestations(&self.shared, request)?;
        Ok(Response::new(response))
    }
}
