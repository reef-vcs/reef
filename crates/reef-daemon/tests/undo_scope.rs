//! R3.26 PR 1: undo scoped to who performed an operation. An agent undoes
//! its own operations, and those of its later workspaces with the same
//! identity and declared client session; a person undoes anything; a remote
//! token undoes only what it recorded. An undone transition records its
//! actor (#244).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use hyper_util::client::legacy::Client as HttpClient;
use hyper_util::rt::TokioExecutor;
use reef_api::v1::operation_service_client::OperationServiceClient;
use reef_api::v1::{
    self, CreateWorkspaceRequest, EditFilesRequest, FileEdit, ListOperationsRequest,
    ListTransitionsRequest, PlanUndoRequest, ProvenanceDeclaration, RemoteScope,
    TransitionChangeRequest, UndoOperationRequest, Workspace, edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::client::remote::{RemoteTarget, RemoteUrl, Token};
use reef_daemon::testing::{
    SyntheticRepo, TestBackend, TestDaemon, WebConnector, no_automatic_snapshots, test_settings,
    web_connector,
};
use reef_testing::synth::Preset;
use tonic::body::Body;
use tonic::codegen::http::Uri;
use tonic::service::Interceptor;
use tonic::service::interceptor::InterceptedService;
use tonic::{Request as TonicRequest, Status};
use tonic_web::{GrpcWebClientLayer, GrpcWebClientService};
use tower::Layer as _;

fn plain(config: &mut reef_daemon::config::Config) {
    no_automatic_snapshots(config);
    config.file.history.enabled = false;
}

async fn fixture_on(backend: TestBackend) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) =
        TestDaemon::with_synthetic_repo_and_on(backend, Preset::Small, plain).await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

async fn remote_fixture_on(
    backend: TestBackend,
) -> (TestDaemon, SyntheticRepo, SocketAddr, String) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and_on(backend, Preset::Small, |config| {
        plain(config);
        config.file.remote.enabled = true;
        "127.0.0.1:0".clone_into(&mut config.file.remote.listen);
        config.file.remote.names = vec!["localhost".to_owned()];
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let deadline = Instant::now() + Duration::from_secs(10);
    let addr = loop {
        if let Some(addr) = daemon.handle.state().remote.bound_addr() {
            break addr;
        }
        assert!(Instant::now() < deadline, "the remote listener never bound");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let fingerprint = daemon
        .client
        .daemon_status(true)
        .await
        .unwrap()
        .remote
        .unwrap()
        .certificate
        .unwrap()
        .fingerprint;
    (daemon, repo, addr, fingerprint)
}

/// A new commit on `on` writing each of `files`, outside any workspace.
async fn commit_on(client: &Client, repo: &str, on: &str, files: &[(&str, &str)]) -> v1::Change {
    client
        .edit_files(EditFilesRequest {
            repo: repo.to_owned(),
            target: Some(edit_files_request::Target::NewOn(on.to_owned())),
            edits: files
                .iter()
                .map(|(path, text)| FileEdit {
                    path: (*path).to_owned(),
                    action: Some(file_edit::Action::Content(text.as_bytes().to_vec())),
                    executable: None,
                })
                .collect(),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

/// A workspace whose session declared `client_session`, on `change` when
/// given.
async fn create_as(
    client: &Client,
    repo: &str,
    owner: &str,
    client_session: Option<&str>,
    change: Option<&str>,
) -> Workspace {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: owner.to_owned(),
            start: change.map(|c| v1::create_workspace_request::Start::Change(c.to_owned())),
            provenance: client_session.map(|session| ProvenanceDeclaration {
                client_session: Some(session.to_owned()),
                ..ProvenanceDeclaration::default()
            }),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

/// Writes `file`, snapshots, and returns the snapshot's operation id.
async fn write(client: &Client, workspace: &Workspace, file: &str, text: &str) -> String {
    std::fs::write(Path::new(&workspace.path).join(file), text).unwrap();
    let snapshot = client
        .snapshot_workspace("", &workspace.id, "")
        .await
        .unwrap();
    assert!(snapshot.changed);
    snapshot.operation.unwrap().id
}

fn undo(repo: &str, workspace: &str, operation: &str) -> UndoOperationRequest {
    UndoOperationRequest {
        repo: repo.to_owned(),
        workspace: workspace.to_owned(),
        operation_id: operation.to_owned(),
        ..UndoOperationRequest::default()
    }
}

fn metadata(error: &reef_daemon::client::ClientError, key: &str) -> String {
    error.metadata().get(key).cloned().unwrap_or_default()
}

fn code(error: &reef_daemon::client::ClientError) -> tonic::Code {
    match error {
        reef_daemon::client::ClientError::Rpc { status, .. } => status.code(),
        other => panic!("not an RPC error: {other}"),
    }
}

/// The undo's `(actor, scope)`, decoded from `reef.undo`; the record's id
/// is checked separately.
fn reef_undo(operation: &v1::Operation) -> (String, String) {
    let attr = operation
        .attributes
        .get("reef.undo")
        .and_then(|value| reef_lib::jj::oplog::UndoAttr::decode(value))
        .expect("a reef.undo attribute");
    (attr.actor, attr.scope)
}

/// Sets the local bookmark `name` to `commit`, as a user's `jj bookmark set`
/// would: a `main` for a proposal to land on.
async fn bookmark(repo: &SyntheticRepo, name: &str, commit: &str) {
    let (root, name, commit) = (repo.root.clone(), name.to_owned(), commit.to_owned());
    tokio::task::spawn_blocking(move || {
        use jj_lib::backend::CommitId;
        use jj_lib::default_backend_factories::default_working_copy_factories;
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        let settings = test_settings();
        let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
            .create(&root)
            .unwrap()
            .load(
                &settings,
                &reef_lib::jj::store_factories(std::sync::Arc::new(reef_lib::jj::NoSources)),
                &default_working_copy_factories(),
            )
            .unwrap();
        let repo = pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap();
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(&name),
            RefTarget::normal(CommitId::try_from_hex(&commit).unwrap()),
        );
        pollster::block_on(tx.commit("bookmark set")).unwrap();
    })
    .await
    .unwrap();
}

// 11
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_undoes_its_own_snapshot() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let alpha = daemon.client.clone().with_agent("agent-a").unwrap();
        let a = create_as(&alpha, &repo.id, "agent-a@test", None, None).await;
        let op = write(&alpha, &a, "a.txt", "one\n").await;

        let undone = alpha
            .undo_operation(undo(&repo.id, &a.id, &op))
            .await
            .unwrap();
        let operation = undone.operation.unwrap();
        assert_eq!(operation.kind(), v1::OperationKind::Undo);
        assert_eq!(
            reef_undo(&operation),
            ("agent".to_owned(), "own".to_owned())
        );
        let attr = operation
            .attributes
            .get("reef.undo")
            .and_then(|value| reef_lib::jj::oplog::UndoAttr::decode(value))
            .expect("a reef.undo attribute");
        assert!(attr.id.as_deref().is_some_and(|id| id.starts_with("und_")));
        daemon.stop().await;
    }
}

// 12
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_undo_another_workspaces_operation() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let alpha = daemon.client.clone().with_agent("agent-a").unwrap();
        let beta = daemon.client.clone().with_agent("agent-b").unwrap();
        let a = create_as(&alpha, &repo.id, "agent-a@test", None, None).await;
        let b = create_as(&beta, &repo.id, "agent-b@test", None, None).await;
        let op = write(&alpha, &a, "a.txt", "one\n").await;
        let before = daemon
            .client
            .list_operations_page(ListOperationsRequest {
                repo: repo.id.clone(),
                ..ListOperationsRequest::default()
            })
            .await
            .unwrap()
            .operations
            .len();

        let error = beta
            .undo_operation(undo(&repo.id, &b.id, &op))
            .await
            .unwrap_err();
        assert_eq!(code(&error), tonic::Code::PermissionDenied);
        assert_eq!(error.reason(), "OPERATION_NOT_OWNED");
        assert_eq!(metadata(&error, "owner"), "workspace");
        assert_eq!(metadata(&error, "workspace_id"), a.id);
        assert_eq!(metadata(&error, "operation_id"), op);
        let advice = error.advice().unwrap();
        assert_eq!(
            advice.next[..4],
            [
                "reef".to_owned(),
                "ask".to_owned(),
                "--reason".to_owned(),
                "decision".to_owned()
            ]
        );

        let after = daemon
            .client
            .list_operations_page(ListOperationsRequest {
                repo: repo.id.clone(),
                ..ListOperationsRequest::default()
            })
            .await
            .unwrap()
            .operations
            .len();
        assert_eq!(after, before, "nothing was written");
        assert!(
            Path::new(&a.path).join("a.txt").is_file(),
            "A keeps its file"
        );
        daemon.stop().await;
    }
}

// 13
#[tokio::test(flavor = "multi_thread")]
async fn the_same_agent_in_a_later_workspace() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let alpha = daemon.client.clone().with_agent("agent-a").unwrap();
        let a1 = create_as(&alpha, &repo.id, "agent-a@test", Some("s1"), None).await;
        let first = write(&alpha, &a1, "a.txt", "one\n").await;
        let second = write(&alpha, &a1, "a.txt", "two\n").await;

        // The same agent, the same declared client session: its later
        // workspace may undo what the earlier one recorded.
        let a2 = create_as(&alpha, &repo.id, "agent-a@test", Some("s1"), None).await;
        let undone = alpha
            .undo_operation(undo(&repo.id, &a2.id, &second))
            .await
            .unwrap();
        assert_eq!(
            reef_undo(&undone.operation.unwrap()),
            ("agent".to_owned(), "own".to_owned())
        );

        // Another declared session is another agent.
        let a3 = create_as(&alpha, &repo.id, "agent-a@test", Some("s2"), None).await;
        let error = alpha
            .undo_operation(undo(&repo.id, &a3.id, &first))
            .await
            .unwrap_err();
        assert_eq!(error.reason(), "OPERATION_NOT_OWNED");
        assert_eq!(metadata(&error, "owner"), "workspace");
        daemon.stop().await;
    }
}

// 14
#[tokio::test(flavor = "multi_thread")]
async fn a_person_undoes_anything() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let beta = daemon.client.clone().with_agent("agent-b").unwrap();
        let a = create_as(&daemon.client, &repo.id, "agent-a@test", None, None).await;
        let b1 = create_as(&beta, &repo.id, "agent-b@test", None, None).await;
        let first = write(&beta, &b1, "b.txt", "one\n").await;
        let b2 = create_as(&beta, &repo.id, "agent-b@test", None, None).await;
        let second = write(&beta, &b2, "b.txt", "two\n").await;

        // A call with no agent name is a person's, even naming A.
        let undone = daemon
            .client
            .undo_operation(undo(&repo.id, &a.id, &first))
            .await
            .unwrap();
        assert_eq!(
            reef_undo(&undone.operation.unwrap()),
            ("human".to_owned(), "person".to_owned())
        );

        // An agent that declares HUMAN is a person's too.
        let mut human = undo(&repo.id, &a.id, &second);
        human.actor = v1::TransitionActor::Human.into();
        let undone = beta.undo_operation(human).await.unwrap();
        assert_eq!(
            reef_undo(&undone.operation.unwrap()),
            ("human".to_owned(), "person".to_owned())
        );
        daemon.stop().await;
    }
}

// 15
#[tokio::test(flavor = "multi_thread")]
async fn unowned_operations_need_a_person() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let alpha = daemon.client.clone().with_agent("agent-a").unwrap();
        let a = create_as(&alpha, &repo.id, "agent-a@test", None, None).await;
        let change = commit_on(&daemon.client, &repo.id, "root()", &[("x.txt", "x\n")]).await;

        // Another jj client at the registered root describes the commit: no
        // Reef attributes, no workspace name, so nobody owns it.
        let root = repo.root.clone();
        let commit = change.commit_id.clone();
        let op = tokio::task::spawn_blocking(move || {
            let mut repo =
                pollster::block_on(reef_lib::jj::Repo::open(&root, &test_settings())).unwrap();
            let described = pollster::block_on(repo.describe_commit(
                &commit.parse().unwrap(),
                "outside words",
                &reef_lib::jj::OpMeta::new(reef_lib::jj::OpKind::External, "outside describe"),
            ))
            .unwrap()
            .unwrap();
            described.op_id.to_string()
        })
        .await
        .unwrap();

        let error = alpha
            .undo_operation(undo(&repo.id, &a.id, &op))
            .await
            .unwrap_err();
        assert_eq!(error.reason(), "OPERATION_NOT_OWNED");
        assert_eq!(metadata(&error, "owner"), "unowned");
        assert_eq!(metadata(&error, "caller"), "agent");

        let undone = daemon
            .client
            .undo_operation(undo(&repo.id, &a.id, &op))
            .await
            .unwrap();
        assert_eq!(
            reef_undo(&undone.operation.unwrap()),
            ("human".to_owned(), "person".to_owned())
        );
        daemon.stop().await;
    }
}

// 16
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "one token's own undo, every refusal of another's, and a socket-recorded transition"
)]
async fn remote_tokens_undo_their_own() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo, addr, fingerprint) = remote_fixture_on(backend).await;
        let target = |token: &str| RemoteTarget {
            name: None,
            url: RemoteUrl {
                host: addr.ip().to_string(),
                port: addr.port(),
            },
            fingerprint: Some(fingerprint.clone()),
            token: Some(Token::new(token)),
        };
        let secret = |name: &str| {
            let client = daemon.client.clone();
            let name = name.to_owned();
            async move {
                client
                    .create_remote_token(&name, RemoteScope::Write, Some(Duration::from_hours(1)))
                    .await
                    .unwrap()
                    .secret
            }
        };
        let t = Client::connect_remote(&target(&secret("t").await))
            .await
            .unwrap();
        let u = Client::connect_remote(&target(&secret("u").await))
            .await
            .unwrap();

        let workspace = t
            .create_workspace(CreateWorkspaceRequest {
                repo: repo.id.clone(),
                owner: "token-t".to_owned(),
                ..CreateWorkspaceRequest::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap();
        let first = write(&t, &workspace, "t.txt", "one\n").await;
        let second = write(&t, &workspace, "t.txt", "two\n").await;

        // T undoes what it recorded.
        let undone = t
            .undo_operation(undo(&repo.id, &workspace.id, &second))
            .await
            .unwrap();
        assert_eq!(
            reef_undo(&undone.operation.unwrap()),
            ("agent".to_owned(), "own".to_owned())
        );

        // U may not undo T's operation, nor name T's workspace.
        let error = u
            .undo_operation(undo(&repo.id, "", &first))
            .await
            .unwrap_err();
        assert_eq!(code(&error), tonic::Code::PermissionDenied);
        assert_eq!(error.reason(), "OPERATION_NOT_OWNED");
        assert_eq!(metadata(&error, "owner"), "token");
        assert_eq!(metadata(&error, "caller"), "token");
        let advice = error.advice().unwrap();
        assert!(
            advice.hint.contains("Through the remote listener"),
            "{advice:?}"
        );
        assert_eq!(
            advice.next[..4],
            [
                "reef".to_owned(),
                "ask".to_owned(),
                "--reason".to_owned(),
                "decision".to_owned()
            ]
        );
        assert!(
            advice.next[5].contains("another remote token"),
            "{advice:?}"
        );
        let error = u
            .undo_operation(undo(&repo.id, &workspace.id, &first))
            .await
            .unwrap_err();
        assert_eq!(error.reason(), "REMOTE_WORKSPACE_NOT_OWNED");

        // Nor a transition T recorded.
        let base = commit_on(
            &daemon.client,
            &repo.id,
            "root()",
            &[("base.txt", "base\n")],
        )
        .await;
        bookmark(&repo, "main", &base.commit_id).await;
        let change = commit_on(
            &daemon.client,
            &repo.id,
            &base.commit_id,
            &[("p.txt", "p\n")],
        )
        .await;
        let proposal = t
            .transition_change(TransitionChangeRequest {
                repo: repo.id.clone(),
                revision: change.commit_id.clone(),
                to: v1::LifecycleState::Proposed.into(),
                ..TransitionChangeRequest::default()
            })
            .await
            .unwrap()
            .operation
            .unwrap();
        let error = u
            .undo_operation(undo(&repo.id, "", &proposal.id))
            .await
            .unwrap_err();
        assert_eq!(error.reason(), "OPERATION_NOT_OWNED");
        assert_eq!(metadata(&error, "owner"), "token");

        // A socket call transitions a change naming T's workspace: the
        // operation is recorded for the workspace with no token, and the scope
        // rule alone lets T undo it, with no row to re-check.
        let socket_change = commit_on(
            &daemon.client,
            &repo.id,
            &base.commit_id,
            &[("s.txt", "s\n")],
        )
        .await;
        let by_socket = daemon
            .client
            .transition_change(TransitionChangeRequest {
                repo: repo.id.clone(),
                workspace: workspace.id.clone(),
                revision: socket_change.commit_id.clone(),
                to: v1::LifecycleState::Proposed.into(),
                ..TransitionChangeRequest::default()
            })
            .await
            .unwrap()
            .operation
            .unwrap();
        let undone = t
            .undo_operation(undo(&repo.id, &workspace.id, &by_socket.id))
            .await
            .unwrap();
        assert_eq!(
            reef_undo(&undone.operation.unwrap()),
            ("agent".to_owned(), "own".to_owned())
        );
        let error = u
            .undo_operation(undo(&repo.id, "", &by_socket.id))
            .await
            .unwrap_err();
        assert_eq!(error.reason(), "OPERATION_NOT_OWNED");
        assert_eq!(metadata(&error, "owner"), "workspace");
        daemon.stop().await;
    }
}

// 2. A released workspace's session has ended; the same agent's next
// workspace with the same declared client session still undoes a transition
// recorded for it. A snapshot tied to the released working copy stays
// OPERATION_SUPERSEDED (the jj rule), and another session is still another
// agent.
#[tokio::test(flavor = "multi_thread")]
async fn a_released_workspaces_transition_follows_the_same_agent() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let alpha = daemon.client.clone().with_agent("agent-a").unwrap();
        let base = commit_on(
            &daemon.client,
            &repo.id,
            "root()",
            &[("base.txt", "base\n")],
        )
        .await;
        bookmark(&repo, "main", &base.commit_id).await;

        let a1 = create_as(&alpha, &repo.id, "agent-a@test", Some("s1"), None).await;
        let snapshot = write(&alpha, &a1, "a.txt", "one\n").await;
        let change = alpha
            .get_workspace(v1::GetWorkspaceRequest {
                repo: repo.id.clone(),
                workspace: a1.id.clone(),
                ..v1::GetWorkspaceRequest::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap();
        let proposal = alpha
            .transition_change(TransitionChangeRequest {
                repo: repo.id.clone(),
                workspace: a1.id.clone(),
                revision: change.commit_id.clone(),
                to: v1::LifecycleState::Proposed.into(),
                ..TransitionChangeRequest::default()
            })
            .await
            .unwrap()
            .operation
            .unwrap();
        daemon
            .client
            .release_workspace(&repo.id, &a1.id, false, false)
            .await
            .unwrap();

        let a2 = create_as(&alpha, &repo.id, "agent-a@test", Some("s1"), None).await;
        // The snapshot moved the released working copy, so jj still refuses it.
        let error = alpha
            .undo_operation(undo(&repo.id, &a2.id, &snapshot))
            .await
            .unwrap_err();
        assert_eq!(error.reason(), "OPERATION_SUPERSEDED");
        // The transition did not move it, so the ended session's operation
        // follows the same agent to its next workspace.
        let undone = alpha
            .undo_operation(undo(&repo.id, &a2.id, &proposal.id))
            .await
            .unwrap();
        assert_eq!(
            reef_undo(&undone.operation.unwrap()),
            ("agent".to_owned(), "own".to_owned())
        );

        let a3 = create_as(&alpha, &repo.id, "agent-a@test", Some("s2"), None).await;
        let error = alpha
            .undo_operation(undo(&repo.id, &a3.id, &proposal.id))
            .await
            .unwrap_err();
        assert_eq!(error.reason(), "OPERATION_NOT_OWNED");
        assert_eq!(metadata(&error, "owner"), "workspace");
        daemon.stop().await;
    }
}

// 17 (#244)
#[tokio::test(flavor = "multi_thread")]
async fn undone_transitions_record_the_actor() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let alpha = daemon.client.clone().with_agent("agent-a").unwrap();
        let base = commit_on(
            &daemon.client,
            &repo.id,
            "root()",
            &[("base.txt", "base\n")],
        )
        .await;
        bookmark(&repo, "main", &base.commit_id).await;
        let one = commit_on(&alpha, &repo.id, &base.commit_id, &[("a.txt", "a\n")]).await;
        let a = create_as(&alpha, &repo.id, "agent-a@test", None, None).await;
        let proposal = alpha
            .transition_change(TransitionChangeRequest {
                repo: repo.id.clone(),
                workspace: a.id.clone(),
                revision: one.commit_id.clone(),
                to: v1::LifecycleState::Proposed.into(),
                ..TransitionChangeRequest::default()
            })
            .await
            .unwrap()
            .operation
            .unwrap();
        alpha
            .undo_operation(undo(&repo.id, &a.id, &proposal.id))
            .await
            .unwrap();
        let transitions = alpha
            .list_transitions(
                ListTransitionsRequest {
                    repo: repo.id.clone(),
                    changes: vec![one.change_id.clone()],
                    ..ListTransitionsRequest::default()
                },
                usize::MAX,
            )
            .await
            .unwrap()
            .items;
        let undone_transition = transitions
            .iter()
            .find(|transition| transition.cause() == v1::TransitionCause::Undo)
            .unwrap();
        assert_eq!(undone_transition.actor(), v1::TransitionActor::Agent);

        let two = commit_on(
            &daemon.client,
            &repo.id,
            &base.commit_id,
            &[("b.txt", "b\n")],
        )
        .await;
        let p = create_as(&daemon.client, &repo.id, "person@test", None, None).await;
        let proposal = daemon
            .client
            .transition_change(TransitionChangeRequest {
                repo: repo.id.clone(),
                workspace: p.id.clone(),
                revision: two.commit_id.clone(),
                to: v1::LifecycleState::Proposed.into(),
                ..TransitionChangeRequest::default()
            })
            .await
            .unwrap()
            .operation
            .unwrap();
        daemon
            .client
            .undo_operation(undo(&repo.id, &p.id, &proposal.id))
            .await
            .unwrap();
        let transitions = daemon
            .client
            .list_transitions(
                ListTransitionsRequest {
                    repo: repo.id.clone(),
                    changes: vec![two.change_id.clone()],
                    ..ListTransitionsRequest::default()
                },
                usize::MAX,
            )
            .await
            .unwrap()
            .items;
        let undone_transition = transitions
            .iter()
            .find(|transition| transition.cause() == v1::TransitionCause::Undo)
            .unwrap();
        assert_eq!(undone_transition.actor(), v1::TransitionActor::Human);
        daemon.stop().await;
    }
}

// ---- the web page, over gRPC-web, for a read that names a person ----

#[derive(Clone)]
struct Bearer(String);

impl Interceptor for Bearer {
    fn call(&mut self, mut request: TonicRequest<()>) -> Result<TonicRequest<()>, Status> {
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", self.0).parse().unwrap(),
        );
        Ok(request)
    }
}

type Web = InterceptedService<
    GrpcWebClientService<HttpClient<WebConnector, tonic_web::GrpcWebCall<Body>>>,
    Bearer,
>;

/// The operation service as a web UI page calls it: a browser session's
/// token at the run's origin.
async fn page(client: &Client) -> OperationServiceClient<Web> {
    let session = client.create_web_session(false, "").await.unwrap();
    let token = session
        .session_url
        .split_once("#session=")
        .unwrap()
        .1
        .to_owned();
    let http = HttpClient::builder(TokioExecutor::new()).build(web_connector());
    let service = GrpcWebClientLayer::new().layer(http);
    OperationServiceClient::with_origin(
        InterceptedService::new(service, Bearer(token)),
        session.url.parse::<Uri>().unwrap(),
    )
}

// #480 test 24: the plan judges the caller as the undo does. An agent names
// no workspace in the request, so its plan of one is refused; a person's and
// the web page's are not.
#[tokio::test(flavor = "multi_thread")]
async fn plan_undo_judges_the_caller() {
    for backend in TestBackend::ALL {
        backend.announce();
        let (daemon, repo) = fixture_on(backend).await;
        let alpha = daemon.client.clone().with_agent("agent-a").unwrap();
        let a = create_as(&alpha, &repo.id, "agent-a@test", None, None).await;
        let operation = write(&alpha, &a, "a.txt", "one\n").await;
        let request = || PlanUndoRequest {
            repo: repo.id.clone(),
            operation_id: operation.clone(),
        };

        let refused = alpha.plan_undo(request()).await.unwrap();
        assert_eq!(
            refused
                .refusal
                .as_ref()
                .map(|refusal| refusal.reason.as_str()),
            Some("OPERATION_NOT_OWNED"),
            "{refused:#?}"
        );

        let person = daemon.client.plan_undo(request()).await.unwrap();
        assert!(person.refusal.is_none(), "{person:#?}");

        let mut operations = page(&daemon.client).await;
        let from_the_page = operations.plan_undo(request()).await.unwrap().into_inner();
        assert!(from_the_page.refusal.is_none(), "{from_the_page:#?}");
        daemon.stop().await;
    }
}
