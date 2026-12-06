//! R3.26 PR 2: the dependents of an undone operation. A change built on
//! what an undo takes back keeps its id and its own diff, follows its
//! workspace, and carries an `undone_operation` conflict for its owner; its
//! proposal waits for its owner's proposal, and the mark survives a restart
//! and GC.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::future::Future;
use std::path::Path;
use std::time::{Duration, Instant};

use reef_api::v1::{
    self, AbandonChangeRequest, ConflictKind, CreateWorkspaceRequest, DescribeChangeRequest,
    EditFilesRequest, FileEdit, GetConflictRequest, GetWorkspaceRequest, LandChangeRequest,
    LifecycleState as State, ListCommentsRequest, ListConflictAssignmentsRequest,
    ListConflictsRequest, TransitionChangeRequest, UndoOperationRequest, Workspace,
    create_workspace_request, edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots, test_settings};
use reef_testing::synth::Preset;

const POLICY: &str = r#"
version = 1

[owners]
identities = ["alice"]

[landing]
checks = "proposal"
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

/// Waits up to twenty seconds for `ready`.
async fn eventually<F, Fut>(what: &str, mut ready: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready().await {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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

/// Sets a local bookmark from outside the daemon, as `jj bookmark set`.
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

/// `main` with the policy on a base commit, holding `f.txt`.
async fn setup(client: &Client, repo: &SyntheticRepo) -> v1::Change {
    client
        .create_identity(v1::CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: v1::IdentityKind::Person.into(),
            ..v1::CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let main = commit_on(
        client,
        &repo.id,
        "root()",
        &[("f.txt", "1\n2\n3\n"), ("reef-policy.toml", POLICY)],
    )
    .await;
    bookmark(repo, "main", &main.commit_id).await;
    main
}

fn undo(repo: &str, workspace: &str, operation: &str) -> UndoOperationRequest {
    UndoOperationRequest {
        repo: repo.to_owned(),
        workspace: workspace.to_owned(),
        operation_id: operation.to_owned(),
        ..UndoOperationRequest::default()
    }
}

async fn create_at(
    client: &Client,
    repo: &str,
    owner: &str,
    client_session: Option<&str>,
    on: &str,
) -> Workspace {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: owner.to_owned(),
            start: Some(create_workspace_request::Start::NewOn(on.to_owned())),
            provenance: client_session.map(|session| v1::ProvenanceDeclaration {
                client_session: Some(session.to_owned()),
                ..v1::ProvenanceDeclaration::default()
            }),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

fn write(ws: &Workspace, path: &str, text: &str) {
    std::fs::write(Path::new(&ws.path).join(path), text).unwrap();
}

fn read(ws: &Workspace, path: &str) -> Option<String> {
    std::fs::read_to_string(Path::new(&ws.path).join(path)).ok()
}

async fn snapshot(client: &Client, repo: &SyntheticRepo, ws: &Workspace) -> String {
    client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap()
        .operation
        .unwrap()
        .id
}

async fn inspect(client: &Client, repo: &SyntheticRepo, ws: &Workspace) -> Workspace {
    client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap()
}

async fn change(client: &Client, repo: &str, change_id: &str) -> v1::Change {
    client
        .get_change(v1::GetChangeRequest {
            repo: repo.to_owned(),
            revision: change_id.to_owned(),
            skip_snapshot: true,
            ..v1::GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

async fn conflicts(client: &Client, repo: &str) -> Vec<v1::Conflict> {
    client
        .list_conflicts(
            ListConflictsRequest {
                repo: repo.to_owned(),
                skip_snapshot: true,
                ..ListConflictsRequest::default()
            },
            100,
        )
        .await
        .unwrap()
        .items
}

async fn assignments(client: &Client, repo: &str) -> Vec<v1::ConflictAssignment> {
    client
        .list_conflict_assignments(
            ListConflictAssignmentsRequest {
                repo: repo.to_owned(),
                ..ListConflictAssignmentsRequest::default()
            },
            100,
        )
        .await
        .unwrap()
        .items
}

/// The closed assignments, which a default listing leaves out.
async fn closed_assignments(client: &Client, repo: &str) -> Vec<v1::ConflictAssignment> {
    client
        .list_conflict_assignments(
            ListConflictAssignmentsRequest {
                repo: repo.to_owned(),
                states: vec![v1::ConflictAssignmentState::Closed.into()],
                ..ListConflictAssignmentsRequest::default()
            },
            100,
        )
        .await
        .unwrap()
        .items
}

async fn instructions(client: &Client, repo: &str, change_id: &str) -> Vec<v1::Comment> {
    client
        .list_comments(
            ListCommentsRequest {
                repo: repo.to_owned(),
                changes: vec![change_id.to_owned()],
                kinds: vec![v1::CommentKind::Instruction.into()],
                ..ListCommentsRequest::default()
            },
            100,
        )
        .await
        .unwrap()
        .items
}

fn transition(repo: &str, revision: &str, to: State) -> TransitionChangeRequest {
    TransitionChangeRequest {
        repo: repo.to_owned(),
        revision: revision.to_owned(),
        to: to.into(),
        ..TransitionChangeRequest::default()
    }
}

/// A snapshot of A, and B's change built on it: `(a, x, b, b_before)`.
async fn a_snapshot_and_b_on_it(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    main: &v1::Change,
    session: Option<&str>,
) -> (Workspace, String, Workspace, v1::Change, Client, Client) {
    let a_client = daemon.client.clone().with_agent("agent-a").unwrap();
    let b_client = daemon.client.clone().with_agent("agent-b").unwrap();
    let a = create_at(&a_client, &repo.id, "a@test", session, &main.commit_id).await;
    write(&a, "a.txt", "a\n");
    let x = snapshot(&a_client, repo, &a).await;
    let a_now = inspect(&a_client, repo, &a).await;
    let b = create_at(&b_client, &repo.id, "b@test", session, &a_now.commit_id).await;
    write(&b, "b.txt", "b\n");
    snapshot(&b_client, repo, &b).await;
    let b_before = change(&b_client, &repo.id, &b.change_id).await;
    (a, x, b, b_before, a_client, b_client)
}

// 27: the row's acceptance.
#[tokio::test(flavor = "multi_thread")]
async fn undo_marks_another_agents_dependent() {
    let (daemon, repo) = fixture().await;
    let main = setup(&daemon.client, &repo).await;
    let (a, x, b, b_before, a_client, b_client) =
        a_snapshot_and_b_on_it(&daemon, &repo, &main, None).await;

    let undone = a_client
        .undo_operation(undo(&repo.id, &a.id, &x))
        .await
        .unwrap();
    let operation = undone.operation.clone().unwrap();
    assert_eq!(undone.dependents.len(), 1, "{:?}", undone.dependents);
    let dependent = &undone.dependents[0];
    assert_eq!(dependent.change_id, b.change_id);
    assert_eq!(dependent.from_commit_id, b_before.commit_id);
    assert!(dependent.marked, "{dependent:?}");

    // B keeps its change id on a new commit on what the undo restored, and
    // its directory followed.
    let b_now = change(&b_client, &repo.id, &b.change_id).await;
    assert_eq!(b_now.change_id, b.change_id);
    assert_eq!(b_now.commit_id, dependent.to_commit_id);
    assert_ne!(b_now.commit_id, b_before.commit_id);
    let a_restored = change(&a_client, &repo.id, &a.change_id).await;
    assert_eq!(b_now.parent_commit_ids.len(), 1);
    assert_eq!(b_now.parent_commit_ids[0], a_restored.commit_id);
    assert_eq!(a_restored.parent_commit_ids.len(), 1);
    assert_eq!(a_restored.parent_commit_ids[0], main.commit_id);
    assert!(!b_now.divergent);
    assert!(!a_restored.divergent);
    eventually("B's directory follows", || async {
        read(&b, "a.txt").is_none() && read(&b, "b.txt").as_deref() == Some("b\n")
    })
    .await;

    let found = conflicts(&a_client, &repo.id).await;
    let mark = found
        .iter()
        .find(|conflict| conflict.kind() == ConflictKind::UndoneOperation)
        .expect("B's mark");
    assert_eq!(mark.change.as_ref().unwrap().change_id, b.change_id);
    let message = mark.undone.as_ref().unwrap();
    assert_eq!(message.operation_id, x);
    assert_eq!(message.undo_operation_id, operation.id);
    assert_eq!(message.below_change_id, a.change_id);
    assert_eq!(message.from_commit_id, b_before.commit_id);
    assert_eq!(message.to_commit_id, b_now.commit_id);
    assert_eq!(message.actor(), v1::TransitionActor::Agent);
    assert_eq!(message.agent, "agent-a");
    assert!(!message.conflicted);

    let shown = a_client
        .get_conflict(GetConflictRequest {
            repo: repo.id.clone(),
            revision: b.change_id.clone(),
            kind: ConflictKind::UndoneOperation.into(),
            skip_snapshot: true,
            ..GetConflictRequest::default()
        })
        .await
        .unwrap()
        .conflict
        .unwrap();
    assert_eq!(shown.id, mark.id);

    let assigned = assignments(&a_client, &repo.id).await;
    let row = assigned
        .iter()
        .find(|row| row.change_id == b.change_id)
        .expect("B's assignment");
    assert_eq!(row.kind(), ConflictKind::UndoneOperation);
    assert_eq!(row.owner.as_ref().unwrap().workspace_id, b.id);

    let b_ws = a_client
        .get_workspace(GetWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: b.id.clone(),
            ..GetWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(
        b_ws.undone_operation
            .as_ref()
            .map(|undone| undone.undo_id.as_str()),
        Some(message.undo_id.as_str())
    );

    let b_op = a_client
        .get_operation(&repo.id, &operation.id)
        .await
        .unwrap()
        .operation
        .unwrap();
    let attr = b_op.attributes.get("reef.undo").expect("reef.undo");
    assert!(
        attr.contains(&format!("\"change\":\"{}\"", b.change_id)),
        "{attr}"
    );
    daemon.stop().await;
}

// 28: the proposal waits for its owner.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "the mark, its proposal and the landing, in order"
)]
async fn the_proposal_waits_for_its_owner() {
    let (daemon, repo) = fixture().await;
    let main = setup(&daemon.client, &repo).await;
    let a_client = daemon.client.clone().with_agent("agent-a").unwrap();
    let b_client = daemon.client.clone().with_agent("agent-b").unwrap();
    let a = create_at(&a_client, &repo.id, "a@test", None, &main.commit_id).await;
    write(&a, "a.txt", "a\n");
    snapshot(&a_client, &repo, &a).await;
    // A describes its commit; the undo takes the describe back.
    let described = a_client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            workspace: a.id.clone(),
            revision: "@".to_owned(),
            description: "a, described\n".to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap()
        .operation
        .unwrap();
    let a_described = inspect(&a_client, &repo, &a).await;
    // B is built on the described commit, after the operation, and
    // proposes.
    let b = create_at(&b_client, &repo.id, "b@test", None, &a_described.commit_id).await;
    write(&b, "b.txt", "b\n");
    snapshot(&b_client, &repo, &b).await;
    b_client
        .transition_change(transition(&repo.id, &b.change_id, State::Proposed))
        .await
        .unwrap();
    let proposed_at = change(&b_client, &repo.id, &b.change_id)
        .await
        .lifecycle
        .unwrap()
        .commit_id;

    let undo_operation = a_client
        .undo_operation(undo(&repo.id, &a.id, &described.id))
        .await
        .unwrap()
        .operation
        .unwrap();
    // A read opens its assignment while the mark is held.
    assert!(
        assignments(&b_client, &repo.id)
            .await
            .iter()
            .any(|row| row.change_id == b.change_id && row.kind() == ConflictKind::UndoneOperation)
    );

    // Its proposal is not carried: it reads amended at the commit it was
    // proposed at, and cannot land.
    eventually("B reads amended", || async {
        let now = change(&b_client, &repo.id, &b.change_id).await;
        now.lifecycle.is_some_and(|lifecycle| lifecycle.amended)
    })
    .await;
    let now = change(&b_client, &repo.id, &b.change_id).await;
    assert_eq!(
        now.lifecycle.unwrap().commit_id,
        proposed_at,
        "the carry follower left the row alone"
    );
    let refused = b_client
        .land_change(LandChangeRequest {
            repo: repo.id.clone(),
            revision: b.change_id.clone(),
            ..LandChangeRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(refused.reason(), "PROPOSAL_AMENDED");

    eventually("B's session is told", || async {
        instructions(&b_client, &repo.id, &b.change_id)
            .await
            .iter()
            .any(|comment| {
                comment.text.contains("was undone")
                    && comment.text.contains(&undo_operation.id[..12])
            })
    })
    .await;

    // Its owner proposes it again, with the stack (the change the undo
    // restored below it), and the mark goes in the same transaction.
    b_client
        .transition_change(TransitionChangeRequest {
            repo: repo.id.clone(),
            revision: b.change_id.clone(),
            to: State::Proposed.into(),
            stack: true,
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    assert!(
        conflicts(&b_client, &repo.id)
            .await
            .iter()
            .all(|conflict| conflict.kind() != ConflictKind::UndoneOperation)
    );
    eventually("B's assignment resolves", || async {
        closed_assignments(&b_client, &repo.id)
            .await
            .iter()
            .any(|row| {
                row.change_id == b.change_id
                    && row.kind() == ConflictKind::UndoneOperation
                    && row.reason() == v1::ConflictAssignmentReason::Resolved
            })
    })
    .await;
    // The stack lands: A below B, then B.
    for change_id in [&a.change_id, &b.change_id] {
        let landed = b_client
            .land_change(LandChangeRequest {
                repo: repo.id.clone(),
                revision: change_id.clone(),
                wait_ms: 60_000,
                ..LandChangeRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(
            landed.landing.unwrap().outcome(),
            v1::LandingOutcome::Landed
        );
    }
    daemon.stop().await;
}

// 29: a dependent of the caller's own agent is listed and not marked.
#[tokio::test(flavor = "multi_thread")]
async fn own_dependents_are_not_marked() {
    let (daemon, repo) = fixture().await;
    let main = setup(&daemon.client, &repo).await;
    let a_client = daemon.client.clone().with_agent("agent-a").unwrap();
    let a = create_at(&a_client, &repo.id, "a@test", Some("s1"), &main.commit_id).await;
    write(&a, "a.txt", "a\n");
    let x = snapshot(&a_client, &repo, &a).await;
    let a_now = inspect(&a_client, &repo, &a).await;
    // A's own stack: a change on the commit A's snapshot made, recorded by
    // a session with A's identity and declared client session.
    let a2 = create_at(&a_client, &repo.id, "a2@test", Some("s1"), &a_now.commit_id).await;
    write(&a2, "a2.txt", "a2\n");
    snapshot(&a_client, &repo, &a2).await;
    a_client
        .transition_change(transition(&repo.id, &a2.change_id, State::Proposed))
        .await
        .unwrap();

    let undone = a_client
        .undo_operation(undo(&repo.id, &a.id, &x))
        .await
        .unwrap();
    let dependent = undone
        .dependents
        .iter()
        .find(|dependent| dependent.change_id == a2.change_id)
        .expect("A2 is a dependent of A's snapshot");
    assert!(!dependent.marked, "{dependent:?}");
    assert!(
        conflicts(&a_client, &repo.id)
            .await
            .iter()
            .all(|conflict| conflict.kind() != ConflictKind::UndoneOperation),
        "A's own dependent is not marked"
    );
    eventually("A2's proposal is carried", || async {
        let now = change(&a_client, &repo.id, &a2.change_id).await;
        now.lifecycle
            .is_some_and(|lifecycle| !lifecycle.amended && lifecycle.state() == State::Proposed)
    })
    .await;
    daemon.stop().await;
}

// 30: undoing the undo restores the dependent exactly and clears its mark.
#[tokio::test(flavor = "multi_thread")]
async fn redo_clears_the_mark() {
    let (daemon, repo) = fixture().await;
    let main = setup(&daemon.client, &repo).await;
    let (a, x, b, b_before, a_client, b_client) =
        a_snapshot_and_b_on_it(&daemon, &repo, &main, None).await;
    let undone = a_client
        .undo_operation(undo(&repo.id, &a.id, &x))
        .await
        .unwrap();
    let record_id = undone.operation.unwrap().id;
    // A read opens its assignment while the mark is held.
    assert!(
        assignments(&a_client, &repo.id)
            .await
            .iter()
            .any(|row| row.change_id == b.change_id && row.kind() == ConflictKind::UndoneOperation)
    );

    let redone = a_client
        .undo_operation(undo(&repo.id, &a.id, &record_id))
        .await
        .unwrap();
    assert!(redone.dependents.is_empty(), "{:?}", redone.dependents);

    let b_now = change(&b_client, &repo.id, &b.change_id).await;
    assert_eq!(b_now.commit_id, b_before.commit_id, "B is back at B1");
    assert!(
        conflicts(&a_client, &repo.id)
            .await
            .iter()
            .all(|conflict| conflict.kind() != ConflictKind::UndoneOperation)
    );
    eventually("B's assignment closes", || async {
        closed_assignments(&a_client, &repo.id)
            .await
            .iter()
            .any(|row| row.change_id == b.change_id && row.kind() == ConflictKind::UndoneOperation)
    })
    .await;
    daemon.stop().await;
}

// 31: a restart confirms a pending record whose operation exists, and drops
// one whose operation never was.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_keeps_the_mark() {
    let (daemon, repo) = fixture().await;
    let main = setup(&daemon.client, &repo).await;
    let (a, x, b, _, _, _) = a_snapshot_and_b_on_it(&daemon, &repo, &main, None).await;
    let repo_id = repo.id.parse().unwrap();
    let undo_id = "und_00000000000000a1";
    let lost_id = "und_00000000000000a2";
    let record = |id: &str, undone: &str| reef_daemon::db::UndoRecordRow {
        repo_id,
        id: id.to_owned(),
        status: "pending".to_owned(),
        undone_operation_id: undone.to_owned(),
        operation_id: None,
        actor: "agent".to_owned(),
        scope: "own".to_owned(),
        agent: Some("agent-a".to_owned()),
        workspace_id: Some(a.id.clone()),
        session_id: None,
        identity_id: None,
        client_session: None,
        remote_token_id: None,
        remote_token_name: None,
        web_session: None,
        operation_collected: false,
        created_at: reef_daemon::model::Timestamp::now(),
    };
    // The undo's operation, written outside the daemon, with its attribute.
    let root = repo.root.clone();
    let x_id: reef_lib::jj::OperationIdHex = x.parse().unwrap();
    let undo_id_owned = undo_id.to_owned();
    let a_workspace = a.id.clone();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(async {
            let mut jj = reef_lib::jj::Repo::open(&root, &test_settings())
                .await
                .unwrap();
            let meta = reef_lib::jj::OpMeta::new(reef_lib::jj::OpKind::Undo, "test: undo")
                .workspace(a_workspace)
                .agent("agent-a")
                .undo(reef_lib::jj::oplog::UndoAttr::new("agent", "own").with_id(undo_id_owned));
            jj.revert_operation(&x_id, &meta, &reef_lib::jj::undo::Landings::default())
                .await
                .unwrap()
                .unwrap();
        });
    })
    .await
    .unwrap();
    let db = &daemon.handle.state().db;
    db.insert_pending_undo(&record(undo_id, &x)).unwrap();
    db.insert_pending_undo(&record(lost_id, "0000000000000000000000000000000000000000"))
        .unwrap();
    assert_eq!(db.pending_undos().unwrap().len(), 2);

    let daemon = daemon.restart().await;
    let db = &daemon.handle.state().db;
    assert_eq!(db.pending_undos().unwrap(), Vec::new());
    let open = db.open_undone(repo_id, None).unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].1.change_id, b.change_id);
    let found = conflicts(&daemon.client, &repo.id).await;
    assert!(
        found
            .iter()
            .any(|conflict| conflict.kind() == ConflictKind::UndoneOperation),
        "{found:?}"
    );
    // The other's operation is the explain's: the lost one is gone.
    assert_eq!(
        found
            .iter()
            .filter(|conflict| conflict.kind() == ConflictKind::UndoneOperation)
            .count(),
        1
    );
    daemon.stop().await;
}

// A pending undo whose operation is no longer the head still keeps its
// dependents out of the carry.
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_undo_is_not_carried() {
    let (daemon, repo) = fixture().await;
    let main = setup(&daemon.client, &repo).await;
    let (a, x, b, _, _, b_client) = a_snapshot_and_b_on_it(&daemon, &repo, &main, None).await;
    b_client
        .transition_change(transition(&repo.id, &b.change_id, State::Proposed))
        .await
        .unwrap();
    let proposed_at = change(&b_client, &repo.id, &b.change_id)
        .await
        .lifecycle
        .unwrap()
        .commit_id;
    let repo_id = repo.id.parse().unwrap();
    let undo_id = "und_00000000000000b7";
    // The undo's operation, written outside the daemon, with its dependent.
    let root = repo.root.clone();
    let x_id: reef_lib::jj::OperationIdHex = x.parse().unwrap();
    let undo_id_owned = undo_id.to_owned();
    let a_workspace = a.id.clone();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(async {
            let mut jj = reef_lib::jj::Repo::open(&root, &test_settings())
                .await
                .unwrap();
            let meta = reef_lib::jj::OpMeta::new(reef_lib::jj::OpKind::Undo, "test: undo")
                .workspace(a_workspace)
                .agent("agent-a")
                .undo(reef_lib::jj::oplog::UndoAttr::new("agent", "own").with_id(undo_id_owned));
            jj.revert_operation(&x_id, &meta, &reef_lib::jj::undo::Landings::default())
                .await
                .unwrap()
                .unwrap();
        });
    })
    .await
    .unwrap();
    // Its record stays pending: no confirm, no dependent rows.
    let record = reef_daemon::db::UndoRecordRow {
        repo_id,
        id: undo_id.to_owned(),
        status: "pending".to_owned(),
        undone_operation_id: x.clone(),
        operation_id: None,
        actor: "agent".to_owned(),
        scope: "own".to_owned(),
        agent: Some("agent-a".to_owned()),
        workspace_id: Some(a.id.clone()),
        session_id: None,
        identity_id: None,
        client_session: None,
        remote_token_id: None,
        remote_token_name: None,
        web_session: None,
        operation_collected: false,
        created_at: reef_daemon::model::Timestamp::now(),
    };
    daemon
        .handle
        .state()
        .db
        .insert_pending_undo(&record)
        .unwrap();
    // Another operation moves the head past the undo, so the head's
    // attribute can no longer name the dependent.
    commit_on(
        &daemon.client,
        &repo.id,
        &main.commit_id,
        &[("moved.txt", "moved\n")],
    )
    .await;

    let state = std::sync::Arc::downgrade(daemon.handle.state());
    let carried = reef_daemon::lifecycle::carry::carry_now(&state, repo_id)
        .await
        .unwrap();
    assert_eq!(carried, 0, "the pending undo's dependent is not carried");
    let lifecycle = change(&b_client, &repo.id, &b.change_id)
        .await
        .lifecycle
        .unwrap();
    assert_eq!(lifecycle.commit_id, proposed_at);
    assert!(lifecycle.amended);
    daemon.stop().await;
}

// 32: GC maps the record's operation ids; the conflict still lists.
#[tokio::test(flavor = "multi_thread")]
async fn gc_maps_the_records() {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
        // Everything older than a second goes; the undo, taken after the
        // sleep below, is kept and its operation id rewritten.
        config.file.gc.undo_window = Duration::from_secs(1);
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let main = setup(&daemon.client, &repo).await;
    let (a, x, b, _, a_client, _) = a_snapshot_and_b_on_it(&daemon, &repo, &main, None).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let undone = a_client
        .undo_operation(undo(&repo.id, &a.id, &x))
        .await
        .unwrap();

    daemon
        .client
        .collect_garbage(&repo.id, false)
        .await
        .unwrap();

    let found = conflicts(&a_client, &repo.id).await;
    let mark = found
        .iter()
        .find(|conflict| {
            conflict.kind() == ConflictKind::UndoneOperation
                && conflict
                    .change
                    .as_ref()
                    .map(|change| change.change_id.as_str())
                    == Some(b.change_id.as_str())
        })
        .expect("B's mark after GC");
    let message = mark.undone.as_ref().unwrap();
    assert_ne!(message.operation_id, "");
    // The undo is within the window: GC keeps it and rewrites its id, which
    // the record mapped; the conflict still reads it.
    assert_ne!(
        message.undo_operation_id,
        undone.operation.clone().unwrap().id,
        "GC rewrote the undo's id"
    );
    a_client
        .get_operation(&repo.id, &message.undo_operation_id)
        .await
        .unwrap();
    daemon.stop().await;
}

// 33: abandoning the dependent drops its mark.
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_dependent_drops_the_mark() {
    let (daemon, repo) = fixture().await;
    let main = setup(&daemon.client, &repo).await;
    let (a, x, b, _, a_client, b_client) =
        a_snapshot_and_b_on_it(&daemon, &repo, &main, None).await;
    a_client
        .undo_operation(undo(&repo.id, &a.id, &x))
        .await
        .unwrap();
    assert!(
        assignments(&a_client, &repo.id)
            .await
            .iter()
            .any(|row| row.change_id == b.change_id && row.kind() == ConflictKind::UndoneOperation)
    );
    b_client
        .abandon_change(AbandonChangeRequest {
            repo: repo.id.clone(),
            workspace: b.id.clone(),
            revision: b.change_id.clone(),
            // The undo rebased it; its current commit is what abandons.
            expected_commit_id: String::new(),
        })
        .await
        .unwrap();

    assert!(
        conflicts(&a_client, &repo.id)
            .await
            .iter()
            .all(|conflict| conflict.kind() != ConflictKind::UndoneOperation)
    );
    eventually("B's assignment is abandoned", || async {
        closed_assignments(&a_client, &repo.id)
            .await
            .iter()
            .any(|row| {
                row.change_id == b.change_id
                    && row.kind() == ConflictKind::UndoneOperation
                    && row.reason() == v1::ConflictAssignmentReason::Abandoned
            })
    })
    .await;
    daemon.stop().await;
}

// 34: a person's undo marks too.
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_undo_marks_too() {
    let (daemon, repo) = fixture().await;
    let main = setup(&daemon.client, &repo).await;
    let (a, x, b, _, _, b_client) = a_snapshot_and_b_on_it(&daemon, &repo, &main, None).await;

    let undone = daemon
        .client
        .undo_operation(undo(&repo.id, &a.id, &x))
        .await
        .unwrap();
    assert_eq!(undone.dependents.len(), 1);
    assert!(undone.dependents[0].marked);
    let found = conflicts(&daemon.client, &repo.id).await;
    let mark = found
        .iter()
        .find(|conflict| conflict.kind() == ConflictKind::UndoneOperation)
        .expect("B's mark");
    let message = mark.undone.as_ref().unwrap();
    assert_eq!(message.actor(), v1::TransitionActor::Human);
    assert_eq!(mark.change.as_ref().unwrap().change_id, b.change_id);

    // The person clears it too: proposing it again is their act.
    b_client
        .transition_change(transition(&repo.id, &b.change_id, State::Proposed))
        .await
        .unwrap();
    assert!(
        conflicts(&daemon.client, &repo.id)
            .await
            .iter()
            .all(|conflict| conflict.kind() != ConflictKind::UndoneOperation)
    );
    daemon.stop().await;
}
