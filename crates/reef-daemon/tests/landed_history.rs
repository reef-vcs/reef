//! The landed history projection (R3.16, the brief's tests 4 to 9): a
//! summarized landing and its record; a batch's trailers, agents and
//! reviewers, with an agent's own `Reef-*` and `Reviewed-by` trailers
//! removed; `keep` and no `[history]` landing commits as written;
//! `builtin:description`; empty landings; and what a landing keeps after GC.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reef_api::v1::{
    self, AbandonChangeRequest, AddEvidenceRequest, CommentKind, CreateCommentRequest,
    CreateIdentityRequest, CreateWorkspaceRequest, DescribeChangeRequest, EditFilesRequest,
    FileEdit, GetChangeRequest, GetLandingRequest, IdentityKind as Kind, LandChangeRequest,
    LandingOutcome as Outcome, LandingReason as Reason, ListOperationsRequest,
    ListProvenanceRequest, ListTransitionsRequest, PlanUndoRequest, RebaseChangeRequest,
    RebaseMode, TransitionChangeRequest, UndoOperationRequest, create_workspace_request,
    edit_files_request, file_edit,
};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots, test_settings};
use reef_evidence::session::Actor;
use reef_evidence::{Claim, Outcome as Verdict, SigningKey, TreeDigest};
use reef_testing::synth::Preset;
use serde_json::Map;

const OWNER: &str = "tester@host";
const DAY: Duration = Duration::from_hours(24);

/// A policy whose landings are judged on submitted trees, batched up to
/// three with a wait of `wait`, with `history` after it. Changes under
/// `signed/` need alice's sign-off.
fn policy(wait: &str, history: &str) -> String {
    format!(
        r#"
version = 1

[owners]
identities = ["alice"]

[[signoff]]
name = "review"
paths = ["signed/**"]
identities = ["alice"]

[landing]
checks = "proposal"
batch_max = 3
batch_wait = "{wait}"
{history}"#
    )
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
    let (name, commit) = (name.to_owned(), commit.to_owned());
    by_hand(repo, "bookmark set", move |tx| {
        use jj_lib::backend::CommitId;
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        tx.set_local_bookmark_target(
            RefName::new(&name),
            RefTarget::normal(CommitId::try_from_hex(&commit).unwrap()),
        );
    })
    .await;
}

/// Writes `edit` from outside the daemon in one operation described
/// `description`, as the jj CLI would.
async fn by_hand(
    repo: &SyntheticRepo,
    description: &str,
    edit: impl FnOnce(&mut jj_lib::repo::MutableRepo) + Send + 'static,
) {
    let (root, description) = (repo.root.clone(), description.to_owned());
    tokio::task::spawn_blocking(move || {
        use jj_lib::default_backend_factories::{
            default_backend_factories, default_working_copy_factories,
        };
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
        edit(tx.repo_mut());
        pollster::block_on(tx.commit(description)).unwrap();
    })
    .await
    .unwrap();
}

/// `alice`, a person with an email, and `main` with `policy` on a base.
async fn setup(client: &Client, repo: &SyntheticRepo, policy: &str) -> v1::Change {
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
        &[("README.md", "base\n"), ("reef-policy.toml", policy)],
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
            // An agent's, so `batch_wait` fills the batch: an anonymous
            // request is a person's and does not wait (R3.21).
            actor: v1::TransitionActor::Agent.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
}

/// Proposes and asks to land `commit`, waiting `wait_ms`.
async fn land(client: &Client, repo: &str, commit: &str, wait_ms: u32) -> v1::Landing {
    propose(client, repo, commit).await;
    client
        .land_change(LandChangeRequest {
            repo: repo.to_owned(),
            revision: commit.to_owned(),
            wait_ms,
            actor: v1::TransitionActor::Agent.into(),
            ..LandChangeRequest::default()
        })
        .await
        .unwrap()
        .landing
        .unwrap()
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

/// Alice's sign-off on `at`'s tree, linked to its commit.
async fn sign_off(client: &Client, repo: &str, at: &v1::Change) {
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
                .sign(&TreeDigest::git(&at.tree_id).unwrap(), &key)
                .unwrap()
                .to_bytes(),
            public_key: key.public_key().spki().to_vec(),
            revision: at.commit_id.clone(),
        })
        .await
        .unwrap();
}

/// A workspace on a new change on `on`, with `file` written and
/// snapshotted (a provenance record) and described `description`; its
/// change.
async fn workspace_change(
    client: &Client,
    repo: &str,
    on: &str,
    file: &str,
    description: &str,
) -> (v1::Workspace, v1::Change) {
    let ws = client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: OWNER.to_owned(),
            start: Some(create_workspace_request::Start::NewOn(on.to_owned())),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    let path = Path::new(&ws.path).join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "agent\n").unwrap();
    let snapshot = client.snapshot_workspace("", &ws.id, "").await.unwrap();
    assert!(snapshot.changed);
    let described = client
        .describe_change(DescribeChangeRequest {
            repo: repo.to_owned(),
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            description: description.to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap();
    let change = described.change.unwrap();
    (ws, change)
}

/// Unix milliseconds `ago` before now.
fn ms_ago(ago: Duration) -> i64 {
    let at = SystemTime::now() - ago;
    i64::try_from(at.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

// 4 and 7. A summarized landing: the description with its own sign-off
// kept and the default trailers appended, the same change and tree, the
// record; an undescribed change is blocked by builtin:description.
#[tokio::test(flavor = "multi_thread")]
async fn summarized_landing() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("0s", "[history]\n")).await;
    let change = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("a.txt", "a\n")],
        "Fix the parser\n\nSigned-off-by: A B <a@b>\n",
    )
    .await;
    let landing = land(client, &repo.id, &change.commit_id, 60_000).await;
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let history = landing.history.clone().unwrap();
    assert_eq!(history.message, "summary");
    assert_eq!(history.trailers, ["change", "landing"]);
    let landed = &landing.changes[0];
    assert!(landed.summarized && !landed.rebased);
    assert_ne!(landed.landed_commit_id, change.commit_id);
    assert_eq!(landed.landed_tree_id, change.tree_id);
    let head = change_at(client, &repo.id, "main").await;
    assert_eq!(head.commit_id, landed.landed_commit_id);
    assert_eq!(head.change_id, change.change_id);
    assert_eq!(head.tree_id, change.tree_id);
    assert_eq!(
        head.description,
        format!(
            "Fix the parser\n\nSigned-off-by: A B <a@b>\nReef-Change: {}\nReef-Landing: {}\n",
            change.change_id, landing.id
        )
    );
    // The queued commit is still readable through the operation log.
    let queued = change_at(client, &repo.id, &change.commit_id).await;
    assert!(queued.hidden);
    assert_eq!(
        queued.description,
        "Fix the parser\n\nSigned-off-by: A B <a@b>\n"
    );
    // The land is one operation, which undo refuses.
    let error = client
        .undo_operation(UndoOperationRequest {
            repo: repo.id.clone(),
            operation_id: landing.operation_id.clone(),
            ..UndoOperationRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "OPERATION_NOT_UNDOABLE");

    // No description: the gate blocks it under `summary`.
    let bare = commit_on(client, &repo.id, &head.commit_id, &[("b.txt", "b\n")], "").await;
    let blocked = land(client, &repo.id, &bare.commit_id, 60_000).await;
    assert_eq!(blocked.outcome(), Outcome::Blocked, "{blocked:#?}");
    assert_eq!(blocked.reason(), Reason::Policy);
    let rule = blocked.changes[0]
        .evaluation
        .as_ref()
        .unwrap()
        .rules
        .iter()
        .find(|rule| rule.name == "builtin:description")
        .cloned()
        .unwrap();
    assert_eq!(rule.status(), v1::PolicyRuleStatus::Unsatisfied);
    assert!(rule.message.contains("reef describe"), "{}", rule.message);
    daemon.stop().await;
}

// 5. A batch of three, each its own commit with every trailer set: the
// batch, the agent of a workspace's change, a reviewer; forged trailers
// gone.
#[tokio::test(flavor = "multi_thread")]
async fn batch_projection() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(
        client,
        &repo,
        &policy(
            "5s",
            "[history]\ntrailers = [\"change\", \"landing\", \"agents\", \"signoffs\"]\n",
        ),
    )
    .await;
    let (_ws, agents) = workspace_change(
        client,
        &repo.id,
        &main.commit_id,
        "w.txt",
        "From a workspace\n\nReef-Landing: lnd_forged\nReviewed-by: Mallory <m@x>\n",
    )
    .await;
    let plain = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("p.txt", "p\n")],
        "Plain",
    )
    .await;
    let signed = commit_on(
        client,
        &repo.id,
        &main.commit_id,
        &[("signed/s.txt", "s\n")],
        "Signed",
    )
    .await;
    sign_off(client, &repo.id, &signed).await;
    for change in [&agents, &plain, &signed] {
        let queued = land(client, &repo.id, &change.commit_id, 0).await;
        assert_eq!(queued.outcome(), Outcome::Queued, "{queued:#?}");
    }
    let mut batch = None;
    let mut descriptions = Vec::new();
    for change in [&agents, &plain, &signed] {
        let landing = finished(client, &repo.id, &change.change_id).await;
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        assert!(landing.changes[0].summarized);
        assert_eq!(
            landing.history.as_ref().unwrap().trailers,
            ["change", "landing", "agents", "signoffs"]
        );
        let batch_id = batch.get_or_insert_with(|| landing.batch_id.clone());
        assert_eq!(*batch_id, landing.batch_id, "one batch");
        let landed = change_at(client, &repo.id, &landing.changes[0].landed_commit_id).await;
        assert_eq!(landed.change_id, change.change_id);
        assert!(
            landed
                .description
                .contains(&format!("\nReef-Batch: {batch_id}\n")),
            "{}",
            landed.description
        );
        assert!(
            landed
                .description
                .contains(&format!("Reef-Landing: {}\n", landing.id))
        );
        descriptions.push(landed.description);
    }
    assert!(
        descriptions[0].starts_with("From a workspace\n\nReef-Change: "),
        "{}",
        descriptions[0]
    );
    assert!(
        descriptions[0].contains("\nReef-Agent: "),
        "{}",
        descriptions[0]
    );
    assert!(!descriptions[0].contains("lnd_forged") && !descriptions[0].contains("Mallory"));
    assert!(
        !descriptions[1].contains("Reef-Agent"),
        "{}",
        descriptions[1]
    );
    assert!(
        descriptions[2].ends_with("Reviewed-by: Alice Example <alice@example.com>\n"),
        "{}",
        descriptions[2]
    );
    daemon.stop().await;
}

// 6 and 7. With no `[history]`, and with `keep`, a fast-forward lands its
// queued commit unchanged, and a change needs no description.
#[tokio::test(flavor = "multi_thread")]
async fn keep_and_no_table() {
    for history in ["", "[history]\nmessage = \"keep\"\n"] {
        let (daemon, repo) = fixture().await;
        let client = &daemon.client;
        let main = setup(client, &repo, &policy("0s", history)).await;
        let change = commit_on(client, &repo.id, &main.commit_id, &[("a.txt", "a\n")], "").await;
        let landing = land(client, &repo.id, &change.commit_id, 60_000).await;
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        assert_eq!(landing.history.as_ref().unwrap().message, "keep");
        assert_eq!(
            landing.history.as_ref().unwrap().trailers,
            Vec::<String>::new()
        );
        assert!(!landing.changes[0].summarized);
        assert_eq!(landing.changes[0].landed_commit_id, change.commit_id);
        daemon.stop().await;
    }
}

// 8. Two proposals with the same edit in one batch: the first lands, the
// second returns `empty`; a third with the same edit is blocked at the
// gate.
#[tokio::test(flavor = "multi_thread")]
async fn empty_member() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("3s", "")).await;
    let edit = [("same.txt", "same\n")];
    let first = commit_on(client, &repo.id, &main.commit_id, &edit, "First").await;
    let second = commit_on(client, &repo.id, &main.commit_id, &edit, "Second").await;
    for change in [&first, &second] {
        let queued = land(client, &repo.id, &change.commit_id, 0).await;
        assert_eq!(queued.outcome(), Outcome::Queued, "{queued:#?}");
    }
    let landed = finished(client, &repo.id, &first.change_id).await;
    assert_eq!(landed.outcome(), Outcome::Landed, "{landed:#?}");
    let returned = finished(client, &repo.id, &second.change_id).await;
    assert_eq!(returned.outcome(), Outcome::Dequeued, "{returned:#?}");
    assert_eq!(returned.reason(), Reason::Empty);
    assert!(
        returned.message.contains("already on main"),
        "{returned:#?}"
    );
    let state = change_at(client, &repo.id, &second.commit_id).await;
    assert_eq!(
        state.lifecycle.unwrap().state(),
        v1::LifecycleState::Proposed
    );

    let third = commit_on(client, &repo.id, &main.commit_id, &edit, "Third").await;
    let blocked = land(client, &repo.id, &third.commit_id, 60_000).await;
    assert_eq!(blocked.outcome(), Outcome::Blocked, "{blocked:#?}");
    assert_eq!(blocked.reason(), Reason::Empty);
    daemon.stop().await;
}

// 9. After GC drops the land operation, the record, the change's provenance
// and its evidence pins are still there.
#[tokio::test(flavor = "multi_thread")]
async fn history_after_gc() {
    let (daemon, repo) = fixture_with(|config| {
        config.file.gc.undo_window = Duration::ZERO;
        config.file.provenance.retention = DAY;
        config.file.provenance.compact_after = DAY;
        config.file.evidence.retention = DAY;
    })
    .await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("0s", "[history]\n")).await;
    let (ws, change) = workspace_change(
        client,
        &repo.id,
        &main.commit_id,
        "signed/w.txt",
        "From a workspace",
    )
    .await;
    sign_off(client, &repo.id, &change).await;
    let landing = land(client, &repo.id, &change.commit_id, 60_000).await;
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    assert!(landing.changes[0].summarized);
    let pinned = landing.changes[0].pinned_evidence_ids.clone();
    assert_eq!(pinned.len(), 1, "{landing:#?}");
    client
        .release_workspace("", &ws.id, false, false)
        .await
        .unwrap();
    let records = async || {
        client
            .list_provenance(
                ListProvenanceRequest {
                    repo: repo.id.clone(),
                    change_ids: vec![change.change_id.clone()],
                    ..ListProvenanceRequest::default()
                },
                0,
            )
            .await
            .unwrap()
            .items
            .len()
    };
    assert!(records().await > 0);
    {
        let conn = rusqlite::Connection::open(daemon.state_dir().join("reef.sqlite3")).unwrap();
        conn.execute(
            "UPDATE provenance SET recorded_at = ?1 WHERE change_id = ?2",
            rusqlite::params![ms_ago(30 * DAY), change.change_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE evidence SET added_at = ?1",
            rusqlite::params![ms_ago(30 * DAY)],
        )
        .unwrap();
    }
    let reports = client
        .collect_garbage(&repo.id, false)
        .await
        .unwrap()
        .reports;
    assert_eq!(reports[0].provenance_error, "", "{reports:?}");
    assert_eq!(reports[0].evidence_error, "", "{reports:?}");
    let after = client
        .get_landing(GetLandingRequest {
            repo: repo.id.clone(),
            id: landing.id.clone(),
            ..GetLandingRequest::default()
        })
        .await
        .unwrap()
        .landing
        .unwrap();
    assert!(after.operation_collected, "{after:#?}");
    assert_eq!(after.changes[0].queued_commit_id, change.commit_id);
    assert_eq!(
        after.changes[0].landed_commit_id,
        landing.changes[0].landed_commit_id
    );
    assert!(after.changes[0].summarized);
    assert_eq!(after.history, landing.history);
    assert_eq!(after.changes[0].pinned_evidence_ids, pinned);
    assert!(client.get_evidence(&repo.id, &pinned[0]).await.is_ok());
    assert!(records().await > 0, "the landed change's provenance stays");
    daemon.stop().await;
}

/// A new commit on `on` writing `path`, described `description`, and the
/// id of the operation that made it.
async fn made_on(
    client: &Client,
    repo: &str,
    on: &str,
    path: &str,
    description: &str,
) -> (v1::Change, String) {
    let edited = client
        .edit_files(EditFilesRequest {
            repo: repo.to_owned(),
            target: Some(edit_files_request::Target::NewOn(on.to_owned())),
            edits: vec![FileEdit {
                path: path.to_owned(),
                action: Some(file_edit::Action::Content(b"x\n".to_vec())),
                executable: None,
            }],
            description: Some(description.to_owned()),
            ..EditFilesRequest::default()
        })
        .await
        .unwrap();
    (edited.change.unwrap(), edited.operation.unwrap().id)
}

async fn undo(client: &Client, repo: &str, operation: &str) -> Result<(), ClientError> {
    client
        .undo_operation(UndoOperationRequest {
            repo: repo.to_owned(),
            operation_id: operation.to_owned(),
            ..UndoOperationRequest::default()
        })
        .await
        .map(drop)
}

/// The bookmark a refused undo names.
fn bookmark_of(error: &ClientError) -> String {
    match error {
        ClientError::Rpc { metadata, .. } => metadata.get("bookmark").cloned().unwrap_or_default(),
        other => panic!("{other:?}"),
    }
}

// R3.47 (S-348): an undo never takes a landing back. The operation that
// made a commit later fast-forwarded onto `main`, the describe that
// rewrote one, and the one that made a commit landed on another
// destination are refused before anything is written, and the
// destinations stay where the landings left them.
#[tokio::test(flavor = "multi_thread")]
async fn an_undo_never_takes_a_landing_back() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("0s", "")).await;

    let (made, made_op) = made_on(client, &repo.id, &main.commit_id, "a.txt", "made").await;
    let landing = land(client, &repo.id, &made.commit_id, 60_000).await;
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    assert_eq!(landing.changes[0].landed_commit_id, made.commit_id);
    let refused = undo(client, &repo.id, &made_op).await.unwrap_err();
    assert_eq!(reason(&refused), "OPERATION_NOT_UNDOABLE", "{refused:?}");
    assert_eq!(bookmark_of(&refused), "main");
    assert_eq!(
        change_at(client, &repo.id, "main").await.commit_id,
        made.commit_id
    );
    assert!(!change_at(client, &repo.id, &made.commit_id).await.hidden);

    let (draft, _) = made_on(client, &repo.id, &made.commit_id, "b.txt", "draft").await;
    let described = client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            revision: draft.commit_id.clone(),
            description: "described".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap();
    let rewritten = described.change.unwrap();
    let landing = land(client, &repo.id, &rewritten.commit_id, 60_000).await;
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let refused = undo(client, &repo.id, &described.operation.unwrap().id)
        .await
        .unwrap_err();
    assert_eq!(reason(&refused), "OPERATION_NOT_UNDOABLE", "{refused:?}");
    let head = change_at(client, &repo.id, "main").await;
    assert_eq!(head.commit_id, rewritten.commit_id);
    assert_eq!(head.description, "described\n");

    bookmark(&repo, "release", &main.commit_id).await;
    let (fix, fix_op) = made_on(client, &repo.id, &main.commit_id, "r.txt", "fix").await;
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.id.clone(),
            revision: fix.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            destination: "release".to_owned(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    let released = client
        .land_change(LandChangeRequest {
            repo: repo.id.clone(),
            revision: fix.commit_id.clone(),
            wait_ms: 60_000,
            ..LandChangeRequest::default()
        })
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(released.outcome(), Outcome::Landed, "{released:#?}");
    let refused = undo(client, &repo.id, &fix_op).await.unwrap_err();
    assert_eq!(reason(&refused), "OPERATION_NOT_UNDOABLE", "{refused:?}");
    assert_eq!(bookmark_of(&refused), "release");
    assert_eq!(
        change_at(client, &repo.id, "release").await.commit_id,
        fix.commit_id
    );
    daemon.stop().await;
}

// R3.47 (S-348): a landing that rewrites what it lands (a summary, or a
// rebase onto a destination that moved) hides the commit the earlier
// operation made, so its undo is superseded and the destination stays.
#[tokio::test(flavor = "multi_thread")]
async fn an_undo_under_a_rewriting_landing_is_superseded() {
    for history in ["[history]\n", ""] {
        let (daemon, repo) = fixture().await;
        let client = &daemon.client;
        let main = setup(client, &repo, &policy("0s", history)).await;
        let (made, made_op) = made_on(client, &repo.id, &main.commit_id, "a.txt", "made").await;
        if history.is_empty() {
            let (first, _) = made_on(client, &repo.id, &main.commit_id, "b.txt", "first").await;
            let landing = land(client, &repo.id, &first.commit_id, 60_000).await;
            assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        }
        let landing = land(client, &repo.id, &made.commit_id, 60_000).await;
        assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
        assert_ne!(landing.changes[0].landed_commit_id, made.commit_id);
        let refused = undo(client, &repo.id, &made_op).await.unwrap_err();
        assert_eq!(
            reason(&refused),
            "OPERATION_SUPERSEDED",
            "{history:?} {refused:?}"
        );
        assert_eq!(
            change_at(client, &repo.id, "main").await.commit_id,
            landing.changes[0].landed_commit_id
        );
        daemon.stop().await;
    }
}

// R3.47 (S-348): work built on a landing, and a review branch's commits,
// still undo: only a landing destination's history is kept.
#[tokio::test(flavor = "multi_thread")]
async fn work_on_a_landing_and_review_branches_still_undo() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("0s", "")).await;
    let (made, _) = made_on(client, &repo.id, &main.commit_id, "a.txt", "made").await;
    let landing = land(client, &repo.id, &made.commit_id, 60_000).await;
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let (on_top, on_top_op) = made_on(client, &repo.id, &made.commit_id, "b.txt", "next").await;
    undo(client, &repo.id, &on_top_op).await.unwrap();
    assert!(change_at(client, &repo.id, &on_top.commit_id).await.hidden);
    let (review, review_op) = made_on(client, &repo.id, &made.commit_id, "c.txt", "review").await;
    bookmark(&repo, "review", &review.commit_id).await;
    undo(client, &repo.id, &review_op).await.unwrap();
    assert!(change_at(client, &repo.id, &review.commit_id).await.hidden);
    assert_eq!(
        change_at(client, &repo.id, "main").await.commit_id,
        made.commit_id
    );
    daemon.stop().await;
}

/// `PlanUndo` (#480) of `operation`.
async fn plan(client: &Client, repo: &str, operation: &str) -> v1::PlanUndoResponse {
    client
        .plan_undo(PlanUndoRequest {
            repo: repo.to_owned(),
            operation_id: operation.to_owned(),
        })
        .await
        .unwrap()
}

/// The plan's refusal, after checking the undo would answer the same
/// reason.
async fn refused_like_the_undo(client: &Client, repo: &str, operation: &str) -> v1::ErrorDetail {
    let refusal = plan(client, repo, operation).await.refusal;
    let undone = undo(client, repo, operation)
        .await
        .err()
        .map(|error| reason(&error));
    assert_eq!(
        refusal.as_ref().map(|refusal| refusal.reason.clone()),
        undone,
        "the plan and the undo disagree on {operation}"
    );
    refusal.unwrap_or_else(|| panic!("the plan refused nothing for {operation}"))
}

// #480 test 22: the plan says what the undo refuses, scene by scene: an
// operation under a landing, a lifecycle transition a landing recorded, a
// comment, and one later work changed again; an undoable describe has none.
#[tokio::test(flavor = "multi_thread")]
async fn plan_undo_says_what_undo_refuses() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("0s", "")).await;

    // The describe that made the commit `main` holds.
    let (made, made_op) = made_on(client, &repo.id, &main.commit_id, "a.txt", "made").await;
    let landing = land(client, &repo.id, &made.commit_id, 60_000).await;
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let refusal = refused_like_the_undo(client, &repo.id, &made_op).await;
    assert_eq!(refusal.reason, "OPERATION_NOT_UNDOABLE");
    assert_eq!(
        refusal.metadata.get("bookmark").map(String::as_str),
        Some("main")
    );
    assert_eq!(
        refusal.metadata.get("moved_off").map(String::as_str),
        Some("false")
    );

    // The land operation itself records a lifecycle transition with cause
    // landing.
    let refusal = refused_like_the_undo(client, &repo.id, &landing.operation_id).await;
    assert_eq!(refusal.reason, "OPERATION_NOT_UNDOABLE");

    // A comment's operation.
    let (draft, _) = made_on(client, &repo.id, &made.commit_id, "b.txt", "draft").await;
    let noted = client
        .create_comment(CreateCommentRequest {
            repo: repo.id.clone(),
            revision: draft.commit_id.clone(),
            kind: CommentKind::Note.into(),
            text: "a note".to_owned(),
            ..CreateCommentRequest::default()
        })
        .await
        .unwrap();
    let refusal = refused_like_the_undo(client, &repo.id, &noted.operation.unwrap().id).await;
    assert_eq!(refusal.reason, "OPERATION_NOT_UNDOABLE");

    // A describe a later describe rewrote.
    let first = client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            revision: draft.commit_id.clone(),
            description: "first words".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap();
    let rewritten = first.change.unwrap();
    let second = client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            revision: rewritten.commit_id.clone(),
            description: "second words".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap();
    let first_op = first.operation.unwrap().id;
    let refusal = refused_like_the_undo(client, &repo.id, &first_op).await;
    assert_eq!(refusal.reason, "OPERATION_SUPERSEDED");

    // That describe itself is undoable, and the plan says so.
    let second_op = second.operation.unwrap().id;
    let planned = plan(client, &repo.id, &second_op).await;
    assert!(planned.refusal.is_none(), "{planned:#?}");
    assert_eq!(planned.operation_id, second_op);
    daemon.stop().await;
}

/// The three things a plan must leave alone: the operation heads, the undo
/// records, and the transitions.
async fn untouched(
    client: &Client,
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
) -> (String, (u64, u64), usize) {
    let head = client
        .list_operations_page(ListOperationsRequest {
            repo: repo.id.clone(),
            page_size: 1,
            ..ListOperationsRequest::default()
        })
        .await
        .unwrap()
        .operations
        .first()
        .map(|operation| operation.id.clone())
        .unwrap_or_default();
    let counts = daemon
        .handle
        .state()
        .db
        .undo_counts(repo.id.parse().unwrap())
        .unwrap();
    let transitions = client
        .list_transitions(
            ListTransitionsRequest {
                repo: repo.id.clone(),
                ..ListTransitionsRequest::default()
            },
            usize::MAX,
        )
        .await
        .unwrap()
        .items
        .len();
    (head, counts, transitions)
}

// #480 test 23: the plan writes nothing. Every scene that has something to
// refuse, and one that does not, leaves the heads, the undo records and the
// transitions as they were.
#[tokio::test(flavor = "multi_thread")]
async fn plan_undo_writes_nothing() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("0s", "")).await;
    let (made, made_op) = made_on(client, &repo.id, &main.commit_id, "a.txt", "made").await;
    let landing = land(client, &repo.id, &made.commit_id, 60_000).await;
    assert_eq!(landing.outcome(), Outcome::Landed, "{landing:#?}");
    let (draft, draft_op) = made_on(client, &repo.id, &made.commit_id, "b.txt", "draft").await;
    let first = client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            revision: draft.commit_id.clone(),
            description: "first words".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap();
    let rewritten = first.change.unwrap();
    let second = client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            revision: rewritten.commit_id.clone(),
            description: "second words".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap();

    for operation in [
        &made_op,
        &landing.operation_id,
        &first.operation.unwrap().id,
        &draft_op,
        &second.operation.unwrap().id,
    ] {
        let before = untouched(client, &daemon, &repo).await;
        let planned = plan(client, &repo.id, operation).await;
        assert_eq!(planned.operation_id, *operation);
        let after = untouched(client, &daemon, &repo).await;
        assert_eq!(before, after, "the plan of {operation} wrote something");
    }
    daemon.stop().await;
}

/// `main` on a base, `release` on a commit of its own above it, and a
/// change proposed for `release` and landed there (#479): the base,
/// `release`'s own commit, and the commit `release` holds.
async fn landed_on_release(
    client: &Client,
    repo: &SyntheticRepo,
) -> (v1::Change, v1::Change, v1::Change) {
    let (main, own, fix) = proposed_for_release(client, repo).await;
    land_on_release(client, &repo.id, &fix).await;
    (main, own, fix)
}

/// [`landed_on_release`] before its landing: `release` is not a
/// destination yet.
async fn proposed_for_release(
    client: &Client,
    repo: &SyntheticRepo,
) -> (v1::Change, v1::Change, v1::Change) {
    let main = setup(client, repo, &policy("0s", "")).await;
    let (own, _) = made_on(
        client,
        &repo.id,
        &main.commit_id,
        "own.txt",
        "release's own",
    )
    .await;
    bookmark(repo, "release", &own.commit_id).await;
    let (fix, _) = made_on(client, &repo.id, &own.commit_id, "r.txt", "fix").await;
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.id.clone(),
            revision: fix.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            destination: "release".to_owned(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    (main, own, fix)
}

/// Lands `fix`, proposed for `release`, and asserts `release` holds it.
async fn land_on_release(client: &Client, repo: &str, fix: &v1::Change) {
    let released = client
        .land_change(LandChangeRequest {
            repo: repo.to_owned(),
            revision: fix.commit_id.clone(),
            wait_ms: 60_000,
            ..LandChangeRequest::default()
        })
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(released.outcome(), Outcome::Landed, "{released:#?}");
    assert_eq!(
        change_at(client, repo, "release").await.commit_id,
        fix.commit_id
    );
}

/// Asserts `error` refuses a write to `commit` because it landed on
/// `release`.
fn refused_on_release(error: &ClientError, commit: &str) {
    assert_eq!(reason(error), "IMMUTABLE_REVISION", "{error:?}");
    let metadata = error.metadata();
    assert_eq!(
        metadata.get("commit_id").map(String::as_str),
        Some(commit),
        "{error:?}"
    );
    assert_eq!(
        metadata.get("head").map(String::as_str),
        Some("release"),
        "{error:?}"
    );
}

/// Asserts `release` still holds `commit`, as its landing left it.
async fn release_holds(client: &Client, repo: &str, commit: &str) {
    assert_eq!(change_at(client, repo, "release").await.commit_id, commit);
    assert!(!change_at(client, repo, commit).await.hidden);
}

// #479: what landed on a destination other than trunk is not described:
// the refusal names the destination and a new change on it to make.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_describe_what_landed_on_a_destination() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (_, _, landed) = landed_on_release(client, &repo).await;
    let refused = client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            revision: landed.commit_id.clone(),
            description: "rewritten".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap_err();
    refused_on_release(&refused, &landed.commit_id);
    let advice = refused.advice().unwrap();
    assert!(advice.hint.contains("release"), "{advice:?}");
    assert_eq!(advice.next, ["reef", "ws", "create", "--new-on", "release"]);
    release_holds(client, &repo.id, &landed.commit_id).await;
    daemon.stop().await;
}

// #479: a destination's head is not abandoned.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_abandon_a_destination() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (_, _, landed) = landed_on_release(client, &repo).await;
    let refused = client
        .abandon_change(AbandonChangeRequest {
            repo: repo.id.clone(),
            revision: "release".to_owned(),
            ..AbandonChangeRequest::default()
        })
        .await
        .unwrap_err();
    refused_on_release(&refused, &landed.commit_id);
    release_holds(client, &repo.id, &landed.commit_id).await;
    daemon.stop().await;
}

// #479: an edit of what landed on a destination is refused; a new change
// on it is not.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_of_landed_history_is_refused_and_new_on_is_not() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (_, _, landed) = landed_on_release(client, &repo).await;
    let edit = |target| EditFilesRequest {
        repo: repo.id.clone(),
        target: Some(target),
        edits: vec![FileEdit {
            path: "r.txt".to_owned(),
            action: Some(file_edit::Action::Content(b"edited\n".to_vec())),
            executable: None,
        }],
        ..EditFilesRequest::default()
    };
    let refused = client
        .edit_files(edit(edit_files_request::Target::Revision(
            landed.commit_id.clone(),
        )))
        .await
        .unwrap_err();
    refused_on_release(&refused, &landed.commit_id);
    release_holds(client, &repo.id, &landed.commit_id).await;
    let made = client
        .edit_files(edit(edit_files_request::Target::NewOn(
            landed.commit_id.clone(),
        )))
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(
        made.parent_commit_ids,
        std::slice::from_ref(&landed.commit_id)
    );
    release_holds(client, &repo.id, &landed.commit_id).await;
    daemon.stop().await;
}

// #479: a rebase does not move what landed on a destination.
#[tokio::test(flavor = "multi_thread")]
async fn a_rebase_does_not_move_what_landed_on_a_destination() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (main, _, landed) = landed_on_release(client, &repo).await;
    let (other, _) = made_on(client, &repo.id, &main.commit_id, "o.txt", "other").await;
    let refused = client
        .rebase_change(RebaseChangeRequest {
            repo: repo.id.clone(),
            revision: landed.commit_id.clone(),
            onto: other.commit_id.clone(),
            mode: RebaseMode::Source.into(),
            skip_fetch: true,
            ..RebaseChangeRequest::default()
        })
        .await
        .unwrap_err();
    refused_on_release(&refused, &landed.commit_id);
    release_holds(client, &repo.id, &landed.commit_id).await;
    daemon.stop().await;
}

// #479: a workspace that edits what landed on a destination records its
// edits as a new change on it, as on trunk (#248).
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_starts_a_new_change_on_a_destination() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (_, _, landed) = landed_on_release(client, &repo).await;
    let ws = client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: OWNER.to_owned(),
            start: Some(create_workspace_request::Start::Change(
                landed.commit_id.clone(),
            )),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    std::fs::write(Path::new(&ws.path).join("r.txt"), "edited\n").unwrap();
    let snapshot = client.snapshot_workspace("", &ws.id, "").await.unwrap();
    assert!(snapshot.changed);
    release_holds(client, &repo.id, &landed.commit_id).await;
    let edited = client
        .get_change(GetChangeRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_ne!(edited.commit_id, landed.commit_id);
    assert_eq!(
        edited.parent_commit_ids,
        std::slice::from_ref(&landed.commit_id)
    );
    daemon.stop().await;
}

// #479: what is on a destination is not proposed for another, on its own
// or below a draft: landing it would rewrite it and move the destination
// without that destination's gate. `release`'s own commit never went
// through a proposal, so only its place under `release` refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_on_a_destination_is_not_proposed_again() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (_, own, landed) = landed_on_release(client, &repo).await;
    let propose = |revision: &str, stack| TransitionChangeRequest {
        repo: repo.id.clone(),
        revision: revision.to_owned(),
        to: v1::LifecycleState::Proposed.into(),
        destination: "main".to_owned(),
        stack,
        ..TransitionChangeRequest::default()
    };
    let refused = client
        .transition_change(propose(&own.commit_id, false))
        .await
        .unwrap_err();
    refused_on_release(&refused, &own.commit_id);
    let (draft, _) = made_on(client, &repo.id, &landed.commit_id, "d.txt", "draft").await;
    let refused = client
        .transition_change(propose(&draft.commit_id, true))
        .await
        .unwrap_err();
    assert_eq!(reason(&refused), "IMMUTABLE_REVISION", "{refused:?}");
    assert_eq!(
        refused.metadata().get("head").map(String::as_str),
        Some("release"),
        "{refused:?}"
    );
    release_holds(client, &repo.id, &landed.commit_id).await;
    daemon.stop().await;
}

// #479: the landing service still lands on a destination whose history it
// protects, and a draft on what landed there stays a draft to describe.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_keeps_landing() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (_, _, landed) = landed_on_release(client, &repo).await;
    let (draft, _) = made_on(client, &repo.id, &landed.commit_id, "n.txt", "next").await;
    let described = client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            revision: draft.commit_id.clone(),
            description: "next, described".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    release_holds(client, &repo.id, &landed.commit_id).await;
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.id.clone(),
            revision: described.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            destination: "release".to_owned(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    let again = client
        .land_change(LandChangeRequest {
            repo: repo.id.clone(),
            revision: described.commit_id.clone(),
            wait_ms: 60_000,
            ..LandChangeRequest::default()
        })
        .await
        .unwrap()
        .landing
        .unwrap();
    assert_eq!(again.outcome(), Outcome::Landed, "{again:#?}");
    release_holds(client, &repo.id, &described.commit_id).await;
    daemon.stop().await;
}

// #479: a bookmark that is only proposed to is not a destination yet: its
// history stays a draft's.
#[tokio::test(flavor = "multi_thread")]
async fn a_bookmark_only_proposed_to_stays_mutable() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let main = setup(client, &repo, &policy("0s", "")).await;
    let (own, _) = made_on(client, &repo.id, &main.commit_id, "s.txt", "staging's own").await;
    bookmark(&repo, "staging", &own.commit_id).await;
    let (draft, _) = made_on(client, &repo.id, &own.commit_id, "d.txt", "draft").await;
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.id.clone(),
            revision: draft.commit_id.clone(),
            to: v1::LifecycleState::Proposed.into(),
            destination: "staging".to_owned(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            revision: "staging".to_owned(),
            description: "staging's own, described".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap();
    daemon.stop().await;
}

// #479: a person who moves a destination back by hand takes what it
// dropped out of its history, as with trunk; what it still holds stays
// landed.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_moved_back_by_hand_frees_what_it_dropped() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (_, own, landed) = landed_on_release(client, &repo).await;
    bookmark(&repo, "release", &own.commit_id).await;
    let describe = |revision: &str| DescribeChangeRequest {
        repo: repo.id.clone(),
        revision: revision.to_owned(),
        description: "reworked".to_owned(),
        ..DescribeChangeRequest::default()
    };
    client
        .describe_change(describe(&landed.commit_id))
        .await
        .unwrap();
    let refused = client
        .describe_change(describe(&own.commit_id))
        .await
        .unwrap_err();
    refused_on_release(&refused, &own.commit_id);
    daemon.stop().await;
}

// #479: a person rewrites a destination with jj outside Reef, as for
// trunk; the daemon reads the rewrite, and its result is landed too.
#[tokio::test(flavor = "multi_thread")]
async fn a_person_rewrites_a_destination_outside_reef() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (_, _, landed) = landed_on_release(client, &repo).await;
    let old = landed.commit_id.clone();
    by_hand(&repo, "describe by hand", move |tx| {
        use jj_lib::backend::CommitId;
        use jj_lib::repo::Repo as _;
        let id = CommitId::try_from_hex(&old).unwrap();
        let commit = pollster::block_on(tx.store().get_commit_async(&id)).unwrap();
        pollster::block_on(
            tx.rewrite_commit(&commit)
                .set_description("fixed by hand\n")
                .write(),
        )
        .unwrap();
        pollster::block_on(tx.rebase_descendants()).unwrap();
    })
    .await;
    let rewritten = change_at(client, &repo.id, "release").await;
    assert_ne!(rewritten.commit_id, landed.commit_id);
    assert_eq!(rewritten.description, "fixed by hand\n");
    let refused = client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            revision: rewritten.commit_id.clone(),
            description: "rewritten".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap_err();
    refused_on_release(&refused, &rewritten.commit_id);
    daemon.stop().await;
}

/// Waits until `done`, failing after 30 seconds with `what`.
async fn until(what: &str, done: impl Fn() -> bool) {
    let begun = std::time::Instant::now();
    while !done() {
        assert!(begun.elapsed() < Duration::from_secs(30), "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// #479, review: a write planned before a destination's first landing and
// committed after it is refused at its commit, as one planned after.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_across_a_first_landing_is_refused() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let scheduler = daemon.handle.state().manager.scheduler();
    let (_, own, fix) = proposed_for_release(client, &repo).await;
    // A workspace beside `fix`, on `own`: an edit of `own` snapshots it
    // between its plan and its commit.
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: OWNER.to_owned(),
            start: Some(create_workspace_request::Start::NewOn(
                own.commit_id.clone(),
            )),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap();
    let scans = scheduler.hold_scans().await;
    let edit = {
        let (client, repo, own) = (client.clone(), repo.id.clone(), own.commit_id.clone());
        tokio::spawn(async move {
            client
                .edit_files(EditFilesRequest {
                    repo,
                    target: Some(edit_files_request::Target::Revision(own)),
                    edits: vec![FileEdit {
                        path: "own.txt".to_owned(),
                        action: Some(file_edit::Action::Content(b"rewritten\n".to_vec())),
                        executable: None,
                    }],
                    ..EditFilesRequest::default()
                })
                .await
        })
    };
    until("the edit's snapshot waits before its scan", || {
        scheduler.held_scans() == 1
    })
    .await;
    land_on_release(client, &repo.id, &fix).await;
    drop(scans);
    let refused = edit.await.unwrap().unwrap_err();
    refused_on_release(&refused, &own.commit_id);
    release_holds(client, &repo.id, &fix.commit_id).await;
    daemon.stop().await;
}

// #479, review: a snapshot scanned before a destination's first landing
// and committed after it records its edits as a new change on what
// landed, as one scanned after.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_across_a_first_landing_starts_a_new_change() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let scheduler = daemon.handle.state().manager.scheduler();
    let (_, own, fix) = proposed_for_release(client, &repo).await;
    let ws = client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: OWNER.to_owned(),
            start: Some(create_workspace_request::Start::Change(
                own.commit_id.clone(),
            )),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    std::fs::write(Path::new(&ws.path).join("own.txt"), "edited\n").unwrap();
    let hold = scheduler.hold_commits(ws.id.parse().unwrap()).await;
    let snapshot = {
        let (client, repo, id) = (client.clone(), repo.id.clone(), ws.id.clone());
        tokio::spawn(async move { client.snapshot_workspace(&repo, &id, "").await })
    };
    until("the snapshot waits at its commit", || {
        scheduler.held_commits() == 1
    })
    .await;
    land_on_release(client, &repo.id, &fix).await;
    drop(hold);
    assert!(snapshot.await.unwrap().unwrap().changed);
    release_holds(client, &repo.id, &fix.commit_id).await;
    assert!(!change_at(client, &repo.id, &own.commit_id).await.hidden);
    let edited = client
        .get_change(GetChangeRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(
        edited.parent_commit_ids,
        std::slice::from_ref(&own.commit_id)
    );
    daemon.stop().await;
}

// #479, review: a proposed change a person puts on a destination by hand
// is still withdrawn; proposing it again is refused, since landing it
// would rewrite it.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_put_on_a_destination_by_hand_is_withdrawn() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let (_, _, landed) = landed_on_release(client, &repo).await;
    let (next, _) = made_on(client, &repo.id, &landed.commit_id, "n.txt", "next").await;
    let to = |state: v1::LifecycleState| TransitionChangeRequest {
        repo: repo.id.clone(),
        revision: next.commit_id.clone(),
        to: state.into(),
        destination: "release".to_owned(),
        ..TransitionChangeRequest::default()
    };
    client
        .transition_change(to(v1::LifecycleState::Proposed))
        .await
        .unwrap();
    bookmark(&repo, "release", &next.commit_id).await;
    client
        .transition_change(TransitionChangeRequest {
            destination: String::new(),
            ..to(v1::LifecycleState::Withdrawn)
        })
        .await
        .unwrap();
    let refused = client
        .transition_change(to(v1::LifecycleState::Proposed))
        .await
        .unwrap_err();
    refused_on_release(&refused, &next.commit_id);
    daemon.stop().await;
}
