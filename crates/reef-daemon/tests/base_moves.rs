//! #424's notice, end to end (ADR 0117 decisions 2 to 5): a workspace whose
//! change another write moved onto a new parent carries a `base_move`, the
//! writer's answer names the workspaces it moved, and its own write, its
//! change's abandon, or its release ends the notice. The brief numbers the
//! tests; test 10 is `db::base_moves::tests` and test 11 `reef-api`'s.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::future::Future;
use std::path::Path;
use std::time::{Duration, Instant};

use reef_api::v1::{
    self, AbandonChangeRequest, CreateIdentityRequest, CreateWorkspaceRequest,
    DescribeChangeRequest, EditFilesRequest, FileEdit, GetWorkspaceRequest, IdentityKind as Kind,
    LandChangeRequest, LifecycleState as State, OperationKind, RebaseChangeRequest,
    TransitionChangeRequest, UndoOperationRequest, Workspace, create_workspace_request,
    edit_files_request, file_edit,
};
use reef_daemon::client::Client;
use reef_daemon::model::WorkspaceId;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, test_settings};
use reef_lib::jj::{OpKind, OpMeta, Repo};
use reef_testing::synth::Preset;

const ALICE: &str = "alice@host";
const BOB: &str = "bob@host";

/// A policy that allows a landing touching nothing the destination changed.
const OPEN: &str = r#"
version = 1

[owners]
identities = ["alice"]

[[rule]]
name = "disjoint"
expr = 'landing.overlap_total == 0'
message = "touches nothing the destination changed"
"#;

/// W1 (alice) with `x.txt` = `v1`, described, and W2 (bob) on W1's commit.
struct Fixture {
    daemon: TestDaemon,
    repo: SyntheticRepo,
    w1: Workspace,
    w2: Workspace,
}

async fn fixture() -> Fixture {
    fixture_with(|_| {}).await
}

async fn fixture_with(configure: impl FnOnce(&mut reef_daemon::config::Config)) -> Fixture {
    common::logs();
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, configure).await;
    // No watcher timing in these tests: each snapshot is taken by hand.
    daemon.handle.state().manager.scheduler().pause_watcher();
    let w1 = create(&daemon, &repo, ALICE, None).await;
    write(&w1, "x.txt", "v1\n");
    snapshot(&daemon, &repo, &w1).await;
    describe(&daemon, &repo, &w1, "pushed change").await;
    let pushed = inspect(&daemon, &repo, &w1).await.commit_id;
    let w2 = create(
        &daemon,
        &repo,
        BOB,
        Some(create_workspace_request::Start::NewOn(pushed)),
    )
    .await;
    write(&w2, "b.txt", "b\n");
    snapshot(&daemon, &repo, &w2).await;
    Fixture {
        daemon,
        repo,
        w1,
        w2,
    }
}

impl Fixture {
    async fn row(&self, ws: &Workspace) -> Workspace {
        inspect(&self.daemon, &self.repo, ws).await
    }

    /// Waits up to twenty seconds for `ready`.
    async fn eventually<F, Fut>(&self, what: &str, mut ready: F)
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
}

async fn create(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    owner: &str,
    start: Option<create_workspace_request::Start>,
) -> Workspace {
    daemon
        .client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            start,
            owner: owner.to_owned(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

fn write(ws: &Workspace, path: &str, contents: &str) {
    let path = Path::new(&ws.path).join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

async fn snapshot(daemon: &TestDaemon, repo: &SyntheticRepo, ws: &Workspace) -> String {
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap()
        .commit_id
}

async fn describe(daemon: &TestDaemon, repo: &SyntheticRepo, ws: &Workspace, text: &str) {
    daemon
        .client
        .describe_change(DescribeChangeRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            description: text.to_owned(),
            ..DescribeChangeRequest::default()
        })
        .await
        .unwrap();
}

/// The workspace as `GetWorkspace` reads it, without a snapshot.
async fn inspect(daemon: &TestDaemon, repo: &SyntheticRepo, ws: &Workspace) -> Workspace {
    daemon
        .client
        .get_workspace(GetWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            skip_disk_usage: true,
            ..GetWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

/// The commit `ws`'s change is on, and its parent's commit.
async fn parent_of(daemon: &TestDaemon, repo: &SyntheticRepo, ws: &Workspace) -> String {
    daemon
        .client
        .get_change(v1::GetChangeRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            revision: "@".to_owned(),
            skip_snapshot: true,
            ..v1::GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
        .parent_commit_ids[0]
        .clone()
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

// 1
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_below_tells_the_workspace_built_on_it() {
    let f = fixture().await;
    let before = f.row(&f.w2).await;
    write(&f.w1, "x.txt", "v2\n");
    let w1_change = f.row(&f.w1).await.change_id;
    snapshot(&f.daemon, &f.repo, &f.w1).await;
    f.eventually("W2's notice and files", || async {
        let row = f.row(&f.w2).await;
        row.base_move.is_some()
            && std::fs::read_to_string(Path::new(&f.w2.path).join("x.txt"))
                .is_ok_and(|text| text == "v2\n")
    })
    .await;

    let row = f.row(&f.w2).await;
    let moved = row.base_move.as_ref().expect("a notice");
    assert_eq!(moved.by_workspace_id, f.w1.id, "the writer");
    assert_eq!(moved.by_owner, ALICE);
    assert_eq!(moved.kind(), OperationKind::Snapshot);
    assert_ne!(moved.operation_id, "");
    assert_ne!(moved.below_change_id, "");
    assert_eq!(
        moved.from_commit_id, before.commit_id,
        "before the first move"
    );
    assert_eq!(moved.to_commit_id, row.commit_id, "after the latest");
    assert_eq!(moved.moves, 1);
    assert!(moved.first_at.is_some() && moved.last_at.is_some());
    // The change below is W1's: the one whose write moved it.
    assert_eq!(moved.below_change_id, w1_change);
    // The notice blocks nothing.
    assert_eq!(row.state(), v1::WorkspaceState::Active);
    // GetStatus carries it too.
    let status = f
        .daemon
        .client
        .get_status(v1::GetStatusRequest {
            repo: f.repo.id.clone(),
            workspace: f.w2.id.clone(),
            skip_snapshot: true,
            ..v1::GetStatusRequest::default()
        })
        .await
        .unwrap();
    let seen = status
        .workspace_status
        .unwrap()
        .workspace
        .unwrap()
        .base_move
        .expect("the status's notice");
    assert_eq!(seen.by_workspace_id, f.w1.id);
    assert_eq!(seen.moves, 1);
}

// 2
#[tokio::test(flavor = "multi_thread")]
async fn repeated_moves_keep_one_notice_and_its_first_commit() {
    let f = fixture().await;
    let before = f.row(&f.w2).await;
    for (index, text) in ["v2\n", "v3\n", "v4\n"].into_iter().enumerate() {
        write(&f.w1, "x.txt", text);
        snapshot(&f.daemon, &f.repo, &f.w1).await;
        let expected = text.to_owned();
        let moves = u32::try_from(index + 1).unwrap();
        f.eventually("each move's follow", || async {
            let row = f.row(&f.w2).await;
            row.base_move
                .as_ref()
                .is_some_and(|moved| moved.moves == moves)
                && std::fs::read_to_string(Path::new(&f.w2.path).join("x.txt"))
                    .is_ok_and(|seen| seen == expected)
        })
        .await;
    }
    f.eventually("three moves", || async {
        f.row(&f.w2)
            .await
            .base_move
            .as_ref()
            .is_some_and(|moved| moved.moves == 3)
    })
    .await;
    let row = f.row(&f.w2).await;
    let moved = row.base_move.as_ref().unwrap();
    assert_eq!(moved.from_commit_id, before.commit_id, "kept");
    assert_eq!(moved.to_commit_id, row.commit_id, "the latest");
}

// 3
#[tokio::test(flavor = "multi_thread")]
async fn an_abandon_below_names_the_moved_workspace_in_its_answer() {
    let f = fixture().await;
    let row = f.row(&f.w2).await;
    let answered = f
        .daemon
        .client
        .abandon_change(AbandonChangeRequest {
            repo: f.repo.id.clone(),
            workspace: f.w1.id.clone(),
            revision: "@".to_owned(),
            ..AbandonChangeRequest::default()
        })
        .await
        .unwrap();
    let moved = answered
        .moved_workspaces
        .iter()
        .find(|moved| moved.workspace_id == f.w2.id)
        .unwrap_or_else(|| panic!("W2 among {:?}", answered.moved_workspaces));
    assert_eq!(moved.owner, BOB);
    assert_eq!(moved.from_commit_id, row.commit_id);
    assert_ne!(moved.to_commit_id, row.commit_id);
    f.eventually("W2's follow of the abandon", || async {
        !Path::new(&f.w2.path).join("x.txt").exists()
    })
    .await;
    let now = f.row(&f.w2).await;
    let notice = now.base_move.as_ref().expect("a notice");
    assert_eq!(notice.kind(), OperationKind::Abandon);
    assert_eq!(notice.by_workspace_id, f.w1.id);
    assert_eq!(notice.to_commit_id, now.commit_id);
}

// 4
#[tokio::test(flavor = "multi_thread")]
async fn the_writer_sees_who_is_built_on_its_change() {
    let f = fixture().await;
    let row = f.row(&f.w1).await;
    assert_eq!(row.workspaces_above_count, 1, "{row:#?}");
    assert_eq!(row.workspaces_above.len(), 1);
    let above = &row.workspaces_above[0];
    assert_eq!(above.workspace_id, f.w2.id);
    assert_eq!(above.owner, BOB);
    // GetStatus reports them for its one workspace.
    let status = f
        .daemon
        .client
        .get_status(v1::GetStatusRequest {
            repo: f.repo.id.clone(),
            workspace: f.w1.id.clone(),
            skip_snapshot: true,
            ..v1::GetStatusRequest::default()
        })
        .await
        .unwrap();
    let status_row = status.workspace_status.unwrap().workspace.unwrap();
    assert_eq!(status_row.workspaces_above_count, 1);
    assert_eq!(status_row.workspaces_above[0].workspace_id, f.w2.id);

    f.daemon
        .client
        .release_workspace(&f.repo.id, &f.w2.id, true, false)
        .await
        .unwrap();
    let row = f.row(&f.w1).await;
    assert!(!row.workspaces_above_unread, "{row:#?}");
    assert!(row.workspaces_above.is_empty(), "{row:#?}");
    assert_eq!(row.workspaces_above_count, 0);
}

async fn status_of(f: &Fixture, ws: &Workspace) -> v1::WorkspaceStatus {
    f.daemon
        .client
        .get_status(v1::GetStatusRequest {
            repo: f.repo.id.clone(),
            workspace: ws.id.clone(),
            skip_snapshot: true,
            ..v1::GetStatusRequest::default()
        })
        .await
        .unwrap()
        .workspace_status
        .unwrap()
}

// #738: the writer's snapshot has rebased W2 in the view, and W2's row
// still names the commit from before until W2 follows.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_that_has_not_followed_yet_is_still_named_above() {
    let f = fixture().await;
    let before = f.row(&f.w2).await.commit_id;
    let scheduler = f.daemon.handle.state().manager.scheduler();
    let hold = scheduler.hold_commits(f.w2.id.parse().unwrap()).await;
    write(&f.w1, "x.txt", "v2\n");
    snapshot(&f.daemon, &f.repo, &f.w1).await;
    f.eventually("W2's follow to reach the hold", || async {
        scheduler.held_commits() == 1
    })
    .await;

    let row = f.row(&f.w1).await;
    assert_eq!(row.workspaces_above_count, 1, "{row:#?}");
    assert_eq!(row.workspaces_above[0].workspace_id, f.w2.id);
    assert_eq!(row.workspaces_above[0].commit_id, before, "not followed");
    let status = status_of(&f, &f.w1).await.workspace.unwrap();
    assert_eq!(status.workspaces_above_count, 1, "{status:#?}");
    drop(hold);
}

// #738: a status loads its view, and the writer's snapshot records a commit
// that view does not have before the status reads who is above.
#[tokio::test(flavor = "multi_thread")]
async fn a_status_whose_view_is_older_than_the_row_still_names_who_is_above() {
    let f = fixture().await;
    let state = f.daemon.handle.state();
    let before = f.row(&f.w1).await.commit_id;
    // With every read permit taken, the status loads its view and waits.
    let mut permits = Vec::new();
    while let Ok(permit) =
        tokio::time::timeout(Duration::from_millis(100), state.reads.permit()).await
    {
        permits.push(permit.unwrap());
    }
    let status = {
        let (client, repo, workspace) =
            (f.daemon.client.clone(), f.repo.id.clone(), f.w1.id.clone());
        tokio::spawn(async move {
            client
                .get_status(v1::GetStatusRequest {
                    repo,
                    workspace,
                    skip_snapshot: true,
                    ..v1::GetStatusRequest::default()
                })
                .await
        })
    };
    // Time to get there. The assertions below fail if it did not.
    tokio::time::sleep(Duration::from_secs(2)).await;
    write(&f.w1, "x.txt", "v2\n");
    snapshot(&f.daemon, &f.repo, &f.w1).await;
    drop(permits);

    let status = status.await.unwrap().unwrap().workspace_status.unwrap();
    let row = status.workspace.unwrap();
    assert_eq!(
        status.working_copy.unwrap().commit_id,
        before,
        "the view is from before the snapshot"
    );
    assert_ne!(row.commit_id, before, "the row is from after it");
    assert_eq!(row.workspaces_above_count, 1, "{row:#?}");
}

// #771: a forgotten workspace's next snapshot puts it on a new change. A
// status that loaded its view before cannot place it, which is no failed read.
#[tokio::test(flavor = "multi_thread")]
async fn a_status_whose_view_cannot_place_a_workspace_reads_the_current_one() {
    let f = fixture().await;
    let state = f.daemon.handle.state();
    forget_jj_workspace(&f.repo.root, &f.w2).await;
    // With every read permit taken, the status loads its view and waits.
    let mut permits = Vec::new();
    while let Ok(permit) =
        tokio::time::timeout(Duration::from_millis(100), state.reads.permit()).await
    {
        permits.push(permit.unwrap());
    }
    let status = {
        let (client, repo, workspace) =
            (f.daemon.client.clone(), f.repo.id.clone(), f.w1.id.clone());
        tokio::spawn(async move {
            client
                .get_status(v1::GetStatusRequest {
                    repo,
                    workspace,
                    skip_snapshot: true,
                    ..v1::GetStatusRequest::default()
                })
                .await
        })
    };
    // Time to get there. A status that had not loaded its view yet would
    // pass without testing this.
    tokio::time::sleep(Duration::from_secs(2)).await;
    write(&f.w2, "b.txt", "b again\n");
    snapshot(&f.daemon, &f.repo, &f.w2).await;
    drop(permits);

    let row = status.await.unwrap().unwrap().workspace_status.unwrap();
    let row = row.workspace.unwrap();
    assert!(!row.workspaces_above_unread, "{row:#?}");
    assert_eq!(row.workspaces_above_count, 1, "{row:#?}");
    assert_eq!(row.workspaces_above[0].workspace_id, f.w2.id);
}

// #738: a failed read is said, never answered as "nobody is above you", and
// the rest of the answer stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_of_who_is_above_is_said_and_the_rest_answers() {
    let f = fixture().await;
    // An operation head that names no operation: the view cannot be loaded.
    let heads = f.repo.root.join(".jj/repo/op_heads/heads");
    std::fs::write(heads.join("0".repeat(127) + "1"), "").unwrap();
    let row = f.row(&f.w1).await;
    assert!(row.workspaces_above_unread, "{row:#?}");
    assert!(row.workspaces_above.is_empty(), "{row:#?}");
    assert_eq!(row.workspaces_above_count, 0);
    assert_eq!(row.path, f.w1.path);
}

/// Forgets `ws`'s jj workspace from outside the daemon, as
/// `jj workspace forget` does.
async fn forget_jj_workspace(root: &Path, ws: &Workspace) {
    let root = root.to_owned();
    let name = ws.id.parse::<WorkspaceId>().unwrap().jj_workspace_name();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(async {
            let mut repo = Repo::open(&root, &test_settings()).await.unwrap();
            let meta = OpMeta::new(OpKind::ReleaseWorkspace, "test: forget");
            repo.forget_workspace(&name, &meta).await.unwrap();
        });
    })
    .await
    .unwrap();
}

// #738: the view has no working copy for a workspace jj forgot, on either
// side of the comparison.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_jj_forgot_is_still_named_above() {
    for upper in [true, false] {
        let f = fixture().await;
        forget_jj_workspace(&f.repo.root, if upper { &f.w2 } else { &f.w1 }).await;
        let row = f.row(&f.w1).await;
        assert!(!row.workspaces_above_unread, "upper {upper}: {row:#?}");
        assert_eq!(row.workspaces_above_count, 1, "upper {upper}: {row:#?}");
        assert_eq!(row.workspaces_above[0].workspace_id, f.w2.id);
    }
}

// #771: the writer's snapshot rebases the forgotten workspace's change, and
// its row keeps the commit from before for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_workspace_is_still_named_after_a_write_below_it() {
    let f = fixture().await;
    forget_jj_workspace(&f.repo.root, &f.w2).await;
    write(&f.w1, "x.txt", "v2\n");
    snapshot(&f.daemon, &f.repo, &f.w1).await;
    let row = f.row(&f.w1).await;
    assert!(!row.workspaces_above_unread, "{row:#?}");
    assert_eq!(row.workspaces_above_count, 1, "{row:#?}");
    assert_eq!(row.workspaces_above[0].workspace_id, f.w2.id);
    let status = status_of(&f, &f.w1).await.workspace.unwrap();
    assert_eq!(status.workspaces_above_count, 1, "{status:#?}");
}

/// Makes `ws`'s row name `change_id` and `commit_id`.
fn record(f: &Fixture, ws: &Workspace, change_id: &str, commit_id: &str) {
    f.daemon
        .handle
        .state()
        .db
        .set_workspace_commit(ws.id.parse().unwrap(), change_id, commit_id, None)
        .unwrap();
}

// #771: either of a forgotten workspace's change and its row's commit places
// it. With neither known, whether it is above cannot be told, on either side
// of the comparison.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_workspace_nothing_places_is_said_to_be_unread() {
    let (no_change, no_commit) = ("e".repeat(32), "f".repeat(40));
    for upper in [true, false] {
        let f = fixture().await;
        let forgotten = if upper { &f.w2 } else { &f.w1 };
        let row = f.row(forgotten).await;
        forget_jj_workspace(&f.repo.root, forgotten).await;
        for (change, commit, above) in [
            (&no_change, &row.commit_id, Some(1)),
            (&row.change_id, &no_commit, Some(1)),
            (&no_change, &no_commit, None),
        ] {
            record(&f, forgotten, change, commit);
            let answer = f.row(&f.w1).await;
            assert_eq!(
                (
                    answer.workspaces_above_unread,
                    answer.workspaces_above_count
                ),
                (above.is_none(), above.unwrap_or(0)),
                "upper {upper}, {change} {commit}: {answer:#?}"
            );
        }
    }
}

/// Releases `ws` as a lapsed lease does: with a final snapshot, unforced.
async fn release(f: &Fixture, ws: &Workspace) {
    f.daemon
        .client
        .release_workspace(&f.repo.id, &ws.id, true, false)
        .await
        .unwrap();
}

async fn abandon(f: &Fixture, workspace: &str, revision: &str) {
    f.daemon
        .client
        .abandon_change(AbandonChangeRequest {
            repo: f.repo.id.clone(),
            workspace: workspace.to_owned(),
            revision: revision.to_owned(),
            ..AbandonChangeRequest::default()
        })
        .await
        .unwrap();
}

/// `ws`'s answer: whether who is above was unread, and how many are.
async fn above(f: &Fixture, ws: &Workspace) -> (bool, u32) {
    let row = f.row(ws).await;
    (row.workspaces_above_unread, row.workspaces_above_count)
}

// #771: jj abandons an empty change when its workspace is forgotten. The
// row's hidden commit still shows it was built on the writer's change, until a
// write below leaves it behind; then nothing shows that it was not.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_forgotten_before_its_first_write_is_never_answered_as_nobody() {
    let f = fixture().await;
    let start = create_workspace_request::Start::NewOn(f.row(&f.w1).await.commit_id);
    let w3 = create(&f.daemon, &f.repo, BOB, Some(start)).await;
    forget_jj_workspace(&f.repo.root, &w3).await;
    assert_eq!(above(&f, &f.w1).await, (false, 2));

    write(&f.w1, "x.txt", "v2\n");
    snapshot(&f.daemon, &f.repo, &f.w1).await;
    assert_eq!(above(&f, &f.w1).await, (true, 0));
    let status = status_of(&f, &f.w1).await.workspace.unwrap();
    assert!(status.workspaces_above_unread, "{status:#?}");

    release(&f, &w3).await;
    assert_eq!(above(&f, &f.w1).await, (false, 1));
}

// #771: the same for a forgotten workspace whose change is then abandoned, on
// either side of the comparison.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_workspace_with_an_abandoned_change_is_never_answered_as_nobody() {
    for upper in [true, false] {
        let f = fixture().await;
        let forgotten = if upper { &f.w2 } else { &f.w1 };
        let commit = f.row(forgotten).await.commit_id;
        forget_jj_workspace(&f.repo.root, forgotten).await;
        abandon(&f, "", &commit).await;
        // An abandon of the writer's change moves W2 off it.
        let after = if upper {
            assert_eq!(above(&f, &f.w1).await, (false, 1));
            write(&f.w1, "x.txt", "v2\n");
            snapshot(&f.daemon, &f.repo, &f.w1).await;
            above(&f, &f.w1).await
        } else {
            above(&f, &f.w1).await
        };
        assert_eq!(after, (true, 0), "upper {upper}");
    }
}

// #771: an active workspace whose change is abandoned gets a new one in the
// view, so it can still be placed.
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_change_of_an_active_workspace_leaves_nothing_unread() {
    let f = fixture().await;
    abandon(&f, &f.w2.id, "@").await;
    assert_eq!(above(&f, &f.w1).await, (false, 1), "upper");
    write(&f.w1, "x.txt", "v2\n");
    snapshot(&f.daemon, &f.repo, &f.w1).await;
    assert_eq!(above(&f, &f.w1).await, (false, 1), "after a write");

    abandon(&f, &f.w1.id, "@").await;
    assert_eq!(above(&f, &f.w1).await, (false, 0), "lower");
    assert_eq!(above(&f, &f.w2).await, (false, 0), "lower, from above");
}

// 5
#[tokio::test(flavor = "multi_thread")]
async fn a_workspaces_own_rebase_ends_its_notice() {
    let f = fixture().await;
    write(&f.w1, "x.txt", "v2\n");
    snapshot(&f.daemon, &f.repo, &f.w1).await;
    f.eventually("W2's notice", || async {
        f.row(&f.w2).await.base_move.is_some()
    })
    .await;
    // Onto the commit below W1's change: off its base.
    let below = parent_of(&f.daemon, &f.repo, &f.w1).await;
    f.daemon
        .client
        .rebase_change(RebaseChangeRequest {
            repo: f.repo.id.clone(),
            workspace: f.w2.id.clone(),
            revision: "@".to_owned(),
            onto: below,
            mode: v1::RebaseMode::Source.into(),
            skip_fetch: true,
            ..RebaseChangeRequest::default()
        })
        .await
        .unwrap();
    assert!(
        f.row(&f.w2).await.base_move.is_none(),
        "its own rebase ended the notice"
    );

    // Also on release: the row is gone.
    let f = fixture().await;
    write(&f.w1, "x.txt", "v2\n");
    snapshot(&f.daemon, &f.repo, &f.w1).await;
    f.eventually("W2's notice", || async {
        f.row(&f.w2).await.base_move.is_some()
    })
    .await;
    let id = f.w2.id.parse().unwrap();
    f.daemon
        .client
        .release_workspace(&f.repo.id, &f.w2.id, true, false)
        .await
        .unwrap();
    assert!(
        f.daemon.handle.state().db.base_move(id).unwrap().is_none(),
        "the row went with the release"
    );
    assert!(f.row(&f.w2).await.base_move.is_none());
}

// 6
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "an undo's half and a landing's half, each a fixture"
)]
async fn an_undo_or_a_landing_records_no_base_move() {
    // An undo. The snapshot it takes back is the newest operation that
    // wrote W1's commit, as an undo requires.
    let f = fixture().await;
    // A notice from an earlier move, so that what the undo does is what the
    // test reads.
    write(&f.w1, "x.txt", "v2\n");
    snapshot(&f.daemon, &f.repo, &f.w1).await;
    f.eventually("W2's notice", || async {
        f.row(&f.w2).await.base_move.is_some()
    })
    .await;
    // W2 decides about its own base: off W1's change, then back on it.
    let below = parent_of(&f.daemon, &f.repo, &f.w1).await;
    f.daemon
        .client
        .rebase_change(RebaseChangeRequest {
            repo: f.repo.id.clone(),
            workspace: f.w2.id.clone(),
            revision: "@".to_owned(),
            onto: below,
            mode: v1::RebaseMode::Source.into(),
            skip_fetch: true,
            ..RebaseChangeRequest::default()
        })
        .await
        .unwrap();
    assert!(f.row(&f.w2).await.base_move.is_none());
    let on_w1 = f.row(&f.w1).await.commit_id;
    f.daemon
        .client
        .move_workspace(v1::MoveWorkspaceRequest {
            repo: f.repo.id.clone(),
            workspace: f.w2.id.clone(),
            target: Some(v1::move_workspace_request::Target::NewOn(on_w1)),
            ..v1::MoveWorkspaceRequest::default()
        })
        .await
        .unwrap();
    assert!(f.row(&f.w2).await.base_move.is_none());

    // The snapshot the undo takes back, which moves W2 and so gives it a
    // notice of its own.
    write(&f.w1, "x.txt", "v3\n");
    let snapshot_op = f
        .daemon
        .client
        .snapshot_workspace(&f.repo.id, &f.w1.id, "")
        .await
        .unwrap()
        .operation
        .unwrap()
        .id;
    f.eventually("W2's notice", || async {
        f.row(&f.w2).await.base_move.is_some()
    })
    .await;
    let before_undo = f.row(&f.w2).await.base_move.unwrap();
    assert_eq!(before_undo.moves, 1);
    f.daemon
        .client
        .undo_operation(UndoOperationRequest {
            repo: f.repo.id.clone(),
            workspace: f.w1.id.clone(),
            operation_id: snapshot_op,
            ..UndoOperationRequest::default()
        })
        .await
        .unwrap();
    f.eventually("W2's follow of the undo", || async {
        std::fs::read_to_string(Path::new(&f.w2.path).join("x.txt"))
            .is_ok_and(|text| text == "v2\n")
    })
    .await;
    let after_undo = f.row(&f.w2).await.base_move.expect("the snapshot's notice");
    assert_eq!(after_undo.moves, 1, "an undo records no base move");
    assert_eq!(
        after_undo.operation_id, before_undo.operation_id,
        "nor replaces the notice with its own"
    );

    // A landing that carries W2.
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        reef_daemon::testing::no_automatic_snapshots(config);
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let client = &daemon.client;
    client
        .create_identity(CreateIdentityRequest {
            name: "alice".to_owned(),
            kind: Kind::Person.into(),
            ..CreateIdentityRequest::default()
        })
        .await
        .unwrap();
    let base = commit_on(client, &repo.id, "root()", &[("README.md", "base\n")]).await;
    let main = commit_on(
        client,
        &repo.id,
        &base.commit_id,
        &[("reef-policy.toml", OPEN)],
    )
    .await;
    bookmark(&repo, "main", &main.commit_id).await;
    let w1 = create(&daemon, &repo, ALICE, None).await;
    write(&w1, "a.txt", "a\n");
    snapshot(&daemon, &repo, &w1).await;
    describe(&daemon, &repo, &w1, "a change to land").await;
    let pushed = inspect(&daemon, &repo, &w1).await.commit_id;
    let w2 = create(
        &daemon,
        &repo,
        BOB,
        Some(create_workspace_request::Start::NewOn(pushed)),
    )
    .await;
    write(&w2, "b.txt", "b\n");
    snapshot(&daemon, &repo, &w2).await;
    client
        .transition_change(TransitionChangeRequest {
            repo: repo.id.clone(),
            workspace: w1.id.clone(),
            revision: "@".to_owned(),
            to: State::Proposed.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    client
        .land_change(LandChangeRequest {
            repo: repo.id.clone(),
            workspace: w1.id.clone(),
            revision: "@".to_owned(),
            wait_ms: 60_000,
            ..LandChangeRequest::default()
        })
        .await
        .unwrap();
    let row = inspect(&daemon, &repo, &w2).await;
    assert!(
        row.base_move.is_none(),
        "a landing records no base move: {row:#?}"
    );
}

// A supersede is a transition: it rebases the dependents onto the
// successor, which is a base move like any other (ADR 0117 decision 4).
#[tokio::test(flavor = "multi_thread")]
async fn a_supersede_below_tells_the_workspace_built_on_it() {
    let f = fixture().await;
    let client = &f.daemon.client;
    let w1 = f.row(&f.w1).await;
    // A successor on W1's parent, as a second workspace's change would be.
    let parent = parent_of(&f.daemon, &f.repo, &f.w1).await;
    let successor = commit_on(client, &f.repo.id, &parent, &[("x.txt", "v2\n")]).await;
    // A proposal needs the trunk it would land on.
    bookmark(&f.repo, "main", &parent).await;
    client
        .transition_change(TransitionChangeRequest {
            repo: f.repo.id.clone(),
            workspace: f.w1.id.clone(),
            revision: "@".to_owned(),
            to: State::Proposed.into(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    let answer = client
        .transition_change(TransitionChangeRequest {
            repo: f.repo.id.clone(),
            workspace: f.w1.id.clone(),
            revision: "@".to_owned(),
            to: State::Superseded.into(),
            superseded_by: successor.change_id.clone(),
            ..TransitionChangeRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(
        answer.operation.as_ref().unwrap().kind(),
        OperationKind::Transition
    );
    f.eventually("W2's notice of the supersede", || async {
        f.row(&f.w2).await.base_move.is_some()
    })
    .await;
    let moved = f.row(&f.w2).await.base_move.unwrap();
    assert_eq!(moved.kind(), OperationKind::Transition, "{moved:#?}");
    assert_eq!(moved.moves, 1);
    assert_eq!(moved.below_change_id, w1.change_id);
    assert_eq!(moved.by_workspace_id, w1.id, "{moved:#?}");
    assert_eq!(moved.by_owner, ALICE);
}

// 7
#[tokio::test(flavor = "multi_thread")]
async fn one_agents_stack_is_told_too() {
    // The same owner on both: decision 3 (a).
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        reef_daemon::testing::no_automatic_snapshots(config);
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    let w1 = create(&daemon, &repo, ALICE, None).await;
    write(&w1, "x.txt", "v1\n");
    snapshot(&daemon, &repo, &w1).await;
    describe(&daemon, &repo, &w1, "pushed change").await;
    let pushed = inspect(&daemon, &repo, &w1).await.commit_id;
    let w2 = create(
        &daemon,
        &repo,
        ALICE,
        Some(create_workspace_request::Start::NewOn(pushed)),
    )
    .await;
    write(&w2, "b.txt", "b\n");
    snapshot(&daemon, &repo, &w2).await;

    write(&w1, "x.txt", "v2\n");
    snapshot(&daemon, &repo, &w1).await;
    let deadline = Instant::now() + Duration::from_secs(20);
    while inspect(&daemon, &repo, &w2).await.base_move.is_none() {
        assert!(Instant::now() < deadline, "W2's notice");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let row = inspect(&daemon, &repo, &w2).await;
    let moved = row.base_move.as_ref().unwrap();
    assert_eq!(moved.by_workspace_id, w1.id);
    assert_eq!(moved.by_owner, ALICE);
}

// 8
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_on_the_same_change_gets_no_notice() {
    let f = fixture().await;
    // A second workspace on W1's change: ADR 0018's.
    let w3 = create(
        &f.daemon,
        &f.repo,
        BOB,
        Some(create_workspace_request::Start::Change(
            f.w1.change_id.clone(),
        )),
    )
    .await;
    write(&f.w1, "x.txt", "v2\n");
    snapshot(&f.daemon, &f.repo, &f.w1).await;
    // Let W3 take its own snapshot, which adopts or diverges as ADR 0018
    // says.
    let _ = snapshot(&f.daemon, &f.repo, &w3).await;
    let row = inspect(&f.daemon, &f.repo, &w3).await;
    assert!(
        row.base_move.is_none(),
        "a move inside one change is no base move: {row:#?}"
    );
}
