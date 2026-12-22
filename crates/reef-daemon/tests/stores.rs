//! Shared dependency stores end to end (R1.20): building and sealing,
//! mounting into workspaces read-only, the missing-store rule, lockfile
//! mismatch detection, failed and timed-out builds, and unmounting before
//! tear-down. Numbered as the brief numbers them; R1.20 adds 13 (restart)
//! and 14 (GC).
//!
//! The fixture is a `small` synthetic repository whose root commit gains a
//! `reef.toml` declaring store `deps` (lockfile `deps.lock`, mounted at
//! `vendor/deps`). On a daemon with `CAP_SYS_ADMIN` (CI's root step) the
//! mounts are read-only bind mounts; elsewhere symlinks.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns; a panic is the failure report"
)]

mod common;

use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{SyntheticRepo, TestDaemon, logs, op_id, test_settings};
use reef_api::v1::{
    self, Attention, Backend, CreateWorkspaceRequest, ListWorkspacesRequest, MissingStores,
    StoreMountMode, Workspace, WorkspaceState, build_store_response, output_line,
};
use reef_daemon::client::ClientError;
use reef_daemon::store::hash_lockfile;
use reef_daemon::testing::no_automatic_snapshots;
use reef_lib::error::{Classify as _, ErrorKind};
use reef_lib::jj::{CommitIdHex, Repo, StartPoint};
use reef_testing::synth::Preset;

const OWNER: &str = "tester@host";
const LOCKFILE: &str = "v1\n";

/// One store whose build copies the lockfile into the store and says so.
const SPEC: &str = r#"
[[store]]
name = "deps"
lockfile = "deps.lock"
mount = "vendor/deps"
build = ["sh", "-c", "mkdir -p \"$REEF_STORE_DIR\" && cp deps.lock \"$REEF_STORE_DIR/manifest\" && echo built"]
"#;

/// `SPEC` with another build command.
fn spec_building(command: &str) -> String {
    format!(
        "[[store]]\nname = \"deps\"\nlockfile = \"deps.lock\"\nmount = \"vendor/deps\"\nbuild = [\"sh\", \"-c\", {command:?}]\n"
    )
}

async fn fixture() -> (TestDaemon, SyntheticRepo) {
    fixture_with(|_| {}).await
}

async fn fixture_with(
    configure: impl FnOnce(&mut reef_daemon::config::Config),
) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, configure).await;
    commit_at_root(&repo.root, &[("reef.toml", SPEC), ("deps.lock", LOCKFILE)]).await;
    (daemon, repo)
}

/// Writes `files` at the registered root and snapshots its `default`
/// workspace, which a create or build without a revision starts on.
async fn commit_at_root(root: &Path, files: &[(&str, &str)]) {
    for (path, contents) in files {
        let path = root.join(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(async {
            let mut repo = Repo::open(&root, &test_settings()).await.unwrap();
            repo.snapshot("edit reef.toml").await.unwrap();
        });
    })
    .await
    .unwrap();
}

fn key_hash() -> String {
    hash_lockfile(LOCKFILE.as_bytes())
}

async fn create(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    missing: MissingStores,
) -> Result<Workspace, ClientError> {
    let response = create_response(daemon, repo, missing).await?;
    Ok(response.workspace.unwrap())
}

async fn create_response(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    missing: MissingStores,
) -> Result<v1::CreateWorkspaceResponse, ClientError> {
    daemon
        .client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: OWNER.to_owned(),
            missing_stores: missing.into(),
            ..CreateWorkspaceRequest::default()
        })
        .await
}

async fn create_ok(daemon: &TestDaemon, repo: &SyntheticRepo) -> Workspace {
    create(daemon, repo, MissingStores::Fail).await.unwrap()
}

/// What a `Stores.Build` stream carried.
#[derive(Debug, Default)]
struct Built {
    /// Each `Started` event, with how many lines came before it.
    started: Vec<(usize, v1::BuildStarted)>,
    lines: Vec<v1::OutputLine>,
    done: Option<v1::BuildResult>,
    error: Option<ClientError>,
}

async fn build_with(daemon: &TestDaemon, repo: &SyntheticRepo, timeout: Duration) -> Built {
    build_named_with(daemon, repo, "deps", timeout).await
}

async fn build_named_with(
    daemon: &TestDaemon,
    repo: &SyntheticRepo,
    name: &str,
    timeout: Duration,
) -> Built {
    let mut built = Built::default();
    let mut stream = match daemon
        .client
        .build_store(&repo.id, name, "", timeout, false)
        .await
    {
        Ok(stream) => stream,
        Err(error) => {
            built.error = Some(error);
            return built;
        }
    };
    loop {
        match stream.message().await {
            Ok(Some(event)) => match event.event.unwrap() {
                build_store_response::Event::Started(started) => {
                    built.started.push((built.lines.len(), started));
                }
                build_store_response::Event::Line(line) => built.lines.push(line),
                build_store_response::Event::Result(done) => built.done = Some(done),
            },
            Ok(None) => return built,
            Err(status) => {
                built.error = Some(ClientError::from(status));
                return built;
            }
        }
    }
}

/// The first event after the build's `Started` (RX.01), which comes first.
async fn first_line(
    events: &mut tonic::Streaming<v1::BuildStoreResponse>,
) -> v1::BuildStoreResponse {
    let started = events.message().await.unwrap().unwrap();
    assert!(
        matches!(started.event, Some(build_store_response::Event::Started(_))),
        "{started:?}"
    );
    events.message().await.unwrap().unwrap()
}

async fn build(daemon: &TestDaemon, repo: &SyntheticRepo) -> v1::BuildResult {
    let built = build_with(daemon, repo, Duration::from_mins(5)).await;
    assert!(built.error.is_none(), "{:?}", built.error);
    built.done.expect("a result")
}

fn mount_of(ws: &Workspace) -> PathBuf {
    Path::new(&ws.path).join("vendor/deps")
}

/// Whether this daemon gives workspaces bind mounts: privileged, and not
/// a FUSE overlay workspace.
fn expects_bind(daemon: &TestDaemon, ws: &Workspace) -> bool {
    daemon.handle.state().manager.stores().privileged() && ws.backend() != Backend::FuseOverlayfs
}

/// Where the store's contents are: `<hash>/<mount's last component>/`.
fn store_dir(daemon: &TestDaemon) -> PathBuf {
    daemon
        .state_dir()
        .join("stores")
        .join("deps")
        .join(key_hash())
        .join("deps")
}

async fn in_use(daemon: &TestDaemon) -> u32 {
    let stores = daemon.client.list_stores("").await.unwrap();
    stores
        .iter()
        .find(|store| store.name == "deps" && store.lockfile_hash == key_hash())
        .map_or(0, |store| store.in_use_by)
}

/// Asserts `ws` has the store at its mount path the way this daemon mounts
/// it: a symlink to the store directory, or a bind mount of it.
fn assert_mounted(daemon: &TestDaemon, ws: &Workspace) {
    let mount = mount_of(ws);
    assert_eq!(ws.stores.len(), 1, "{:?}", ws.stores);
    let mounted = &ws.stores[0];
    assert_eq!(mounted.name, "deps");
    assert_eq!(mounted.lockfile_hash, key_hash());
    assert_eq!(mounted.mount, "vendor/deps");
    assert!(mounted.verified);
    let meta = std::fs::symlink_metadata(&mount).unwrap();
    if expects_bind(daemon, ws) {
        assert_eq!(mounted.mode(), StoreMountMode::Bind);
        assert!(meta.is_dir());
        let store = std::fs::metadata(store_dir(daemon)).unwrap();
        assert_eq!((meta.dev(), meta.ino()), (store.dev(), store.ino()));
    } else {
        assert_eq!(mounted.mode(), StoreMountMode::Symlink);
        assert!(meta.file_type().is_symlink());
        assert_eq!(std::fs::read_link(&mount).unwrap(), store_dir(daemon));
    }
    assert_eq!(
        std::fs::read_to_string(mount.join("manifest")).unwrap(),
        LOCKFILE
    );
}

/// Every file and directory under `dir` without a write bit.
fn assert_sealed(dir: &Path) {
    for entry in walkdir(dir) {
        let mode = std::fs::symlink_metadata(&entry)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o222,
            0,
            "{} is writable ({mode:o})",
            entry.display()
        );
    }
}

fn walkdir(dir: &Path) -> Vec<PathBuf> {
    let mut found = vec![dir.to_owned()];
    let mut index = 0;
    while index < found.len() {
        let path = found[index].clone();
        if path.is_dir() {
            for entry in std::fs::read_dir(&path).unwrap() {
                found.push(entry.unwrap().path());
            }
        }
        index += 1;
    }
    found
}

fn libc_erofs() -> i32 {
    nix::errno::Errno::EROFS as i32
}

fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

// 1
#[tokio::test(flavor = "multi_thread")]
async fn create_without_store_fails_unavailable() {
    let (daemon, repo) = fixture().await;
    let error = create(&daemon, &repo, MissingStores::Fail)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    let message = error.to_string();
    assert!(message.contains(&key_hash()), "{message}");
    // The fix is the detail's `next` (R1.26), not part of the message.
    let advice = error.advice().unwrap();
    assert_eq!(
        advice.next[..6],
        ["reef", "store", "build", "deps", "--repo", repo.id.as_str()]
    );
    assert!(advice.hint.contains("--require-stores"), "{}", advice.hint);
    let listed = daemon
        .client
        .list_workspaces(ListWorkspacesRequest {
            repo: repo.id.clone(),
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap();
    assert!(listed.is_empty(), "a failed create leaves no row");
}

// 2
#[tokio::test(flavor = "multi_thread")]
async fn create_with_skip_marks_attention() {
    let (daemon, repo) = fixture().await;
    let ws = create(&daemon, &repo, MissingStores::Skip).await.unwrap();
    assert_eq!(ws.attention(), Attention::StoreMissing);
    assert!(ws.stores.is_empty(), "nothing mounted: {:?}", ws.stores);
    assert!(std::fs::symlink_metadata(mount_of(&ws)).is_err());
}

// 2b
#[tokio::test(flavor = "multi_thread")]
async fn create_unspecified_skips_a_missing_store() {
    let (daemon, repo) = fixture().await;
    let failed_next = create(&daemon, &repo, MissingStores::Fail)
        .await
        .unwrap_err()
        .advice()
        .unwrap()
        .next;
    let response = daemon
        .client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: OWNER.to_owned(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap();
    let ws = response.workspace.unwrap();
    assert_eq!(ws.attention(), Attention::StoreMissing);
    assert!(ws.stores.is_empty(), "nothing mounted: {:?}", ws.stores);
    assert!(std::fs::symlink_metadata(mount_of(&ws)).is_err());
    let [missing] = &response.missing_stores[..] else {
        panic!("one store left out: {:?}", response.missing_stores);
    };
    assert_eq!(missing.name, "deps");
    assert_eq!(missing.mount, "vendor/deps");
    assert_eq!(missing.lockfile_hash, key_hash());
    assert_eq!(
        failed_next,
        [
            "reef",
            "store",
            "build",
            "deps",
            "--repo",
            &repo.id,
            "--rev",
            &missing.commit_id
        ]
    );
}

/// #602: a store-missing workspace's read names the store it lacks, built
/// from the commit `ws create` named while the lockfile is unchanged and
/// from its working-copy commit once it changed, and whether it has a
/// build yet; a move that mounts it leaves none.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_missing_workspace_names_the_store() {
    let (daemon, repo) = fixture().await;
    let created = daemon
        .client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: OWNER.to_owned(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap();
    let ws = created.workspace.unwrap();
    let read = |ws: &Workspace| {
        let (client, repo, id) = (&daemon.client, repo.id.clone(), ws.id.clone());
        async move {
            client
                .inspect_workspace(&repo, &id, false)
                .await
                .unwrap()
                .workspace
                .unwrap()
        }
    };
    let row = read(&ws).await;
    assert_eq!(row.attention(), Attention::StoreMissing);
    let [missing] = &row.missing_stores[..] else {
        panic!("one store missing: {:?}", row.missing_stores);
    };
    assert_eq!(missing.name, "deps");
    assert_eq!(missing.mount, "vendor/deps");
    assert_eq!(missing.lockfile_hash, key_hash());
    assert_eq!(missing.commit_id, created.missing_stores[0].commit_id);
    assert!(!missing.built);

    let other = create(&daemon, &repo, MissingStores::Skip).await.unwrap();
    std::fs::write(Path::new(&other.path).join("deps.lock"), "v2\n").unwrap();
    let snapshot = daemon
        .client
        .snapshot_workspace(&repo.id, &other.id, "")
        .await
        .unwrap();
    let changed = read(&other).await;
    assert_eq!(changed.missing_stores[0].commit_id, snapshot.commit_id);
    assert_eq!(
        changed.missing_stores[0].lockfile_hash,
        hash_lockfile(b"v2\n")
    );

    let mut stream = daemon
        .client
        .build_store(
            &repo.id,
            "deps",
            &missing.commit_id,
            Duration::from_mins(5),
            false,
        )
        .await
        .unwrap();
    while stream.message().await.unwrap().is_some() {}
    let row = read(&ws).await;
    assert!(row.missing_stores[0].built, "{:?}", row.missing_stores);

    let moved = daemon
        .client
        .move_workspace(v1::MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            target: Some(v1::move_workspace_request::Target::Change(
                ws.change_id.clone(),
            )),
            ..v1::MoveWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(moved.attention(), Attention::Unspecified);
    let row = read(&ws).await;
    assert!(row.missing_stores.is_empty(), "{:?}", row.missing_stores);
}

// 3
#[tokio::test(flavor = "multi_thread")]
async fn build_seals_and_lists() {
    let (daemon, repo) = fixture().await;
    let built = build_with(&daemon, &repo, Duration::from_mins(5)).await;
    assert!(built.error.is_none(), "{:?}", built.error);
    assert!(
        built
            .lines
            .iter()
            .any(|line| line.text == "built" && line.stream() == output_line::Stream::Stdout),
        "{:?}",
        built.lines
    );
    let done = built.done.unwrap();
    assert!(done.sealed);
    assert_eq!(done.exit_code, 0);
    assert_eq!(done.name, "deps");
    assert_eq!(done.lockfile_hash, key_hash());
    assert!(
        !op_id(done.release_operation.as_ref()).is_empty(),
        "the scratch workspace's release"
    );
    assert!(!done.already_built);
    let dir = store_dir(&daemon);
    assert_eq!(Path::new(&done.path), dir);
    assert_eq!(
        std::fs::read_to_string(dir.join("manifest")).unwrap(),
        LOCKFILE
    );
    assert_sealed(&dir);

    let stores = daemon.client.list_stores(&repo.id).await.unwrap();
    assert_eq!(stores.len(), 1, "{stores:?}");
    assert!(stores[0].sealed);
    assert_eq!(stores[0].in_use_by, 0);
    assert_eq!(stores[0].repo_id, repo.id);
    assert!(stores[0].built_at.is_some());

    // The scratch workspace is gone, released as a store build.
    let all = daemon
        .client
        .list_workspaces(ListWorkspacesRequest {
            repo: repo.id.clone(),
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].owner, "reef-store-build");
    assert_eq!(all[0].state(), WorkspaceState::Released);
    assert!(!Path::new(&all[0].path).exists());

    // Built already: answered without a build.
    let again = build(&daemon, &repo).await;
    assert!(again.sealed && again.already_built);
    assert!(
        op_id(again.release_operation.as_ref()).is_empty(),
        "no build ran: {}",
        op_id(again.release_operation.as_ref())
    );
}

// 4
#[tokio::test(flavor = "multi_thread")]
async fn create_mounts_sealed_store() {
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let ws = create_ok(&daemon, &repo).await;
    assert_eq!(ws.attention(), Attention::Unspecified);
    assert_mounted(&daemon, &ws);
    assert_eq!(in_use(&daemon).await, 1);
    // Inspect and List carry it too.
    let inspected = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap();
    assert_eq!(inspected.workspace.unwrap().stores, ws.stores);

    // A forced rebuild would move the store out from under the mount.
    let mut forced = daemon
        .client
        .build_store(&repo.id, "deps", "", Duration::from_mins(1), true)
        .await
        .unwrap();
    let error = ClientError::from(forced.message().await.unwrap_err());
    assert_eq!(error.kind(), ErrorKind::Conflict, "{error}");
    assert!(error.to_string().contains("mounted by 1"), "{error}");
}

// 5
#[tokio::test(flavor = "multi_thread")]
async fn store_is_excluded_from_snapshots() {
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let ws = create_ok(&daemon, &repo).await;
    let mount = mount_of(&ws);
    let error = std::fs::write(mount.join("poison"), "x").unwrap_err();
    if expects_bind(&daemon, &ws) {
        assert_eq!(error.raw_os_error(), Some(libc_erofs()), "{error}");
    } else if !is_root() {
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::PermissionDenied,
            "{error}"
        );
    }
    std::fs::write(Path::new(&ws.path).join("vendor/next.txt"), "beside it\n").unwrap();
    let snapshot = daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert!(snapshot.changed);

    let root = repo.root.clone();
    let commit = snapshot.commit_id.parse().unwrap();
    let (next, deps, manifest) = tokio::task::spawn_blocking(move || {
        pollster::block_on(async {
            let repo = Repo::open(&root, &test_settings()).await.unwrap();
            let mut ids = Vec::new();
            for path in ["vendor/next.txt", "vendor/deps", "vendor/deps/manifest"] {
                let path = reef_lib::jj::RepoPath::from_internal_string(path).unwrap();
                ids.push(repo.file_id_at(&commit, path).await.unwrap());
            }
            (ids[0].clone(), ids[1].clone(), ids[2].clone())
        })
    })
    .await
    .unwrap();
    assert!(next.is_some(), "the file beside the mount is recorded");
    assert_eq!(deps, None, "the mount itself is not in the tree");
    assert_eq!(manifest, None, "nothing under it is");
}

// 6
#[tokio::test(flavor = "multi_thread")]
async fn two_workspaces_share_one_store() {
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let one = create_ok(&daemon, &repo).await;
    let two = create_ok(&daemon, &repo).await;
    assert_mounted(&daemon, &one);
    assert_mounted(&daemon, &two);
    let inode = |ws: &Workspace| {
        std::fs::metadata(mount_of(ws).join("manifest"))
            .unwrap()
            .ino()
    };
    assert_eq!(inode(&one), inode(&two), "one directory");
    assert_eq!(in_use(&daemon).await, 2);
    daemon
        .client
        .release_workspace(&repo.id, &one.id, true, false)
        .await
        .unwrap();
    assert_eq!(in_use(&daemon).await, 1);
}

// 7
#[tokio::test(flavor = "multi_thread")]
async fn lockfile_edit_sets_mismatch() {
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let ws = create_ok(&daemon, &repo).await;
    let lockfile = Path::new(&ws.path).join("deps.lock");
    std::fs::write(&lockfile, "v1\nv2\n").unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let inspected = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(inspected.attention(), Attention::StoreHashMismatch);
    assert!(!inspected.stores[0].verified);
    assert!(mount_of(&ws).join("manifest").is_file(), "the mount stays");

    // Back to the hashed contents: the mark goes.
    std::fs::write(&lockfile, LOCKFILE).unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let inspected = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(inspected.attention(), Attention::Unspecified);
    assert!(inspected.stores[0].verified);
}

// 8
#[tokio::test(flavor = "multi_thread")]
async fn build_failure_keeps_failed_dir() {
    let (daemon, repo) = fixture().await;
    let failing = spec_building("echo partial > \"$REEF_STORE_DIR/partial\"; exit 3");
    commit_at_root(&repo.root, &[("reef.toml", &failing)]).await;
    let done = build(&daemon, &repo).await;
    assert_eq!(done.exit_code, 3);
    assert!(!done.sealed);
    assert!(done.path.contains(".failed-"), "{}", done.path);
    assert_eq!(
        std::fs::read_to_string(Path::new(&done.path).join("deps/partial")).unwrap(),
        "partial\n"
    );
    assert!(!store_dir(&daemon).exists());
    assert!(
        daemon.client.list_stores("").await.unwrap().is_empty(),
        "nothing sealed"
    );
    let error = create(&daemon, &repo, MissingStores::Fail)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable);
    // A later build of the same store is not blocked by the failed one.
    commit_at_root(&repo.root, &[("reef.toml", SPEC)]).await;
    assert!(build(&daemon, &repo).await.sealed);
}

/// The pids of the processes whose command line is `command`, as `pgrep`
/// lists them; empty if none. Exact, so a shell whose script mentions it
/// does not count. Not `ps`: macOS's is setuid root, which a sandboxed
/// test (the self-hosted runner's) cannot exec.
fn running(command: &str) -> String {
    let output = std::process::Command::new("pgrep")
        .args(["-f", "-x", "--", command])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

// 9
#[tokio::test(flavor = "multi_thread")]
async fn build_timeout_kills_process_group() {
    let (daemon, repo) = fixture().await;
    // The `sleep` runs in the background, so killing `sh` alone would leave
    // it; only killing the group ends it.
    let slow = spec_building("echo started; sleep 3171 & wait");
    commit_at_root(&repo.root, &[("reef.toml", &slow)]).await;
    let mut events = daemon
        .client
        .build_store(&repo.id, "deps", "", Duration::from_secs(2), false)
        .await
        .unwrap();
    // Timed from the command's start, not the scratch workspace's create.
    let started = first_line(&mut events).await;
    assert!(
        matches!(started.event, Some(build_store_response::Event::Line(ref line)) if line.text == "started"),
        "{started:?}"
    );
    let begun = Instant::now();
    let error = loop {
        match events.message().await {
            Ok(Some(event)) => {
                assert!(
                    !matches!(event.event, Some(build_store_response::Event::Result(_))),
                    "{event:?}"
                );
            }
            Ok(None) => panic!("the stream ended without an error"),
            Err(status) => break ClientError::from(status),
        }
    };
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{:?}",
        begun.elapsed()
    );
    assert_eq!(error.kind(), ErrorKind::Internal, "{error}");
    assert!(error.to_string().contains("timed out"), "{error}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !running("sleep 3171").is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let left = running("sleep 3171");
    assert!(
        left.is_empty(),
        "the build's process group is still running:\n{left}"
    );
    assert!(
        daemon.client.list_stores("").await.unwrap().is_empty(),
        "nothing sealed"
    );
}

// 9b: a build that exits leaves nothing of its process group behind, so
// nothing writes into the store once it is sealed.
#[tokio::test(flavor = "multi_thread")]
async fn build_leaves_no_processes() {
    let (daemon, repo) = fixture().await;
    let leaky = spec_building("sleep 3173 > /dev/null 2>&1 & mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(&repo.root, &[("reef.toml", &leaky)]).await;
    assert!(build(&daemon, &repo).await.sealed);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !running("sleep 3173").is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let left = running("sleep 3173");
    assert!(left.is_empty(), "the build left processes running:\n{left}");
}

// 10
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_build_rejected() {
    let (daemon, repo) = fixture().await;
    let slow = spec_building("echo started; sleep 3; mkdir -p \"$REEF_STORE_DIR\"");
    commit_at_root(&repo.root, &[("reef.toml", &slow)]).await;
    let mut first = daemon
        .client
        .build_store(&repo.id, "deps", "", Duration::from_mins(1), false)
        .await
        .unwrap();
    let started = first_line(&mut first).await;
    assert!(
        matches!(started.event, Some(build_store_response::Event::Line(ref line)) if line.text == "started"),
        "{started:?}"
    );
    let second = build_with(&daemon, &repo, Duration::from_mins(1)).await;
    let error = second.error.expect("refused");
    assert_eq!(error.kind(), ErrorKind::AlreadyExists, "{error}");
    let mut done = None;
    while let Some(event) = first.message().await.unwrap() {
        if let Some(build_store_response::Event::Result(result)) = event.event {
            done = Some(result);
        }
    }
    assert!(done.unwrap().sealed, "the first build finished");
}

// 11
#[tokio::test(flavor = "multi_thread")]
async fn release_unmounts_before_teardown() {
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let ws = create_ok(&daemon, &repo).await;
    daemon
        .client
        .release_workspace(&repo.id, &ws.id, true, false)
        .await
        .unwrap();
    assert!(!Path::new(&ws.path).exists());
    let dir = store_dir(&daemon);
    assert_eq!(
        std::fs::read_to_string(dir.join("manifest")).unwrap(),
        LOCKFILE
    );
    assert_sealed(&dir);
    assert_eq!(in_use(&daemon).await, 0);
}

// 12
#[cfg(all(target_os = "linux", feature = "privileged-tests"))]
#[tokio::test(flavor = "multi_thread")]
async fn bind_mount_is_read_only() {
    let (daemon, repo) = fixture().await;
    if !daemon.handle.state().manager.stores().privileged() {
        eprintln!("skipped: needs CAP_SYS_ADMIN (run as root)");
        return;
    }
    build(&daemon, &repo).await;
    let ws = create_ok(&daemon, &repo).await;
    if ws.backend() == Backend::FuseOverlayfs {
        eprintln!("skipped: FUSE overlay workspaces get symlinks");
        return;
    }
    assert_eq!(ws.stores[0].mode(), StoreMountMode::Bind);
    let mount = mount_of(&ws);
    let error = std::fs::write(mount.join("poison"), "x").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc_erofs()), "{error}");
    // Root ignores mode bits; only the read-only mount stops it, and the
    // workspace side cannot make that writable.
    let chmod = std::fs::set_permissions(&mount, std::fs::Permissions::from_mode(0o777));
    assert_eq!(chmod.unwrap_err().raw_os_error(), Some(libc_erofs()));
    assert!(std::fs::write(mount.join("poison"), "x").is_err());
    assert_eq!(
        std::fs::metadata(store_dir(&daemon))
            .unwrap()
            .permissions()
            .mode()
            & 0o222,
        0
    );
}

// 13: a restart finds each workspace's mount again.
#[tokio::test(flavor = "multi_thread")]
async fn restart_finds_mounts_again() {
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let snapshotted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = std::sync::Arc::clone(&snapshotted);
    daemon
        .handle
        .state()
        .manager
        .scheduler()
        .on_snapshot(Box::new(move |outcome| {
            sink.lock().unwrap().push(outcome.workspace);
        }));
    let ws = create_ok(&daemon, &repo).await;
    if cfg!(target_os = "linux") {
        // The commit below rebases the workspace onto a new lockfile, which
        // a snapshot of it then reports as `store-hash-mismatch`. On Linux
        // its watch attaches in the background and a full scan follows
        // (R1.32): let that one land first, as nothing snapshots it after.
        let id: reef_daemon::model::WorkspaceId = ws.id.parse().unwrap();
        let begun = Instant::now();
        while !snapshotted.lock().unwrap().contains(&id) {
            assert!(
                begun.elapsed() < Duration::from_secs(30),
                "the attach's snapshot"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let skipped = {
        // A workspace created before the store was rebuilt for a new
        // lockfile, without it.
        commit_at_root(&repo.root, &[("deps.lock", "v2\n")]).await;
        create(&daemon, &repo, MissingStores::Skip).await.unwrap()
    };
    let daemon = daemon.restart().await;
    let reloaded = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(reloaded.stores, ws.stores);
    assert_mounted(&daemon, &reloaded);
    assert_eq!(in_use(&daemon).await, 1);
    let skipped = daemon
        .client
        .inspect_workspace(&repo.id, &skipped.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert!(
        skipped.stores.is_empty(),
        "not mounted: {:?}",
        skipped.stores
    );
    assert_eq!(skipped.attention(), Attention::StoreMissing);
}

// #610: a store-missing workspace's changed lockfile is still unverified
// after a restart, though its mark is not store-hash-mismatch.
#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_changed_lockfile_unverified_under_store_missing() {
    let (daemon, repo) = two_store_fixture().await;
    let ws = create_ok(&daemon, &repo).await;
    let blocked_spec = TWO_STORES.replace(
        "mount = \"vendor/tools\"",
        "mount = \"vendor/blocked/tools\"",
    );
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &blocked_spec),
            ("vendor/blocked", "blocked\n"),
        ],
    )
    .await;
    let moved = daemon
        .client
        .move_workspace(v1::MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            ..v1::MoveWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(moved.attention(), Attention::StoreMissing);
    assert_eq!(moved.stores.len(), 1, "{:?}", moved.stores);
    assert!(moved.stores[0].verified, "the mounted store matches");

    let daemon = daemon.restart().await;
    let after_move = daemon
        .client
        .inspect_workspace(&repo.id, &moved.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(after_move.attention(), Attention::StoreMissing);
    assert_eq!(after_move.stores.len(), 1, "{:?}", after_move.stores);
    assert!(
        after_move.stores[0].verified,
        "a move's base and working-copy lockfiles match"
    );

    std::fs::write(Path::new(&moved.path).join("deps.lock"), "v2\n").unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &moved.id, "")
        .await
        .unwrap();
    let before = daemon
        .client
        .inspect_workspace(&repo.id, &moved.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(before.attention(), Attention::StoreMissing);
    assert!(!before.stores[0].verified);

    let daemon = daemon.restart().await;
    let after = daemon
        .client
        .inspect_workspace(&repo.id, &moved.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(after.attention(), Attention::StoreMissing);
    assert_eq!(after.stores.len(), 1, "{:?}", after.stores);
    assert_eq!(after.stores[0].name, "deps");
    assert!(
        !after.stores[0].verified,
        "a restart must not re-verify a changed lockfile"
    );
}

// #610: with the store-hash-mismatch mark, a restart decides each mounted
// store's verified flag from its own lockfile.
#[tokio::test(flavor = "multi_thread")]
async fn restart_verifies_each_store_on_its_own_lockfile() {
    let (daemon, repo) = two_store_fixture().await;
    let ws = create_ok(&daemon, &repo).await;
    assert_eq!(ws.stores.len(), 2, "{:?}", ws.stores);
    std::fs::write(Path::new(&ws.path).join("deps.lock"), "v2\n").unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let before = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(before.attention(), Attention::StoreHashMismatch);
    let verified = |ws: &Workspace| -> Vec<(String, bool)> {
        let mut stores: Vec<(String, bool)> = ws
            .stores
            .iter()
            .map(|store| (store.name.clone(), store.verified))
            .collect();
        stores.sort();
        stores
    };
    let expected = [("deps".to_owned(), false), ("tools".to_owned(), true)];
    assert_eq!(verified(&before), expected);

    let daemon = daemon.restart().await;
    let after = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(after.attention(), Attention::StoreHashMismatch);
    assert_eq!(
        verified(&after),
        expected,
        "only the store whose lockfile changed is unverified"
    );
}

/// Each mounted store's name and whether it is verified, sorted by name.
fn verified_stores(ws: &Workspace) -> Vec<(String, bool)> {
    let mut stores: Vec<(String, bool)> = ws
        .stores
        .iter()
        .map(|store| (store.name.clone(), store.verified))
        .collect();
    stores.sort();
    stores
}

// #626: a symlinked lockfile of a store the workspace does not mount must
// not re-verify a mounted store whose own lockfile changed.
#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_changed_lockfile_unverified_beside_symlinked_lockfile() {
    let (daemon, repo) = two_store_fixture().await;
    let ws = create_ok(&daemon, &repo).await;
    let blocked_spec = TWO_STORES.replace(
        "mount = \"vendor/tools\"",
        "mount = \"vendor/blocked/tools\"",
    );
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &blocked_spec),
            ("vendor/blocked", "blocked\n"),
        ],
    )
    .await;
    let moved = daemon
        .client
        .move_workspace(v1::MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            ..v1::MoveWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(moved.attention(), Attention::StoreMissing);
    assert_eq!(moved.stores.len(), 1, "{:?}", moved.stores);

    let root = Path::new(&moved.path);
    std::fs::remove_file(root.join("tools.lock")).unwrap();
    std::os::unix::fs::symlink("deps.lock", root.join("tools.lock")).unwrap();
    std::fs::write(root.join("deps.lock"), "v2\n").unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &moved.id, "")
        .await
        .unwrap();
    let before = daemon
        .client
        .inspect_workspace(&repo.id, &moved.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(before.attention(), Attention::StoreMissing);
    assert!(!before.stores[0].verified);

    let daemon = daemon.restart().await;
    let after = daemon
        .client
        .inspect_workspace(&repo.id, &moved.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(after.attention(), Attention::StoreMissing);
    assert_eq!(after.stores.len(), 1, "{:?}", after.stores);
    assert_eq!(after.stores[0].name, "deps");
    assert!(
        !after.stores[0].verified,
        "a symlinked lockfile of another store must not re-verify deps"
    );
}

// #626: in a running daemon, a lockfile that is no regular file unverifies
// only its own store, marks the workspace, and clears once restored.
#[tokio::test(flavor = "multi_thread")]
async fn symlinked_lockfile_unverifies_only_its_own_store() {
    let (daemon, repo) = two_store_fixture().await;
    let ws = create_ok(&daemon, &repo).await;
    let both_verified = [("deps".to_owned(), true), ("tools".to_owned(), true)];
    assert_eq!(verified_stores(&ws), both_verified);

    let root = Path::new(&ws.path);
    std::fs::remove_file(root.join("tools.lock")).unwrap();
    std::os::unix::fs::symlink("deps.lock", root.join("tools.lock")).unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let changed = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(changed.attention(), Attention::StoreHashMismatch);
    assert_eq!(
        verified_stores(&changed),
        [("deps".to_owned(), true), ("tools".to_owned(), false)],
        "only the store whose lockfile is a symlink is unverified"
    );

    std::fs::remove_file(root.join("tools.lock")).unwrap();
    std::fs::write(root.join("tools.lock"), "t1\n").unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let restored = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(restored.attention(), Attention::Unspecified);
    assert_eq!(verified_stores(&restored), both_verified);
}

// #633: a snapshot that records its commit and then fails before checking
// the lockfiles leaves the new commit unchecked; the next snapshot checks it.
#[tokio::test(flavor = "multi_thread")]
async fn failed_snapshot_still_checks_the_new_commit() {
    let (daemon, repo) = two_store_fixture().await;
    let ws = create_ok(&daemon, &repo).await;
    let both_verified = [("deps".to_owned(), true), ("tools".to_owned(), true)];
    assert_eq!(verified_stores(&ws), both_verified);
    let scheduler = daemon.handle.state().manager.scheduler();
    scheduler.fail_finishes(true);
    std::fs::write(Path::new(&ws.path).join("deps.lock"), "v2\n").unwrap();
    let failed = daemon.client.snapshot_workspace(&repo.id, &ws.id, "").await;
    assert!(failed.is_err(), "the finish hook fails the snapshot");
    scheduler.fail_finishes(false);
    let snapshot = daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert!(
        !snapshot.changed,
        "the failed snapshot had recorded the change"
    );
    let inspected = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(inspected.attention(), Attention::StoreHashMismatch);
    assert_eq!(
        verified_stores(&inspected),
        [("deps".to_owned(), false), ("tools".to_owned(), true)]
    );
}

// #633: a restart after the failed snapshot has no checked commit; the
// first snapshot after restore checks the lockfiles and sets the mark.
#[tokio::test(flavor = "multi_thread")]
async fn restart_then_snapshot_marks_the_unchecked_lockfile() {
    let (daemon, repo) = two_store_fixture().await;
    let ws = create_ok(&daemon, &repo).await;
    let scheduler = daemon.handle.state().manager.scheduler();
    scheduler.fail_finishes(true);
    std::fs::write(Path::new(&ws.path).join("deps.lock"), "v2\n").unwrap();
    let failed = daemon.client.snapshot_workspace(&repo.id, &ws.id, "").await;
    assert!(failed.is_err(), "the finish hook fails the snapshot");

    let daemon = daemon.restart().await;
    let restored = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    let expected = [("deps".to_owned(), false), ("tools".to_owned(), true)];
    assert_eq!(verified_stores(&restored), expected);
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let after = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(after.attention(), Attention::StoreHashMismatch);
    assert_eq!(verified_stores(&after), expected);
}

// #645: a restart checks the lockfiles at the row's commit and sets
// store-hash-mismatch at once; a workspace only read afterwards has the mark
// without any snapshot running.
#[tokio::test(flavor = "multi_thread")]
async fn restart_marks_the_changed_lockfile_before_any_snapshot() {
    let (daemon, repo) = two_store_fixture_with(no_automatic_snapshots).await;
    let ws = create_ok(&daemon, &repo).await;
    let scheduler = daemon.handle.state().manager.scheduler();
    scheduler.fail_finishes(true);
    std::fs::write(Path::new(&ws.path).join("deps.lock"), "v2\n").unwrap();
    let failed = daemon.client.snapshot_workspace(&repo.id, &ws.id, "").await;
    assert!(failed.is_err(), "the finish hook fails the snapshot");

    let daemon = daemon.restart().await;
    let restored = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(restored.attention(), Attention::StoreHashMismatch);
    assert_eq!(
        verified_stores(&restored),
        [("deps".to_owned(), false), ("tools".to_owned(), true)]
    );
}

// #645: a restart whose lockfiles all match clears a stale
// store-hash-mismatch mark on the row.
#[tokio::test(flavor = "multi_thread")]
async fn restart_clears_stale_store_hash_mismatch_when_lockfile_matches() {
    let (daemon, repo) = two_store_fixture_with(no_automatic_snapshots).await;
    let ws = create_ok(&daemon, &repo).await;
    let root = Path::new(&ws.path);
    std::fs::write(root.join("deps.lock"), "v2\n").unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let mismatched = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(mismatched.attention(), Attention::StoreHashMismatch);

    // Put the original lockfile back and record it with a failed finish, so
    // the row's commit matches the mounted stores while the mark stays stale.
    let scheduler = daemon.handle.state().manager.scheduler();
    scheduler.fail_finishes(true);
    std::fs::write(root.join("deps.lock"), LOCKFILE).unwrap();
    let failed = daemon.client.snapshot_workspace(&repo.id, &ws.id, "").await;
    assert!(failed.is_err(), "the finish hook fails the snapshot");
    let stale = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(stale.attention(), Attention::StoreHashMismatch);

    let daemon = daemon.restart().await;
    let restored = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(restored.attention(), Attention::Unspecified);
    assert_eq!(
        verified_stores(&restored),
        [("deps".to_owned(), true), ("tools".to_owned(), true)]
    );
}

// #645: a restart's store check leaves a stronger mark in place when a
// lockfile mismatches.
#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_a_stronger_mark_on_a_changed_lockfile() {
    let (daemon, repo) = two_store_fixture_with(no_automatic_snapshots).await;
    let ws = create_ok(&daemon, &repo).await;
    let blocked_spec = TWO_STORES.replace(
        "mount = \"vendor/tools\"",
        "mount = \"vendor/blocked/tools\"",
    );
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &blocked_spec),
            ("vendor/blocked", "blocked\n"),
        ],
    )
    .await;
    let moved = daemon
        .client
        .move_workspace(v1::MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            ..v1::MoveWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(moved.attention(), Attention::StoreMissing);
    assert_eq!(moved.stores.len(), 1, "{:?}", moved.stores);

    let scheduler = daemon.handle.state().manager.scheduler();
    scheduler.fail_finishes(true);
    std::fs::write(Path::new(&moved.path).join("deps.lock"), "v2\n").unwrap();
    let failed = daemon
        .client
        .snapshot_workspace(&repo.id, &moved.id, "")
        .await;
    assert!(failed.is_err(), "the finish hook fails the snapshot");

    let daemon = daemon.restart().await;
    let restored = daemon
        .client
        .inspect_workspace(&repo.id, &moved.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(restored.attention(), Attention::StoreMissing);
    assert_eq!(restored.stores.len(), 1, "{:?}", restored.stores);
    assert!(!restored.stores[0].verified);
}

// #645: a restart with no store mounted again keeps a real
// store-hash-mismatch mark, as the snapshot check does.
#[tokio::test(flavor = "multi_thread")]
async fn restart_with_no_store_mounted_keeps_the_mark() {
    let (daemon, repo) = fixture_with(no_automatic_snapshots).await;
    build(&daemon, &repo).await;
    let ws = create_ok(&daemon, &repo).await;
    if expects_bind(&daemon, &ws) {
        // A bind mount cannot be removed from inside the workspace.
        return;
    }
    std::fs::write(Path::new(&ws.path).join("deps.lock"), "v2\n").unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let marked = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(marked.attention(), Attention::StoreHashMismatch);

    let scheduler = daemon.handle.state().manager.scheduler();
    scheduler.fail_finishes(true);
    std::fs::remove_file(mount_of(&ws)).unwrap();
    let daemon = daemon.restart().await;
    let restored = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert!(restored.stores.is_empty(), "{:?}", restored.stores);
    assert_eq!(restored.attention(), Attention::StoreHashMismatch);
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let after = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(after.attention(), Attention::StoreHashMismatch);
}

/// Makes updates of a workspace's attention column matching `when` fail, as
/// a full disk fails SQLite writes, until [`allow_attention_writes`].
fn fail_attention_writes(db: &Path, when: &str) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.busy_timeout(Duration::from_secs(10)).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER failing_attention BEFORE UPDATE OF attention ON workspaces
         WHEN {when}
         BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;"
    ))
    .unwrap();
}

fn allow_attention_writes(db: &Path) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.busy_timeout(Duration::from_secs(10)).unwrap();
    conn.execute_batch("DROP TRIGGER failing_attention")
        .unwrap();
}

// #650: a failed store-hash-mismatch write after a snapshot records no
// check, so the next snapshot at the same commit retries the mark.
#[tokio::test(flavor = "multi_thread")]
async fn failed_store_mark_write_is_retried_at_the_next_snapshot() {
    logs();
    let (daemon, repo) = two_store_fixture_with(no_automatic_snapshots).await;
    let ws = create_ok(&daemon, &repo).await;
    let db = daemon.state_dir().join("reef.sqlite3");
    fail_attention_writes(
        &db,
        &format!(
            "NEW.id = '{}' AND NEW.attention = 'store-hash-mismatch'",
            ws.id
        ),
    );
    std::fs::write(Path::new(&ws.path).join("deps.lock"), "v2\n").unwrap();
    let first = daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert!(first.changed);
    assert!(
        logs().has_line(&[
            "ERROR",
            ws.id.as_str(),
            "cannot mark the workspace",
            "injected write failure",
        ]),
        "the failed mark write is logged"
    );
    let unmarked = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(unmarked.commit_id, first.commit_id);
    assert_eq!(unmarked.attention(), Attention::Unspecified);

    allow_attention_writes(&db);
    let retried = daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert_eq!(retried.commit_id, first.commit_id, "same commit");
    assert!(!retried.changed, "nothing changed between the snapshots");
    let marked = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(marked.attention(), Attention::StoreHashMismatch);
    assert_eq!(
        verified_stores(&marked),
        [("deps".to_owned(), false), ("tools".to_owned(), true)]
    );
}

// #650: a failed store-hash-mismatch clear records no check, so the next
// snapshot at the same commit retries the clear.
#[tokio::test(flavor = "multi_thread")]
async fn failed_store_mark_clear_is_retried_at_the_next_snapshot() {
    logs();
    let (daemon, repo) = two_store_fixture_with(no_automatic_snapshots).await;
    let ws = create_ok(&daemon, &repo).await;
    let root = Path::new(&ws.path);
    std::fs::write(root.join("deps.lock"), "v2\n").unwrap();
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let mismatched = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(mismatched.attention(), Attention::StoreHashMismatch);

    // Restore the lockfile and record it with a failed finish, so the row's
    // commit matches the mounted stores while the mark stays stale (#645).
    let scheduler = daemon.handle.state().manager.scheduler();
    scheduler.fail_finishes(true);
    std::fs::write(root.join("deps.lock"), LOCKFILE).unwrap();
    let failed = daemon.client.snapshot_workspace(&repo.id, &ws.id, "").await;
    assert!(failed.is_err(), "the finish hook fails the snapshot");
    scheduler.fail_finishes(false);
    let stale = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(stale.attention(), Attention::StoreHashMismatch);

    let db = daemon.state_dir().join("reef.sqlite3");
    fail_attention_writes(
        &db,
        &format!("NEW.id = '{}' AND NEW.attention IS NULL", ws.id),
    );
    let attempted = daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert!(!attempted.changed, "nothing changed between the snapshots");
    assert!(
        logs().has_line(&[
            "ERROR",
            ws.id.as_str(),
            "cannot mark the workspace",
            "injected write failure",
        ]),
        "the failed mark clear is logged"
    );
    let still_marked = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(still_marked.commit_id, attempted.commit_id);
    assert_eq!(still_marked.attention(), Attention::StoreHashMismatch);

    allow_attention_writes(&db);
    let retried = daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    assert_eq!(retried.commit_id, attempted.commit_id, "same commit");
    assert!(!retried.changed, "nothing changed between the snapshots");
    let cleared = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(cleared.attention(), Attention::Unspecified);
    assert_eq!(
        verified_stores(&cleared),
        [("deps".to_owned(), true), ("tools".to_owned(), true)]
    );
}

// #633: unchanged lockfiles stay verified and unmarked after a create and
// after a move, including snapshots at the commit already checked.
#[tokio::test(flavor = "multi_thread")]
async fn unchanged_lockfiles_stay_verified_after_create_and_move() {
    let (daemon, repo) = two_store_fixture().await;
    let ws = create_ok(&daemon, &repo).await;
    let both_verified = [("deps".to_owned(), true), ("tools".to_owned(), true)];
    assert_eq!(verified_stores(&ws), both_verified);
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let after_create = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(after_create.attention(), Attention::Unspecified);
    assert_eq!(verified_stores(&after_create), both_verified);

    let moved = daemon
        .client
        .move_workspace(v1::MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            target: Some(v1::move_workspace_request::Target::Change(
                ws.change_id.clone(),
            )),
            ..v1::MoveWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(moved.attention(), Attention::Unspecified);
    assert_eq!(verified_stores(&moved), both_verified);
    daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let after_move = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(after_move.attention(), Attention::Unspecified);
    assert_eq!(verified_stores(&after_move), both_verified);
}

// 14: GC removes a store nothing names or mounts, and keeps the others.
#[tokio::test(flavor = "multi_thread")]
async fn gc_removes_unused_stores() {
    let (daemon, repo) = fixture_with(|config| {
        config.file.gc.undo_window = Duration::ZERO;
    })
    .await;
    build(&daemon, &repo).await;
    let old = store_dir(&daemon);
    // The default start's lockfile moves on; v1's store is unused.
    commit_at_root(&repo.root, &[("deps.lock", "v2\n")]).await;
    let v2 = build(&daemon, &repo).await;
    assert!(v2.sealed);
    // A failed build's directory is a leftover GC removes too.
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &spec_building("exit 1")),
            ("deps.lock", "v3\n"),
        ],
    )
    .await;
    let failed = build(&daemon, &repo).await;
    assert!(!failed.sealed);
    commit_at_root(&repo.root, &[("reef.toml", SPEC), ("deps.lock", "v2\n")]).await;
    let mounted = create_ok(&daemon, &repo).await;
    assert_eq!(mounted.stores[0].lockfile_hash, v2.lockfile_hash);
    tokio::time::sleep(Duration::from_millis(10)).await;

    let dry = daemon.client.collect_garbage(&repo.id, true).await.unwrap();
    assert_eq!(dry.reports[0].stores_removed, 2, "{:?}", dry.reports[0]);
    assert!(old.exists(), "a dry run removes nothing");
    let report = daemon
        .client
        .collect_garbage(&repo.id, false)
        .await
        .unwrap();
    let report = &report.reports[0];
    assert_eq!(report.stores_removed, 2, "{report:?}");
    assert!(report.store_bytes_freed > 0);
    assert!(!old.exists());
    assert!(!Path::new(&failed.path).exists());
    assert!(
        Path::new(&v2.path).join("manifest").is_file(),
        "in use and named"
    );
    let listed = daemon.client.list_stores("").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].lockfile_hash, v2.lockfile_hash);
}

/// R1.06: after a lockfile edit, a move to the workspace's own change
/// fails while the new lockfile has no build, changing nothing, then
/// remounts the store once it is built (ADR 0022's fix for a mismatch).
#[tokio::test(flavor = "multi_thread")]
async fn move_to_own_change_remounts_rebuilt_store() {
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let ws = create_ok(&daemon, &repo).await;
    std::fs::write(Path::new(&ws.path).join("deps.lock"), "v2\n").unwrap();
    let snapshot = daemon
        .client
        .snapshot_workspace(&repo.id, &ws.id, "")
        .await
        .unwrap();
    let to_own_change = |change: String| v1::MoveWorkspaceRequest {
        repo: repo.id.clone(),
        workspace: ws.id.clone(),
        target: Some(v1::move_workspace_request::Target::Change(change)),
        ..v1::MoveWorkspaceRequest::default()
    };

    let error = daemon
        .client
        .move_workspace(to_own_change(ws.change_id.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error:?}");
    // `ws move` has `--skip-missing-stores` and no `--require-stores`.
    let hint = error.advice().unwrap().hint;
    assert!(hint.contains("--skip-missing-stores"), "{hint}");
    assert!(!hint.contains("--require-stores"), "{hint}");
    let row = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(row.commit_id, snapshot.commit_id, "nothing moved");
    assert_eq!(row.attention(), Attention::StoreHashMismatch);
    assert_eq!(
        row.stores[0].lockfile_hash,
        key_hash(),
        "the old store stays"
    );
    assert!(mount_of(&ws).join("manifest").is_file());

    let mut stream = daemon
        .client
        .build_store(
            &repo.id,
            "deps",
            &snapshot.commit_id,
            Duration::from_mins(5),
            false,
        )
        .await
        .unwrap();
    while stream.message().await.unwrap().is_some() {}
    let moved = daemon
        .client
        .move_workspace(to_own_change(ws.change_id.clone()))
        .await
        .unwrap();
    assert_eq!(
        op_id(moved.operation.as_ref()),
        "",
        "the pointer did not move"
    );
    let after = moved.workspace.unwrap();
    assert_eq!(after.commit_id, snapshot.commit_id);
    assert_eq!(after.attention(), Attention::Unspecified);
    assert_eq!(after.stores.len(), 1);
    assert_eq!(after.stores[0].lockfile_hash, hash_lockfile(b"v2\n"));
    assert!(after.stores[0].verified);
    assert_eq!(
        std::fs::read_to_string(mount_of(&ws).join("manifest")).unwrap(),
        "v2\n"
    );
    assert_eq!(in_use(&daemon).await, 0, "the old store is free");
}

// An agent that replaced a store's link with a directory of its own (npm
// 11's `npm install`, or `rm` and then `npm ci`) keeps that directory
// through a move, and the move mounts the workspace's other stores (#600).
#[tokio::test(flavor = "multi_thread")]
async fn move_keeps_the_workspace_s_own_directory_and_mounts_the_rest() {
    let (daemon, repo) = fixture().await;
    let two = format!(
        "{SPEC}\n[[store]]\nname = \"tools\"\nlockfile = \"tools.lock\"\nmount = \"vendor/tools\"\nbuild = [\"sh\", \"-c\", \"cp tools.lock \\\"$REEF_STORE_DIR/manifest\\\"\"]\n"
    );
    commit_at_root(&repo.root, &[("reef.toml", &two), ("tools.lock", "t1\n")]).await;
    build(&daemon, &repo).await;
    let mut stream = daemon
        .client
        .build_store(&repo.id, "tools", "", Duration::from_mins(5), false)
        .await
        .unwrap();
    while stream.message().await.unwrap().is_some() {}
    let ws = create_ok(&daemon, &repo).await;
    assert_eq!(ws.stores.len(), 2, "{:?}", ws.stores);
    if expects_bind(&daemon, &ws) {
        // A bind mount cannot be replaced from inside the workspace.
        return;
    }
    let own = Path::new(&ws.path).join("vendor/tools");
    std::fs::remove_file(&own).unwrap();
    std::fs::create_dir(&own).unwrap();
    std::fs::write(own.join("installed"), "own\n").unwrap();
    let to_own_change = || v1::MoveWorkspaceRequest {
        repo: repo.id.clone(),
        workspace: ws.id.clone(),
        target: Some(v1::move_workspace_request::Target::Change(
            ws.change_id.clone(),
        )),
        ..v1::MoveWorkspaceRequest::default()
    };

    let moved = daemon
        .client
        .move_workspace(to_own_change())
        .await
        .unwrap()
        .workspace
        .unwrap();
    if moved.backend() == Backend::FuseOverlayfs {
        // The move starts on a new upper layer, which drops the directory.
        assert_eq!(moved.stores.len(), 2, "{:?}", moved.stores);
        assert!(std::fs::symlink_metadata(&own).unwrap().is_symlink());
        return;
    }
    assert_mounted(&daemon, &moved);
    assert_eq!(
        moved.attention(),
        Attention::Unspecified,
        "a store the workspace replaced is not missing"
    );
    assert_eq!(
        std::fs::read_to_string(own.join("installed")).unwrap(),
        "own\n",
        "the workspace's own directory is kept"
    );

    // Without its own directory, the workspace gets the store back.
    std::fs::remove_dir_all(&own).unwrap();
    let moved = daemon
        .client
        .move_workspace(to_own_change())
        .await
        .unwrap()
        .workspace
        .unwrap();
    let mut names: Vec<&str> = moved
        .stores
        .iter()
        .map(|store| store.name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["deps", "tools"]);
    assert!(std::fs::symlink_metadata(&own).unwrap().is_symlink());
}

// A store link the move could not take out is the daemon's, not the
// workspace's own files: the store is missing, as before #600.
#[tokio::test(flavor = "multi_thread")]
async fn move_marks_a_store_it_cannot_unmount_missing() {
    if is_root() {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let ws = create_ok(&daemon, &repo).await;
    let vendor = Path::new(&ws.path).join("vendor");
    std::fs::set_permissions(&vendor, std::fs::Permissions::from_mode(0o555)).unwrap();

    let moved = daemon
        .client
        .move_workspace(v1::MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            target: Some(v1::move_workspace_request::Target::Change(
                ws.change_id.clone(),
            )),
            ..v1::MoveWorkspaceRequest::default()
        })
        .await;
    std::fs::set_permissions(&vendor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let moved = moved.unwrap().workspace.unwrap();
    if moved.backend() == Backend::FuseOverlayfs {
        // The move starts on a new upper layer, which drops the link.
        assert_eq!(moved.stores.len(), 1, "{:?}", moved.stores);
        return;
    }
    assert_eq!(moved.attention(), Attention::StoreMissing);
    assert!(moved.stores.is_empty(), "{:?}", moved.stores);
}

/// Two stores, `deps` at `node_modules` and `tools` at `vendor/tools`, so
/// a target tree with a regular file at an ancestor of `tools`'s mount
/// blocks only `tools`.
const TWO_STORES: &str = r#"
[[store]]
name = "deps"
lockfile = "deps.lock"
mount = "node_modules"
build = ["sh", "-c", "mkdir -p \"$REEF_STORE_DIR\" && cp deps.lock \"$REEF_STORE_DIR/manifest\" && echo built"]

[[store]]
name = "tools"
lockfile = "tools.lock"
mount = "vendor/tools"
build = ["sh", "-c", "mkdir -p \"$REEF_STORE_DIR\" && cp tools.lock \"$REEF_STORE_DIR/manifest\" && echo built"]
"#;

async fn build_named(daemon: &TestDaemon, repo: &SyntheticRepo, name: &str) {
    let mut stream = daemon
        .client
        .build_store(&repo.id, name, "", Duration::from_mins(5), false)
        .await
        .unwrap();
    while stream.message().await.unwrap().is_some() {}
}

/// The two-store fixture: both stores committed and built.
async fn two_store_fixture() -> (TestDaemon, SyntheticRepo) {
    two_store_fixture_with(|_| {}).await
}

/// The two-store fixture on a daemon configured by `configure`.
async fn two_store_fixture_with(
    configure: impl FnOnce(&mut reef_daemon::config::Config),
) -> (TestDaemon, SyntheticRepo) {
    let (daemon, repo) = fixture_with(configure).await;
    commit_at_root(
        &repo.root,
        &[("reef.toml", TWO_STORES), ("tools.lock", "t1\n")],
    )
    .await;
    build(&daemon, &repo).await;
    build_named(&daemon, &repo, "tools").await;
    (daemon, repo)
}

// #609: a move mounts each planned store on its own. Store `tools` is
// blocked by the target tree's regular file at `vendor/blocked`; `deps`
// still mounts and stays in the workspace's stores, and the workspace is
// marked `store-missing`.
#[tokio::test(flavor = "multi_thread")]
async fn move_keeps_the_stores_that_mount_when_another_is_blocked() {
    let (daemon, repo) = two_store_fixture().await;
    let ws = create_ok(&daemon, &repo).await;
    assert_eq!(ws.stores.len(), 2, "{:?}", ws.stores);
    assert!(Path::new(&ws.path).join("node_modules/manifest").is_file());
    assert!(Path::new(&ws.path).join("vendor/tools/manifest").is_file());

    // The target tree moves `tools`'s mount under a regular file at
    // `vendor/blocked`, an ancestor that blocks only that mount.
    let blocked_spec = TWO_STORES.replace(
        "mount = \"vendor/tools\"",
        "mount = \"vendor/blocked/tools\"",
    );
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &blocked_spec),
            ("vendor/blocked", "blocked\n"),
        ],
    )
    .await;
    let moved = daemon
        .client
        .move_workspace(v1::MoveWorkspaceRequest {
            repo: repo.id.clone(),
            workspace: ws.id.clone(),
            ..v1::MoveWorkspaceRequest::default()
        })
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(moved.attention(), Attention::StoreMissing);
    let names: Vec<&str> = moved
        .stores
        .iter()
        .map(|store| store.name.as_str())
        .collect();
    assert_eq!(names, ["deps"], "{:?}", moved.stores);
    assert!(
        Path::new(&moved.path)
            .join("node_modules/manifest")
            .is_file(),
        "the store that mounted stays mounted"
    );
    assert!(
        std::fs::symlink_metadata(Path::new(&moved.path).join("vendor/blocked/tools")).is_err(),
        "the blocked store is not mounted"
    );
    assert!(Path::new(&moved.path).join("vendor/blocked").is_file());
}

// #609 alongside #639: a create with `MISSING_STORES_FAIL` and a store the
// tree blocks still fails, leaves no workspace behind, leaves both stores
// in use by nothing, and leaves their sealed contents intact. (On the
// symlink tier the failed create's tear-down removes a leaked link too, so
// this is a characterization test, not a proof that the mounted store was
// unmounted first.)
#[tokio::test(flavor = "multi_thread")]
async fn create_fails_and_leaves_the_stores_intact_when_one_is_blocked() {
    let (daemon, repo) = two_store_fixture().await;
    let blocked_spec = TWO_STORES.replace(
        "mount = \"vendor/tools\"",
        "mount = \"vendor/blocked/tools\"",
    );
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &blocked_spec),
            ("vendor/blocked", "blocked\n"),
        ],
    )
    .await;
    let before: Vec<(String, String)> = daemon
        .client
        .list_stores("")
        .await
        .unwrap()
        .into_iter()
        .map(|store| (store.name, store.path))
        .collect();
    assert_eq!(before.len(), 2, "{before:?}");
    let path = repo
        .root
        .with_file_name(format!("blocked-create-{}", repo.id));
    let error = daemon
        .client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: OWNER.to_owned(),
            missing_stores: MissingStores::Fail.into(),
            path: path.display().to_string(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Conflict, "{error}");
    assert!(error.to_string().contains("is not a directory"), "{error}");
    assert!(!path.exists(), "the failed create's directory is gone");
    assert!(
        std::fs::symlink_metadata(path.join("node_modules")).is_err(),
        "no store is at the mount path after the failed create"
    );
    let listed = daemon
        .client
        .list_workspaces(ListWorkspacesRequest {
            repo: repo.id.clone(),
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap();
    assert!(
        listed.iter().all(|ws| ws.state() != WorkspaceState::Active),
        "a failed create leaves no active row: {listed:?}"
    );
    let stores = daemon.client.list_stores("").await.unwrap();
    for (name, before_path) in &before {
        let store = stores.iter().find(|store| store.name == *name).unwrap();
        assert_eq!(store.in_use_by, 0, "{name} is in use by no workspace");
        assert_eq!(store.path, *before_path, "{name}");
        assert_sealed(Path::new(&store.path));
        let expected = if name == "deps" { LOCKFILE } else { "t1\n" };
        assert_eq!(
            std::fs::read_to_string(Path::new(&store.path).join("manifest")).unwrap(),
            expected,
            "{name}'s sealed contents are intact"
        );
    }
}

// #639: a create with SKIP leaves out a store whose mount an ancestor file
// in the tree blocks, mounts the other, keeps the file, and reports the
// left-out store built.
#[tokio::test(flavor = "multi_thread")]
async fn create_skips_a_store_blocked_by_a_tracked_ancestor_file() {
    let (daemon, repo) = two_store_fixture().await;
    let blocked_spec = TWO_STORES.replace(
        "mount = \"vendor/tools\"",
        "mount = \"vendor/blocked/tools\"",
    );
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &blocked_spec),
            ("vendor/blocked", "blocked\n"),
        ],
    )
    .await;
    let response = create_response(&daemon, &repo, MissingStores::Skip)
        .await
        .unwrap();
    let ws = response.workspace.unwrap();
    assert_eq!(ws.attention(), Attention::StoreMissing);
    let names: Vec<&str> = ws.stores.iter().map(|store| store.name.as_str()).collect();
    assert_eq!(names, ["deps"], "{:?}", ws.stores);
    assert!(
        Path::new(&ws.path).join("node_modules/manifest").is_file(),
        "the other store is mounted"
    );
    let [missing] = &response.missing_stores[..] else {
        panic!("one store left out: {:?}", response.missing_stores);
    };
    assert_eq!(missing.name, "tools");
    assert_eq!(missing.mount, "vendor/blocked/tools");
    assert_eq!(missing.lockfile_hash, hash_lockfile(b"t1\n"));
    assert!(missing.built, "{missing:?}");
    let blocking = Path::new(&ws.path).join("vendor/blocked");
    assert!(blocking.is_file());
    assert_eq!(std::fs::read_to_string(&blocking).unwrap(), "blocked\n");
    assert!(
        std::fs::symlink_metadata(Path::new(&ws.path).join("vendor/blocked/tools")).is_err(),
        "the blocked store is not mounted"
    );
}

// #639: the same when the tree tracks a file at the store's mount path
// (`MountExists`).
#[tokio::test(flavor = "multi_thread")]
async fn create_skips_a_store_when_a_tracked_file_is_at_its_mount_path() {
    let (daemon, repo) = two_store_fixture().await;
    let blocked_spec = TWO_STORES.replace(
        "mount = \"vendor/tools\"",
        "mount = \"vendor/blocked/tools\"",
    );
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &blocked_spec),
            ("vendor/blocked/tools", "blocked\n"),
        ],
    )
    .await;
    let response = create_response(&daemon, &repo, MissingStores::Skip)
        .await
        .unwrap();
    let ws = response.workspace.unwrap();
    assert_eq!(ws.attention(), Attention::StoreMissing);
    let names: Vec<&str> = ws.stores.iter().map(|store| store.name.as_str()).collect();
    assert_eq!(names, ["deps"], "{:?}", ws.stores);
    assert!(
        Path::new(&ws.path).join("node_modules/manifest").is_file(),
        "the other store is mounted"
    );
    let [missing] = &response.missing_stores[..] else {
        panic!("one store left out: {:?}", response.missing_stores);
    };
    assert_eq!(missing.name, "tools");
    assert_eq!(missing.mount, "vendor/blocked/tools");
    assert_eq!(missing.lockfile_hash, hash_lockfile(b"t1\n"));
    assert!(missing.built, "{missing:?}");
    let blocking = Path::new(&ws.path).join("vendor/blocked/tools");
    assert!(blocking.is_file());
    assert_eq!(std::fs::read_to_string(&blocking).unwrap(), "blocked\n");
}

// #639: a mount failure that is not one the hint names still fails a create
// with SKIP, unmounts the store that mounted, and leaves no active row. A
// mount path component longer than any filesystem's name limit fails the
// mount with an I/O error on both the symlink and bind tiers. (On the
// symlink tier the failed create's tear-down removes a leaked link too, so
// this is a characterization test, not a proof that the mounted store was
// unmounted first.)
#[tokio::test(flavor = "multi_thread")]
async fn create_with_skip_still_fails_when_a_mount_fails_for_another_reason() {
    let (daemon, repo) = two_store_fixture().await;
    let long = "x".repeat(300);
    let failing_spec = TWO_STORES.replace(
        "mount = \"vendor/tools\"",
        &format!("mount = \"vendor/{long}/tools\""),
    );
    commit_at_root(&repo.root, &[("reef.toml", &failing_spec)]).await;
    let path = repo
        .root
        .with_file_name(format!("non-tree-failure-{}", repo.id));
    let error = daemon
        .client
        .create_workspace(CreateWorkspaceRequest {
            repo: repo.id.clone(),
            owner: OWNER.to_owned(),
            missing_stores: MissingStores::Skip.into(),
            path: path.display().to_string(),
            ..CreateWorkspaceRequest::default()
        })
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(!path.exists(), "the failed create's directory is gone");
    assert!(
        std::fs::symlink_metadata(path.join("node_modules")).is_err(),
        "the store that mounted is taken out"
    );
    let listed = daemon
        .client
        .list_workspaces(ListWorkspacesRequest {
            repo: repo.id.clone(),
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap();
    assert!(
        listed.iter().all(|ws| ws.state() != WorkspaceState::Active),
        "a failed create leaves no active row: {listed:?}"
    );
    let stores = daemon.client.list_stores("").await.unwrap();
    for store in &stores {
        assert_eq!(
            store.in_use_by, 0,
            "{} is in use by no workspace",
            store.name
        );
    }
}

// #639: a create that left a blocked built store out reports the same
// store as built through GetWorkspace, and the workspace releases.
#[tokio::test(flavor = "multi_thread")]
async fn a_create_that_skipped_a_blocked_store_reports_it_built_and_releases() {
    let (daemon, repo) = two_store_fixture().await;
    let blocked_spec = TWO_STORES.replace(
        "mount = \"vendor/tools\"",
        "mount = \"vendor/blocked/tools\"",
    );
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &blocked_spec),
            ("vendor/blocked", "blocked\n"),
        ],
    )
    .await;
    let response = create_response(&daemon, &repo, MissingStores::Skip)
        .await
        .unwrap();
    let ws = response.workspace.unwrap();
    let read = daemon
        .client
        .inspect_workspace(&repo.id, &ws.id, false)
        .await
        .unwrap()
        .workspace
        .unwrap();
    assert_eq!(read.attention(), Attention::StoreMissing);
    let [missing] = &read.missing_stores[..] else {
        panic!("one store missing: {:?}", read.missing_stores);
    };
    assert_eq!(missing.name, "tools");
    assert_eq!(missing.mount, "vendor/blocked/tools");
    assert_eq!(
        missing.lockfile_hash,
        response.missing_stores[0].lockfile_hash
    );
    assert_eq!(missing.commit_id, response.missing_stores[0].commit_id);
    assert!(missing.built, "{missing:?}");
    daemon
        .client
        .release_workspace(&repo.id, &ws.id, true, false)
        .await
        .unwrap();
    assert!(!Path::new(&ws.path).exists());
}

// #639 review 1: a store build's scratch create still fails on a built
// sibling store the tree blocks, so the build seals nothing and leaves no
// scratch workspace behind.
#[tokio::test(flavor = "multi_thread")]
async fn build_fails_when_a_sibling_store_its_tree_blocks() {
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let two = format!(
        "{SPEC}\n[[store]]\nname = \"tools\"\nlockfile = \"tools.lock\"\nmount = \"tools\"\nbuild = [\"sh\", \"-c\", \"mkdir -p \\\"$REEF_STORE_DIR\\\"\"]\n"
    );
    commit_at_root(
        &repo.root,
        &[
            ("reef.toml", &two),
            ("tools.lock", "t1\n"),
            ("vendor", "not a directory\n"),
        ],
    )
    .await;
    let ws_root = daemon.state_dir().join("repos").join(&repo.id).join("ws");
    let workspace_dirs = || -> Vec<String> {
        std::fs::read_dir(&ws_root)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|name| !name.contains(".trash-"))
                    .collect()
            })
            .unwrap_or_default()
    };
    let before_dirs = workspace_dirs();
    let before_rows = daemon
        .client
        .list_workspaces(ListWorkspacesRequest {
            repo: repo.id.clone(),
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap();
    let built = build_named_with(&daemon, &repo, "tools", Duration::from_mins(5)).await;
    let error = built.error.expect("the blocked sibling fails the build");
    assert_eq!(error.kind(), ErrorKind::Conflict, "{error}");
    assert!(error.to_string().contains("is not a directory"), "{error}");
    assert!(built.done.is_none(), "nothing sealed: {:?}", built.done);
    let stores = daemon.client.list_stores("").await.unwrap();
    assert_eq!(stores.len(), 1, "only deps is sealed: {stores:?}");
    assert_eq!(stores[0].name, "deps");
    let after_rows = daemon
        .client
        .list_workspaces(ListWorkspacesRequest {
            repo: repo.id.clone(),
            ..ListWorkspacesRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(
        after_rows.len(),
        before_rows.len(),
        "no scratch workspace row stays"
    );
    assert!(
        after_rows
            .iter()
            .all(|ws| ws.state() != WorkspaceState::Active),
        "{after_rows:?}"
    );
    assert_eq!(
        workspace_dirs(),
        before_dirs,
        "no scratch workspace directory stays"
    );
}

// A package manager that deletes its output directory first (`npm ci`
// removes `node_modules`) replaces the build's link into the store with a
// directory of its own; that directory is what gets sealed.
#[tokio::test(flavor = "multi_thread")]
async fn build_that_replaces_the_link_is_sealed() {
    let (daemon, repo) = fixture().await;
    let replacing = spec_building(
        "rm vendor/deps && mkdir vendor/deps && echo installed > vendor/deps/pkg && echo built",
    );
    commit_at_root(&repo.root, &[("reef.toml", &replacing)]).await;
    let done = build(&daemon, &repo).await;
    assert!(done.sealed, "{done:?}");
    let dir = store_dir(&daemon);
    assert_eq!(Path::new(&done.path), dir);
    assert_eq!(
        std::fs::read_to_string(dir.join("pkg")).unwrap(),
        "installed\n"
    );
    assert_sealed(&dir);

    let ws = create_ok(&daemon, &repo).await;
    assert_eq!(
        std::fs::read_to_string(mount_of(&ws).join("pkg")).unwrap(),
        "installed\n"
    );
    // The mount's real path ends in the mount's own name, as Node needs to
    // find a package's dependencies in the `node_modules` above it.
    let real = std::fs::canonicalize(mount_of(&ws)).unwrap();
    assert_eq!(real.file_name().unwrap(), "deps", "{}", real.display());
}

// A build that exits 0 but leaves nothing it can seal fails, and nothing is
// sealed: removing the link, or replacing it after writing into the store.
#[tokio::test(flavor = "multi_thread")]
async fn build_that_breaks_the_link_fails() {
    let (daemon, repo) = fixture().await;
    for command in [
        "rm vendor/deps",
        "rm vendor/deps && ln -s /tmp vendor/deps",
        "rm vendor/deps && touch vendor/deps",
        "rm -rf vendor && touch vendor",
        "echo half > \"$REEF_STORE_DIR/half\" && rm vendor/deps && mkdir vendor/deps",
    ] {
        commit_at_root(&repo.root, &[("reef.toml", &spec_building(command))]).await;
        let built = build_with(&daemon, &repo, Duration::from_mins(5)).await;
        let error = built.error.expect(command);
        assert_eq!(error.kind(), ErrorKind::Internal, "{command}: {error}");
        assert!(
            error
                .to_string()
                .contains("build replaced its link at vendor/deps"),
            "{command}: {error}"
        );
        assert!(!store_dir(&daemon).exists(), "{command}");
        assert!(
            daemon.client.list_stores("").await.unwrap().is_empty(),
            "{command}: nothing sealed"
        );
    }
}

// A store sealed before its contents moved one level down: workspaces that
// mount it keep it, a create reports it missing, and its build waits for
// them to be released, then seals it in the new layout.
#[tokio::test(flavor = "multi_thread")]
async fn store_in_the_old_layout_is_rebuilt() {
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let mounted = create_ok(&daemon, &repo).await;
    // The row as the old layout wrote it: the store directory itself.
    let root = store_dir(&daemon).parent().unwrap().to_owned();
    reef_daemon::db::Db::open(&daemon.state_dir().join("reef.sqlite3"))
        .unwrap()
        .seal_store("deps", &key_hash(), reef_daemon::model::Timestamp(1), &root)
        .unwrap();

    let error = create(&daemon, &repo, MissingStores::Fail)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    let refused = build_with(&daemon, &repo, Duration::from_mins(5)).await;
    let error = refused.error.expect("refused while mounted");
    assert_eq!(error.kind(), ErrorKind::Conflict, "{error}");
    assert_eq!(
        std::fs::read_to_string(mount_of(&mounted).join("manifest")).unwrap(),
        LOCKFILE,
        "the mounted workspace keeps it"
    );

    daemon
        .client
        .release_workspace(&repo.id, &mounted.id, true, false)
        .await
        .unwrap();
    let done = build(&daemon, &repo).await;
    assert!(done.sealed && !done.already_built, "{done:?}");
    assert_eq!(Path::new(&done.path), store_dir(&daemon));
    let ws = create_ok(&daemon, &repo).await;
    assert_eq!(
        std::fs::read_to_string(mount_of(&ws).join("manifest")).unwrap(),
        LOCKFILE
    );
    // A symlink leads into the new layout; a bind mount's real path is the
    // workspace's own.
    if !expects_bind(&daemon, &ws) {
        let real = std::fs::canonicalize(mount_of(&ws)).unwrap();
        assert_eq!(real, std::fs::canonicalize(store_dir(&daemon)).unwrap());
    }
}

// A store is offered only to mounts with the name it was built for: one
// built at `vendor/deps` is missing for a spec that mounts it at `deps`
// under another directory name, and rebuilding it renames its contents.
#[tokio::test(flavor = "multi_thread")]
async fn store_built_for_another_mount_name_is_rebuilt() {
    let (daemon, repo) = fixture().await;
    build(&daemon, &repo).await;
    let elsewhere = SPEC.replace("mount = \"vendor/deps\"", "mount = \"lib/node_modules\"");
    commit_at_root(&repo.root, &[("reef.toml", &elsewhere)]).await;
    let error = create(&daemon, &repo, MissingStores::Fail)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    let done = build(&daemon, &repo).await;
    assert!(done.sealed && !done.already_built, "{done:?}");
    let contents = store_dir(&daemon).parent().unwrap().join("node_modules");
    assert_eq!(Path::new(&done.path), contents);
    let ws = create_ok(&daemon, &repo).await;
    let mount = Path::new(&ws.path).join("lib/node_modules");
    assert_eq!(
        std::fs::read_to_string(mount.join("manifest")).unwrap(),
        LOCKFILE
    );
    assert_eq!(
        std::fs::canonicalize(&mount).unwrap().file_name().unwrap(),
        "node_modules"
    );
}

/// R1.31: a build without a revision uses the default start, so with only
/// a `master` bookmark it builds `master`'s lockfile, not the one in the
/// root checkout's newer change.
#[tokio::test(flavor = "multi_thread")]
async fn store_build_without_rev_uses_master() {
    let (daemon, repo) = fixture().await;
    let root = repo.root.clone();
    tokio::task::spawn_blocking(move || {
        pollster::block_on(async {
            let mut checkout = Repo::open(&root, &test_settings()).await.unwrap();
            assert!(
                checkout
                    .resolve_bookmark("main", None)
                    .await
                    .unwrap()
                    .is_none(),
                "the fixture has no `main`, which would win over `master`"
            );
            let master = checkout.wc_change().unwrap().commit_id;
            // `jj new`, then `jj bookmark set master -r @-`.
            let moved = checkout
                .move_pointer(
                    "default",
                    StartPoint::NewOn(master.clone()),
                    &reef_lib::jj::OpMeta::new(reef_lib::jj::OpKind::External, "new"),
                )
                .await
                .unwrap();
            checkout.check_out_tree(&moved.wc.commit_id).await.unwrap();
            drop(checkout);
            set_bookmark(&root, "master", &master);
        });
    })
    .await
    .unwrap();
    commit_at_root(&repo.root, &[("deps.lock", "v2\n")]).await;

    let done = build(&daemon, &repo).await;
    assert!(done.sealed, "{done:?}");
    assert_eq!(done.lockfile_hash, key_hash(), "master's lockfile");
    assert_eq!(
        std::fs::read_to_string(Path::new(&done.path).join("manifest")).unwrap(),
        LOCKFILE
    );
}

/// Sets a local bookmark the way `jj bookmark set` does.
fn set_bookmark(root: &Path, name: &str, commit: &CommitIdHex) {
    use jj_lib::backend::CommitId;
    use jj_lib::default_backend_factories::{
        default_backend_factories, default_working_copy_factories,
    };
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::RefName;

    let workspace = jj_lib::default_backend_factories::default_workspace_loader_factory()
        .create(root)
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
        RefName::new(name),
        RefTarget::normal(CommitId::try_from_hex(commit.as_str()).unwrap()),
    );
    pollster::block_on(tx.commit("bookmark set")).unwrap();
}

// RX.01 test 8 (S-03): `[store] allow_builds = false` refuses every build,
// before anything is written, and a create still names the build as the
// fix.
#[tokio::test(flavor = "multi_thread")]
async fn build_is_refused_when_builds_are_off() {
    let (daemon, repo) = fixture_with(|config| config.file.store.allow_builds = false).await;
    let built = build_with(&daemon, &repo, Duration::from_mins(5)).await;
    let error = built.error.expect("refused");
    assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{error}");
    let hint = error.advice().unwrap().hint;
    assert!(hint.contains("[store] allow_builds"), "{hint}");
    assert!(built.started.is_empty() && built.lines.is_empty());
    let stores = daemon.state_dir().join("stores");
    assert!(
        std::fs::read_dir(&stores).map_or(true, |mut entries| entries.next().is_none()),
        "nothing under {}",
        stores.display()
    );
    let error = create(&daemon, &repo, MissingStores::Fail)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert_eq!(
        error.advice().unwrap().next[..3],
        ["reef", "store", "build"]
    );
}

// RX.01 test 9 (S-03): the first event says what the daemon runs, and the
// daemon logs it.
#[tokio::test(flavor = "multi_thread")]
async fn build_announces_its_command() {
    logs();
    let (daemon, repo) = fixture().await;
    let spec = format!("{SPEC}[store.env]\nNODE_ENV = \"production\"\nA = \"1\"\n");
    commit_at_root(&repo.root, &[("reef.toml", &spec)]).await;
    let built = build_with(&daemon, &repo, Duration::from_mins(5)).await;
    assert!(built.error.is_none(), "{:?}", built.error);
    assert_eq!(built.started.len(), 1, "{:?}", built.started);
    let (lines_before, started) = &built.started[0];
    assert_eq!(*lines_before, 0, "before any output line");
    assert_eq!(started.argv[..2], ["sh", "-c"]);
    assert!(
        started.argv[2].contains("REEF_STORE_DIR"),
        "{:?}",
        started.argv
    );
    assert_eq!(started.env, ["A=1", "NODE_ENV=production"]);
    assert_eq!(started.commit_id.len(), 40, "{}", started.commit_id);
    assert!(
        logs().has_line(&[
            "INFO",
            "running the store's build command",
            "argv=[\"sh\", \"-c\"",
            "env_keys=[\"A\", \"NODE_ENV\"]",
        ]),
        "no info line with the argv"
    );
}

// R2.10's test 17: a build reports its progress over presence, and its
// scratch workspace's create and lease entries come and go with it.
#[tokio::test(flavor = "multi_thread")]
async fn store_build_progress() {
    let (daemon, repo) = TestDaemon::with_synthetic_repo_and(Preset::Small, |config| {
        config.presence.progress_after = Duration::ZERO;
    })
    .await;
    let spec = spec_building(
        "for i in 1 2 3; do echo line$i; sleep 0.2; done; mkdir -p \"$REEF_STORE_DIR\" && cp deps.lock \"$REEF_STORE_DIR/manifest\"",
    );
    commit_at_root(&repo.root, &[("reef.toml", &spec), ("deps.lock", LOCKFILE)]).await;
    let mut stream = daemon
        .client
        .subscribe_presence(v1::SubscribePresenceRequest {
            repos: vec![repo.id.clone()],
            ..v1::SubscribePresenceRequest::default()
        })
        .await
        .unwrap();
    while !stream.message().await.unwrap().unwrap().synced {}
    let done = build(&daemon, &repo).await;
    assert!(done.sealed);
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let scratch_lease_ended = |events: &[v1::PresenceEvent]| {
        events.iter().any(|event| {
            event.ended && event.presence.as_ref().unwrap().kind() == v1::PresenceKind::Lease
        })
    };
    let build_ended = |events: &[v1::PresenceEvent]| {
        events.iter().any(|event| {
            let presence = event.presence.as_ref().unwrap();
            event.ended
                && presence.kind() == v1::PresenceKind::Progress
                && presence.workspace_id.is_empty()
        })
    };
    while !(scratch_lease_ended(&events) && build_ended(&events)) {
        assert!(Instant::now() < deadline, "{events:#?}");
        let next = tokio::time::timeout(Duration::from_secs(5), stream.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        events.extend(next.events);
    }
    let mut phases: Vec<String> = Vec::new();
    let mut lines = Vec::new();
    for event in &events {
        let presence = event.presence.as_ref().unwrap();
        if presence.kind() != v1::PresenceKind::Progress || !presence.workspace_id.is_empty() {
            continue;
        }
        assert!(presence.by_daemon);
        let progress = presence.progress.as_ref().unwrap();
        assert_eq!(progress.unit, "lines");
        if event.ended {
            assert_eq!(event.end_reason(), v1::PresenceEndReason::Cleared);
            continue;
        }
        if phases.last() != Some(&progress.phase) {
            phases.push(progress.phase.clone());
        }
        if progress.phase == "build" {
            lines.push(progress.done);
        }
    }
    let mut order = ["resolve", "create", "build", "seal"].iter();
    assert!(
        phases.iter().all(|phase| order.any(|known| known == phase)),
        "{phases:?}"
    );
    assert!(phases.contains(&"build".to_owned()), "{phases:?}");
    assert!(lines.windows(2).all(|pair| pair[0] <= pair[1]), "{lines:?}");
    assert!(lines.last().is_some_and(|done| *done >= 1), "{lines:?}");
    let scratch = events
        .iter()
        .filter_map(|event| event.presence.as_ref())
        .find(|presence| presence.kind() == v1::PresenceKind::Lease)
        .unwrap()
        .workspace_id
        .clone();
    assert!(events.iter().any(|event| {
        let presence = event.presence.as_ref().unwrap();
        presence.kind() == v1::PresenceKind::Progress && presence.workspace_id == scratch
    }));
    let lease_end = events
        .iter()
        .find(|event| {
            event.ended && event.presence.as_ref().unwrap().kind() == v1::PresenceKind::Lease
        })
        .unwrap();
    assert_eq!(lease_end.end_reason(), v1::PresenceEndReason::Gone);
}

/// #272: below the floor a build is refused with `DISK_SPACE_LOW`; a
/// sealed store still answers.
#[tokio::test(flavor = "multi_thread")]
async fn build_refused_below_the_floor() {
    let (daemon, repo) = fixture_with(|config| {
        config.file.disk.floor = reef_daemon::config::DiskAmount::Auto;
    })
    .await;
    let disk = daemon.handle.state().manager.disk();
    disk.set_free_for_tests(Some(0));
    let plenty = Some(1_u64 << 43);
    let refused = build_with(&daemon, &repo, Duration::from_mins(5)).await;
    let Some(ClientError::Rpc { status, .. }) = &refused.error else {
        panic!("not refused: {refused:?}");
    };
    let detail = reef_daemon::error::detail_of(status).unwrap();
    assert_eq!(detail.reason, reef_api::error::DISK_SPACE_LOW);
    assert!(refused.done.is_none());
    disk.set_free_for_tests(plenty);
    assert!(build(&daemon, &repo).await.sealed);
    disk.set_free_for_tests(Some(0));
    let again = build(&daemon, &repo).await;
    assert!(again.sealed && again.already_built);
}

/// Releases `ws` after its repository's directory is renamed away, so the
/// daemon comes back with no loaded entry for it and no `reef.toml` to name
/// its stores.
#[cfg(all(target_os = "linux", feature = "privileged-tests"))]
async fn release_as_an_orphan(
    daemon: TestDaemon,
    repo: &SyntheticRepo,
    ws: &Workspace,
) -> TestDaemon {
    let moved = repo.root.with_file_name("repo-gone");
    let stopped = daemon.stop_keeping().await;
    std::fs::rename(&repo.root, &moved).unwrap();
    let daemon = stopped.start().await;
    daemon
        .client
        .release_workspace(&repo.id, &ws.id, false, false)
        .await
        .unwrap();
    daemon
}

/// What an orphan's release must leave: no directory, no mount under it, no
/// `mounts remain` in the reclaim, and the store as it was.
#[cfg(all(target_os = "linux", feature = "privileged-tests"))]
fn assert_orphan_released(daemon: &TestDaemon, root: &Path, ws: &Workspace) {
    assert!(!root.exists(), "{}", root.display());
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
    let remaining: Vec<&str> = mounts
        .lines()
        .filter(|line| {
            line.split_whitespace()
                .nth(1)
                .is_some_and(|point| Path::new(point).starts_with(root))
        })
        .collect();
    assert!(remaining.is_empty(), "{remaining:?}");
    let reclaims = daemon.handle.state().db.reclaims(None, 10).unwrap();
    let newest = reclaims
        .iter()
        .find(|row| row.workspace_id.as_hex() == ws.id)
        .expect("the release's reclaim");
    let detail = newest.detail.clone().unwrap_or_default();
    assert!(!detail.contains("mounts remain"), "{detail:?}");
    let manifest = std::fs::read_to_string(store_dir(daemon).join("manifest")).unwrap();
    assert_eq!(manifest, LOCKFILE);
    assert_sealed(&store_dir(daemon));
}

// #449 (S-392): an orphan's store mounts come off before its tear-down, so
// the release leaves no directory and no mount, and the store is intact.
#[cfg(all(target_os = "linux", feature = "privileged-tests"))]
#[tokio::test(flavor = "multi_thread")]
async fn an_orphan_s_store_mounts_are_detached_on_release() {
    let (daemon, repo) = fixture_with(|config| {
        config.file.workspace.backend =
            reef_daemon::backend::BackendChoice::Named(reef_daemon::backend::BackendKind::Copy);
    })
    .await;
    if !daemon.handle.state().manager.stores().privileged() {
        eprintln!("skipped: needs CAP_SYS_ADMIN (run as root)");
        return;
    }
    build(&daemon, &repo).await;
    let ws = create_ok(&daemon, &repo).await;
    assert_eq!(ws.backend(), Backend::Copy);
    assert_eq!(ws.stores[0].mode(), StoreMountMode::Bind);
    assert_mounted(&daemon, &ws);
    let root = Path::new(&ws.path).to_path_buf();
    let daemon = release_as_an_orphan(daemon, &repo, &ws).await;
    assert_orphan_released(&daemon, &root, &ws);
    daemon.stop().await;
}

// #449 (S-392): the same for an overlay workspace, whose root is itself a
// mount the backend unmounts; only the stores under it are this path's.
#[cfg(all(target_os = "linux", feature = "privileged-tests"))]
#[tokio::test(flavor = "multi_thread")]
async fn an_orphan_overlay_workspace_s_store_mounts_are_detached() {
    let (daemon, repo) = fixture().await;
    if !daemon.handle.state().manager.stores().privileged() {
        eprintln!("skipped: needs CAP_SYS_ADMIN (run as root)");
        return;
    }
    build(&daemon, &repo).await;
    let ws = create_ok(&daemon, &repo).await;
    if ws.backend() != Backend::Overlayfs {
        eprintln!("skipped: this host's `auto` backend is not kernel overlayfs");
        return;
    }
    assert_mounted(&daemon, &ws);
    let root = Path::new(&ws.path).to_path_buf();
    let daemon = release_as_an_orphan(daemon, &repo, &ws).await;
    assert_orphan_released(&daemon, &root, &ws);
    daemon.stop().await;
}
