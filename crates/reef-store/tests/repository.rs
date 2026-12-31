//! `RepositoryService`'s three calls against [`Store`] itself.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers outside #[test] fns: a panic is the failure report, and a skip is said on stdout"
)]

mod support;

use reef_api::store::auth::{Caller, Scope};
use reef_api::store::v1;
use reef_evidence::KeyId;
use reef_store::{Seams, Server, Store};
use reef_store_testing::conformance::{Repositories, repository_references};
use support::TestServices;
use support::client;
use support::store::{TestStore, caller, create_request};

fn reason(status: &tonic::Status) -> String {
    reef_api::error::detail(status).expect("a detail").reason
}

#[tokio::test(flavor = "multi_thread")]
async fn create_repository_is_idempotent_by_name() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let owner = store.owner().await;
    let first = owner
        .create_repository(&caller(), create_request("team/a"))
        .await
        .unwrap();
    assert!(!first.already_existed);
    let repository = first.repository.clone().unwrap();
    assert_eq!(repository.head_sequence, 1);
    assert_eq!(repository.attestation_sequence, 0);
    assert_eq!(repository.epoch, 1);
    assert_eq!(repository.default_bookmark, "main");
    let operation = first.operation.unwrap();
    assert_eq!(operation.sequence, 1);
    assert_eq!(operation.repository_id, repository.id);
    assert_eq!(operation.token_id, caller().token_id);
    assert_eq!(operation.kind(), v1::StoreOperationKind::Repository);

    let again = owner
        .create_repository(&caller(), create_request("team/a"))
        .await
        .unwrap();
    assert!(again.already_existed);
    assert_eq!(again.operation, None);
    assert_eq!(again.repository, first.repository);

    for reference in ["team/a", repository.id.as_str()] {
        let found = owner
            .get_repository(
                &caller(),
                v1::GetRepositoryRequest {
                    repository: reference.to_owned(),
                },
            )
            .await
            .unwrap();
        assert_eq!(found.repository, first.repository, "{reference}");
    }
    let missing = owner
        .get_repository(
            &caller(),
            v1::GetRepositoryRequest {
                repository: "team/b".to_owned(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(reason(&missing), reef_api::error::REPOSITORY_NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_format_is_repository_exists() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let owner = store.owner().await;
    let other_format = |name: &str| v1::CreateRepositoryRequest {
        object_format: 2,
        ..create_request(name)
    };
    let unsupported = owner
        .create_repository(&caller(), other_format("a"))
        .await
        .unwrap_err();
    assert_eq!(reason(&unsupported), reef_api::error::FORMAT_UNSUPPORTED);
    owner
        .create_repository(&caller(), create_request("a"))
        .await
        .unwrap();
    let exists = owner
        .create_repository(&caller(), other_format("a"))
        .await
        .unwrap_err();
    assert_eq!(reason(&exists), reef_api::error::REPOSITORY_EXISTS);
    let invalid = owner
        .create_repository(&caller(), create_request("Not A Name"))
        .await
        .unwrap_err();
    assert_eq!(invalid.code(), tonic::Code::InvalidArgument);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_store_info_reports_the_limits_and_key() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let replica = store.replica().await;
    let info = replica.store_info(&caller()).await.unwrap();
    assert_eq!(info.store_revision, reef_api::STORE_REVISION);
    assert_eq!(info.api_revision, reef_api::API_REVISION);
    assert_eq!(info.object_formats, [1]);
    assert_eq!(info.max_object_bytes, 16 * 1024 * 1024);
    assert_eq!(info.max_batch_bytes, 3 * 1024 * 1024);
    assert_eq!(info.max_part_bytes, 1024 * 1024);
    assert_eq!(info.max_check_ids, 10_000);
    assert_eq!(info.max_batch_entries, 4096);
    assert_eq!(info.epoch, 1);
    assert_eq!(
        info.signing_key_id,
        KeyId::of(&info.signing_public_key).to_string()
    );
}

/// `Store`'s own handlers, for the case `MemoryStore` runs over gRPC.
struct Direct<'a>(&'a Store);

#[tonic::async_trait]
impl Repositories for Direct<'_> {
    async fn create(&self, name: &str) -> Result<v1::CreateRepositoryResponse, tonic::Status> {
        self.0
            .create_repository(&caller(), create_request(name))
            .await
    }

    async fn get(&self, reference: &str) -> Result<v1::GetRepositoryResponse, tonic::Status> {
        self.0
            .get_repository(
                &caller(),
                v1::GetRepositoryRequest {
                    repository: reference.to_owned(),
                },
            )
            .await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_repository_reads_an_id_then_a_name() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let owner = store.owner().await;
    repository_references(&Direct(&owner), "0123456789abcdef")
        .await
        .unwrap();
}

/// A store serves no `reef.api.v1` method yet, and says of a declared one that
/// it is not implemented. The protocol's other services are not registered.
#[tokio::test(flavor = "multi_thread")]
async fn a_declared_v1_method_is_not_implemented() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let token = client::token(&store.config, Scope::Admin).await;
    let server = Server::start(&store.config, Seams::default())
        .await
        .unwrap();
    let channel = client::connect(server.api_addr(), &server.pin())
        .await
        .unwrap();

    let declared = reef_api::methods().next().expect("a v1 method");
    let refused = client::call(&channel, &token, declared).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::Unimplemented, "{declared}");
    assert_eq!(reason(&refused), reef_api::error::NOT_IMPLEMENTED);

    let later = "/reef.store.v1.ObjectService/CheckObjects";
    let refused = client::call(&channel, &token, later).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::Unimplemented);
    server.shutdown().await;
}

/// `CreateRepository` is an administrator's: the store's own authorizer, asked
/// by the call itself, refuses a `write` token and makes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_token_cannot_create_a_repository() {
    let Some(services) = TestServices::from_env() else {
        return;
    };
    let store = TestStore::start(&services).await;
    let owner = store.owner().await;
    let writer = Caller {
        scope: Scope::Write,
        ..caller()
    };

    let refused = owner
        .create_repository(&writer, create_request("a"))
        .await
        .unwrap_err();

    assert_eq!(refused.code(), tonic::Code::PermissionDenied);
    let detail = reef_api::error::detail(&refused).unwrap();
    assert_eq!(detail.metadata["scope"], "write");
    assert_eq!(detail.metadata["access"], "admin");
    let made = store
        .sql()
        .await
        .query_one("SELECT count(*) FROM repositories", &[])
        .await
        .unwrap();
    assert_eq!(made.get::<_, i64>(0), 0);
}
