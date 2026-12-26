//! The `reef.api.v1` surface (R2.01, tests 8 to 13): every declared RPC is
//! implemented (R2.10), unknown methods and 0.1 clients are named, lists
//! page, and writes return the operation they recorded.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::io;
use std::path::Path;
use std::time::Duration;

use hyper_util::rt::TokioIo;
use prost::Message as _;
use reef_api::v1::presence_service_client::PresenceServiceClient;
use reef_api::v1::push_service_client::PushServiceClient;
use reef_api::v1::{
    self, CreateWorkspaceRequest, ErrorKind, GetDaemonStatusRequest, IfNotJj,
    ListRepositoriesRequest, ListStoresRequest, ListWorkspacesRequest, MoveWorkspaceRequest,
    OperationKind, SnapshotKind, move_workspace_request,
};
use reef_daemon::client::ClientError;
use reef_daemon::testing::{
    TestDaemon, init_synthetic_repo, no_automatic_snapshots, test_settings,
};
use reef_lib::jj::Repo;
use reef_testing::synth::Preset;
use tokio::net::UnixStream;
use tonic::Code;
use tonic::transport::{Channel, Endpoint, Uri};

async fn channel(socket: &Path) -> Channel {
    let path = socket.to_owned();
    Endpoint::from_static("http://[::]:0")
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let path = path.clone();
            async move { Ok::<_, io::Error>(TokioIo::new(UnixStream::connect(path).await?)) }
        }))
        .await
        .unwrap()
}

/// Asserts `status` is not a declared RPC's `NOT_IMPLEMENTED`.
fn assert_implemented(status: &tonic::Status, method: &str) {
    assert_ne!(status.code(), Code::Unimplemented, "{method}: {status:?}");
    let reason = reef_api::error::detail(status).map(|detail| detail.reason);
    assert_ne!(
        reason.as_deref(),
        Some(reef_api::error::NOT_IMPLEMENTED),
        "{method}"
    );
}

// 8, and R2.10's test 18: the presence RPCs were the last declared ones.
#[tokio::test(flavor = "multi_thread")]
async fn every_declared_rpc_is_implemented() {
    let daemon = TestDaemon::start().await;
    let channel = channel(daemon.handle.socket_path()).await;
    let mut presence = PresenceServiceClient::new(channel.clone());
    let status = presence
        .report_presence(v1::ReportPresenceRequest::default())
        .await
        .unwrap_err();
    assert_implemented(&status, "ReportPresence");
    assert_eq!(
        reef_api::error::detail(&status).unwrap().reason,
        reef_api::error::INVALID_AGENT
    );
    // R3.40 44: push is a paired device's own, and the socket is no device.
    let mut push = PushServiceClient::new(channel.clone());
    let answer = push
        .get_push_status(v1::GetPushStatusRequest::default())
        .await
        .unwrap()
        .into_inner();
    assert!(!answer.available, "no key reaches the socket");
    let status = push
        .subscribe_push(v1::SubscribePushRequest::default())
        .await
        .unwrap_err();
    assert_implemented(&status, "SubscribePush");
    assert_eq!(
        reef_api::error::detail(&status).unwrap().reason,
        reef_api::error::DEVICE_REQUIRED
    );
    let status = presence
        .clear_presence(v1::ClearPresenceRequest::default())
        .await
        .unwrap_err();
    assert_implemented(&status, "ClearPresence");
    assert_eq!(
        reef_api::error::detail(&status).unwrap().reason,
        reef_api::error::INVALID_PRESENCE_ID
    );
    let mut stream = presence
        .subscribe_presence(v1::SubscribePresenceRequest::default())
        .await
        .unwrap()
        .into_inner();
    let first = stream.message().await.unwrap().unwrap();
    assert!(first.synced);
    drop(stream);
    // The client does not take a declared RPC of its own version for a
    // version mismatch.
    let revision = daemon
        .client
        .daemon_status(true)
        .await
        .map(|status| status.api_revision)
        .unwrap();
    assert_eq!(revision, reef_api::API_REVISION);
    daemon.stop().await;
}

/// A call of `path` that the server routes by path alone.
async fn raw_call(channel: &Channel, path: &'static str) -> tonic::Status {
    let mut grpc = tonic::client::Grpc::new(channel.clone());
    grpc.ready().await.unwrap();
    let codec =
        tonic_prost::ProstCodec::<GetDaemonStatusRequest, GetDaemonStatusRequest>::default();
    grpc.unary(
        tonic::Request::new(GetDaemonStatusRequest::default()),
        path.parse().unwrap(),
        codec,
    )
    .await
    .unwrap_err()
}

// 9
#[tokio::test(flavor = "multi_thread")]
async fn unknown_method_is_named() {
    let daemon = TestDaemon::start().await;
    let channel = channel(daemon.handle.socket_path()).await;
    for path in [
        "/reef.api.v1.WorkspaceService/Nope",
        "/reef.api.v9.Nothing/Nope",
    ] {
        let status = raw_call(&channel, path).await;
        assert_eq!(status.code(), Code::Unimplemented, "{path}");
        assert!(!status.message().is_empty(), "{path}");
        let detail = reef_api::error::detail(&status).unwrap();
        assert_eq!(detail.kind(), ErrorKind::Unsupported);
        assert_eq!(detail.reason, reef_api::error::UNKNOWN_METHOD);
        assert_eq!(detail.metadata["method"], path);
        assert_eq!(detail.metadata["daemon_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            detail.metadata["api_revision"],
            reef_api::API_REVISION.to_string()
        );
    }
    daemon.stop().await;
}

// 10
#[tokio::test(flavor = "multi_thread")]
async fn v0_client_is_told_to_upgrade() {
    let daemon = TestDaemon::start().await;
    let channel = channel(daemon.handle.socket_path()).await;
    let status = raw_call(&channel, "/reef.daemon.v0.Workspaces/List").await;
    assert_eq!(status.code(), Code::FailedPrecondition);
    // As 0.1.0 decodes it: the raw detail, not a google.rpc.Status.
    let detail = reef_api::v0::ErrorDetail::decode(status.details()).unwrap();
    assert_eq!(detail.kind, "Conflict");
    let chain = detail.chain.join(": ");
    assert!(
        chain.contains("API v1") && chain.contains("API v0"),
        "{chain}"
    );
    assert!(detail.hint.starts_with("Upgrade reef"), "{}", detail.hint);

    let mut v0 = reef_api::v0::daemon_client::DaemonClient::new(channel);
    let answer = v0
        .status(reef_api::v0::StatusRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(answer.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(answer.pid, std::process::id());
    daemon.stop().await;
}

fn create_request(repo: &str, owner: &str) -> CreateWorkspaceRequest {
    CreateWorkspaceRequest {
        repo: repo.to_owned(),
        owner: owner.to_owned(),
        ..CreateWorkspaceRequest::default()
    }
}

fn reason(error: &ClientError) -> (Code, String) {
    match error {
        ClientError::Rpc { status, reason, .. } => (status.code(), reason.clone()),
        other => panic!("{other:?}"),
    }
}

// 12
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::too_many_lines, reason = "the three lists, each paged in turn")]
async fn lists_page() {
    let (daemon, repo) = TestDaemon::with_synthetic_repo(Preset::Small).await;
    let client = &daemon.client;
    let mut created = Vec::new();
    for _ in 0..5 {
        let response = client
            .create_workspace(create_request(&repo.id, "pager"))
            .await
            .unwrap();
        created.push(response.workspace.unwrap().id);
        // Distinct creation times, so newest first is one order.
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut pages = Vec::new();
    let mut token = String::new();
    let mut second_token = None;
    loop {
        let response = client
            .list_workspaces_page(ListWorkspacesRequest {
                page_size: 2,
                page_token: token.clone(),
                ..ListWorkspacesRequest::default()
            })
            .await
            .unwrap();
        pages.push(
            response
                .workspaces
                .into_iter()
                .map(|ws| ws.id)
                .collect::<Vec<_>>(),
        );
        if response.next_page_token.is_empty() {
            break;
        }
        if pages.len() == 1 {
            second_token = Some(response.next_page_token.clone());
        }
        token = response.next_page_token;
    }
    assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [2, 2, 1]);
    let listed: Vec<String> = pages.concat();
    let newest_first: Vec<String> = created.iter().rev().cloned().collect();
    assert_eq!(listed, newest_first);

    let error = client
        .list_workspaces_page(ListWorkspacesRequest {
            page_size: 2,
            page_token: second_token.unwrap(),
            owner: "pager".to_owned(),
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(
        reason(&error),
        (
            Code::InvalidArgument,
            reef_api::error::INVALID_PAGE_TOKEN.to_owned()
        )
    );
    let error = client
        .list_workspaces_page(ListWorkspacesRequest {
            page_size: -1,
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&error).0, Code::InvalidArgument);
    let all = client
        .list_workspaces_page(ListWorkspacesRequest {
            page_size: 5000,
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(all.workspaces.len(), 5);
    assert_eq!(all.next_page_token, "");

    // Repositories, oldest first, one per page.
    let second = daemon.tmp.path().join("second");
    let at = second.clone();
    tokio::task::spawn_blocking(move || init_synthetic_repo(&at, Preset::Small))
        .await
        .unwrap();
    let registered = client
        .register_repository(&second, IfNotJj::Fail)
        .await
        .unwrap();
    let first = client
        .list_repositories_page(ListRepositoriesRequest {
            page_size: 1,
            page_token: String::new(),
        })
        .await
        .unwrap();
    assert_eq!(first.repositories[0].id, repo.id);
    let next = client
        .list_repositories_page(ListRepositoriesRequest {
            page_size: 1,
            page_token: first.next_page_token,
        })
        .await
        .unwrap();
    assert_eq!(next.repositories[0].id, registered.repository.unwrap().id);
    // A repositories token is no workspaces token, and sizes are checked.
    let repos_token = client
        .list_repositories_page(ListRepositoriesRequest {
            page_size: 1,
            page_token: String::new(),
        })
        .await
        .unwrap()
        .next_page_token;
    let error = client
        .list_workspaces_page(ListWorkspacesRequest {
            page_size: 1,
            page_token: repos_token,
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(
        reason(&error),
        (
            Code::InvalidArgument,
            reef_api::error::INVALID_PAGE_TOKEN.to_owned()
        )
    );
    let error = client
        .list_repositories_page(ListRepositoriesRequest {
            page_size: -1,
            page_token: String::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&error).0, Code::InvalidArgument);
    assert_eq!(next.next_page_token, "");

    // No store is built: one empty page.
    let stores = client
        .list_stores_page(ListStoresRequest {
            page_size: 1,
            ..ListStoresRequest::default()
        })
        .await
        .unwrap();
    assert!(stores.stores.is_empty() && stores.next_page_token.is_empty());
    daemon.stop().await;
}

/// Asserts `operation` is what a write by `owner` on `workspace` recorded.
fn assert_written(
    operation: Option<&v1::Operation>,
    kind: OperationKind,
    snapshot: SnapshotKind,
    workspace: &str,
    owner: &str,
) -> String {
    let operation = operation.unwrap_or_else(|| panic!("no operation for {kind:?}"));
    assert_eq!(operation.kind(), kind);
    assert_eq!(operation.snapshot_kind(), snapshot, "{kind:?}");
    assert_eq!(operation.workspace_id, workspace, "{kind:?}");
    assert_eq!(operation.agent, owner, "{kind:?}");
    assert!(!operation.parent_ids.is_empty(), "{kind:?}");
    // R2.02 fills effects wherever an operation is reported.
    assert!(operation.effects.is_some(), "{kind:?}");
    operation.id.clone()
}

async fn head_op(root: &Path) -> String {
    Repo::open(root, &test_settings())
        .await
        .unwrap()
        .op_id()
        .to_string()
}

// 13
#[tokio::test(flavor = "multi_thread")]
async fn writes_carry_their_operation() {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        // No watcher snapshot races the explicit ones.
        no_automatic_snapshots(config);
    })
    .await;
    let client = &daemon.client;
    let owner = "writer@test";
    let created = client
        .create_workspace(create_request(&repo.id, owner))
        .await
        .unwrap();
    let ws = created.workspace.unwrap();
    let id = assert_written(
        created.operation.as_ref(),
        OperationKind::CreateWorkspace,
        SnapshotKind::Unspecified,
        &ws.id,
        owner,
    );
    assert_eq!(id, head_op(&repo.root).await);

    let unchanged = client.snapshot_workspace("", &ws.id, "").await.unwrap();
    assert!(!unchanged.changed && unchanged.operation.is_none());
    std::fs::write(Path::new(&ws.path).join("written.txt"), "hi\n").unwrap();
    let snapshot = client.snapshot_workspace("", &ws.id, "").await.unwrap();
    let id = assert_written(
        snapshot.operation.as_ref(),
        OperationKind::Snapshot,
        SnapshotKind::Explicit,
        &ws.id,
        owner,
    );
    assert_eq!(id, head_op(&repo.root).await);

    // An edit the move's final snapshot records.
    std::fs::write(Path::new(&ws.path).join("before-move.txt"), "move\n").unwrap();
    let moved = client
        .move_workspace(MoveWorkspaceRequest {
            workspace: ws.id.clone(),
            target: Some(move_workspace_request::Target::NewOn(ws.commit_id.clone())),
            ..MoveWorkspaceRequest::default()
        })
        .await
        .unwrap();
    assert_written(
        moved.final_snapshot.as_ref(),
        OperationKind::Snapshot,
        SnapshotKind::Move,
        &ws.id,
        owner,
    );
    let id = assert_written(
        moved.operation.as_ref(),
        OperationKind::MoveWorkspace,
        SnapshotKind::Unspecified,
        &ws.id,
        owner,
    );
    assert_eq!(id, head_op(&repo.root).await);

    // An edit the release's final snapshot records.
    std::fs::write(Path::new(&ws.path).join("before-release.txt"), "release\n").unwrap();
    let released = client
        .release_workspace("", &ws.id, true, false)
        .await
        .unwrap();
    assert_written(
        released.final_snapshot.as_ref(),
        OperationKind::Snapshot,
        SnapshotKind::Final,
        &ws.id,
        owner,
    );
    let id = assert_written(
        released.operation.as_ref(),
        OperationKind::ReleaseWorkspace,
        SnapshotKind::Unspecified,
        &ws.id,
        owner,
    );
    assert_eq!(id, head_op(&repo.root).await);
    daemon.stop().await;
}

// R4.01 PR 1 test 6: ResetStorePosition is declared at API revision 79 and
// answers UNIMPLEMENTED, reason NOT_IMPLEMENTED, until R4.03's PR 11.
#[tokio::test(flavor = "multi_thread")]
async fn reset_store_position_is_not_implemented_yet() {
    let daemon = TestDaemon::start().await;
    let error = daemon
        .client
        .reset_store_position(v1::ResetStorePositionRequest {
            repo: String::new(),
            remote: String::new(),
        })
        .await
        .unwrap_err();
    let ClientError::Rpc { status, reason, .. } = error else {
        panic!("{error:?}");
    };
    assert_eq!(status.code(), Code::Unimplemented);
    assert_eq!(reason, reef_api::error::NOT_IMPLEMENTED);
    daemon.stop().await;
}
