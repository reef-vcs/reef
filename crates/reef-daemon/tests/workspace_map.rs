//! The workspace map (R3.36, ADR 0113): one read of where every active
//! workspace's change is, which of them change the same files, and what
//! trunk changed in the last hour. Workspaces write and snapshot
//! explicitly; nothing here waits for the watcher.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use reef_api::v1::{
    self, CreateWorkspaceRequest, GetWorkspaceMapRequest, GetWorkspaceRequest,
    ListOperationsRequest, MoveWorkspaceRequest, Workspace, move_workspace_request,
};
use reef_daemon::client::{Client, ClientError};
use reef_daemon::config::Config;
use reef_daemon::testing::{SyntheticRepo, TestDaemon, no_automatic_snapshots, test_settings};
use reef_testing::synth::Preset;
use tonic::Code;

async fn fixture_with(configure: impl FnOnce(&mut Config)) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        no_automatic_snapshots(config);
        config.file.history.enabled = false;
        configure(config);
    })
    .await;
    init_main(&repo.root);
    (daemon, repo)
}

/// Points `main` at the head's tree as an empty commit written two hours
/// ago, as a clone's trunk would be: a synthetic repository starts with no
/// bookmark, and a trunk written just now would have landed in the map's
/// hour.
fn init_main(root: &Path) {
    use jj_lib::backend::{MillisSinceEpoch, Signature, Timestamp};
    let repo = load(root);
    let head = repo
        .view()
        .get_wc_commit_id(jj_lib::ref_name::WorkspaceName::DEFAULT)
        .unwrap()
        .clone();
    let at = seconds_since_epoch() - 2 * 60 * 60;
    let signature = Signature {
        name: "Reef Test".to_owned(),
        email: "reef-test@example.com".to_owned(),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(at * 1_000),
            tz_offset: 0,
        },
    };
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let head = pollster::block_on(store.get_commit_async(&head)).unwrap();
    let commit = pollster::block_on(
        tx.repo_mut()
            .new_commit(vec![head.id().clone()], head.tree())
            .set_author(signature.clone())
            .set_committer(signature)
            .write(),
    )
    .unwrap();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(commit.id().clone()));
    pollster::block_on(tx.commit("main")).unwrap();
}

async fn fixture() -> (TestDaemon, SyntheticRepo) {
    fixture_with(|_| {}).await
}

async fn create(client: &Client, repo: &str, owner: &str, new_on: Option<&str>) -> Workspace {
    client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.to_owned(),
            owner: owner.to_owned(),
            start: new_on.map(|on| v1::create_workspace_request::Start::NewOn(on.to_owned())),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap()
}

/// Writes `text` to `file` in `ws` and snapshots it.
async fn write(client: &Client, ws: &Workspace, file: &str, text: &str) {
    write_many(client, ws, &[(file, text)]).await;
}

/// Writes every file in `files` to `ws` and snapshots once.
async fn write_many(client: &Client, ws: &Workspace, files: &[(&str, &str)]) {
    for (file, text) in files {
        let path = Path::new(&ws.path).join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    client.snapshot_workspace("", &ws.id, "").await.unwrap();
}

/// The map of `repo`, whole tree or under `path`.
async fn map(client: &Client, repo: &str, path: &str) -> v1::GetWorkspaceMapResponse {
    client
        .get_workspace_map(GetWorkspaceMapRequest {
            repo: repo.to_owned(),
            path: path.to_owned(),
        })
        .await
        .unwrap()
}

fn listed(map: &v1::GetWorkspaceMapResponse) -> BTreeSet<&str> {
    map.workspaces
        .iter()
        .map(|workspace| workspace.workspace_id.as_str())
        .collect()
}

fn of<'a>(map: &'a v1::GetWorkspaceMapResponse, ws: &Workspace) -> &'a v1::MappedWorkspace {
    map.workspaces
        .iter()
        .find(|found| found.workspace_id == ws.id)
        .unwrap_or_else(|| panic!("{} is not on the map", ws.owner))
}

fn areas(workspace: &v1::MappedWorkspace) -> Vec<(&str, u32)> {
    workspace
        .areas
        .iter()
        .map(|area| (area.path.as_str(), area.files))
        .collect()
}

fn overlap_workspace_ids(workspace: &v1::MappedWorkspace) -> Vec<&str> {
    workspace
        .overlaps
        .iter()
        .map(|overlap| overlap.workspace_id.as_str())
        .collect()
}

/// Unix seconds now.
fn seconds_since_epoch() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

fn reason(error: &ClientError) -> (Code, String) {
    match error {
        ClientError::Rpc { status, reason, .. } => (status.code(), reason.clone()),
        other => panic!("{other:?}"),
    }
}

/// The head operation, as the daemon lists it.
async fn head(client: &Client, repo: &str) -> String {
    client
        .list_operations_limited(
            ListOperationsRequest {
                repo: repo.to_owned(),
                ..ListOperationsRequest::default()
            },
            1,
        )
        .await
        .unwrap()
        .items[0]
        .id
        .clone()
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

/// A commit on `parent` writing `files`, outside the daemon, as the jj CLI
/// would; its id. With `move_main`, the `main` bookmark moves to it, and
/// with `at`, its committer time is that many seconds since the epoch.
fn commit_outside_at(
    root: &Path,
    parent: &str,
    files: &[(&str, &str)],
    move_main: bool,
    at: Option<i64>,
) -> String {
    use jj_lib::backend::{CopyId, MillisSinceEpoch, Signature, Timestamp, TreeValue};
    use jj_lib::repo_path::RepoPathBuf;
    let repo = load(root);
    let mut tx = repo.start_transaction();
    let store = tx.repo().store().clone();
    let parent =
        pollster::block_on(store.get_commit_async(&CommitId::try_from_hex(parent).unwrap()))
            .unwrap();
    let mut builder = jj_lib::merged_tree_builder::MergedTreeBuilder::new(parent.tree());
    for (file, text) in files {
        let path = RepoPathBuf::from_internal_string(*file).unwrap();
        let id = pollster::block_on(store.write_file(&path, &mut text.as_bytes())).unwrap();
        builder.set_or_remove(
            path,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
    }
    let tree = pollster::block_on(builder.write_tree()).unwrap();
    let mut builder = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], tree)
        .set_description("outside");
    if let Some(at) = at {
        let signature = Signature {
            name: "Reef Test".to_owned(),
            email: "reef-test@example.com".to_owned(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(at * 1_000),
                tz_offset: 0,
            },
        };
        builder = builder
            .set_author(signature.clone())
            .set_committer(signature);
    }
    let commit = pollster::block_on(builder.write()).unwrap();
    if move_main {
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("main"),
            RefTarget::normal(commit.id().clone()),
        );
    }
    pollster::block_on(tx.commit("outside")).unwrap();
    commit.id().hex()
}

/// `commit_outside_at` written now.
fn commit_outside(root: &Path, parent: &str, files: &[(&str, &str)]) -> String {
    commit_outside_at(root, parent, files, true, None)
}

/// Moves the local `main` bookmark to `commit` outside the daemon.
fn point_main(root: &Path, commit: &str) {
    let repo = load(root);
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("main"),
        RefTarget::normal(CommitId::try_from_hex(commit).unwrap()),
    );
    pollster::block_on(tx.commit("point main")).unwrap();
}

/// `trunk()`'s commit in `root`.
async fn trunk(root: &Path) -> String {
    reef_lib::jj::revset::landed_trunk(&load(root))
        .await
        .unwrap()
        .unwrap()
        .commit_id
        .to_string()
}

// 1
#[tokio::test(flavor = "multi_thread")]
async fn lists_each_workspace_areas_and_overlaps() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    let b = create(client, &repo.id, "agent-b", None).await;
    let c = create(client, &repo.id, "agent-c", None).await;
    write_many(client, &a, &[("src/shared.rs", "a\n"), ("src/a.rs", "a\n")]).await;
    write(client, &b, "src/shared.rs", "b\n").await;
    write(client, &c, "docs/c.md", "# c\n").await;

    let found = map(client, &repo.id, "").await;
    assert_eq!(
        listed(&found),
        BTreeSet::from([a.id.as_str(), b.id.as_str(), c.id.as_str()])
    );
    assert_eq!(found.workspace_count, 3);
    assert_eq!(found.at_operation, head(client, &repo.id).await);
    assert_eq!(found.trunk_commit_id, trunk(&repo.root).await);
    assert_eq!(found.path, "");
    assert_eq!(found.landed_commit_count, 0);
    assert_eq!(found.landed.len(), 0);
    assert!(!found.landed_cut);

    // Newest written first, ties by workspace id.
    let written: Vec<(i64, i32, String)> = found
        .workspaces
        .iter()
        .map(|workspace| {
            let at = workspace.written_at.unwrap();
            (at.seconds, at.nanos, workspace.workspace_id.clone())
        })
        .collect();
    let mut ordered = written.clone();
    ordered.sort_by(|left, right| {
        (right.0, right.1)
            .cmp(&(left.0, left.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    assert_eq!(written, ordered, "newest written first");

    let on_a = of(&found, &a);
    assert_eq!(areas(on_a), [("src/a.rs", 1), ("src/shared.rs", 1)]);
    assert_eq!(on_a.path_count, 2);
    assert!(!on_a.paths_cut);
    assert_eq!(overlap_workspace_ids(on_a), [b.id.as_str()], "{on_a:?}");
    assert_eq!(on_a.overlaps[0].paths, ["src/shared.rs"]);
    assert!(on_a.overlaps[0].active);
    assert_eq!(on_a.overlap_count, 1);
    assert_eq!(of(&found, &b).workspace_id, b.id);
    assert_eq!(
        overlap_workspace_ids(of(&found, &b)),
        [a.id.as_str()],
        "b's list names a"
    );
    assert_eq!(of(&found, &c).overlaps.len(), 0);
    assert_eq!(of(&found, &c).overlap_count, 0);
    daemon.stop().await;
}

// 2
#[tokio::test(flavor = "multi_thread")]
async fn agrees_with_get_workspace() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    let b = create(client, &repo.id, "agent-b", None).await;
    let c = create(client, &repo.id, "agent-c", None).await;
    write_many(client, &a, &[("src/shared.rs", "a\n"), ("src/a.rs", "a\n")]).await;
    write(client, &b, "src/shared.rs", "b\n").await;
    write(client, &c, "docs/c.md", "# c\n").await;

    let found = map(client, &repo.id, "").await;
    for workspace in &found.workspaces {
        let inspected = client
            .get_workspace(GetWorkspaceRequest {
                workspace: workspace.workspace_id.clone(),
                skip_disk_usage: true,
                ..GetWorkspaceRequest::default()
            })
            .await
            .unwrap()
            .workspace
            .unwrap();
        assert_eq!(
            workspace.overlaps, inspected.overlaps,
            "{}",
            workspace.owner
        );
        assert_eq!(workspace.overlap_count, inspected.overlap_count);
    }
    daemon.stop().await;
}

// 2b (#515)
#[tokio::test(flavor = "multi_thread")]
async fn a_landed_workspace_forms_no_pair() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    let b = create(client, &repo.id, "agent-b", None).await;
    write(client, &a, "src/shared.rs", "a\n").await;
    write(client, &b, "src/shared.rs", "b\n").await;
    let before = map(client, &repo.id, "").await;
    assert_eq!(overlap_workspace_ids(of(&before, &a)), [b.id.as_str()]);
    // A's own commit lands on trunk, while A's workspace stays on it.
    point_main(&repo.root, &of(&before, &a).commit_id.clone());
    let found = map(client, &repo.id, "").await;
    assert_eq!(
        listed(&found),
        BTreeSet::from([a.id.as_str(), b.id.as_str()]),
        "both are still active and on the map"
    );
    for workspace in &found.workspaces {
        assert!(workspace.overlaps.is_empty(), "{workspace:?}");
        assert_eq!(workspace.overlap_count, 0);
    }
    daemon.stop().await;
}

// 3
#[tokio::test(flavor = "multi_thread")]
async fn path_filters_by_whole_components() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    let b = create(client, &repo.id, "agent-b", None).await;
    let c = create(client, &repo.id, "agent-c", None).await;
    write_many(client, &a, &[("src/shared.rs", "a\n"), ("src/a.rs", "a\n")]).await;
    write(client, &b, "src/shared.rs", "b\n").await;
    write(client, &c, "docs/c.md", "# c\n").await;

    let under_src = map(client, &repo.id, "src").await;
    assert_eq!(under_src.path, "src");
    assert_eq!(
        listed(&under_src),
        BTreeSet::from([a.id.as_str(), b.id.as_str()])
    );
    for workspace in &under_src.workspaces {
        assert!(
            workspace
                .areas
                .iter()
                .all(|area| area.path.starts_with("src/")),
            "{workspace:?}"
        );
    }
    assert_eq!(
        areas(of(&under_src, &a)),
        [("src/a.rs", 1), ("src/shared.rs", 1)]
    );
    assert_eq!(of(&under_src, &a).path_count, 2);

    let prefix = map(client, &repo.id, "sr").await;
    assert!(prefix.workspaces.is_empty(), "{prefix:?}");
    assert_eq!(prefix.workspace_count, 0);

    let file = map(client, &repo.id, "src/shared.rs").await;
    assert_eq!(
        listed(&file),
        BTreeSet::from([a.id.as_str(), b.id.as_str()])
    );
    assert_eq!(areas(of(&file, &a)), [("src/shared.rs", 1)]);
    assert_eq!(of(&file, &a).path_count, 1);

    let error = client
        .get_workspace_map(GetWorkspaceMapRequest {
            repo: repo.id.clone(),
            path: "../x".to_owned(),
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&error).1, reef_api::error::INVALID_PATH);

    let slashed = map(client, &repo.id, "src/").await;
    assert_eq!(slashed.path, "src");
    assert_eq!(listed(&slashed), listed(&under_src));
    daemon.stop().await;
}

// 4
#[tokio::test(flavor = "multi_thread")]
async fn rolls_up_past_100_paths() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    let mut files: Vec<(String, String)> = (0..150)
        .map(|number| (format!("gen/{number:03}/f.rs"), "x\n".to_owned()))
        .collect();
    files.push(("top.rs".to_owned(), "x\n".to_owned()));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    write_many(client, &a, &files).await;

    let found = map(client, &repo.id, "").await;
    let on_a = of(&found, &a);
    assert_eq!(areas(on_a), [("gen/", 150), ("top.rs", 1)]);
    assert_eq!(on_a.path_count, 151);
    assert!(!on_a.paths_cut);

    let under_gen = map(client, &repo.id, "gen").await;
    assert_eq!(areas(of(&under_gen, &a)), [("gen/", 150)]);
    assert_eq!(of(&under_gen, &a).path_count, 150);

    let one = map(client, &repo.id, "gen/007").await;
    assert_eq!(areas(of(&one, &a)), [("gen/007/f.rs", 1)]);
    assert_eq!(of(&one, &a).path_count, 1);
    daemon.stop().await;
}

// 5
#[tokio::test(flavor = "multi_thread")]
async fn idle_and_released_workspaces() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    let b = create(client, &repo.id, "agent-b", None).await;
    let idle = create(client, &repo.id, "agent-idle", None).await;
    write(client, &a, "shared.txt", "a\n").await;
    write(client, &b, "shared.txt", "b\n").await;
    assert_eq!(
        listed(&map(client, &repo.id, "").await),
        BTreeSet::from([a.id.as_str(), b.id.as_str()])
    );

    client
        .release_workspace("", &b.id, true, false)
        .await
        .unwrap();
    let found = map(client, &repo.id, "").await;
    assert_eq!(listed(&found), BTreeSet::from([a.id.as_str()]));
    assert_eq!(found.workspace_count, 1);
    assert!(!listed(&found).contains(idle.id.as_str()));
    // Its unlanded change still answers a's overlap, as its status does.
    let on_a = of(&found, &a);
    assert_eq!(overlap_workspace_ids(on_a), [b.id.as_str()], "{on_a:?}");
    assert!(!on_a.overlaps[0].active);
    daemon.stop().await;
}

// 6
#[tokio::test(flavor = "multi_thread")]
async fn stacked_work_is_not_an_overlap() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    write(client, &a, "shared.txt", "a\n").await;
    let b = create(client, &repo.id, "agent-b", Some(&a.change_id)).await;
    write(client, &b, "shared.txt", "b\n").await;

    let found = map(client, &repo.id, "").await;
    assert_eq!(
        listed(&found),
        BTreeSet::from([a.id.as_str(), b.id.as_str()])
    );
    assert!(of(&found, &a).overlaps.is_empty(), "{:?}", of(&found, &a));
    assert!(of(&found, &b).overlaps.is_empty(), "{:?}", of(&found, &b));
    daemon.stop().await;
}

// 7
#[tokio::test(flavor = "multi_thread")]
async fn never_snapshots() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    write(client, &a, "src/a.rs", "a\n").await;
    // On disk, never snapshotted.
    std::fs::write(Path::new(&a.path).join("src/b.rs"), "b\n").unwrap();

    let before = head(client, &repo.id).await;
    let found = map(client, &repo.id, "").await;
    assert_eq!(areas(of(&found, &a)), [("src/a.rs", 1)]);
    assert_eq!(
        head(client, &repo.id).await,
        before,
        "the read recorded nothing"
    );
    daemon.stop().await;
}

// 8
#[tokio::test(flavor = "multi_thread")]
async fn refuses_an_unknown_repository() {
    let (daemon, _repo) = fixture().await;
    let client = &daemon.client;
    let error = client
        .get_workspace_map(GetWorkspaceMapRequest {
            repo: "abcd0123".to_owned(),
            path: String::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        reason(&error),
        (
            Code::NotFound,
            reef_api::error::REPOSITORY_NOT_FOUND.to_owned()
        )
    );
    // A READ token passes the remote gate: `scopes_cover_every_method` in
    // tests/remote.rs walks every method `reef_api::methods()` lists.
    assert!(reef_api::methods().any(|path| path.ends_with("/GetWorkspaceMap")));
    daemon.stop().await;
}

// 9
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_workspace_is_listed_on_its_new_change() {
    // Only active workspaces count: the change a move leaves behind is
    // written minutes ago and would still name b otherwise.
    let (daemon, repo) = fixture_with(|config| config.file.overlaps.max_age = Duration::ZERO).await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    let b = create(client, &repo.id, "agent-b", None).await;
    write(client, &a, "shared.txt", "a\n").await;
    write(client, &b, "shared.txt", "b\n").await;
    assert_eq!(
        overlap_workspace_ids(of(&map(client, &repo.id, "").await, &b)),
        [a.id.as_str()]
    );

    client
        .move_workspace(MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: a.id.clone(),
            target: Some(move_workspace_request::Target::NewOn("main".to_owned())),
            ..MoveWorkspaceRequest::default()
        })
        .await
        .unwrap();
    // Its new change is empty, so the map has no paths to show for it.
    let found = map(client, &repo.id, "").await;
    assert_eq!(listed(&found), BTreeSet::from([b.id.as_str()]));
    assert!(of(&found, &b).overlaps.is_empty(), "{:?}", of(&found, &b));

    // Once it writes, it is listed on the new change.
    write(client, &a, "shared.txt", "a2\n").await;
    let found = map(client, &repo.id, "").await;
    let on_a = of(&found, &a);
    assert_eq!(areas(on_a), [("shared.txt", 1)]);
    assert_ne!(on_a.change_id, a.change_id, "on the new change");
    daemon.stop().await;
}

// 9a
#[tokio::test(flavor = "multi_thread")]
async fn landed_paths_cover_the_last_hour() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let a = create(client, &repo.id, "agent-a", None).await;
    write(client, &a, "mine.txt", "a\n").await;

    let two_hours_ago = seconds_since_epoch() - 2 * 60 * 60;
    let root = &repo.root;
    let base = trunk(root).await;
    let base = commit_outside_at(
        root,
        &base,
        &[("old.rs", "old\n")],
        true,
        Some(two_hours_ago),
    );
    let base = commit_outside(root, &base, &[("src/new.rs", "new\n")]);
    commit_outside(root, &base, &[("docs/x.md", "# x\n")]);

    let found = map(client, &repo.id, "").await;
    assert_eq!(
        found
            .landed
            .iter()
            .map(|area| (area.path.as_str(), area.files))
            .collect::<Vec<_>>(),
        [("docs/x.md", 1), ("src/new.rs", 1)],
        "old.rs landed before the hour"
    );
    assert_eq!(found.landed_commit_count, 2);
    assert!(!found.landed_cut);
    let since = found.landed_since.unwrap();
    let expected = seconds_since_epoch() - 60 * 60;
    assert!(
        (since.seconds - expected).abs() <= 5,
        "{since:?} against {expected}"
    );
    // A workspace's areas are unaffected by the landings.
    assert_eq!(areas(of(&found, &a)), [("mine.txt", 1)]);

    let under_src = map(client, &repo.id, "src").await;
    assert_eq!(
        under_src
            .landed
            .iter()
            .map(|area| (area.path.as_str(), area.files))
            .collect::<Vec<_>>(),
        [("src/new.rs", 1)]
    );
    daemon.stop().await;
}

// 9b
#[tokio::test(flavor = "multi_thread")]
async fn no_landing_in_the_hour() {
    let (daemon, repo) = fixture().await;
    let client = &daemon.client;
    let two_hours_ago = seconds_since_epoch() - 2 * 60 * 60;
    let base = trunk(&repo.root).await;
    commit_outside_at(
        &repo.root,
        &base,
        &[("quiet.rs", "quiet\n")],
        true,
        Some(two_hours_ago),
    );

    let first = map(client, &repo.id, "").await;
    assert_eq!(first.landed.len(), 0, "{first:?}");
    assert_eq!(first.landed_commit_count, 0);
    assert!(!first.landed_cut);
    let cache = &daemon.handle.state().map_landed;
    let hits = cache.hits();
    let second = map(client, &repo.id, "").await;
    assert_eq!(second.landed.len(), 0);
    assert_eq!(second.landed_commit_count, 0);
    assert_eq!(cache.hits(), hits + 1, "the second read diffs nothing");
    daemon.stop().await;
}
