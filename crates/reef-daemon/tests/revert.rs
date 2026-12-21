//! Reverting landed work (R3.47 PR 2, the brief's test 44): a revert is
//! a proposed change on the destination's head; it lands only through the
//! gate; refusals write nothing; one undo takes it back; changes landed
//! together revert as one; and a crash between its operation and its row
//! is finished at start-up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::time::{Duration, UNIX_EPOCH};

use hyper_util::client::legacy::Client as HttpClient;
use hyper_util::rt::TokioExecutor;
use reef_api::v1::change_service_client::ChangeServiceClient;
use reef_api::v1::{
    self, AddEvidenceRequest, CreateIdentityRequest, EditFilesRequest, FileEdit, GetChangeRequest,
    GetLandingRequest, IdentityKind as Kind, LandChangeRequest, LandingOutcome as Outcome,
    LandingReason as Reason, LifecycleState as State, ListOperationsRequest, ListProposalsRequest,
    OperationKind, RevertChangeRequest, StartRevertRequest, TransitionCause,
    TransitionChangeRequest, UndoOperationRequest, edit_files_request, file_edit,
};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::testing::{
    SyntheticRepo, TestDaemon, WebConnector, no_automatic_snapshots, test_settings, web_connector,
};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::Map;
use tonic::body::Body;
use tonic::codegen::http::Uri;
use tonic::service::Interceptor;
use tonic::service::interceptor::InterceptedService;
use tonic_web::{GrpcWebClientLayer, GrpcWebClientService};
use tower::Layer as _;

/// `main`'s policy: `test` from alice's executor keys, judged on proposed
/// trees, and landed descriptions summarized (R3.16).
const POLICY: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.local]
identities = ["alice"]
actors = ["executor"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["local"]

[landing]
checks = "proposal"

[history]
message = "summary"
"#;

/// `main`'s policy: a lint from alice's executor keys and alice's sign-off,
/// both needed to land (#477 test 12).
const REVIEWED: &str = r#"
version = 1

[owners]
identities = ["alice"]

[attestors.local]
identities = ["alice"]
actors = ["executor"]

[[require]]
name = "checks"
kinds = ["lint"]
attestors = ["local"]

[[signoff]]
name = "review"
paths = ["**"]
identities = ["alice"]

[landing]
checks = "proposal"
"#;

/// A policy with no requirement, batching two changes.
const BATCH: &str = r#"
version = 1

[owners]
identities = ["alice"]

[landing]
batch_max = 2
batch_wait = "1m"
"#;

async fn fixture() -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

/// Adds `authorization: Bearer <token>`.
#[derive(Clone)]
struct Bearer(String);

impl Interceptor for Bearer {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", self.0).parse().unwrap(),
        );
        Ok(request)
    }
}

type Page = InterceptedService<
    GrpcWebClientService<HttpClient<WebConnector, tonic_web::GrpcWebCall<Body>>>,
    Bearer,
>;

/// `ChangeService` as a page of the web UI calls it: what `StartRevert`
/// answers there (`Client` has no method for it).
async fn page(daemon: &TestDaemon) -> ChangeServiceClient<Page> {
    let url = daemon.client.create_web_session(false, "").await.unwrap();
    let token = url
        .session_url
        .split_once("#session=")
        .unwrap()
        .1
        .to_owned();
    let client = HttpClient::builder(TokioExecutor::new()).build(web_connector());
    let service = GrpcWebClientLayer::new().layer(client);
    ChangeServiceClient::with_origin(
        InterceptedService::new(service, Bearer(token)),
        url.url.parse::<Uri>().unwrap(),
    )
}

/// A refusal's code, reason and metadata.
fn refusal(
    status: &tonic::Status,
) -> (
    tonic::Code,
    String,
    std::collections::BTreeMap<String, String>,
) {
    let detail = reef_daemon::error::detail_of(status).unwrap_or_default();
    (
        status.code(),
        detail.reason,
        detail.metadata.into_iter().collect(),
    )
}

fn reason(error: &ClientError) -> String {
    match error {
        ClientError::Rpc { reason, .. } => reason.clone(),
        other => panic!("{other:?}"),
    }
}

fn metadata(error: &ClientError, key: &str) -> String {
    match error {
        ClientError::Rpc { metadata, .. } => metadata.get(key).cloned().unwrap_or_default(),
        other => panic!("{other:?}"),
    }
}

async fn change_at(client: &Client, repo: &str, revision: &str) -> v1::Change {
    client
        .get_change(GetChangeRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

/// A new commit on `on` writing each of `files`, described `description`.
async fn commit_on(
    client: &Client,
    repo: &str,
    on: &str,
    files: &[(&str, &str)],
    description: &str,
) -> v1::Change {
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
            description: Some(description.to_owned()),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

/// Sets a local bookmark from outside the daemon, as `jj bookmark set`
/// would.
async fn bookmark(repo: &SyntheticRepo, name: &str, commit: &str) {
    let (root, name, commit) = (repo.root.clone(), name.to_owned(), commit.to_owned());
    tokio::task::spawn_blocking(move || {
        use jj_lib::backend::CommitId;
        use jj_lib::default_backend_factories::{
            default_backend_factories, default_working_copy_factories,
        };
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
            .create(&root)
            .unwrap()
            .load(
                &test_settings(),
                &default_backend_factories(),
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

async fn head_of(client: &Client, repo: &str, name: &str) -> String {
    change_at(client, repo, name).await.commit_id
}

/// Passing `test` evidence on `tree`, from alice's executor key.
async fn add_test(client: &Client, repo: &str, tree: &str) {
    let key: SigningKey = client
        .issue_session_key("alice", Actor::Executor, None, "")
        .await
        .unwrap()
        .signing_key;
    let at = |seconds| UNIX_EPOCH + Duration::from_secs(seconds);
    let claim = Claim {
        kind: "test".to_owned(),
        result: Verdict::Pass,
        target: None,
        started_on: at(1_793_872_800),
        finished_on: at(1_793_872_872),
        artifacts: Vec::new(),
        annotations: Map::new(),
    };
    client
        .add_evidence(AddEvidenceRequest {
            repo: repo.to_owned(),
            workspace: String::new(),
            envelope: claim
                .sign(&TreeDigest::git(tree).unwrap(), &key)
                .unwrap()
                .to_bytes(),
            public_key: key.public_key().spki().to_vec(),
            revision: String::new(),
        })
        .await
        .unwrap();
}

async fn propose(client: &Client, repo: &str, commit: &str, actor: v1::TransitionActor) {
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.to_owned(),
            revision: commit.to_owned(),
            to: State::Proposed.into(),
            actor: actor.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
}

fn land(repo: &str, revision: &str, wait_ms: u32) -> LandChangeRequest {
    LandChangeRequest {
        repo: repo.to_owned(),
        revision: revision.to_owned(),
        wait_ms,
        ..LandChangeRequest::default()
    }
}

/// `alice` and `main` with `policy` on a base holding `files`.
async fn setup(
    client: &Client,
    repo: &SyntheticRepo,
    policy: &str,
    files: &[(&str, &str)],
) -> v1::Change {
    client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let mut all = vec![("reef-policy.toml", policy)];
    all.extend_from_slice(files);
    let main = commit_on(client, &repo.id, "root()", &all, "base").await;
    bookmark(repo, "main", &main.commit_id).await;
    main
}

/// Lands a change on `main`'s head writing `files`, with passing tests;
/// its landed commit.
async fn land_one(
    client: &Client,
    repo: &str,
    files: &[(&str, &str)],
    description: &str,
) -> String {
    let head = head_of(client, repo, "main").await;
    let change = commit_on(client, repo, &head, files, description).await;
    land_change(client, repo, &change).await
}

/// Passing `lint` evidence on `tree`, from alice's executor key.
async fn add_lint(client: &Client, repo: &str, tree: &str) {
    let key: SigningKey = client
        .issue_session_key("alice", Actor::Executor, None, "")
        .await
        .unwrap()
        .signing_key;
    let at = |seconds| UNIX_EPOCH + Duration::from_secs(seconds);
    let claim = Claim {
        kind: "lint".to_owned(),
        result: Verdict::Pass,
        target: None,
        started_on: at(1_793_872_800),
        finished_on: at(1_793_872_872),
        artifacts: Vec::new(),
        annotations: Map::new(),
    };
    client
        .add_evidence(AddEvidenceRequest {
            repo: repo.to_owned(),
            workspace: String::new(),
            envelope: claim
                .sign(&TreeDigest::git(tree).unwrap(), &key)
                .unwrap()
                .to_bytes(),
            public_key: key.public_key().spki().to_vec(),
            revision: String::new(),
        })
        .await
        .unwrap();
}

/// Alice's sign-off on `change`'s tree, linked to its commit, as
/// `reef evidence add -r` links it.
async fn add_signoff(client: &Client, repo: &str, change: &v1::Change) {
    let key: SigningKey = client
        .issue_session_key("alice", Actor::Human, None, "")
        .await
        .unwrap()
        .signing_key;
    let at = |seconds| UNIX_EPOCH + Duration::from_secs(seconds);
    let claim = Claim {
        kind: "signoff".to_owned(),
        result: Verdict::Pass,
        target: None,
        started_on: at(1_793_872_800),
        finished_on: at(1_793_872_872),
        artifacts: Vec::new(),
        annotations: Map::new(),
    };
    client
        .add_evidence(AddEvidenceRequest {
            repo: repo.to_owned(),
            workspace: String::new(),
            envelope: claim
                .sign(&TreeDigest::git(&change.tree_id).unwrap(), &key)
                .unwrap()
                .to_bytes(),
            public_key: key.public_key().spki().to_vec(),
            revision: change.commit_id.clone(),
        })
        .await
        .unwrap();
}

/// Lands a change on `main`'s head writing `files`, with a lint and alice's
/// linked sign-off; its landed commit.
async fn land_reviewed(
    client: &Client,
    repo: &str,
    files: &[(&str, &str)],
    description: &str,
) -> String {
    let head = head_of(client, repo, "main").await;
    let change = commit_on(client, repo, &head, files, description).await;
    add_lint(client, repo, &change.tree_id).await;
    add_signoff(client, repo, &change).await;
    propose(
        client,
        repo,
        &change.commit_id,
        v1::TransitionActor::Unspecified,
    )
    .await;
    let landing = client
        .land_change(land(repo, &change.commit_id, 60_000))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    landing.changes[0].landed_commit_id.clone()
}

/// Lands `change` with passing tests; its landed commit.
async fn land_change(client: &Client, repo: &str, change: &v1::Change) -> String {
    add_test(client, repo, &change.tree_id).await;
    propose(
        client,
        repo,
        &change.commit_id,
        v1::TransitionActor::Unspecified,
    )
    .await;
    let landing = client
        .land_change(land(repo, &change.commit_id, 60_000))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    landing.changes[0].landed_commit_id.clone()
}

fn revert(repo: &str, head: &str, commits: &[&str]) -> RevertChangeRequest {
    RevertChangeRequest {
        repo: repo.to_owned(),
        expected_destination_commit: head.to_owned(),
        commits: commits.iter().map(|commit| (*commit).to_owned()).collect(),
        propose: true,
        ..RevertChangeRequest::default()
    }
}

async fn file_at(client: &Client, repo: &str, revision: &str, path: &str) -> Option<String> {
    client
        .read_file(v1::ReadFileRequest {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            path: path.to_owned(),
            ..v1::ReadFileRequest::default()
        })
        .await
        .ok()
        .map(|read| String::from_utf8(read.content).unwrap())
}

async fn head_operation(client: &Client, repo: &str) -> String {
    client
        .list_operations_page(ListOperationsRequest {
            repo: repo.to_owned(),
            page_size: 1,
            ..ListOperationsRequest::default()
        })
        .await
        .unwrap()
        .operations[0]
        .id
        .clone()
}

// 44: a revert is a proposed change on the head, in one REVERT operation.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_is_a_proposed_change_on_the_head() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    setup(client, &repo, POLICY, &[]).await;
    let a = land_one(client, &repo.id, &[("a.txt", "a\n")], "Parse the config").await;
    let b = land_one(client, &repo.id, &[("b.txt", "b\n")], "Retry the fetch").await;

    let reverted = client
        .revert_change(revert(&repo.id, &b, &[&a]))
        .await
        .unwrap();
    let change = reverted.change.unwrap();
    assert_eq!(change.parent_commit_ids, std::slice::from_ref(&b));
    assert_eq!(
        file_at(client, &repo.id, &change.commit_id, "a.txt").await,
        None
    );
    assert_eq!(
        file_at(client, &repo.id, &change.commit_id, "b.txt")
            .await
            .as_deref(),
        Some("b\n")
    );
    assert!(
        change
            .description
            .starts_with("Revert \"Parse the config\""),
        "{}",
        change.description
    );
    assert!(
        change
            .description
            .contains(&format!("This reverts commit {a}."))
    );
    assert!(
        change.description.contains("landed by Reef as lnd_"),
        "{}",
        change.description
    );
    let operation = reverted.operation.unwrap();
    assert_eq!(operation.kind(), OperationKind::Revert);
    assert_eq!(operation.transitions.len(), 1);
    let transition = reverted.transition.unwrap();
    assert_eq!(transition.to(), State::Proposed);
    assert_eq!(transition.cause(), TransitionCause::Request);
    assert_eq!(transition.commit_id, change.commit_id);
    assert_eq!(transition.destination, "main");
    assert_eq!(reverted.reverted_commit_ids, [a]);
    let read = change_at(client, &repo.id, &change.commit_id).await;
    assert_eq!(read.lifecycle.unwrap().state(), State::Proposed);
    assert_eq!(
        head_of(client, &repo.id, "main").await,
        b,
        "main does not move"
    );
    daemon.stop().await;
}

// 44 (S-354): the revert lands only through the gate: its tree's checks
// are asked for as any change's are, and with them it still needs a
// person's touch on its own commit (`passkeys::a_web_revert_lands_only_on_its_own_accept`
// lands one).
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_lands_only_through_the_gate() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    setup(client, &repo, POLICY, &[]).await;
    let a = land_one(client, &repo.id, &[("a.txt", "a\n")], "Parse the config").await;
    let reverted = client
        .revert_change(revert(&repo.id, &a, &[&a]))
        .await
        .unwrap();
    let change = reverted.change.unwrap();

    let blocked = client
        .land_change(land(&repo.id, &change.commit_id, 60_000))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(blocked.outcome(), Outcome::Blocked, "{blocked:#?}");
    assert_eq!(blocked.reason(), Reason::Policy);
    assert_eq!(head_of(client, &repo.id, "main").await, a);

    add_test(client, &repo.id, &change.tree_id).await;
    let blocked = client
        .land_change(land(&repo.id, &change.commit_id, 60_000))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(blocked.outcome(), Outcome::Blocked, "{blocked:#?}");
    assert_eq!(blocked.reason(), Reason::Revert);
    assert!(
        blocked
            .message
            .contains("main's reef-policy.toml pins none"),
        "{}",
        blocked.message
    );
    assert_eq!(head_of(client, &repo.id, "main").await, a);
    daemon.stop().await;
}

// 44: every refusal writes nothing.
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::too_many_lines, reason = "one table of refusals")]
async fn revert_refusals_write_nothing() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let base = setup(client, &repo, POLICY, &[("same.txt", "zero\n")]).await;
    let a = land_one(client, &repo.id, &[("a.txt", "a\n")], "A").await;
    let one = land_one(client, &repo.id, &[("same.txt", "one\n")], "One").await;
    let two = land_one(client, &repo.id, &[("same.txt", "two\n")], "Two").await;
    let deleted = client
        .edit_files(EditFilesRequest {
            repo: repo.id.clone(),
            target: Some(edit_files_request::Target::NewOn(two.clone())),
            edits: vec![FileEdit {
                path: "a.txt".to_owned(),
                action: Some(file_edit::Action::Delete(v1::FileDelete {})),
                executable: None,
            }],
            description: Some("Take a.txt back by hand".to_owned()),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    let by_hand = land_change(client, &repo.id, &deleted).await;
    let off = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[("off.txt", "x\n")],
        "off",
    )
    .await;
    let head = by_hand.clone();
    let before = head_operation(client, &repo.id).await;

    let cases: Vec<(RevertChangeRequest, &str, (&str, String))> = vec![
        (
            revert(&repo.id, &base.commit_id, &[&one]),
            "EXPECTED_COMMIT_MISMATCH",
            ("commit_id", head.clone()),
        ),
        (
            revert(&repo.id, &head, &[&off.commit_id]),
            "NOT_ON_DESTINATION",
            ("commit_id", off.commit_id.clone()),
        ),
        (
            revert(&repo.id, &head, &[&one]),
            "REVERT_CONFLICTED",
            ("paths", "same.txt".to_owned()),
        ),
        (
            revert(&repo.id, &head, &[&a]),
            "REVERT_EMPTY",
            ("", String::new()),
        ),
        (
            revert(&repo.id, &head, &[two.as_str(); 33]),
            "RANGE_TOO_LARGE",
            ("count", "33".to_owned()),
        ),
        (
            revert(&repo.id, &head, &[&two, &two]),
            "INVALID_COMMIT_ID",
            ("commit_id", two.clone()),
        ),
        (
            revert(&repo.id, &head, &[&two[..12]]),
            "INVALID_COMMIT_ID",
            ("commit_id", two[..12].to_owned()),
        ),
        (
            revert(&repo.id, "", &[&two]),
            "INVALID_COMMIT_ID",
            ("commit_id", String::new()),
        ),
        (
            revert(&repo.id, &head, &[]),
            "REVISION_REQUIRED",
            ("", String::new()),
        ),
        (
            RevertChangeRequest {
                destination: "main@origin".to_owned(),
                ..revert(&repo.id, &head, &[&two])
            },
            "INVALID_DESTINATION",
            ("destination", "main@origin".to_owned()),
        ),
        (
            RevertChangeRequest {
                destination: "release".to_owned(),
                ..revert(&repo.id, &head, &[&two])
            },
            "INVALID_DESTINATION",
            ("destination", "release".to_owned()),
        ),
        (
            RevertChangeRequest {
                reason: "x".repeat(5_000),
                ..revert(&repo.id, &head, &[&two])
            },
            "INVALID_REASON",
            ("", String::new()),
        ),
    ];
    for (request, want, (key, value)) in cases {
        let error = client.revert_change(request.clone()).await.unwrap_err();
        assert_eq!(reason(&error), want, "{request:?}: {error:?}");
        if !key.is_empty() {
            assert_eq!(metadata(&error, key), value, "{request:?}");
        }
        assert_eq!(
            head_operation(client, &repo.id).await,
            before,
            "{want} wrote nothing"
        );
    }
    let conflicted = client
        .revert_change(revert(&repo.id, &head, &[&one]))
        .await
        .unwrap_err();
    assert_eq!(metadata(&conflicted, "path_count"), "1");
    let pending = daemon.handle.state().db.pending_transitions().unwrap();
    assert!(pending.is_empty(), "{pending:?}");
    daemon.stop().await;
}

// #478 test 10 (S-355): StartRevert makes every refusal RevertChange's read
// makes before the touch, so a revert that conflicts, is empty or meets a
// moved head costs no touch. The person here has no passkey at all: the
// refusal is the revert's, not PASSKEY_REQUIRED, which a start with no
// challenge to give answers.
#[tokio::test(flavor = "multi_thread")]
async fn start_revert_refuses_before_the_touch() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let base = setup(client, &repo, POLICY, &[("same.txt", "zero\n")]).await;
    let a = land_one(client, &repo.id, &[("a.txt", "a\n")], "A").await;
    let one = land_one(client, &repo.id, &[("same.txt", "one\n")], "One").await;
    let two = land_one(client, &repo.id, &[("same.txt", "two\n")], "Two").await;
    // A commit taking `a.txt` back by hand, so reverting A is empty at the
    // head.
    let fewer = client
        .edit_files(EditFilesRequest {
            repo: repo.id.clone(),
            target: Some(edit_files_request::Target::NewOn(two.clone())),
            edits: vec![FileEdit {
                path: "a.txt".to_owned(),
                action: Some(file_edit::Action::Delete(v1::FileDelete {})),
                executable: None,
            }],
            description: Some("Take a.txt back by hand".to_owned()),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    let head = land_change(client, &repo.id, &fewer).await;
    let before = head_operation(client, &repo.id).await;
    let mut changes = page(&daemon).await;

    for (request, want, key) in [
        (
            revert(&repo.id, &head, &[&one]),
            "REVERT_CONFLICTED",
            "paths",
        ),
        (revert(&repo.id, &head, &[&a]), "REVERT_EMPTY", ""),
        (
            revert(&repo.id, &base.commit_id, &[&two]),
            "EXPECTED_COMMIT_MISMATCH",
            "commit_id",
        ),
    ] {
        let status = changes
            .start_revert(StartRevertRequest {
                repo: request.repo.clone(),
                destination: request.destination.clone(),
                expected_destination_commit: request.expected_destination_commit.clone(),
                commits: request.commits.clone(),
            })
            .await
            .unwrap_err();
        let (_, reason, metadata) = refusal(&status);
        assert_eq!(reason, want, "{status:?}");
        if !key.is_empty() {
            assert!(metadata.contains_key(key), "{metadata:?}");
        }
    }
    assert!(
        daemon.handle.state().db.touches().unwrap().is_empty(),
        "a refusal issues no challenge"
    );
    assert_eq!(
        head_operation(client, &repo.id).await,
        before,
        "nothing was written"
    );

    // A revert that applies is answered with a challenge; with no passkey it
    // is PASSKEY_REQUIRED, so the refusals above came first.
    let status = changes
        .start_revert(StartRevertRequest {
            repo: repo.id.clone(),
            destination: "main".to_owned(),
            expected_destination_commit: head.clone(),
            commits: vec![two.clone()],
        })
        .await
        .unwrap_err();
    let (_, reason, _) = refusal(&status);
    assert_eq!(reason, "PASSKEY_REQUIRED", "{status:?}");
    daemon.stop().await;
}

// 44: one undo takes a revert and its proposal back.
#[tokio::test(flavor = "multi_thread")]
async fn one_undo_takes_a_revert_back() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    setup(client, &repo, POLICY, &[]).await;
    let a = land_one(client, &repo.id, &[("a.txt", "a\n")], "A").await;
    let reverted = client
        .revert_change(revert(&repo.id, &a, &[&a]))
        .await
        .unwrap();
    let change = reverted.change.unwrap();
    let listed = |entries: &[v1::ProposalEntry]| {
        entries
            .iter()
            .any(|entry| entry.change_id == change.change_id)
    };
    let proposals = ListProposalsRequest {
        repo: repo.id.clone(),
        states: vec![State::Proposed.into()],
        ..ListProposalsRequest::default()
    };
    assert!(listed(
        &client
            .list_proposals(proposals.clone(), 0)
            .await
            .unwrap()
            .items
    ));

    client
        .undo_operation(UndoOperationRequest {
            repo: repo.id.clone(),
            operation_id: reverted.operation.unwrap().id,
            ..UndoOperationRequest::default()
        })
        .await
        .unwrap();
    assert!(!listed(
        &client.list_proposals(proposals, 0).await.unwrap().items
    ));
    let gone = client
        .get_change(GetChangeRequest {
            repo: repo.id.clone(),
            revision: change.commit_id.clone(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert!(gone.hidden, "the revert's commit is hidden: {gone:#?}");
    assert_eq!(head_of(client, &repo.id, "main").await, a);
    daemon.stop().await;
}

/// The change's latest landing, once it is no longer queued.
async fn finished(client: &Client, repo: &str, change: &str) -> v1::Landing {
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        if let Ok(response) = client
            .get_landing(GetLandingRequest {
                repo: repo.to_owned(),
                change: change.to_owned(),
                ..GetLandingRequest::default()
            })
            .await
        {
            let landing = response.landing.unwrap();
            if landing.outcome() != Outcome::Queued {
                return landing;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the landing never finished"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// 44: two changes landed together revert as one change.
#[tokio::test(flavor = "multi_thread")]
async fn two_changes_landed_together_revert_as_one() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, BATCH, &[]).await;
    let mut queued = Vec::new();
    for (path, description) in [("one.txt", "One"), ("two.txt", "Two")] {
        let change = commit_on(
            client,
            &repo.id,
            &main.commit_id,
            &[(path, "x\n")],
            description,
        )
        .await;
        propose(
            client,
            &repo.id,
            &change.commit_id,
            v1::TransitionActor::Agent,
        )
        .await;
        let response = client
            .land_change(LandChangeRequest {
                actor: v1::TransitionActor::Agent.into(),
                ..land(&repo.id, &change.commit_id, 0)
            })
            .await
            .unwrap();
        assert_eq!(response.landing.unwrap().outcome(), Outcome::Queued);
        queued.push(change.change_id);
    }
    let mut landed = Vec::new();
    for change in &queued {
        let landing = finished(client, &repo.id, change).await;
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        let member = landing
            .changes
            .iter()
            .find(|member| &member.change_id == change)
            .unwrap();
        landed.push(member.landed_commit_id.clone());
    }
    let head = head_of(client, &repo.id, "main").await;
    let commits: Vec<&str> = landed.iter().map(String::as_str).collect();
    let reverted = client
        .revert_change(revert(&repo.id, &head, &commits))
        .await
        .unwrap();
    let change = reverted.change.unwrap();
    assert!(
        change
            .description
            .starts_with("Revert 2 changes landed together"),
        "{}",
        change.description
    );
    assert_eq!(change.parent_commit_ids, std::slice::from_ref(&head));
    for path in ["one.txt", "two.txt"] {
        assert_eq!(
            file_at(client, &repo.id, &change.commit_id, path).await,
            None
        );
    }
    let mut newest_first = landed.clone();
    newest_first.reverse();
    assert_eq!(reverted.reverted_commit_ids, newest_first);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_after_the_revert_is_finished_at_start() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    setup(client, &repo, POLICY, &[]).await;
    let a = land_one(client, &repo.id, &[("a.txt", "a\n")], "A").await;
    let repo_id = repo.id.parse().unwrap();
    let change_id: reef_lib::jj::ChangeIdHex = "0123456789abcdef0123456789abcdef".parse().unwrap();
    let row = reef_daemon::db::TransitionRow {
        repo_id,
        id: "trn_00000000000000c1".to_owned(),
        seq: None,
        committed: false,
        change_id: change_id.to_string(),
        commit_id: String::new(),
        from_state: "draft".to_owned(),
        to_state: "proposed".to_owned(),
        cause: "request".to_owned(),
        round: 1,
        reason: None,
        superseded_by: None,
        destination: Some("main".to_owned()),
        undoes_operation_id: None,
        undoes_transition_id: None,
        operation_id: None,
        operation_collected: false,
        agent: None,
        actor: "human".to_owned(),
        identity_id: None,
        identity_name: None,
        session_id: None,
        remote_token: None,
        remote_token_name: None,
        created_at: reef_daemon::model::Timestamp::now(),
        recorded_at: None,
        dependency_change_id: None,
        dependency_event: None,
        web_session: None,
    };
    daemon
        .handle
        .state()
        .db
        .insert_pending_transition(&row)
        .unwrap();
    let record = reef_lib::jj::lifecycle::TransitionRecord {
        id: row.id.clone(),
        change: change_id.to_string(),
        commit: String::new(),
        from: reef_lib::jj::lifecycle::LifecycleState::Draft,
        to: reef_lib::jj::lifecycle::LifecycleState::Proposed,
        cause: reef_lib::jj::lifecycle::TransitionCause::Request,
        round: 1,
        reason: String::new(),
        superseded_by: String::new(),
        destination: "main".to_owned(),
        undoes: String::new(),
        dependency: String::new(),
        dependency_event: String::new(),
    };
    let root = repo.root.clone();
    let (head, id) = (a.clone(), change_id.clone());
    let commit = tokio::task::spawn_blocking(move || {
        pollster::block_on(async {
            let mut jj = reef_lib::jj::Repo::open(&root, &test_settings())
                .await
                .unwrap();
            let plan = reef_lib::jj::revert::plan(
                &jj.readonly(),
                "main",
                &head,
                std::slice::from_ref(&head),
                Some(&id),
            )
            .await
            .unwrap();
            let mut meta = reef_lib::jj::OpMeta::new(
                reef_lib::jj::OpKind::Revert,
                "reef: revert 1 commit onto main",
            );
            meta.transitions = vec![record];
            jj.revert_on(&plan, "Revert \"A\"\n", &meta)
                .await
                .unwrap()
                .commit_id
        })
    })
    .await
    .unwrap();

    let daemon = daemon.restart().await;
    let state = daemon.handle.state();
    assert_eq!(state.db.pending_transitions().unwrap(), Vec::new());
    let committed = state.db.transition(repo_id, &row.id).unwrap().unwrap();
    assert_eq!(committed.commit_id, commit.as_str());
    let read = change_at(&daemon.client, &repo.id, commit.as_str()).await;
    assert_eq!(read.lifecycle.unwrap().state(), State::Proposed);
    daemon.stop().await;
}

// S-355: the write checks the destination's head again, so a landing
// between the handler's read and the write refuses the revert, writes
// nothing and leaves no pending row.
#[tokio::test(flavor = "multi_thread")]
async fn a_head_that_moves_before_the_write_is_refused() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    setup(client, &repo, POLICY, &[]).await;
    let a = land_one(client, &repo.id, &[("a.txt", "a\n")], "A").await;
    land_one(client, &repo.id, &[("b.txt", "b\n")], "B").await;
    let before = head_operation(client, &repo.id).await;
    let state = daemon.handle.state();
    let refused = reef_daemon::lifecycle::revert::revert(
        state,
        reef_daemon::lifecycle::revert::RevertRequest {
            repo: repo.id.parse().unwrap(),
            destination: "main".to_owned(),
            expected: a.clone(),
            commits: vec![a.clone()],
            change_id: "0123456789abcdef0123456789abcdef".parse().unwrap(),
            description: "Revert \"A\"\n".to_owned(),
            agent: None,
            propose: Some(reef_daemon::lifecycle::revert::Proposal {
                reason: String::new(),
                actor: None,
                remote: None,
                scope: ("reef-test@example.com".to_owned(), repo.root.clone()),
            }),
        },
        None,
    )
    .await
    .unwrap_err();
    assert!(
        format!("{refused:?}").contains("Moved"),
        "the destination moved: {refused:?}"
    );
    assert_eq!(head_operation(client, &repo.id).await, before);
    assert_eq!(state.db.pending_transitions().unwrap(), Vec::new());
    daemon.stop().await;
}

// Review of #475, F1 and F3: reverting the newest landing makes the tree
// the destination had before it, which still carries that landing's
// passing checks. They count, but the revert lands only with a person's
// touch on its own commit, so it does not land on them alone.
#[tokio::test(flavor = "multi_thread")]
async fn the_newest_landings_revert_does_not_land_on_old_evidence() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    setup(client, &repo, POLICY, &[]).await;
    land_one(client, &repo.id, &[("a.txt", "a\n")], "A").await;
    let b = land_one(client, &repo.id, &[("security.txt", "fix\n")], "Fix").await;
    let change = client
        .revert_change(revert(&repo.id, &b, &[&b]))
        .await
        .unwrap()
        .change
        .unwrap();
    let landing = client
        .land_change(land(&repo.id, &change.commit_id, 60_000))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(landing.outcome(), Outcome::Blocked, "{landing:#?}");
    assert_eq!(landing.reason(), Reason::Revert);
    assert_eq!(
        landing.changes[0].evaluation.as_ref().unwrap().decision(),
        v1::PolicyDecision::Allow,
        "the old tree's checks still count"
    );
    assert_eq!(head_of(client, &repo.id, "main").await, b);
    assert_eq!(
        file_at(client, &repo.id, "main", "security.txt")
            .await
            .as_deref(),
        Some("fix\n")
    );
    daemon.stop().await;
}

// #477 (S-354, the issue's comment): a revert built by hand is an ordinary
// change, so any sign-off its policy asks for must be given on its own diff.
// Its own tree is the newest landing's predecessor, which carries that
// landing's sign-off and lint: the lint counts, its sign-off was never given
// on this change. On `main` this test landed.
#[tokio::test(flavor = "multi_thread")]
async fn the_newest_landings_hand_built_revert_needs_a_new_signoff() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    setup(client, &repo, REVIEWED, &[]).await;
    let w = land_reviewed(client, &repo.id, &[("a.txt", "a\n")], "W").await;
    let x = land_reviewed(client, &repo.id, &[("x.txt", "x\n")], "X").await;
    let w_tree = change_at(client, &repo.id, &w).await.tree_id;

    // The revert, built by hand on x's landed commit: it restores the files
    // x changed, so its tree is w's landed tree.
    let revert = client
        .edit_files(EditFilesRequest {
            repo: repo.id.clone(),
            target: Some(edit_files_request::Target::NewOn(x.clone())),
            edits: vec![FileEdit {
                path: "x.txt".to_owned(),
                action: Some(file_edit::Action::Delete(v1::FileDelete {})),
                executable: None,
            }],
            description: Some("Revert \"X\" by hand".to_owned()),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(revert.tree_id, w_tree, "the revert is at w's tree");
    assert_eq!(head_of(client, &repo.id, "main").await, x);
    propose(
        client,
        &repo.id,
        &revert.commit_id,
        v1::TransitionActor::Unspecified,
    )
    .await;

    let landing = client
        .land_change(land(&repo.id, &revert.commit_id, 60_000))
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(landing.outcome(), Outcome::Blocked, "{landing:#?}");
    assert_eq!(landing.reason(), Reason::Policy, "{landing:#?}");
    let evaluation = landing.changes[0].evaluation.as_ref().unwrap();
    assert_eq!(
        evaluation
            .rules
            .iter()
            .find(|rule| rule.name == "review")
            .map(v1::PolicyRuleResult::status),
        Some(v1::PolicyRuleStatus::Unsatisfied),
        "{evaluation:#?}"
    );
    assert_eq!(
        evaluation
            .rules
            .iter()
            .find(|rule| rule.name == "checks")
            .map(v1::PolicyRuleResult::status),
        Some(v1::PolicyRuleStatus::Satisfied),
        "w's lint describes the tree: {evaluation:#?}"
    );
    let unbound = &evaluation.unbound[0];
    assert_eq!(
        (
            unbound.kind.as_str(),
            unbound.commit_id.as_str(),
            unbound.why.as_str()
        ),
        ("signoff", "", "no_link"),
        "w's sign-off was linked to w: {evaluation:#?}"
    );
    assert_eq!(head_of(client, &repo.id, "main").await, x);
    daemon.stop().await;
}
