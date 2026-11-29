//! Backpressure on conflicts through the daemon (R3.30, ADR 0098): a change
//! may rest on at most `[conflicts] ancestors` unresolved conflicts through
//! Reef (0 to 32, default 1). A new change on a revision, a move, an edit
//! with `new_on`, and a rebase onto a destination that brings conflicts are
//! refused past the limit with `CONFLICT_ANCESTORS`; editing a conflicted
//! change never is.
//!
//! Conflicts are made as R3.25's and R3.27's tests make them: workspaces
//! write one file, and a change is rebased outside the daemon.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

use std::collections::BTreeMap;
use std::path::Path;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_api::v1::{
    self, Change, CreateWorkspaceRequest, EditFilesRequest, GetChangeRequest, GetConflictRequest,
    GetWorkspaceRequest, ListChangesRequest, ListWorkspacesRequest, MoveWorkspaceRequest,
    RebaseChangeRequest, RebaseMode, Workspace, create_workspace_request, edit_files_request,
    file_edit, move_workspace_request,
};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots, test_settings};
use reef_testing::synth::Preset;
use tonic::Code;

const OWNERS: &str = "version = 1\n[owners]\nidentities = [\"alice\"]\n";

async fn daemon() -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
    })
    .await;
    daemon.handle.state().manager.scheduler().pause_watcher();
    (daemon, repo)
}

/// A daemon whose `main` carries `policy`.
async fn fixture(policy: &str) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = daemon().await;
    policy_on_main(&daemon.client, &repo, policy).await;
    (daemon, repo)
}

/// A daemon whose `main` carries the owners and `conflicts`.
async fn with_conflicts(conflicts: &str) -> (TestDaemon, SyntheticRepo) {
    fixture(&format!("{OWNERS}{conflicts}")).await
}

/// `main` moved to a new commit on `main` (or the root) with `policy`.
async fn policy_on_main(client: &Client, repo: &SyntheticRepo, policy: &str) {
    let on = if bookmark_exists(client, &repo.id).await {
        "main"
    } else {
        "root()"
    };
    let main = client
        .edit_files(EditFilesRequest {
            repo: repo.id.clone(),
            target: Some(edit_files_request::Target::NewOn(on.to_owned())),
            edits: vec![v1::FileEdit {
                path: "reef-policy.toml".to_owned(),
                action: Some(file_edit::Action::Content(policy.as_bytes().to_vec())),
                executable: None,
            }],
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    bookmark(repo, "main", &main.commit_id).await;
}

/// `main` moved to a new commit with no `reef-policy.toml`.
async fn main_without_policy(client: &Client, repo: &SyntheticRepo) {
    let main = client
        .edit_files(EditFilesRequest {
            repo: repo.id.clone(),
            target: Some(edit_files_request::Target::NewOn("root()".to_owned())),
            edits: vec![v1::FileEdit {
                path: "README.md".to_owned(),
                action: Some(file_edit::Action::Content(b"readme\n".to_vec())),
                executable: None,
            }],
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    bookmark(repo, "main", &main.commit_id).await;
}

async fn bookmark_exists(client: &Client, repo: &str) -> bool {
    client
        .get_change(GetChangeRequest {
            repo: repo.to_owned(),
            revision: "main".to_owned(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .is_ok()
}

/// The repository at `root`, loaded at its head with jj-lib.
fn load(root: &Path) -> std::sync::Arc<ReadonlyRepo> {
    use jj_lib::default_backend_factories::{
        default_backend_factories, default_working_copy_factories,
    };
    let settings = test_settings();
    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
        .unwrap()
        .load(
            &settings,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
    pollster::block_on(workspace.repo_loader().load_at_head(None)).unwrap()
}

async fn bookmark(repo: &SyntheticRepo, name: &str, commit: &str) {
    let (root, name, commit) = (repo.root.clone(), name.to_owned(), commit.to_owned());
    tokio::task::spawn_blocking(move || {
        use jj_lib::op_store::RefTarget;
        use jj_lib::ref_name::RefName;
        let repo = load(&root);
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

/// `commit` rebased onto `onto` outside the daemon; the new commit's id.
fn rebase(root: &Path, commit: &str, onto: &str) -> String {
    let repo = load(root);
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let old = pollster::block_on(store.get_commit_async(&CommitId::try_from_hex(commit).unwrap()))
        .unwrap();
    let new = pollster::block_on(jj_lib::rewrite::rebase_commit(
        tx.repo_mut(),
        old.clone(),
        vec![CommitId::try_from_hex(onto).unwrap()],
    ))
    .unwrap();
    tx.repo_mut()
        .set_rewritten_commit(old.id().clone(), new.id().clone());
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("rebase")).unwrap();
    new.id().hex()
}

async fn create(
    client: &Client,
    repo: &str,
    owner: &str,
    start: Option<create_workspace_request::Start>,
) -> Result<Workspace, ClientError> {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: owner.to_owned(),
            start,
            ..CreateWorkspaceRequest::default()
        })
        .await
        .map(|response| response.workspace.unwrap())
}

async fn write(client: &Client, ws: &Workspace, file: &str, text: &str) -> Change {
    let path = Path::new(&ws.path).join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    let snapshot = client.snapshot_workspace("", &ws.id, "").await.unwrap();
    assert!(snapshot.changed);
    client
        .get_change(GetChangeRequest {
            repo: ws.repo_id.clone(),
            revision: snapshot.commit_id,
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

async fn change(client: &Client, repo: &str, change_id: &str) -> Change {
    client
        .get_change(GetChangeRequest {
            repo: repo.to_owned(),
            revision: change_id.to_owned(),
            skip_snapshot: true,
            ..GetChangeRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap()
}

async fn introduced(client: &Client, repo: &str, commit: &str) -> u32 {
    client
        .get_conflict(GetConflictRequest {
            repo: repo.to_owned(),
            revision: commit.to_owned(),
            ..GetConflictRequest::default()
        })
        .await
        .unwrap()
        .conflict
        .unwrap()
        .introduced
}

async fn workspaces(client: &Client, repo: &str) -> Vec<Workspace> {
    client
        .list_workspaces(ListWorkspacesRequest {
            repo: repo.to_owned(),
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap()
}

/// Releases `ws` without a final snapshot, leaving its change.
async fn release(client: &Client, ws: &Workspace) {
    client
        .release_workspace("", &ws.id, false, true)
        .await
        .unwrap();
}

fn of(ws: &Workspace) -> GetWorkspaceRequest {
    GetWorkspaceRequest {
        workspace: ws.id.clone(),
        ..GetWorkspaceRequest::default()
    }
}

/// One conflict introduced by `commit`, rebased onto a change outside the
/// daemon, with the change that carries it.
struct Stack {
    x: Workspace,
    y: Workspace,
    m: Workspace,
    x_change: String,
    y_change: String,
    x1: String,
    y1: String,
}

/// `x` writes line 1 of `f.txt`, `y` a child of `x` writes line 2, and `m`
/// on `main` writes both; `x` is rebased onto `m` outside the daemon, so
/// `x` and `y` each introduce a conflict.
async fn scene(daemon: &TestDaemon, repo: &SyntheticRepo) -> Stack {
    let client = &daemon.client;
    let x = create(client, &repo.id, "x@test", None).await.unwrap();
    let x_change = write(client, &x, "f.txt", "ONE-X\ntwo\nthree\n").await;
    let y = create(
        client,
        &repo.id,
        "y@test",
        Some(create_workspace_request::Start::NewOn(
            x_change.commit_id.clone(),
        )),
    )
    .await
    .unwrap();
    let y_change = write(client, &y, "f.txt", "ONE-X\nTWO-Y\nthree\n").await;
    let m = create(client, &repo.id, "m@test", None).await.unwrap();
    let m_change = write(client, &m, "f.txt", "ONE-M\nTWO-M\nthree\n").await;
    let x1 = rebase(&repo.root, &x_change.commit_id, &m_change.commit_id);
    let y1 = change(client, &repo.id, &y_change.change_id)
        .await
        .commit_id;
    assert!(introduced(client, &repo.id, &x1).await > 0, "{x1}");
    assert!(introduced(client, &repo.id, &y1).await > 0, "{y1}");
    Stack {
        x,
        y,
        m,
        x_change: x_change.change_id,
        y_change: y_change.change_id,
        x1,
        y1,
    }
}

fn reason(error: &ClientError) -> (Code, String) {
    match error {
        ClientError::Rpc { status, reason, .. } => (status.code(), reason.clone()),
        other => panic!("{other:?}"),
    }
}

fn metadata(error: &ClientError) -> &BTreeMap<String, String> {
    match error {
        ClientError::Rpc { metadata, .. } => metadata,
        other => panic!("{other:?}"),
    }
}

fn next(error: &ClientError) -> Vec<String> {
    error.advice().map(|advice| advice.next).unwrap_or_default()
}

// 8. A new change on a base with two unresolved conflicts below it is
// refused, with the metadata and a `next` that lists them.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_change_on_two_conflicts_is_refused() {
    let (daemon, repo) = with_conflicts("").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let before = workspaces(client, &repo.id).await.len();
    let error = create(
        client,
        &repo.id,
        "new@test",
        Some(create_workspace_request::Start::NewOn(s.y1.clone())),
    )
    .await
    .unwrap_err();
    assert_eq!(
        reason(&error),
        (Code::FailedPrecondition, "CONFLICT_ANCESTORS".to_owned())
    );
    let meta = metadata(&error);
    assert_eq!(meta["operation"], "create");
    assert_eq!(meta["commit_id"], s.y1);
    assert_eq!(meta["count"], "2");
    assert_eq!(meta["limit"], "1");
    assert_eq!(meta["policy"], "file");
    assert_eq!(meta["oldest_change_id"], reverse_hex(&s.x_change));
    assert_eq!(
        next(&error),
        vec![
            "reef".to_owned(),
            "conflict".to_owned(),
            "list".to_owned(),
            "--introduced".to_owned(),
            "-r".to_owned(),
            format!("::{} & mutable()", s.y1),
        ]
    );
    assert_eq!(workspaces(client, &repo.id).await.len(), before);
}

// A change id in jj's reverse hex, the spelling people read.
fn reverse_hex(change_id: &str) -> String {
    change_id
        .bytes()
        .map(|digit| match digit {
            b'0'..=b'9' => char::from(b'z' - (digit - b'0')),
            b'a'..=b'f' => char::from(b'p' - (digit - b'a')),
            other => char::from(other),
        })
        .collect()
}

/// The visible children of `revision`, by change id.
async fn children_of(client: &Client, repo: &str, revision: &str) -> Vec<String> {
    client
        .list_changes(ListChangesRequest {
            repo: repo.to_owned(),
            revset: format!("children({revision})"),
            skip_snapshot: true,
            ..ListChangesRequest::default()
        })
        .await
        .unwrap()
        .into_iter()
        .filter_map(|entry| entry.change.map(|change| change.change_id))
        .collect()
}

// 9. One conflict below is allowed, for a create and for an edit; the new
// change inherits the conflict, introducing none.
#[tokio::test(flavor = "multi_thread")]
async fn one_conflict_below_is_allowed() {
    let (daemon, repo) = with_conflicts("").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let created = create(
        client,
        &repo.id,
        "on-x@test",
        Some(create_workspace_request::Start::NewOn(s.x1.clone())),
    )
    .await
    .unwrap();
    assert_eq!(introduced(client, &repo.id, &created.commit_id).await, 0);
    let edited = client
        .edit_files(EditFilesRequest {
            repo: repo.id.clone(),
            workspace: s.m.id.clone(),
            target: Some(edit_files_request::Target::NewOn(s.x1.clone())),
            edits: vec![v1::FileEdit {
                path: "g.txt".to_owned(),
                action: Some(file_edit::Action::Content(b"g\n".to_vec())),
                executable: None,
            }],
            ..EditFilesRequest::default()
        })
        .await
        .unwrap()
        .change
        .unwrap();
    assert_eq!(introduced(client, &repo.id, &edited.commit_id).await, 0);
}

// 10. A move and an edit with `new_on` refuse the same base, and change
// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn move_and_edit_are_refused_too() {
    let (daemon, repo) = with_conflicts("").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let moved = client
        .move_workspace(MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: s.m.id.clone(),
            target: Some(move_workspace_request::Target::NewOn(s.y1.clone())),
            ..MoveWorkspaceRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&moved).1, "CONFLICT_ANCESTORS");
    assert_eq!(metadata(&moved)["operation"], "move");
    let still = client
        .get_workspace(of(&s.m))
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(still.change_id, s.m.change_id);
    let before = children_of(client, &repo.id, &s.y1).await;
    let edited = client
        .edit_files(EditFilesRequest {
            repo: repo.id.clone(),
            workspace: s.m.id.clone(),
            target: Some(edit_files_request::Target::NewOn(s.y1.clone())),
            edits: vec![v1::FileEdit {
                path: "g.txt".to_owned(),
                action: Some(file_edit::Action::Content(b"g\n".to_vec())),
                executable: None,
            }],
            ..EditFilesRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&edited).1, "CONFLICT_ANCESTORS");
    assert_eq!(metadata(&edited)["operation"], "edit");
    assert_eq!(children_of(client, &repo.id, &s.y1).await, before);
}

// 10b. An edit in repository scope names no workspace, and its write would
// create a change on the conflicted base, so it is refused like any other.
#[tokio::test(flavor = "multi_thread")]
async fn edit_in_repository_scope_is_refused_too() {
    let (daemon, repo) = with_conflicts("").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let before = children_of(client, &repo.id, &s.y1).await;
    let error = client
        .edit_files(EditFilesRequest {
            repo: repo.id.clone(),
            target: Some(edit_files_request::Target::NewOn(s.y1.clone())),
            edits: vec![v1::FileEdit {
                path: "g.txt".to_owned(),
                action: Some(file_edit::Action::Content(b"g\n".to_vec())),
                executable: None,
            }],
            ..EditFilesRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&error).1, "CONFLICT_ANCESTORS");
    assert_eq!(metadata(&error)["operation"], "edit");
    assert_eq!(metadata(&error)["count"], "2");
    assert_eq!(children_of(client, &repo.id, &s.y1).await, before);
}

// 11. Editing a conflicted change is the way to resolve it, so it is never
// refused.
#[tokio::test(flavor = "multi_thread")]
async fn editing_a_conflicted_change_is_never_refused() {
    let (daemon, repo) = with_conflicts("").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    create(
        client,
        &repo.id,
        "resolve@test",
        Some(create_workspace_request::Start::Change(s.y1.clone())),
    )
    .await
    .unwrap();
    client
        .move_workspace(MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: s.m.id.clone(),
            target: Some(move_workspace_request::Target::Change(s.y1.clone())),
            ..MoveWorkspaceRequest::default()
        })
        .await
        .unwrap();
}

// 12. `[conflicts] ancestors` sets the limit.
#[tokio::test(flavor = "multi_thread")]
async fn the_policy_sets_the_limit() {
    let (daemon, repo) = with_conflicts("[conflicts]\nancestors = 2\n").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    create(
        client,
        &repo.id,
        "on-y@test",
        Some(create_workspace_request::Start::NewOn(s.y1.clone())),
    )
    .await
    .unwrap();
    policy_on_main(
        client,
        &repo,
        &format!("{OWNERS}[conflicts]\nancestors = 0\n"),
    )
    .await;
    let error = create(
        client,
        &repo.id,
        "on-x@test",
        Some(create_workspace_request::Start::NewOn(s.x1.clone())),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&error).1, "CONFLICT_ANCESTORS");
    assert_eq!(metadata(&error)["count"], "1");
    assert_eq!(metadata(&error)["limit"], "0");
}

// 13. No policy at `trunk()` allows one, the default.
#[tokio::test(flavor = "multi_thread")]
async fn no_policy_allows_one() {
    let (daemon, repo) = daemon().await;
    main_without_policy(&daemon.client, &repo).await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    create(
        client,
        &repo.id,
        "on-x@test",
        Some(create_workspace_request::Start::NewOn(s.x1.clone())),
    )
    .await
    .unwrap();
    let error = create(
        client,
        &repo.id,
        "on-y@test",
        Some(create_workspace_request::Start::NewOn(s.y1.clone())),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&error).1, "CONFLICT_ANCESTORS");
    assert_eq!(metadata(&error)["policy"], "default");
}

// 14. A policy at `trunk()` that does not load allows none, and a clean
// base is still allowed.
#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_policy_allows_none() {
    let (daemon, repo) = with_conflicts("[conflicts]\nancestors = \"one\"\n").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let error = create(
        client,
        &repo.id,
        "on-x@test",
        Some(create_workspace_request::Start::NewOn(s.x1.clone())),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&error).1, "CONFLICT_ANCESTORS");
    assert_eq!(metadata(&error)["limit"], "0");
    assert_eq!(metadata(&error)["policy"], "invalid");
    create(
        client,
        &repo.id,
        "on-main@test",
        Some(create_workspace_request::Start::NewOn("main".to_owned())),
    )
    .await
    .unwrap();
}

// 15. Resolving the oldest conflict lifts the refusal.
#[tokio::test(flavor = "multi_thread")]
async fn resolving_the_oldest_lifts_the_refusal() {
    let (daemon, repo) = with_conflicts("").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let resolve = create(
        client,
        &repo.id,
        "resolve@test",
        Some(create_workspace_request::Start::Change(s.x1.clone())),
    )
    .await
    .unwrap();
    write(client, &resolve, "f.txt", "ONE-M\nTWO-M\nthree\n").await;
    let y2 = change(client, &repo.id, &s.y_change).await.commit_id;
    assert!(introduced(client, &repo.id, &y2).await <= 1, "{y2}");
    create(
        client,
        &repo.id,
        "on-y@test",
        Some(create_workspace_request::Start::NewOn(y2)),
    )
    .await
    .unwrap();
}

// 16. A rebase onto a destination with two unresolved conflicts is
// refused, and writes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_rebase_onto_two_conflicts_is_refused() {
    let (daemon, repo) = with_conflicts("").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let c = create(client, &repo.id, "c@test", None).await.unwrap();
    let c_change = write(client, &c, "g.txt", "g\n").await;
    let error = client
        .rebase_change(RebaseChangeRequest {
            workspace: c.id.clone(),
            revision: "@".to_owned(),
            onto: s.y1.clone(),
            skip_fetch: true,
            ..RebaseChangeRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(
        reason(&error),
        (Code::FailedPrecondition, "CONFLICT_ANCESTORS".to_owned())
    );
    let meta = metadata(&error);
    assert_eq!(meta["operation"], "rebase");
    assert_eq!(meta["count"], "2");
    assert_eq!(meta["commit_id"], s.y1);
    assert_eq!(
        change(client, &repo.id, &c_change.change_id)
            .await
            .commit_id,
        c_change.commit_id
    );
}

// 17. A rebase onto a clean destination is never refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_rebase_onto_a_clean_destination_is_never_refused() {
    let (daemon, repo) = with_conflicts("").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    policy_on_main(
        client,
        &repo,
        &format!("{OWNERS}[conflicts]\nancestors = 1\n"),
    )
    .await;
    // The branch moves M, X and Y, whose workspaces must not be writing
    // them.
    release(client, &s.m).await;
    release(client, &s.y).await;
    release(client, &s.x).await;
    let c = create(client, &repo.id, "c@test", None).await.unwrap();
    let rebased = client
        .rebase_change(RebaseChangeRequest {
            workspace: c.id.clone(),
            revision: s.y1.clone(),
            onto: "main".to_owned(),
            skip_fetch: true,
            ..RebaseChangeRequest::default()
        })
        .await
        .unwrap();
    let moved: Vec<&str> = rebased
        .rebased
        .iter()
        .map(|change| change.change_id.as_str())
        .collect();
    assert!(moved.contains(&s.x_change.as_str()), "{moved:?}");
    assert!(moved.contains(&s.y_change.as_str()), "{moved:?}");
}

// 18. A branch rebase counts its own stack; the source mode moves only the
// change, so its count is the destination's.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_rebase_counts_its_own_stack() {
    let (daemon, repo) = with_conflicts("").await;
    let s = scene(&daemon, &repo).await;
    let client = &daemon.client;
    let p = create(client, &repo.id, "p@test", None).await.unwrap();
    let p_change = write(client, &p, "h.txt", "one\nP-two\nthree\n").await;
    let q = create(client, &repo.id, "q@test", None).await.unwrap();
    let q_change = write(client, &q, "h.txt", "one\nQ-two\nthree\n").await;
    let q1 = rebase(&repo.root, &q_change.commit_id, &p_change.commit_id);
    assert!(introduced(client, &repo.id, &q1).await > 0, "{q1}");
    let r = create(
        client,
        &repo.id,
        "r@test",
        Some(create_workspace_request::Start::NewOn(q1.clone())),
    )
    .await
    .unwrap();
    write(client, &r, "r.txt", "r\n").await;
    // The branch moves P and Q, whose workspaces must not be writing them.
    release(client, &p).await;
    release(client, &q).await;
    let branch = client
        .rebase_change(RebaseChangeRequest {
            workspace: r.id.clone(),
            revision: "@".to_owned(),
            onto: s.x1.clone(),
            skip_fetch: true,
            ..RebaseChangeRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&branch).1, "CONFLICT_ANCESTORS");
    assert_eq!(metadata(&branch)["count"], "2");
    client
        .rebase_change(RebaseChangeRequest {
            workspace: r.id.clone(),
            revision: "@".to_owned(),
            onto: s.x1.clone(),
            mode: RebaseMode::Source.into(),
            skip_fetch: true,
            ..RebaseChangeRequest::default()
        })
        .await
        .unwrap();
}
