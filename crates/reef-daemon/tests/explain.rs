//! Audit and explain (R3.37): `ExplainLines` and `ExplainChanges` join a
//! line's commit to its change's provenance, declared instruction hashes,
//! landing and pinned evidence, and `QueryChanges.models` filters through
//! provenance.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::large_futures,
    reason = "test helpers outside #[test] fns; a panic is the failure report, and the daemon client's answers are large"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::v1::{
    self, AbandonChangeRequest, AddEvidenceRequest, ChangeOutcome, CreateCommentRequest,
    CreateIdentityRequest, CreateWorkspaceRequest, DeclareProvenanceRequest, DescribeChangeRequest,
    EditFilesRequest, ExplainChangesRequest, ExplainLinesRequest, FileEdit, GetChangeRequest,
    GetLandingRequest, IdentityKind as Kind, LandChangeRequest, LandingOutcome as Outcome,
    ProvenanceDeclaration, QueryChangesRequest, TransitionChangeRequest, create_workspace_request,
    edit_files_request, file_edit,
};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots, test_settings};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::Map;
use sha2::{Digest as _, Sha256};

const OWNER: &str = "tester@host";

const BASE: &str = "def parse(x):\n    return x\n\ndef render(y):\n    return y\n";
const X_CONTENT: &str = "def parse(x):\n    return x.strip()\n\ndef render(y):\n    return y\n";
const Y_FIRST: &str = "def parse(x):\n    return x.strip()\n\ndef render(y):\n    return str(y)\n";
const Y_MIDDLE: &str =
    "def parse(x):\n    return x.strip()\n\ndef render(y):\n    return str(y)  # none\n";
const Y_CONTENT: &str = "def parse(x):\n    return x.strip()\n\ndef render(y):\n    return \"\" if y is None else str(y)\n";
const INSTRUCTION: &str = "also handle None";

/// A policy whose landing checks the proposal and needs alice's sign-off on
/// the Python file.
fn policy() -> String {
    r#"
version = 1

[owners]
identities = ["alice"]

[[signoff]]
name = "review"
paths = ["lib.py"]
identities = ["alice"]

[landing]
checks = "proposal"
"#
    .to_owned()
}

async fn fixture_with(
    configure: impl FnOnce(&mut reef_daemon::config::Config),
) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
        configure(config);
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

async fn fixture() -> (TestDaemon, SyntheticRepo) {
    fixture_with(|_| {}).await
}

fn reason(error: &ClientError) -> String {
    match error {
        ClientError::Rpc { reason, .. } => reason.clone(),
        other => panic!("{other:?}"),
    }
}

fn rpc(error: &ClientError) -> (String, BTreeMap<String, String>) {
    match error {
        ClientError::Rpc {
            reason, metadata, ..
        } => (reason.clone(), metadata.clone()),
        other => panic!("{other:?}"),
    }
}

async fn change_at_ws(client: &Client, repo: &str, workspace: &str, revision: &str) -> v1::Change {
    client
        .get_change(GetChangeRequest {
            repo: repo.to_owned(),
            workspace: workspace.to_owned(),
            revision: revision.to_owned(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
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

async fn bookmark(repo: &SyntheticRepo, name: &str, commit: &str) {
    let (root, name, commit) = (repo.root.clone(), name.to_owned(), commit.to_owned());
    tokio::task::spawn_blocking(move || {
        use jj_lib::backend::CommitId;
        use jj_lib::default_backend_factories::{
            default_backend_factories, default_working_copy_factories,
        };
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        let settings = test_settings();
        let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
            .create(&root)
            .unwrap()
            .load(
                &settings,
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

/// `alice`, and `main` with the policy and `BASE` on a base commit.
async fn setup(client: &Client, repo: &SyntheticRepo) -> v1::Change {
    client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            display_name: "Alice Example".to_owned(),
            email: "alice@example.com".to_owned(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let main = commit_on(
        client,
        &repo.id,
        "root()",
        &[
            ("README.md", "base\n"),
            ("lib.py", BASE),
            ("reef-policy.toml", &policy()),
        ],
        "base",
    )
    .await;
    bookmark(repo, "main", &main.commit_id).await;
    main
}

async fn propose(client: &Client, repo: &str, commit: &str) {
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.to_owned(),
            revision: commit.to_owned(),
            to: v1::LifecycleState::Proposed.into(),
            actor: v1::TransitionActor::Agent.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
}

async fn land(client: &Client, repo: &str, commit: &str) -> v1::Landing {
    propose(client, repo, commit).await;
    client
        .land_change(LandChangeRequest {
            repo: repo.to_owned(),
            revision: commit.to_owned(),
            wait_ms: 60_000,
            actor: v1::TransitionActor::Agent.into(),
            ..LandChangeRequest::default()
        })
        .await
        .unwrap()
        .landing
        .unwrap()
}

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

async fn sign_off(client: &Client, repo: &str, tree: &str) {
    let key: SigningKey = client
        .issue_session_key("alice", Actor::Human, None, "")
        .await
        .unwrap()
        .signing_key;
    let started = SystemTime::now();
    let claim = Claim {
        kind: "signoff".to_owned(),
        result: Verdict::Pass,
        target: None,
        started_on: started,
        finished_on: started + Duration::from_secs(1),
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

/// A workspace on a new change on `on`, with its declared context.
async fn workspace(
    client: &Client,
    repo: &str,
    on: &str,
    model: &str,
    task: &str,
) -> v1::Workspace {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: OWNER.to_owned(),
            start: Some(create_workspace_request::Start::NewOn(on.to_owned())),
            provenance: Some(ProvenanceDeclaration {
                model: Some(model.to_owned()),
                task: Some(task.to_owned()),
                ..ProvenanceDeclaration::default()
            }),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

async fn write_workspace(client: &Client, ws: &v1::Workspace, content: &str) {
    let path = Path::new(&ws.path).join("lib.py");
    std::fs::write(path, content).unwrap();
    client.snapshot_workspace("", &ws.id, "").await.unwrap();
}

async fn describe(client: &Client, repo: &str, ws: &v1::Workspace, text: &str) -> v1::Change {
    client
        .describe_change(DescribeChangeRequest {
            repo: repo.to_owned(),
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            description: text.to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

fn sha256(text: &str) -> String {
    use std::fmt::Write as _;

    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in hasher.finalize() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn reverse_hex(change: &str) -> String {
    change
        .parse::<reef_lib::jj::ChangeIdHex>()
        .unwrap()
        .reverse_hex()
}

fn ms_after(by: Duration) -> prost_types::Timestamp {
    let at = SystemTime::now() + by;
    let since = at.duration_since(UNIX_EPOCH).unwrap();
    prost_types::Timestamp {
        seconds: i64::try_from(since.as_secs()).unwrap(),
        nanos: i32::try_from(since.subsec_nanos()).unwrap(),
    }
}

async fn query(
    client: &Client,
    repo: &str,
    models: Vec<&str>,
    since: Option<prost_types::Timestamp>,
) -> v1::QueryChangesResponse {
    client
        .query_changes(QueryChangesRequest {
            repo: repo.to_owned(),
            models: models.into_iter().map(str::to_owned).collect(),
            since,
            include_empty: true,
            ..QueryChangesRequest::default()
        })
        .await
        .unwrap()
}

struct Scene {
    base: v1::Change,
    x: v1::Change,
    y: v1::Change,
    x_landed: String,
    y_landed: String,
}

/// The brief's scene: a base written outside Reef, X changing line 2, and Y
/// changing line 5 under an instruction comment.
async fn scene(daemon: &TestDaemon, repo: &SyntheticRepo) -> Scene {
    let client = &daemon.client;
    let base = setup(client, repo).await;

    let x_ws = workspace(client, &repo.id, "main", "m-x", "T-1").await;
    write_workspace(client, &x_ws, X_CONTENT).await;
    let x = describe(client, &repo.id, &x_ws, "strip x").await;
    let x_tree = change_at(client, &repo.id, &x.commit_id).await.tree_id;
    sign_off(client, &repo.id, &x_tree).await;
    land(client, &repo.id, &x.commit_id).await;
    let x_landed = finished(client, &repo.id, &x.change_id).await;
    let x_commit = x_landed
        .changes
        .iter()
        .find(|change| change.change_id == x.change_id)
        .unwrap()
        .landed_commit_id
        .clone();

    let y_ws = workspace(client, &repo.id, "main", "m-y", "T-2").await;
    write_workspace(client, &y_ws, Y_FIRST).await;
    let first = change_at_ws(client, &repo.id, &y_ws.id, "@").await;
    client
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            revision: first.commit_id.clone(),
            kind: v1::CommentKind::Instruction.into(),
            text: INSTRUCTION.to_owned(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap();
    client
        .declare_provenance(DeclareProvenanceRequest {
            workspace: y_ws.id.clone(),
            declaration: Some(ProvenanceDeclaration {
                instruction_sha256: Some(sha256(INSTRUCTION)),
                ..ProvenanceDeclaration::default()
            }),
            ..DeclareProvenanceRequest::default()
        })
        .await
        .unwrap();
    write_workspace(client, &y_ws, Y_MIDDLE).await;
    write_workspace(client, &y_ws, Y_CONTENT).await;
    let y = describe(client, &repo.id, &y_ws, "handle None").await;
    let y_tree = change_at(client, &repo.id, &y.commit_id).await.tree_id;
    sign_off(client, &repo.id, &y_tree).await;
    land(client, &repo.id, &y.commit_id).await;
    let y_landed = finished(client, &repo.id, &y.change_id).await;
    let y_commit = y_landed
        .changes
        .iter()
        .find(|change| change.change_id == y.change_id)
        .unwrap()
        .landed_commit_id
        .clone();

    Scene {
        base,
        x,
        y,
        x_landed: x_commit,
        y_landed: y_commit,
    }
}

async fn lines(
    client: &Client,
    repo: &str,
    request: ExplainLinesRequest,
) -> v1::ExplainLinesResponse {
    client
        .explain_lines(ExplainLinesRequest {
            repo: repo.to_owned(),
            ..request
        })
        .await
        .unwrap()
}

// 5, 8.
#[expect(
    clippy::too_many_lines,
    reason = "the answer's three changes, then one range's answer"
)]
#[tokio::test(flavor = "multi_thread")]
async fn explain_lines_names_each_change() {
    let (daemon, repo) = fixture().await;
    let scene = scene(&daemon, &repo).await;
    let answer = lines(
        &daemon.client,
        &repo.id,
        ExplainLinesRequest {
            revision: "main".to_owned(),
            path: "lib.py".to_owned(),
            ..ExplainLinesRequest::default()
        },
    )
    .await;
    assert_eq!(answer.line_count, 5);
    let spans: Vec<_> = answer
        .spans
        .iter()
        .map(|span| (span.start_line, span.end_line, span.change_id.as_str()))
        .collect();
    assert_eq!(
        spans,
        vec![
            (1, 1, scene.base.change_id.as_str()),
            (2, 2, scene.x.change_id.as_str()),
            (3, 4, scene.base.change_id.as_str()),
            (5, 5, scene.y.change_id.as_str()),
        ]
    );
    assert_eq!(answer.changes_total, 3);
    assert_eq!(
        answer
            .changes
            .iter()
            .map(|change| change.change_id.as_str())
            .collect::<Vec<_>>(),
        vec![
            scene.base.change_id.as_str(),
            scene.x.change_id.as_str(),
            scene.y.change_id.as_str(),
        ]
    );
    let x = answer
        .changes
        .iter()
        .find(|change| change.change_id == scene.x.change_id)
        .unwrap();
    assert_eq!(x.commit_id, scene.x_landed);
    assert_eq!(x.outcome(), ChangeOutcome::Landed);
    let provenance = x.provenance.as_ref().unwrap();
    assert_eq!(
        provenance
            .latest_record
            .as_ref()
            .unwrap()
            .context
            .as_ref()
            .unwrap()
            .model,
        "m-x"
    );
    assert_eq!(
        provenance
            .latest_record
            .as_ref()
            .unwrap()
            .context
            .as_ref()
            .unwrap()
            .task,
        "T-1"
    );
    assert_eq!(x.landing.as_ref().unwrap().changes.len(), 1);
    assert_eq!(
        x.landing.as_ref().unwrap().changes[0].change_id,
        scene.x.change_id
    );
    let base = answer
        .changes
        .iter()
        .find(|change| change.change_id == scene.base.change_id)
        .unwrap();
    assert!(base.provenance.is_none());
    assert!(base.landing.is_none());
    assert_eq!(
        base.author.as_ref().unwrap().email,
        scene.base.author.as_ref().unwrap().email
    );

    let one = lines(
        &daemon.client,
        &repo.id,
        ExplainLinesRequest {
            revision: "main".to_owned(),
            path: "lib.py".to_owned(),
            start_line: 5,
            include_text: true,
            ..ExplainLinesRequest::default()
        },
    )
    .await;
    assert_eq!(one.spans.len(), 1);
    assert_eq!(one.changes.len(), 1);
    assert_eq!(one.changes[0].change_id, scene.y.change_id);
    assert!(one.spans[0].text.contains("str(y)"));
}

// 6.
#[tokio::test(flavor = "multi_thread")]
async fn an_instruction_carries_its_comment() {
    let (daemon, repo) = fixture().await;
    let scene = scene(&daemon, &repo).await;
    let answer = lines(
        &daemon.client,
        &repo.id,
        ExplainLinesRequest {
            revision: "main".to_owned(),
            path: "lib.py".to_owned(),
            ..ExplainLinesRequest::default()
        },
    )
    .await;
    let y = answer
        .changes
        .iter()
        .find(|change| change.change_id == scene.y.change_id)
        .unwrap();
    assert_eq!(y.instructions.len(), 1);
    let instruction = &y.instructions[0];
    assert_eq!(instruction.sha256, sha256(INSTRUCTION));
    assert!(instruction.records >= 1);
    let comment = instruction.comment.as_ref().unwrap();
    assert_eq!(comment.text, INSTRUCTION);
    assert_eq!(
        comment.author.as_ref().unwrap().actor(),
        v1::TransitionActor::Human
    );
    assert_eq!(y.instructions_total, 1);
    let x = answer
        .changes
        .iter()
        .find(|change| change.change_id == scene.x.change_id)
        .unwrap();
    assert_eq!(x.instructions.len(), 0);

    let bad = daemon
        .client
        .explain_lines(ExplainLinesRequest {
            repo: repo.id.clone(),
            revision: "main".to_owned(),
            path: "lib.py".to_owned(),
            start_line: 6,
            ..ExplainLinesRequest::default()
        })
        .await
        .unwrap_err();
    let (why, metadata) = rpc(&bad);
    assert_eq!(why, reef_api::error::INVALID_LINES);
    assert_eq!(metadata.get("line_count").map(String::as_str), Some("5"));
}

// 6b.
#[tokio::test(flavor = "multi_thread")]
async fn instruction_times_span_its_records() {
    use reef_daemon::db::ProvenanceFilter;

    let (daemon, repo) = fixture().await;
    let scene = scene(&daemon, &repo).await;
    let db = std::sync::Arc::clone(&daemon.handle.state().db);
    let repo_id: reef_daemon::model::RepoId = repo.id.parse().unwrap();
    let filter = ProvenanceFilter {
        change_ids: vec![scene.y.change_id.clone()],
        ..ProvenanceFilter::default()
    };
    let rows = db.list_provenance(repo_id, &filter, None, 200).unwrap();
    let records = reef_daemon::provenance::read::read_records(&db, rows, false).unwrap();
    let millis = |time: &prost_types::Timestamp| {
        time.seconds
            .saturating_mul(1000)
            .saturating_add(i64::from(time.nanos.div_euclid(1_000_000)))
    };
    let times: Vec<i64> = records
        .iter()
        .filter(|record| {
            record
                .context
                .as_ref()
                .is_some_and(|context| context.instruction_sha256 == sha256(INSTRUCTION))
        })
        .filter_map(|record| record.recorded_at.as_ref().map(millis))
        .collect();
    assert!(
        times.len() >= 2,
        "the scene writes two records with the hash"
    );
    let first = *times.iter().min().unwrap();
    let last = *times.iter().max().unwrap();

    let y = client_explanation(&daemon, &repo.id, &scene.y.change_id).await;
    let instruction = &y.instructions[0];
    assert_eq!(instruction.records, u32::try_from(times.len()).unwrap());
    assert_eq!(
        instruction.first_recorded_at.as_ref().map(millis),
        Some(first)
    );
    assert_eq!(
        instruction.last_recorded_at.as_ref().map(millis),
        Some(last)
    );
    assert!(first <= last);
}

// 7.
#[tokio::test(flavor = "multi_thread")]
async fn the_landing_pins_evidence() {
    let (daemon, repo) = fixture().await;
    let scene = scene(&daemon, &repo).await;
    let answer = lines(
        &daemon.client,
        &repo.id,
        ExplainLinesRequest {
            revision: "main".to_owned(),
            path: "lib.py".to_owned(),
            ..ExplainLinesRequest::default()
        },
    )
    .await;
    let y = answer
        .changes
        .iter()
        .find(|change| change.change_id == scene.y.change_id)
        .unwrap();
    assert_eq!(y.evidence_total, 1);
    assert_eq!(y.evidence.len(), 1);
    assert_eq!(y.evidence[0].kind, "signoff");
    assert_eq!(y.evidence[0].envelope.len(), 0);
}

// 9.
#[tokio::test(flavor = "multi_thread")]
async fn uncommitted_work_in_a_workspace() {
    let (daemon, repo) = fixture().await;
    let scene = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let ws = workspace(client, &repo.id, "main", "m-z", "T-3").await;
    std::fs::write(Path::new(&ws.path).join("lib.py"), "def parse(value):\n").unwrap();

    let frozen = lines(
        client,
        &repo.id,
        ExplainLinesRequest {
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            path: "lib.py".to_owned(),
            skip_snapshot: true,
            ..ExplainLinesRequest::default()
        },
    )
    .await;
    assert_eq!(frozen.spans[0].change_id, scene.base.change_id);

    let live = lines(
        client,
        &repo.id,
        ExplainLinesRequest {
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            path: "lib.py".to_owned(),
            ..ExplainLinesRequest::default()
        },
    )
    .await;
    let workspace_change = change_at_ws(client, &repo.id, &ws.id, "@").await;
    assert_eq!(live.spans[0].change_id, workspace_change.change_id);
    let explained = live
        .changes
        .iter()
        .find(|change| change.change_id == workspace_change.change_id)
        .unwrap();
    assert_eq!(explained.outcome(), ChangeOutcome::Open);
    assert!(explained.provenance.is_some());
}

// 10.
#[tokio::test(flavor = "multi_thread")]
async fn explain_changes_in_order() {
    let (daemon, repo) = fixture().await;
    let scene = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let answer = client
        .explain_changes(ExplainChangesRequest {
            repo: repo.id.clone(),
            change_ids: vec![
                reverse_hex(&scene.y.change_id),
                scene.x.change_id.clone(),
                scene.x.change_id.clone(),
            ],
        })
        .await
        .unwrap();
    assert_eq!(answer.changes.len(), 2);
    assert_eq!(answer.changes[0].change_id, scene.y.change_id);
    assert_eq!(answer.changes[0].commit_id, scene.y_landed);
    assert_eq!(answer.changes[1].change_id, scene.x.change_id);
    assert_eq!(answer.changes[1].commit_id, scene.x_landed);

    let ws = workspace(client, &repo.id, "main", "m-a", "T-4").await;
    std::fs::write(Path::new(&ws.path).join("gone.py"), "gone\n").unwrap();
    client.snapshot_workspace("", &ws.id, "").await.unwrap();
    let abandoned = change_at_ws(client, &repo.id, &ws.id, "@").await;
    client
        .abandon_change(AbandonChangeRequest {
            repo: repo.id.clone(),
            revision: abandoned.commit_id.clone(),
            ..AbandonChangeRequest::default()
        })
        .await
        .unwrap();
    let answer = client
        .explain_changes(ExplainChangesRequest {
            repo: repo.id.clone(),
            change_ids: vec![abandoned.change_id.clone()],
        })
        .await
        .unwrap();
    assert_eq!(answer.changes.len(), 1);
    assert_eq!(answer.changes[0].change_id, abandoned.change_id);
    assert_eq!(answer.changes[0].commit_id, "");
    assert_eq!(answer.changes[0].outcome(), ChangeOutcome::Abandoned);
    assert!(answer.changes[0].provenance.is_some());

    let too_many = client
        .explain_changes(ExplainChangesRequest {
            repo: repo.id.clone(),
            change_ids: vec![scene.x.change_id.clone(); 101],
        })
        .await
        .unwrap_err();
    let (why, metadata) = rpc(&too_many);
    assert_eq!(why, reef_api::error::INVALID_HISTORY_QUERY);
    assert_eq!(
        metadata.get("field").map(String::as_str),
        Some("change_ids")
    );

    let short = client
        .explain_changes(ExplainChangesRequest {
            repo: repo.id.clone(),
            change_ids: vec!["a".repeat(31)],
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&short), reef_api::error::INVALID_CHANGE_ID);
}

// 11.
#[tokio::test(flavor = "multi_thread")]
async fn models_filter_query_changes() {
    let (daemon, repo) = fixture_with(|config| config.file.history.enabled = true).await;
    let scene = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let all = query(client, &repo.id, vec!["m-x", "m-y"], None).await;
        if all.changes.len() >= 2 {
            let ids: Vec<_> = all.changes.iter().map(|c| c.change_id.as_str()).collect();
            assert!(ids.contains(&scene.x.change_id.as_str()));
            assert!(ids.contains(&scene.y.change_id.as_str()));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the history index never caught up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let only_y = query(client, &repo.id, vec!["m-y"], None).await;
    assert_eq!(
        only_y
            .changes
            .iter()
            .map(|change| change.change_id.as_str())
            .collect::<Vec<_>>(),
        vec![scene.y.change_id.as_str()]
    );
    let none = query(client, &repo.id, vec!["none"], None).await;
    assert_eq!(none.changes.len(), 0);
    let after = query(
        client,
        &repo.id,
        vec!["m-x", "m-y"],
        Some(ms_after(Duration::from_hours(1))),
    )
    .await;
    assert_eq!(after.changes.len(), 0);

    let grouped = client
        .query_changes(QueryChangesRequest {
            repo: repo.id.clone(),
            models: vec!["m-x".to_owned(), "m-y".to_owned()],
            group_by: vec![v1::ChangeDimension::Agent.into()],
            ..QueryChangesRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(
        grouped.groups.iter().map(|group| group.count).sum::<u32>(),
        2
    );
}

// 12.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_does_not_verify_names_no_instruction() {
    use reef_daemon::db::ProvenanceFilter;
    use rusqlite::types::Value;

    let (daemon, repo) = fixture().await;
    let scene = scene(&daemon, &repo).await;
    let db = std::sync::Arc::clone(&daemon.handle.state().db);
    let repo_id: reef_daemon::model::RepoId = repo.id.parse().unwrap();
    let filter = ProvenanceFilter {
        change_ids: vec![scene.y.change_id.clone()],
        ..ProvenanceFilter::default()
    };
    let rows = db.list_provenance(repo_id, &filter, None, 200).unwrap();
    let records = reef_daemon::provenance::read::read_records(&db, rows.clone(), false).unwrap();
    let with_hash: Vec<_> = rows
        .iter()
        .zip(&records)
        .filter(|(_, record)| {
            record
                .context
                .as_ref()
                .is_some_and(|context| context.instruction_sha256 == sha256(INSTRUCTION))
        })
        .map(|(stored, _)| stored)
        .collect();
    assert!(with_hash.len() >= 2);
    let before = client_explanation(&daemon, &repo.id, &scene.y.change_id).await;
    assert_eq!(
        before.instructions[0].records,
        u32::try_from(with_hash.len()).unwrap()
    );

    db.tamper_provenance(
        repo_id,
        &with_hash[0].row.id,
        "model",
        &Value::Text("forged".into()),
    )
    .unwrap();
    let after = client_explanation(&daemon, &repo.id, &scene.y.change_id).await;
    assert_eq!(after.provenance.as_ref().unwrap().invalid_records, 1);
    assert_eq!(
        after.instructions[0].records,
        u32::try_from(with_hash.len().saturating_sub(1)).unwrap()
    );

    for stored in &with_hash {
        db.tamper_provenance(
            repo_id,
            &stored.row.id,
            "model",
            &Value::Text("forged".into()),
        )
        .unwrap();
    }
    let empty = client_explanation(&daemon, &repo.id, &scene.y.change_id).await;
    assert_eq!(empty.instructions.len(), 0);
}

async fn client_explanation(
    daemon: &TestDaemon,
    repo: &str,
    change: &str,
) -> v1::ChangeExplanation {
    daemon
        .client
        .explain_changes(ExplainChangesRequest {
            repo: repo.to_owned(),
            change_ids: vec![change.to_owned()],
        })
        .await
        .unwrap()
        .changes
        .remove(0)
}

// 13.
#[tokio::test(flavor = "multi_thread")]
async fn without_the_history_index() {
    let (daemon, repo) = fixture().await;
    let scene = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let answer = lines(
        client,
        &repo.id,
        ExplainLinesRequest {
            revision: "main".to_owned(),
            path: "lib.py".to_owned(),
            ..ExplainLinesRequest::default()
        },
    )
    .await;
    assert_eq!(answer.changes.len(), 3);
    let explained = client
        .explain_changes(ExplainChangesRequest {
            repo: repo.id.clone(),
            change_ids: vec![scene.x.change_id.clone()],
        })
        .await
        .unwrap();
    assert_eq!(explained.changes[0].commit_id, scene.x_landed);
    let error = client
        .query_changes(QueryChangesRequest {
            repo: repo.id.clone(),
            ..QueryChangesRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&error), reef_api::error::HISTORY_DISABLED);
}

// 14.
#[tokio::test(flavor = "multi_thread")]
async fn too_large_and_missing() {
    let (daemon, repo) = fixture().await;
    let base = setup(&daemon.client, &repo).await;
    let big = "a".repeat((1 << 20) + 1);
    let big_change = commit_on(
        &daemon.client,
        &repo.id,
        &base.commit_id,
        &[("big.txt", &big)],
        "big",
    )
    .await;
    bookmark(&repo, "main", &big_change.commit_id).await;
    let error = daemon
        .client
        .explain_lines(ExplainLinesRequest {
            repo: repo.id.clone(),
            revision: "main".to_owned(),
            path: "big.txt".to_owned(),
            ..ExplainLinesRequest::default()
        })
        .await
        .unwrap_err();
    let (why, metadata) = rpc(&error);
    assert_eq!(why, reef_api::error::FILE_TOO_LARGE);
    assert_eq!(
        metadata.get("size").map(String::as_str),
        Some(((1 << 20) + 1).to_string().as_str())
    );
    let missing = daemon
        .client
        .explain_lines(ExplainLinesRequest {
            repo: repo.id.clone(),
            revision: "main".to_owned(),
            path: "missing.txt".to_owned(),
            ..ExplainLinesRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&missing), reef_api::error::PATH_NOT_FOUND);
}
